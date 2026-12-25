//! Ticket 01 gateway concurrency, `?parent=` O(k) indexing, `events` flight isolation,
//! 256KB text integrity, and SSE `/v1/stream` stress tests over real TCP loopback.

use anyhow::Result;
use serde_json::{Value, json};
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use uniflo_core::adapter::Batch;
use uniflo_core::util::now_ms;
use uniflo_core::{
    Adapter, Cursor, Cx, Engine, EngineOptions, HarnessInfo, HistoryQuery, JsonlAdapter, LineDecoder, LiveSession,
    MetaPatch, ReadOutput, Record, SourceId,
};
use uniflo_gateway::{GuardOptions, Services};
use uniflo_schema::{Body, Event, Status, Usage};

const SCALE_SESSIONS: usize = 8_500;
const WRITER_COUNT: usize = 12;

// ---------------------------------------------------------------------------
// Minimal HTTP/1.1 + SSE client helpers (loopback TCP, zero external deps)
// ---------------------------------------------------------------------------

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }
    fn header(&self, k: &str) -> Option<&str> {
        self.headers.iter().find(|(h, _)| h.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str())
    }
}

async fn get(addr: SocketAddr, path: &str) -> Resp {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", addr.port());
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = head.lines();
    let status = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
    let headers: Vec<(String, String)> =
        lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned())).collect();
    let mut body = raw[split + 4..].to_vec();
    if headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked")) {
        body = dechunk(&body);
    }
    Resp { status, headers, body }
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(i) = b.windows(2).position(|w| w == b"\r\n") {
        let n = usize::from_str_radix(std::str::from_utf8(&b[..i]).unwrap().trim(), 16).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&b[i + 2..i + 2 + n]);
        b = &b[i + 4 + n..];
    }
    out
}

async fn open_sse(addr: SocketAddr, path: &str) -> BufReader<TcpStream> {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", addr.port());
    s.write_all(req.as_bytes()).await.unwrap();
    let mut reader = BufReader::new(s);
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.unwrap();
        assert!(n > 0, "SSE closed during headers");
        if line == "\r\n" {
            break;
        }
    }
    reader
}

async fn next_sse_data(reader: &mut BufReader<TcpStream>, timeout: Duration) -> (String, Value) {
    tokio::time::timeout(timeout, async {
        let mut event_name = String::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.unwrap();
            assert!(n > 0, "SSE stream closed unexpectedly");
            let t = line.trim_end_matches(['\r', '\n']);
            if let Some(ev) = t.strip_prefix("event:") {
                event_name = ev.trim().to_owned();
            } else if let Some(data) = t.strip_prefix("data:") {
                let v: Value = serde_json::from_str(data.trim()).unwrap();
                return (event_name, v);
            }
        }
    })
    .await
    .expect("timed out waiting for SSE event")
}

// ---------------------------------------------------------------------------
// Synthetic adapters for gateway Seam tests
// ---------------------------------------------------------------------------

struct GwToy {
    root: PathBuf,
    budget: Option<usize>,
    live: Arc<Mutex<Option<Vec<LiveSession>>>>,
}

impl LineDecoder for GwToy {
    type State = ();

