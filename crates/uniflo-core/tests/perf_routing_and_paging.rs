//! Ticket 01 regression & stress tests for `uniflo-core`:
//! - Incremental read routing (`routes`) consistency across `apply`, `remove_source`,
//!   `RescanDone(gone)`, `retire`, `unretire`, `forget_archived`
//! - Strictly monotonic `content_rev` (`session_events_tag`) across shrink/rewrite,
//!   sidecar-only updates, and `retire`/`unretire`, while immune to `apply_live`
//! - Termination of 1024B decode-time pre-truncation (`history_text_budget`)
//! - Single-pass `JsonlAdapter::history_page` exact semantic equivalence
//! - 8,500 sessions + 12 concurrent writers stress under real `Engine`

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uniflo_core::adapter::Batch;
use uniflo_core::cleanup::trash::{DirTrash, NoTrash};
use uniflo_core::cleanup::{Cleanup, CleanupOptions};
use uniflo_core::util::now_ms;
use uniflo_core::{
    Adapter, Cursor, Cx, Engine, EngineOptions, HarnessInfo, HistoryQuery, JsonlAdapter, LineDecoder, LiveSession,
    MetaPatch, ReadOutput, Record, SourceId,
};
use uniflo_schema::cleanup::CleanupStatus;
use uniflo_schema::{Body, Event, Status};

const SCALE_SESSIONS: usize = 8_500;
const WRITER_COUNT: usize = 12;
const UPDATES_PER_WRITER: usize = 16;

// ---------------------------------------------------------------------------
// Toy decoders / adapters for deterministic Seam verification
// ---------------------------------------------------------------------------

struct BudgetToy {
    root: PathBuf,
    budget: Option<usize>,
    live: Arc<Mutex<Option<Vec<LiveSession>>>>,
    decodes: Arc<AtomicUsize>,
    cleanup_enabled: bool,
}

impl LineDecoder for BudgetToy {
    type State = ();

    fn info(&self) -> HarnessInfo {
        HarnessInfo { id: "btoy", name: "BudgetToy" }
    }

    fn roots(&self) -> Vec<PathBuf> {
        vec![self.root.clone()]
    }

    fn is_source(&self, p: &Path) -> bool {
        p.starts_with(&self.root) && p.extension().is_some_and(|e| e == "jsonl" || e == "json")
    }

    fn whole_file(&self, p: &Path) -> bool {
        p.extension().is_some_and(|e| e == "json")
    }

    fn identify(&self, p: &Path) -> Option<SourceId> {
        let stem = p.file_stem()?.to_str()?.to_owned();
        Some(SourceId { id: stem, parent: None })
    }

    fn history_text_budget(&self) -> Option<usize> {
        self.budget
    }

    fn decode(&self, v: &Value, cx: &mut Cx<'_, ()>) {
        self.decodes.fetch_add(1, Ordering::Relaxed);
        if let Some(arr) = v.get("messages").and_then(Value::as_array) {
            for item in arr {
                self.decode_one(item, cx);
            }
            return;
        }
        self.decode_one(v, cx);
    }

    fn live(&self) -> Option<Vec<LiveSession>> {
        self.live.lock().unwrap().clone()
    }

    fn cleanup_targets(&self, src: &Path) -> Option<Vec<PathBuf>> {
        self.cleanup_enabled.then(|| vec![src.to_path_buf()])
    }
}

impl BudgetToy {
    fn decode_one(&self, v: &Value, cx: &mut Cx<'_, ()>) {
        let ts = v.get("ts").and_then(Value::as_i64).unwrap_or(0);
        let id = v.get("id").and_then(Value::as_str).map(str::to_owned);
        let content = v.get("content").and_then(Value::as_str).unwrap_or("").to_owned();
        let body = match v.get("t").and_then(Value::as_str) {
            Some("u") => Body::UserMessage { text: content, synthetic: false },
            Some("a") => Body::AssistantMessage { text: content, model: None },
            Some("end") => Body::TurnEnd { reason: None },
            Some("meta") => {
                if let Some(p) = v.get("parent").and_then(Value::as_str) {
                    cx.meta().parent = Some(p.to_owned());
                }
                if let Some(cwd) = v.get("cwd").and_then(Value::as_str) {
                    cx.meta().cwd = Some(cwd.to_owned());
                }
                return;
            }
            _ => return,
        };
        match id {
            Some(id) => cx.emit(id, ts, body),
            None => cx.emit_at(ts, body),
        };
    }
}

/// Sidecar adapter that can emit an update (Meta + Usage event) WITHOUT changing
/// the underlying file's `(offset, size, mtime_ms)` cursor fields, mirroring
/// Antigravity's WAL-only sidecar refresh.
struct SidecarAdapter {
    src: PathBuf,
    sidecar_rev: Arc<AtomicUsize>,
    live: Arc<Mutex<Option<Vec<LiveSession>>>>,
}

impl Adapter for SidecarAdapter {
    fn info(&self) -> HarnessInfo {
        HarnessInfo { id: "sc", name: "Sidecar" }
    }

    fn roots(&self) -> Vec<PathBuf> {
        vec![self.src.parent().unwrap().to_path_buf()]
    }

    fn source_for(&self, path: &Path) -> Option<PathBuf> {
        (path == self.src).then(|| self.src.clone())
    }

    fn discover(&self) -> Vec<PathBuf> {
        if self.src.exists() { vec![self.src.clone()] } else { Vec::new() }
    }

