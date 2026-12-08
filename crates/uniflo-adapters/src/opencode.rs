//! OpenCode-family SQLite stores: OpenCode, Kilo, ZCode, Mimocode and DevEco Code share the
//! `session` / `message` / `part` schema (JSON `data` columns, epoch-ms times).
//!
//! - one assistant `message` per LLM call; its `parts` hold text, reasoning, tool state
//!   (`pending → running → completed|error`, updated in place) and step usage
//! - the turn ends when an assistant message completes with `finish != "tool-calls"`
//! - DevEco Code (`deveco`) runs both as a standalone CLI (`~/.local/share/deveco/deveco*.db`)
//!   and embedded in DevEco Studio (`DevEcoStudio*/deveco-code/v1/data/deveco*.db`), so its
//!   adapter discovers multiple SQLite stores across both layouts and skips `deveco acp`
//!   (the IDE's multi-project shared backend) during process-to-cwd matching.
//!
//! Event `pos` = `part.rowid * 4 + slot` (0 part, 1 tool result, 3 message end), so history
//! pages by part rowid. Follow mode reads new rows by rowid and re-reads only parts and
//! messages that were still open, by primary key — no scans of large tables.

use crate::common::{output_with_reasoning, reported_cost};
use crate::sqlite::{col, columns, int, nonempty, open_ro, source_for_db, text, wal_sig};
use anyhow::Result;
use rusqlite::{Connection, Row};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use uniflo_core::adapter::Batch;
use uniflo_core::procs::ProcCache;
use uniflo_core::util::{env_dir, file_mtime_ms, home, now_ms, str_of, string_of};
use uniflo_core::{Adapter, Cursor, HarnessInfo, HistoryQuery, LiveSession, MetaPatch, ReadOutput, Record};
use uniflo_schema::{Body, Event, Usage, session_key};

/// Sessions updated this recently get their latest parts replayed in a summary (for status).
const HOT_MS: i64 = 7 * 86_400_000;
const SUMMARY_PARTS: i64 = 40;
const OPEN_CAP: usize = 512;
const PROC_TTL: std::time::Duration = std::time::Duration::from_secs(2);

/// DevEco Studio plugin (`org.deveco.code.deveco-code-jetbrains-plugin`) stores SQLite files
/// under `<PathManager.getSystemPath()>/deveco-code/v1/data/deveco*.db` where system path is
/// `~/Library/Caches/Huawei/DevEcoStudio<ver>` on macOS and `%LOCALAPPDATA%\Huawei\DevEcoStudio<ver>` on Windows.
const DEVECO_STUDIO_DIR_PREFIX: &str = "DevEcoStudio";
const DEVECO_STUDIO_DATA_SEGMENTS: [&str; 3] = ["deveco-code", "v1", "data"];
const DEVECO_DB_PREFIX: &str = "deveco";
const DEVECO_DB_EXT: &str = ".db";
const DEVECO_NON_SESSION_SUBCMDS: &[&str] = &[
    "acp",
    "__hdc-shim",
    "serve",
    "web",
    "db",
    "models",
    "session",
    "auth",
    "upgrade",
    "uninstall",
    "export",
    "import",
    "stats",
    "mcp",
    "debug",
    "agent",
    "providers",
    "plug",
    "completion",
    "help",
];
const DEVECO_VALUE_FLAGS: &[&str] =
    &["--log-level", "--model", "-m", "--session", "-s", "--prompt", "--agent", "--port", "--hostname", "--cors"];

/// OpenCode-family data dirs. The CLI keeps XDG layout (`~/.local/share`) even on
/// Windows, but a LOCALAPPDATA install is possible too: prefer whichever actually
/// holds the database, fall back to the XDG path for discovery/watching.
fn data_db(sub: &str, name: &str) -> PathBuf {
    let mut cands = vec![home().join(".local/share").join(sub).join(name)];
    #[cfg(target_os = "windows")]
    if let Some(local) = env_dir("LOCALAPPDATA") {
        cands.push(local.join(sub).join(name));
    }
    cands.sort_by_key(|p| !p.is_file());
    cands.remove(0)
}

fn push_unique(out: &mut Vec<PathBuf>, p: PathBuf) {
    if !out.contains(&p) {
        out.push(p);
    }
}

fn explicit_deveco_db() -> Option<PathBuf> {
    let raw = std::env::var_os("DEVECO_DB").filter(|v| !v.is_empty())?;
    if raw == ":memory:" {
        return None;
    }
    let p = PathBuf::from(&raw);
    if p.is_absolute() {
        // Respect UNIFLO_HOME sandboxing via `env_dir`.
        env_dir("DEVECO_DB")
    } else {
        // Relative file name resolved inside CLI data dirs; reject path traversal.
        let mut comps = p.components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(_)), None) => Some(p),
            _ => None,
        }
    }
}

fn deveco_cli_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(xdg) = env_dir("XDG_DATA_HOME") {
        push_unique(&mut dirs, xdg.join("deveco"));
    }
    push_unique(&mut dirs, home().join(".local/share/deveco"));
    #[cfg(target_os = "windows")]
    {
        let local = env_dir("LOCALAPPDATA").unwrap_or_else(|| home().join("AppData/Local"));
        push_unique(&mut dirs, local.join("deveco"));
    }
    dirs
}

fn deveco_studio_roots() -> Vec<PathBuf> {
    #[allow(unused_mut)]
    let mut roots = Vec::new();
    #[cfg(target_os = "macos")]
    push_unique(&mut roots, home().join("Library/Caches/Huawei"));
    #[cfg(target_os = "windows")]
    {
        let local = env_dir("LOCALAPPDATA").unwrap_or_else(|| home().join("AppData/Local"));
        push_unique(&mut roots, local.join("Huawei"));
    }
    roots
}

pub fn adapters() -> Vec<Arc<dyn Adapter>> {
    let h = home();
    let mk = |id, name, db: PathBuf| Arc::new(OpenCode { info: HarnessInfo { id, name }, db }) as Arc<dyn Adapter>;
    vec![
        mk("opencode", "OpenCode", data_db("opencode", "opencode.db")),
        mk("kilo", "Kilo Code", data_db("kilo", "kilo.db")),
        mk("zcode", "ZCode", h.join(".zcode/cli/db/db.sqlite")),
        mk("mimocode", "MiMo Code", data_db("mimocode", "mimocode.db")),
        Arc::new(DevEco::default_adapter()) as Arc<dyn Adapter>,
    ]
}

pub struct OpenCode {
    pub info: HarnessInfo,
    pub db: PathBuf,
}

/// DevEco Code (`@deveco/deveco-code` CLI + DevEco Studio built-in plugin).
///
/// Shares the OpenCode SQLite schema (`session` / `message` / `part`), while discovering
/// channel-suffixed databases (`deveco.db`, `deveco-stable.db`, …) across both the
/// standalone CLI data directory and versioned `DevEcoStudio*/deveco-code/v1/data` folders.
pub struct DevEco {
    pub info: HarnessInfo,
    pub cli_dirs: Vec<PathBuf>,
    pub studio_roots: Vec<PathBuf>,
    pub explicit_db: Option<PathBuf>,
}

impl DevEco {
    pub fn default_adapter() -> Self {
        DevEco {
            info: HarnessInfo { id: "deveco", name: "DevEco Code" },
            cli_dirs: deveco_cli_dirs(),
            studio_roots: deveco_studio_roots(),
            explicit_db: explicit_deveco_db(),
        }
    }

    fn is_db_name(&self, name: &str) -> bool {
        if name.starts_with('.') {
            return false;
        }
        if name.starts_with(DEVECO_DB_PREFIX) && name.ends_with(DEVECO_DB_EXT) {
            return true;
        }
        self.explicit_db
            .as_deref()
            .filter(|p| !p.is_absolute())
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|expected| expected == name)
    }

    fn studio_data_dirs(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for root in &self.studio_roots {
            let Ok(rd) = std::fs::read_dir(root) else { continue };
            for ent in rd.flatten() {
                let Some(name) = ent.file_name().to_str().map(str::to_owned) else { continue };
                if !name.starts_with(DEVECO_STUDIO_DIR_PREFIX) {
                    continue;
                }
                let mut data = ent.path();
                for seg in DEVECO_STUDIO_DATA_SEGMENTS {
                    data.push(seg);
                }
                if data.is_dir() {
                    push_unique(&mut out, data);
                }
            }
        }
        out.sort();
        out
    }

    fn is_studio_data_dir(&self, dir: &Path) -> bool {
        let mut cur = dir;
        for seg in DEVECO_STUDIO_DATA_SEGMENTS.iter().rev() {
            if cur.file_name().and_then(|n| n.to_str()) != Some(*seg) {
                return false;
            }
            let Some(parent) = cur.parent() else { return false };
            cur = parent;
        }
        let Some(studio_name) = cur.file_name().and_then(|n| n.to_str()) else { return false };
        if !studio_name.starts_with(DEVECO_STUDIO_DIR_PREFIX) {
            return false;
        }
        let Some(root) = cur.parent() else { return false };
        self.studio_roots.iter().any(|r| r == root)
    }

    fn collect_dbs_in(&self, dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for ent in rd.flatten() {
            let Ok(ft) = ent.file_type() else { continue };
            if !ft.is_file() {
                continue;
            }
            if ent.file_name().to_str().is_some_and(|n| self.is_db_name(n)) {
                push_unique(out, ent.path());
            }
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct State {
    part_rowid: i64,
    msg_rowid: i64,
    sess_ts: i64,
    open_parts: Vec<String>,
    open_msgs: Vec<String>,
    wal_size: u64,
    wal_mtime: i64,
}

const PART_SELECT: &str = "SELECT p.rowid, p.id, p.message_id, p.session_id, p.time_created, p.data, m.data, \
     (SELECT max(rowid) FROM part WHERE message_id = p.message_id) FROM part p JOIN message m ON m.id = p.message_id";

struct PartRow {
    rowid: i64,
    id: String,
    msg_id: String,
    sid: String,
    ts: i64,
    part: Value,
    msg: Value,
    last_of_msg: bool,
}

fn part_row(r: &Row) -> PartRow {
    let rowid = int(r, 0).unwrap_or(0);
    PartRow {
        rowid,
        id: text(r, 1).unwrap_or_default(),
        msg_id: text(r, 2).unwrap_or_default(),
        sid: text(r, 3).unwrap_or_default(),
        ts: int(r, 4).unwrap_or(0),
        part: text(r, 5).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null),
        msg: text(r, 6).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null),
        last_of_msg: int(r, 7) == Some(rowid),
    }
}

