//! On-disk ledger cache (`usage-v1.json` next to the index cache): per source, the ledger
//! cursor plus every step and prompt, so a restart only reads what was appended since.

use super::{Ledger, Phase, Prompt, SourceLedger, Step, UsageIndex};
use crate::adapter::Cursor;
use anyhow::{Context, Result};
use indexmap::IndexSet;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use std::collections::HashMap;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Deserialize)]
struct File {
    tag: String,
    sources: Vec<StoredSource>,
}

#[derive(Deserialize)]
struct StoredSource {
    harness: String,
    path: PathBuf,
    cursor: Cursor,
    /// Model names referenced by index (+1) from steps; 0 = none.
    models: Vec<String>,
    sessions: Vec<StoredLedger>,
}

/// `[event, ts, turn, model, input, output, cache_read, cache_write, reasoning, reported]`
type StoredStep = (String, i64, u32, u32, u64, u64, u64, u64, u64, Option<f64>);

#[derive(Deserialize)]
struct StoredLedger {
    key: String,
    model: u32,
    turn: u32,
    open: bool,
    steps: Vec<StoredStep>,
    /// `[id hash, ts, turn]`
    prompts: Vec<(u64, i64, u32)>,
    seen: Vec<u64>,
}

pub fn path_for(index_cache: &Path) -> PathBuf {
    index_cache.with_file_name("usage-v1.json")
}

pub fn save(path: &Path, tag: &str, index: &UsageIndex) -> Result<()> {
    save_sources(path, tag, || index.sources())
}

pub fn save_snapshot(path: &Path, tag: &str, snapshot: &[(PathBuf, Arc<SourceLedger>)]) -> Result<()> {
    save_sources(path, tag, || snapshot.iter().map(|(p, s)| (p, s.as_ref())))
}

fn save_sources<'a, I>(path: &Path, tag: &str, sources: impl Fn() -> I) -> Result<()>
where
    I: Iterator<Item = (&'a PathBuf, &'a SourceLedger)>,
{
    crate::util::replace_file(path, |file| {
        write_sources(&mut *file, tag, sources)?;
        file.sync_all()
    })
    .with_context(|| format!("save {}", path.display()))
}

// Let serde drive each iterator lazily, without collecting its elements into an owned Vec.
struct Seq<F>(F);

impl<F, I> Serialize for Seq<F>
where
    F: Fn() -> I,
    I: Iterator,
    I::Item: Serialize,
{
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq((self.0)())
    }
}

fn write_sources<'a, I>(out: impl Write, tag: &str, sources: impl Fn() -> I) -> io::Result<()>
where
    I: Iterator<Item = (&'a PathBuf, &'a SourceLedger)>,
{
    #[derive(Serialize)]
    struct Snapshot<'a, S> {
        tag: &'a str,
        sources: S,
    }

    let ready = Seq(|| {
        sources().filter_map(|(path, source)| {
            let (Phase::Ready, Some(cursor)) = (source.phase, &source.cursor) else { return None };
            Some(SourceRef { path, source, cursor })
        })
    });
    let mut writer = BufWriter::with_capacity(64 * 1024, out);
    serde_json::to_writer(&mut writer, &Snapshot { tag, sources: ready })?;
    writer.flush()
}

struct SourceRef<'a> {
    path: &'a Path,
    source: &'a SourceLedger,
    cursor: &'a Cursor,
}

impl Serialize for SourceRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Session<'a, T, P, I> {
            key: &'a str,
            model: u32,
            turn: u32,
            open: bool,
            steps: T,
            prompts: P,
            seen: I,
        }

        // v1 writes the dictionary before sessions, in first-use order (ledger model first).
        // Only distinct borrowed model names for the current source need scratch space.
        let mut models = IndexSet::new();
        for ledger in self.source.ledgers.values() {
            if let Some(name) = ledger.model.as_deref() {
                models.insert(name);
            }
            for name in ledger.steps.iter().filter_map(|s| s.model.as_deref()) {
                models.insert(name);
            }
        }
        let idx = |m: Option<&str>| m.map_or(0, |name| (models.get_index_of(name).unwrap() + 1) as u32);
        let sessions = Seq(|| {
            self.source.ledgers.iter().map(|(key, l)| Session {
                key,
                model: idx(l.model.as_deref()),
                turn: l.turn,
                open: l.is_open(),
                steps: Seq(move || {
                    l.steps.iter().map(move |x| {
                        (
                            l.event_id(x),
                            x.ts,
                            x.turn,
                            idx(x.model.as_deref()),
                            x.input,
                            x.output,
                            x.cache_read,
                            x.cache_write,
                            x.reasoning,
                            x.reported,
                        )
                    })
                }),
                prompts: Seq(move || l.prompts.iter().map(|p| (p.id, p.ts, p.turn))),
                seen: Seq(move || l.seen_ids()),
            })
        });
        let mut s = serializer.serialize_struct("StoredSource", 5)?;
        s.serialize_field("harness", &self.source.harness)?;
        s.serialize_field("path", self.path)?;
        s.serialize_field("cursor", self.cursor)?;
        s.serialize_field("models", &Seq(|| models.iter()))?;
        s.serialize_field("sessions", &sessions)?;
        s.end()
    }
}

