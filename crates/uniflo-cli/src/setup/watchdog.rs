//! Managed single-file native watchdog extensions/plugins installed by `uniflo setup --message`.
//!
//! - `WatchdogKind::PiExt` (`pi`, `omp`, `prime`): TypeScript extension loaded on startup from
//!   `~/.{pi,omp,prime}/agent/extensions/uniflo-watchdog.ts`. Connects to Uniflo's SSE message bus
//!   and injects incoming messages directly into the live session via `pi.sendUserMessage()` (or
//!   `pi.sendMessage(..., { triggerTurn: true })`), zero PTY input and live-visible in the TUI.
//! - `WatchdogKind::OpenCodePlugin` (`opencode`, `kilo`, `mimocode`): ESM JS plugin loaded on
//!   startup from `~/.config/{opencode/plugins,kilo/plugin,mimocode/plugin}/uniflo-watchdog.js`.
//!   Tracks the active root session ID and injects incoming messages via `client.session.promptAsync()`.
//!
//! Every file carries [`MARKER_PREFIX`] on line 1 so `uniflo setup` never overwrites or deletes a
//! user-owned file of the same name.

use super::edit::Outcome;
use super::harness::WatchdogKind;

pub const MARKER_PREFIX: &str = "// uniflo-managed-watchdog:";

/// Whether `text` was written by Uniflo (line 1 starts with [`MARKER_PREFIX`]).
pub fn is_ours(text: &str) -> bool {
    text.lines().next().is_some_and(|l| l.starts_with(MARKER_PREFIX))
}

/// Compare existing file content against desired generated watchdog source.
pub fn file_set(existing: Option<&str>, want: &str) -> Outcome {
    match existing {
        Some(cur) if cur == want => Outcome::Unchanged,
        Some(cur) if !is_ours(cur) => Outcome::Occupied,
        Some(_) => Outcome::Write { text: want.to_owned(), created: Vec::new() },
        None => Outcome::Write { text: want.to_owned(), created: vec!["file".to_owned()] },
    }
}

/// Symmetric removal: delete only when the file is still managed by Uniflo.
pub fn file_remove(existing: Option<&str>) -> Outcome {
    match existing {
        None => Outcome::Unchanged,
        Some(cur) if !is_ours(cur) => Outcome::Occupied,
        Some(_) => Outcome::Write { text: String::new(), created: Vec::new() },
    }
}

/// Render the self-contained, zero-dependency native watchdog source for `harness`.
pub fn render(kind: WatchdogKind, harness: &str) -> String {
    match kind {
        WatchdogKind::PiExt => render_pi_ext(harness),
        WatchdogKind::OpenCodePlugin => render_opencode_plugin(harness),
    }
}