fn parts(c: &Connection, filter: &str, args: &[&dyn rusqlite::ToSql]) -> Result<Vec<PartRow>> {
    let mut st = c.prepare(&format!("{PART_SELECT} {filter}"))?;
    let rows = st.query_map(args, |r| Ok(part_row(r)))?.flatten().collect();
    Ok(rows)
}

fn msg_done(m: &Value) -> bool {
    str_of(m, "role") != Some("assistant")
        || m.pointer("/time/completed").is_some_and(|t| !t.is_null())
        || m.get("error").is_some_and(|e| !e.is_null())
}

fn msg_model(m: &Value) -> Option<String> {
    string_of(m, "modelID")
        .or_else(|| m.pointer("/model/modelID").and_then(Value::as_str).map(str::to_owned))
        .filter(|s| !s.trim().is_empty())
}

/// Latest non-empty model recorded in `message.data` (`$.modelID` on assistant rows or
/// `$.model.modelID` on user rows) per session up to `max_rowid`, in one indexed SQL pass.
fn latest_models(c: &Connection, max_msg_rowid: i64) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let sql = "SELECT session_id, \
               COALESCE(NULLIF(json_extract(data, '$.modelID'), ''), NULLIF(json_extract(data, '$.model.modelID'), '')), \
               MAX(rowid) \
               FROM message \
               WHERE rowid <= ?1 AND json_valid(data) \
                 AND COALESCE(NULLIF(json_extract(data, '$.modelID'), ''), NULLIF(json_extract(data, '$.model.modelID'), '')) IS NOT NULL \
               GROUP BY session_id";
    let Ok(mut st) = c.prepare(sql) else { return out };
    let Ok(rows) = st.query_map([max_msg_rowid], |r| Ok((text(r, 0), text(r, 1)))) else { return out };
    for (sid, model) in rows.flatten() {
        if let (Some(sid), Some(model)) = (sid, model)
            && !sid.is_empty()
            && !model.trim().is_empty()
        {
            out.insert(sid, model);
        }
    }
    out
}

struct Emitter<'a> {
    harness: &'a str,
    batch: &'a mut Batch,
    open_parts: Vec<String>,
    open_msgs: Vec<String>,
}

impl Emitter<'_> {
    fn push(&mut self, sid: &str, id: String, ts: i64, pos: i64, partial: bool, body: Body) {
        let e = Event {
            id,
            session: session_key(self.harness, sid),
            ts,
            pos: Some(pos.max(0) as u64),
            partial,
            truncated: false,
            body,
        };
        self.batch.items.push((sid.to_owned(), Record::Event(e)));
    }

    fn part(&mut self, p: &PartRow, emit_meta: bool) {
        let role = str_of(&p.msg, "role").unwrap_or("");
        let done = msg_done(&p.msg);
        let model = msg_model(&p.msg);
        if emit_meta && let Some(m) = &model {
            self.batch
                .items
                .push((p.sid.clone(), Record::Meta(MetaPatch { model: Some(m.clone()), ..Default::default() })));
        }
        let base = p.rowid * 4;
        let ts = p.part.pointer("/time/start").and_then(Value::as_i64).unwrap_or(p.ts);
        let streaming = !done && p.part.pointer("/time/end").is_none_or(Value::is_null);
        let mut open = false;
        match str_of(&p.part, "type").unwrap_or("") {
            "text" => {
                let text = str_of(&p.part, "text").unwrap_or("").to_owned();
                if role == "user" {
                    let synthetic = p.part.get("synthetic").and_then(Value::as_bool).unwrap_or(false);
                    self.push(&p.sid, p.id.clone(), ts, base, false, Body::UserMessage { text, synthetic });
                } else {
                    open = streaming;
                    self.push(&p.sid, p.id.clone(), ts, base, streaming, Body::AssistantMessage { text, model });
                }
            }
            "reasoning" => {
                open = streaming;
                let text = str_of(&p.part, "text").unwrap_or("").to_owned();
                self.push(&p.sid, p.id.clone(), ts, base, streaming, Body::Reasoning { text });
            }
            "tool" => {
                let st = p.part.get("state").unwrap_or(&Value::Null);
                let status = str_of(st, "status").unwrap_or("");
                let finished = matches!(status, "completed" | "error");
                open = !finished;
                let call_id = str_of(&p.part, "callID").unwrap_or(&p.id).to_owned();
                let name = str_of(&p.part, "tool").unwrap_or("").to_owned();
                let input = st.get("input").cloned().unwrap_or(Value::Null);
                let call = Body::ToolCall { call_id: call_id.clone(), name: name.clone(), input };
                self.push(&p.sid, p.id.clone(), ts, base, !finished, call);
                if finished {
                    let output = string_of(st, "output").or_else(|| string_of(st, "error")).unwrap_or_default();
                    let end = st.pointer("/time/end").and_then(Value::as_i64).unwrap_or(ts);
                    let res = Body::ToolResult { call_id, name: Some(name), output, is_error: status == "error" };
                    self.push(&p.sid, format!("{}:r", p.id), end, base + 1, false, res);
                }
            }
            "step-finish" => {
                let t = p.part.get("tokens").unwrap_or(&Value::Null);
                let n = |ptr: &str| t.pointer(ptr).and_then(Value::as_u64).unwrap_or(0);
                let (input, output, reasoning) = (n("/input"), n("/output"), n("/reasoning"));
                let (cache_read, cache_write) = (n("/cache/read"), n("/cache/write"));
                // Versions differ on whether `output` already holds reasoning; `total` tells.
                let total = t.get("total").and_then(Value::as_u64);
                let output = match total {
                    Some(x) if x == input + output + cache_read + cache_write => output,
                    Some(x) if x == input + output + reasoning + cache_read + cache_write => output + reasoning,
                    _ => output_with_reasoning(output, reasoning),
                };
                let usage = Usage {
                    input,
                    output,
                    cache_read,
                    cache_write,
                    reasoning,
                    model,
                    cost_usd: reported_cost(p.part.get("cost")),
                };
                self.push(&p.sid, p.id.clone(), ts, base, false, Body::Usage(usage));
            }
            "patch" => {
                let files: Vec<&str> = p
                    .part
                    .get("files")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                self.push(
                    &p.sid,
                    p.id.clone(),
                    ts,
                    base,
                    false,
                    Body::System { subtype: "patch".into(), text: files.join("\n") },
                );
            }
            "file" => {
                let name = string_of(&p.part, "filename").or_else(|| string_of(&p.part, "url")).unwrap_or_default();
                self.push(&p.sid, p.id.clone(), ts, base, false, Body::System { subtype: "file".into(), text: name });
            }
            "compaction" => self.push(
                &p.sid,
                p.id.clone(),
                ts,
                base,
                false,
                Body::System { subtype: "compact".into(), text: String::new() },
            ),
            // `snip` (history snip compact marker) and `debug-state` (`/debug` sticky mode marker)
            // are DevEco Code internal markers attached to textless user rows.
            "step-start" | "snapshot" | "agent" | "subtask" | "retry" | "timeline" | "snip" | "debug-state" => {}
            other => self.batch.unknown.push(format!("part={other}")),
        }
        if open && self.open_parts.len() < OPEN_CAP && !self.open_parts.contains(&p.id) {
            self.open_parts.push(p.id.clone());
        }
        if p.last_of_msg {
            self.message_end(&p.sid, &p.msg_id, &p.msg, base + 3);
        }
    }

    /// Error / turn-end events of a completed assistant message, or remember it as open.
    fn message_end(&mut self, sid: &str, msg_id: &str, m: &Value, pos: i64) {
        if str_of(m, "role") != Some("assistant") {
            return;
        }
        if !msg_done(m) {
            if self.open_msgs.len() < OPEN_CAP && !self.open_msgs.iter().any(|x| x == msg_id) {
                self.open_msgs.push(msg_id.to_owned());
            }
            return;
        }
        let ts = m
            .pointer("/time/completed")
            .and_then(Value::as_i64)
            .or_else(|| m.pointer("/time/created").and_then(Value::as_i64))
            .unwrap_or(0);
        let mut reason = string_of(m, "finish");
        if let Some(err) = m.get("error").filter(|e| !e.is_null()) {
            let name = str_of(err, "name").unwrap_or("error");
            let msg = err.pointer("/data/message").and_then(Value::as_str).unwrap_or("");
            self.push(
                sid,
                format!("{msg_id}:err"),
                ts,
                pos - 1,
                false,
                Body::System { subtype: "error".into(), text: format!("{name}: {msg}") },
            );
            reason = Some(if name == "MessageAbortedError" { "aborted".into() } else { "error".into() });
        }
        if reason.as_deref() != Some("tool-calls") {
            self.push(sid, format!("{msg_id}:end"), ts, pos, false, Body::TurnEnd { reason });
        }
    }
}

struct SessSchema {
    select: String,
}

impl SessSchema {
    fn load(c: &Connection) -> Result<Self> {
        let s = columns(c, "session")?;
        Ok(SessSchema {
            select: format!(
                "SELECT id, {}, {}, title, time_created, time_updated FROM session",
                col(&s, "parent_id"),
                col(&s, "directory")
            ),
        })
    }
}

