//! Native background watchdog delivery engine for cross-agent messaging (ADR-0012).
//!
//! Uses a single zero-input, terminal-independent delivery mechanism:
//! - Live native background watchdogs subscribed on `GET /v1/messages/stream?to=<key>&watchdog=<kind>`
//!   (Pi/omp/Prime extensions, OpenCode/Kilo/MiMoCode plugins, Claude Code `asyncRewake` hooks, and
//!   background-command `uniflo message wait --once` waiters).
//! - Sessions without an active native watchdog receive messages in the shared bus/inbox only —
//!   Uniflo never injects keystrokes into terminals (no Herdr/tmux PTY injection) and never spawns
//!   background headless CLI resume processes.
//!
//! Enforces a server-side hop limit ([`MAX_AUTO_WAKE_HOPS`]) to prevent AI-to-AI ping-pong loops.

use crate::engine::Engine;
use crate::message::{MessageBus, dir_matches};
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::process::{Command, Stdio};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;
use uniflo_schema::{AgentMessage, Body, Envelope, PeerInfo, PeersResponse, Session, Status};

/// Maximum automatic hops before falling back to inbox-only (prevents AI ping-pong loops).
pub const MAX_AUTO_WAKE_HOPS: u8 = 2;

/// Cache TTL for `ps -axo pid=,ppid=` process-tree snapshots (matches `procs::SHARED_PS_TTL`).
#[cfg(unix)]
const PPID_TTL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryMode {
    Inbox,
    Auto,
    Wake,
}

impl DeliveryMode {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).unwrap_or("") {
            "auto" => Self::Auto,
            "wake" => Self::Wake,
            _ => Self::Inbox,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DeliveryOutcome {
    pub channel: String,
    pub detail: String,
    pub reply: Option<AgentMessage>,
}

/// Pre-subscribed message bus and engine event receivers created prior to broadcasting a message.
pub type PreDeliverySubs =
    (tokio::sync::broadcast::Receiver<Arc<AgentMessage>>, tokio::sync::broadcast::Receiver<Arc<Envelope>>);

#[cfg(unix)]
struct ProbeCache<T> {
    at: Instant,
    data: T,
}

#[cfg(unix)]
type PpidCache = Mutex<Option<ProbeCache<HashMap<u32, u32>>>>;

#[cfg(unix)]
fn ppid_cache() -> &'static PpidCache {
    static CACHE: OnceLock<PpidCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

#[cfg(unix)]
fn ppid_probe_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Snapshot of `pid -> ppid` on Unix (empty on Windows), memoized briefly with singleflight locking
/// so concurrent `/v1/messages/peers` requests share one `ps` subprocess.
pub fn parent_pid_map() -> HashMap<u32, u32> {
    #[cfg(unix)]
    {
        if let Some(c) = ppid_cache().lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            && c.at.elapsed() < PPID_TTL
        {
            return c.data.clone();
        }
        let _probe = ppid_probe_lock().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = ppid_cache().lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            && c.at.elapsed() < PPID_TTL
        {
            return c.data.clone();
        }
        let mut map = HashMap::new();
        if let Ok(out) =
            Command::new("ps").args(["-axo", "pid=,ppid="]).stdin(Stdio::null()).stderr(Stdio::null()).output()
            && out.status.success()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let mut it = line.split_whitespace();
                if let (Some(p), Some(pp)) = (it.next(), it.next())
                    && let (Ok(pid), Ok(ppid)) = (p.parse::<u32>(), pp.parse::<u32>())
                {
                    map.insert(pid, ppid);
                }
            }
        }
        *ppid_cache().lock().unwrap_or_else(|e| e.into_inner()) =
            Some(ProbeCache { at: Instant::now(), data: map.clone() });
        map
    }
    #[cfg(not(unix))]
    {
        HashMap::new()
    }
}

/// Walk `pid` and its ancestors (up to `max_depth` hops).
pub fn pid_ancestors(pid: u32, ppids: &HashMap<u32, u32>, max_depth: usize) -> Vec<u32> {
    let mut out = Vec::with_capacity(max_depth + 1);
    let mut seen = HashSet::new();
    let mut cur = pid;
    for _ in 0..=max_depth {
        if cur == 0 || !seen.insert(cur) {
            break;
        }
        out.push(cur);
        match ppids.get(&cur).copied() {
            Some(next) if next > 1 => cur = next,
            _ => break,
        }
    }
    out
}