/// A restored source: harness id, ledger cursor, ledgers by session key.
pub type Restored = (String, Cursor, HashMap<String, Ledger>);

/// Sources from a cache written with the same `tag`; empty otherwise.
pub fn load(path: &Path, tag: &str) -> HashMap<PathBuf, Restored> {
    let mut sources = HashMap::new();
    let Ok(bytes) = std::fs::read(path) else { return sources };
    let Ok(f) = serde_json::from_slice::<File>(&bytes) else { return sources };
    if f.tag != tag {
        return sources;
    }
    for s in f.sources {
        let names: Vec<Arc<str>> = s.models.iter().map(|m| Arc::from(m.as_str())).collect();
        let name = |i: u32| (i > 0).then(|| names.get(i as usize - 1).cloned()).flatten();
        let mut ledgers = HashMap::new();
        for l in s.sessions {
            let mut events = String::new();
            let steps = l
                .steps
                .into_iter()
                .map(|(event, ts, turn, m, input, output, cache_read, cache_write, reasoning, reported)| Step {
                    event: {
                        events.push_str(&event);
                        ((events.len() - event.len()) as u32, event.len() as u32)
                    },
                    ts,
                    turn,
                    model: name(m),
                    input,
                    output,
                    cache_read,
                    cache_write,
                    reasoning,
                    reported,
                    cost: None,
                    source: None,
                })
                .collect();
            let prompts = l.prompts.into_iter().map(|(id, ts, turn)| Prompt { id, ts, turn }).collect();
            ledgers.insert(l.key, Ledger::restore(steps, events, prompts, l.seen, name(l.model), l.turn, l.open));
        }
        sources.insert(s.path, (s.harness, s.cursor, ledgers));
    }
    sources
}