fn sess_meta(r: &Row) -> (String, MetaPatch, i64) {
    let id = text(r, 0).unwrap_or_default();
    let updated = int(r, 5).unwrap_or(0);
    let patch = MetaPatch {
        parent: nonempty(r, 1).filter(|p| *p != id),
        title: nonempty(r, 3).map(|t| (2, t)),
        cwd: nonempty(r, 2),
        model: None,
        started_at: int(r, 4).filter(|t| *t > 0),
        updated_at: Some(updated).filter(|t| *t > 0),
        ..Default::default()
    };
    (id, patch, updated)
}

fn max_of(c: &Connection, sql: &str) -> Result<i64> {
    Ok(c.query_row(sql, [], |r| r.get::<_, Option<i64>>(0))?.unwrap_or(0))
}

fn has_core_tables(c: &Connection) -> Result<bool> {
    Ok(!columns(c, "session")?.is_empty() && !columns(c, "message")?.is_empty() && !columns(c, "part")?.is_empty())
}

fn snapshot_state(c: &Connection, src: &Path) -> Result<State> {
    let (wal_size, wal_mtime) = wal_sig(src);
    Ok(State {
        part_rowid: max_of(c, "SELECT max(rowid) FROM part")?,
        msg_rowid: max_of(c, "SELECT max(rowid) FROM message")?,
        sess_ts: max_of(c, "SELECT max(time_updated) FROM session")?,
        open_parts: Vec::new(),
        open_msgs: Vec::new(),
        wal_size,
        wal_mtime,
    })
}

fn make_cursor(src: &Path, st: &State) -> Cursor {
    let md = std::fs::metadata(src).ok();
    Cursor {
        offset: st.part_rowid.max(0) as u64,
        size: md.as_ref().map_or(0, |m| m.len()),
        mtime_ms: md.as_ref().map_or(0, file_mtime_ms),
        state: serde_json::to_value(st).unwrap_or_default(),
    }
}

fn summary_db(harness: &'static str, c: &Connection, mut st: State, reset: bool, src: &Path) -> Result<ReadOutput> {
    let mut batch = Batch::default();
    let ss = SessSchema::load(c)?;
    let mut sessions = Vec::new();
    {
        let mut q = c.prepare(&ss.select)?;
        for row in q.query_map([], |r| Ok(sess_meta(r)))?.flatten() {
            sessions.push(row);
        }
    }
    let mut models = latest_models(c, st.msg_rowid);
    let hot_after = now_ms() - HOT_MS;
    let mut em = Emitter { harness, batch: &mut batch, open_parts: Vec::new(), open_msgs: Vec::new() };
    for (id, mut patch, updated) in sessions {
        if let Some(m) = models.remove(&id) {
            patch.model = Some(m);
        }
        em.batch.items.push((id.clone(), Record::Meta(patch)));
        if updated < hot_after {
            continue;
        }
        let mut rows = parts(
            c,
            "WHERE p.session_id = ?1 AND p.rowid <= ?2 ORDER BY p.rowid DESC LIMIT ?3",
            &[&id, &st.part_rowid, &SUMMARY_PARTS],
        )?;
        rows.reverse();
        for p in &rows {
            em.part(p, true);
        }
    }
    st.open_parts = em.open_parts;
    st.open_msgs = em.open_msgs;
    Ok(ReadOutput { cursor: make_cursor(src, &st), batch, summary: true, reset })
}

fn follow_db(harness: &'static str, c: &Connection, prev: State, mut st: State, src: &Path) -> Result<ReadOutput> {
    let mut batch = Batch::default();
    let ss = SessSchema::load(c)?;
    {
        let mut q = c.prepare(&format!("{} WHERE time_updated > ?1 AND time_updated <= ?2", ss.select))?;
        for (id, patch, _) in q.query_map([prev.sess_ts, st.sess_ts], |r| Ok(sess_meta(r)))?.flatten() {
            batch.items.push((id, Record::Meta(patch)));
        }
    }
    let mut em = Emitter { harness, batch: &mut batch, open_parts: Vec::new(), open_msgs: Vec::new() };
    // Parts that were still streaming, re-read by primary key (upserts): do not re-emit
    // model metadata from older open parts so a completed earlier tool call cannot overwrite
    // a newer turn's model.
    for id in &prev.open_parts {
        for p in parts(c, "WHERE p.id = ?1 AND p.rowid <= ?2", &[id, &prev.part_rowid])? {
            em.part(&p, false);
        }
    }
    for p in parts(c, "WHERE p.rowid > ?1 AND p.rowid <= ?2 ORDER BY p.rowid", &[&prev.part_rowid, &st.part_rowid])? {
        em.part(&p, true);
    }
    // Messages that were open, plus new message rows that have no parts yet.
    let mut q = c.prepare(
        "SELECT m.id, m.session_id, m.data, (SELECT max(rowid) FROM part WHERE message_id = m.id) FROM message m WHERE m.id = ?1",
    )?;
    let mut new_msgs: Vec<String> = Vec::new();
    {
        let mut n = c.prepare("SELECT id FROM message WHERE rowid > ?1 AND rowid <= ?2 ORDER BY rowid")?;
        for id in n.query_map([prev.msg_rowid, st.msg_rowid], |r| r.get::<_, String>(0))?.flatten() {
            new_msgs.push(id);
        }
    }
    let mut check: Vec<String> = prev.open_msgs.clone();
    for id in &new_msgs {
        if !check.contains(id) {
            check.push(id.clone());
        }
    }
    for id in check {
        let is_new = new_msgs.contains(&id);
        let row = q.query_row([&id], |r| Ok((text(r, 1).unwrap_or_default(), text(r, 2), int(r, 3))));
        let Ok((sid, Some(data), last)) = row else { continue };
        let Ok(m) = serde_json::from_str::<Value>(&data) else { continue };
        // New messages with no parts yet (e.g. a fresh user prompt with a switched model or
        // a freshly created assistant row) still announce the session's active model.
        if is_new
            && last.is_none_or(|r| r <= prev.part_rowid)
            && let Some(model) = msg_model(&m)
        {
            em.batch.items.push((sid.clone(), Record::Meta(MetaPatch { model: Some(model), ..Default::default() })));
        }
        if em.open_msgs.contains(&id) {
            continue;
        }
        let pos = last.map_or(0, |r| r * 4 + 3);
        // A message whose last part arrived in this batch already emitted its end.
        if last.is_some_and(|r| r > prev.part_rowid) && msg_done(&m) {
            continue;
        }
        em.message_end(&sid, &id, &m, pos);
    }
    st.open_parts = em.open_parts;
    st.open_msgs = em.open_msgs;
    Ok(ReadOutput { cursor: make_cursor(src, &st), batch, summary: false, reset: false })
}

fn read_db(harness: &'static str, src: &Path, cursor: Option<&Cursor>) -> Result<ReadOutput> {
    let c = open_ro(src)?;
    c.execute_batch("BEGIN")?;
    let out = if !has_core_tables(&c)? {
        let (wal_size, wal_mtime) = wal_sig(src);
        let st = State { wal_size, wal_mtime, ..State::default() };
        Ok(ReadOutput {
            cursor: make_cursor(src, &st),
            batch: Batch::default(),
            summary: cursor.is_none(),
            reset: false,
        })
    } else {
        let st = snapshot_state(&c, src)?;
        let prev = cursor.and_then(|cur| serde_json::from_value::<State>(cur.state.clone()).ok());
        match prev {
            Some(p) if p.part_rowid <= st.part_rowid && p.msg_rowid <= st.msg_rowid => {
                follow_db(harness, &c, p, st, src)
            }
            Some(_) => summary_db(harness, &c, st, true, src),
            None => summary_db(harness, &c, st, false, src),
        }
    };
    c.execute_batch("COMMIT")?;
    out
}

fn history_db(harness: &'static str, src: &Path, session_id: &str, q: &HistoryQuery) -> Result<Vec<Event>> {
    let c = open_ro(src)?;
    if !has_core_tables(&c)? {
        return Ok(Vec::new());
    }
    let before = q.before.map_or(i64::MAX, |b| (b / 4) as i64);
    let limit = q.limit.max(1) as i64;
    let mut rows = parts(
        &c,
        "WHERE p.session_id = ?1 AND p.rowid < ?2 ORDER BY p.rowid DESC LIMIT ?3",
        &[&session_id, &before, &limit],
    )?;
    rows.reverse();
    let mut batch = Batch::default();
    let mut em = Emitter { harness, batch: &mut batch, open_parts: Vec::new(), open_msgs: Vec::new() };
    for p in &rows {
        em.part(p, false);
    }
    Ok(batch
        .items
        .into_iter()
        .filter_map(|(_, r)| match r {
            Record::Event(e) => Some(e),
            Record::Meta(_) => None,
        })
        .collect())
}

fn changed_db(src: &Path, cursor: &Cursor) -> bool {
    let Ok(md) = std::fs::metadata(src) else { return true };
    if md.len() != cursor.size || file_mtime_ms(&md) != cursor.mtime_ms {
        return true;
    }
    match serde_json::from_value::<State>(cursor.state.clone()) {
        Ok(st) => (st.wal_size, st.wal_mtime) != wal_sig(src),
        Err(_) => true,
    }
}

impl Adapter for OpenCode {
    fn info(&self) -> HarnessInfo {
        self.info
    }

    fn roots(&self) -> Vec<PathBuf> {
        self.db.parent().filter(|p| p.is_dir()).map(Path::to_path_buf).into_iter().collect()
    }

    fn source_for(&self, path: &Path) -> Option<PathBuf> {
        source_for_db(&self.db, path)
    }

    fn discover(&self) -> Vec<PathBuf> {
        if self.db.is_file() { vec![self.db.clone()] } else { Vec::new() }
    }

    fn read(&self, src: &Path, cursor: Option<&Cursor>) -> Result<ReadOutput> {
        read_db(self.info.id, src, cursor)
    }

    fn history(&self, src: &Path, session_id: &str, q: &HistoryQuery) -> Result<Vec<Event>> {
        history_db(self.info.id, src, session_id, q)
    }

    fn changed(&self, src: &Path, cursor: &Cursor) -> bool {
        changed_db(src, cursor)
    }