    fn read(&self, _src: &Path, _cursor: Option<&Cursor>) -> Result<ReadOutput> {
        let rev = self.sidecar_rev.load(Ordering::Acquire);
        let mut batch = Batch::default();
        batch.items.push((
            "s1".into(),
            Record::Meta(MetaPatch { title: Some((1, format!("title-v{rev}"))), ..Default::default() }),
        ));
        batch.items.push((
            "s1".into(),
            Record::Event(Event {
                id: format!("ev-{rev}"),
                session: "sc:s1".into(),
                ts: 1_000 + rev as i64,
                pos: Some(rev as u64),
                partial: false,
                truncated: false,
                body: Body::AssistantMessage { text: format!("body-v{rev}"), model: None },
            }),
        ));
        // Deliberately keep (offset, size, mtime_ms) constant across sidecar updates!
        let cursor = Cursor { offset: 128, size: 128, mtime_ms: 1_700_000_000_000, state: json!(rev) };
        Ok(ReadOutput { cursor, batch, summary: false, reset: false })
    }

    fn history(&self, _src: &Path, _session_id: &str, _q: &HistoryQuery) -> Result<Vec<Event>> {
        let rev = self.sidecar_rev.load(Ordering::Acquire);
        Ok((0..=rev)
            .map(|r| Event {
                id: format!("ev-{r}"),
                session: "sc:s1".into(),
                ts: 1_000 + r as i64,
                pos: Some(r as u64),
                partial: false,
                truncated: false,
                body: Body::AssistantMessage { text: format!("body-v{r}"), model: None },
            })
            .collect())
    }

    fn changed(&self, _src: &Path, cursor: &Cursor) -> bool {
        cursor.state != json!(self.sidecar_rev.load(Ordering::Acquire))
    }

    fn live(&self) -> Option<Vec<LiveSession>> {
        self.live.lock().unwrap().clone()
    }
}

/// Fragment-merging decoder mirroring `Grok` / `Frag` (`page_start` + `finish(_, true)`).
#[derive(Default, Serialize, Deserialize)]
struct FragState {
    open: Option<(u64, String)>,
}

struct FragDecoder {
    root: PathBuf,
    decodes: Arc<AtomicUsize>,
}

impl LineDecoder for FragDecoder {
    type State = FragState;

    fn info(&self) -> HarnessInfo {
        HarnessInfo { id: "frag2", name: "Frag2" }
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

    fn decode(&self, v: &Value, cx: &mut Cx<'_, FragState>) {
        self.decodes.fetch_add(1, Ordering::Relaxed);
        if let Some(f) = v.get("f").and_then(Value::as_str) {
            cx.state.open.get_or_insert_with(|| (cx.pos, String::new())).1.push_str(f);
        } else if v.get("meta").is_some() {
            cx.meta().cwd = Some("/w".into());
        } else if v.get("start").is_some() {
            if let Some((at, text)) = cx.state.open.take() {
                cx.emit(format!("m{at}"), 10, Body::AssistantMessage { text, model: None }).pos = Some(at);
            }
            cx.emit_at(10, Body::UserMessage { text: v["start"].as_str().unwrap_or("").into(), synthetic: false });
        } else if v.get("end").is_some() {
            if let Some((at, text)) = cx.state.open.take() {
                cx.emit(format!("m{at}"), 10, Body::AssistantMessage { text, model: None }).pos = Some(at);
            }
            cx.emit_at(10, Body::TurnEnd { reason: None });
        }
    }

    fn finish(&self, cx: &mut Cx<'_, FragState>, more: bool) {
        if let Some((at, text)) = cx.state.open.clone() {
            let e = cx.emit(format!("m{at}"), 10, Body::AssistantMessage { text, model: None });
            e.pos = Some(at);
            e.partial = !more;
        }
    }

    fn page_start(&self, _prev: &Value, record: &Value) -> bool {
        record.get("start").is_some()
    }
}

/// Bulk synthetic adapter supplying 8,500 static sessions in one discovery pass so
/// high-scale routing tests run fast while holding 8,500 real `Entry`s in `Engine`.
struct BulkStaticAdapter {
    src: PathBuf,
    count: usize,
}

impl Adapter for BulkStaticAdapter {
    fn info(&self) -> HarnessInfo {
        HarnessInfo { id: "bulk", name: "Bulk" }
    }

    fn roots(&self) -> Vec<PathBuf> {
        vec![self.src.parent().unwrap().to_path_buf()]
    }

    fn source_for(&self, path: &Path) -> Option<PathBuf> {
        (path == self.src).then(|| self.src.clone())
    }

    fn discover(&self) -> Vec<PathBuf> {
        vec![self.src.clone()]
    }

    fn read(&self, _src: &Path, cursor: Option<&Cursor>) -> Result<ReadOutput> {
        if let Some(c) = cursor {
            return Ok(ReadOutput { cursor: c.clone(), batch: Batch::default(), summary: false, reset: false });
        }
        let now = now_ms();
        let mut items = Vec::with_capacity(self.count * 2);
        for i in 0..self.count {
            let id = format!("s{i:05}");
            let parent = if i % 17 == 1 { Some(format!("s{:05}", i - 1)) } else { None };
            items.push((
                id.clone(),
                Record::Meta(MetaPatch {
                    parent,
                    title: Some((1, format!("bulk session {i}"))),
                    updated_at: Some(now - (i as i64) * 100),
                    ..Default::default()
                }),
            ));
            items.push((
                id.clone(),
                Record::Event(Event {
                    id: format!("e{i}"),
                    session: format!("bulk:{id}"),
                    ts: now - (i as i64) * 100,
                    pos: Some(0),
                    partial: false,
                    truncated: false,
                    body: Body::TurnEnd { reason: None },
                }),
            ));
        }
        Ok(ReadOutput {
            cursor: Cursor { offset: 1, size: 1, mtime_ms: now, state: Value::Null },
            batch: Batch { items, ..Default::default() },
            summary: true,
            reset: false,
        })
    }

