//! Deterministic regression & concurrency stress tests for UNIFLO-01:
//! `Engine::run()` must never freeze live SSE event emission while `rescan()`,
//! `save_cache()`, or another slow source `read()` is running.

use anyhow::Result;
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::Receiver;
use uniflo_core::adapter::Batch;
use uniflo_core::{
    Adapter, Cursor, Cx, Engine, EngineOptions, HarnessInfo, HistoryQuery, JsonlAdapter, LineDecoder, ReadOutput,
    Record, SourceId,
};
use uniflo_schema::{Body, Envelope, Event};

struct FastToy {
    root: PathBuf,
}

impl LineDecoder for FastToy {
    type State = ();

    fn info(&self) -> HarnessInfo {
        HarnessInfo { id: "fast", name: "FastToy" }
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
        let ts = v["ts"].as_i64().unwrap_or(0);
        let text = v["x"].as_str().unwrap_or("").to_owned();
        cx.emit_at(ts, Body::AssistantMessage { text, model: None });
    }
}

/// Deterministic barrier gate so tests block `discover()` or `read()` without relying on sleeps.
#[derive(Default)]
struct Gate {
    mu: Mutex<(usize, bool)>,
    cv: Condvar,
}

impl Gate {
    fn enter_and_wait(&self, max_wait: Duration) {
        let mut st = self.mu.lock().unwrap();
        st.0 += 1;
        self.cv.notify_all();
        let deadline = Instant::now() + max_wait;
        while !st.1 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let (guard, _) = self.cv.wait_timeout(st, left).unwrap();
            st = guard;
        }
    }

    fn wait_entered(&self, min_count: usize, max_wait: Duration) -> bool {
        let mut st = self.mu.lock().unwrap();
        let deadline = Instant::now() + max_wait;
        while st.0 < min_count {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let (guard, _) = self.cv.wait_timeout(st, left).unwrap();
            st = guard;
        }
        true
    }

    fn release(&self) {
        let mut st = self.mu.lock().unwrap();
        st.1 = true;
        self.cv.notify_all();
    }
}

/// Adapter whose `discover()` blocks on `discover_gate` after `arm_discover` is enabled.
struct SlowRescanAdapter {
    root: PathBuf,
    arm_discover: Arc<AtomicBool>,
    discover_gate: Arc<Gate>,
}

impl Adapter for SlowRescanAdapter {
    fn info(&self) -> HarnessInfo {
        HarnessInfo { id: "slowrescan", name: "SlowRescan" }
    }

    fn roots(&self) -> Vec<PathBuf> {
        vec![self.root.clone()]
    }

    fn source_for(&self, path: &Path) -> Option<PathBuf> {
        (path.starts_with(&self.root) && path.extension().is_some_and(|e| e == "slow")).then(|| path.to_path_buf())
    }

    fn discover(&self) -> Vec<PathBuf> {
        if self.arm_discover.load(Ordering::Acquire) {
            self.discover_gate.enter_and_wait(Duration::from_secs(5));
        }
        std::fs::read_dir(&self.root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| self.source_for(p).is_some())
            .collect()
    }

    fn read(&self, src: &Path, _cursor: Option<&Cursor>) -> Result<ReadOutput> {
        let md = std::fs::metadata(src)?;
        let id = src.file_stem().and_then(|s| s.to_str()).unwrap_or("s").to_owned();
        let ev = Event {
            id: format!("ev-{id}"),
            session: format!("slowrescan:{id}"),
            ts: uniflo_core::util::now_ms(),
            pos: Some(0),
            partial: false,
            truncated: false,
            body: Body::UserMessage { text: "from rescan".into(), synthetic: false },
        };
        Ok(ReadOutput {
            cursor: Cursor { offset: md.len(), size: md.len(), mtime_ms: 1, state: Value::Null },
            batch: Batch { items: vec![(id, Record::Event(ev))], ..Default::default() },
            summary: false,
            reset: false,
        })
    }

    fn history(&self, _src: &Path, _session_id: &str, _q: &HistoryQuery) -> Result<Vec<Event>> {
        Ok(Vec::new())
    }
}

/// Adapter whose `read()` blocks on `read_gate` and verifies max concurrent reads per source == 1.
struct SlowReadAdapter {
    root: PathBuf,
    arm_read: Arc<AtomicBool>,
    read_gate: Arc<Gate>,
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
    read_calls: Arc<AtomicUsize>,
}