    fn live(&self) -> Option<Vec<LiveSession>> {
        if !self.db.is_file() {
            return None;
        }
        static OPENCODE: ProcCache = ProcCache::new(PROC_TTL, is_opencode);
        static KILO: ProcCache = ProcCache::new(PROC_TTL, is_kilo);
        static MIMOCODE: ProcCache = ProcCache::new(PROC_TTL, is_mimocode);
        static ZCODE: ProcCache = ProcCache::new(PROC_TTL, is_zcode);
        let procs = match self.info.id {
            "kilo" => &KILO,
            "mimocode" => &MIMOCODE,
            "zcode" => &ZCODE,
            _ => &OPENCODE,
        }
        .get();
        if procs.is_empty() {
            return Some(Vec::new());
        }
        let c = open_ro(&self.db).ok()?;
        let mut out = Vec::new();
        for p in procs {
            let Some(cwd) = p.cwd.as_ref().and_then(|c| c.to_str()) else { continue };
            let mut stmt =
                c.prepare("SELECT id FROM session WHERE directory = ?1 ORDER BY time_updated DESC LIMIT 1").ok()?;
            let sid: Option<String> = stmt.query_row([&cwd], |r| Ok(text(r, 0))).ok().flatten();
            if let Some(id) = sid {
                out.push(LiveSession { id, pid: p.pid, status: None });
            }
        }
        Some(out)
    }
}

impl Adapter for DevEco {
    fn info(&self) -> HarnessInfo {
        self.info
    }

    fn roots(&self) -> Vec<PathBuf> {
        // Watch only concrete data directories (`deveco` CLI data dir + each `DevEcoStudio*/deveco-code/v1/data`),
        // never `Huawei/` or `DevEcoStudio*` roots whose IntelliJ index/cache trees churn continuously.
        let mut out = Vec::new();
        for dir in &self.cli_dirs {
            if dir.is_dir() {
                push_unique(&mut out, dir.clone());
            }
        }
        for dir in self.studio_data_dirs() {
            push_unique(&mut out, dir);
        }
        if let Some(p) = self.explicit_db.as_deref().filter(|p| p.is_absolute())
            && let Some(parent) = p.parent().filter(|d| d.is_dir())
        {
            push_unique(&mut out, parent.to_path_buf());
        }
        out.sort();
        out
    }

    fn source_for(&self, path: &Path) -> Option<PathBuf> {
        if let Some(explicit) = self.explicit_db.as_deref().filter(|p| p.is_absolute())
            && let Some(src) = source_for_db(explicit, path)
        {
            return Some(src);
        }
        let parent = path.parent()?;
        let name = path.file_name()?.to_str()?;
        let base = name.strip_suffix("-wal").or_else(|| name.strip_suffix("-shm")).unwrap_or(name);
        if !self.is_db_name(base) {
            return None;
        }
        let in_cli = self.cli_dirs.iter().any(|d| d == parent);
        if in_cli || self.is_studio_data_dir(parent) { Some(parent.join(base)) } else { None }
    }

    fn discover(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for dir in &self.cli_dirs {
            self.collect_dbs_in(dir, &mut out);
        }
        for dir in self.studio_data_dirs() {
            self.collect_dbs_in(&dir, &mut out);
        }
        if let Some(p) = self.explicit_db.as_deref().filter(|p| p.is_absolute() && p.is_file()) {
            push_unique(&mut out, p.to_path_buf());
        }
        out.sort();
        out
    }

    fn read(&self, src: &Path, cursor: Option<&Cursor>) -> Result<ReadOutput> {
        read_db(self.info.id, src, cursor)
    }

    fn history(&self, src: &Path, session_id: &str, q: &HistoryQuery) -> Result<Vec<Event>> {
        history_db(self.info.id, src, session_id, q)
    }

    fn changed(&self, src: &Path, cursor: &Cursor) -> bool {
        changed_db(src, cursor)
    }

    fn live(&self) -> Option<Vec<LiveSession>> {
        let dbs = self.discover();
        if dbs.is_empty() {
            return None;
        }
        static DEVECO: ProcCache = ProcCache::new(PROC_TTL, is_deveco);
        let procs = DEVECO.get();
        if procs.is_empty() {
            return Some(Vec::new());
        }
        let conns: Vec<Connection> = dbs.iter().filter_map(|p| open_ro(p).ok()).collect();
        if conns.is_empty() {
            return Some(Vec::new());
        }
        let mut out = Vec::new();
        for p in procs {
            let Some(cwd) = p.cwd.as_ref().and_then(|c| c.to_str()) else { continue };
            let mut best: Option<(String, i64)> = None;
            for c in &conns {
                let Ok(mut stmt) = c.prepare(
                    "SELECT id, time_updated FROM session WHERE directory = ?1 ORDER BY time_updated DESC LIMIT 1",
                ) else {
                    continue;
                };
                if let Ok((Some(id), updated)) = stmt.query_row([&cwd], |r| Ok((text(r, 0), int(r, 1).unwrap_or(0))))
                    && best.as_ref().is_none_or(|(_, prev)| updated > *prev)
                {
                    best = Some((id, updated));
                }
            }
            if let Some((id, _)) = best {
                out.push(LiveSession { id, pid: p.pid, status: None });
            }
        }
        Some(out)
    }
}

fn is_kilo(args: &str) -> bool {
    is_proc("kilo", args)
}

fn is_opencode(args: &str) -> bool {
    is_proc("opencode", args)
}

fn is_mimocode(args: &str) -> bool {
    is_proc("mimocode", args)
}

fn is_zcode(args: &str) -> bool {
    is_proc("zcode", args)
}

fn is_deveco(args: &str) -> bool {
    is_proc("deveco", args)
}

/// Split an argv string respecting `"..."` and `'...'` quoting (e.g. Windows paths with spaces).
fn split_argv(args: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = args.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let quote = matches!(bytes[i], b'"' | b'\'').then_some(bytes[i]);
        if let Some(q) = quote {
            i += 1;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            let end = i;
            if i < bytes.len() {
                i += 1;
            }
            out.push(&args[start + 1..end]);
        } else {
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            out.push(&args[start..i]);
        }
    }
    out
}

/// Returns `true` when `rest` (argv after `deveco`) launches an interactive/run session
/// rather than the IDE shared `acp` backend, internal `__hdc-shim`, server, or utility command.
fn is_deveco_session_argv(rest: &[&str]) -> bool {
    let mut i = 0;
    while i < rest.len() {
        let tok = rest[i];
        if tok == "--" {
            break;
        }
        if matches!(tok, "-v" | "--version" | "-h" | "--help") {
            return false;
        }
        if let Some((flag, _)) = tok.split_once('=')
            && flag.starts_with('-')
        {
            i += 1;
            continue;
        }
        if DEVECO_VALUE_FLAGS.contains(&tok) {
            i += 2;
            continue;
        }
        if tok.starts_with('-') {
            i += 1;
            continue;
        }
        // First positional argument: subcommand or project path.
        let sub = tok.to_ascii_lowercase();
        return !DEVECO_NON_SESSION_SUBCMDS.contains(&sub.as_str());
    }
    true
}