/// Resolve which live Uniflo session owns `caller_pid` by walking its ancestor chain against
/// every live `session.pid`.
pub fn resolve_session_for_pid(engine: &Engine, caller_pid: u32, ppids: &HashMap<u32, u32>) -> Option<String> {
    let chain = pid_ancestors(caller_pid, ppids, 8);
    if chain.is_empty() {
        return None;
    }
    let snap = engine.sessions_snapshot();
    // Prefer closest ancestor match; tie-break by Work status then newest updated_at (snap.sorted order).
    for anc in chain {
        if let Some(sess) = snap
            .sorted
            .iter()
            .find(|s| s.pid == Some(anc) && s.status == Status::Work)
            .or_else(|| snap.sorted.iter().find(|s| s.pid == Some(anc)))
        {
            return Some(sess.key.clone());
        }
    }
    None
}

fn same_or_nested_dir(session_cwd: &str, needle: &str) -> bool {
    fn norm(p: &str) -> &str {
        p.strip_prefix("/private").unwrap_or(p)
    }
    dir_matches(session_cwd, needle) || dir_matches(norm(session_cwd), norm(needle))
}

/// Build the reachable peers roster for `GET /v1/messages/peers`.
///
/// Only reports `"watchdog"` (active native background watchdog) or `"inbox"`.
pub fn list_peers(
    engine: &Engine,
    bus: &MessageBus,
    caller_pid: Option<u32>,
    explicit_self: Option<&str>,
    cwd_filter: Option<&str>,
    prefer_cwd: Option<&str>,
    limit: usize,
) -> PeersResponse {
    let limit = if limit == 0 { 25 } else { limit.min(100) };
    let ppids = if explicit_self.is_none() && caller_pid.is_some() { parent_pid_map() } else { HashMap::new() };
    let self_key = explicit_self
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| caller_pid.and_then(|pid| resolve_session_for_pid(engine, pid, &ppids)));
    let watchdogs = bus.active_watchdogs_info();
    let unread = bus.unread_counts();

    let cwd_filter = cwd_filter.map(str::trim).filter(|s| !s.is_empty());
    let prefer_cwd = prefer_cwd.map(str::trim).filter(|s| !s.is_empty());
    let now_ms =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    let fresh_cutoff = now_ms.saturating_sub(15 * 60 * 1000);
    let day_cutoff = now_ms.saturating_sub(24 * 60 * 60 * 1000);

    let snap = engine.sessions_snapshot();
    // Order: active watchdog (same-cwd first) -> same-cwd recent -> working/fresh -> live -> idle.
    let mut rows: Vec<&Arc<Session>> = snap
        .sorted
        .iter()
        .filter(|s| {
            if self_key.as_deref() == Some(s.key.as_str()) {
                return false;
            }
            if s.archived {
                return false;
            }
            if let Some(cf) = cwd_filter
                && !s.cwd.as_deref().is_some_and(|c| same_or_nested_dir(c, cf))
            {
                return false;
            }
            s.parent.is_none() || unread.contains_key(&s.key) || watchdogs.contains_key(&s.key)
        })
        .collect();
    rows.sort_by(|a, b| {
        let rank = |s: &Session| {
            let has_wd = watchdogs.contains_key(&s.key);
            let live = s.pid.is_some() || has_wd;
            let in_pref = prefer_cwd.is_some_and(|pc| s.cwd.as_deref().is_some_and(|c| same_or_nested_dir(c, pc)));
            if has_wd && in_pref {
                return 0u8;
            }
            if has_wd {
                return 1u8;
            }
            if in_pref && (s.status == Status::Work || live || s.updated_at >= day_cutoff) {
                return 2u8;
            }
            if s.status == Status::Work || s.updated_at >= fresh_cutoff {
                return 3u8;
            }
            if live {
                return 4u8;
            }
            5u8
        };
        rank(a).cmp(&rank(b)).then_with(|| b.updated_at.cmp(&a.updated_at))
    });

    // Surface Turn-0 sessions whose native watchdog is already connected before their first disk write.
    let mut turn0_peers: Vec<(u8, PeerInfo)> = watchdogs
        .iter()
        .filter(|(k, wd)| {
            !snap.by_key.contains_key(k.as_str())
                && self_key.as_deref() != Some(k.as_str())
                && cwd_filter.is_none_or(|cf| wd.cwd.as_deref().is_some_and(|c| same_or_nested_dir(c, cf)))
        })
        .map(|(k, wd)| {
            let harness = k.split_once(':').map(|(h, _)| h).unwrap_or("unknown").to_owned();
            let in_pref = prefer_cwd.is_some_and(|pc| wd.cwd.as_deref().is_some_and(|c| same_or_nested_dir(c, pc)));
            let rank = if in_pref { 0u8 } else { 1u8 };
            (
                rank,
                PeerInfo {
                    key: k.clone(),
                    harness,
                    title: None,
                    cwd: wd.cwd.clone(),
                    status: Status::Idle,
                    pid: None,
                    updated_at: wd.connected_at,
                    channel: "watchdog".to_owned(),
                    terminal: Some(wd.kind.clone()),
                    unread: unread.get(k).copied().unwrap_or(0),
                },
            )
        })
        .collect();
    turn0_peers.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.updated_at.cmp(&a.1.updated_at)));

    let mut peers: Vec<PeerInfo> = turn0_peers.into_iter().map(|(_, p)| p).collect();
    for s in rows {
        if peers.len() >= limit {
            break;
        }
        let (channel, terminal) = if let Some(wd) = watchdogs.get(&s.key) {
            ("watchdog".to_owned(), Some(wd.kind.clone()))
        } else {
            ("inbox".to_owned(), None)
        };
        peers.push(PeerInfo {
            key: s.key.clone(),
            harness: s.harness.clone(),
            title: s.title.clone(),
            cwd: s.cwd.clone(),
            status: s.status,
            pid: s.pid,
            updated_at: s.updated_at,
            channel,
            terminal,
            unread: unread.get(&s.key).copied().unwrap_or(0),
        });
    }
    peers.truncate(limit);
    PeersResponse { self_key, peers }
}