impl Adapter for SlowReadAdapter {
    fn info(&self) -> HarnessInfo {
        HarnessInfo { id: "slowread", name: "SlowRead" }
    }

    fn roots(&self) -> Vec<PathBuf> {
        vec![self.root.clone()]
    }

    fn source_for(&self, path: &Path) -> Option<PathBuf> {
        (path.starts_with(&self.root) && path.extension().is_some_and(|e| e == "slow")).then(|| path.to_path_buf())
    }

    fn discover(&self) -> Vec<PathBuf> {
        std::fs::read_dir(&self.root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| self.source_for(p).is_some())
            .collect()
    }

    fn read(&self, src: &Path, _cursor: Option<&Cursor>) -> Result<ReadOutput> {
        let cur = self.in_flight.fetch_add(1, Ordering::AcqRel) + 1;
        self.max_in_flight.fetch_max(cur, Ordering::AcqRel);
        let call = self.read_calls.fetch_add(1, Ordering::AcqRel) + 1;

        if self.arm_read.load(Ordering::Acquire) {
            self.read_gate.enter_and_wait(Duration::from_secs(5));
        }

        let md = std::fs::metadata(src)?;
        let id = src.file_stem().and_then(|s| s.to_str()).unwrap_or("slow").to_owned();
        let ev = Event {
            id: format!("slow-{call}"),
            session: format!("slowread:{id}"),
            ts: uniflo_core::util::now_ms(),
            pos: Some(call as u64),
            partial: false,
            truncated: false,
            body: Body::AssistantMessage { text: format!("slow-{call}"), model: None },
        };

        self.in_flight.fetch_sub(1, Ordering::AcqRel);
        Ok(ReadOutput {
            cursor: Cursor { offset: md.len(), size: md.len(), mtime_ms: call as i64, state: Value::Null },
            batch: Batch { items: vec![(id, Record::Event(ev))], ..Default::default() },
            summary: false,
            reset: false,
        })
    }

    fn history(&self, _src: &Path, _session_id: &str, _q: &HistoryQuery) -> Result<Vec<Event>> {
        Ok(Vec::new())
    }
}