    fn history(&self, _src: &Path, session_id: &str, _q: &HistoryQuery) -> Result<Vec<Event>> {
        Ok(vec![Event {
            id: format!("h-{session_id}"),
            session: format!("bulk:{session_id}"),
            ts: 1,
            pos: Some(0),
            partial: false,
            truncated: false,
            body: Body::AssistantMessage { text: "ok".into(), model: None },
        }])
    }

    fn changed(&self, _src: &Path, _cursor: &Cursor) -> bool {
        false
    }
}

fn jline(v: Value) -> String {
    format!("{v}\n")
}

// ---------------------------------------------------------------------------
// AC-1: content_rev strict monotonicity + immunity to live probes
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn content_rev_is_strictly_monotonic_and_immune_to_live_probes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();

    // Part A: File shrink/rewrite must strictly advance `session_events_tag` (never regress).
    let live_a =
        Arc::new(Mutex::new(Some(vec![LiveSession { id: "shrink".into(), pid: 1001, status: Some(Status::Work) }])));
    let p = root.join("shrink.jsonl");
    let big = jline(json!({"t": "u", "id": "u1", "content": "a".repeat(2000), "ts": 1000}));
    std::fs::write(&p, &big).unwrap();

    let adapter_a: Arc<dyn Adapter> = Arc::new(JsonlAdapter::new(BudgetToy {
        root: root.clone(),
        budget: None,
        live: live_a.clone(),
        decodes: Arc::new(AtomicUsize::new(0)),
        cleanup_enabled: false,
    }));

    // Part B: Sidecar-only update with unchanged `(offset, size, mtime_ms)`.
    let sc_src = dir.path().join("sc.jsonl");
    std::fs::write(&sc_src, "x").unwrap();
    let sc_rev = Arc::new(AtomicUsize::new(0));
    let sc_live =
        Arc::new(Mutex::new(Some(vec![LiveSession { id: "s1".into(), pid: 2002, status: Some(Status::Work) }])));
    let adapter_b: Arc<dyn Adapter> =
        Arc::new(SidecarAdapter { src: sc_src.clone(), sidecar_rev: sc_rev.clone(), live: sc_live.clone() });

    let engine = Engine::new(
        vec![adapter_a, adapter_b],
        EngineOptions {
            cache_path: None,
            data_dir: None,
            usage: false,
            hot_poll: Duration::from_secs(3600),
            live_poll: Duration::from_millis(30),
            rescan: Duration::from_secs(3600),
            ..Default::default()
        },
    );
    engine.index();

    let tag_before_shrink = engine.session_events_tag("btoy:shrink").unwrap();
    let tag_sc_0 = engine.session_events_tag("sc:s1").unwrap();

    // Rewrite file SHORTER than original so size & offset both shrink.
    let small = jline(json!({"t": "u", "id": "u1", "content": "tiny", "ts": 2000}));
    assert!(small.len() < big.len());
    std::fs::write(&p, &small).unwrap();
    engine.notify_path(p.clone()).await;

    let tag_after_shrink = engine.session_events_tag("btoy:shrink").unwrap();
    assert!(
        tag_after_shrink > tag_before_shrink,
        "file shrink/rewrite must strictly advance session_events_tag ({tag_before_shrink:?} -> {tag_after_shrink:?})"
    );

    // Sidecar-only update (identical cursor offset/size/mtime_ms) must advance tag.
    sc_rev.store(1, Ordering::Release);
    engine.notify_path(sc_src.clone()).await;
    let tag_sc_1 = engine.session_events_tag("sc:s1").unwrap();
    assert!(
        tag_sc_1 > tag_sc_0,
        "sidecar update with unchanged file cursor must strictly advance session_events_tag ({tag_sc_0:?} -> {tag_sc_1:?})"
    );

    // Live probe status flip (Work -> Idle / pid gone) must NOT bump session_events_tag.
    let run_handle = tokio::spawn(engine.clone().run());
    *live_a.lock().unwrap() = Some(Vec::new());
    *sc_live.lock().unwrap() = Some(Vec::new());
    let deadline = Instant::now() + Duration::from_secs(3);
    while engine.session("btoy:shrink").unwrap().pid.is_some() || engine.session("sc:s1").unwrap().pid.is_some() {
        assert!(Instant::now() < deadline, "live probe exit did not apply");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        engine.session_events_tag("btoy:shrink").unwrap(),
        tag_after_shrink,
        "live probe must NOT bust session_events_tag"
    );
    assert_eq!(engine.session_events_tag("sc:s1").unwrap(), tag_sc_1, "live probe must NOT bust session_events_tag");
    run_handle.abort();
    let _ = run_handle.await;
}