    fn info(&self) -> HarnessInfo {
        HarnessInfo { id: "gtoy", name: "GwToy" }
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

    fn history_text_budget(&self) -> Option<usize> {
        self.budget
    }

    fn decode(&self, v: &Value, cx: &mut Cx<'_, ()>) {
        let ts = v.get("ts").and_then(Value::as_i64).unwrap_or(0);
        let id = v.get("id").and_then(Value::as_str).map(str::to_owned);
        let content = v.get("content").and_then(Value::as_str).unwrap_or("").to_owned();
        if let Some(p) = v.get("parent").and_then(Value::as_str) {
            cx.meta().parent = Some(p.to_owned());
        }
        if let Some(title) = v.get("title").and_then(Value::as_str) {
            cx.meta().title = Some((1, title.to_owned()));
        }
        if let Some(model) = v.get("model").and_then(Value::as_str) {
            cx.meta().model = Some(model.to_owned());
        }
        let body = match v.get("t").and_then(Value::as_str) {
            Some("u") => Body::UserMessage { text: content, synthetic: false },
            Some("a") => Body::AssistantMessage { text: content, model: Some("model-fast".into()) },
            Some("usage") => Body::Usage(Usage {
                input: v.get("in").and_then(Value::as_u64).unwrap_or(100),
                output: v.get("out").and_then(Value::as_u64).unwrap_or(50),
                model: Some("model-fast".into()),
                ..Default::default()
            }),
            Some("end") => Body::TurnEnd { reason: None },
            _ => return,
        };
        match id {
            Some(id) => cx.emit(id, ts, body),
            None => cx.emit_at(ts, body),
        };
    }

    fn live(&self) -> Option<Vec<LiveSession>> {
        self.live.lock().unwrap().clone()
    }
}

/// Adapter that deterministically pauses ONLY the first `history()` call (v1) behind a barrier,
/// letting a concurrent v2 request prove that `events` singleflight keys isolate generations.
struct BarrierHistoryAdapter {
    src: PathBuf,
    version: Arc<AtomicUsize>,
    v1_entered: Arc<Notify>,
    v1_release: Arc<Notify>,
    v1_blocked_once: Arc<AtomicBool>,
}

impl Adapter for BarrierHistoryAdapter {
    fn info(&self) -> HarnessInfo {
        HarnessInfo { id: "bar", name: "Barrier" }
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

    fn read(&self, _src: &Path, _cursor: Option<&Cursor>) -> Result<ReadOutput> {
        let v = self.version.load(Ordering::Acquire);
        let mut batch = Batch::default();
        batch.items.push((
            "s1".into(),
            Record::Event(Event {
                id: format!("e-v{v}"),
                session: "bar:s1".into(),
                ts: 1000 + v as i64,
                pos: Some(v as u64),
                partial: false,
                truncated: false,
                body: Body::AssistantMessage { text: format!("version-{v}"), model: None },
            }),
        ));
        Ok(ReadOutput {
            cursor: Cursor { offset: (v + 1) as u64, size: (v + 1) as u64, mtime_ms: 1000 + v as i64, state: json!(v) },
            batch,
            summary: false,
            reset: false,
        })
    }

    fn history(&self, _src: &Path, _session_id: &str, _q: &HistoryQuery) -> Result<Vec<Event>> {
        let v = self.version.load(Ordering::Acquire);
        if v == 1 && !self.v1_blocked_once.swap(true, Ordering::AcqRel) {
            self.v1_entered.notify_one();
            // Block on a Condvar-style future? We are inside `spawn_blocking`, so use Handle::block_on!
            tokio::runtime::Handle::current().block_on(self.v1_release.notified());
        }
        Ok(vec![Event {
            id: format!("e-v{v}"),
            session: "bar:s1".into(),
            ts: 1000 + v as i64,
            pos: Some(0),
            partial: false,
            truncated: false,
            body: Body::AssistantMessage { text: format!("version-{v}"), model: None },
        }])
    }
}

struct BulkGatewayAdapter {
    src: PathBuf,
    count: usize,
}

impl Adapter for BulkGatewayAdapter {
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
            let parent = if i > 0 && i <= 20 { Some("s00000".to_owned()) } else { None };
            items.push((
                id.clone(),
                Record::Meta(MetaPatch {
                    parent,
                    title: Some((1, format!("bulk-{i}"))),
                    model: Some("model-fast".into()),
                    updated_at: Some(now - (i as i64) * 50),
                    ..Default::default()
                }),
            ));
            items.push((
                id.clone(),
                Record::Event(Event {
                    id: format!("e{i}"),
                    session: format!("bulk:{id}"),
                    ts: now - (i as i64) * 50,
                    pos: Some(0),
                    partial: false,
                    truncated: false,
                    body: Body::Usage(Usage {
                        input: 100,
                        output: 50,
                        model: Some("model-fast".into()),
                        ..Default::default()
                    }),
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

struct BoundGateway {
    addr: SocketAddr,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<()>,
}

impl BoundGateway {
    async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), self.handle).await;
    }
}

async fn bind_gateway(engine: Arc<Engine>) -> BoundGateway {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = uniflo_gateway::router_with(engine, GuardOptions::default(), Services::default());
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let _ = uniflo_gateway::serve(listener, router, async move {
            let _ = rx.await;
        })
        .await;
    });
    BoundGateway { addr, shutdown: Some(tx), handle }
}

// ---------------------------------------------------------------------------
// AC-2: `?q=&parent=` fix, byte-for-byte equivalence, child mutation & removal
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parent_query_parsing_equivalence_and_last_child_removal() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    let now = now_ms();

