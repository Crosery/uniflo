//! Regression & concurrency stress tests for UNIFLO-02:
//! live incremental JSONL follow must preserve the exact first-occurrence `pos`
//! of rewritten event IDs, matching HTTP `/events` (`dedupe_events`).

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast::Receiver;
use uniflo_core::{
    Adapter, Cursor, Cx, Engine, EngineOptions, HarnessInfo, HistoryQuery, JsonlAdapter, LineDecoder, ReadOutput,
    Record, SourceId,
};
use uniflo_schema::{Body, Envelope, Event, Usage};

/// Minimal decoder supporting stable IDs (for upserts/rewrites) and multi-block Claude-like usage.
struct RewriteToy {
    root: PathBuf,
}

impl LineDecoder for RewriteToy {
    type State = ();

    fn info(&self) -> HarnessInfo {
        HarnessInfo { id: "rtoy", name: "RewriteToy" }
    }

    fn roots(&self) -> Vec<PathBuf> {
        vec![self.root.clone()]
    }

    fn is_source(&self, p: &Path) -> bool {
        p.starts_with(&self.root) && p.extension().is_some_and(|e| e == "jsonl")
    }

    fn identify(&self, p: &Path) -> Option<SourceId> {
        Some(SourceId { id: p.file_stem()?.to_str()?.to_owned(), parent: None })
    }

    fn decode(&self, v: &Value, cx: &mut Cx<'_, ()>) {
        let ts = v.get("ts").and_then(Value::as_i64).unwrap_or(0);
        let id = v.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
        match v.get("t").and_then(Value::as_str) {
            Some("u") => {
                let text = v.get("x").and_then(Value::as_str).unwrap_or("").to_owned();
                cx.emit(id, ts, Body::UserMessage { text, synthetic: false });
            }
            Some("a") => {
                let text = v.get("x").and_then(Value::as_str).unwrap_or("").to_owned();
                cx.emit(id, ts, Body::AssistantMessage { text, model: None });
            }
            Some("claude_block") => {
                let mid = v.get("mid").and_then(Value::as_str).unwrap_or("m1");
                let text = v.get("x").and_then(Value::as_str).unwrap_or("").to_owned();
                cx.emit(format!("{id}#0"), ts, Body::AssistantMessage { text, model: Some("claude-x".into()) });
                if let Some(out_tok) = v.get("out").and_then(Value::as_u64) {
                    cx.emit(
                        format!("{mid}:usage"),
                        ts,
                        Body::Usage(Usage {
                            input: 10,
                            output: out_tok,
                            model: Some("claude-x".into()),
                            ..Default::default()
                        }),
                    );
                }
            }
            _ => {}
        }
    }
}

fn events(out: &ReadOutput) -> Vec<&Event> {
    out.batch
        .items
        .iter()
        .filter_map(|(_, r)| match r {
            Record::Event(e) => Some(e),
            _ => None,
        })
        .collect()
}

fn append(p: &Path, line: &str) {
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p).unwrap();
    f.write_all(line.as_bytes()).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn live_incremental_rewrite_preserves_first_occurrence_pos_matching_dedupe_events() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let a = JsonlAdapter::new(RewriteToy { root: root.clone() });
    let p = root.join("s1.jsonl");

    let l1 = format!("{}\n", json!({"t": "a", "id": "m1", "x": "partial", "ts": 1000}));
    let l2 = format!("{}\n", json!({"t": "u", "id": "u2", "x": "follow up", "ts": 2000}));
    let l3 = format!("{}\n", json!({"t": "a", "id": "m1", "x": "partial done", "ts": 3000}));

    std::fs::write(&p, format!("{l1}{l2}")).unwrap();
    let out1 = a.read(&p, None).unwrap();
    let evs1 = events(&out1);
    assert_eq!(evs1.len(), 2);
    assert_eq!(evs1[0].id, "m1");
    assert_eq!(evs1[0].pos, Some(0));
    assert_eq!(evs1[1].id, "u2");
    let u2_pos = evs1[1].pos.unwrap();
    assert_eq!(u2_pos, l1.len() as u64);

    // Append a rewrite of `m1` AFTER `u2`.
    append(&p, &l3);
    let out2 = a.read(&p, Some(&out1.cursor)).unwrap();
    let evs2 = events(&out2);
    assert_eq!(evs2.len(), 1);
    assert_eq!(evs2[0].id, "m1");

    // Full history (HTTP `/v1/sessions/{key}/events`) runs `dedupe_events`.
    let hist = a.history(&p, "s1", &HistoryQuery { before: None, limit: 20 }).unwrap();
    let hist_by_id: HashMap<&str, Option<u64>> = hist.iter().map(|e| (e.id.as_str(), e.pos)).collect();

    assert_eq!(
        evs2[0].pos, hist_by_id["m1"],
        "live incremental rewrite must preserve first-occurrence pos matching dedupe_events"
    );
    assert_eq!(evs2[0].pos, Some(0));
    assert!(evs2[0].pos.unwrap() < u2_pos, "rewritten m1 pos must not leapfrog u2");
}