// ---------------------------------------------------------------------------
// AC-1: Archive lifecycle (retire / unretire / forget_archived) & RescanDone(gone)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_lifecycle_and_rescan_gone_keep_routes_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let data_dir = dir.path().join("data");
    let trash_dir = dir.path().join("trash");
    std::fs::create_dir_all(&root).unwrap();

    let old_ts = now_ms() - 3_600_000;
    let p_retire = root.join("retire_me.jsonl");
    let p_fail = root.join("unretire_me.jsonl");
    let p_gone = root.join("rescan_gone.jsonl");
    for (p, label) in [(&p_retire, "retire"), (&p_fail, "unretire"), (&p_gone, "gone")] {
        let body = format!(
            "{}{}",
            jline(json!({"t": "u", "id": "u1", "content": format!("hello {label}"), "ts": old_ts})),
            jline(json!({"t": "end", "ts": old_ts + 10})),
        );
        std::fs::write(p, body).unwrap();
    }

    let adapter: Arc<dyn Adapter> = Arc::new(JsonlAdapter::new(BudgetToy {
        root: root.clone(),
        budget: None,
        live: Arc::new(Mutex::new(None)),
        decodes: Arc::new(AtomicUsize::new(0)),
        cleanup_enabled: true,
    }));
    let engine = Engine::new(
        vec![adapter],
        EngineOptions {
            cache_path: None,
            data_dir: Some(data_dir),
            usage: false,
            hot_poll: Duration::from_secs(3600),
            live_poll: Duration::from_secs(3600),
            rescan: Duration::from_millis(80),
            ..Default::default()
        },
    );
    engine.index();

    // 1) `retire` via Cleanup::execute(DirTrash): routes must switch to archive & advance tag.
    let tag_pre_retire = engine.session_events_tag("btoy:retire_me").unwrap();
    let cleanup = Cleanup::new(
        engine.clone(),
        CleanupOptions { trash: Arc::new(DirTrash(trash_dir)), plan_ttl: Duration::from_secs(60) },
    )
    .unwrap();
    let plan = cleanup.plan(&["btoy:retire_me".into()]);
    assert!(plan.sessions[0].eligible, "expected eligible: {:?}", plan.sessions[0]);
    let report = cleanup.execute(&plan.plan_id).unwrap();
    assert_eq!(report.results[0].status, CleanupStatus::Archived);
    assert!(!p_retire.exists(), "source must have moved to DirTrash");

    assert!(engine.session_exists_fast("btoy:retire_me"));
    let tag_post_retire = engine.session_events_tag("btoy:retire_me").unwrap();
    assert!(
        tag_post_retire > tag_pre_retire,
        "retire must strictly advance session_events_tag, never reset to 0 ({tag_pre_retire:?} -> {tag_post_retire:?})"
    );
    let (archived_evs, _) = engine.history_page("btoy:retire_me", &HistoryQuery { before: None, limit: 10 }).unwrap();
    assert_eq!(archived_evs.len(), 2, "history_page must read from archive after retire");
    let archived_hist = engine.history("btoy:retire_me", &HistoryQuery { before: None, limit: 10 }).unwrap();
    assert_eq!(archived_hist.len(), 2, "history must read from archive after retire");

    // 2) `unretire` via failing Trash (NoTrash): tag must still advance monotonically and read live file.
    let tag_pre_unretire = engine.session_events_tag("btoy:unretire_me").unwrap();
    let failing_cleanup = Cleanup::new(
        engine.clone(),
        CleanupOptions {
            trash: Arc::new(NoTrash("simulated trash failure".into())),
            plan_ttl: Duration::from_secs(60),
        },
    )
    .unwrap();
    let plan2 = failing_cleanup.plan(&["btoy:unretire_me".into()]);
    let report2 = failing_cleanup.execute(&plan2.plan_id).unwrap();
    assert_eq!(report2.results[0].status, CleanupStatus::Failed);
    let tag_post_unretire = engine.session_events_tag("btoy:unretire_me").unwrap();
    assert!(
        tag_post_unretire > tag_pre_unretire,
        "unretire must keep session_events_tag strictly monotonic ({tag_pre_unretire:?} -> {tag_post_unretire:?})"
    );
    let (live_evs, _) = engine.history_page("btoy:unretire_me", &HistoryQuery { before: None, limit: 10 }).unwrap();
    assert_eq!(live_evs.len(), 2);

    // 3) `forget_archived` via remove_archive: routes must remove the deleted archive key.
    cleanup.remove_archive("btoy:retire_me").unwrap().expect("archive existed");
    assert!(!engine.session_exists_fast("btoy:retire_me"), "forget_archived must remove route");
    assert!(engine.session_events_tag("btoy:retire_me").is_none());
    assert!(engine.history_page("btoy:retire_me", &HistoryQuery { before: None, limit: 10 }).is_err());

    // 4) `RescanDone(gone)`: remove file BEFORE Engine::run starts so rescan catches it as `gone`.
    std::fs::remove_file(&p_gone).unwrap();
    let run_handle = tokio::spawn(engine.clone().run());
    let deadline = Instant::now() + Duration::from_secs(3);
    while engine.session("btoy:rescan_gone").is_some() {
        assert!(Instant::now() < deadline, "rescan did not drop deleted source");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !engine.session_exists_fast("btoy:rescan_gone"),
        "RescanDone(gone) must remove deleted session from routes"
    );
    assert!(engine.session_events_tag("btoy:rescan_gone").is_none());
    run_handle.abort();
    let _ = run_handle.await;
}

// ---------------------------------------------------------------------------
// AC-3: 1024B decode-time pre-truncation removed
// ---------------------------------------------------------------------------