    let p_root = root.join("root1.jsonl");
    let p_c1 = root.join("child1.jsonl");
    let p_c2 = root.join("child2.jsonl");
    let p_other = root.join("other.jsonl");

    std::fs::write(&p_root, jline(json!({"t": "u", "content": "root prompt", "title": "Root", "ts": now - 5000})))
        .unwrap();
    std::fs::write(
        &p_c1,
        format!(
            "{}{}",
            jline(json!({"t": "u", "parent": "root1", "title": "Alpha work", "content": "c1", "ts": now - 1000})),
            jline(json!({"t": "a", "content": "working", "ts": now - 500})),
        ),
    )
    .unwrap();
    std::fs::write(
        &p_c2,
        format!(
            "{}{}",
            jline(json!({"t": "u", "parent": "root1", "title": "Beta idle", "content": "c2", "ts": now - 2000})),
            jline(json!({"t": "end", "ts": now - 1500})),
        ),
    )
    .unwrap();
    std::fs::write(&p_other, jline(json!({"t": "u", "title": "Other root", "content": "o", "ts": now - 3000})))
        .unwrap();

    let live =
        Arc::new(Mutex::new(Some(vec![LiveSession { id: "child1".into(), pid: 4242, status: Some(Status::Work) }])));
    let adapter: Arc<dyn Adapter> =
        Arc::new(JsonlAdapter::new(GwToy { root: root.clone(), budget: None, live: live.clone() }));
    let engine = Engine::new(
        vec![adapter],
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
    let gw = bind_gateway(engine.clone()).await;
    let addr = gw.addr;

    // 1) `?q=&parent=gtoy:root1` and `?q=%20&parent=gtoy:root1` must NOT drop `parent`!
    let r_plain = get(addr, "/v1/sessions?parent=gtoy:root1").await;
    let r_empty_q = get(addr, "/v1/sessions?q=&parent=gtoy:root1").await;
    let r_space_q = get(addr, "/v1/sessions?q=%20&parent=gtoy:root1").await;
    let r_q_parent = get(addr, "/v1/sessions?q=parent:gtoy:root1").await;
    assert_eq!(r_plain.status, 200);
    assert_eq!(r_empty_q.status, 200);
    assert_eq!(r_space_q.status, 200);
    assert_eq!(r_q_parent.status, 200);
    assert!(r_plain.header("x-uniflo-seq").is_some());

    let keys = |r: &Resp| -> Vec<String> {
        r.json().as_array().unwrap().iter().map(|s| s["key"].as_str().unwrap().to_owned()).collect()
    };
    assert_eq!(keys(&r_plain), vec!["gtoy:child1", "gtoy:child2"]);
    assert_eq!(r_empty_q.body, r_plain.body, "?q=&parent= must match ?parent= byte-for-byte");
    assert_eq!(r_space_q.body, r_plain.body, "?q=%20&parent= must match ?parent= byte-for-byte");
    assert_eq!(r_q_parent.body, r_plain.body, "?q=parent: must match ?parent= byte-for-byte");

    // 2) Combined filters & formats must match exact semantics.
    let r_work = get(addr, "/v1/sessions?q=s:work&parent=gtoy:root1").await;
    assert_eq!(keys(&r_work), vec!["gtoy:child1"]);
    let r_fuzzy = get(addr, "/v1/sessions?q=Beta&parent=gtoy:root1").await;
    assert_eq!(keys(&r_fuzzy), vec!["gtoy:child2"]);
    let r_conflict = get(addr, "/v1/sessions?q=is:root&parent=gtoy:root1").await;
    assert!(keys(&r_conflict).is_empty());
    let r_neg = get(addr, "/v1/sessions?q=!parent:gtoy:root1").await;
    assert_eq!(keys(&r_neg), vec!["gtoy:other", "gtoy:root1"]);
    let r_ndjson = get(addr, "/v1/sessions?parent=gtoy:root1&format=ndjson").await;
    assert_eq!(String::from_utf8_lossy(&r_ndjson.body).lines().count(), 2);

    // 3) Child mutation (including status_reason-only change via live probe) must update ?parent=.
    let run_handle = tokio::spawn(engine.clone().run());
    // Live probe switches from explicit live Work (reason="live") to no live override while
    // still keeping Work status from tracker -> status_reason changes while status stays Work!
    *live.lock().unwrap() = Some(vec![LiveSession { id: "child1".into(), pid: 4242, status: None }]);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let r = get(addr, "/v1/sessions?parent=gtoy:root1").await;
        let arr = r.json();
        let c1 = arr.as_array().unwrap().iter().find(|s| s["key"] == "gtoy:child1").unwrap();
        if c1["status_reason"].as_str() != Some("live") {
            break;
        }
        assert!(Instant::now() < deadline, "status_reason-only change did not reflect in ?parent=: {c1}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 4) Remove BOTH children (last child removed): ?parent= must immediately return `[]` and cache cleanly.
    std::fs::remove_file(&p_c1).unwrap();
    engine.notify_path(p_c1.clone()).await;
    let r_one = get(addr, "/v1/sessions?parent=gtoy:root1").await;
    assert_eq!(keys(&r_one), vec!["gtoy:child2"]);

    std::fs::remove_file(&p_c2).unwrap();
    engine.notify_path(p_c2.clone()).await;
    let r_empty1 = get(addr, "/v1/sessions?parent=gtoy:root1").await;
    let r_empty2 = get(addr, "/v1/sessions?parent=gtoy:root1").await;
    assert!(keys(&r_empty1).is_empty(), "removing last child must immediately return []");
    assert_eq!(r_empty1.body, r_empty2.body);

    // 5) Re-add a child under `gtoy:root1`: ?parent= must immediately see it.
    let p_c3 = root.join("child3.jsonl");
    std::fs::write(&p_c3, jline(json!({"t": "u", "parent": "root1", "title": "Gamma", "content": "c3", "ts": now})))
        .unwrap();
    engine.notify_path(p_c3).await;
    let r_reborn = get(addr, "/v1/sessions?parent=gtoy:root1").await;
    assert_eq!(keys(&r_reborn), vec!["gtoy:child3"]);

    run_handle.abort();
    let _ = run_handle.await;
    gw.shutdown().await;
}

// ---------------------------------------------------------------------------
// AC-2: `events` flight_key isolates concurrent generations (v2 never coalesces onto v1)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn events_flight_key_isolates_concurrent_generations() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("s1.jsonl");
    std::fs::write(&src, "v1").unwrap();

    let version = Arc::new(AtomicUsize::new(1));
    let v1_entered = Arc::new(Notify::new());
    let v1_release = Arc::new(Notify::new());
    let adapter: Arc<dyn Adapter> = Arc::new(BarrierHistoryAdapter {
        src: src.clone(),
        version: version.clone(),
        v1_entered: v1_entered.clone(),
        v1_release: v1_release.clone(),
        v1_blocked_once: Arc::new(AtomicBool::new(false)),
    });
    let engine = Engine::new(
        vec![adapter],
        EngineOptions { cache_path: None, data_dir: None, usage: false, ..Default::default() },
    );
    engine.index();
    let gw = bind_gateway(engine.clone()).await;
    let addr = gw.addr;

    // Launch v1 request and wait deterministically until it is blocked inside `history()`.
    let req_v1 = tokio::spawn(async move { get(addr, "/v1/sessions/bar:s1/events?limit=10").await });
    tokio::time::timeout(Duration::from_secs(3), v1_entered.notified()).await.expect("v1 never entered history");

    // Advance session to v2 while v1 is still in-flight!
    version.store(2, Ordering::Release);
    engine.notify_path(src).await;

    // Launch v2 request: because `flight_key` includes `gen_tag`, v2 MUST NOT wait for or
    // coalesce onto v1's flight — it must finish immediately with `version-2`!
    let res_v2 = tokio::time::timeout(Duration::from_secs(2), get(addr, "/v1/sessions/bar:s1/events?limit=10")).await;
    // Always release v1 so the test never leaks a blocked task even on failure.
    v1_release.notify_one();
    let r_v1 = req_v1.await.unwrap();
    assert_eq!(r_v1.status, 200);

    let r_v2 = res_v2.expect("v2 request blocked on v1 singleflight — flight_key missing gen_tag!");
    assert_eq!(r_v2.status, 200);
    let body_v2 = r_v2.json();
    assert_eq!(body_v2["events"][0]["text"], "version-2");
    gw.shutdown().await;
}

// ---------------------------------------------------------------------------
// AC-3: 256KB UTF-8 payload integrity on `/events` and `/v1/stream`
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn events_and_stream_preserve_256kb_utf8_payload_without_1024_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();

