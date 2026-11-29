//! `uniflo message`: optional cross-agent messaging CLI & silent harness hook (ADR-0012).

use crate::client::Client;
use crate::i18n::tr;
use crate::{Cli, enc};
use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};
use uniflo_schema::{AckMessagesResponse, AgentMessage, InboxResponse, PeersResponse, SendMessageResponse};

#[derive(Args)]
pub struct MessageArgs {
    #[command(subcommand)]
    pub action: MessageAction,
}

#[derive(Subcommand)]
pub enum MessageAction {
    /// List reachable local agent peers and their native watchdog status (`watchdog` or `inbox`).
    Peers {
        /// Optional working directory filter.
        #[arg(long)]
        cwd: Option<String>,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Send a message to another local agent session (by key, unique prefix, or `cwd:<dir>`).
    Send {
        /// Recipient session key (`claude:<id>`), unique prefix, or `cwd:<dir>` / path.
        to: String,
        /// Message text.
        #[arg(required = true)]
        text: Vec<String>,
        /// Sender session key or label (auto-detected from harness env when omitted).
        #[arg(long)]
        from: Option<String>,
        /// Deliver via active native background watchdog when connected (default).
        #[arg(long)]
        wake: bool,
        /// Store in inbox & SSE only (skip waiting on native watchdog delivery metadata).
        #[arg(long, conflicts_with = "wake")]
        no_wake: bool,
        /// Wait inline up to N seconds (1-90) for the target session's reply.
        #[arg(long)]
        wait: Option<u64>,
        /// Optional message kind tag.
        #[arg(long)]
        kind: Option<String>,
        /// Optional message id this replies to.
        #[arg(long)]
        reply_to: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Read messages in an inbox (defaults to unread messages).
    Inbox {
        /// Filter by recipient session key, prefix, or `cwd:<dir>`.
        #[arg(long)]
        to: Option<String>,
        /// Filter by recipient working directory.
        #[arg(long)]
        cwd: Option<String>,
        /// Filter by sender.
        #[arg(long)]
        from: Option<String>,
        /// Include already acknowledged messages.
        #[arg(long)]
        all: bool,
        /// Only messages not yet delivered to a hook.
        #[arg(long)]
        undelivered: bool,
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: usize,
        /// Mark returned messages as acknowledged.
        #[arg(long)]
        ack: bool,
        #[arg(long)]
        json: bool,
    },
    /// Mark messages as acknowledged (or `--delivered`).
    Ack {
        /// Message ids (`m-1`, `m-2`, …).
        ids: Vec<String>,
        /// Mark all pending messages for this recipient session.
        #[arg(long)]
        to: Option<String>,
        /// Mark as delivered instead of acknowledged.
        #[arg(long)]
        delivered: bool,
        #[arg(long)]
        json: bool,
    },
    /// Stream incoming messages in real time over SSE (`/v1/messages/stream`, zero polling).
    Watch {
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Block silently on the SSE bus until a message arrives for this session (`--once` for background tasks, `--rewake` for Claude asyncRewake hooks).
    Wait {
        /// Harness id used to form `<harness>:<session_id>` from hook stdin JSON (e.g. `claude`).
        #[arg(long)]
        harness: Option<String>,
        /// Explicit recipient session key (`<harness>:<id>`).
        #[arg(long)]
        session: Option<String>,
        /// Explicit working directory fallback.
        #[arg(long)]
        cwd: Option<String>,
        /// Maximum seconds to wait before exiting cleanly with code 0 (`0` = wait indefinitely).
        #[arg(long, default_value_t = 540)]
        timeout: u64,
        /// One-shot background task mode (default): print arrived message(s) and exit 0.
        #[arg(long)]
        once: bool,
        /// Claude Code `asyncRewake` hook mode: print arrived message(s) and exit 2 to wake an idle session (timeout/error always exits 0).
        #[arg(long, conflicts_with = "once")]
        rewake: bool,
        /// Custom native watchdog kind tag registered with the daemon.
        #[arg(long)]
        kind: Option<String>,
        /// Print raw JSON instead of `<uniflo-messages>` block.
        #[arg(long)]
        json: bool,
    },
}

fn env_self_key() -> Option<String> {
    env_self_key_for(None)
}

fn env_self_key_for(harness: Option<&str>) -> Option<String> {
    let want = harness.map(|h| match h.to_ascii_lowercase().as_str() {
        "agy" => "antigravity".to_owned(),
        other => other.to_owned(),
    });
    if let Ok(v) = std::env::var("UNIFLO_SESSION_KEY") {
        let s = v.trim();
        if !s.is_empty() && want.as_deref().is_none_or(|h| s.starts_with(&format!("{h}:"))) {
            return Some(s.to_owned());
        }
    }
    for (var, prefix) in
        [("ANTIGRAVITY_CONVERSATION_ID", "antigravity"), ("CLAUDE_SESSION_ID", "claude"), ("CODEX_THREAD_ID", "codex")]
    {
        if want.as_deref().is_some_and(|h| h != prefix) {
            continue;
        }
        if let Ok(v) = std::env::var(var) {
            let s = v.trim();
            if !s.is_empty() {
                return Some(if s.contains(':') { s.to_owned() } else { format!("{prefix}:{s}") });
            }
        }
    }
    None
}

pub fn run(cli: &Cli, a: &MessageArgs) -> Result<()> {
    match &a.action {
        MessageAction::Peers { cwd, limit, json } => {
            let c = Client::new(&cli.url, cli.token.clone())?;
            let pid = std::process::id();
            let mut qs = vec![format!("pid={pid}"), format!("limit={limit}")];
            if let Some(sk) = env_self_key() {
                qs.push(format!("self={}", enc(&sk)));
            }
            if let Some(dir) = cwd {
                qs.push(format!("cwd={}", enc(dir)));
            } else if let Ok(cur) = std::env::current_dir()
                && let Some(s) = cur.to_str()
                && !s.is_empty()
            {
                qs.push(format!("prefer_cwd={}", enc(s)));
            }
            let resp: PeersResponse = c.get_json(&format!("/v1/messages/peers?{}", qs.join("&")))?;
            if *json {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                if let Some(sk) = &resp.self_key {
                    println!("self: {sk}");
                }
                if resp.peers.is_empty() {
                    println!("{}", tr!("没有其他可对话的会话", "no reachable peers"));
                } else {
                    for p in &resp.peers {
                        let ch = match &p.terminal {
                            Some(t) => format!("{}:{t}", p.channel),
                            None => p.channel.clone(),
                        };
                        let title = p.title.as_deref().unwrap_or("(untitled)");
                        let cwd = p.cwd.as_deref().map(crate::render::short_path).unwrap_or_else(|| "-".into());
                        println!("{}  [{}]  {}  {ch}  {cwd}  {title}", p.key, p.status.as_str(), p.harness);
                    }
                }
            }
            Ok(())
        }
        MessageAction::Send { to, text, from, wake, no_wake, wait, kind, reply_to, json } => {
            let c = Client::new(&cli.url, cli.token.clone())?;
            let deliver = if *no_wake {
                "inbox"
            } else if *wake {
                "wake"
            } else {
                "auto"
            };
            let resolved_from = from.clone().or_else(env_self_key);
            let hop = std::env::var("UNIFLO_WAKE_HOP").ok().and_then(|v| v.trim().parse::<u8>().ok());
            let mut body = json!({
                "to": to,
                "from": resolved_from,
                "text": text.join(" "),
                "kind": kind,
                "reply_to": reply_to,
                "deliver": deliver,
            });
            if let Some(w) = wait {
                body["wait_secs"] = json!((*w).clamp(1, 90));
            }
            if let Some(h) = hop {
                body["hop"] = json!(h);
            }
            let timeout = Duration::from_secs(wait.map_or(15, |w| w.clamp(1, 90).saturating_add(20)));
            let resp: SendMessageResponse = c.write_json_timeout("POST", "/v1/messages", Some(&body), timeout)?;
            if *json {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                let channel = resp.delivery_channel.as_deref().unwrap_or(&resp.target.delivery);
                println!(
                    "{} -> {} ({}, channel={channel})",
                    resp.message.id,
                    resp.target.key,
                    resp.target.status.as_str(),
                );
                if let Some(detail) = &resp.delivery_detail {
                    println!("  {detail}");
                }
                if let Some(reply) = &resp.reply {
                    println!("\n[{} {}]\n{}", reply.id, reply.from, reply.text);
                } else if channel == "inbox"
                    && let Some(cmd) = &resp.target.resume_command
                {
                    println!("{}{cmd}", tr!("恢复唤醒命令：", "resume command: "));
                }
            }
            Ok(())
        }
        MessageAction::Inbox { to, cwd, from, all, undelivered, limit, ack, json } => {
            let c = Client::new(&cli.url, cli.token.clone())?;
            let path = inbox_path(to.as_deref(), cwd.as_deref(), from.as_deref(), !*all, *undelivered, *limit);
            let resp: InboxResponse = c.get_json(&path)?;
            if *ack && !resp.messages.is_empty() {
                let ids: Vec<String> = resp.messages.iter().map(|m| m.id.clone()).collect();
                let _: AckMessagesResponse =
                    c.write_json("POST", "/v1/messages/ack", Some(&json!({ "ids": ids, "state": "acked" })))?;
            }
            if *json {
                println!("{}", serde_json::to_string(&resp)?);
            } else if resp.messages.is_empty() {
                println!("{}", tr!("收件箱为空", "inbox empty"));
            } else {
                for m in &resp.messages {
                    println!("{}", format_line(m));
                }
            }
            Ok(())
        }
        MessageAction::Ack { ids, to, delivered, json } => {
            if ids.is_empty() && to.is_none() {
                bail!(tr!("请提供消息 id 或 --to <会话>", "provide message ids or --to <session>"));
            }
            let c = Client::new(&cli.url, cli.token.clone())?;
            let state = if *delivered { "delivered" } else { "acked" };
            let resp: AckMessagesResponse =
                c.write_json("POST", "/v1/messages/ack", Some(&json!({ "ids": ids, "to": to, "state": state })))?;
            if *json {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                println!("{}", tr!("已更新 {} 条消息（{state}）", "updated {} messages ({state})", resp.updated));
            }
            Ok(())
        }
        MessageAction::Watch { to, cwd, json } => watch(cli, to.as_deref(), cwd.as_deref(), *json),
        MessageAction::Wait { harness, session, cwd, timeout, once: _, rewake, kind, json } => {
            let code = run_wait(
                cli,
                harness.as_deref(),
                session.as_deref(),
                cwd.as_deref(),
                *timeout,
                *rewake,
                kind.as_deref(),
                *json,
            );
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
    }
}

fn inbox_path(
    to: Option<&str>,
    cwd: Option<&str>,
    from: Option<&str>,
    unread: bool,
    undelivered: bool,
    limit: usize,
) -> String {
    let mut qs = vec![format!("limit={limit}")];
    if let Some(t) = to {
        qs.push(format!("to={}", enc(t)));
    }
    if let Some(c) = cwd {
        qs.push(format!("cwd={}", enc(c)));
    }
    if let Some(f) = from {
        qs.push(format!("from={}", enc(f)));
    }
    if unread {
        qs.push("unread=true".into());
    }
    if undelivered {
        qs.push("undelivered=true".into());
    }
    format!("/v1/messages?{}", qs.join("&"))
}

fn format_line(m: &AgentMessage) -> String {
    let tag = m.kind.as_deref().map(|k| format!("[{k}] ")).unwrap_or_default();
    let state = if m.acked_at.is_some() {
        "acked"
    } else if m.delivered_at.is_some() {
        "delivered"
    } else {
        "new"
    };
    format!("{} ({state}) {} -> {}: {tag}{}", m.id, m.from, m.to, m.text)
}

fn format_messages_block(messages: &[AgentMessage]) -> String {
    let mut out = String::from("<uniflo-messages>\n");
    for m in messages {
        let reply = m.reply_to.as_deref().map(|r| format!(" reply_to={r}")).unwrap_or_default();
        out.push_str(&format!("[{} from={}{reply}] {}\n", m.id, m.from, m.text));
    }
    out.push_str("</uniflo-messages>");
    out
}

fn resolve_hook_target(
    cli: &Cli,
    harness: Option<&str>,
    session: Option<&str>,
    cwd: Option<&str>,
    resolve_pid: bool,
) -> (Option<String>, Option<String>) {
    let stdin_json = read_hook_stdin();
    let session_key = session
        .map(str::to_owned)
        .or_else(|| {
            let v = stdin_json.as_ref()?;
            let sid = ["session_id", "conversation_id", "conversationId", "sessionId"]
                .iter()
                .find_map(|k| v.get(*k).and_then(Value::as_str))
                .filter(|s| !s.is_empty())?;
            if sid.contains(':') { Some(sid.to_owned()) } else { harness.map(|h| format!("{h}:{sid}")) }
        })
        .or_else(|| env_self_key_for(harness))
        .or_else(|| {
            if !resolve_pid {
                return None;
            }
            let c = Client::new(&cli.url, cli.token.clone()).ok()?;
            let pid = std::process::id();
            let resp: PeersResponse = c.get_json(&format!("/v1/messages/peers?pid={pid}&limit=1")).ok()?;
            let sk = resp.self_key?;
            if let Some(h) = harness {
                let norm = if h.eq_ignore_ascii_case("agy") { "antigravity" } else { h };
                if !sk.starts_with(&format!("{norm}:")) {
                    return None;
                }
            }
            Some(sk)
        });
    let dir = cwd
        .map(str::to_owned)
        .or_else(|| {
            let v = stdin_json.as_ref()?;
            ["cwd", "working_directory", "workingDirectory", "project_dir", "workspace_dir"]
                .iter()
                .find_map(|k| v.get(*k).and_then(Value::as_str))
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| std::env::var("CLAUDE_PROJECT_DIR").ok().filter(|s| !s.is_empty()))
        .or_else(|| std::env::var("GEMINI_PROJECT_DIR").ok().filter(|s| !s.is_empty()))
        .or_else(|| std::env::current_dir().ok().map(|p| p.display().to_string()));
    (session_key, dir)
}

/// Block silently on `/v1/messages/stream` until a message arrives (zero polling).
/// Always returns exit code 0 on timeout, superseding, or offline daemon; returns 2 in `--rewake`
/// mode ONLY when at least one genuine message arrived and was printed.
#[allow(clippy::too_many_arguments)]
fn run_wait(
    cli: &Cli,
    harness: Option<&str>,
    session: Option<&str>,
    cwd: Option<&str>,
    timeout_secs: u64,
    rewake: bool,
    kind: Option<&str>,
    as_json: bool,
) -> i32 {
    let res = run_wait_inner(cli, harness, session, cwd, timeout_secs, rewake, kind, as_json);
    match res {
        Ok(true) if rewake => 2,
        _ => 0,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_wait_inner(
    cli: &Cli,
    harness: Option<&str>,
    session: Option<&str>,
    cwd: Option<&str>,
    timeout_secs: u64,
    rewake: bool,
    kind: Option<&str>,
    as_json: bool,
) -> Result<bool> {
    let (session_key, dir) = resolve_hook_target(cli, harness, session, cwd, !rewake);
    if session_key.is_none() && dir.is_none() {
        return Ok(false);
    }

    let wd_kind = kind.unwrap_or(if rewake { "claude_rewake" } else { "wait_once" });
    let rest = cli.url.strip_prefix("http://").ok_or_else(|| anyhow::anyhow!("non-http url"))?;
    let hostport = rest.split('/').next().unwrap_or(rest);
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.to_owned(), p.parse::<u16>()?),
        None => (hostport.to_owned(), 80),
    };

    let mut qs = vec![format!("watchdog={}", enc(wd_kind))];
    if let Some(ref key) = session_key {
        qs.push(format!("to={}", enc(key)));
    }
    if let Some(ref d) = dir {
        qs.push(format!("cwd={}", enc(d)));
    }
    let stream_path = format!("/v1/messages/stream?{}", qs.join("&"));

    // 1. Open SSE first so we register as the live native watchdog and never miss a message
    //    between inbox check and stream subscribe.
    let sock = std::net::ToSocketAddrs::to_socket_addrs(&format!("{host}:{port}"))?
        .next()
        .ok_or_else(|| anyhow::anyhow!("resolve failed"))?;
    let mut s = TcpStream::connect_timeout(&sock, Duration::from_secs(2))?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    let auth = cli.token.as_ref().map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
    write!(
        s,
        "GET {stream_path} HTTP/1.1\r\nHost: {host}:{port}\r\n{auth}Accept: text/event-stream\r\nConnection: close\r\n\r\n"
    )?;
    s.flush()?;

    let mut reader = BufReader::new(s);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if !line.contains(" 200 ") {
        return Ok(false);
    }
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
    }

    // Wait briefly for the initial `event: ready` frame confirming watchdog registration.
    let ready_deadline = Instant::now() + Duration::from_secs(2);
    let mut cur_event = String::new();
    while Instant::now() < ready_deadline {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return Ok(false),
            Ok(_) => {
                let trimmed = line.trim_end();
                if let Some(ev) = trimmed.strip_prefix("event:") {
                    cur_event = ev.trim().to_owned();
                } else if cur_event == "ready" && (trimmed.starts_with("data:") || trimmed.is_empty()) {
                    break;
                }
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(_) => return Ok(false),
        }
    }

    // 2. Check undelivered messages that may have landed right before our SSE connected.
    let client = Client::new(&cli.url, cli.token.clone())?;
    let inbox_url = if let Some(ref key) = session_key {
        inbox_path(Some(key), None, None, false, true, 20)
    } else {
        inbox_path(None, dir.as_deref(), None, false, true, 20)
    };
    if let Ok(resp) = client.get_json::<InboxResponse>(&inbox_url)
        && !resp.messages.is_empty()
    {
        emit_wait_messages(&client, &resp.messages, rewake, as_json)?;
        return Ok(true);
    }

    // 3. Block silently on SSE until a message arrives, we are superseded, or timeout elapses.
    let deadline = (timeout_secs > 0).then(|| Instant::now() + Duration::from_secs(timeout_secs));
    cur_event.clear();
    loop {
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            return Ok(false);
        }
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return Ok(false),
            Ok(_) => {
                let trimmed = line.trim_end();
                if trimmed.is_empty() {
                    cur_event.clear();
                    continue;
                }
                if let Some(ev) = trimmed.strip_prefix("event:") {
                    cur_event = ev.trim().to_owned();
                    if cur_event == "superseded" {
                        return Ok(false);
                    }
                    continue;
                }
                if let Some(data) = trimmed.strip_prefix("data:") {
                    if cur_event == "superseded" {
                        return Ok(false);
                    }
                    if cur_event == "ready" {
                        continue;
                    }
                    if let Ok(msg) = serde_json::from_str::<AgentMessage>(data.trim_start()) {
                        if let Some(ref sk) = session_key
                            && msg.from == *sk
                        {
                            continue;
                        }
                        emit_wait_messages(&client, &[msg], rewake, as_json)?;
                        return Ok(true);
                    }
                }
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(_) => return Ok(false),
        }
    }
}

fn emit_wait_messages(client: &Client, messages: &[AgentMessage], rewake: bool, as_json: bool) -> Result<()> {
    let ids: Vec<String> = messages.iter().map(|m| m.id.clone()).collect();
    let _ = client.write_json::<AckMessagesResponse>(
        "POST",
        "/v1/messages/ack",
        Some(&json!({ "ids": ids, "state": "delivered" })),
    );
    if as_json {
        let out = serde_json::to_string(&json!({ "messages": messages }))?;
        if rewake {
            let mut err = std::io::stderr().lock();
            writeln!(err, "{out}")?;
            err.flush()?;
        } else {
            let mut std_out = std::io::stdout().lock();
            writeln!(std_out, "{out}")?;
            std_out.flush()?;
        }
    } else {
        let block = format_messages_block(messages);
        if rewake {
            let mut err = std::io::stderr().lock();
            writeln!(err, "{block}")?;
            err.flush()?;
        } else {
            let mut std_out = std::io::stdout().lock();
            writeln!(std_out, "{block}")?;
            std_out.flush()?;
        }
    }
    Ok(())
}

fn read_hook_stdin() -> Option<Value> {
    if std::io::stdin().is_terminal() {
        return None;
    }
    let mut buf = Vec::new();
    let _ = std::io::stdin().take(64 * 1024).read_to_end(&mut buf);
    if buf.is_empty() {
        return None;
    }
    serde_json::from_slice(&buf).ok()
}

fn watch(cli: &Cli, to: Option<&str>, cwd: Option<&str>, as_json: bool) -> Result<()> {
    let rest = cli
        .url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow::anyhow!(tr!("只支持 http:// 地址", "only http:// URLs are supported")))?;
    let hostport = rest.split('/').next().unwrap_or(rest);
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.to_owned(), p.parse::<u16>()?),
        None => (hostport.to_owned(), 80),
    };
    let mut qs = Vec::new();
    if let Some(t) = to {
        qs.push(format!("to={}", enc(t)));
    }
    if let Some(c) = cwd {
        qs.push(format!("cwd={}", enc(c)));
    }
    let path =
        if qs.is_empty() { "/v1/messages/stream".to_owned() } else { format!("/v1/messages/stream?{}", qs.join("&")) };
    let addr = format!("{host}:{port}");
    let sock = std::net::ToSocketAddrs::to_socket_addrs(&addr)?
        .next()
        .ok_or_else(|| anyhow::anyhow!(tr!("无法解析 {addr}", "resolve {addr}")))?;
    let mut s = TcpStream::connect_timeout(&sock, Duration::from_secs(2))?;
    s.set_nodelay(true)?;
    let auth = cli.token.as_ref().map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
    write!(s, "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\n{auth}Accept: text/event-stream\r\n\r\n")?;
    s.flush()?;
    let mut reader = BufReader::new(s);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if !line.contains(" 200 ") {
        bail!("{}", line.trim());
    }
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
    }
    let mut out = std::io::stdout().lock();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_end();
        if let Some(data) = trimmed.strip_prefix("data:") {
            let data = data.trim_start();
            if as_json {
                writeln!(out, "{data}")?;
            } else if let Ok(m) = serde_json::from_str::<AgentMessage>(data) {
                writeln!(out, "{}", format_line(&m))?;
            }
            out.flush()?;
        }
    }
    Ok(())
}
