//! End-to-end test of optional cross-agent messaging with the real `uniflo` binary:
//! lazy disk creation, default-off MCP tools vs `mcp --message`, CLI `message send/inbox/ack`,
//! and silent `message hook` injection (and offline safety).

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_uniflo");

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

struct Env {
    dir: tempfile::TempDir,
    url: String,
    daemon: Option<Child>,
}

impl Env {
    fn start() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let proj = root.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let claude = root.join(".claude/projects/-proj");
        std::fs::create_dir_all(&claude).unwrap();
        let now = now_ms();
        std::fs::write(
            claude.join("alpha.jsonl"),
            format!(
                "{}\n",
                json!({"type":"user","uuid":"u1","timestamp":now - 500,"cwd":proj,"message":{"role":"user","content":"working on backend"}})
            ),
        )
        .unwrap();

        let port = free_port();
        let bind = format!("127.0.0.1:{port}");
        let url = format!("http://{bind}");
        let mut cmd = base_cmd(root, &url);
        let child = cmd
            .args(["daemon", "-f", "--bind", &bind, "--no-fts", "--no-cache", "--no-update-check", "--no-price-sync"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if std::net::TcpStream::connect(&bind).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Env { dir, url, daemon: Some(child) }
    }

    fn cmd(&self) -> Command {
        base_cmd(self.dir.path(), &self.url)
    }

    fn data_dir(&self) -> PathBuf {
        self.dir.path().join("data")
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if let Some(mut c) = self.daemon.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn base_cmd(root: &Path, url: &str) -> Command {
    let mut c = Command::new(BIN);
    c.env("HOME", root)
        .env("USERPROFILE", root)
        .env("UNIFLO_HOME", root)
        .env("UNIFLO_DATA_DIR", root.join("data"))
        .env("UNIFLO_CACHE_DIR", root.join("cache"))
        .env("UNIFLO_CONFIG_DIR", root.join("config"))
        .env("UNIFLO_URL", url)
        .env("UNIFLO_LANG", "en")
        .env("UNIFLO_NO_SETUP", "1")
        .env("UNIFLO_NO_TERM_PROBE", "1")
        .env("NO_COLOR", "1")
        .env_remove("UNIFLO_TOKEN")
        .env_remove("UNIFLO_SESSION_KEY")
        .env_remove("UNIFLO_WAKE_HOP")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("CLAUDE_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME");
    c
}

fn mcp_roundtrip(env: &Env, extra_args: &[&str], requests: &[Value]) -> Vec<Value> {
    let mut cmd = env.cmd();
    cmd.arg("mcp").args(extra_args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for r in requests {
        writeln!(stdin, "{r}").unwrap();
    }
    drop(stdin);
    let out: Vec<Value> = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(&l).unwrap())
        .filter(|v: &Value| v.get("id").is_some())
        .collect();
    assert!(child.wait().unwrap().success());
    out
}

#[test]
fn opt_in_mcp_cli_and_silent_hook_end_to_end() {
    let env = Env::start();

    // 1. Lazy disk creation: no messages directory until first message is sent.
    assert!(!env.data_dir().join("messages").exists());

    // 2. Default `uniflo mcp` exposes only the 10 read-only tools.
    let replies = mcp_roundtrip(&env, &[], &[json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})]);
    assert_eq!(replies[0]["result"]["tools"].as_array().unwrap().len(), 10);

    // 3. Opt-in `uniflo mcp --message` sends, lists inbox, and acks end-to-end.
    let replies = mcp_roundtrip(
        &env,
        &["--message"],
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                "name":"uniflo_peers",
                "arguments":{"structured":true}
            }}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
                "name":"uniflo_send_message",
                "arguments":{"to":"claude:alpha","from":"codex:peer","text":"sync check","wake":false,"structured":true}
            }}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
                "name":"uniflo_inbox",
                "arguments":{"to":"claude:alpha","structured":true}
            }}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{
                "name":"uniflo_ack_messages",
                "arguments":{"to":"claude:alpha","structured":true}
            }}),
        ],
    );
    assert_eq!(replies[0]["result"]["tools"].as_array().unwrap().len(), 15);
    assert_eq!(replies[1]["result"]["isError"], false);
    assert!(
        replies[1]["result"]["structuredContent"]["peers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["key"] == "claude:alpha")
    );
    assert_eq!(replies[2]["result"]["isError"], false);
    assert_eq!(replies[2]["result"]["structuredContent"]["target"]["key"], "claude:alpha");
    assert_eq!(replies[3]["result"]["structuredContent"]["messages"].as_array().unwrap().len(), 1);
    assert_eq!(replies[4]["result"]["structuredContent"]["updated"], 1);
    assert!(env.data_dir().join("messages/log.jsonl").is_file());

    // 3b. Per-process SSE watchdog bound to `uniflo mcp --message`: wakes `uniflo_wait_message`
    // in milliseconds and emits JSON-RPC `notifications/message` over stdio for any MCP harness.
    let proj = env.dir.path().join("proj");
    let mut wd_cmd = env.cmd();
    wd_cmd
        .current_dir(&proj)
        .args(["mcp", "--message"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut wd_child = wd_cmd.spawn().unwrap();
    let mut wd_in = wd_child.stdin.take().unwrap();
    let mut wd_out = BufReader::new(wd_child.stdout.take().unwrap());
    writeln!(wd_in, "{}", json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).unwrap();
    wd_in.flush().unwrap();
    let mut init_line = String::new();
    wd_out.read_line(&mut init_line).unwrap();
    assert!(init_line.contains("\"resources\""));
    // Give SSE watchdog a brief moment to connect to `/v1/messages/stream?cwd=...`.
    std::thread::sleep(Duration::from_millis(120));
    // Start blocking `uniflo_wait_message`, then send from a peer in another thread.
    writeln!(
        wd_in,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"uniflo_wait_message","arguments":{"timeout_secs":5,"ack":true,"structured":true}}})
    )
    .unwrap();
    wd_in.flush().unwrap();
    let t_send = Instant::now();
    let push = env
        .cmd()
        .args(["message", "send", "claude:alpha", "ping-watchdog", "--from", "codex:peer", "--no-wake", "--json"])
        .output()
        .unwrap();
    assert!(push.status.success());
    let mut saw_notif = false;
    let mut wait_reply = None;
    for _ in 0..5 {
        let mut l = String::new();
        wd_out.read_line(&mut l).unwrap();
        let v: Value = serde_json::from_str(&l).unwrap();
        if v["method"] == "notifications/message" {
            saw_notif = v["params"]["data"]["text"] == "ping-watchdog";
        } else if v["id"] == 2 {
            wait_reply = Some(v);
            break;
        }
    }
    assert!(t_send.elapsed() < Duration::from_secs(3), "watchdog took {:?}", t_send.elapsed());
    assert!(saw_notif, "expected live MCP notifications/message from SSE watchdog");
    let reply = wait_reply.expect("expected uniflo_wait_message reply");
    assert_eq!(reply["result"]["isError"], false);
    assert!(reply["result"]["content"][0]["text"].as_str().unwrap().contains("ping-watchdog"));
    drop(wd_in);
    assert!(wd_child.wait().unwrap().success());

    // 4. Offline daemon safety: `message wait --rewake` exits 0 silently without waking.
    let closed = format!("http://127.0.0.1:{}", free_port());
    let hook_input = json!({"session_id":"alpha","cwd":env.dir.path().join("proj")}).to_string();
    let mut c = base_cmd(env.dir.path(), &closed);
    let mut child = c
        .args(["message", "wait", "--rewake", "--harness", "claude", "--timeout", "2"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(hook_input.as_bytes()).unwrap();
    let offline = child.wait_with_output().unwrap();
    assert!(offline.status.success());
    assert!(offline.stdout.is_empty() && offline.stderr.is_empty());
}

#[test]
fn same_cwd_sessions_do_not_steal_messages() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let proj = root.join("shared-home");
    std::fs::create_dir_all(&proj).unwrap();
    let claude = root.join(".claude/projects/-shared-home");
    std::fs::create_dir_all(&claude).unwrap();
    let now = now_ms();
    // Both alpha and beta live in the exact same cwd (just like two sessions in `~`).
    std::fs::write(
        claude.join("alpha.jsonl"),
        format!(
            "{}\n",
            json!({"type":"user","uuid":"u1","timestamp":now - 100,"cwd":proj,"message":{"role":"user","content":"session alpha"}})
        ),
    )
    .unwrap();
    std::fs::write(
        claude.join("beta.jsonl"),
        format!(
            "{}\n",
            json!({"type":"user","uuid":"u2","timestamp":now - 500,"cwd":proj,"message":{"role":"user","content":"session beta"}})
        ),
    )
    .unwrap();

    let port = free_port();
    let bind = format!("127.0.0.1:{port}");
    let url = format!("http://{bind}");
    let mut daemon = base_cmd(root, &url)
        .args(["daemon", "-f", "--bind", &bind, "--no-fts", "--no-cache", "--no-update-check", "--no-price-sync"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if std::net::TcpStream::connect(&bind).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    // Start Session A's MCP watchdog in the shared cwd with CLAUDE_SESSION_ID=alpha.
    let mut a_cmd = base_cmd(root, &url);
    a_cmd
        .current_dir(&proj)
        .env("CLAUDE_SESSION_ID", "alpha")
        .args(["mcp", "--message"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut a_child = a_cmd.spawn().unwrap();
    let mut a_in = a_child.stdin.take().unwrap();
    let mut a_out = BufReader::new(a_child.stdout.take().unwrap());

    writeln!(a_in, "{}", json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).unwrap();
    a_in.flush().unwrap();
    let mut line = String::new();
    a_out.read_line(&mut line).unwrap();
    std::thread::sleep(Duration::from_millis(120));

    // Session A sends to `cwd:<proj>` (without naming beta); server must exclude self (`claude:alpha`)
    // and route to `claude:beta`!
    writeln!(
        a_in,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
            "name":"uniflo_send_message",
            "arguments":{"to":format!("cwd:{}", proj.display()),"text":"hello beta from shared dir","wake":false,"structured":true}
        }})
    )
    .unwrap();
    a_in.flush().unwrap();
    let send_resp: Value = loop {
        line.clear();
        a_out.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["id"] == 2 {
            break v;
        }
    };
    assert_eq!(send_resp["result"]["isError"], false, "{send_resp}");
    assert_eq!(send_resp["result"]["structuredContent"]["target"]["key"], "claude:beta");
    assert_eq!(send_resp["result"]["structuredContent"]["message"]["from"], "claude:alpha");

    // Give the SSE stream a moment, then make another tool call on Session A.
    // Session A MUST NOT piggyback beta's message or mark it delivered.
    std::thread::sleep(Duration::from_millis(150));
    writeln!(
        a_in,
        "{}",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"uniflo_status","arguments":{}}})
    )
    .unwrap();
    a_in.flush().unwrap();
    let status_resp: Value = loop {
        line.clear();
        a_out.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["id"] == 3 {
            break v;
        }
    };
    let status_text = status_resp["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(!status_text.contains("hello beta from shared dir"), "sender watchdog stole peer's message: {status_text}");
    drop(a_in);
    assert!(a_child.wait().unwrap().success());

    // Verify beta's message is STILL undelivered and unread in the inbox!
    let inbox = base_cmd(root, &url).args(["message", "inbox", "--to", "claude:beta", "--json"]).output().unwrap();
    assert!(inbox.status.success());
    let inbox_json: Value = serde_json::from_slice(&inbox.stdout).unwrap();
    let msgs = inbox_json["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["text"], "hello beta from shared dir");
    assert!(
        msgs[0].get("delivered_at").is_none() || msgs[0]["delivered_at"].is_null(),
        "expected beta's message to remain undelivered, got: {}",
        msgs[0]
    );

    let _ = daemon.kill();
    let _ = daemon.wait();
}

#[test]
fn message_wait_once_rewake_and_supersede() {
    let env = Env::start();

    // 1. `--once` mode: registers live native watchdog, wakes on message, prints to stdout, exits 0.
    let w_once = env
        .cmd()
        .args(["message", "wait", "--once", "--session", "claude:alpha", "--timeout", "10"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Wait briefly for SSE registration to land.
    let mut registered = false;
    for _ in 0..40 {
        let peers_out = env.cmd().args(["message", "peers", "--json"]).output().unwrap();
        if let Ok(v) = serde_json::from_slice::<Value>(&peers_out.stdout)
            && v["peers"]
                .as_array()
                .is_some_and(|ps| ps.iter().any(|p| p["key"] == "claude:alpha" && p["channel"] == "watchdog"))
        {
            registered = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(registered, "expected `uniflo message wait --once` to register native watchdog on daemon");

    let t0 = Instant::now();
    let send = env
        .cmd()
        .args(["message", "send", "claude:alpha", "ping-once", "--from", "antigravity:peer", "--json"])
        .output()
        .unwrap();
    assert!(send.status.success(), "{}", String::from_utf8_lossy(&send.stderr));
    let sent_v: Value = serde_json::from_slice(&send.stdout).unwrap();
    assert_eq!(sent_v["delivery_channel"], "watchdog", "must deliver via Layer 0 watchdog: {sent_v}");

    let once_out = w_once.wait_with_output().unwrap();
    assert!(t0.elapsed() < Duration::from_secs(3), "wait --once took {:?}", t0.elapsed());
    assert_eq!(once_out.status.code(), Some(0));
    let stdout = String::from_utf8(once_out.stdout).unwrap();
    assert!(stdout.contains("<uniflo-messages>") && stdout.contains("ping-once"), "{stdout}");

    // 2. `--rewake` mode: second waiter supersedes first (first exits 0 cleanly), incoming message wakes second with exit 2.
    let hook_in = json!({"session_id":"alpha","cwd":env.dir.path().join("proj")}).to_string();
    let spawn_rewake = |url: &str, timeout: &str| {
        let mut child = base_cmd(env.dir.path(), url)
            .args(["message", "wait", "--rewake", "--harness", "claude", "--timeout", timeout])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(hook_in.as_bytes()).unwrap();
        child
    };

    let w1 = spawn_rewake(&env.url, "15");
    std::thread::sleep(Duration::from_millis(150));
    let w2 = spawn_rewake(&env.url, "15");
    let w1_out = w1.wait_with_output().unwrap();
    assert_eq!(w1_out.status.code(), Some(0), "superseded rewake hook must exit 0 silently");
    assert!(w1_out.stdout.is_empty() && w1_out.stderr.is_empty());

    std::thread::sleep(Duration::from_millis(120));
    let send2 = env
        .cmd()
        .args(["message", "send", "claude:alpha", "wake-claude-now", "--from", "omp:peer", "--json"])
        .output()
        .unwrap();
    assert!(send2.status.success());
    let sent2: Value = serde_json::from_slice(&send2.stdout).unwrap();
    assert_eq!(sent2["delivery_channel"], "watchdog");

    let w2_out = w2.wait_with_output().unwrap();
    assert_eq!(w2_out.status.code(), Some(2), "rewake mode must exit 2 when a message arrives");
    let combined = format!("{}{}", String::from_utf8_lossy(&w2_out.stdout), String::from_utf8_lossy(&w2_out.stderr));
    assert!(combined.contains("<uniflo-messages>") && combined.contains("wake-claude-now"), "{combined}");

    // 3. Timeout and offline daemon in `--rewake` mode always exit 0 silently (never cause rewake loops).
    let timed = spawn_rewake(&env.url, "1").wait_with_output().unwrap();
    assert_eq!(timed.status.code(), Some(0));
    assert!(timed.stdout.is_empty() && timed.stderr.is_empty());

    let closed = format!("http://127.0.0.1:{}", free_port());
    let offline = spawn_rewake(&closed, "5").wait_with_output().unwrap();
    assert_eq!(offline.status.code(), Some(0));
    assert!(offline.stdout.is_empty() && offline.stderr.is_empty());
}