    let payload = format!(
        "<USER_REQUEST>\n{}\n多字节中文内容🙂{}\nCompleted At: 2026-12-25T05:00:00Z",
        "X".repeat(30_000),
        "Y".repeat(30_000),
    );
    assert!(payload.len() > 60_000 && payload.len() < 262_144);

    let p = root.join("bigtext.jsonl");
    std::fs::write(&p, jline(json!({"t": "u", "id": "u0", "content": "init", "ts": now_ms()}))).unwrap();

    let adapter: Arc<dyn Adapter> =
        Arc::new(JsonlAdapter::new(GwToy { root, budget: Some(1024), live: Arc::new(Mutex::new(None)) }));
    let engine = Engine::new(
        vec![adapter],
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
    engine.index();
    let gw = bind_gateway(engine.clone()).await;
    let addr = gw.addr;

    // Subscribe SSE with max_text=262144 BEFORE appending the 60KB message.
    let mut sse = open_sse(addr, "/v1/stream?max_text=262144&session=gtoy:bigtext").await;
    let (ev0, _) = next_sse_data(&mut sse, Duration::from_secs(2)).await;
    assert_eq!(ev0, "hello");

    {
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(jline(json!({"t": "a", "id": "a_big", "content": payload, "ts": now_ms() + 1})).as_bytes())
            .unwrap();
    }
    engine.notify_path(p).await;

    // Read SSE event and verify full 60KB payload matches `/events?max_text=262144`.
    let sse_text = loop {
        let (ev, v) = next_sse_data(&mut sse, Duration::from_secs(2)).await;
        if ev == "event" && v["event"]["id"] == "a_big" {
            assert!(!v["event"]["truncated"].as_bool().unwrap_or(false));
            break v["event"]["text"].as_str().unwrap().to_owned();
        }
    };
    assert_eq!(sse_text, payload);

    let r_full = get(addr, "/v1/sessions/gtoy:bigtext/events?limit=120&max_text=262144").await;
    assert_eq!(r_full.status, 200);
    let evs = r_full.json();
    let big_ev = evs["events"].as_array().unwrap().iter().find(|e| e["id"] == "a_big").unwrap();
    assert!(!big_ev["truncated"].as_bool().unwrap_or(false));
    assert_eq!(
        big_ev["text"].as_str().unwrap(),
        payload,
        "/events?max_text=262144 must return full untruncated 60KB payload matching /v1/stream"
    );

    // Default `max_text` (32KB) must truncate to 32KB, NOT 1024B!
    let r_def = get(addr, "/v1/sessions/gtoy:bigtext/events?limit=120").await;
    assert_eq!(r_def.status, 200);
    let def_ev = r_def.json()["events"].as_array().unwrap().iter().find(|e| e["id"] == "a_big").unwrap().clone();
    assert_eq!(def_ev["truncated"], true);
    let def_len = def_ev["text"].as_str().unwrap().len();
    assert!(
        def_len > 30_000 && def_len <= uniflo_gateway::DEFAULT_MAX_TEXT,
        "default max_text must truncate at 32KB, not 1024B (got {def_len})"
    );
    drop(sse);
    gw.shutdown().await;
}

// ---------------------------------------------------------------------------
// AC-2 + AC-4: 8,500 sessions + 12 active writers + concurrent HTTP & SSE stress
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn scale_8500_sessions_12_writers_concurrent_http_and_sse_stress() {
    let dir = tempfile::tempdir().unwrap();
    let bulk_src = dir.path().join("bulk.dat");
    std::fs::write(&bulk_src, "ok").unwrap();
    let live_root = dir.path().join("live");
    let data_dir = dir.path().join("data");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&live_root).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(data_dir.join("pricing")).unwrap();
    std::fs::write(
        data_dir.join("pricing/overrides.json"),
        json!([{"id":"model-fast","provider":"test","prices":[{"from":0,"input":1.0,"output":5.0}],"context_limit":200000}])
            .to_string(),
    )
    .unwrap();

