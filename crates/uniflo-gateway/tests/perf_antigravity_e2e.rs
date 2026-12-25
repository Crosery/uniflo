//! Ticket 03 end-to-end verification: real `WithSidecars<Antigravity>` + `Engine::run` +
//! `uniflo_gateway::router_with` over loopback TCP under 32MB+ active Antigravity JSONL +
//! large BLOB `conversations/<id>.db` + large BLOB `conversation_summaries.db` + 12 active writers.

use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use uniflo_core::{Adapter, Engine, EngineOptions, HistoryQuery};
use uniflo_gateway::{GuardOptions, Services};

const WRITER_COUNT: usize = 12;
const TARGET_JSONL_MIN_BYTES: usize = 33 * 1024 * 1024;
const CONV_DB_BLOB_ROWS: i64 = 160;
const CONV_DB_BLOB_SIZE: usize = 256 * 1024; // ~40 MiB step_payload BLOBs
const SUMMARY_DB_ROWS: usize = 320;
const SUMMARY_DB_BLOB_SIZE: usize = 96 * 1024; // ~30 MiB raw_summary BLOBs
const CHILD_COUNT: usize = 16;

static HOME_ENV_LOCK: Mutex<()> = Mutex::new(());

fn new_real_antigravity_adapter(home_dir: &Path) -> Arc<dyn Adapter> {
    let _guard = HOME_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = std::env::var_os("UNIFLO_HOME");
    // SAFETY: Serialized by `HOME_ENV_LOCK`; `antigravity::adapters()` reads `UNIFLO_HOME` once synchronously.
    unsafe {
        std::env::set_var("UNIFLO_HOME", home_dir);
    }
    let adapter = uniflo_adapters::antigravity::adapters().pop().expect("antigravity adapter");
    // SAFETY: Paired restoration under `HOME_ENV_LOCK`.
    unsafe {
        match prev {
            Some(v) => std::env::set_var("UNIFLO_HOME", v),
            None => std::env::remove_var("UNIFLO_HOME"),
        }
    }
    adapter
}

// ---------------------------------------------------------------------------
// Minimal HTTP/1.1 + SSE loopback client helpers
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
// Antigravity synthetic fixture builders (protobuf + SQLite + 32MB+ JSONL)
// ---------------------------------------------------------------------------

fn push_varint(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

fn pb_varint(field: u64, v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    push_varint(&mut out, field << 3);
    push_varint(&mut out, v);
    out
}

fn pb_bytes(field: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    push_varint(&mut out, (field << 3) | 2);
    push_varint(&mut out, payload.len() as u64);
    out.extend_from_slice(payload);
    out
}

fn encode_step_metadata(
    model_enum: u64,
    input: u64,
    output: u64,
    cache_write: u64,
    cache_read: u64,
    thinking: u64,
) -> Vec<u8> {
    let mut usage = Vec::new();
    for (f, v) in [(1, model_enum), (2, input), (3, output), (4, cache_write), (5, cache_read), (9, thinking)] {
        if v != 0 {
            usage.extend_from_slice(&pb_varint(f, v));
        }
    }
    let mut step = Vec::new();
    step.extend_from_slice(&pb_bytes(9, &usage));
    if model_enum != 0 {
        step.extend_from_slice(&pb_varint(11, model_enum));
    }
    step
}

fn step_line(step: i64, ty: &str, status: &str, extra: Value) -> String {
    let mut o = json!({
        "step_index": step,
        "source": "MODEL",
        "type": ty,
        "status": status,
        "created_at": "2026-12-25T05:00:00Z"
    });
    o.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    format!("{o}\n")
}

fn write_transcript(base: &Path, id: &str, content: &str) -> PathBuf {
    let p = base.join("brain").join(id).join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, content).unwrap();
    p
}

