//! Engine integration: real filesystem, real watcher, real timing.

use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::Receiver;
use uniflo_core::{
    Adapter, Cx, Engine, EngineOptions, HarnessInfo, HistoryQuery, JsonlAdapter, LineDecoder, LiveSession, SourceId,
};
use uniflo_schema::{Body, Envelope, Status};

/// `{"t":"u"|"a"|"end"|"tool","x":..,"ts":..}` per line; file stem = session id.
struct Toy {
    root: PathBuf,
    live: Arc<Mutex<Option<Vec<LiveSession>>>>,
    probes: Arc<AtomicUsize>,
}

impl LineDecoder for Toy {
    type State = ();
    fn info(&self) -> HarnessInfo {
        HarnessInfo { id: "toy", name: "Toy" }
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
        let x = v["x"].as_str().unwrap_or("").to_owned();
        let body = match v["t"].as_str() {
            Some("u") => Body::UserMessage { text: x, synthetic: false },
            Some("a") => Body::AssistantMessage { text: x, model: None },
            Some("tool") => Body::ToolCall { call_id: "c".into(), name: x, input: Value::Null },
            Some("end") => Body::TurnEnd { reason: None },
            _ => return,
        };
        cx.emit_at(ts, body);
    }
    fn live(&self) -> Option<Vec<LiveSession>> {
        self.probes.fetch_add(1, Ordering::Relaxed);
        self.live.lock().unwrap().clone()
    }
}

struct Harness {
    dir: tempfile::TempDir,
    engine: Arc<Engine>,
    live: Arc<Mutex<Option<Vec<LiveSession>>>>,
    probes: Arc<AtomicUsize>,
}

fn now() -> i64 {
    uniflo_core::util::now_ms()
}

fn line(t: &str, x: &str) -> String {
    format!("{{\"t\":\"{t}\",\"x\":\"{x}\",\"ts\":{}}}\n", now())
}

fn setup(cache: Option<PathBuf>, dir: Option<tempfile::TempDir>) -> Harness {
    let dir = dir.unwrap_or_else(|| tempfile::tempdir().unwrap());
    let live = Arc::new(Mutex::new(None));
    let probes = Arc::new(AtomicUsize::new(0));
    let adapter: Arc<dyn Adapter> =
        Arc::new(JsonlAdapter::new(Toy { root: dir.path().join("root"), live: live.clone(), probes: probes.clone() }));
    std::fs::create_dir_all(dir.path().join("root")).unwrap();
    let opts = EngineOptions {
        cache_path: cache,
        hot_poll: Duration::from_millis(50),
        live_poll: Duration::from_millis(50),
        rescan: Duration::from_millis(500),
        ..Default::default()
    };
    Harness { engine: Engine::new(vec![adapter], opts), dir, live, probes }
}