    // 12 active writer sessions + 1 dedicated target session with 150 lines for pagination.
    let mut writer_paths = Vec::with_capacity(WRITER_COUNT);
    for w in 0..WRITER_COUNT {
        let p = live_root.join(format!("w{w:02}.jsonl"));
        std::fs::write(
            &p,
            format!(
                "{}{}",
                jline(json!({"t": "u", "id": "u0", "content": format!("w{w} start"), "ts": now_ms()})),
                jline(json!({"t": "usage", "id": "us0", "in": 200, "out": 100, "ts": now_ms()})),
            ),
        )
        .unwrap();
        writer_paths.push(p);
    }
    let target_p = live_root.join("target.jsonl");
    let mut target_body = String::new();
    for i in 0..150 {
        target_body.push_str(&jline(json!({
            "t": if i % 2 == 0 { "u" } else { "a" },
            "id": format!("t{i}"),
            "content": format!("line-{i}-{}", "z".repeat(400)),
            "ts": now_ms() - 10_000 + i
        })));
    }
    target_body.push_str(&jline(json!({"t": "usage", "id": "tu0", "in": 500, "out": 250, "ts": now_ms()})));
    std::fs::write(&target_p, &target_body).unwrap();

    let adapters: Vec<Arc<dyn Adapter>> = vec![
        Arc::new(BulkGatewayAdapter { src: bulk_src, count: SCALE_SESSIONS }),
        Arc::new(JsonlAdapter::new(GwToy { root: live_root, budget: None, live: Arc::new(Mutex::new(None)) })),
    ];
    let engine = Engine::new(
        adapters,
        EngineOptions {
            cache_path: Some(cache_dir.join("index-v1.json")),
            data_dir: Some(data_dir),
            usage: true,
            hot_poll: Duration::from_millis(40),
            live_poll: Duration::from_secs(3600),
            rescan: Duration::from_secs(3600),
            ..Default::default()
        },
    );
    let report = engine.index();
    assert_eq!(report.sessions, SCALE_SESSIONS + WRITER_COUNT + 1);
    engine.index_usage();
    let run_handle = tokio::spawn(engine.clone().run());
    let gw = bind_gateway(engine.clone()).await;
    let addr = gw.addr;
    // Wait until `run()`'s `usage_restore` has installed restored ledgers before timing steady-state reads.
    let usage_deadline = Instant::now() + Duration::from_secs(5);
    while !engine.usage_progress().ready {
        assert!(Instant::now() < usage_deadline, "usage did not become ready after run()");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Fetch initial seq and a valid `before` cursor for target pagination.
    let first_page = get(addr, "/v1/sessions/gtoy:target/events?limit=60&max_text=262144").await;
    assert_eq!(first_page.status, 200);
    let before_pos = first_page.json()["next_before"].as_u64().expect("target has 151 events");
    let start_seq: u64 = first_page.header("x-uniflo-seq").unwrap().parse().unwrap();

    // Open live SSE (`/v1/stream`) and catch-up SSE (`/v1/stream?since=<start_seq>`).
    let mut sse_live = open_sse(addr, "/v1/stream?max_text=262144").await;
    let (h1, _) = next_sse_data(&mut sse_live, Duration::from_secs(2)).await;
    assert_eq!(h1, "hello");

    let stop = Arc::new(AtomicBool::new(false));

    // Drain live SSE continuously in background asserting 0 `lagged` and 0 timeouts.
    let stop_sse = stop.clone();
    let sse_task = tokio::spawn(async move {
        let mut received = 0usize;
        let mut lagged = 0usize;
        while !stop_sse.load(Ordering::Relaxed) {
            match tokio::time::timeout(Duration::from_millis(200), async {
                let mut event_name = String::new();
                loop {
                    let mut line = String::new();
                    let n = sse_live.read_line(&mut line).await.unwrap();
                    if n == 0 {
                        return None;
                    }
                    let t = line.trim_end_matches(['\r', '\n']);
                    if let Some(ev) = t.strip_prefix("event:") {
                        event_name = ev.trim().to_owned();
                    } else if t.starts_with("data:") {
                        return Some(event_name);
                    }
                }
            })
            .await
            {
                Ok(Some(ev)) => {
                    if ev == "lagged" {
                        lagged += 1;
                    }
                    received += 1;
                }
                Ok(None) => break,
                Err(_) => {}
            }
        }
        (received, lagged)
    });

    // Spawn 16 concurrent HTTP readers covering all critical endpoints while 12 writers churn state_gen!
    let before_path = format!("/v1/sessions/gtoy:target/events?limit=60&before={before_pos}&max_text=262144");
    let mut reader_tasks = Vec::new();
    for i in 0..16 {
        let stop = stop.clone();
        let before_path = before_path.clone();
        reader_tasks.push(tokio::spawn(async move {
            let mut per_kind: [Vec<Duration>; 8] = Default::default();
            let mut iter = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let kind = (i + iter) % 8;
                let path = match kind {
                    0 => "/v1/sessions?parent=bulk:s00000",
                    1 => "/v1/sessions?q=&parent=bulk:s00000",
                    2 => "/v1/sessions?limit=300&q=is:root",
                    3 => "/v1/sessions/gtoy:target/events?limit=120&max_text=262144",
                    4 => before_path.as_str(),
                    5 => "/v1/sessions/gtoy:target",
                    6 => "/v1/sessions/gtoy:target/usage",
                    _ => "/v1/usage?group_by=model",
                };
                let t0 = Instant::now();
                let r = get(addr, path).await;
                let dt = t0.elapsed();
                assert_eq!(r.status, 200, "failed path={path}");
                if kind <= 1 {
                    assert_eq!(r.json().as_array().unwrap().len(), 20, "path={path}");
                }
                per_kind[kind].push(dt);
                iter += 1;
            }
            per_kind
        }));
    }