fn build_large_summary_db(sdb: &Path) {
    fs::create_dir_all(sdb.parent().unwrap()).unwrap();
    let conn = Connection::open(sdb).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         CREATE TABLE conversation_summaries (
             conversation_id TEXT PRIMARY KEY,
             title TEXT,
             workspace_uris TEXT,
             parent_conversation_id TEXT,
             agent_name TEXT,
             last_modified_time TEXT,
             raw_summary BLOB
         );
         CREATE INDEX idx_summary_lmt ON conversation_summaries(last_modified_time);",
    )
    .unwrap();
    let blob = vec![0x5au8; SUMMARY_DB_BLOB_SIZE];
    conn.execute_batch("BEGIN").unwrap();
    {
        let mut st = conn.prepare("INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)").unwrap();
        st.execute(rusqlite::params![
            "big-conv",
            "Big Active Session",
            r#"["file:///Users/dev/uniflo-e2e"]"#,
            "",
            "coordinator",
            "2026-12-25T05:00:00.000000+00:00",
            &blob
        ])
        .unwrap();
        for c in 0..CHILD_COUNT {
            st.execute(rusqlite::params![
                format!("child-{c:02}"),
                format!("Child Worker {c}"),
                r#"["file:///Users/dev/uniflo-e2e"]"#,
                "big-conv",
                format!("worker-{c}"),
                format!("2026-12-25T05:00:{:02}.100000+00:00", (c % 50) + 1),
                &blob
            ])
            .unwrap();
        }
        for i in 0..SUMMARY_DB_ROWS {
            st.execute(rusqlite::params![
                format!("bg-{i:04}"),
                format!("Background Session {i}"),
                r#"["file:///Users/dev/bg"]"#,
                "",
                "coder",
                "2026-12-25T04:00:00+00:00",
                &blob
            ])
            .unwrap();
        }
    }
    conn.execute_batch("COMMIT").unwrap();
}