fn render_pi_ext(harness: &str) -> String {
    let wd_kind = format!("{harness}_ext");
    format!(
        r#"{MARKER_PREFIX} pi_ext harness={harness} (do not edit; removed by uniflo setup --uninstall)
import http from "node:http";
import path from "node:path";

const HARNESS = {harness:?};
const WATCHDOG_KIND = {wd_kind:?};
const BASE_URL = (process.env.UNIFLO_URL || "http://127.0.0.1:7311").replace(/\/+$/, "");
const TOKEN = process.env.UNIFLO_TOKEN || "";

function authHeaders(extra = {{}}) {{
  const h = {{ ...extra }};
  if (TOKEN) h["Authorization"] = `Bearer ${{TOKEN}}`;
  return h;
}}

function formatIncoming(msg) {{
  if (msg.from === "web-demo") return String(msg.text || "");
  const body = String(msg.text || "").replace(/\r\n/g, "\n");
  return `[Uniflo 跨会话消息 id=${{msg.id}} from=${{msg.from}}] ${{body}} （请直接简洁回复正文，Uniflo 会自动转回给对方）`;
}}

function sessionIdFromCtx(ctx) {{
  const sm = ctx?.sessionManager;
  const direct = typeof sm?.getSessionId === "function" ? sm.getSessionId() : "";
  if (typeof direct === "string" && direct.trim()) return direct.trim();
  const file = typeof sm?.getSessionFile === "function" ? sm.getSessionFile() : "";
  if (typeof file === "string" && file.trim()) {{
    const stem = path.basename(file, path.extname(file));
    const idx = stem.indexOf("_");
    if (idx > 0 && idx + 1 < stem.length) return stem.slice(idx + 1);
    if (stem) return stem;
  }}
  return "";
}}

function httpRequestJson(method, reqPath, body) {{
  return new Promise((resolve) => {{
    let url;
    try {{
      url = new URL(reqPath, BASE_URL);
    }} catch {{
      resolve(null);
      return;
    }}
    const payload = body === undefined ? null : Buffer.from(JSON.stringify(body), "utf8");
    const headers = authHeaders(
      payload
        ? {{ "Content-Type": "application/json", "Content-Length": String(payload.length), "X-Uniflo-Write": "1" }}
        : {{}},
    );
    const req = http.request(
      {{
        hostname: url.hostname,
        port: url.port || 80,
        path: url.pathname + url.search,
        method,
        headers,
        timeout: 2000,
      }},
      (res) => {{
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () => {{
          if (res.statusCode !== 200) {{
            resolve(null);
            return;
          }}
          try {{
            resolve(JSON.parse(Buffer.concat(chunks).toString("utf8")));
          }} catch {{
            resolve(null);
          }}
        }});
      }},
    );
    req.on("socket", (sock) => sock.unref?.());
    req.on("error", () => resolve(null));
    req.on("timeout", () => {{
      req.destroy();
      resolve(null);
    }});
    if (payload) req.write(payload);
    req.end();
  }});
}}

export default function (pi) {{
  let activeKey = "";
  let activeCtx = null;
  let activeReq = null;
  let reconnectTimer = null;
  let stopped = false;
  const seenIds = new Set();

  function remember(id) {{
    if (!id || seenIds.has(id)) return false;
    if (seenIds.size > 512) seenIds.clear();
    seenIds.add(id);
    return true;
  }}

  function closeStream() {{
    if (reconnectTimer) {{
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }}
    if (activeReq) {{
      const r = activeReq;
      activeReq = null;
      try {{
        r.destroy();
      }} catch {{}}
    }}
  }}

  async function deliver(msg) {{
    if (!msg || !msg.id || !msg.text) return;
    if (activeKey && msg.from === activeKey) return;
    if (!remember(msg.id)) return;

    void httpRequestJson("POST", "/v1/messages/ack", {{ ids: [msg.id], state: "delivered" }});
    const text = formatIncoming(msg);
    try {{
      activeCtx?.ui?.notify?.(`Uniflo 收到来自 ${{msg.from}} 的消息`, "info");
    }} catch {{}}
    try {{
      const busy = typeof activeCtx?.isIdle === "function" ? !activeCtx.isIdle() : false;
      if (typeof pi.sendUserMessage === "function") {{
        if (busy) {{
          await pi.sendUserMessage(text, {{ deliverAs: "followUp" }});
        }} else {{
          try {{
            await pi.sendUserMessage(text);
          }} catch {{
            await pi.sendUserMessage(text, {{ deliverAs: "followUp" }});
          }}
        }}
      }} else if (typeof pi.sendMessage === "function") {{
        await pi.sendMessage(
          {{ customType: "uniflo-message", content: text, display: true, details: {{ id: msg.id, from: msg.from }} }},
          busy ? {{ triggerTurn: true, deliverAs: "followUp" }} : {{ triggerTurn: true }},
        );
      }}
    }} catch {{}}
  }}

  async function drainUndelivered(key) {{
    const inbox = await httpRequestJson(
      "GET",
      `/v1/messages?to=${{encodeURIComponent(key)}}&undelivered=true&limit=20`,
    );
    if (!Array.isArray(inbox?.messages)) return;
    for (const m of inbox.messages) {{
      await deliver(m);
    }}
  }}

  function scheduleReconnect(key) {{
    if (stopped || key !== activeKey) return;
    if (reconnectTimer) clearTimeout(reconnectTimer);
    reconnectTimer = setTimeout(() => {{
      reconnectTimer = null;
      if (!stopped && key === activeKey) connect(key);
    }}, 2500);
    reconnectTimer.unref?.();
  }}

  function connect(key) {{
    closeStream();
    if (stopped || !key) return;
    let url;
    try {{
      const cwd = typeof activeCtx?.cwd === "string" && activeCtx.cwd ? activeCtx.cwd : process.cwd();
      const cwdParam = cwd ? `&cwd=${{encodeURIComponent(cwd)}}` : "";
      url = new URL(
        `/v1/messages/stream?to=${{encodeURIComponent(key)}}&watchdog=${{encodeURIComponent(WATCHDOG_KIND)}}${{cwdParam}}`,
        BASE_URL,
      );
    }} catch {{
      return;
    }}
    let superseded = false;
    const req = http.request(
      {{
        hostname: url.hostname,
        port: url.port || 80,
        path: url.pathname + url.search,
        method: "GET",
        headers: authHeaders({{ Accept: "text/event-stream", Connection: "close" }}),
      }},
      (res) => {{
        if (res.statusCode !== 200) {{
          res.resume();
          scheduleReconnect(key);
          return;
        }}
        res.setEncoding("utf8");
        let buf = "";
        let curEvent = "";
        res.on("data", (chunk) => {{
          buf += chunk;
          let nl;
          while ((nl = buf.indexOf("\n")) !== -1) {{
            const line = buf.slice(0, nl).replace(/\r$/, "");
            buf = buf.slice(nl + 1);
            if (!line) {{
              curEvent = "";
              continue;
            }}
            if (line.startsWith("event:")) {{
              curEvent = line.slice(6).trim();
              if (curEvent === "superseded") {{
                superseded = true;
                req.destroy();
                return;
              }}
            }} else if (line.startsWith("data:")) {{
              if (curEvent === "ready") {{
                void drainUndelivered(key);
                continue;
              }}
              if (curEvent === "superseded") {{
                superseded = true;
                req.destroy();
                return;
              }}
              try {{
                const msg = JSON.parse(line.slice(5).trim());
                if (msg && msg.id && msg.text) void deliver(msg);
              }} catch {{}}
            }}
          }}
        }});
        res.on("end", () => {{
          if (activeReq === req) activeReq = null;
          if (!superseded) scheduleReconnect(key);
        }});
        res.on("error", () => {{
          if (activeReq === req) activeReq = null;
          if (!superseded) scheduleReconnect(key);
        }});
      }},
    );
    activeReq = req;
    req.on("socket", (sock) => sock.unref?.());
    req.on("error", () => {{
      if (activeReq === req) activeReq = null;
      if (!superseded) scheduleReconnect(key);
    }});
    req.end();
  }}

  function bind(ctx) {{
    if (stopped) return;
    if (ctx?.hasUI === false || ctx?.mode === "print" || ctx?.mode === "json") return;
    activeCtx = ctx;
    const sid = sessionIdFromCtx(ctx);
    if (!sid) return;
    const key = sid.includes(":") ? sid : `${{HARNESS}}:${{sid}}`;
    if (key === activeKey && activeReq) return;
    activeKey = key;
    connect(key);
  }}

  pi.on("session_start", (_event, ctx) => bind(ctx));
  pi.on("session_switch", (_event, ctx) => bind(ctx));
  pi.on("session_branch", (_event, ctx) => bind(ctx));
  pi.on("session_shutdown", () => {{
    stopped = true;
    activeKey = "";
    closeStream();
  }});
}}
"#
    )
}