fn is_proc(id: &str, args: &str) -> bool {
    let tokens = split_argv(args);
    let Some(&first) = tokens.first() else { return false };
    // Windows argv quotes paths that contain separators/spaces; paths use backslashes.
    fn base(s: &str) -> String {
        let name = s.trim_matches('"').rsplit(['/', '\\']).next().unwrap_or(s).to_ascii_lowercase();
        name.strip_suffix(".exe").or_else(|| name.strip_suffix(".cmd")).unwrap_or(&name).to_owned()
    }
    let first_base = base(first);
    let (target, rest) = if matches!(first_base.as_str(), "bun" | "node" | "deno" | "tsx") {
        (tokens.get(1).copied().unwrap_or(""), tokens.get(2..).unwrap_or(&[]))
    } else {
        (first, tokens.get(1..).unwrap_or(&[]))
    };
    let target_base = base(target);
    match id {
        "kilo" => target_base == "kilo" || target_base == "kilocode",
        "opencode" => target_base == "opencode",
        "mimocode" => target_base == "mimocode",
        "zcode" => target_base == "zcode",
        "deveco" => target_base == "deveco" && is_deveco_session_argv(rest),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testkit::{group, kinds};
    use rusqlite::params;
    use serde_json::json;
    use uniflo_schema::Status;

    #[test]
    fn is_proc_matches_posix_and_windows_argv() {
        assert!(is_proc("opencode", "opencode serve"));
        assert!(is_proc("opencode", "/usr/local/bin/opencode run"));
        assert!(is_proc("kilo", "node /opt/kilo/bin/kilo"));
        // Windows: quoted backslash paths from Win32_Process.CommandLine.
        assert!(is_proc("opencode", "\"C:\\Users\\me\\bin\\opencode.exe\" serve"));
        assert!(is_proc("kilo", "C:\\tools\\kilocode.exe --ui"));
        assert!(!is_proc("opencode", "notepad.exe"));
        assert!(!is_proc("opencode", "node open_sesame.js"));
    }

    struct Db {
        _dir: tempfile::TempDir,
        path: PathBuf,
        w: Connection,
        ad: OpenCode,
    }

    fn db() -> Db {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.db");
        let w = Connection::open(&path).unwrap();
        w.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, slug TEXT, directory TEXT, title TEXT,
               version TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);",
        )
        .unwrap();
        let ad = OpenCode { info: HarnessInfo { id: "opencode", name: "OpenCode" }, db: path.clone() };
        Db { _dir: dir, path, w, ad }
    }

    impl Db {
        fn session(&self, id: &str, parent: Option<&str>, updated: i64) {
            self.w
                .execute(
                    "INSERT OR REPLACE INTO session VALUES (?1,'p',?2,'s','/work','Title '||?1,'1',?3,?3)",
                    params![id, parent, updated],
                )
                .unwrap();
        }
        fn msg(&self, id: &str, sid: &str, data: Value) {
            let t = now_ms();
            self.w
                .execute(
                    "INSERT OR REPLACE INTO message VALUES (?1,?2,?3,?3,?4)",
                    params![id, sid, t, data.to_string()],
                )
                .unwrap();
        }
        fn part(&self, id: &str, mid: &str, sid: &str, data: Value) {
            let t = now_ms();
            self.w
                .execute("INSERT INTO part VALUES (?1,?2,?3,?4,?4,?5)", params![id, mid, sid, t, data.to_string()])
                .unwrap();
        }
        fn update_part(&self, id: &str, data: Value) {
            self.w
                .execute(
                    "UPDATE part SET data=?2, time_updated=time_updated+1 WHERE id=?1",
                    params![id, data.to_string()],
                )
                .unwrap();
        }
    }

    fn seed_turn(d: &Db) {
        let now = now_ms();
        d.session("ses_1", None, now);
        d.msg("msg_u", "ses_1", json!({"role":"user","time":{"created":now}}));
        d.part("prt_1", "msg_u", "ses_1", json!({"type":"text","text":"refactor it"}));
        d.msg("msg_a", "ses_1", json!({"role":"assistant","modelID":"glm","time":{"created":now}}));
        d.part("prt_2", "msg_a", "ses_1", json!({"type":"reasoning","text":"plan","time":{"start":now,"end":now}}));
        d.part("prt_3", "msg_a", "ses_1", json!({"type":"tool","callID":"call_1","tool":"bash","state":{"status":"running","input":{"command":"ls"}}}));
    }

    #[test]
    fn summary_maps_parts_and_tracks_open_work() {
        let d = db();
        seed_turn(&d);
        d.session("ses_old", Some("ses_1"), 1_000);
        let out = d.ad.read(&d.path, None).unwrap();
        assert!(out.summary);
        let g = group(out.batch);
        let s = &g["ses_1"];
        assert_eq!(kinds(&s.events), vec!["user_message", "reasoning", "tool_call"]);
        assert!(s.events[2].partial);
        assert_eq!(s.status(), Status::Work);
        assert_eq!(s.meta.cwd.as_deref(), Some("/work"));
        assert_eq!(s.meta.model.as_deref(), Some("glm"));
        assert_eq!(g["ses_old"].meta.parent.as_deref(), Some("ses_1"));
        assert!(g["ses_old"].events.is_empty(), "cold sessions only contribute metadata");
        let st: State = serde_json::from_value(out.cursor.state).unwrap();
        assert_eq!(st.open_parts, vec!["prt_3"]);
        assert_eq!(st.open_msgs, vec!["msg_a"]);
    }

    #[test]
    fn follow_upserts_open_parts_and_closes_turn() {
        let d = db();
        seed_turn(&d);
        let first = d.ad.read(&d.path, None).unwrap();
        assert!(!d.ad.changed(&d.path, &first.cursor));
        d.update_part("prt_3", json!({"type":"tool","callID":"call_1","tool":"bash","state":{"status":"completed","input":{"command":"ls"},"output":"a.rs","time":{"start":1,"end":2}}}));
        d.part("prt_4", "msg_a", "ses_1", json!({"type":"step-finish","reason":"tool-calls","cost":0.002,"tokens":{"total":17,"input":9,"output":3,"reasoning":1,"cache":{"read":4,"write":0}}}));
        let t = now_ms();
        d.w.execute(
            "UPDATE message SET data=?2 WHERE id=?1",
            params![
                "msg_a",
                json!({"role":"assistant","modelID":"glm","finish":"tool-calls","time":{"created":t,"completed":t}})
                    .to_string()
            ],
        )
        .unwrap();
        d.msg("msg_b", "ses_1", json!({"role":"assistant","modelID":"glm","time":{"created":t}}));
        d.part("prt_5", "msg_b", "ses_1", json!({"type":"text","text":"done","time":{"start":t,"end":t}}));
        d.w.execute(
            "UPDATE message SET data=?2 WHERE id=?1",
            params![
                "msg_b",
                json!({"role":"assistant","finish":"stop","time":{"created":t,"completed":t}}).to_string()
            ],
        )
        .unwrap();
        assert!(d.ad.changed(&d.path, &first.cursor));

        let out = d.ad.read(&d.path, Some(&first.cursor)).unwrap();
        assert!(!out.summary);
        let g = group(out.batch);
        let s = &g["ses_1"];
        assert_eq!(kinds(&s.events), vec!["tool_call", "tool_result", "usage", "assistant_message", "turn_end"]);
        assert!(!s.events[0].partial, "tool call upserted as finished");
        assert!(
            matches!(&s.events[1].body, Body::ToolResult { output, call_id, .. } if output == "a.rs" && call_id == "call_1")
        );
        // `total` counts reasoning apart from `output`, so it is added back; `cost` is the harness amount.
        assert!(matches!(&s.events[2].body, Body::Usage(u)
            if (u.input, u.cache_read, u.output, u.reasoning) == (9, 4, 4, 1)
                && u.cost_usd == Some(0.002) && u.model.as_deref() == Some("glm")));
        assert!(matches!(&s.events[4].body, Body::TurnEnd { reason: Some(r) } if r == "stop"));
        let st: State = serde_json::from_value(out.cursor.state.clone()).unwrap();
        assert!(st.open_parts.is_empty() && st.open_msgs.is_empty());

        let again = d.ad.read(&d.path, Some(&out.cursor)).unwrap();
        assert!(again.batch.items.iter().all(|(_, r)| matches!(r, Record::Meta(_))), "no duplicate events");
    }

    #[test]
    fn errors_end_the_turn_and_history_pages() {
        let d = db();
        let now = now_ms();
        d.session("ses_e", None, now);
        for i in 0..10 {
            d.msg(&format!("u{i}"), "ses_e", json!({"role":"user"}));
            d.part(&format!("p{i}"), &format!("u{i}"), "ses_e", json!({"type":"text","text":format!("q{i}")}));
        }
        d.msg("a", "ses_e", json!({"role":"assistant","error":{"name":"MessageAbortedError","data":{"message":"stop"}},"time":{"created":now}}));
        d.part("pa", "a", "ses_e", json!({"type":"text","text":"partial answer","time":{"start":now}}));
        let g = group(d.ad.read(&d.path, None).unwrap().batch);
        let s = &g["ses_e"];
        assert_eq!(s.status(), Status::Idle);
        assert!(matches!(&s.events.last().unwrap().body, Body::TurnEnd { reason: Some(r) } if r == "aborted"));

        let page1 = d.ad.history(&d.path, "ses_e", &HistoryQuery { before: None, limit: 4 }).unwrap();
        assert_eq!(
            kinds(&page1),
            vec!["user_message", "user_message", "user_message", "assistant_message", "system", "turn_end"]
        );
        let page2 = d.ad.history(&d.path, "ses_e", &HistoryQuery { before: page1[0].pos, limit: 100 }).unwrap();
        assert_eq!(page2.len(), 7);
        assert!(page2.last().unwrap().pos < page1[0].pos);
    }

    #[test]
    fn source_mapping() {
        let d = db();
        let dir = d.path.parent().unwrap();
        assert_eq!(d.ad.source_for(&dir.join("opencode.db-wal")), Some(d.path.clone()));
        assert_eq!(d.ad.source_for(&dir.join("snapshot/x")), None);
        assert_eq!(d.ad.discover(), vec![d.path.clone()]);
    }

    #[test]
    fn kilo_adapter_properties_and_process_matching() {
        assert!(is_kilo("kilo"));
        assert!(is_kilo("/usr/local/bin/kilo"));
        assert!(is_kilo("node /usr/local/bin/kilo"));
        assert!(is_kilo("bun /Users/user/.bun/bin/kilocode"));
        assert!(!is_kilo("vim /tmp/kilo"));
    }

    #[test]
    fn cold_sessions_get_latest_model_and_open_parts_do_not_revert_switch() {
        let d = db();
        let cold_ts = now_ms() - HOT_MS - 86_400_000;
        let hot_ts = now_ms();
        // Cold session (> 7 days old) switched from m1 to m2.
        d.session("cold", None, cold_ts);
        d.msg(
            "cm1",
            "cold",
            json!({"role":"assistant","modelID":"m-old","time":{"created":cold_ts,"completed":cold_ts+1}}),
        );
        d.msg(
            "cm2",
            "cold",
            json!({"role":"assistant","modelID":"m-new","time":{"created":cold_ts+2,"completed":cold_ts+3}}),
        );
        d.part("cp1", "cm2", "cold", json!({"type":"text","text":"done"}));

        // Hot session with an open tool part on m-old, followed by a newer user prompt on m-switch.
        d.session("hot", None, hot_ts);
        d.msg("hm1", "hot", json!({"role":"assistant","modelID":"m-old","time":{"created":hot_ts}}));
        d.part(
            "hp1",
            "hm1",
            "hot",
            json!({"type":"tool","callID":"c1","tool":"bash","state":{"status":"running","input":{}}}),
        );

        let out1 = d.ad.read(&d.path, None).unwrap();
        let g1 = group(out1.batch);
        assert_eq!(g1["cold"].meta.model.as_deref(), Some("m-new"), "cold session > 7d still resolves latest model");
        assert_eq!(g1["hot"].meta.model.as_deref(), Some("m-old"));

        // Switch model on a new partless user message while hp1 updates to completed.
        d.msg(
            "hm2",
            "hot",
            json!({"role":"user","model":{"providerID":"p","modelID":"m-switch"},"time":{"created":hot_ts+10}}),
        );
        d.update_part(
            "hp1",
            json!({"type":"tool","callID":"c1","tool":"bash","state":{"status":"completed","input":{},"output":"ok"}}),
        );
        let out2 = d.ad.read(&d.path, Some(&out1.cursor)).unwrap();
        let g2 = group(out2.batch);
        assert_eq!(g2["hot"].meta.model.as_deref(), Some("m-switch"));
    }

    fn init_opencode_schema(path: &Path) -> Connection {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        let c = Connection::open(path).unwrap();
        c.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA busy_timeout=5000;
             CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, slug TEXT, directory TEXT, title TEXT,
               version TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);",
        )
        .unwrap();
        c
    }

    #[test]
    fn deveco_discovers_cli_and_studio_multi_dbs_and_maps_wal_sources() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cli_dir = root.join(".local/share/deveco");
        let mac_huawei = root.join("Library/Caches/Huawei");
        let win_huawei = root.join("AppData/Local/Huawei");

        let cli_default = cli_dir.join("deveco.db");
        let cli_daily = cli_dir.join("deveco-daily.db");
        let studio_61 = mac_huawei.join("DevEcoStudio6.1/deveco-code/v1/data/deveco-stable.db");
        let studio_26 = mac_huawei.join("DevEcoStudio26.0/deveco-code/v1/data/deveco-stable.db");
        let win_studio = win_huawei.join("DevEcoStudio26.1/deveco-code/v1/data/deveco-stable.db");
        let explicit = root.join("custom-location/my-deveco.db");

        for p in [&cli_default, &cli_daily, &studio_61, &studio_26, &win_studio, &explicit] {
            let _ = init_opencode_schema(p);
        }

        // Noise files that must never be discovered or matched.
        std::fs::write(cli_dir.join("auth.json"), "{}").unwrap();
        std::fs::write(cli_dir.join(".deveco.db"), "").unwrap();
        std::fs::write(cli_dir.join("other.db"), "").unwrap();
        std::fs::write(cli_dir.join("deveco.db-journal"), "").unwrap();
        let ide_cache_noise = mac_huawei.join("DevEcoStudio26.0/caches/deveco.db");
        std::fs::create_dir_all(ide_cache_noise.parent().unwrap()).unwrap();
        std::fs::write(&ide_cache_noise, "").unwrap();
        let other_ide_noise = mac_huawei.join("OtherApp/deveco-code/v1/data/deveco-stable.db");
        std::fs::create_dir_all(other_ide_noise.parent().unwrap()).unwrap();
        std::fs::write(&other_ide_noise, "").unwrap();

        let ad = DevEco {
            info: HarnessInfo { id: "deveco", name: "DevEco Code" },
            cli_dirs: vec![cli_dir.clone()],
            studio_roots: vec![mac_huawei.clone(), win_huawei.clone()],
            explicit_db: Some(explicit.clone()),
        };

        let mut expected_dbs = vec![
            cli_default.clone(),
            cli_daily.clone(),
            studio_61.clone(),
            studio_26.clone(),
            win_studio.clone(),
            explicit.clone(),
        ];
        expected_dbs.sort();
        assert_eq!(ad.discover(), expected_dbs);

        // roots() only watches concrete data directories, never the Huawei or DevEcoStudio* cache parents.
        let roots = ad.roots();
        assert!(!roots.contains(&mac_huawei));
        assert!(!roots.contains(&mac_huawei.join("DevEcoStudio26.0")));
        assert!(roots.contains(&cli_dir));
        assert!(roots.contains(&studio_26.parent().unwrap().to_path_buf()));
        assert!(roots.contains(&win_studio.parent().unwrap().to_path_buf()));
        assert!(roots.contains(&explicit.parent().unwrap().to_path_buf()));

        // source_for maps .db / -wal / -shm across CLI, Studio (including future versions), and explicit_db.
        assert_eq!(ad.source_for(&cli_dir.join("deveco.db-wal")), Some(cli_default.clone()));
        assert_eq!(ad.source_for(&cli_dir.join("deveco-daily.db-shm")), Some(cli_daily.clone()));
        assert_eq!(ad.source_for(&studio_26.with_file_name("deveco-stable.db-wal")), Some(studio_26.clone()));
        let future_studio = mac_huawei.join("DevEcoStudio27.0/deveco-code/v1/data/deveco-stable.db");
        assert_eq!(ad.source_for(&future_studio.with_file_name("deveco-stable.db-wal")), Some(future_studio));
        assert_eq!(ad.source_for(&explicit.with_file_name("my-deveco.db-wal")), Some(explicit));
        assert_eq!(ad.source_for(&cli_dir.join("deveco.db-journal")), None);
        assert_eq!(ad.source_for(&cli_dir.join("auth.json")), None);
        assert_eq!(ad.source_for(&ide_cache_noise), None);
        assert_eq!(ad.source_for(&other_ide_noise), None);
    }

    #[test]
    fn deveco_ignores_snip_and_debug_state_parts_without_unknowns() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("Library/Caches/Huawei/DevEcoStudio26.0/deveco-code/v1/data/deveco-stable.db");
        let w = init_opencode_schema(&db_path);
        let ad = DevEco {
            info: HarnessInfo { id: "deveco", name: "DevEco Code" },
            cli_dirs: vec![],
            studio_roots: vec![dir.path().join("Library/Caches/Huawei")],
            explicit_db: None,
        };
        let now = now_ms();
        w.execute(
            "INSERT INTO session VALUES (?1,'proj_git',NULL,'s','/work/harmony-app','Fix ArkTS build','0.3.1-stable',?2,?2)",
            params!["ses_deveco_1", now],
        )
        .unwrap();
        // Textless user rows carrying DevEco Code's `snip` and `debug-state` internal markers.
        w.execute(
            "INSERT INTO message VALUES ('msg_snip','ses_deveco_1',?1,?1,?2)",
            params![now, json!({"role":"user","time":{"created":now}}).to_string()],
        )
        .unwrap();
        w.execute(
            "INSERT INTO part VALUES ('prt_snip','msg_snip','ses_deveco_1',?1,?1,?2)",
            params![
                now,
                json!({"type":"snip","snippedCount":2,"replacedCount":1,"tokensFreed":4200,"snippedTurnIds":["m0"],"auto":true})
                    .to_string()
            ],
        )
        .unwrap();
        w.execute(
            "INSERT INTO message VALUES ('msg_dbg','ses_deveco_1',?1,?1,?2)",
            params![now + 1, json!({"role":"user","time":{"created":now + 1}}).to_string()],
        )
        .unwrap();
        w.execute(
            "INSERT INTO part VALUES ('prt_dbg','msg_dbg','ses_deveco_1',?1,?1,?2)",
            params![
                now + 1,
                json!({"type":"debug-state","state":"set","condition":"build fails","command":"/debug"}).to_string()
            ],
        )
        .unwrap();
        // Normal user -> assistant tool -> step-finish -> final reply turn.
        w.execute(
            "INSERT INTO message VALUES ('msg_u1','ses_deveco_1',?1,?1,?2)",
            params![
                now + 2,
                json!({"role":"user","model":{"providerID":"deveco","modelID":"glm-5.1"},"time":{"created":now + 2}})
                    .to_string()
            ],
        )
        .unwrap();
        w.execute(
            "INSERT INTO part VALUES ('prt_u1','msg_u1','ses_deveco_1',?1,?1,?2)",
            params![now + 2, json!({"type":"text","text":"Check ArkTS syntax"}).to_string()],
        )
        .unwrap();
        w.execute(
            "INSERT INTO message VALUES ('msg_a1','ses_deveco_1',?1,?1,?2)",
            params![now + 3, json!({"role":"assistant","modelID":"glm-5.1","time":{"created":now + 3}}).to_string()],
        )
        .unwrap();
        w.execute(
            "INSERT INTO part VALUES ('prt_r1','msg_a1','ses_deveco_1',?1,?1,?2)",
            params![
                now + 3,
                json!({"type":"reasoning","text":"Run arkts_check","time":{"start":now + 3,"end":now + 4}}).to_string()
            ],
        )
        .unwrap();
        w.execute(
            "INSERT INTO part VALUES ('prt_t1','msg_a1','ses_deveco_1',?1,?1,?2)",
            params![
                now + 4,
                json!({"type":"tool","callID":"call_arkts","tool":"arkts_check","state":{"status":"running","input":{"files":["entry/src/main/ets/Index.ets"]}}})
                    .to_string()
            ],
        )
        .unwrap();

        let first = ad.read(&db_path, None).unwrap();
        assert!(first.batch.unknown.is_empty(), "unexpected unknowns: {:?}", first.batch.unknown);
        assert_eq!(first.batch.bad_lines, 0);
        let g1 = group(first.batch);
        let s1 = &g1["ses_deveco_1"];
        assert_eq!(kinds(&s1.events), vec!["user_message", "reasoning", "tool_call"]);
        assert_eq!(s1.status(), Status::Work);
        assert_eq!(s1.meta.cwd.as_deref(), Some("/work/harmony-app"));
        assert_eq!(s1.meta.model.as_deref(), Some("glm-5.1"));
        assert_eq!(s1.meta.title.as_deref(), Some("Fix ArkTS build"));

        // Complete tool + step-finish + final answer in WAL (no checkpoint).
        w.execute(
            "UPDATE part SET data=?2, time_updated=?3 WHERE id='prt_t1'",
            params![
                "prt_t1",
                json!({"type":"tool","callID":"call_arkts","tool":"arkts_check","state":{"status":"completed","input":{"files":["entry/src/main/ets/Index.ets"]},"output":"0 errors","time":{"start":now + 4,"end":now + 5}}})
                    .to_string(),
                now + 5
            ],
        )
        .unwrap();
        w.execute(
            "INSERT INTO part VALUES ('prt_sf','msg_a1','ses_deveco_1',?1,?1,?2)",
            params![
                now + 5,
                json!({"type":"step-finish","reason":"stop","cost":0.004,"tokens":{"total":210,"input":100,"output":40,"reasoning":20,"cache":{"read":50,"write":0}}})
                    .to_string()
            ],
        )
        .unwrap();
        w.execute(
            "INSERT INTO part VALUES ('prt_txt','msg_a1','ses_deveco_1',?1,?1,?2)",
            params![
                now + 6,
                json!({"type":"text","text":"All ArkTS files passed.","time":{"start":now + 6,"end":now + 7}})
                    .to_string()
            ],
        )
        .unwrap();
        w.execute(
            "UPDATE message SET data=?1, time_updated=?2 WHERE id='msg_a1'",
            params![
                json!({"role":"assistant","modelID":"glm-5.1","finish":"stop","time":{"created":now + 3,"completed":now + 7}})
                    .to_string(),
                now + 7
            ],
        )
        .unwrap();
        assert!(ad.changed(&db_path, &first.cursor));

        let second = ad.read(&db_path, Some(&first.cursor)).unwrap();
        assert!(!second.summary);
        assert!(second.batch.unknown.is_empty(), "unexpected unknowns: {:?}", second.batch.unknown);
        let g2 = group(second.batch);
        let s2 = &g2["ses_deveco_1"];
        assert_eq!(kinds(&s2.events), vec!["tool_call", "tool_result", "usage", "assistant_message", "turn_end"]);
        assert_eq!(s2.status(), Status::Idle);
        assert!(matches!(&s2.events[2].body, Body::Usage(u)
            if (u.input, u.cache_read, u.output, u.reasoning) == (100, 50, 60, 20)
                && u.cost_usd == Some(0.004)
                && u.model.as_deref() == Some("glm-5.1")));

        let hist = ad.history(&db_path, "ses_deveco_1", &HistoryQuery { before: None, limit: 50 }).unwrap();
        assert_eq!(
            kinds(&hist),
            vec!["user_message", "reasoning", "tool_call", "tool_result", "usage", "assistant_message", "turn_end"]
        );
    }

    #[test]
    fn deveco_handles_empty_pre_migration_db_and_resets_on_recreate() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(".local/share/deveco/deveco.db");
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        // Brand-new 0-byte SQLite file created before Drizzle migrations run.
        std::fs::write(&db_path, b"").unwrap();
        let ad = DevEco {
            info: HarnessInfo { id: "deveco", name: "DevEco Code" },
            cli_dirs: vec![db_path.parent().unwrap().to_path_buf()],
            studio_roots: vec![],
            explicit_db: None,
        };

        let empty_out = ad.read(&db_path, None).unwrap();
        assert!(empty_out.summary);
        assert!(empty_out.batch.items.is_empty());
        assert!(ad.history(&db_path, "ses_none", &HistoryQuery { before: None, limit: 10 }).unwrap().is_empty());

        // Migrations complete and write the first turn into WAL.
        let w = init_opencode_schema(&db_path);
        let now = now_ms();
        w.execute("INSERT INTO session VALUES ('ses_1','p',NULL,'s','/w','First','0.3.1',?1,?1)", params![now])
            .unwrap();
        w.execute(
            "INSERT INTO message VALUES ('m1','ses_1',?1,?1,?2)",
            params![now, json!({"role":"user","time":{"created":now}}).to_string()],
        )
        .unwrap();
        w.execute(
            "INSERT INTO part VALUES ('p1','m1','ses_1',?1,?1,?2)",
            params![now, json!({"type":"text","text":"hello deveco"}).to_string()],
        )
        .unwrap();
        assert!(ad.changed(&db_path, &empty_out.cursor));

        let populated = ad.read(&db_path, Some(&empty_out.cursor)).unwrap();
        assert!(!populated.summary);
        let g = group(populated.batch);
        assert_eq!(kinds(&g["ses_1"].events), vec!["user_message"]);

        // Simulate a reinstall wiping the DB back to 0 parts -> triggers reset summary.
        w.execute("DELETE FROM part", []).unwrap();
        w.execute("DELETE FROM message", []).unwrap();
        let reset_out = ad.read(&db_path, Some(&populated.cursor)).unwrap();
        assert!(reset_out.reset && reset_out.summary);
    }

    #[test]
    fn deveco_process_matching_skips_acp_hdc_shim_and_utility_subcommands() {
        // Standalone CLI TUI & run invocations must match.
        for ok in [
            "deveco",
            "/opt/homebrew/bin/deveco",
            "node /usr/local/lib/node_modules/@deveco/deveco-code/bin/deveco",
            "node /usr/local/bin/deveco --session ses_123",
            "bun /opt/deveco/bin/deveco -s ses_123 --model glm-5.1",
            "deveco /Users/me/harmony-app",
            "deveco /Users/me/my-acp-app",
            "deveco run \"fix arkts errors\"",
            "deveco --continue --yolo",
            "\"C:\\Users\\me\\AppData\\Roaming\\npm\\deveco.exe\" --session ses_1",
            "\"C:\\Program Files\\Huawei\\deveco.cmd\" --auto",
        ] {
            assert!(is_deveco(ok), "expected match for: {ok}");
        }

        // DevEco Studio shared ACP backend, HDC shim, multi-session servers, and short utility commands must be skipped.
        for skip in [
            "/Users/me/Library/Caches/Huawei/DevEcoStudio26.0/@deveco/bin/deveco acp --hostname 127.0.0.1 --port 54321 --print-logs",
            "\"C:\\Program Files\\Huawei\\DevEco Studio\\deveco.exe\" acp --hostname 127.0.0.1 --port 54321",
            "deveco --print-logs acp --port 54321",
            "deveco --log-level DEBUG acp",
            "deveco --log-level=DEBUG acp",
            "node /opt/deveco/bin/deveco acp --port 4000",
            "deveco __hdc-shim -- list targets",
            "deveco serve --port 4096",
            "deveco web --port 4096",
            "deveco db path",
            "deveco models",
            "deveco session list",
            "deveco auth login",
            "deveco upgrade",
            "deveco --version",
            "deveco -h",
            "devecocli build --mode release",
            "vim /tmp/deveco",
            "node deveco_helper.js",
        ] {
            assert!(!is_deveco(skip), "expected skip for: {skip}");
        }
    }

    #[test]
    fn deveco_wal_concurrent_stress_across_cli_and_studio_dbs() {
        use std::collections::BTreeMap;
        use std::sync::atomic::{AtomicBool, Ordering};

        const TURNS_PER_DB: usize = 60;
        let dir = tempfile::tempdir().unwrap();
        let cli_db = dir.path().join(".local/share/deveco/deveco.db");
        let studio_db = dir.path().join("Library/Caches/Huawei/DevEcoStudio26.0/deveco-code/v1/data/deveco-stable.db");
        let _ = init_opencode_schema(&cli_db);
        let _ = init_opencode_schema(&studio_db);

        let ad = Arc::new(DevEco {
            info: HarnessInfo { id: "deveco", name: "DevEco Code" },
            cli_dirs: vec![cli_db.parent().unwrap().to_path_buf()],
            studio_roots: vec![dir.path().join("Library/Caches/Huawei")],
            explicit_db: None,
        });
        let done = Arc::new(AtomicBool::new(false));

        // Two concurrent WAL writers hammering CLI + Studio DBs with in-place tool updates & snip/debug-state rows.
        let writer = |path: PathBuf, sid: &'static str| {
            std::thread::spawn(move || {
                let w = Connection::open(&path).unwrap();
                w.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;").unwrap();
                let base_ts = now_ms();
                w.execute(
                    "INSERT INTO session VALUES (?1,'p',NULL,'s','/work/stress','Stress', '0.3.1',?2,?2)",
                    params![sid, base_ts],
                )
                .unwrap();
                for i in 0..TURNS_PER_DB {
                    let ts = base_ts + (i as i64) * 10;
                    let uid = format!("mu_{sid}_{i}");
                    let aid = format!("ma_{sid}_{i}");
                    let tid = format!("pt_{sid}_{i}");
                    w.execute(
                        "INSERT INTO message VALUES (?1,?2,?3,?3,?4)",
                        params![uid, sid, ts, json!({"role":"user","time":{"created":ts}}).to_string()],
                    )
                    .unwrap();
                    w.execute(
                        "INSERT INTO part VALUES (?1,?2,?3,?4,?4,?5)",
                        params![
                            format!("pu_{sid}_{i}"),
                            uid,
                            sid,
                            ts,
                            json!({"type":"text","text":format!("turn {i}")}).to_string()
                        ],
                    )
                    .unwrap();
                    if i % 10 == 0 {
                        w.execute(
                            "INSERT INTO part VALUES (?1,?2,?3,?4,?4,?5)",
                            params![
                                format!("psnip_{sid}_{i}"),
                                uid,
                                sid,
                                ts,
                                json!({"type":"snip","snippedCount":1,"replacedCount":0,"tokensFreed":100,"snippedTurnIds":[],"auto":true})
                                    .to_string()
                            ],
                        )
                        .unwrap();
                        w.execute(
                            "INSERT INTO part VALUES (?1,?2,?3,?4,?4,?5)",
                            params![
                                format!("pdbg_{sid}_{i}"),
                                uid,
                                sid,
                                ts,
                                json!({"type":"debug-state","state":"status","condition":""}).to_string()
                            ],
                        )
                        .unwrap();
                    }
                    w.execute(
                        "INSERT INTO message VALUES (?1,?2,?3,?3,?4)",
                        params![
                            aid,
                            sid,
                            ts + 1,
                            json!({"role":"assistant","modelID":"glm-5.1","time":{"created":ts + 1}}).to_string()
                        ],
                    )
                    .unwrap();
                    w.execute(
                        "INSERT INTO part VALUES (?1,?2,?3,?4,?4,?5)",
                        params![
                            tid,
                            aid,
                            sid,
                            ts + 1,
                            json!({"type":"tool","callID":format!("c_{i}"),"tool":"build_project","state":{"status":"running","input":{}}})
                                .to_string()
                        ],
                    )
                    .unwrap();
                    w.execute(
                        "UPDATE part SET data=?2, time_updated=?3 WHERE id=?1",
                        params![
                            tid,
                            json!({"type":"tool","callID":format!("c_{i}"),"tool":"build_project","state":{"status":"completed","input":{},"output":"ok","time":{"start":ts + 1,"end":ts + 2}}})
                                .to_string(),
                            ts + 2
                        ],
                    )
                    .unwrap();
                    w.execute(
                        "INSERT INTO part VALUES (?1,?2,?3,?4,?4,?5)",
                        params![
                            format!("pa_{sid}_{i}"),
                            aid,
                            sid,
                            ts + 3,
                            json!({"type":"text","text":format!("done {i}"),"time":{"start":ts + 3,"end":ts + 4}})
                                .to_string()
                        ],
                    )
                    .unwrap();
                    w.execute(
                        "UPDATE message SET data=?2, time_updated=?3 WHERE id=?1",
                        params![
                            aid,
                            json!({"role":"assistant","modelID":"glm-5.1","finish":"stop","time":{"created":ts + 1,"completed":ts + 4}})
                                .to_string(),
                            ts + 4
                        ],
                    )
                    .unwrap();
                    w.execute("UPDATE session SET time_updated=?2 WHERE id=?1", params![sid, ts + 4]).unwrap();
                }
            })
        };

        let w1 = writer(cli_db.clone(), "ses_cli");
        let w2 = writer(studio_db.clone(), "ses_studio");

        // Concurrent reader polling both DBs via incremental cursor until writers complete.
        let ad_r = Arc::clone(&ad);
        let done_r = Arc::clone(&done);
        let cli_r = cli_db.clone();
        let studio_r = studio_db.clone();
        let reader = std::thread::spawn(move || {
            let mut cursors: HashMap<PathBuf, Cursor> = HashMap::new();
            let mut events_by_key: BTreeMap<(String, String), Event> = BTreeMap::new();
            loop {
                for src in [&cli_r, &studio_r] {
                    let prev = cursors.get(src);
                    if prev.is_none_or(|c| ad_r.changed(src, c)) {
                        let out = ad_r.read(src, prev).unwrap();
                        assert!(out.batch.unknown.is_empty(), "unknowns: {:?}", out.batch.unknown);
                        assert_eq!(out.batch.bad_lines, 0);
                        for (sid, rec) in out.batch.items {
                            if let Record::Event(ev) = rec {
                                events_by_key.insert((sid, ev.id.clone()), ev);
                            }
                        }
                        cursors.insert(src.clone(), out.cursor);
                    }
                }
                if done_r.load(Ordering::Acquire) {
                    // One final draining pass after writers finish.
                    for src in [&cli_r, &studio_r] {
                        let prev = cursors.get(src);
                        let out = ad_r.read(src, prev).unwrap();
                        assert!(out.batch.unknown.is_empty(), "unknowns: {:?}", out.batch.unknown);
                        for (sid, rec) in out.batch.items {
                            if let Record::Event(ev) = rec {
                                events_by_key.insert((sid, ev.id.clone()), ev);
                            }
                        }
                        cursors.insert(src.clone(), out.cursor);
                    }
                    break;
                }
                std::thread::yield_now();
            }
            events_by_key
        });

        w1.join().unwrap();
        w2.join().unwrap();
        done.store(true, Ordering::Release);
        let streamed = reader.join().unwrap();

        // Each turn produces 5 normalized events: user_message, tool_call, tool_result, assistant_message, turn_end.
        for (src, sid) in [(&cli_db, "ses_cli"), (&studio_db, "ses_studio")] {
            let hist = ad.history(src, sid, &HistoryQuery { before: None, limit: 1000 }).unwrap();
            assert_eq!(hist.len(), TURNS_PER_DB * 5, "{sid} complete history count");
            assert!(matches!(hist.last().unwrap().body, Body::TurnEnd { reason: Some(ref r) } if r == "stop"));
            let streamed_count = streamed.keys().filter(|(s, _)| s == sid).count();
            assert_eq!(streamed_count, TURNS_PER_DB * 5, "{sid} streamed event count matches history");
        }
    }

    #[tokio::test]
    async fn deveco_engine_indexes_and_streams_wal_updates_from_both_cli_and_studio_dbs() {
        let dir = tempfile::tempdir().unwrap();
        let cli_db = dir.path().join(".local/share/deveco/deveco.db");
        let studio_db = dir.path().join("Library/Caches/Huawei/DevEcoStudio26.0/deveco-code/v1/data/deveco-stable.db");
        let w_cli = init_opencode_schema(&cli_db);
        let w_studio = init_opencode_schema(&studio_db);
        let now = now_ms();

        // Seed one finished CLI session and one in-flight DevEco Studio session.
        w_cli
            .execute(
                "INSERT INTO session VALUES ('ses_cli_1','p',NULL,'s','/work/cli','CLI task','0.3.1',?1,?1)",
                params![now],
            )
            .unwrap();
        w_cli
            .execute(
                "INSERT INTO message VALUES ('mc_u','ses_cli_1',?1,?1,?2)",
                params![now, json!({"role":"user","time":{"created":now}}).to_string()],
            )
            .unwrap();
        w_cli
            .execute(
                "INSERT INTO part VALUES ('pc_u','mc_u','ses_cli_1',?1,?1,?2)",
                params![now, json!({"type":"text","text":"build hap"}).to_string()],
            )
            .unwrap();
        w_cli
            .execute(
                "INSERT INTO message VALUES ('mc_a','ses_cli_1',?1,?1,?2)",
                params![
                    now + 1,
                    json!({"role":"assistant","modelID":"glm-5.1","finish":"stop","time":{"created":now + 1,"completed":now + 2}})
                        .to_string()
                ],
            )
            .unwrap();
        w_cli
            .execute(
                "INSERT INTO part VALUES ('pc_a','mc_a','ses_cli_1',?1,?1,?2)",
                params![now + 2, json!({"type":"text","text":"HAP built"}).to_string()],
            )
            .unwrap();

        w_studio
            .execute(
                "INSERT INTO session VALUES ('ses_ide_1','p',NULL,'s','/work/ide','IDE task','0.3.1-stable',?1,?1)",
                params![now],
            )
            .unwrap();
        w_studio
            .execute(
                "INSERT INTO message VALUES ('mi_u','ses_ide_1',?1,?1,?2)",
                params![now, json!({"role":"user","time":{"created":now}}).to_string()],
            )
            .unwrap();
        w_studio
            .execute(
                "INSERT INTO part VALUES ('pi_u','mi_u','ses_ide_1',?1,?1,?2)",
                params![now, json!({"type":"text","text":"fix arkts"}).to_string()],
            )
            .unwrap();
        w_studio
            .execute(
                "INSERT INTO message VALUES ('mi_a','ses_ide_1',?1,?1,?2)",
                params![
                    now + 1,
                    json!({"role":"assistant","modelID":"glm-5.1","time":{"created":now + 1}}).to_string()
                ],
            )
            .unwrap();
        w_studio
            .execute(
                "INSERT INTO part VALUES ('pi_t','mi_a','ses_ide_1',?1,?1,?2)",
                params![
                    now + 1,
                    json!({"type":"tool","callID":"c1","tool":"arkts_check","state":{"status":"running","input":{}}})
                        .to_string()
                ],
            )
            .unwrap();

        let ad = Arc::new(DevEco {
            info: HarnessInfo { id: "deveco", name: "DevEco Code" },
            cli_dirs: vec![cli_db.parent().unwrap().to_path_buf()],
            studio_roots: vec![dir.path().join("Library/Caches/Huawei")],
            explicit_db: None,
        });
        let engine = uniflo_core::Engine::new(vec![ad], uniflo_core::EngineOptions::default());
        let report = engine.index();
        assert_eq!(report.sessions, 2);
        assert_eq!(report.files, 2);

        let cli_s = engine.session("deveco:ses_cli_1").unwrap();
        assert_eq!(cli_s.status, Status::Idle);
        assert_eq!(cli_s.model.as_deref(), Some("glm-5.1"));
        let ide_s = engine.session("deveco:ses_ide_1").unwrap();
        assert_eq!(ide_s.status, Status::Work);

        // Subscribe to live stream, then complete the IDE session via WAL write + notify_path on `-wal`.
        let (_, mut rx, _) = engine.subscribe(None);
        w_studio
            .execute(
                "UPDATE part SET data=?1, time_updated=?2 WHERE id='pi_t'",
                params![
                    json!({"type":"tool","callID":"c1","tool":"arkts_check","state":{"status":"completed","input":{},"output":"ok","time":{"start":now + 1,"end":now + 3}}})
                        .to_string(),
                    now + 3
                ],
            )
            .unwrap();
        w_studio
            .execute(
                "INSERT INTO part VALUES ('pi_end','mi_a','ses_ide_1',?1,?1,?2)",
                params![now + 4, json!({"type":"text","text":"fixed"}).to_string()],
            )
            .unwrap();
        w_studio
            .execute(
                "UPDATE message SET data=?1, time_updated=?2 WHERE id='mi_a'",
                params![
                    json!({"role":"assistant","modelID":"glm-5.1","finish":"stop","time":{"created":now + 1,"completed":now + 4}})
                        .to_string(),
                    now + 4
                ],
            )
            .unwrap();
        w_studio.execute("UPDATE session SET time_updated=?1 WHERE id='ses_ide_1'", params![now + 4]).unwrap();

        let wal_path = studio_db.with_file_name("deveco-stable.db-wal");
        engine.clone().notify_path(wal_path).await;

        let mut saw_tool_res = false;
        let mut saw_turn_end = false;
        while let Ok(env) = rx.try_recv() {
            if let uniflo_schema::Envelope::Event { event, .. } = env.as_ref()
                && event.session == "deveco:ses_ide_1"
            {
                match event.body {
                    Body::ToolResult { .. } => saw_tool_res = true,
                    Body::TurnEnd { .. } => saw_turn_end = true,
                    _ => {}
                }
            }
        }
        assert!(saw_tool_res, "expected live ToolResult broadcast from Studio WAL update");
        assert!(saw_turn_end, "expected live TurnEnd broadcast from Studio WAL update");
        assert_eq!(engine.session("deveco:ses_ide_1").unwrap().status, Status::Idle);

        let stats = engine.stats();
        assert!(stats.unknown.is_empty(), "unexpected unknowns: {:?}", stats.unknown);
        assert_eq!(stats.bad_lines, 0);
        assert_eq!(stats.read_errors, 0);
    }
}