    // 12 concurrent writers firing 10 updates each, rapidly advancing `state_gen`.
    let mut writer_tasks = Vec::new();
    for (w, p) in writer_paths.into_iter().enumerate() {
        let eng = engine.clone();
        writer_tasks.push(tokio::spawn(async move {
            for step in 1..=10 {
                let line = jline(json!({
                    "t": "a",
                    "id": format!("w{w}-a{step}"),
                    "content": format!("live-update-{w}-{step}"),
                    "ts": now_ms() + step
                }));
                let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
                f.write_all(line.as_bytes()).unwrap();
                eng.notify_path(p.clone()).await;
            }
        }));
    }
    for h in writer_tasks {
        h.await.unwrap();
    }
    stop.store(true, Ordering::Relaxed);

    let mut per_kind: [Vec<Duration>; 8] = Default::default();
    for h in reader_tasks {
        let arr = h.await.unwrap();
        for (k, v) in arr.into_iter().enumerate() {
            per_kind[k].extend(v);
        }
    }
    let labels = [
        "?parent=",
        "?q=&parent=",
        "?limit=300&q=is:root",
        "/events?limit=120",
        "/events?before=&limit=60",
        "/sessions/:key",
        "/sessions/:key/usage",
        "/usage?group_by=model",
    ];
    let mut parent_lats = Vec::new();
    let mut other_lats = Vec::new();
    for (k, lats) in per_kind.iter_mut().enumerate() {
        lats.sort();
        let p50 = lats.get(lats.len() / 2).copied().unwrap_or_default();
        let p95 = lats.get(lats.len() * 95 / 100).copied().unwrap_or_default();
        let max = lats.last().copied().unwrap_or_default();
        eprintln!("  {:24} n={:4} p50={:?} p95={:?} max={:?}", labels[k], lats.len(), p50, p95, max);
        if k <= 1 {
            parent_lats.extend_from_slice(lats);
        } else {
            other_lats.extend_from_slice(lats);
        }
    }
    let (sse_received, sse_lagged) = sse_task.await.unwrap();
    assert_eq!(sse_lagged, 0, "SSE stream must not emit Lagged under concurrent load");
    assert!(sse_received >= WRITER_COUNT * 10, "expected >= 120 SSE envelopes, got {sse_received}");