#[test]
fn warm_restart_new_adapter_instance_still_preserves_first_pos_on_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let p = root.join("restart.jsonl");

    let l1 = format!("{}\n", json!({"t": "a", "id": "m1", "x": "v1", "ts": 1000}));
    let l2 = format!("{}\n", json!({"t": "u", "id": "u2", "x": "hi", "ts": 2000}));
    let l3 = format!("{}\n", json!({"t": "a", "id": "m1", "x": "v2", "ts": 3000}));

    std::fs::write(&p, format!("{l1}{l2}")).unwrap();
    let a1 = JsonlAdapter::new(RewriteToy { root: root.clone() });
    let saved_cursor = a1.read(&p, None).unwrap().cursor;

    // Simulate process restart: brand-new JsonlAdapter with empty in-memory cache + cached cursor.
    append(&p, &l3);
    let a2 = JsonlAdapter::new(RewriteToy { root: root.clone() });
    let out2 = a2.read(&p, Some(&saved_cursor)).unwrap();
    let evs2 = events(&out2);
    assert_eq!(evs2.len(), 1);
    assert_eq!(evs2[0].id, "m1");

    let hist = a2.history(&p, "restart", &HistoryQuery { before: None, limit: 20 }).unwrap();
    let hist_m1 = hist.iter().find(|e| e.id == "m1").unwrap();
    assert_eq!(evs2[0].pos, hist_m1.pos);
    assert_eq!(evs2[0].pos, Some(0));
}

#[test]
fn file_truncation_reset_and_same_path_recreation_clear_stale_pos() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let a = JsonlAdapter::new(RewriteToy { root: root.clone() });
    let p = root.join("recreate.jsonl");

    let pad = format!("{}\n", json!({"t": "u", "id": "pad", "x": "0123456789abcdef0123456789abcdef", "ts": 1}));
    let m1 = format!("{}\n", json!({"t": "a", "id": "m1", "x": "old", "ts": 2}));
    std::fs::write(&p, format!("{pad}{m1}")).unwrap();
    let out1 = a.read(&p, None).unwrap();
    assert_eq!(events(&out1)[1].pos, Some(pad.len() as u64));

    // Truncate & rewrite file so `m1` is now at byte offset 0.
    let short_m1 = format!("{}\n", json!({"t": "a", "id": "m1", "x": "new", "ts": 3}));
    std::fs::write(&p, &short_m1).unwrap();
    let out2 = a.read(&p, Some(&out1.cursor)).unwrap();
    assert!(out2.reset);
    assert_eq!(events(&out2)[0].pos, Some(0));

    // Delete and recreate at the same path followed from Cursor::default() (offset 0).
    std::fs::remove_file(&p).unwrap();
    let m1_v2 = format!("{}\n", json!({"t": "a", "id": "m1", "x": "reborn", "ts": 4}));
    std::fs::write(&p, format!("{pad}{m1_v2}")).unwrap();
    let out3 = a.read(&p, Some(&Cursor::default())).unwrap();
    assert_eq!(events(&out3)[1].pos, Some(pad.len() as u64));
}

#[test]
fn single_batch_multiple_rewrites_all_preserve_first_pos() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let a = JsonlAdapter::new(RewriteToy { root: root.clone() });
    let p = root.join("batch.jsonl");

    let l1 = format!("{}\n", json!({"t": "a", "id": "m1", "x": "one", "ts": 1}));
    let l2 = format!("{}\n", json!({"t": "u", "id": "u1", "x": "mid", "ts": 2}));
    let l3 = format!("{}\n", json!({"t": "a", "id": "m1", "x": "two", "ts": 3}));
    let l4 = format!("{}\n", json!({"t": "a", "id": "m1", "x": "three", "ts": 4}));
    std::fs::write(&p, format!("{l1}{l2}{l3}{l4}")).unwrap();

    let out = a.read(&p, Some(&Cursor::default())).unwrap();
    let m1_positions: Vec<Option<u64>> = events(&out).iter().filter(|e| e.id == "m1").map(|e| e.pos).collect();
    assert_eq!(m1_positions, vec![Some(0), Some(0), Some(0)]);

    let hist = a.history(&p, "batch", &HistoryQuery { before: None, limit: 20 }).unwrap();
    let hist_m1 = hist.iter().find(|e| e.id == "m1").unwrap();
    assert_eq!(hist_m1.pos, Some(0));
}