#[test]
fn history_and_history_page_never_pretruncate_with_1024_budget() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();

    let payload = format!(
        "<USER_REQUEST>\n{}\n中文多字节校验🙂{}\nCompleted At: 2026-12-25T05:00:00Z",
        "A".repeat(20_000),
        "B".repeat(20_000),
    );
    assert!(payload.len() > 40_000);
    let p = root.join("long.jsonl");
    std::fs::write(&p, jline(json!({"t": "u", "id": "u1", "content": payload, "ts": 1000}))).unwrap();

    let adapter = Arc::new(JsonlAdapter::new(BudgetToy {
        root: root.clone(),
        budget: Some(1024),
        live: Arc::new(Mutex::new(None)),
        decodes: Arc::new(AtomicUsize::new(0)),
        cleanup_enabled: false,
    }));

    let hist = adapter.history(&p, "long", &HistoryQuery { before: None, limit: 10 }).unwrap();
    assert_eq!(hist.len(), 1);
    match &hist[0].body {
        Body::UserMessage { text, .. } => {
            assert_eq!(text.len(), payload.len(), "JsonlAdapter::history must NOT apply 1024B pre-truncation");
            assert!(text.starts_with("<USER_REQUEST>"));
            assert!(text.ends_with("Completed At: 2026-12-25T05:00:00Z"));
        }
        other => panic!("unexpected body: {other:?}"),
    }

    let engine = Engine::new(
        vec![adapter],
        EngineOptions { cache_path: None, data_dir: None, usage: false, ..Default::default() },
    );
    engine.index();
    let (page, next) = engine.history_page("btoy:long", &HistoryQuery { before: None, limit: 10 }).unwrap();
    assert!(next.is_none());
    assert_eq!(page.len(), 1);
    match &page[0].body {
        Body::UserMessage { text, .. } => assert_eq!(*text, payload),
        other => panic!("unexpected body: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// AC-3: Single-pass history_page & edge-case semantic equivalence
// ---------------------------------------------------------------------------

#[test]
fn history_page_single_pass_and_edge_case_equivalence() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();

    // 1) whole_file JSON: history_page must decode the whole JSON file ONCE (not twice!).
    let whole_decodes = Arc::new(AtomicUsize::new(0));
    let whole_path = root.join("whole.json");
    let msgs: Vec<Value> =
        (0..12).map(|i| json!({"t": "u", "id": format!("w{i}"), "content": format!("m{i}"), "ts": i + 1})).collect();
    std::fs::write(&whole_path, json!({"messages": msgs}).to_string()).unwrap();

    // 2) Normal JSONL with leading meta, blank line, bad JSON, and rewrite dedupe.
    let prefix_path = root.join("prefix.jsonl");
    let mut prefix_body = String::new();
    prefix_body.push_str(&jline(json!({"t": "meta", "cwd": "/w"})));
    prefix_body.push_str("\nnot-valid-json\n");
    prefix_body.push_str(&jline(json!({"t": "a", "id": "m1", "content": "v1", "ts": 10})));
    prefix_body.push_str(&jline(json!({"t": "u", "id": "u1", "content": "q1", "ts": 20})));
    prefix_body.push_str(&jline(json!({"t": "a", "id": "m1", "content": "v2", "ts": 30})));
    prefix_body.push_str(&jline(json!({"t": "u", "id": "u2", "content": "q2", "ts": 40})));
    std::fs::write(&prefix_path, &prefix_body).unwrap();

    let toy_adapter: Arc<dyn Adapter> = Arc::new(JsonlAdapter::new(BudgetToy {
        root: root.clone(),
        budget: None,
        live: Arc::new(Mutex::new(None)),
        decodes: whole_decodes.clone(),
        cleanup_enabled: false,
    }));

    // 3) Frag decoder with fragment runs, meta prefix, and unclosed fragment before page boundary.
    let frag_root = dir.path().join("frag");
    std::fs::create_dir_all(&frag_root).unwrap();
    let frag_path = frag_root.join("f1.jsonl");
    let mut frag_body = String::new();
    frag_body.push_str(&jline(json!({"meta": 1})));
    frag_body.push_str(&jline(json!({"f": "orphan-before-start"})));
    frag_body.push_str(&jline(json!({"start": "turn1"})));
    frag_body.push_str(&jline(json!({"f": "a1 "})));
    frag_body.push_str(&jline(json!({"f": "a2"})));
    frag_body.push_str(&jline(json!({"end": 1})));
    frag_body.push_str(&jline(json!({"start": "turn2"})));
    frag_body.push_str(&jline(json!({"f": "b1 "})));
    frag_body.push_str(&jline(json!({"f": "b2"})));
    frag_body.push_str(&jline(json!({"end": 1})));
    std::fs::write(&frag_path, &frag_body).unwrap();

    let frag_decodes = Arc::new(AtomicUsize::new(0));
    let frag_adapter: Arc<dyn Adapter> =
        Arc::new(JsonlAdapter::new(FragDecoder { root: frag_root, decodes: frag_decodes }));

    let engine = Engine::new(
        vec![toy_adapter, frag_adapter],
        EngineOptions { cache_path: None, data_dir: None, usage: false, ..Default::default() },
    );
    engine.index();

    // Verify whole_file single decode (1 call, NOT 2).
    whole_decodes.store(0, Ordering::SeqCst);
    let (page, next) = engine.history_page("btoy:whole", &HistoryQuery { before: None, limit: 5 }).unwrap();
    assert_eq!(page.len(), 5);
    assert_eq!(next, page[0].pos);
    assert_eq!(
        whole_decodes.load(Ordering::SeqCst),
        1,
        "whole_file history_page must read and decode the file only once"
    );

    // Verify prefix file: paging all the way to the first event terminates cleanly with next_before == None
    // despite non-zero pos caused by meta/blank/bad lines before it.
    let mut before = None;
    let mut collected = Vec::new();
    loop {
        let (p, next) = engine.history_page("btoy:prefix", &HistoryQuery { before, limit: 2 }).unwrap();
        assert!(!p.is_empty());
        collected.splice(0..0, p);
        match next {
            Some(b) => before = Some(b),
            None => break,
        }
    }
    assert!(collected[0].pos.unwrap() > 0, "first event is after meta/blank/bad prefix");
    // Final page reached first event; next_before MUST be None even though pos > 0.
    let (tail, next_none) = engine.history_page("btoy:prefix", &HistoryQuery { before: None, limit: 10 }).unwrap();
    assert_eq!(next_none, None, "meta/blank/bad prefix before first event must produce next_before=None");
    assert_eq!(tail.len(), 3, "m1 deduped + u1 + u2");

    // Verify Frag decoder: paging backwards with limit=1 must detect the unclosed orphan fragment
    // before `start: turn1` via `finish(_, true)` and reconstruct the exact full-file event set.
    let full = engine.history("frag2:f1", &HistoryQuery { before: None, limit: 100 }).unwrap();
    let mut paged = Vec::new();
    let mut before = None;
    for _ in 0..20 {
        let (p, next) = engine.history_page("frag2:f1", &HistoryQuery { before, limit: 1 }).unwrap();
        assert!(!p.is_empty());
        paged.splice(0..0, p);
        match next {
            Some(b) => before = Some(b),
            None => break,
        }
    }
    let norm = |evs: &[Event]| -> BTreeMap<String, (Option<u64>, String)> {
        evs.iter()
            .map(|e| {
                let s = match &e.body {
                    Body::UserMessage { text, .. } | Body::AssistantMessage { text, .. } => text.clone(),
                    _ => e.body.kind().to_owned(),
                };
                (e.id.clone(), (e.pos, s))
            })
            .collect()
    };
    assert_eq!(norm(&paged), norm(&full), "Frag history_page must match full decode including orphan fragment");
}

// ---------------------------------------------------------------------------
// AC-1: 8,500 sessions + 12 concurrent high-frequency writers scale stress
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn scale_8500_sessions_12_concurrent_writers_routing_stress() {
    let dir = tempfile::tempdir().unwrap();
    let bulk_src = dir.path().join("bulk.dat");
    std::fs::write(&bulk_src, "ok").unwrap();
    let live_root = dir.path().join("live");
    std::fs::create_dir_all(&live_root).unwrap();

    let mut writer_paths = Vec::with_capacity(WRITER_COUNT);
    for w in 0..WRITER_COUNT {
        let p = live_root.join(format!("w{w:02}.jsonl"));
        std::fs::write(&p, jline(json!({"t": "u", "id": "u0", "content": format!("init-{w}"), "ts": now_ms()})))
            .unwrap();
        writer_paths.push(p);
    }

    let adapters: Vec<Arc<dyn Adapter>> = vec![
        Arc::new(BulkStaticAdapter { src: bulk_src, count: SCALE_SESSIONS }),
        Arc::new(JsonlAdapter::new(BudgetToy {
            root: live_root,
            budget: None,
            live: Arc::new(Mutex::new(None)),
            decodes: Arc::new(AtomicUsize::new(0)),
            cleanup_enabled: false,
        })),
    ];
    let engine = Engine::new(
        adapters,
        EngineOptions {
            cache_path: None,
            data_dir: None,
            usage: false,
            hot_poll: Duration::from_secs(3600),
            live_poll: Duration::from_secs(3600),
            rescan: Duration::from_secs(3600),
            ..Default::default()
        },
    );
    let report = engine.index();
    assert_eq!(report.sessions, SCALE_SESSIONS + WRITER_COUNT);

    // Measure 12 concurrent writers firing 16 updates each (192 applies over 8,512 sessions)
    // while 8 concurrent readers hammer routes + history_page + session_arc.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut readers = Vec::new();
    for r in 0..8 {
        let eng = engine.clone();
        let stop = stop.clone();
        readers.push(tokio::spawn(async move {
            let mut lats = Vec::new();
            let key = format!("btoy:w{:02}", r % WRITER_COUNT);
            while !stop.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                assert!(eng.session_exists_fast(&key));
                assert!(eng.session_events_tag(&key).is_some());
                assert!(eng.session_arc(&key).is_some());
                let (evs, _) = eng.history_page(&key, &HistoryQuery { before: None, limit: 20 }).unwrap();
                assert!(!evs.is_empty());
                lats.push(t0.elapsed());
                tokio::task::yield_now().await;
            }
            lats
        }));
    }

    let t0 = Instant::now();
    let mut writers = Vec::new();
    for (w, p) in writer_paths.iter().cloned().enumerate() {
        let eng = engine.clone();
        writers.push(tokio::spawn(async move {
            let mut prev_tag = eng.session_events_tag(&format!("btoy:w{w:02}")).unwrap();
            for step in 1..=UPDATES_PER_WRITER {
                let line = jline(json!({
                    "t": "a",
                    "id": format!("a{step}"),
                    "content": format!("msg-{w}-{step}"),
                    "ts": now_ms() + step as i64
                }));
                let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
                f.write_all(line.as_bytes()).unwrap();
                eng.notify_path(p.clone()).await;
                let tag = eng.session_events_tag(&format!("btoy:w{w:02}")).unwrap();
                assert!(tag > prev_tag, "writer {w} step {step} tag did not advance: {prev_tag:?} -> {tag:?}");
                prev_tag = tag;
            }
        }));
    }
    for h in writers {
        h.await.unwrap();
    }
    let write_elapsed = t0.elapsed();
    stop.store(true, Ordering::Relaxed);

    let mut all_lats = Vec::new();
    for h in readers {
        all_lats.extend(h.await.unwrap());
    }
    all_lats.sort();
    let p95 = all_lats[all_lats.len() * 95 / 100];
    eprintln!(
        "8512 sessions x {} total applies: writers={write_elapsed:?}, reader_ops={}, reader_p95={p95:?}",
        WRITER_COUNT * UPDATES_PER_WRITER,
        all_lats.len()
    );
    // O(N) refresh_routes at 8,500 sessions x 192 applies rebuilds 1.6M HashMap entries under
    // exclusive write locks; incremental O(k) routing keeps p95 well under 50ms even in debug builds.
    assert!(p95 < Duration::from_millis(100), "reader p95 too high under 8500-session write load: {p95:?}");
}