/// Complete delivery for a Turn-0 session backed by an active native watchdog before its transcript
/// file appears on disk.
#[allow(clippy::too_many_arguments)]
pub async fn deliver_to_watchdog_session(
    engine: Arc<Engine>,
    bus: Arc<MessageBus>,
    target_key: &str,
    msg: AgentMessage,
    mode: DeliveryMode,
    wait_secs: Option<u64>,
    hop: u8,
    wd_kind: &str,
    pre_subs: Option<PreDeliverySubs>,
) -> DeliveryOutcome {
    if mode == DeliveryMode::Inbox {
        return DeliveryOutcome {
            channel: "inbox".into(), detail: "已写入消息总线与 SSE 实时流".into(), reply: None
        };
    }
    if hop >= MAX_AUTO_WAKE_HOPS {
        return DeliveryOutcome {
            channel: "loop_guard".into(),
            detail: format!("已达自动唤醒跳数上限（{MAX_AUTO_WAKE_HOPS}），消息保留在收件箱防止循环"),
            reply: None,
        };
    }
    let wait_dur = wait_secs.map(|s| Duration::from_secs(s.clamp(1, 90)));
    let (bus_rx, eng_rx) = match (wait_dur, pre_subs) {
        (Some(_), Some((brx, erx))) => (Some(brx), Some(erx)),
        (Some(_), None) => (Some(bus.subscribe()), Some(engine.subscribe(None).1)),
        (None, _) => (None, None),
    };
    let reply = match (wait_dur, bus_rx, eng_rx) {
        (Some(dur), Some(brx), Some(erx)) => wait_for_live_reply(&bus, target_key, &msg, brx, erx, dur).await,
        _ => None,
    };
    DeliveryOutcome {
        channel: "watchdog".into(),
        detail: format!("已通过原生后台看门狗（{wd_kind}）实时注入活会话（零 input）"),
        reply,
    }
}

/// Deliver `msg` to `target` via its active native watchdog (if connected), else inbox-only.
pub async fn deliver_message(
    engine: Arc<Engine>,
    bus: Arc<MessageBus>,
    target: Arc<Session>,
    msg: AgentMessage,
    mode: DeliveryMode,
    wait_secs: Option<u64>,
    hop: u8,
) -> DeliveryOutcome {
    deliver_message_with_context(engine, bus, target, msg, mode, wait_secs, hop, None, None).await
}