fn render_opencode_plugin(harness: &str) -> String {
    let wd_kind = format!("{harness}_plugin");
    format!(
        r#"{MARKER_PREFIX} opencode_plugin harness={harness} (do not edit; removed by uniflo setup --uninstall)
import http from "node:http";

const HARNESS = {harness:?};
const WATCHDOG_KIND = {wd_kind:?};
const BASE_URL = (process.env.UNIFLO_URL || "http://127.0.0.1:7311").replace(/\/+$/, "");
const TOKEN = process.env.UNIFLO_TOKEN || "";

function authHeaders(extra = {{}}) {{
  const h = {{ ...extra }};
  if (TOKEN) h["Authorization"] = `Bearer ${{TOKEN}}`;
  return h;
}}

function formatIncoming(msg) {{
  if (msg.from === "web-demo") return String(msg.text || "");
  const body = String(msg.text || "").replace(/\r\n/g, "\n");
  return `[Uniflo 跨会话消息 id=${{msg.id}} from=${{msg.from}}] ${{body}} （请直接简洁回复正文，Uniflo 会自动转回给对方）`;
}}

function httpRequestJson(method, reqPath, body) {{
  return new Promise((resolve) => {{
    let url;
    try {{
      url = new URL(reqPath, BASE_URL);
    }} catch {{
      resolve(null);
      return;
    }}
    const payload = body === undefined ? null : Buffer.from(JSON.stringify(body), "utf8");
    const headers = authHeaders(
      payload
        ? {{ "Content-Type": "application/json", "Content-Length": String(payload.length), "X-Uniflo-Write": "1" }}
        : {{}},
    );
    const req = http.request(
      {{
        hostname: url.hostname,
        port: url.port || 80,
        path: url.pathname + url.search,
        method,
        headers,
        timeout: 2000,
      }},
      (res) => {{
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () => {{
          if (res.statusCode !== 200) {{
            resolve(null);
            return;
          }}
          try {{
            resolve(JSON.parse(Buffer.concat(chunks).toString("utf8")));
          }} catch {{
            resolve(null);
          }}
        }});
      }},
    );
    req.on("socket", (sock) => sock.unref?.());
    req.on("error", () => resolve(null));
    req.on("timeout", () => {{
      req.destroy();
      resolve(null);
    }});
    if (payload) req.write(payload);
    req.end();
  }});
}}

function isHeadlessCommand() {{
  const args = process.argv.slice(2);
  return args.some(
    (a) =>
      a === "run" ||
      a === "export" ||
      a === "import" ||
      a === "acp" ||
      a === "models" ||
      a === "stats" ||
      a === "debug" ||
      a === "db" ||
      a === "mcp" ||
      a === "session",
  );
}}

export const UnifloWatchdogPlugin = async ({{ client, directory }}) => {{
  if (!client?.session || isHeadlessCommand()) {{
    return {{}};
  }}

  const childSessions = new Set();
  const seenIds = new Set();
  let activeSessionId = "";
  let activeKey = "";
  let activeReq = null;
  let reconnectTimer = null;
  let stopped = false;

  function remember(id) {{
    if (!id || seenIds.has(id)) return false;
    if (seenIds.size > 512) seenIds.clear();
    seenIds.add(id);
    return true;
  }}

  function closeStream() {{
    if (reconnectTimer) {{
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }}
    if (activeReq) {{
      const r = activeReq;
      activeReq = null;
      try {{
        r.destroy();
      }} catch {{}}
    }}
  }}

  async function sendPromptToSession(sessionID, text) {{
    const parts = [{{ type: "text", text }}];
    const fn = client.session?.promptAsync || client.session?.prompt;
    if (typeof fn !== "function") return;
    if (fn.length >= 2) {{
      await fn.call(client.session, {{ sessionID, directory, parts }});
    }} else {{
      await fn.call(client.session, {{
        path: {{ id: sessionID }},
        query: directory ? {{ directory }} : undefined,
        body: {{ parts }},
      }});
    }}
  }}

  async function showToast(from) {{
    const toast = client.tui?.showToast;
    if (typeof toast !== "function") return;
    try {{
      if (toast.length >= 2) {{
        await toast.call(client.tui, {{ title: "Uniflo", message: `收到来自 ${{from}} 的消息`, variant: "info" }});
      }} else {{
        await toast.call(client.tui, {{ body: {{ title: "Uniflo", message: `收到来自 ${{from}} 的消息`, variant: "info" }} }});
      }}
    }} catch {{}}
  }}

  async function deliver(msg) {{
    if (!msg || !msg.id || !msg.text || !activeSessionId) return;
    if (activeKey && msg.from === activeKey) return;
    if (!remember(msg.id)) return;

    void httpRequestJson("POST", "/v1/messages/ack", {{ ids: [msg.id], state: "delivered" }});
    void showToast(msg.from);
    try {{
      await sendPromptToSession(activeSessionId, formatIncoming(msg));
    }} catch {{}}
  }}

  async function drainUndelivered(key) {{
    const inbox = await httpRequestJson(
      "GET",
      `/v1/messages?to=${{encodeURIComponent(key)}}&undelivered=true&limit=20`,
    );
    if (!Array.isArray(inbox?.messages)) return;
    for (const m of inbox.messages) {{
      await deliver(m);
    }}
  }}

  function scheduleReconnect(key) {{
    if (stopped || key !== activeKey) return;
    if (reconnectTimer) clearTimeout(reconnectTimer);
    reconnectTimer = setTimeout(() => {{
      reconnectTimer = null;
      if (!stopped && key === activeKey) connect(key);
    }}, 2500);
    reconnectTimer.unref?.();
  }}

  function connect(key) {{
    closeStream();
    if (stopped || !key) return;
    let url;
    try {{
      const cwd = typeof directory === "string" && directory ? directory : process.cwd();
      const cwdParam = cwd ? `&cwd=${{encodeURIComponent(cwd)}}` : "";
      url = new URL(
        `/v1/messages/stream?to=${{encodeURIComponent(key)}}&watchdog=${{encodeURIComponent(WATCHDOG_KIND)}}${{cwdParam}}`,
        BASE_URL,
      );
    }} catch {{
      return;
    }}
    let superseded = false;
    const req = http.request(
      {{
        hostname: url.hostname,
        port: url.port || 80,
        path: url.pathname + url.search,
        method: "GET",
        headers: authHeaders({{ Accept: "text/event-stream", Connection: "close" }}),
      }},
      (res) => {{
        if (res.statusCode !== 200) {{
          res.resume();
          scheduleReconnect(key);
          return;
        }}
        res.setEncoding("utf8");
        let buf = "";
        let curEvent = "";
        res.on("data", (chunk) => {{
          buf += chunk;
          let nl;
          while ((nl = buf.indexOf("\n")) !== -1) {{
            const line = buf.slice(0, nl).replace(/\r$/, "");
            buf = buf.slice(nl + 1);
            if (!line) {{
              curEvent = "";
              continue;
            }}
            if (line.startsWith("event:")) {{
              curEvent = line.slice(6).trim();
              if (curEvent === "superseded") {{
                superseded = true;
                req.destroy();
                return;
              }}
            }} else if (line.startsWith("data:")) {{
              if (curEvent === "ready") {{
                void drainUndelivered(key);
                continue;
              }}
              if (curEvent === "superseded") {{
                superseded = true;
                req.destroy();
                return;
              }}
              try {{
                const msg = JSON.parse(line.slice(5).trim());
                if (msg && msg.id && msg.text) void deliver(msg);
              }} catch {{}}
            }}
          }}
        }});
        res.on("end", () => {{
          if (activeReq === req) activeReq = null;
          if (!superseded) scheduleReconnect(key);
        }});
        res.on("error", () => {{
          if (activeReq === req) activeReq = null;
          if (!superseded) scheduleReconnect(key);
        }});
      }},
    );
    activeReq = req;
    req.on("socket", (sock) => sock.unref?.());
    req.on("error", () => {{
      if (activeReq === req) activeReq = null;
      if (!superseded) scheduleReconnect(key);
    }});
    req.end();
  }}

  function bindSession(sessionID) {{
    if (stopped || typeof sessionID !== "string" || !sessionID.trim()) return;
    if (childSessions.has(sessionID)) return;
    const sid = sessionID.trim();
    const key = `${{HARNESS}}:${{sid}}`;
    if (key === activeKey && activeReq) return;
    activeSessionId = sid;
    activeKey = key;
    connect(key);
  }}

  process.once("exit", () => {{
    stopped = true;
    closeStream();
  }});

  return {{
    "chat.message": async ({{ sessionID }}) => {{
      bindSession(sessionID);
    }},
    event: async ({{ event }}) => {{
      const type = event?.type;
      const props = event?.properties ?? {{}};
      const info = props.info;
      if (info?.id && info.parentID) {{
        childSessions.add(info.id);
        return;
      }}
      const sid = typeof props.sessionID === "string" && props.sessionID ? props.sessionID : info?.id;
      if (!sid || childSessions.has(sid)) return;
      if (
        type === "session.created" ||
        type === "session.updated" ||
        type === "session.status" ||
        type === "session.idle"
      ) {{
        bindSession(sid);
      }}
    }},
  }};
}};
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_managed_watchdogs_and_respects_ownership() {
        let pi_src = render(WatchdogKind::PiExt, "omp");
        assert!(is_ours(&pi_src));
        assert!(pi_src.contains("const HARNESS = \"omp\""));
        assert!(pi_src.contains("const WATCHDOG_KIND = \"omp_ext\""));
        assert!(pi_src.contains("sendUserMessage"));

        let oc_src = render(WatchdogKind::OpenCodePlugin, "opencode");
        assert!(is_ours(&oc_src));
        assert!(oc_src.contains("export const UnifloWatchdogPlugin"));
        assert!(oc_src.contains("const WATCHDOG_KIND = \"opencode_plugin\""));
        assert!(oc_src.contains("promptAsync"));

        assert_eq!(file_set(Some(&pi_src), &pi_src), Outcome::Unchanged);
        assert_eq!(file_set(Some("// user custom file\n"), &pi_src), Outcome::Occupied);
        assert_eq!(file_remove(Some("// user custom file\n")), Outcome::Occupied);
        assert!(matches!(file_remove(Some(&pi_src)), Outcome::Write { text, .. } if text.is_empty()));
    }
}