/// Install a loaded source into `index` as ready.
pub fn install(
    index: &mut UsageIndex,
    path: PathBuf,
    adapter: usize,
    harness: String,
    cursor: Cursor,
    ledgers: HashMap<String, Ledger>,
) {
    index.put_source(path, SourceLedger { adapter, harness, cursor: Some(cursor), phase: Phase::Ready, ledgers });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::Record;
    use crate::pricing::Pricing;
    use uniflo_schema::{Body, Event, Usage};

    #[test]
    fn large_snapshot_writes_before_visiting_the_next_source_and_propagates_io_errors() {
        use std::cell::Cell;

        struct Sink {
            written: usize,
        }
        impl Write for Sink {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                assert!(buf.len() <= 64 * 1024, "short rows must be streamed in bounded chunks");
                if self.written >= 64 * 1024 {
                    return Err(io::Error::other("write failed"));
                }
                self.written += buf.len();
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("flush failed"))
            }
        }

        let mut ix = UsageIndex::default();
        let mut sink = Sink { written: 0 };
        let err = write_sources(&mut sink, "v1", || ix.sources()).unwrap_err();
        assert_eq!(err.to_string(), "flush failed");

        let l =
            Ledger::restore(vec![], String::new(), vec![Prompt { id: 1, ts: 2, turn: 3 }; 32_768], [], None, 3, false);
        install(&mut ix, "a".into(), 0, "t".into(), Cursor::default(), HashMap::from([("t:1".into(), l)]));
        install(&mut ix, "b".into(), 0, "t".into(), Cursor::default(), HashMap::new());
        let visited = Cell::new(0);
        let err =
            write_sources(&mut sink, "v1", || ix.sources().inspect(|_| visited.set(visited.get() + 1))).unwrap_err();
        assert_eq!(err.to_string(), "write failed");
        assert_eq!(visited.get(), 1);
    }

    #[test]
    fn snapshot_matches_v1_bytes_and_restores_the_original_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage-v1.json");
        // Old writer's field order, escaped IDs, 1-based model dictionary, and None as 0.
        let bytes = concat!(
            r#"{"tag":"v1","sources":[{"harness":"t","path":"a","cursor":{"offset":7,"size":9,"mtime_ms":-3,"state":{"x":1}},"#,
            r#""models":["current","other"],"sessions":[{"key":"t:1","model":1,"turn":4,"open":true,"steps":["#,
            r#"["一\"",-1,1,2,3,4,5,6,7,0.25],["b",2,2,0,9,0,0,0,0,null],["c",3,3,2,1,2,0,0,0,null]],"#,
            r#""prompts":[[5,6,1]],"seen":[99]}]}]}"#,
        );
        std::fs::write(&path, bytes).unwrap();
        let (harness, cursor, ledgers) = load(&path, "v1").remove(Path::new("a")).unwrap();
        let mut ix = UsageIndex::default();
        install(&mut ix, "a".into(), 0, harness, cursor, ledgers);
        let mut queued = SourceLedger::queued(0, "t".into());
        queued.cursor = Some(Cursor::default());
        ix.put_source("queued".into(), queued);
        ix.put_source("missing".into(), SourceLedger::queued(0, "t".into()));
        ix.set_phase(Path::new("missing"), Phase::Ready);
        let snapshot = ix.source_snapshot();
        ix.set_cursor(Path::new("a"), Cursor::default());
        std::fs::write(&path, "old").unwrap();
        save_snapshot(&path, "v1", &snapshot).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
        let loaded = load(&path, "v1");
        let ledger = &loaded[Path::new("a")].2["t:1"];
        let original = &snapshot[0].1.ledgers["t:1"];
        assert_eq!(ledger.steps, original.steps);
        assert_eq!(ledger.prompts, original.prompts);
        assert_eq!(ledger.event_id(&ledger.steps[0]), "一\"");
        assert!(ledger.is_open());
        assert_eq!(ledger.seen_ids().collect::<Vec<_>>(), [99]);
    }

    #[cfg(unix)]
    #[test]
    fn serialization_failure_preserves_previous_cache() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage-v1.json");
        save(&path, "old", &UsageIndex::default()).unwrap();
        let mut ix = UsageIndex::default();
        let invalid = std::ffi::OsStr::from_bytes(b"bad\xff");
        install(&mut ix, invalid.into(), 0, "t".into(), Cursor::default(), HashMap::new());
        assert!(save(&path, &"x".repeat(128 * 1024), &ix).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), br#"{"tag":"old","sources":[]}"#);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn roundtrip_keeps_steps_prompts_and_dedupe() {
        let p = Pricing::new(None).current();
        let mut l = Ledger::default();
        let mut n = super::super::Names::default();
        let ev = |id: &str, body: Body| {
            Record::Event(Event {
                id: id.into(),
                session: "t:1".into(),
                ts: 5,
                pos: None,
                partial: false,
                truncated: false,
                body,
            })
        };
        l.apply(&ev("ts", Body::TurnStart {}), &mut n, &p);
        l.apply(&ev("u", Body::UserMessage { text: "q".into(), synthetic: false }), &mut n, &p);
        l.apply(
            &ev("s", Body::Usage(Usage { input: 7, model: Some("gpt-5".into()), ..Default::default() })),
            &mut n,
            &p,
        );
        let mut ix = UsageIndex::default();
        let cursor = Cursor { offset: 9, ..Default::default() };
        install(&mut ix, "/src".into(), 0, "t".into(), cursor, HashMap::from([("t:1".to_owned(), l)]));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage-v1.json");
        save(&path, "tag", &ix).unwrap();
        assert!(load(&path, "other").is_empty(), "tag mismatch ignored");
        let mut sources = load(&path, "tag");
        let src = sources.get_mut(Path::new("/src")).unwrap();
        assert_eq!(src.1.offset, 9);
        let l = src.2.get_mut("t:1").unwrap();
        assert_eq!((l.steps.len(), l.prompts.len(), l.turn), (1, 1, 1));
        assert_eq!(l.steps[0].model.as_deref(), Some("gpt-5"));
        assert_eq!(l.event_id(&l.steps[0]), "s");
        // Re-delivered events stay deduplicated after a restore.
        l.apply(&ev("ts", Body::TurnStart {}), &mut n, &p);
        l.apply(&ev("u", Body::UserMessage { text: "q".into(), synthetic: false }), &mut n, &p);
        l.apply(&ev("s", Body::Usage(Usage { input: 8, ..Default::default() })), &mut n, &p);
        assert_eq!((l.steps.len(), l.prompts.len(), l.turn, l.steps[0].input), (1, 1, 1, 8));
        assert_eq!(l.steps[0].model.as_deref(), Some("gpt-5"), "upsert without model keeps the old one");
    }
}