// ---------------------------------------------------------------------------
// AC-3: `LineDecoder::{estimate_events, prepare_batch}` & `Adapter::history_page`
// ---------------------------------------------------------------------------

#[test]
fn line_decoder_estimate_events_eliminates_double_decode_and_prepare_batch_batches_reads() {
    struct BatchingDecoder {
        root: PathBuf,
        decodes: Arc<AtomicUsize>,
        estimates: Arc<AtomicUsize>,
        batch_sizes: Arc<Mutex<Vec<usize>>>,
    }

    impl LineDecoder for BatchingDecoder {
        type State = ();

        fn info(&self) -> HarnessInfo {
            HarnessInfo { id: "bdec", name: "BatchingDecoder" }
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

        fn estimate_events(&self, record: &Value) -> Option<usize> {
            self.estimates.fetch_add(1, Ordering::Relaxed);
            match record.get("t").and_then(Value::as_str) {
                Some("u" | "a") => Some(1),
                _ => Some(0),
            }
        }

        fn prepare_batch(&self, _src: &Path, records: &[&Value]) {
            self.batch_sizes.lock().unwrap().push(records.len());
        }

        fn decode(&self, v: &Value, cx: &mut Cx<'_, ()>) {
            self.decodes.fetch_add(1, Ordering::Relaxed);
            let ts = v.get("ts").and_then(Value::as_i64).unwrap_or(0);
            let content = v.get("content").and_then(Value::as_str).unwrap_or("").to_owned();
            match v.get("t").and_then(Value::as_str) {
                Some("u") => {
                    cx.emit_at(ts, Body::UserMessage { text: content, synthetic: false });
                }
                Some("a") => {
                    cx.emit_at(ts, Body::AssistantMessage { text: content, model: None });
                }
                _ => {}
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    let p = root.join("batch.jsonl");
    // 600 lines (> 2 x 256 batch size) with meta lines interspersed.
    let mut body = String::new();
    for i in 0..600 {
        if i % 10 == 0 {
            body.push_str(&jline(json!({"t": "meta", "ts": i})));
        } else {
            body.push_str(&jline(
                json!({"t": if i % 2 == 0 { "u" } else { "a" }, "content": format!("m{i}"), "ts": i}),
            ));
        }
    }
    std::fs::write(&p, &body).unwrap();

    let decodes = Arc::new(AtomicUsize::new(0));
    let estimates = Arc::new(AtomicUsize::new(0));
    let batch_sizes = Arc::new(Mutex::new(Vec::new()));
    let adapter = JsonlAdapter::new(BatchingDecoder {
        root: root.clone(),
        decodes: decodes.clone(),
        estimates: estimates.clone(),
        batch_sizes: batch_sizes.clone(),
    });

    // 1) `history_page` with limit=20: must call `estimate_events` during backward scan + boundary
    // probe, invoke `prepare_batch` ONCE for the page, and call `decode` ONLY ONCE per included
    // line (zero double-decode!).
    let (page, next) = adapter.history_page(&p, "batch", &HistoryQuery { before: None, limit: 20 }).unwrap();
    assert_eq!(page.len(), 20);
    assert_eq!(next, page[0].pos);
    let page_batches = std::mem::take(&mut *batch_sizes.lock().unwrap());
    assert_eq!(page_batches.len(), 1, "history_page must call prepare_batch once for the page");
    assert_eq!(
        decodes.load(Ordering::SeqCst),
        page_batches[0],
        "with estimate_events, decode must run exactly once per line in the page (zero double-decode)"
    );
    assert!(estimates.load(Ordering::SeqCst) > page_batches[0]);

    // 2) `read_all` over 600 lines: must invoke `prepare_batch` in bounded chunks (256 + 256 + 88).
    decodes.store(0, Ordering::SeqCst);
    let mut total_recs = 0usize;
    adapter.read_all(&p, &[], &mut |_, _| total_recs += 1).unwrap();
    let scan_batches = std::mem::take(&mut *batch_sizes.lock().unwrap());
    assert_eq!(scan_batches, vec![256, 256, 88], "read_all must batch prepare_batch by DECODE_PREFETCH_BATCH_LINES");
    assert_eq!(decodes.load(Ordering::SeqCst), 600);
    assert_eq!(total_recs, 540);
}

// ---------------------------------------------------------------------------
// AC-2: `ParentIndex` direct invariants (reparent, last-child removal, tick)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parent_index_tracks_reparent_last_child_removal_and_tick_transitions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    let now = now_ms();

    let p_r1 = root.join("r1.jsonl");
    let p_r2 = root.join("r2.jsonl");
    let p_kid = root.join("kid.jsonl");
    std::fs::write(&p_r1, jline(json!({"t": "u", "content": "r1", "ts": now - 10_000}))).unwrap();
    std::fs::write(&p_r2, jline(json!({"t": "u", "content": "r2", "ts": now - 10_000}))).unwrap();
    std::fs::write(
        &p_kid,
        format!(
            "{}{}",
            jline(json!({"t": "meta", "parent": "r1"})),
            jline(json!({"t": "u", "content": "kid", "ts": now - 100})),
        ),
    )
    .unwrap();

    let adapter: Arc<dyn Adapter> = Arc::new(JsonlAdapter::new(BudgetToy {
        root: root.clone(),
        budget: None,
        live: Arc::new(Mutex::new(None)),
        decodes: Arc::new(AtomicUsize::new(0)),
        cleanup_enabled: false,
    }));
    let engine = Engine::new(
        vec![adapter],
        EngineOptions {
            cache_path: None,
            data_dir: None,
            usage: false,
            stale_after: Duration::from_millis(50),
            settle_after: Duration::from_millis(50),
            hot_poll: Duration::from_secs(3600),
            live_poll: Duration::from_secs(3600),
            rescan: Duration::from_secs(3600),
            ..Default::default()
        },
    );
    engine.index();

    let (rev_r1_0, kids_r1_0) = engine.children_for_parent("btoy:r1");
    assert_eq!(kids_r1_0.len(), 1);
    assert_eq!(kids_r1_0[0].key, "btoy:kid");
    let rev_r2_0 = engine.parent_rev("btoy:r2");
    assert_eq!(rev_r2_0, 0);

    // Reparent `kid` from `r1` -> `r2`: BOTH parents advance rev monotonically; r1 becomes empty
    // with `rev_r1_1 > rev_r1_0` (never resets to 0!).
    {
        let mut f = std::fs::OpenOptions::new().append(true).open(&p_kid).unwrap();
        f.write_all(jline(json!({"t": "meta", "parent": "r2"})).as_bytes()).unwrap();
    }
    engine.notify_path(p_kid.clone()).await;

    let (rev_r1_1, kids_r1_1) = engine.children_for_parent("btoy:r1");
    let (rev_r2_1, kids_r2_1) = engine.children_for_parent("btoy:r2");
    assert!(kids_r1_1.is_empty());
    assert!(rev_r1_1 > rev_r1_0, "removing last child must advance parent_rev, never reset ({rev_r1_0} -> {rev_r1_1})");
    assert_eq!(kids_r2_1.len(), 1);
    assert_eq!(kids_r2_1[0].key, "btoy:kid");
    assert!(rev_r2_1 > rev_r2_0);

    // Trigger a live `tick()` staleness transition (`Work -> Idle (stale)`) on `kid` and verify
    // `ParentIndex` reflects the updated child status & advances `parent_rev`, while `content_rev`
    // (`session_events_tag`) stays untouched.
    let ev_tag_before_tick = engine.session_events_tag("btoy:kid").unwrap();
    {
        let mut f = std::fs::OpenOptions::new().append(true).open(&p_kid).unwrap();
        f.write_all(jline(json!({"t": "u", "content": "working now", "ts": now_ms()})).as_bytes()).unwrap();
    }
    engine.notify_path(p_kid.clone()).await;
    let ev_tag_work = engine.session_events_tag("btoy:kid").unwrap();
    assert!(ev_tag_work > ev_tag_before_tick);
    let (rev_r2_work, kids_work) = engine.children_for_parent("btoy:r2");
    assert_eq!(kids_work[0].status, Status::Work);

    let run_handle = tokio::spawn(engine.clone().run());
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let (rev_now, kids_now) = engine.children_for_parent("btoy:r2");
        if rev_now > rev_r2_work && kids_now.len() == 1 && kids_now[0].status == Status::Idle {
            assert_eq!(kids_now[0].status_reason.as_deref(), Some("stale"));
            break;
        }
        assert!(Instant::now() < deadline, "tick() staleness transition did not update ParentIndex");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        engine.session_events_tag("btoy:kid").unwrap(),
        ev_tag_work,
        "tick() staleness transition must NOT bust session_events_tag"
    );
    run_handle.abort();
    let _ = run_handle.await;

    // Remove `kid` completely: r2 becomes empty with strictly higher rev.
    let rev_r2_before_rm = engine.parent_rev("btoy:r2");
    std::fs::remove_file(&p_kid).unwrap();
    engine.notify_path(p_kid).await;
    let (rev_r2_2, kids_r2_2) = engine.children_for_parent("btoy:r2");
    assert!(kids_r2_2.is_empty());
    assert!(rev_r2_2 > rev_r2_before_rm);
}