/// Deliver `msg` to `target` strictly via an active native background watchdog (`pre_watchdog`),
/// falling back to inbox-only when no native watchdog is connected.
#[allow(clippy::too_many_arguments)]
pub async fn deliver_message_with_context(
    engine: Arc<Engine>,
    bus: Arc<MessageBus>,
    target: Arc<Session>,
    msg: AgentMessage,
    mode: DeliveryMode,
    wait_secs: Option<u64>,
    hop: u8,
    pre_watchdog: Option<String>,
    pre_subs: Option<PreDeliverySubs>,
) -> DeliveryOutcome {
    if mode == DeliveryMode::Inbox {
        return DeliveryOutcome {
            channel: "inbox".into(), detail: "已写入消息总线与 SSE 实时流".into(), reply: None
        };
    }

    if hop >= MAX_AUTO_WAKE_HOPS {
        return DeliveryOutcome {
            channel: "loop_guard".into(),
            detail: format!("已达自动唤醒跳数上限（{MAX_AUTO_WAKE_HOPS}），消息保留在收件箱防止循环"),
            reply: None,
        };
    }

    if let Some(wd_kind) = pre_watchdog.or_else(|| bus.active_watchdog(&target.key)) {
        return deliver_to_watchdog_session(engine, bus, &target.key, msg, mode, wait_secs, hop, &wd_kind, pre_subs)
            .await;
    }

    DeliveryOutcome {
        channel: "inbox".into(),
        detail: "目标会话未挂载原生后台看门狗，消息已写入消息总线与收件箱".into(),
        reply: None,
    }
}

/// Wait for either an explicit MessageBus reply from `target_key` OR the target session finishing
/// a fresh assistant turn in Uniflo's live Event stream.
async fn wait_for_live_reply(
    bus: &MessageBus,
    target_key: &str,
    orig: &AgentMessage,
    mut bus_rx: tokio::sync::broadcast::Receiver<Arc<AgentMessage>>,
    mut eng_rx: tokio::sync::broadcast::Receiver<Arc<Envelope>>,
    timeout: Duration,
) -> Option<AgentMessage> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last_assistant_text = String::new();
    let mut saw_new_activity = false;

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            if !last_assistant_text.is_empty() {
                return bus.record_reply(target_key, &orig.from, &orig.id, last_assistant_text).ok();
            }
            return None;
        }
        let rem = deadline - now;
        tokio::select! {
            _ = tokio::time::sleep(rem) => {
                if !last_assistant_text.is_empty() {
                    return bus.record_reply(target_key, &orig.from, &orig.id, last_assistant_text).ok();
                }
                return None;
            }
            res = bus_rx.recv() => {
                match res {
                    Ok(m) if m.from == target_key && m.id != orig.id => {
                        return Some((*m).clone());
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                    _ => {}
                }
            }
            res = eng_rx.recv() => {
                if let Ok(env) = res
                    && let Envelope::Event { event, .. } = &*env
                    && event.session == target_key
                {
                    if event.ts > 0 && event.ts.saturating_add(1_500) < orig.created_at {
                        continue;
                    }
                    match &event.body {
                        Body::UserMessage { .. } | Body::TurnStart {} => {
                            saw_new_activity = true;
                            last_assistant_text.clear();
                        }
                        Body::AssistantMessage { text, .. } if !event.partial => {
                            if !text.trim().is_empty() {
                                saw_new_activity = true;
                                last_assistant_text = text.clone();
                            }
                        }
                        Body::TurnEnd { .. } if saw_new_activity && !last_assistant_text.is_empty() => {
                            return bus.record_reply(target_key, &orig.from, &orig.id, last_assistant_text).ok();
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_ancestry_walks_parent_chain_without_cycles() {
        let mut map = HashMap::new();
        map.insert(300, 200);
        map.insert(200, 100);
        map.insert(100, 1);
        assert_eq!(pid_ancestors(300, &map, 6), vec![300, 200, 100]);

        // Cycle safety
        let mut cyc = HashMap::new();
        cyc.insert(10, 20);
        cyc.insert(20, 10);
        assert_eq!(pid_ancestors(10, &cyc, 6), vec![10, 20]);
    }
}