impl Harness {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join("root").join(name)
    }
    fn append(&self, name: &str, s: &str) {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(self.path(name)).unwrap();
        f.write_all(s.as_bytes()).unwrap();
        f.sync_all().unwrap();
    }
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
async fn appended_lines_stream_live_with_low_latency() {
    let h = setup(None, None);
    h.append("s1.jsonl", &line("u", "hello"));
    let report = h.engine.index();
    assert_eq!((report.files, report.sessions), (1, 1));
    let (_, mut rx, _) = h.engine.subscribe(None);
    tokio::spawn(h.engine.clone().run());
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut lat = Vec::new();
    for i in 0..5 {
        let t0 = Instant::now();
        h.append("s1.jsonl", &line("a", &format!("reply{i}")));
        let env = next_matching(&mut rx, Duration::from_secs(3), |e| matches!(e, Envelope::Event { .. })).await;
        lat.push(t0.elapsed());
        let Envelope::Event { event, .. } = env else { unreachable!() };
        assert_eq!(event.session, "toy:s1");
        assert!(matches!(event.body, Body::AssistantMessage { ref text, .. } if *text == format!("reply{i}")));
    }
    lat.sort();
    eprintln!("append→envelope latency: {lat:?}");
    assert!(lat[2] < Duration::from_millis(500), "median latency too high: {lat:?}");

    // Turn end flips status and publishes a session snapshot.
    h.append("s1.jsonl", &line("end", ""));
    let env = next_matching(
        &mut rx,
        Duration::from_secs(3),
        |e| matches!(e, Envelope::Session { session, .. } if session.status == Status::Idle),
    )
    .await;
    assert!(
        matches!(env, Envelope::Session { ref session, .. } if session.status_reason.as_deref() == Some("turn_end"))
    );
    let hist = h.engine.history("toy:s1", &HistoryQuery { before: None, limit: 100 }).unwrap();
    assert_eq!(hist.len(), 7);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_and_deleted_sessions_are_announced() {
    let h = setup(None, None);
    h.engine.index();
    let (_, mut rx, _) = h.engine.subscribe(None);
    tokio::spawn(h.engine.clone().run());
    tokio::time::sleep(Duration::from_millis(200)).await;

    h.append("fresh.jsonl", &line("u", "new session"));
    let env = next_matching(&mut rx, Duration::from_secs(3), |e| matches!(e, Envelope::Session { .. })).await;
    let Envelope::Session { session, .. } = env else { unreachable!() };
    assert_eq!(session.key, "toy:fresh");
    assert_eq!(session.status, Status::Work);
    assert_eq!(session.preview.as_deref(), Some("new session"));
    let env = next_matching(&mut rx, Duration::from_secs(3), |e| matches!(e, Envelope::Event { .. })).await;
    assert!(
        matches!(env, Envelope::Event { event, .. } if matches!(&event.body, Body::UserMessage { text, .. } if text == "new session"))
    );

    std::fs::remove_file(h.path("fresh.jsonl")).unwrap();
    next_matching(
        &mut rx,
        Duration::from_secs(3),
        |e| matches!(e, Envelope::Removed { key, .. } if key == "toy:fresh"),
    )
    .await;
    assert!(h.engine.session("toy:fresh").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_since_seq_is_gap_free() {
    let h = setup(None, None);
    h.append("r.jsonl", &line("u", "x"));
    h.engine.index();
    tokio::spawn(h.engine.clone().run());
    let (_, mut rx, _) = h.engine.subscribe(None);
    for i in 0..3 {
        h.append("r.jsonl", &line("a", &format!("{i}")));
        next_matching(&mut rx, Duration::from_secs(3), |e| matches!(e, Envelope::Event { event, .. } if matches!(&event.body, Body::AssistantMessage { text, .. } if *text == i.to_string()))).await;
    }
    let (backlog, _, complete) = h.engine.subscribe(Some(0));
    assert!(complete);
    let seqs: Vec<u64> = backlog.iter().map(|e| e.seq()).collect();
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "{seqs:?}");
    let mid = seqs[seqs.len() / 2];
    let (tail, _, _) = h.engine.subscribe(Some(mid));
    assert_eq!(tail.first().map(|e| e.seq()), Some(mid + 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_exit_ends_work_and_pid_is_exposed() {
    let h = setup(None, None);
    h.append("p.jsonl", &line("tool", "long_build"));
    *h.live.lock().unwrap() = Some(vec![LiveSession { id: "p".into(), pid: 4242, status: None }]);
    h.engine.index();
    let s = h.engine.session("toy:p").unwrap();
    assert_eq!((s.status, s.pid), (Status::Work, Some(4242)));
    let (_, mut rx, _) = h.engine.subscribe(None);
    tokio::spawn(h.engine.clone().run());
    *h.live.lock().unwrap() = Some(Vec::new());
    let env = next_matching(&mut rx, Duration::from_secs(3), |e| matches!(e, Envelope::Session { .. })).await;
    let Envelope::Session { session, .. } = env else { unreachable!() };
    assert_eq!((session.status, session.pid, session.status_reason.as_deref()), (Status::Idle, None, Some("exited")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_harness_without_sessions_is_not_probed() {
    let h = setup(None, None);
    *h.live.lock().unwrap() = Some(Vec::new());
    h.engine.index();
    tokio::spawn(h.engine.clone().run());
    // One probe at the end of `index()`, one when `run()` asks whether the adapter probes at all.
    let probes = || h.probes.load(Ordering::Relaxed);
    let t0 = Instant::now();
    while probes() < 2 {
        assert!(t0.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(probes(), 2, "ten 50 ms probe ticks with no session to mark");
    h.append("n.jsonl", &line("u", "first"));
    let t0 = Instant::now();
    while probes() == 2 {
        assert!(t0.elapsed() < Duration::from_secs(5), "the first session brings the probe back");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn warm_restart_reads_only_new_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache/index.json");
    let h = setup(Some(cache.clone()), Some(dir));
    for i in 0..20 {
        h.append(&format!("s{i}.jsonl"), &line("u", &format!("q{i}")));
    }
    let r1 = h.engine.index();
    assert_eq!((r1.read, r1.restored, r1.sessions), (20, 0, 20));
    h.engine.save_cache().unwrap();

    h.append("s3.jsonl", &line("end", ""));
    let Harness { dir, .. } = h;
    let h2 = setup(Some(cache), Some(dir));
    let r2 = h2.engine.index();
    assert_eq!((r2.read, r2.restored, r2.sessions), (1, 19, 20));
    assert_eq!(h2.engine.session("toy:s3").unwrap().status, Status::Idle);
    assert_eq!(h2.engine.session("toy:s4").unwrap().preview.as_deref(), Some("q4"));
    assert_eq!(h2.engine.stats().bytes, line("end", "").len() as u64);
}

#[test]
fn stale_work_without_process_goes_idle() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    let old = now() - 3_600_000;
    std::fs::write(root.join("old.jsonl"), format!("{{\"t\":\"tool\",\"x\":\"x\",\"ts\":{old}}}\n")).unwrap();
    let adapter: Arc<dyn Adapter> =
        Arc::new(JsonlAdapter::new(Toy { root, live: Arc::new(Mutex::new(None)), probes: Default::default() }));
    let e = Engine::new(vec![adapter], EngineOptions { cache_path: None, ..Default::default() });
    e.index();
    let s = e.session("toy:old").unwrap();
    assert_eq!((s.status, s.status_reason.as_deref()), (Status::Idle, Some("stale")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filesystem_watcher_alone_delivers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    let adapter: Arc<dyn Adapter> = Arc::new(JsonlAdapter::new(Toy {
        root: root.clone(),
        live: Arc::new(Mutex::new(None)),
        probes: Default::default(),
    }));
    let hour = Duration::from_secs(3600);
    let opts = EngineOptions { cache_path: None, hot_poll: hour, live_poll: hour, rescan: hour, ..Default::default() };
    let engine = Engine::new(vec![adapter], opts);
    engine.index();
    let (_, mut rx, _) = engine.subscribe(None);
    tokio::spawn(engine.clone().run());
    tokio::time::sleep(Duration::from_millis(300)).await;
    let t0 = Instant::now();
    std::fs::write(root.join("w.jsonl"), line("u", "via fsevents")).unwrap();
    next_matching(&mut rx, Duration::from_secs(3), |e| matches!(e, Envelope::Event { .. })).await;
    eprintln!("watcher-only latency: {:?}", t0.elapsed());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filesystem_watcher_notifies_both_symlinked_alias_and_canonical_root() {
    let dir = tempfile::tempdir().unwrap();
    let canonical_root = dir.path().join("real_root");
    std::fs::create_dir_all(&canonical_root).unwrap();

    let alias_root = dir.path().join("symlink_root");
    std::os::unix::fs::symlink(&canonical_root, &alias_root).unwrap();

    struct MultiToy {
        roots: Vec<PathBuf>,
        live: Arc<Mutex<Option<Vec<LiveSession>>>>,
    }
    impl LineDecoder for MultiToy {
        type State = ();
        fn info(&self) -> HarnessInfo {
            HarnessInfo { id: "multitoy", name: "MultiToy" }
        }
        fn roots(&self) -> Vec<PathBuf> {
            self.roots.clone()
        }
        fn is_source(&self, p: &Path) -> bool {
            self.roots.iter().any(|r| p.starts_with(r)) && p.extension().is_some_and(|e| e == "jsonl")
        }
        fn identify(&self, p: &Path) -> Option<SourceId> {
            Some(SourceId { id: p.file_stem()?.to_str()?.to_owned(), parent: None })
        }
        fn decode(&self, v: &Value, cx: &mut Cx<'_, ()>) {
            let ts = v["ts"].as_i64().unwrap_or(0);
            let x = v["x"].as_str().unwrap_or("").to_owned();
            let body = match v["t"].as_str() {
                Some("u") => Body::UserMessage { text: x, synthetic: false },
                _ => return,
            };
            cx.emit_at(ts, body);
        }
        fn live(&self) -> Option<Vec<LiveSession>> {
            self.live.lock().unwrap().clone()
        }
    }

    let live = Arc::new(Mutex::new(None));
    // Both canonical and symlinked alias are configured roots
    let adapter: Arc<dyn Adapter> = Arc::new(JsonlAdapter::new(MultiToy {
        roots: vec![canonical_root.clone(), alias_root.clone()],
        live: live.clone(),
    }));
    let hour = Duration::from_secs(3600);
    let opts = EngineOptions { cache_path: None, hot_poll: hour, live_poll: hour, rescan: hour, ..Default::default() };
    let engine = Engine::new(vec![adapter], opts);
    engine.index();
    let (_, mut rx, _) = engine.subscribe(None);
    tokio::spawn(engine.clone().run());
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Write directly into physical/canonical path
    std::fs::write(canonical_root.join("w.jsonl"), line("u", "via canonical")).unwrap();
    next_matching(&mut rx, Duration::from_secs(3), |e| matches!(e, Envelope::Event { .. })).await;
}

#[test]
fn mid_file_model_switch_is_reconciled_by_usage_build_and_session_usage_reads_per_step_models() {
    #[derive(Default, serde::Serialize, serde::Deserialize)]
    struct State {
        model: Option<String>,
    }
    struct ModelToy {
        root: PathBuf,
    }
    impl LineDecoder for ModelToy {
        type State = State;
        fn info(&self) -> HarnessInfo {
            HarnessInfo { id: "mtoy", name: "ModelToy" }
        }
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.root.clone()]
        }
        fn is_source(&self, p: &Path) -> bool {
            p.extension().is_some_and(|e| e == "jsonl") && p.starts_with(&self.root)
        }
        fn identify(&self, p: &Path) -> Option<SourceId> {
            Some(SourceId { id: p.file_stem()?.to_str()?.to_owned(), parent: None })
        }
        fn carry_across_gap(head: &Self::State) -> Self::State {
            State { model: head.model.clone() }
        }
        fn decode(&self, v: &Value, cx: &mut Cx<'_, State>) {
            let ts = v["ts"].as_i64().unwrap_or(0);
            match v["k"].as_str().unwrap_or("") {
                "parent" => {
                    cx.meta().parent = v["p"].as_str().map(str::to_owned);
                }
                "model" => {
                    let m = v["m"].as_str().unwrap().to_owned();
                    cx.state.model = Some(m.clone());
                    cx.meta().model = Some(m);
                }
                "u" => {
                    cx.emit_at(ts, Body::UserMessage { text: v["t"].as_str().unwrap_or("").into(), synthetic: false });
                }
                "a" => {
                    let m = v["m"].as_str().map(str::to_owned).or_else(|| cx.state.model.clone());
                    cx.emit_at(ts, Body::AssistantMessage { text: v["t"].as_str().unwrap_or("").into(), model: m });
                }
                "usage" => {
                    cx.emit_at(
                        ts,
                        Body::Usage(uniflo_schema::Usage {
                            input: v["in"].as_u64().unwrap_or(10),
                            output: v["out"].as_u64().unwrap_or(5),
                            model: cx.state.model.clone(),
                            ..Default::default()
                        }),
                    );
                }
                _ => {}
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let pad = "x".repeat(4000);
    let mut body = String::new();
    body.push_str(&format!("{}\n", json!({"k":"model","m":"model-old","ts":1000})));
    body.push_str(&format!("{}\n", json!({"k":"usage","in":100,"out":20,"ts":1001})));
    // Push past HEAD_BYTES (256 KiB).
    for i in 0..75 {
        body.push_str(&format!("{}\n", json!({"k":"u","t":format!("head-{i}-{pad}"),"ts":1002 + i})));
    }
    // Mid-file model switch strictly in the skipped gap between HEAD_BYTES and TAIL_BYTES.
    body.push_str(&format!("{}\n", json!({"k":"model","m":"model-new","ts":2000})));
    body.push_str(&format!("{}\n", json!({"k":"usage","in":200,"out":40,"ts":2001})));
    // Push past TAIL_BYTES (256 KiB) with user lines (no model record in tail).
    for i in 0..75 {
        body.push_str(&format!("{}\n", json!({"k":"u","t":format!("tail-{i}-{pad}"),"ts":2002 + i})));
    }
    std::fs::write(dir.path().join("big.jsonl"), &body).unwrap();

    // Also test Entry::observe updating Session.model from AssistantMessage without MetaPatch
    // while ignoring `<synthetic>`.
    let mut small = String::new();
    small.push_str(&format!("{}\n", json!({"k":"u","t":"hi","ts":10})));
    small.push_str(&format!("{}\n", json!({"k":"a","t":"ok","m":"model-obs","ts":11})));
    small.push_str(&format!("{}\n", json!({"k":"a","t":"err","m":"<synthetic>","ts":12})));
    std::fs::write(dir.path().join("obs.jsonl"), &small).unwrap();

    // Child session whose usage build calls `recompute_families` on `big`, bumping `big.rev`
    // concurrently — `big`'s model must still reconcile because `model_rev` did not move.
    let mut child = String::new();
    child.push_str(&format!("{}\n", json!({"k":"parent","p":"big","ts":5000})));
    child.push_str(&format!("{}\n", json!({"k":"model","m":"model-child","ts":5001})));
    child.push_str(&format!("{}\n", json!({"k":"usage","in":50,"out":10,"ts":5002})));
    std::fs::write(dir.path().join("child.jsonl"), &child).unwrap();

    let adapter: Arc<dyn Adapter> = Arc::new(JsonlAdapter::new(ModelToy { root: dir.path().to_path_buf() }));
    let engine = Engine::new(vec![adapter], EngineOptions { cache_path: None, usage: true, ..Default::default() });
    engine.index();

    // `Entry::observe` picked up `model-obs` and ignored `<synthetic>`.
    assert_eq!(engine.session("mtoy:obs").unwrap().model.as_deref(), Some("model-obs"));

    // Head+tail summary initially saw only `model-old` on `big`.
    assert_eq!(engine.session("mtoy:big").unwrap().model.as_deref(), Some("model-old"));

    // Pre-ready `session_usage()` uses `read_all()` so each step keeps its own historical model.
    let pre = engine.session_usage("mtoy:big").unwrap();
    let models: Vec<Option<&str>> = pre.steps.iter().map(|s| s.model.as_deref()).collect();
    assert_eq!(models, vec![Some("model-old"), Some("model-new")]);

    // Full background usage build reconciles `Session.model` to `model-new`.
    engine.index_usage();
    assert_eq!(engine.session("mtoy:big").unwrap().model.as_deref(), Some("model-new"));
}

#[test]
fn snapshot_wire_is_v1_omits_pid_and_restores_without_read_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache/index.json");
    let h = setup(Some(cache.clone()), Some(dir));
    h.append("active.jsonl", &line("u", "你好"));
    *h.live.lock().unwrap() = Some(vec![LiveSession { id: "active".into(), pid: 4242, status: None }]);
    h.engine.index();
    h.engine.save_cache().unwrap();
    let old: uniflo_core::cache::CacheFile = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
    let mut want = h.engine.session("toy:active").unwrap();
    assert_eq!(want.pid.take(), Some(4242));
    assert_eq!(old.sources[0].sessions[0].session, want);
    let Harness { dir, .. } = h;
    let restored = setup(Some(cache), Some(dir));
    let report = restored.engine.index();
    assert_eq!((report.restored, report.read, report.sessions), (1, 0, 1));
    assert_eq!(restored.engine.session("toy:active").unwrap().pid, None);
}