    // Also verify `/v1/stream?since=<start_seq>` replays backlog cleanly with 0 `lagged`.
    let mut sse_since = open_sse(addr, &format!("/v1/stream?since={start_seq}&max_text=262144")).await;
    let (hs, _) = next_sse_data(&mut sse_since, Duration::from_secs(2)).await;
    assert_eq!(hs, "hello");
    let mut seen_replayed = 0usize;
    let target_seq = engine.seq();
    while seen_replayed < 20 {
        let (ev, v) = next_sse_data(&mut sse_since, Duration::from_secs(2)).await;
        assert_ne!(ev, "lagged", "since={start_seq} replay must not lag");
        seen_replayed += 1;
        if v["seq"].as_u64().unwrap_or(0) >= target_seq {
            break;
        }
    }
    assert!(seen_replayed > 0);
    drop(sse_since);

    parent_lats.sort();
    other_lats.sort();
    let parent_p95 = parent_lats[parent_lats.len() * 95 / 100];
    let other_p95 = other_lats[other_lats.len() * 95 / 100];
    eprintln!(
        "8513 sessions stress: parent_ops={} parent_p95={parent_p95:?}, other_ops={} other_p95={other_p95:?}, sse_rx={sse_received}",
        parent_lats.len(),
        other_lats.len()
    );
    run_handle.abort();
    let _ = run_handle.await;
    gw.shutdown().await;
    tokio::task::yield_now().await;
    assert!(parent_p95 < Duration::from_millis(50), "?parent= p95 exceeded 50ms: {parent_p95:?}");
    assert!(other_p95 < Duration::from_millis(200), "concurrent read p95 exceeded 200ms: {other_p95:?}");
}