fn build_large_conv_db(cdb: &Path, total_steps: i64) {
    fs::create_dir_all(cdb.parent().unwrap()).unwrap();
    let conn = Connection::open(cdb).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         CREATE TABLE trajectory_metadata_blob (data BLOB);
         CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB, step_payload BLOB);",
    )
    .unwrap();
    let uri = b"file:///Users/dev/uniflo-e2e";
    let cwd_blob = pb_bytes(1, uri);
    conn.execute("INSERT INTO trajectory_metadata_blob (data) VALUES (?1)", [cwd_blob]).unwrap();

    let payload_blob = vec![0xa5u8; CONV_DB_BLOB_SIZE];
    conn.execute_batch("BEGIN").unwrap();
    {
        let mut st = conn.prepare("INSERT INTO steps (idx, metadata, step_payload) VALUES (?1, ?2, ?3)").unwrap();
        // Store 40 MiB of step_payload across the newest CONV_DB_BLOB_ROWS steps + real protobuf metadata
        // for every planner/checkpoint step near the tail so pagination + cold read enrich from DB.
        let start_heavy = (total_steps - CONV_DB_BLOB_ROWS).max(0);
        for idx in start_heavy..total_steps {
            let meta = encode_step_metadata(1026, 1500, 400, 320, 9000, 140);
            st.execute(rusqlite::params![idx, meta, &payload_blob]).unwrap();
        }
        // Also populate earlier tail-adjacent pages (used by &before= pagination checks).
        let earlier_start = (start_heavy - 300).max(0);
        for idx in earlier_start..start_heavy {
            let meta = encode_step_metadata(1535, 1100, 260, 180, 6000, 90);
            st.execute(rusqlite::params![idx, meta, Option::<Vec<u8>>::None]).unwrap();
        }
    }
    conn.execute_batch("COMMIT").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn antigravity_e2e_32mb_jsonl_large_sqlite_paging_and_12_writer_concurrency() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let cache_dir = dir.path().join("cache");
    let data_dir = dir.path().join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();
    fs::create_dir_all(data_dir.join("pricing")).unwrap();
    fs::write(
        data_dir.join("pricing/overrides.json"),
        json!([
            {"id":"claude-opus-4-6-thinking","provider":"anthropic","prices":[{"from":0,"input":5.0,"output":25.0,"cache_read":0.5,"cache_write":6.25}],"context_limit":200000},
            {"id":"gemini-4-neon-xhigh","provider":"google","prices":[{"from":0,"input":2.0,"output":12.0,"cache_read":0.2}],"context_limit":1000000}
        ])
        .to_string(),
    )
    .unwrap();

    let base = home.join(".gemini/antigravity-cli");
    let sdb = base.join("conversation_summaries.db");
    build_large_summary_db(&sdb);

    // Create 32MB+ active Antigravity JSONL for `big-conv`, placing >32KB (~52KB) Chinese
    // payloads in BOTH the newest page and an earlier page reached via `&before=`.
    let big_tx = base.join("brain/big-conv/.system_generated/logs/transcript.jsonl");
    fs::create_dir_all(big_tx.parent().unwrap()).unwrap();

    let long_cn_older = format!("旧页超长中文载荷🙂{}旧页尾部标记", "中".repeat(16_000));
    let long_cn_newest = format!("新页超长中文载荷🙂{}新页尾部标记", "文".repeat(16_000));
    assert!(long_cn_older.len() > 48_000 && long_cn_older.len() < 262_144);
    assert!(long_cn_newest.len() > 48_000 && long_cn_newest.len() < 262_144);

    let bulk_pad = "P".repeat(28_000);
    let mut step = 0i64;
    let mut bytes_written = 0usize;
    {
        let mut f = std::io::BufWriter::new(fs::File::create(&big_tx).unwrap());
        while bytes_written < TARGET_JSONL_MIN_BYTES {
            let u = step_line(
                step,
                "USER_INPUT",
                "DONE",
                json!({"source": "USER_EXPLICIT", "content": format!("<USER_REQUEST>\nturn-{step}\n</USER_REQUEST>")}),
            );
            let p = step_line(
                step + 1,
                "PLANNER_RESPONSE",
                "DONE",
                json!({"thinking": "analyze", "content": bulk_pad, "model": "claude-opus-4-6-thinking", "input_tokens": 100, "output_tokens": 50}),
            );
            f.write_all(u.as_bytes()).unwrap();
            f.write_all(p.as_bytes()).unwrap();
            bytes_written += u.len() + p.len();
            step += 2;
        }
        // Append 240 structured tail steps (~360 events across 3+ pages of limit=120), embedding
        // the two >32KB Chinese messages in an older page and the newest page respectively.
        let older_cn_step = step + 40;
        let newest_cn_step = step + 220;
        for offset in 0..240i64 {
            let cur = step + offset;
            let line = if cur == older_cn_step {
                step_line(
                    cur,
                    "USER_INPUT",
                    "DONE",
                    json!({"source": "USER_EXPLICIT", "content": format!("<USER_REQUEST>\n{long_cn_older}\n</USER_REQUEST>")}),
                )
            } else if cur == newest_cn_step {
                step_line(
                    cur,
                    "USER_INPUT",
                    "DONE",
                    json!({"source": "USER_EXPLICIT", "content": format!("<USER_REQUEST>\n{long_cn_newest}\n</USER_REQUEST>")}),
                )
            } else if offset % 3 == 0 {
                step_line(
                    cur,
                    "USER_INPUT",
                    "DONE",
                    json!({"source": "USER_EXPLICIT", "content": format!("tail-u-{cur}")}),
                )
            } else if offset % 3 == 1 {
                // Omit inline `cache_write`/`thinking_output_tokens` so DB enrichment must populate them.
                step_line(
                    cur,
                    "PLANNER_RESPONSE",
                    "DONE",
                    json!({
                        "thinking": format!("th-{cur}"),
                        "content": format!("ans-{cur}"),
                        "input_tokens": 1500,
                        "output_tokens": 400
                    }),
                )
            } else {
                step_line(cur, "CHECKPOINT", "DONE", json!({"content": format!("cp-{cur}")}))
            };
            f.write_all(line.as_bytes()).unwrap();
        }
        step += 240;
        f.flush().unwrap();
    }
    let tx_size = fs::metadata(&big_tx).unwrap().len();
    assert!(tx_size >= TARGET_JSONL_MIN_BYTES as u64, "transcript must be >= 32MB, got {tx_size}");

    let big_cdb = base.join("conversations/big-conv.db");
    build_large_conv_db(&big_cdb, step);
    let cdb_size = fs::metadata(&big_cdb).unwrap().len();
    assert!(cdb_size >= 30 * 1024 * 1024, "conv db must be >= 30MB, got {cdb_size}");

    // 16 child sessions whose parent is `big-conv` (via conversation_summaries.db).
    for c in 0..CHILD_COUNT {
        write_transcript(
            &base,
            &format!("child-{c:02}"),
            &(step_line(0, "USER_INPUT", "DONE", json!({"content": format!("child task {c}")}))
                + &step_line(
                    1,
                    "PLANNER_RESPONSE",
                    "DONE",
                    json!({"content": format!("child done {c}"), "model": "claude-opus-4-6-thinking", "input_tokens": 200, "output_tokens": 80}),
                )),
        );
    }

    // 12 active concurrent Antigravity writers (root sessions) + extra root sessions so
    // `?limit=300&q=is:root` exercises real root listing.
    let mut writer_paths = Vec::with_capacity(WRITER_COUNT);
    for w in 0..WRITER_COUNT {
        let p = write_transcript(
            &base,
            &format!("writer-{w:02}"),
            &(step_line(0, "USER_INPUT", "DONE", json!({"content": format!("writer {w} start")}))
                + &step_line(
                    1,
                    "PLANNER_RESPONSE",
                    "DONE",
                    json!({"content": format!("writer {w} init"), "model": "gemini-4-neon-xhigh", "input_tokens": 300, "output_tokens": 100}),
                )),
        );
        writer_paths.push(p);
    }

    let adapter = new_real_antigravity_adapter(&home);
    let engine = Engine::new(
        vec![adapter.clone()],
        EngineOptions {
            cache_path: Some(cache_dir.join("index-v1.json")),
            data_dir: Some(data_dir),
            usage: true,
            hot_poll: Duration::from_millis(50),
            live_poll: Duration::from_secs(3600),
            rescan: Duration::from_secs(3600),
            ..Default::default()
        },
    );
    let report = engine.index();
    assert_eq!(report.sessions, 1 + CHILD_COUNT + WRITER_COUNT);
    assert_eq!(report.errors, 0);
    let stats = engine.stats();
    assert_eq!(stats.bad_lines, 0);
    assert_eq!(stats.read_errors, 0);
    engine.index_usage();

    let run_handle = tokio::spawn(engine.clone().run());
    let gw = bind_gateway(engine.clone()).await;
    let addr = gw.addr;

    let usage_deadline = Instant::now() + Duration::from_secs(10);
    while !engine.usage_progress().ready {
        assert!(Instant::now() < usage_deadline, "usage ledger did not become ready");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 1) COLD READ of 32MB+ JSONL + 40MB conv DB via gateway: MUST be < 1000ms and preserve
    //    >32KB Chinese text + DB-enriched usage (`cache_write == 320`, `reasoning == 140`).
    let t_cold = Instant::now();
    let cold_resp = get(addr, "/v1/sessions/antigravity:big-conv/events?limit=120&max_text=262144").await;
    let cold_elapsed = t_cold.elapsed();
    assert_eq!(cold_resp.status, 200);
    let cold_json = cold_resp.json();
    let cold_events = cold_json["events"].as_array().unwrap();
    assert!(!cold_events.is_empty());
    let page1_next = cold_json["next_before"].as_u64().expect("32MB+ transcript must have older pages");
    assert!(
        cold_elapsed < Duration::from_millis(1000),
        "32MB+ Antigravity cold read exceeded 1000ms: {cold_elapsed:?}"
    );
    let newest_cn_ev = cold_events
        .iter()
        .find(|e| e["text"].as_str().is_some_and(|t| t == long_cn_newest))
        .expect("newest >32KB Chinese payload must be intact with max_text=262144");
    assert!(!newest_cn_ev["truncated"].as_bool().unwrap_or(false));
    assert!(
        cold_events.iter().any(|e| {
            e["kind"] == "usage"
                && e["cache_write"].as_u64() == Some(320)
                && e["reasoning"].as_u64() == Some(140)
                && e["model"].as_str() == Some("claude-opus-4-6-thinking")
        }),
        "DB-enriched usage (cache_write=320, reasoning=140, model=claude-opus-4-6-thinking) missing from cold page"
    );

    // Default `max_text` (no query param) must truncate at 32KB, NOT 1024B.
    let def_resp = get(addr, "/v1/sessions/antigravity:big-conv/events?limit=120").await;
    assert_eq!(def_resp.status, 200);
    let def_cn_ev = def_resp.json()["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == newest_cn_ev["id"])
        .cloned()
        .expect("newest Chinese event present under default max_text");
    assert_eq!(def_cn_ev["truncated"], true);
    let def_len = def_cn_ev["text"].as_str().unwrap().len();
    assert!(
        def_len > 30_000 && def_len <= uniflo_gateway::DEFAULT_MAX_TEXT,
        "default max_text must truncate at 32KB, not 1024B (got {def_len})"
    );

    // 2) Consecutive `&before=` backward pagination over 4 pages: verify exact equivalence against
    //    direct `adapter.history`, monotonic `pos`, 0 duplicate ids, and older >32KB Chinese text.
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut found_older_cn = false;
    let mut cursor_before: Option<u64> = None;
    for page_idx in 0..4 {
        let url = match cursor_before {
            Some(b) => format!("/v1/sessions/antigravity:big-conv/events?limit=120&before={b}&max_text=262144"),
            None => "/v1/sessions/antigravity:big-conv/events?limit=120&max_text=262144".to_owned(),
        };
        let r = get(addr, &url).await;
        assert_eq!(r.status, 200);
        let j = r.json();
        let evs = j["events"].as_array().unwrap();
        assert!(!evs.is_empty(), "page {page_idx} unexpectedly empty");

        let ref_evs =
            adapter.history(&big_tx, "big-conv", &HistoryQuery { before: cursor_before, limit: 120 }).unwrap();
        let got_ids: Vec<&str> = evs.iter().map(|e| e["id"].as_str().unwrap()).collect();
        let ref_ids: Vec<&str> = ref_evs.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(got_ids, ref_ids, "page {page_idx} ids diverged from adapter.history");

        let mut prev_pos = 0u64;
        for e in evs {
            let id = e["id"].as_str().unwrap().to_owned();
            assert!(seen_ids.insert(id.clone()), "duplicate event id across pages: {id}");
            let pos = e["pos"].as_u64().unwrap();
            assert!(pos >= prev_pos, "events inside page {page_idx} not ordered by pos");
            if let Some(b) = cursor_before {
                assert!(pos < b, "page {page_idx} pos {pos} not strictly < before {b}");
            }
            prev_pos = pos;
            if e["text"].as_str() == Some(long_cn_older.as_str()) {
                assert!(!e["truncated"].as_bool().unwrap_or(false));
                found_older_cn = true;
            }
        }
        cursor_before = j["next_before"].as_u64();
        assert!(cursor_before.is_some(), "expected further older pages after page {page_idx}");
    }
    assert!(found_older_cn, "failed to observe intact >32KB Chinese text across &before= pages");

    // 3) Concurrent stress: 12 active writers appending real Antigravity transcript lines +
    //    updating conversation_summaries.db WAL while 12 HTTP readers hammer all endpoints +
    //    live SSE + catch-up SSE (`since=`).
    let start_seq: u64 = cold_resp.header("x-uniflo-seq").unwrap().parse().unwrap();
    let mut sse_live = open_sse(addr, "/v1/stream?max_text=262144").await;
    let (h_ev, _) = next_sse_data(&mut sse_live, Duration::from_secs(2)).await;
    assert_eq!(h_ev, "hello");

    let stop = Arc::new(AtomicBool::new(false));
    let sse_count = Arc::new(AtomicUsize::new(0));
    let sse_saw_big = Arc::new(AtomicBool::new(false));
    let sse_notify = Arc::new(Notify::new());
    let stop_sse = stop.clone();
    let sse_count_task = sse_count.clone();
    let sse_saw_big_task = sse_saw_big.clone();
    let sse_notify_task = sse_notify.clone();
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
                    } else if let Some(data) = t.strip_prefix("data:") {
                        return Some((event_name, data.trim().to_owned()));
                    }
                }
            })
            .await
            {
                Ok(Some((ev, data))) => {
                    if ev == "lagged" {
                        lagged += 1;
                    }
                    if ev == "event"
                        && let Ok(v) = serde_json::from_str::<Value>(&data)
                        && v["event"]["text"].as_str().is_some_and(|s| s.starts_with("实时超长中文载荷🙂"))
                    {
                        assert!(!v["event"]["truncated"].as_bool().unwrap_or(false));
                        sse_saw_big_task.store(true, Ordering::Release);
                    }
                    received += 1;
                    sse_count_task.store(received, Ordering::Release);
                    sse_notify_task.notify_waiters();
                }
                Ok(None) => break,
                Err(_) => {}
            }
        }
        (received, lagged, sse_saw_big_task.load(Ordering::Acquire))
    });

    let before_path = format!("/v1/sessions/antigravity:big-conv/events?limit=60&before={page1_next}&max_text=262144");
    const MIN_READER_ITERS: usize = 28;
    let mut reader_tasks = Vec::new();
    for i in 0..12 {
        let stop = stop.clone();
        let before_path = before_path.clone();
        reader_tasks.push(tokio::spawn(async move {
            let mut per_kind: [Vec<Duration>; 7] = Default::default();
            let mut iter = 0usize;
            while iter < MIN_READER_ITERS || !stop.load(Ordering::Relaxed) {
                let kind = (i + iter) % 7;
                let path = match kind {
                    0 => "/v1/sessions/antigravity:big-conv/events?limit=120&max_text=262144",
                    1 => before_path.as_str(),
                    2 => "/v1/sessions?parent=antigravity:big-conv",
                    3 => "/v1/sessions?limit=300&q=is:root",
                    4 => "/v1/sessions/antigravity:big-conv",
                    5 => "/v1/sessions/antigravity:big-conv/usage",
                    _ => "/v1/usage?group_by=model",
                };
                let t0 = Instant::now();
                let r = get(addr, path).await;
                let dt = t0.elapsed();
                assert_eq!(r.status, 200, "failed path={path}");
                if kind == 2 {
                    assert_eq!(r.json().as_array().unwrap().len(), CHILD_COUNT);
                }
                per_kind[kind].push(dt);
                iter += 1;
            }
            per_kind
        }));
    }

    // Also append one >32KB Chinese live message to writer-00 so we verify SSE == /events parity.
    let live_big_cn = format!("实时超长中文载荷🙂{}实时尾标", "测".repeat(15_000));
    assert!(live_big_cn.len() > 45_000);

    let mut writer_tasks = Vec::new();
    for (w, p) in writer_paths.into_iter().enumerate() {
        let eng = engine.clone();
        let live_big = live_big_cn.clone();
        writer_tasks.push(tokio::spawn(async move {
            for s_idx in 2..=9i64 {
                let text = if w == 0 && s_idx == 5 { live_big.clone() } else { format!("w{w}-step-{s_idx}") };
                let line = step_line(
                    s_idx,
                    "PLANNER_RESPONSE",
                    "DONE",
                    json!({"content": text, "model": "gemini-4-neon-xhigh", "input_tokens": 120, "output_tokens": 40}),
                );
                let mut f = OpenOptions::new().append(true).open(&p).unwrap();
                f.write_all(line.as_bytes()).unwrap();
                eng.notify_path(p.clone()).await;
            }
        }));
    }
    // Actively append to `big-conv` itself AND insert new WAL rows into `conversations/big-conv.db`
    // during the concurrent read storm so `/events?limit=120` experiences genuine cache-miss +
    // WAL-invalidation + 33MB backward paging (not pure response-cache hits!).
    let big_conv_writer = {
        let eng = engine.clone();
        let big_tx_live = big_tx.clone();
        let big_cdb_live = big_cdb.clone();
        let start_step = step;
        tokio::spawn(async move {
            for delta in 0..8i64 {
                let s_idx = start_step + delta;
                let cdb_path = big_cdb_live.clone();
                tokio::task::spawn_blocking(move || {
                    let conn = Connection::open(&cdb_path).unwrap();
                    conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA synchronous = NORMAL;").unwrap();
                    let meta = encode_step_metadata(1026, 1600, 420, 350, 9500, 150);
                    conn.execute(
                        "INSERT OR REPLACE INTO steps (idx, metadata, step_payload) VALUES (?1, ?2, NULL)",
                        rusqlite::params![s_idx, meta],
                    )
                    .unwrap();
                })
                .await
                .unwrap();
                let line = step_line(
                    s_idx,
                    "PLANNER_RESPONSE",
                    "DONE",
                    json!({
                        "thinking": format!("live-th-{delta}"),
                        "content": format!("live-big-conv-{delta}"),
                        "input_tokens": 1600,
                        "output_tokens": 420
                    }),
                );
                let mut f = OpenOptions::new().append(true).open(&big_tx_live).unwrap();
                f.write_all(line.as_bytes()).unwrap();
                eng.notify_path(big_tx_live.clone()).await;
            }
        })
    };

    // Concurrently update conversation_summaries.db WAL while readers and writers run.
    let sdb_writer = {
        let sdb = sdb.clone();
        tokio::task::spawn_blocking(move || {
            let conn = Connection::open(&sdb).unwrap();
            conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA synchronous = NORMAL;").unwrap();
            for tick in 0..8 {
                conn.execute(
                    "UPDATE conversation_summaries SET title = ?1, last_modified_time = ?2 WHERE conversation_id = 'bg-0001'",
                    rusqlite::params![
                        format!("Updated Title {tick}"),
                        format!("2026-12-25T05:01:{tick:02}.250000+00:00")
                    ],
                )
                .unwrap();
            }
        })
    };

    for h in writer_tasks {
        h.await.unwrap();
    }
    big_conv_writer.await.unwrap();
    sdb_writer.await.unwrap();

    // Wait deterministically until live SSE has observed all expected writer events + big Chinese payload.
    let min_expected_sse = WRITER_COUNT * 8;
    let sse_wait_deadline = Instant::now() + Duration::from_secs(5);
    while sse_count.load(Ordering::Acquire) < min_expected_sse || !sse_saw_big.load(Ordering::Acquire) {
        let rem = sse_wait_deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "SSE stream did not deliver all live updates before timeout");
        let _ = tokio::time::timeout(rem, sse_notify.notified()).await;
    }
    stop.store(true, Ordering::Relaxed);

    let mut per_kind: [Vec<Duration>; 7] = Default::default();
    for h in reader_tasks {
        let arr = h.await.unwrap();
        for (k, v) in arr.into_iter().enumerate() {
            per_kind[k].extend(v);
        }
    }
    let labels = [
        "/events?limit=120",
        "/events?before=&limit=60",
        "?parent=big-conv",
        "?limit=300&q=is:root",
        "/sessions/:key",
        "/sessions/:key/usage",
        "/usage?group_by=model",
    ];
    let mut all_lats = Vec::new();
    for (k, lats) in per_kind.iter_mut().enumerate() {
        lats.sort();
        assert!(!lats.is_empty(), "endpoint {} had 0 samples", labels[k]);
        let p50 = lats[lats.len() / 2];
        let p95 = lats[lats.len() * 95 / 100];
        let max = *lats.last().unwrap();
        eprintln!("  {:24} n={:4} p50={:?} p95={:?} max={:?}", labels[k], lats.len(), p50, p95, max);
        assert!(p95 < Duration::from_millis(200), "{} p95 exceeded 200ms: {p95:?}", labels[k]);
        all_lats.extend_from_slice(lats);
    }

    let (sse_received, sse_lagged, saw_live_big_cn) = sse_task.await.unwrap();
    assert_eq!(sse_lagged, 0, "SSE stream emitted Lagged frames");
    assert!(sse_received >= WRITER_COUNT * 8, "expected >= 96 SSE events, got {sse_received}");
    assert!(saw_live_big_cn, "SSE stream did not deliver intact >32KB Chinese live message");

    // Verify live appends + WAL enrichment on 33MB active `big-conv` landed in `/events`.
    let live_big_resp = get(addr, "/v1/sessions/antigravity:big-conv/events?limit=120&max_text=262144").await;
    assert_eq!(live_big_resp.status, 200);
    let live_big_evs = live_big_resp.json()["events"].as_array().unwrap().clone();
    assert!(
        live_big_evs.iter().any(|e| e["text"].as_str() == Some("live-big-conv-7")),
        "live append to 33MB big-conv must be visible in /events"
    );
    assert!(
        live_big_evs.iter().any(|e| {
            e["kind"] == "usage" && e["cache_write"].as_u64() == Some(350) && e["reasoning"].as_u64() == Some(150)
        }),
        "WAL-inserted step metadata on 40MB big-conv.db must enrich live /events usage"
    );

    // Verify writer-00's `/events?max_text=262144` matches the exact live >32KB Chinese SSE payload.
    let w0_resp = get(addr, "/v1/sessions/antigravity:writer-00/events?limit=60&max_text=262144").await;
    assert_eq!(w0_resp.status, 200);
    assert!(
        w0_resp.json()["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["text"].as_str() == Some(live_big_cn.as_str()) && !e["truncated"].as_bool().unwrap_or(false)),
        "/events?max_text=262144 must match live SSE >32KB Chinese payload"
    );

    // Verify `/v1/stream?since=<start_seq>` replays cleanly with 0 `lagged`.
    let mut sse_since = open_sse(addr, &format!("/v1/stream?since={start_seq}&max_text=262144")).await;
    let (hs, _) = next_sse_data(&mut sse_since, Duration::from_secs(2)).await;
    assert_eq!(hs, "hello");
    let mut replayed = 0usize;
    let target_seq = engine.seq();
    while replayed < 20 {
        let (ev, v) = next_sse_data(&mut sse_since, Duration::from_secs(2)).await;
        assert_ne!(ev, "lagged", "since={start_seq} replay lagged");
        replayed += 1;
        if v["seq"].as_u64().unwrap_or(0) >= target_seq {
            break;
        }
    }
    assert!(replayed > 0);
    drop(sse_since);

    all_lats.sort();
    let overall_p95 = all_lats[all_lats.len() * 95 / 100];
    eprintln!(
        "Antigravity E2E (tx={}MB, cdb={}MB): cold={cold_elapsed:?}, ops={}, overall_p95={overall_p95:?}, sse_rx={sse_received}",
        tx_size / (1024 * 1024),
        cdb_size / (1024 * 1024),
        all_lats.len()
    );
    assert!(overall_p95 < Duration::from_millis(200), "overall p95 exceeded 200ms: {overall_p95:?}");

    run_handle.abort();
    let _ = run_handle.await;
    gw.shutdown().await;
    tokio::task::yield_now().await;
}