fn append_fast(p: &Path, text: &str) {
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p).unwrap();
    let ts = uniflo_core::util::now_ms();
    writeln!(f, "{{\"x\":\"{text}\",\"ts\":{ts}}}").unwrap();
    f.sync_all().unwrap();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_events_are_not_blocked_by_slow_rescan() {
    let dir = tempfile::tempdir().unwrap();
    let fast_root = dir.path().join("fast");
    let slow_root = dir.path().join("slow");
    std::fs::create_dir_all(&fast_root).unwrap();
    std::fs::create_dir_all(&slow_root).unwrap();

    let fast_file = fast_root.join("live.jsonl");
    append_fast(&fast_file, "initial");

    let arm_discover = Arc::new(AtomicBool::new(false));
    let discover_gate = Arc::new(Gate::default());

    let fast_adapter: Arc<dyn Adapter> = Arc::new(JsonlAdapter::new(FastToy { root: fast_root.clone() }));
    let slow_adapter: Arc<dyn Adapter> = Arc::new(SlowRescanAdapter {
        root: slow_root.clone(),
        arm_discover: arm_discover.clone(),
        discover_gate: discover_gate.clone(),
    });

    let engine = Engine::new(
        vec![fast_adapter, slow_adapter],
        EngineOptions {
            cache_path: None,
            usage: false,
            data_dir: None,
            hot_poll: Duration::from_millis(30),
            rescan: Duration::from_millis(120),
            ..Default::default()
        },
    );
    engine.index();
    arm_discover.store(true, Ordering::Release);

    let (_, mut rx, _) = engine.subscribe(None);
    tokio::spawn(engine.clone().run());

    // Wait deterministically until background rescan is actively blocked inside `discover()`.
    let gate_wait = discover_gate.clone();
    let entered = tokio::task::spawn_blocking(move || gate_wait.wait_entered(1, Duration::from_secs(3))).await.unwrap();
    assert!(entered, "rescan should have started");

    // WHILE `rescan()` is completely blocked (NOT released yet!), append 5 live lines.
    // Every live event MUST arrive over SSE without waiting for `rescan()`!
    let t0 = Instant::now();
    for i in 0..5 {
        append_fast(&fast_file, &format!("during-rescan-{i}"));
        let target = format!("during-rescan-{i}");
        next_matching(&mut rx, Duration::from_millis(800), |e| {
            matches!(
                e,
                Envelope::Event { event, .. }
                    if matches!(&event.body, Body::AssistantMessage { text, .. } if *text == target)
            )
        })
        .await;
    }
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "5 live events during blocked rescan took too long: {:?}",
        t0.elapsed()
    );

    // Release rescan and verify a file added to slow_root is picked up cleanly.
    std::fs::write(slow_root.join("discovered.slow"), b"ok").unwrap();
    discover_gate.release();
    next_matching(
        &mut rx,
        Duration::from_secs(3),
        |e| matches!(e, Envelope::Session { session, .. } if session.key == "slowrescan:discovered"),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_events_are_not_blocked_by_another_slow_source_read_and_same_source_stays_serialized() {
    let dir = tempfile::tempdir().unwrap();
    let fast_root = dir.path().join("fast");
    let slow_root = dir.path().join("slow");
    std::fs::create_dir_all(&fast_root).unwrap();
    std::fs::create_dir_all(&slow_root).unwrap();

    let fast_file = fast_root.join("live.jsonl");
    let slow_file = slow_root.join("heavy.slow");
    append_fast(&fast_file, "initial");
    std::fs::write(&slow_file, b"v0").unwrap();

    let arm_read = Arc::new(AtomicBool::new(false));
    let read_gate = Arc::new(Gate::default());
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let read_calls = Arc::new(AtomicUsize::new(0));

    let fast_adapter: Arc<dyn Adapter> = Arc::new(JsonlAdapter::new(FastToy { root: fast_root.clone() }));
    let slow_adapter: Arc<dyn Adapter> = Arc::new(SlowReadAdapter {
        root: slow_root.clone(),
        arm_read: arm_read.clone(),
        read_gate: read_gate.clone(),
        in_flight: in_flight.clone(),
        max_in_flight: max_in_flight.clone(),
        read_calls: read_calls.clone(),
    });

    let engine = Engine::new(
        vec![fast_adapter, slow_adapter],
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
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Arm the slow source read and trigger a write to `heavy.slow`.
    arm_read.store(true, Ordering::Release);
    std::fs::write(&slow_file, b"v1-trigger").unwrap();

    let gate_wait = read_gate.clone();
    let entered = tokio::task::spawn_blocking(move || gate_wait.wait_entered(1, Duration::from_secs(3))).await.unwrap();
    assert!(entered, "slow source read should be in-flight");

    // Hammer `heavy.slow` repeatedly while its first read is still blocked.
    for i in 0..5 {
        std::fs::write(&slow_file, format!("v-hammer-{i}")).unwrap();
    }

    // WHILE `heavy.slow` is blocked in `read()`, live writes to `live.jsonl` MUST still stream immediately!
    let t0 = Instant::now();
    for i in 0..5 {
        append_fast(&fast_file, &format!("unblocked-{i}"));
        let target = format!("unblocked-{i}");
        next_matching(&mut rx, Duration::from_millis(800), |e| {
            matches!(
                e,
                Envelope::Event { event, .. }
                    if matches!(&event.body, Body::AssistantMessage { text, .. } if *text == target)
            )
        })
        .await;
    }
    assert!(t0.elapsed() < Duration::from_secs(2), "live events stalled behind slow source: {:?}", t0.elapsed());

    // Per-source serialization invariant: `heavy.slow` must NEVER have > 1 concurrent read.
    assert_eq!(max_in_flight.load(Ordering::Acquire), 1, "same source must never be read concurrently");

    // Release slow read and ensure follow-up read completes cleanly.
    let calls_before = read_calls.load(Ordering::Acquire);
    read_gate.release();
    next_matching(
        &mut rx,
        Duration::from_secs(3),
        |e| matches!(e, Envelope::Event { event, .. } if event.session == "slowread:heavy"),
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(2);
    while read_calls.load(Ordering::Acquire) <= calls_before && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        read_calls.load(Ordering::Acquire) > calls_before,
        "coalesced follow-up read must run after slow read finishes"
    );
    assert_eq!(max_in_flight.load(Ordering::Acquire), 1, "per-source serialization must hold after release");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_events_are_not_blocked_by_periodic_large_save_cache_and_concurrent_saves_stay_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("fast");
    let cache_path = dir.path().join("cache/index-v1.json");
    std::fs::create_dir_all(&root).unwrap();

    // Create 1,200 sessions so `save_cache` serializes a multi-megabyte JSON file on each tick.
    let pad = "p".repeat(160);
    for i in 0..1200 {
        let p = root.join(format!("bulk_{i:04}.jsonl"));
        std::fs::write(&p, format!("{{\"x\":\"{pad}-{i}\",\"ts\":{}}}\n", 1_700_000_000_000i64 + i as i64)).unwrap();
    }
    let live_file = root.join("live_hot.jsonl");
    append_fast(&live_file, "boot");

    let adapter: Arc<dyn Adapter> = Arc::new(JsonlAdapter::new(FastToy { root: root.clone() }));
    let engine = Engine::new(
        vec![adapter],
        EngineOptions {
            cache_path: Some(cache_path.clone()),
            usage: false,
            data_dir: None,
            hot_poll: Duration::from_millis(25),
            rescan: Duration::from_secs(60),
            save_interval: Duration::from_millis(80),
            ..Default::default()
        },
    );
    let rep = engine.index();
    assert_eq!(rep.sessions, 1201);

    let (_, mut rx, _) = engine.subscribe(None);
    tokio::spawn(engine.clone().run());
    tokio::time::sleep(Duration::from_millis(120)).await;

    // Concurrent explicit `save_cache()` hammer while periodic background `save_cache()` ticks AND
    // live events stream continuously.
    let eng_save = engine.clone();
    let saver = tokio::spawn(async move {
        for _ in 0..6 {
            let e = eng_save.clone();
            tokio::task::spawn_blocking(move || e.save_cache().unwrap()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    });

    let mut max_lat = Duration::ZERO;
    for i in 0..12 {
        let t0 = Instant::now();
        let label = format!("cache-live-{i}");
        append_fast(&live_file, &label);
        next_matching(&mut rx, Duration::from_secs(2), |e| {
            matches!(
                e,
                Envelope::Event { event, .. }
                    if matches!(&event.body, Body::AssistantMessage { text, .. } if *text == label)
            )
        })
        .await;
        max_lat = max_lat.max(t0.elapsed());
    }
    saver.await.unwrap();

    assert!(
        max_lat < Duration::from_millis(1200),
        "live event latency spiked during concurrent save_cache: {max_lat:?}"
    );
    // Verify cache file on disk is valid JSON and no temp files were left behind.
    let bytes = std::fs::read(&cache_path).unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(parsed["sources"].as_array().unwrap().len(), 1201);
    let leftover_tmps: Vec<_> = std::fs::read_dir(cache_path.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(leftover_tmps.is_empty(), "leftover tmp cache files: {leftover_tmps:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sessions_snapshot_async_coalesces_storm_during_live_churn() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("fast");
    std::fs::create_dir_all(&root).unwrap();

    for i in 0..1500 {
        let p = root.join(format!("s_{i:04}.jsonl"));
        std::fs::write(&p, format!("{{\"x\":\"msg-{i}\",\"ts\":{}}}\n", 1_700_000_000_000i64 + i as i64)).unwrap();
    }
    let live_file = root.join("s_0000.jsonl");
    let adapter: Arc<dyn Adapter> = Arc::new(JsonlAdapter::new(FastToy { root: root.clone() }));
    let engine = Engine::new(
        vec![adapter],
        EngineOptions {
            cache_path: None,
            usage: false,
            data_dir: None,
            hot_poll: Duration::from_millis(20),
            rescan: Duration::from_secs(60),
            ..Default::default()
        },
    );
    engine.index();
    tokio::spawn(engine.clone().run());

    let writer_file = live_file.clone();
    let writer = tokio::spawn(async move {
        for i in 0..15 {
            append_fast(&writer_file, &format!("churn-{i}"));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });

    // Fire 48 concurrent async snapshot readers while state_gen is churning.
    let mut readers = Vec::new();
    for _ in 0..48 {
        let e = engine.clone();
        readers.push(tokio::spawn(async move {
            for _ in 0..4 {
                let snap = e.sessions_snapshot_async().await;
                assert_eq!(snap.sorted.len(), 1500);
                assert_eq!(snap.by_key.len(), 1500);
                assert!(
                    snap.sorted.windows(2).all(|w| (w[0].updated_at, &w[1].key) >= (w[1].updated_at, &w[0].key)),
                    "snapshot must stay sorted newest-first"
                );
                tokio::task::yield_now().await;
            }
        }));
    }

    writer.await.unwrap();
    for r in readers {
        r.await.unwrap();
    }
}