async fn next_matching(rx: &mut Receiver<Arc<Envelope>>, within: Duration, f: impl Fn(&Envelope) -> bool) -> Envelope {
    let deadline = Instant::now() + within;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, rx.recv()).await {
            Ok(Ok(env)) if f(&env) => return (*env).clone(),
            Ok(Ok(_)) => continue,
            other => panic!("no matching envelope within {within:?}: {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_sse_and_http_history_positions_match_for_claude_style_usage_rewrites() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    let p = root.join("claude_like.jsonl");

    let l1 = format!("{}\n", json!({"t": "u", "id": "u1", "x": "hello", "ts": 1000}));
    let l2 =
        format!("{}\n", json!({"t": "claude_block", "id": "a1", "mid": "msg_1", "x": "step1", "out": 5, "ts": 2000}));
    std::fs::write(&p, format!("{l1}{l2}")).unwrap();

    let adapter: Arc<dyn Adapter> = Arc::new(JsonlAdapter::new(RewriteToy { root: root.clone() }));
    let engine = Engine::new(
        vec![adapter],
        EngineOptions {
            cache_path: None,
            usage: false,
            data_dir: None,
            hot_poll: Duration::from_millis(30),
            rescan: Duration::from_secs(60),
            ..Default::default()
        },
    );
    engine.index();
    let (_, mut rx, _) = engine.subscribe(None);
    tokio::spawn(engine.clone().run());
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Append a new user message, then a second block of msg_1 rewriting `msg_1:usage`.
    let l3 = format!("{}\n", json!({"t": "u", "id": "u2", "x": "queued user", "ts": 3000}));
    let l4 =
        format!("{}\n", json!({"t": "claude_block", "id": "a2", "mid": "msg_1", "x": "step2", "out": 20, "ts": 4000}));
    append(&p, &format!("{l3}{l4}"));

    let mut live_pos: HashMap<String, Option<u64>> = HashMap::new();
    for _ in 0..3 {
        let env = next_matching(&mut rx, Duration::from_secs(3), |e| matches!(e, Envelope::Event { .. })).await;
        if let Envelope::Event { event, .. } = env {
            live_pos.insert(event.id, event.pos);
        }
    }

    let hist = engine.history("rtoy:claude_like", &HistoryQuery { before: None, limit: 50 }).unwrap();
    let hist_pos: HashMap<String, Option<u64>> = hist.into_iter().map(|e| (e.id, e.pos)).collect();

    assert_eq!(live_pos.get("u2"), hist_pos.get("u2"));
    assert_eq!(live_pos.get("a2#0"), hist_pos.get("a2#0"));
    assert_eq!(
        live_pos.get("msg_1:usage"),
        hist_pos.get("msg_1:usage"),
        "live SSE rewritten msg_1:usage pos must exactly equal history dedupe_events pos"
    );
    assert_eq!(live_pos["msg_1:usage"], Some(l1.len() as u64));
}

#[test]
fn pos_cache_stays_bounded_and_thread_safe_under_high_volume_stress() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let a = Arc::new(JsonlAdapter::new(RewriteToy { root: root.clone() }));

    // 320 distinct sources to force LRU eviction across sources.
    let mut paths = Vec::new();
    for i in 0..320 {
        let p = root.join(format!("src_{i:03}.jsonl"));
        let l1 = format!("{}\n", json!({"t": "a", "id": format!("m_{i}"), "x": "v1", "ts": 1}));
        std::fs::write(&p, l1).unwrap();
        paths.push(p);
    }

    // Concurrent reads across 8 threads.
    let cursors: Vec<Cursor> = std::thread::scope(|s| {
        let mut hs = Vec::new();
        for chunk in paths.chunks(40) {
            let a = a.clone();
            hs.push(s.spawn(move || chunk.iter().map(|p| a.read(p, None).unwrap().cursor).collect::<Vec<_>>()));
        }
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });

    // Now rewrite `m_0` in `src_000.jsonl` (which was evicted from a 256-source cache):
    // lazy tail seed must still recover first-occurrence pos = 0!
    let l2 = format!("{}\n", json!({"t": "a", "id": "m_0", "x": "v2", "ts": 2}));
    append(&paths[0], &l2);
    let out = a.read(&paths[0], Some(&cursors[0])).unwrap();
    let evs = events(&out);
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].pos, Some(0), "evicted source must still recover first pos on rewrite");

    // High-volume single session (> 5000 unique IDs) + rewrite of a recent ID.
    let big = root.join("big.jsonl");
    let mut content = String::new();
    for i in 0..5000 {
        content.push_str(&format!("{}\n", json!({"t": "u", "id": format!("id_{i}"), "x": "ok", "ts": i})));
    }
    let recent_offset = content.len() as u64;
    content.push_str(&format!("{}\n", json!({"t": "a", "id": "recent_target", "x": "v1", "ts": 5000})));
    std::fs::write(&big, &content).unwrap();

    let c = a.read(&big, None).unwrap().cursor;
    append(&big, &format!("{}\n", json!({"t": "a", "id": "recent_target", "x": "v2", "ts": 5001})));
    let out_big = a.read(&big, Some(&c)).unwrap();
    let ev_big = events(&out_big);
    assert_eq!(ev_big.len(), 1);
    assert_eq!(ev_big[0].pos, Some(recent_offset));
}
