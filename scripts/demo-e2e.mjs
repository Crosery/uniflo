#!/usr/bin/env bun
// End-to-end check of the web demo (examples/web/index.html) in headless Chrome against
// throwaway daemons fed with synthetic sessions (every harness, 60 days of usage). Never touches
// real harness data: UNIFLO_HOME points at temp dirs, cleanup moves files into a temp
// UNIFLO_TRASH_DIR, the index cache is disabled, notifications and open-terminal are stubbed.
//
//   cargo build --release && CHROME=<chrome-headless-shell> bun scripts/demo-e2e.mjs
//
// Env: UNIFLO_BIN, CHROME, E2E_SHOTS (default target/demo-e2e; visual matrix in visual/), E2E_ONLY.

import { appendFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawn } from "node:child_process";
import { writeAllHarnesses } from "./e2e-fixtures.mjs";
const ROOT = new URL("..", import.meta.url).pathname;
const BIN = process.env.UNIFLO_BIN || join(ROOT, "target/release/uniflo");
const HEADLESS_SHELL = join(process.env.HOME || "", ".local/bin/chrome-headless-shell");
const CHROME = process.env.CHROME || (existsSync(HEADLESS_SHELL) ? HEADLESS_SHELL : "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome");
const SHOTS = process.env.E2E_SHOTS || join(ROOT, "target/demo-e2e");
const PORT = 20000 + Math.floor(Math.random() * 20000);
const CDP_PORT = PORT + 1;
const STATIC_PORT = PORT + 2;
const RO_PORT = PORT + 3;
const NOFTS_PORT = PORT + 4;
const TOKEN = "e2e-not-a-secret";
const LATENCY_BUDGET_MS = 300;

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const iso = (ms) => new Date(ms).toISOString();
const line = (v) => JSON.stringify(v) + "\n";
const enc = encodeURIComponent;
const results = [];
let failed = false;
function report(name, ok, detail = "") {
  results.push({ name, ok, detail });
  if (!ok) failed = true;
  console.log(`${ok ? "✓" : "✗"} ${name}${detail ? " · " + detail : ""}`);
}

// ---------------------------------------------------------------- synthetic data
const home = mkdtempSync(join(tmpdir(), "uniflo-e2e-home-"));
const roHome = mkdtempSync(join(tmpdir(), "uniflo-e2e-ro-"));
const trash = mkdtempSync(join(tmpdir(), "uniflo-e2e-trash-"));
const claudeFile = join(home, ".claude/projects/-w-demo/sess-1.jsonl");
const ompFile = join(home, ".omp/agent/sessions/-w-demo/2026-10-02T12-00-00-000Z_omp1.jsonl");
mkdirSync(join(home, ".claude/projects/-w-demo"), { recursive: true });
mkdirSync(join(home, ".omp/agent/sessions/-w-demo"), { recursive: true });

const t0 = Date.now() - 2 * 3600_000;
const cu = (uuid, ts, content, cwd = "/w/demo") =>
  line({ type: "user", uuid, timestamp: iso(ts), cwd, origin: { kind: "human" }, message: { role: "user", content } });
const ca = (uuid, ts, content, stop, model = "demo-model", usage) =>
  line({ type: "assistant", uuid, timestamp: iso(ts), message: { id: "m-" + uuid, model, content, stop_reason: stop, ...(usage ? { usage } : {}) } });
const cuse = (u) => ({ input_tokens: u[0], output_tokens: u[1], cache_read_input_tokens: u[2], cache_creation_input_tokens: u[3] });
let claude = "";
for (let i = 0; i < 80; i++) {
  claude += cu(`u${i}`, t0 + i * 60_000, `synthetic question ${i}`);
  claude += ca(`a${i}`, t0 + i * 60_000 + 5_000, [{ type: "text", text: `synthetic answer ${i}\n\n\`\`\`rust\nfn main() {}\n\`\`\`` }], "end_turn");
}
// One rich recent turn: reasoning, several tool kinds, Markdown answer, usage.
const tr = Date.now() - 3 * 60_000;
const usage = { input_tokens: 18234, output_tokens: 912, cache_read_input_tokens: 15400, cache_creation_input_tokens: 1200 };
claude += cu("rich-u", tr, "给网关加一个 /demo 路由，直接返回内置的网页演示，并补测试。");
claude += ca("rich-t", tr + 2_000, [{ type: "thinking", thinking: "先看路由表在哪里注册，再决定用 include_str! 内嵌页面，避免运行时读文件。" }], "tool_use");
claude += ca("rich-r", tr + 3_000, [{ type: "tool_use", id: "toolu_read", name: "Read", input: { file_path: "/w/demo/crates/gateway/src/lib.rs" } }], "tool_use");
claude += cu("rich-rr", tr + 3_400, [{ type: "tool_result", tool_use_id: "toolu_read", content: "pub fn router(engine: Arc<Engine>) -> Router {\n    Router::new()\n        .route(\"/v1/health\", get(health))\n}" }]);
claude += ca("rich-e", tr + 6_000, [{ type: "tool_use", id: "toolu_edit", name: "Edit", input: { file_path: "/w/demo/crates/gateway/src/lib.rs", old_string: ".route(\"/v1/health\"", new_string: ".route(\"/demo\", get(demo))\n        .route(\"/v1/health\"" } }], "tool_use");
claude += cu("rich-er", tr + 6_300, [{ type: "tool_result", tool_use_id: "toolu_edit", content: "The file has been updated." }]);
claude += ca("rich-b", tr + 8_000, [{ type: "tool_use", id: "toolu_bash", name: "Bash", input: { command: "cargo test -p gateway", description: "Run gateway tests" } }], "tool_use");
claude += cu("rich-br", tr + 19_500, [{ type: "tool_result", tool_use_id: "toolu_bash", content: "running 6 tests\ntest demo_page_is_served ... ok\ntest result: ok. 6 passed; 0 failed" }]);
claude += line({ type: "assistant", uuid: "rich-a", timestamp: iso(tr + 21_000), message: { id: "m-rich-a", model: "claude-sonnet-4-5", usage, stop_reason: "end_turn", content: [{ type: "text", text:
  "已加上 `/demo` 路由，页面用 `include_str!` 编译进二进制。\n\n### 改动\n\n- `router()` 注册 **GET /demo**，返回 `text/html`\n- 新增测试 `demo_page_is_served`，校验页面引用了全部 `/v1/*` 接口\n\n```rust\nasync fn demo() -> Html<&'static str> {\n    Html(include_str!(\"../../../examples/web/index.html\"))\n}\n```\n\n| 检查 | 结果 |\n|---|---|\n| cargo test | 6 passed |\n| clippy | 0 warnings |\n\n> 打开 http://127.0.0.1:7311/demo 即可查看。" }] } });
claude += line({ type: "ai-title", aiTitle: "网关新增 /demo 演示页" });
writeFileSync(claudeFile, claude);

// A tool result is the first event of the latest page; its call is on the previous page.
let boundary = ca("boundary-call", t0, [{ type: "tool_use", id: "boundary-tool", name: "Read", input: { file_path: "/w/demo/a" } }], "tool_use")
  + cu("boundary-result", t0 + 1_000, [{ type: "tool_result", tool_use_id: "boundary-tool", content: "synthetic result" }]);
for (let i = 0; i < 49; i++) {
  boundary += cu(`boundary-u${i}`, t0 + 2_000 + i * 2_000, `boundary question ${i}`);
  boundary += ca(`boundary-a${i}`, t0 + 3_000 + i * 2_000, [{ type: "text", text: `boundary answer ${i}` }], "end_turn");
}
boundary += cu("boundary-tail-1", t0 + 101_000, "boundary tail 1") + cu("boundary-tail-2", t0 + 102_000, "boundary tail 2");
writeFileSync(join(home, ".claude/projects/-w-demo/boundary.jsonl"), boundary);

let topLong = "";
for (let i = 0; i < 500; i++) {
  topLong += cu(`top-u${i}`, t0 + i * 2_000, `top question ${i}`);
  topLong += ca(`top-a${i}`, t0 + i * 2_000 + 1_000, [{ type: "text", text: `top answer ${i}` }], "end_turn");
}
writeFileSync(join(home, ".claude/projects/-w-demo/top-long.jsonl"), topLong);

// A sub-agent of the Claude session.
mkdirSync(join(home, ".claude/projects/-w-demo/sess-1/subagents"), { recursive: true });
writeFileSync(
  join(home, ".claude/projects/-w-demo/sess-1/subagents/agent-sub1.jsonl"),
  line({ type: "user", uuid: "s1", isSidechain: true, timestamp: iso(tr + 9_000), cwd: "/w/demo", message: { role: "user", content: "Review the gateway diff" } }) +
    line({ type: "assistant", uuid: "s2", isSidechain: true, timestamp: iso(tr + 15_000), message: { id: "m-s2", model: "demo-model", content: [{ type: "text", text: "Diff looks good." }], stop_reason: "end_turn" } }),
);
writeFileSync(
  join(home, ".claude/projects/-w-demo/sess-1/subagents/agent-sub2.jsonl"),
  line({ type: "user", uuid: "t1", isSidechain: true, timestamp: iso(tr + 10_000), cwd: "/w/demo", message: { role: "user", content: "Write a test for the /demo route" } }) +
    line({ type: "assistant", uuid: "t2", isSidechain: true, timestamp: iso(tr + 13_000), message: { id: "m-t2", model: "demo-model", content: [{ type: "text", text: "Added demo_page_is_served." }], stop_reason: "end_turn" } }),
);

// Trajectory: two turns, a failed call, a running call, two sub-agents tied to their Task calls by
// the meta.json sidecar (toolUseId).
const TRAJ_DIR = join(home, ".claude/projects/-w-traj");
mkdirSync(join(TRAJ_DIR, "traj-1/subagents"), { recursive: true });
const tt = Date.now() - 50 * 60_000;
const cr = (uuid, ts, id, content, isError = false) => cu(uuid, ts, [{ type: "tool_result", tool_use_id: id, content, ...(isError ? { is_error: true } : {}) }], "/w/traj");
let traj = cu("tj-u1", tt, "把每步用量改成链路视图，并核对费用拆分", "/w/traj");
traj += ca("tj-a1", tt + 4_000, [{ type: "thinking", thinking: "先读现有的每步用量表。" }, { type: "text", text: "先看现在的用量表怎么画。" },
  { type: "tool_use", id: "toolu_tj_bash", name: "Bash", input: { command: "rg -n steps-panel examples/web", description: "Find the steps panel" } }], "tool_use", "claude-sonnet-4-5", cuse([12, 420, 18000, 2400]));
traj += cr("tj-r1", tt + 5_200, "toolu_tj_bash", "examples/web/index.html:1121: <div class=\"steps\" id=\"steps-panel\" hidden></div>");
traj += ca("tj-a2", tt + 9_000, [{ type: "tool_use", id: "toolu_tj_task1", name: "Task", input: { description: "审查链路接口", prompt: "Review the trajectory route", subagent_type: "general-purpose" } }], "tool_use", "claude-sonnet-4-5", cuse([8, 260, 20400, 900]));
traj += cr("tj-r2", tt + 40_000, "toolu_tj_task1", "Agent stopped: interrupted", true);
traj += ca("tj-a3", tt + 44_000, [{ type: "tool_use", id: "toolu_tj_fail", name: "Bash", input: { command: "cargo test -p gateway trajectory" } },
  { type: "tool_use", id: "toolu_tj_task2", name: "Task", input: { description: "补链路测试", prompt: "Write the trajectory test" } }], "tool_use", "claude-sonnet-4-5", cuse([6, 310, 21300, 1100]));
traj += cr("tj-r3", tt + 47_000, "toolu_tj_fail", "error: test failed, to rerun pass `-p gateway --test trajectory`", true);
traj += cr("tj-r4", tt + 70_000, "toolu_tj_task2", "Added trajectory_links_children.");
traj += ca("tj-a4", tt + 75_000, [{ type: "text", text: "链路视图已就绪，失败的测试已修。" }], "end_turn", "claude-sonnet-4-5", cuse([5, 180, 22600, 600]));
traj += cu("tj-u2", tt + 300_000, "再跑一遍全部测试", "/w/traj");
traj += ca("tj-a5", tt + 304_000, [{ type: "tool_use", id: "toolu_tj_run", name: "Bash", input: { command: "scripts/verify.sh" } }], "tool_use", "claude-sonnet-4-5", cuse([4, 90, 23800, 300]));
traj += line({ type: "ai-title", aiTitle: "链路视图与费用拆分" });
writeFileSync(join(TRAJ_DIR, "traj-1.jsonl"), traj);
const trajSub = (id, toolUseId, ts, title, steps) => {
  const side = (v) => line({ ...v, isSidechain: true });
  let s = side({ type: "user", uuid: `${id}-u`, timestamp: iso(ts), cwd: "/w/traj", message: { role: "user", content: title } });
  steps.forEach((u, i) => {
    const last = i === steps.length - 1, at = ts + 2_000 + i * 3_000;
    s += side({ type: "assistant", uuid: `${id}-a${i}`, timestamp: iso(at), message: { id: `m-${id}-a${i}`, model: "claude-haiku-4-5", stop_reason: last ? "end_turn" : "tool_use", usage: cuse(u),
      content: last ? [{ type: "text", text: "完成。" }] : [{ type: "tool_use", id: `toolu_${id}_${i}`, name: "Read", input: { file_path: "/w/traj/src/lib.rs" } }] } });
    if (!last) s += side({ type: "user", uuid: `${id}-r${i}`, timestamp: iso(at + 800), cwd: "/w/traj", message: { role: "user", content: [{ type: "tool_result", tool_use_id: `toolu_${id}_${i}`, content: "pub fn trajectory() {}" }] } });
  });
  writeFileSync(join(TRAJ_DIR, `traj-1/subagents/agent-${id}.jsonl`), s);
  writeFileSync(join(TRAJ_DIR, `traj-1/subagents/agent-${id}.meta.json`), JSON.stringify({ agentType: "general-purpose", toolUseId }));
};
trajSub("trajsub1", "toolu_tj_task1", tt + 10_000, "审查链路接口", [[3, 200, 9000, 800], [2, 150, 9800, 300]]);
trajSub("trajsub2", "toolu_tj_task2", tt + 45_000, "补链路测试", [[4, 260, 8800, 700], [3, 120, 9500, 200], [2, 90, 9700, 100]]);

// A Codex session that is still working (turn started, not completed).
const codexDir = join(home, ".codex/sessions/2026/10/02");
mkdirSync(codexDir, { recursive: true });
const CODEX_ID = "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
const cx = (ts, type, payload) => line({ timestamp: iso(ts), type, payload });
const tc = Date.now() - 20_000;
writeFileSync(
  join(codexDir, "rollout-2026-10-02T21-40-00-0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b.jsonl"),
  cx(tc, "session_meta", { id: "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b", timestamp: iso(tc), cwd: "/w/web", source: "cli" }) +
    cx(tc, "turn_context", { turn_id: "t1", cwd: "/w/web", model: "gpt-demo" }) +
    cx(tc, "event_msg", { type: "task_started", turn_id: "t1" }) +
    cx(tc + 500, "response_item", { type: "message", id: "cu1", role: "user", content: [{ type: "input_text", text: "把首页的加载骨架屏改成渐变动画" }] }) +
    cx(tc + 2_000, "response_item", { type: "reasoning", id: "cr1", summary: [{ type: "summary_text", text: "Find the skeleton component first." }] }) +
    cx(tc + 3_000, "response_item", { type: "function_call", id: "cf1", name: "exec_command", arguments: JSON.stringify({ cmd: "rg -n skeleton src" }), call_id: "call_rg" }) +
    cx(tc + 3_600, "response_item", { type: "function_call_output", call_id: "call_rg", output: "src/ui/Skeleton.tsx:12: export function Skeleton()" }) +
    cx(tc + 5_000, "response_item", { type: "function_call", id: "cf2", name: "exec_command", arguments: JSON.stringify({ cmd: "pnpm test --watch=false" }), call_id: "call_test" }),
);
writeFileSync(
  ompFile,
  line({ type: "title", v: 1, title: "omp demo session", source: "user" }) +
    line({ type: "session", version: 3, id: "omp1", timestamp: iso(t0), cwd: "/w/demo" }) +
    line({ type: "message", id: "o1", timestamp: iso(t0 + 1000), message: { role: "user", content: [{ type: "text", text: "list files" }] } }) +
    line({ type: "message", id: "o2", timestamp: iso(t0 + 2000), message: { role: "assistant", content: [{ type: "toolCall", id: "c1", name: "bash", arguments: { command: "ls" } }], stopReason: "toolUse" } }) +
    line({ type: "message", id: "o3", timestamp: iso(t0 + 3000), message: { role: "toolResult", toolCallId: "c1", toolName: "bash", content: [{ type: "text", text: "a\nb" }] } }) +
    line({ type: "message", id: "o4", timestamp: iso(t0 + 4000), message: { role: "assistant", content: [{ type: "text", text: "done" }], stopReason: "stop" } }),
);

// Every supported harness once (idle, ~400 days old, so it stays out of the usage windows).
const FIXTURES = writeAllHarnesses(home, Date.now() - 400 * 86400_000);

// Sixty days of usage across projects (cwds below /w) and models: two priced Claude models, a
// priced Codex model, and `demo-model`, which no catalog prices.
const DAY = 86400_000;
const CWDS = ["/w/alpha/api/v1", "/w/alpha/api", "/w/alpha/web", "/w/beta", "/w/gamma"];
const writeClaude = (dir, id, cwd, title, turns) => {
  mkdirSync(join(home, ".claude/projects", dir), { recursive: true });
  let s = "";
  turns.forEach((t, i) => {
    s += cu(`${id}-u${i}`, t.ts, t.prompt, cwd);
    t.steps.forEach((st, j) => (s += ca(`${id}-a${i}-${j}`, t.ts + 2_000 + j * 1_500, [{ type: "text", text: st.text || "完成了这一步。" }], j === t.steps.length - 1 ? "end_turn" : "tool_use", st.model, cuse(st.u))));
  });
  if (title) s += line({ type: "ai-title", aiTitle: title });
  writeFileSync(join(home, ".claude/projects", dir, `${id}.jsonl`), s);
};
const now0 = Date.now();
for (let d = 0; d < 60; d++) {
  if (d % 6 === 5) continue;
  const cwd = CWDS[d % CWDS.length], name = cwd.split("/").slice(2).join("/");
  const model = d % 4 === 0 ? "claude-opus-4-5" : d % 7 === 3 ? "demo-model" : "claude-sonnet-4-5";
  const ts = now0 - d * DAY - ((d * 37) % 9) * 3600_000 - 600_000;
  const turns = Array.from({ length: d % 3 === 0 ? 2 : 1 }, (_, i) => ({
    ts: ts + i * 600_000,
    prompt: `继续 ${name} 的分页逻辑重构，第 ${d}-${i} 步`,
    steps: Array.from({ length: 1 + ((d + i) % 3) }, (_, j) => ({ model, u: [1200 + d * 37 + j * 90, 240 + d * 11, 6000 + d * 101 + j * 2000, d % 3 ? 0 : 900] })),
  }));
  writeClaude("-w-proj", `proj-${d}`, cwd, `${name} 分页重构 #${d}`, turns);
  if (d % 4 === 1) {
    const id = `0199c0de-0000-7000-8000-${String(d).padStart(12, "0")}`, t = now0 - d * DAY - 3 * 3600_000;
    const dt = new Date(t), dir = join(home, ".codex/sessions", String(dt.getUTCFullYear()), String(dt.getUTCMonth() + 1).padStart(2, "0"), String(dt.getUTCDate()).padStart(2, "0"));
    mkdirSync(dir, { recursive: true });
    const cwdx = d % 8 === 1 ? "/w/beta" : "/w/gamma";
    let x = cx(t, "session_meta", { id, timestamp: iso(t), cwd: cwdx, source: "cli" }) + cx(t, "turn_context", { turn_id: "t1", cwd: cwdx, model: "gpt-5" });
    x += cx(t, "event_msg", { type: "task_started", turn_id: "t1" });
    x += cx(t + 300, "response_item", { type: "message", id: `u-${d}`, role: "user", content: [{ type: "input_text", text: `为 ${cwdx} 补分页逻辑的集成测试` }] });
    x += cx(t + 900, "token_usage_record", { response_id: `r-${d}`, usage: { input_tokens: 9000 + d * 50, cached_input_tokens: 4000, output_tokens: 700 + d * 9, reasoning_output_tokens: 200, total_tokens: 9700 + d * 59 } });
    x += cx(t + 1_200, "response_item", { type: "message", id: `a-${d}`, role: "assistant", content: [{ type: "output_text", text: "测试已补上。" }] });
    x += cx(t + 1_500, "event_msg", { type: "task_complete", turn_id: "t1" });
    writeFileSync(join(dir, `rollout-${iso(t).slice(0, 19).replace(/:/g, "-")}-${id}.jsonl`), x);
  }
}
// A second project called "web" at another path: the project filter must keep both distinguishable.
for (let i = 0; i < 3; i++) writeClaude("-w-beta-web", `dup-${i}`, "/w/beta/web", `beta web #${i}`, [{
  ts: now0 - (1 + i) * DAY - 7_200_000, prompt: `beta/web 第 ${i} 个页面`, steps: [{ model: "claude-opus-4-5", u: [900 + i * 100, 200, 4000, 0] }],
}]);
// Full-text target: a unique phrase in the middle of a long session.
const SEARCH_WORD = "量子退火调度器";
writeClaude("-w-search", "search-target", "/w/search", "检索目标会话", Array.from({ length: 30 }, (_, i) => ({
  ts: now0 - 5 * DAY + i * 120_000,
  prompt: i === 12 ? `请把 ${SEARCH_WORD} 的超时改成可配置，并保留 frob_quux_42 的旧行为` : `第 ${i} 轮：继续整理检索目标会话`,
  steps: [{ model: "claude-sonnet-4-5", u: [800, 120, 3000, 0], text: `第 ${i} 轮已处理。` }],
})));
// Cleanup: one idle session that can be cleaned and one still waiting for its reply (working).
writeClaude("-w-clean", "cleanme", "/w/clean", "可以清理的旧会话", Array.from({ length: 12 }, (_, i) => ({
  ts: now0 - 9 * DAY + i * 60_000, prompt: `旧会话第 ${i} 轮：整理日志输出`.repeat(4), steps: [{ model: "claude-sonnet-4-5", u: [500, 80, 0, 0], text: "整理好了。".repeat(20) }],
})));
writeFileSync(join(home, ".claude/projects/-w-clean/busy.jsonl"), cu("busy-u", now0 - 15_000, "正在跑的任务：迁移数据库", "/w/clean") + line({ type: "ai-title", aiTitle: "运行中的会话" }));
// Turn-end notifications: two more idle sessions that the test flips work → idle.
for (const id of ["notify2", "notify3"]) writeClaude("-w-notify", id, "/w/notify", `通知测试 ${id}`, [{ ts: now0 - 3_600_000, prompt: "准备好了吗", steps: [{ model: "claude-sonnet-4-5", u: [100, 10, 0, 0] }] }]);
// Read-only daemon: its own small home.
mkdirSync(join(roHome, ".claude/projects/-w-ro"), { recursive: true });
writeFileSync(join(roHome, ".claude/projects/-w-ro/ro-1.jsonl"),
  cu("r1", now0 - DAY, "只读模式下的会话", "/w/ro") + ca("r2", now0 - DAY + 2000, [{ type: "text", text: "好的。" }], "end_turn", "claude-sonnet-4-5", cuse([400, 50, 0, 0])));

// ---------------------------------------------------------------- processes
const procs = [];
// Adapter location overrides must not point the test daemons at real data.
const SCRUB = ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "KIMI_CODE_HOME", "COPILOT_HOME", "OPENCLAW_STATE_DIR", "CODEBUDDY_CONFIG_DIR", "XDG_DATA_HOME", "XDG_CONFIG_HOME",
  "UNIFLO_DATA_DIR", "UNIFLO_CONFIG_DIR", "UNIFLO_CACHE_DIR", "UNIFLO_TRASH_DIR"];
function start(cmd, args, env = {}) {
  const e = { ...process.env, ...env };
  if (env.UNIFLO_HOME) for (const k of SCRUB) if (!(k in env)) delete e[k];
  const p = spawn(cmd, args, { env: e, stdio: ["ignore", "ignore", "pipe"] });
  let err = "";
  p.stderr.on("data", (d) => (err = (err + d).slice(-4000)));
  p.lastErr = () => err;
  procs.push(p);
  return p;
}
async function until(fn, ms, what) {
  const end = Date.now() + ms;
  for (;;) {
    try {
      const v = await fn();
      if (v) return v;
    } catch {}
    if (Date.now() > end) throw new Error(`timeout: ${what}`);
    await sleep(50);
  }
}
const apiJson = async (base, path) => {
  const r = await fetch(`${base}${path}${path.includes("?") ? "&" : "?"}token=${TOKEN}`);
  return r.json();
};

// ---------------------------------------------------------------- scenarios
async function load(url) {
  cdp.errors.length = 0;
  await cdp.send("Page.navigate", { url });
  await until(() => cdp.eval("document.readyState === 'complete'"), 10_000, "page load");
}
const waitFor = (expr, ms = 8_000, what = expr) => until(() => cdp.eval(expr), ms, what);
const click = (sel) => cdp.eval(`(() => { const n = document.querySelector(${JSON.stringify(sel)}); if (!n) return false; n.click(); return true; })()`);
const shot = async (name) => writeFileSync(join(SHOTS, name), Buffer.from((await cdp.send("Page.captureScreenshot", { format: "png" })).data, "base64"));
const scheme = (value) => cdp.send("Emulation.setEmulatedMedia", { features: value ? [{ name: "prefers-color-scheme", value }] : [] });
const viewport = (width, height, mobile = false) => cdp.send("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 2, mobile });

const allChecksOk = `(() => { const r = [...document.querySelectorAll('[data-check]')];
  return r.length >= 10 && r.every((x) => x.dataset.ok === 'true'); })()`;
const badChecks = `[...document.querySelectorAll('[data-check]')].filter((x) => x.dataset.ok !== 'true').map((x) => x.dataset.check + ':' + (x.title || 'pending'))`;
const evCount = `document.querySelectorAll('#timeline [data-id]').length`;
const rowStatus = (key) => `document.querySelector('[data-key="${key}"]')?.dataset.status`;
const hasText = (t) => `[...document.querySelectorAll('#timeline [data-id]')].some((n) => n.textContent.includes(${JSON.stringify(t)}))`;

async function runTransport(t) {
  await load(`${api}/demo?token=${TOKEN}&transport=${t}&select=claude:sess-1`);
  try {
    await until(() => cdp.eval(allChecksOk), 10_000, "self-check");
    report(`[${t}] all endpoint checks pass`, true, `${await cdp.eval(`document.querySelectorAll('[data-check]').length`)} checks`);
  } catch {
    report(`[${t}] all endpoint checks pass`, false, JSON.stringify(await cdp.eval(badChecks)));
  }
  const rows = await cdp.eval(`[...document.querySelectorAll('[data-key]')].map((n) => n.dataset.key + '=' + n.dataset.status)`);
  const codexWork = rows.includes(`codex:${CODEX_ID}=work`);
  const allHarnesses = ["claude:sess-1=", "omp:omp1=", "codex:"].every((k) => rows.some((r) => r.startsWith(k)));
  const sub = rows.filter((r) => r.startsWith("claude:")).length >= 2;
  report(`[${t}] list: claude + sub-agent + omp + codex, codex working`, allHarnesses && sub && codexWork, `${rows.length} rows`);
  if (t === "sse") await showcase();
  await until(() => cdp.eval(`${evCount} >= 150`), 5_000, "first page").catch(() => {});
  const first = await cdp.eval(evCount);
  report(`[${t}] transcript first page rendered`, first >= 150, `${first} events`);
  const marker = await cdp.eval(`(() => { const tl = document.querySelector('#timeline'), more = document.querySelector('#more');
    const before = { tag: more?.tagName, text: more?.textContent.trim() }; tl.scrollTop = 0; tl.dispatchEvent(new Event('scroll')); return before; })()`);
  await until(() => cdp.eval(`${evCount} > ${first}`), 5_000, "older page by scroll").catch(() => {});
  const all = await cdp.eval(evCount);
  const afterScroll = await cdp.eval(`({ top: document.querySelector('#timeline').scrollTop, text: document.querySelector('#more')?.textContent.trim() })`);
  report(`[${t}] upward scrolling automatically loads older history`, all > first && marker.tag === "BUTTON" && marker.text === "到最顶" && afterScroll.top > 0, `${first} → ${all} · ${JSON.stringify({ marker, afterScroll })}`);

  await load(`${api}/demo?token=${TOKEN}&transport=${t}&select=claude:sess-1`);
  await until(() => cdp.eval(`${evCount} >= 150`), 5_000, "first page for oldest jump").catch(() => {});
  const clicked = await cdp.eval(`(() => { window.__historyRequests = []; const fetch0 = window.fetch;
    window.fetch = (...args) => { const u = new URL(args[0], location.href); if (u.pathname.endsWith('/events')) window.__historyRequests.push(u.search); return fetch0(...args); };
    const b = document.querySelector('#more'); if (!b || b.disabled) return false; b.click(); return true; })()`);
  const oldest = await until(() => cdp.eval(`(() => { const tl = document.querySelector('#timeline'), more = document.querySelector('#more');
    return more?.textContent.trim() === "已到最顶" && tl.scrollTop === 0 ? { first: document.querySelector('#thread > .ev')?.dataset.id, top: tl.scrollTop, newer: !!document.querySelector('#newer'), requests: window.__historyRequests } : null; })()`), 8_000, "oldest jump").catch(() => null);
  report(`[${t}] “到最顶” opens the first event in one request`, clicked && oldest?.first === "u0" && oldest.newer && oldest.requests.length === 1 && oldest.requests[0].includes("oldest=true"), JSON.stringify({ clicked, oldest }));
  await click("#newer");
  await until(() => cdp.eval(`${hasText("给网关加一个 /demo 路由")}`), 5_000, "return to latest").catch(() => {});
  const tag = `e2e-live-${t}-${Date.now()}`;
  await cdp.eval(`window.__seen = 0; new MutationObserver(() => { if (!window.__seen && ${hasText(tag)}) window.__seen = Date.now(); })
    .observe(document.querySelector('#timeline'), { childList: true, subtree: true, characterData: true }); true`);
  const tAppend = Date.now();
  appendFileSync(claudeFile, cu(`live-${t}`, tAppend, tag));
  const seen = await until(() => cdp.eval("window.__seen"), 5_000, "live event").catch(() => 0);
  const latency = seen ? seen - tAppend : -1;
  report(`[${t}] appended message appears live`, seen > 0 && latency < LATENCY_BUDGET_MS, `${latency} ms`);
  const work = await until(() => cdp.eval(`${rowStatus("claude:sess-1")} === 'work'`), 3_000, "work").catch(() => false);
  report(`[${t}] session flips to work`, !!work);

  appendFileSync(
    claudeFile,
    ca(`tool-${t}`, Date.now(), [{ type: "tool_use", id: `toolu_${t}`, name: "e2e_tool", input: { path: "/w/demo" } }], "tool_use") +
      cu(`res-${t}`, Date.now(), [{ type: "tool_result", tool_use_id: `toolu_${t}`, content: "tool output ok" }]),
  );
  const tool = await until(() => cdp.eval(`${hasText("e2e_tool")} && ${hasText("tool output ok")}`), 3_000, "tool").catch(() => false);
  report(`[${t}] tool call + result stream in`, !!tool);

  appendFileSync(claudeFile, ca(`end-${t}`, Date.now(), [{ type: "text", text: "all done" }], "end_turn"));
  const idle = await until(() => cdp.eval(`${rowStatus("claude:sess-1")} === 'idle'`), 3_000, "idle").catch(() => false);
  report(`[${t}] turn end flips to idle`, !!idle);

  await shot(`${t}.png`);
  report(`[${t}] no page errors`, cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
}

async function runHistoryBoundary() {
  await load(`${api}/demo?token=${TOKEN}&select=claude:boundary`);
  const first = await waitFor(`(() => { const n = document.querySelector('#more + .ev'); return n ? { id: n.dataset.id, kind: n.dataset.kind } : null; })()`, 8_000, "boundary first event");
  await cdp.eval(`(() => { const tl = document.querySelector('#timeline'); tl.scrollTop = 0; tl.dispatchEvent(new Event('scroll')); })()`);
  const paired = await waitFor(`!!document.querySelector('#thread > .ev[data-kind="tool_call"] [data-id="boundary-result#0"]')`, 5_000, "boundary tool paired").catch(() => false);
  const status = await cdp.eval(`({ text: document.querySelector('#more')?.textContent.trim(), error: document.querySelector('#more')?.classList.contains('error') })`);
  report("[history] loading a call before the page's first tool result keeps the insertion anchor valid", first.kind === "tool_result" && !!paired && !status.error, JSON.stringify({ first, paired, status }));

  await load(`${api}/demo?token=${TOKEN}&select=claude:sess-1`);
  await waitFor(`${evCount} >= 150`, 8_000, "retry first page");
  const count = await cdp.eval(evCount);
  await cdp.eval(`(() => { window.__historyFailures = 0; const fetch0 = window.fetch;
    window.fetch = (...args) => { const u = new URL(args[0], location.href); if (u.pathname.endsWith('/events') && u.searchParams.has('before') && !window.__historyFailures++) return Promise.reject(new TypeError('synthetic network interruption')); return fetch0(...args); };
    document.querySelector('#timeline').scrollTop = 0; })()`);
  const recovered = await waitFor(`${evCount} > ${count}`, 5_000, "history retry").catch(() => false);
  const retry = await cdp.eval(`({ attempts: window.__historyFailures, error: document.querySelector('#more')?.classList.contains('error') })`);
  report("[history] a transient history request interruption recovers automatically", !!recovered && retry.attempts >= 2 && !retry.error, JSON.stringify({ recovered, retry }));
  report("[history] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
}

async function runHistoryTop() {
  await load(`${api}/demo?token=${TOKEN}&select=claude:top-long`);
  await waitFor(`${evCount} >= 150 && document.querySelector('#more') && !document.querySelector('#more').disabled`, 8_000, "long session latest page");
  const count = await cdp.eval(evCount);
  await cdp.eval(`document.querySelector('#timeline').scrollTop = 0`);
  await waitFor(`${evCount} > ${count} && !document.querySelector('#more').disabled`, 8_000, "automatic page before top jump");
  const button = await cdp.eval(`(() => { window.__topRequests = []; const fetch0 = window.fetch;
    window.fetch = (...args) => { const u = new URL(args[0], location.href); if (u.pathname.endsWith('/events')) window.__topRequests.push(u.search); return fetch0(...args); };
    const b = document.querySelector('#more').getBoundingClientRect(), tl = document.querySelector('#timeline').getBoundingClientRect(), x = b.left + b.width / 2, y = b.top + b.height / 2;
    return { x, y, visible: b.top >= tl.top && b.bottom <= tl.bottom && document.elementFromPoint(x, y)?.closest('#more') != null }; })()`);
  if (button.visible) {
    await cdp.send("Input.dispatchMouseEvent", { type: "mousePressed", x: button.x, y: button.y, button: "left", clickCount: 1 });
    await cdp.send("Input.dispatchMouseEvent", { type: "mouseReleased", x: button.x, y: button.y, button: "left", clickCount: 1 });
  }
  const top = await waitFor(`(() => { const tl = document.querySelector('#timeline');
    return document.querySelector('#more')?.textContent.trim() === '已到最顶' && tl.scrollTop === 0 ? { first: document.querySelector('#thread > .ev')?.dataset.id, requests: window.__topRequests, newer: !!document.querySelector('#newer') } : null; })()`, 8_000, "direct oldest page").catch(() => null);
  report("[history] visible shortcut jumps a 1500-event session to its first event in one request", button.visible && top?.first === "top-u0" && top.newer && top.requests.length === 1 && top.requests[0].includes("oldest=true"), JSON.stringify({ button, top }));
  await click("#newer");
  const latest = await waitFor(`${hasText("top answer 499")}`, 5_000, "return from oldest").catch(() => false);
  report("[history] jump to latest returns from the oldest window", !!latest);
}

// Rich rendering paths + screenshots for the docs (synthetic data only).
async function showcase() {
  const rich = await until(() => cdp.eval(`!!(document.querySelector('#timeline .md table') && document.querySelector('#timeline .code')
    && document.querySelectorAll('#timeline .tool').length >= 3 && document.querySelector('#timeline .think'))`), 5_000, "rich").catch(() => false);
  report("[sse] markdown, code block, reasoning and paired tool cards render", !!rich);
  const paired = await cdp.eval(`[...document.querySelectorAll('#timeline .tool')].filter((n) => n.querySelector('[data-kind=tool_result]')).length`);
  report("[sse] tool results fold into their call cards", paired >= 3, `${paired} paired`);
  await scheme("dark");
  await cdp.eval(`[...document.querySelectorAll('.tool > summary')].find((s) => s.textContent.includes('cargo test'))?.click();
    [...document.querySelectorAll('#timeline [data-kind=user_message]')].find((n) => n.textContent.includes('/demo'))?.scrollIntoView({ block: 'start' });
    document.querySelector('#timeline').scrollTop -= 14; true`);
  await sleep(400);
  await shot("showcase-dark.png");
  await scheme("light");
  await sleep(300);
  await shot("showcase-light.png");
  await scheme("dark");
  await cdp.eval(`document.querySelector('[data-key^="codex:${CODEX_ID}"]').click(); true`);
  await until(() => cdp.eval(`!!document.querySelector('#timeline .tool .spin')`), 5_000, "running tool").catch(() => {});
  await sleep(400);
  await shot("working-dark.png");
  const running = await cdp.eval(`!!document.querySelector('#timeline .tool .spin') && document.querySelector('#detail-head .badge.work') !== null`);
  report("[sse] working session shows running tool + work badge", running);
  await scheme(null);
  await cdp.eval(`document.querySelector('[data-key="claude:sess-1"]').click(); true`);
}

async function runCrossOrigin() {
  await load(`http://127.0.0.1:${STATIC_PORT}/?api=${encodeURIComponent(api)}&token=${TOKEN}&transport=ws&select=omp:omp1`);
  try {
    await until(() => cdp.eval(allChecksOk), 10_000, "cross-origin self-check");
    report("[cross-origin] page on another loopback origin passes all checks", true);
  } catch {
    report("[cross-origin] page on another loopback origin passes all checks", false, JSON.stringify(await cdp.eval(badChecks)));
  }
  const omp = await until(() => cdp.eval(`${hasText("list files")} && ${hasText("bash")}`), 3_000, "omp transcript").catch(() => false);
  report("[cross-origin] omp transcript rendered", !!omp);
  await shot("cross-origin.png");
  report("[cross-origin] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
}

// The two copies of the page are one file, and the daemon under test serves exactly it.
async function runIdentity() {
  const page = readFileSync(join(ROOT, "examples/web/index.html"));
  const copy = readFileSync(join(ROOT, "crates/uniflo-gateway/src/index.html"));
  report("[page] examples/web/index.html equals the gateway's embedded copy", page.equals(copy), `${page.length} bytes`);
  const served = Buffer.from(await (await fetch(`${api}/demo?token=${TOKEN}`)).arrayBuffer());
  report("[page] daemon /demo serves that page", served.equals(page), served.equals(page) ? "" : "rebuild the release binary");
}

async function runIcons() {
  const hs = await apiJson(api, "/v1/harnesses");
  const claudeH = hs.find((h) => h.id === "claude");
  const svg = await fetch(`${api}${claudeH?.icon}?token=${TOKEN}`);
  const body = await svg.text();
  report("[icons] /v1/harnesses carries icon; icon.svg is image/svg+xml", claudeH?.icon === "/v1/harnesses/claude/icon.svg" && svg.headers.get("content-type") === "image/svg+xml" && body.startsWith("<svg"),
    `${hs.filter((h) => h.icon).length} with icon, ${hs.filter((h) => !h.icon).length} without`);
  const missing = Object.keys(FIXTURES).filter((id) => !hs.some((h) => h.id === id && h.sessions > 0));
  report("[icons] synthetic data covers every supported harness", hs.length >= 33 && !missing.length, missing.join(",") || `${hs.length} harnesses`);
  await load(`${api}/demo?token=${TOKEN}`);
  await waitFor(`document.querySelectorAll('.row[data-key]').length >= ${Object.keys(FIXTURES).length}`, 10_000, "rows");
  const spec = JSON.stringify(hs.map((h) => [h.id, !!h.icon]));
  const check = `(() => ${spec}.map(([id, has]) => {
    const row = document.querySelector('.row[data-key^="' + id + ':"]');
    if (!row) return id + ':missing';
    const use = row.querySelector('.ricon svg.hi use'), letters = row.querySelector('.ricon .hi.hl');
    if (has) return use && use.getAttribute('href') === '#hi-' + id ? '' : id + ':no-icon';
    return letters && /^[A-Za-z]{2}$/.test(letters.textContent) ? '' : id + ':no-letters';
  }).filter(Boolean))()`;
  const bad = await cdp.eval(check);
  report("[icons] every row shows its harness icon, letter block when there is none", bad.length === 0, bad.join(" ") || `${hs.filter((h) => h.icon).length} icons + ${hs.filter((h) => !h.icon).length} letter blocks`);
  const NEW_ICONS = ["pi", "omp", "workbuddy", "factory", "reasonix", "dsh", "zcode", "craft"], LETTERS = ["crosery", "prime", "kodu"];
  const wrong = [...NEW_ICONS.filter((id) => !hs.find((h) => h.id === id)?.icon), ...LETTERS.filter((id) => hs.find((h) => h.id === id)?.icon)];
  const fallbacks = await cdp.eval(`${JSON.stringify(NEW_ICONS)}.filter((id) => document.querySelector('.row[data-key^="' + id + ':"] .ricon .hi.hl'))`);
  report("[icons] pi, omp, workbuddy, factory, reasonix, dsh, zcode, craft draw brand icons; only crosery, prime, kodu keep the letter block", !wrong.length && !fallbacks.length, [...wrong, ...fallbacks].join(" ") || "8 icons, 3 letter blocks");
  for (const theme of ["dark", "light"]) {
    await scheme(theme);
    await sleep(150);
    const low = await cdp.eval(`[...document.querySelectorAll('.ricon .hi')].map((n) => [n.closest('.row').dataset.key, __e2e.contrastOf(n, n.classList.contains('hl') ? null : n.closest('.row'))]).filter(([, c]) => c < 3)`);
    report(`[icons] icons stay visible in ${theme} theme (≥ 3:1 against the row)`, low.length === 0, low.slice(0, 4).map(([k, c]) => `${k} ${c.toFixed(2)}`).join(" "));
    await shot(`icons-${theme}.png`);
  }
  await scheme(null);
}

const usageMatches = (domRows, apiRows, keys) => {
  const byKey = new Map(apiRows.map((r) => [r.key, r]));
  const bad = [];
  for (const [key, vals] of domRows) {
    const r = byKey.get(key);
    if (!r) { bad.push(`${key}:not-in-api`); continue; }
    for (const k of keys) {
      const want = k === "cost_usd" ? (r.cost_usd ?? "") : r[k];
      const got = k === "cost_usd" ? (vals[k] === "" ? "" : Number(vals[k])) : Number(vals[k]);
      if (k === "cost_usd" && want !== "" && Math.abs(got - want) > 1e-9) bad.push(`${key}.${k}`);
      else if (k !== "cost_usd" && got !== want) bad.push(`${key}.${k}:${got}≠${want}`);
    }
  }
  if (domRows.length !== apiRows.length) bad.push(`rows ${domRows.length}≠${apiRows.length}`);
  return bad;
};
const METRIC_KEYS = ["sessions", "prompts", "steps", "input", "output", "cache_read", "cache_write", "cost_usd", "unpriced_steps"];
const domTable = `[...document.querySelectorAll('#u-table tbody tr[data-depth="0"]')].map((tr) => [tr.dataset.key, Object.fromEntries([...tr.querySelectorAll('td[data-k]')].map((td) => [td.dataset.k, td.dataset.v]))])`;
const domKpi = `Object.fromEntries([...document.querySelectorAll('#u-kpis [data-k]')].map((n) => [n.dataset.k, n.dataset.v]))`;
async function usageAgrees(label) {
  const q = await cdp.eval(`document.querySelector('#v-usage').dataset.query`);
  const kq = await cdp.eval(`document.querySelector('#v-usage').dataset.kpiQuery`);
  const [table, kpi] = await Promise.all([apiJson(api, `/v1/usage?${q}`), apiJson(api, `/v1/usage?${kq}`)]);
  const bad = usageMatches(await cdp.eval(domTable), table.rows, METRIC_KEYS);
  const foot = await cdp.eval(`Object.fromEntries([...document.querySelectorAll('#u-table tfoot td[data-k]')].map((td) => [td.dataset.k, td.dataset.v]))`);
  bad.push(...usageMatches([["total", foot]], [table.totals], METRIC_KEYS).filter((x) => !x.startsWith("rows")));
  const k = await cdp.eval(domKpi);
  for (const f of ["input", "output", "cache_read", "cache_write", "steps", "sessions", "unpriced_steps"]) if (Number(k[f]) !== kpi.totals[f]) bad.push(`kpi.${f}`);
  if (Math.abs(Number(k.cost_usd) - kpi.totals.cost_usd) > 1e-9) bad.push("kpi.cost");
  report(`[usage] ${label}: KPI and table equal /v1/usage`, bad.length === 0, bad.slice(0, 6).join(" ") || `${table.rows.length} rows · ${q}`);
  return { q, table };
}
async function runUsage() {
  await load(`${api}/demo?token=${TOKEN}&view=usage`);
  await waitFor(`!!document.querySelector('#v-usage').dataset.query && !document.querySelector('#v-usage').hidden`, 10_000, "usage view");
  const today = new Date(), d7 = new Date(today.getFullYear(), today.getMonth(), today.getDate() - 6);
  const since7 = `${d7.getFullYear()}-${String(d7.getMonth() + 1).padStart(2, "0")}-${String(d7.getDate()).padStart(2, "0")}`;
  await click('#u-range [data-range="7d"]');
  await waitFor(`document.querySelector('#v-usage').dataset.query.includes('since=${since7}')`, 5_000, "7d");
  await click('#u-group [data-group="model"]');
  await waitFor(`document.querySelector('#v-usage').dataset.query.includes('group_by=model')`, 5_000, "model group");
  await usageAgrees("7d by model");
  const unpricedBtn = await click("#u-unpriced-btn");
  const models = unpricedBtn ? await waitFor(`!document.querySelector('#u-unpriced').hidden && [...document.querySelectorAll('#u-unpriced-list [data-model]')].map((n) => n.dataset.model)`, 3_000, "unpriced list").catch(() => []) : [];
  const kq = await cdp.eval(`document.querySelector('#v-usage').dataset.kpiQuery`);
  const want = (await apiJson(api, `/v1/usage?${kq}`)).rows.filter((r) => r.unpriced_steps > 0).map((r) => r.key).sort();
  report("[usage] unpriced steps expand into the unpriced model list", unpricedBtn && JSON.stringify([...models].sort()) === JSON.stringify(want) && want.includes("demo-model"), models.join(","));
  const note = await cdp.eval(`document.querySelector('#u-kpis [data-k=cost_usd]').textContent.includes('API 等价成本') && [...document.querySelectorAll('#u-table th')].some((th) => th.textContent.includes('API 等价'))`);
  report('[usage] costs are labelled "API 等价成本"', note);
  await click('#u-group [data-group="dir"]');
  await waitFor(`document.querySelector('#v-usage').dataset.query.includes('group_by=dir') && !!document.querySelector('#u-table [data-under="/w/alpha"]')`, 5_000, "dir group");
  await click('#u-table [data-under="/w/alpha"]');
  await waitFor(`document.querySelector('#v-usage').dataset.query.includes('under=%2Fw%2Falpha&') && !!document.querySelector('#u-table [data-under="/w/alpha/api"]')`, 5_000, "drill 1");
  await click('#u-table [data-under="/w/alpha/api"]');
  await waitFor(`document.querySelector('#v-usage').dataset.query.includes('under=%2Fw%2Falpha%2Fapi&')`, 5_000, "drill 2");
  const crumbs = await cdp.eval(`[...document.querySelectorAll('#u-crumbs button')].map((b) => b.dataset.under + '|' + (b.getAttribute('aria-current') || ''))`);
  report("[usage] directory drill-down two levels shows the breadcrumb", JSON.stringify(crumbs) === JSON.stringify(["|", "/w/alpha|", "/w/alpha/api|page"]), crumbs.join(" › "));
  await click('#u-table [data-sort="cost_usd"]');
  await waitFor(`location.search.includes('sort=cost_usd') && location.search.includes('asc=1')`, 3_000, "sort");
  const order = await cdp.eval(`[...document.querySelectorAll('#u-table tbody tr[data-depth="0"] td[data-k=cost_usd]')].map((td) => td.dataset.v === '' ? -1 : Number(td.dataset.v))`);
  report("[usage] cost column sorts ascending", order.length >= 2 && order.every((v, i) => !i || order[i - 1] <= v), order.join(" ≤ "));
  const before = { url: await cdp.eval("location.search"), keys: await cdp.eval(`[...document.querySelectorAll('#u-table tbody tr')].map((tr) => tr.dataset.key).join()`) };
  await cdp.send("Page.reload");
  await waitFor(`document.readyState === 'complete' && (document.querySelector('#v-usage').dataset.query || '').includes('group_by=dir')`, 10_000, "reload");
  const after = await cdp.eval(`({ url: location.search, keys: [...document.querySelectorAll('#u-table tbody tr')].map((tr) => tr.dataset.key).join(),
    visible: !document.querySelector('#v-usage').hidden, range: document.querySelector('#u-range [aria-pressed=true]')?.dataset.range,
    group: document.querySelector('#u-group [aria-pressed=true]')?.dataset.group, crumbs: [...document.querySelectorAll('#u-crumbs button')].map((b) => b.dataset.under).join(),
    sort: document.querySelector('#u-table th[aria-sort]')?.getAttribute('aria-sort') + ':' + document.querySelector('#u-table th[aria-sort] button')?.dataset.sort })`);
  const restored = after.url === before.url && after.keys === before.keys && after.visible && after.range === "7d" && after.group === "dir"
    && after.crumbs === ",/w/alpha,/w/alpha/api" && after.sort === "ascending:cost_usd";
  report("[usage] refresh restores view, range, grouping, drill-down and sort", restored, after.url);
  await usageAgrees("after refresh, dir /w/alpha/api");
  await shot("usage.png");
  report("[usage] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
}

// Sub-agents nest under their parent: a family lists only its working sub-agents and folds while
// none works; the rest load on demand; the open sub-agent stays visible; headers link back.
// The page reloads itself once the daemon answers as another version (after `uniflo update`), keeping its URL.
async function runUpgrade() {
  await load(`${api}/demo?token=${TOKEN}&view=usage`);
  await waitFor("daemonVersion !== null", 8_000, "version noted");
  await cdp.eval(`window.__upgradeMark = 1; sessionStorage.removeItem("uniflo.reloadedFor"); noteVersion("0.0.0-e2e")`);
  const url1 = await waitFor(`window.__upgradeMark === undefined && document.readyState === "complete" && daemonVersion !== null ? location.search : null`, 8_000, "reload").catch(() => null);
  const why = url1 ? url1 : JSON.stringify(await cdp.eval(`({ mark: window.__upgradeMark, v: daemonVersion, ss: sessionStorage.getItem("uniflo.reloadedFor"), href: location.href, api: API, origin: location.origin })`).catch((e) => String(e)));
  report("[upgrade] a daemon of another version reloads the page with its URL intact", !!url1 && url1.includes("view=usage") && url1.includes("token="), why);
  // Restore the real version at once: otherwise the 5 s /v1/health poll may see it "change" back
  // during the wait and rightly reload.
  await cdp.eval(`window.__upgradeMark = 2; { const real = daemonVersion; noteVersion("0.0.0-e2e"); daemonVersion = real; } true`);
  await sleep(800);
  report("[upgrade] the same version never reloads the page twice", (await cdp.eval("window.__upgradeMark")) === 2);
}

async function runTree() {
  const sub2 = join(home, ".claude/projects/-w-demo/sess-1/subagents/agent-sub2.jsonl");
  await load(`${api}/demo?token=${TOKEN}`);
  const famOf = `document.querySelector('.row[data-key="claude:sess-1"]').closest('.node.fam')`;
  const state = `(() => { const fam = ${famOf}; if (!fam) return null; const tog = fam.querySelector(':scope > .kids > .kh .kid-tog');
    return { kids: [...fam.querySelectorAll(':scope > .kids > .node > .row')].map((r) => r.dataset.key), chip: tog.textContent.trim(), open: tog.getAttribute('aria-expanded'),
      more: [...fam.querySelectorAll(':scope > .kids > .node.more .kids-more')].map((b) => b.textContent.trim()),
      group: (() => { let g = ''; for (const n of document.querySelector('#list').children) { if (n.classList.contains('group-h')) g = n.querySelector('span:not(.n):not(.dot)').textContent; else if (n === fam) return g; } return ''; })()}; })()`;
  const st0 = await waitFor(`(() => { const s = ${state}; return s && s.chip ? s : null; })()`, 8_000, "tree");
  report("[tree] an idle family is folded to one line", st0.chip === "2 个子代理" && st0.open === "false" && st0.kids.length === 0 && st0.more.length === 0, JSON.stringify(st0));

  appendFileSync(sub2, cu("t3", Date.now(), "Also cover the 404 path", "/w/demo"));
  const st1 = await waitFor(`(() => { const s = ${state}; return s && s.open === 'true' ? s : null; })()`, 8_000, "working kid").catch(() => null);
  report("[tree] a working sub-agent unfolds its family and only it is listed",
    !!st1 && st1.chip === "2 个子代理 · 1 工作中" && JSON.stringify(st1.kids) === '["claude:agent-sub2"]' && st1.more[0] === "显示 1 个空闲子代理" && st1.group === "工作中", JSON.stringify(st1));
  const geo = await cdp.eval(`(() => { const fam = ${famOf}, pr = fam.querySelector(':scope > .row .ricon').getBoundingClientRect(), kr = fam.querySelector('.kids .ricon').getBoundingClientRect();
    const line = getComputedStyle(fam.querySelector('.kids > .node > .row'), '::after'); return { indent: Math.round(kr.left - pr.left), elbow: line.borderLeftWidth !== '0px' && line.borderBottomWidth !== '0px' }; })()`);
  report("[tree] children are indented under the parent with tree lines", geo.indent >= 20 && geo.elbow, JSON.stringify(geo));

  // Current work-entry order must survive answers and a fresh snapshot.
  const sub1 = join(home, ".claude/projects/-w-demo/sess-1/subagents/agent-sub1.jsonl");
  const busyKey = "claude:busy";
  const relevantRoots = (keys) => keys.filter((key) => ["claude:busy", "claude:sess-1", "claude:cleanme"].includes(key));
  appendFileSync(sub1, cu("t5", Date.now(), "Re-check the diff", "/w/demo"));
  await waitFor(`(() => { const s = ${state}; return s && s.kids.length === 2 ? s : null; })()`, 8_000, "two working kids").catch(() => null);
  appendFileSync(sub2, cu("t6", Date.now(), "Add the 500 path", "/w/demo"));
  await sleep(30);
  const bump = Date.now();
  appendFileSync(join(home, ".claude/projects/-w-clean/busy.jsonl"), cu("busy-u3", bump, "迁移到第二批", "/w/clean"));
  let all = [];
  for (let i = 0; i < 40; i++) {
    all = await apiJson(api, "/v1/sessions?limit=500");
    if (all.find((x) => x.key === busyKey)?.updated_at >= bump) break;
    await sleep(200);
  }
  await load(`${api}/demo?token=${TOKEN}`);
  await waitFor(`(() => { const s = ${state}; return s && s.kids.length === 2 ? s : null; })()`, 8_000, "two working kids after reload").catch(() => null);
  const live = await cdp.eval(`(() => { const out = []; let on = false;
    for (const n of document.querySelector('#list').children) { if (n.classList.contains('group-h')) on = n.textContent.trim().startsWith('工作中'); else if (on) out.push(n.querySelector(':scope > .row')?.dataset.key); }
    return { roots: out, kids: ${state}.kids }; })()`);
  const answered = [...all.filter((x) => live.roots.includes(x.key) || live.kids.includes(x.key))].sort((a, b) => b.updated_at - a.updated_at)[0]?.key;
  report("[tree] working sessions and sub-agents stay ordered by current work entry time, not in the order they answered",
    all.find((x) => x.key === busyKey)?.updated_at >= bump && answered === busyKey
      && JSON.stringify(relevantRoots(live.roots)) === '["claude:busy","claude:sess-1"]'
      && JSON.stringify(live.kids) === '["claude:agent-sub2","claude:agent-sub1"]',
    JSON.stringify({ live, answered }));

  // Reused old session joins behind existing workers in queue order
  const cleanFile = join(home, ".claude/projects/-w-clean/cleanme.jsonl");
  appendFileSync(cleanFile, cu("clean-reused", Date.now(), "清理日志第二批", "/w/clean"));
  await waitFor(`document.querySelector('.row[data-key="claude:cleanme"]')?.dataset.status === 'work'`, 8_000, "cleanme work");
  const rootsWithReused = await cdp.eval(`(() => { const out = []; let on = false;
    for (const n of document.querySelector('#list').children) {
      if (n.classList.contains('group-h')) on = n.textContent.trim().startsWith('工作中');
      else if (on) out.push(n.querySelector(':scope > .row')?.dataset.key);
    }
    return out; })()`);
  report("[tree] reused old session joins behind existing workers in queue order",
    JSON.stringify(relevantRoots(rootsWithReused)) === '["claude:busy","claude:sess-1","claude:cleanme"]',
    JSON.stringify(rootsWithReused));

  // Reload retains deterministic current working order for roots and subagents
  await load(`${api}/demo?token=${TOKEN}`);
  await waitFor(`(() => { const s = ${state}; return s && s.kids.length === 2 ? s : null; })()`, 8_000, "two working kids after reload").catch(() => null);
  const reloaded = await cdp.eval(`(() => { const out = []; let on = false;
    for (const n of document.querySelector('#list').children) {
      if (n.classList.contains('group-h')) on = n.textContent.trim().startsWith('工作中');
      else if (on) out.push(n.querySelector(':scope > .row')?.dataset.key);
    }
    return { roots: out, kids: ${state}.kids }; })()`);
  report("[tree] reload retains deterministic current working order for roots and subagents",
    JSON.stringify(relevantRoots(reloaded.roots)) === '["claude:busy","claude:sess-1","claude:cleanme"]' && JSON.stringify(reloaded.kids) === '["claude:agent-sub2","claude:agent-sub1"]',
    JSON.stringify(reloaded));

  // Early child stops while sibling continues without family jumping its queue slot
  appendFileSync(sub2, ca("t4", Date.now(), [{ type: "text", text: "404 covered." }], "end_turn"));
  await waitFor(`(() => { const s = ${state}; return s && s.kids.length === 1 && s.kids[0] === 'claude:agent-sub1' ? s : null; })()`, 8_000, "sub2 finished, sub1 working").catch(() => null);
  const rootsEarlyStops = await cdp.eval(`(() => { const out = []; let on = false;
    for (const n of document.querySelector('#list').children) {
      if (n.classList.contains('group-h')) on = n.textContent.trim().startsWith('工作中');
      else if (on) out.push(n.querySelector(':scope > .row')?.dataset.key);
    }
    return out; })()`);
  report("[tree] early child stops while sibling continues without family jumping its queue slot",
    JSON.stringify(relevantRoots(rootsEarlyStops)) === '["claude:busy","claude:sess-1","claude:cleanme"]',
    JSON.stringify(rootsEarlyStops));
  await load(`${api}/demo?token=${TOKEN}`);
  await waitFor(`(() => { const s = ${state}; return s && s.kids.length === 1 ? s : null; })()`, 8_000, "reload while sibling works");
  const continuousReload = await cdp.eval(`(() => { const out = []; let on = false;
    for (const n of document.querySelector('#list').children) {
      if (n.classList.contains('group-h')) on = n.textContent.trim().startsWith('工作中');
      else if (on) out.push(n.querySelector(':scope > .row')?.dataset.key);
    } return out; })()`);
  report("[tree] family keeps its continuous queue slot across reload after its earliest worker finishes",
    JSON.stringify(continuousReload) === JSON.stringify(rootsEarlyStops), JSON.stringify(continuousReload));

  // Idle family rework joins current queue tail behind existing workers
  appendFileSync(sub1, ca("t7", Date.now(), [{ type: "text", text: "Diff re-checked." }], "end_turn"));
  await waitFor(`(() => { const s = ${state}; return s && s.open === 'false' && s.kids.length === 0 ? s : null; })()`, 8_000, "family idle refold").catch(() => null);
  appendFileSync(sub2, cu("t4-rework", Date.now(), "Rework verification", "/w/demo"));
  await waitFor(`(() => { const s = ${state}; return s && s.kids.length === 1 && s.kids[0] === 'claude:agent-sub2' ? s : null; })()`, 8_000, "family rework").catch(() => null);
  const rootsAfterRework = await cdp.eval(`(() => { const out = []; let on = false;
    for (const n of document.querySelector('#list').children) {
      if (n.classList.contains('group-h')) on = n.textContent.trim().startsWith('工作中');
      else if (on) out.push(n.querySelector(':scope > .row')?.dataset.key);
    }
    return out; })()`);
  report("[tree] idle family rework joins current queue tail behind existing workers",
    JSON.stringify(relevantRoots(rootsAfterRework)) === '["claude:busy","claude:cleanme","claude:sess-1"]',
    JSON.stringify(rootsAfterRework));

  // The sidebar has no heading or counts; the quick filters live in the 筛选 menu and write the query.
  const side = await cdp.eval(`({ head: !!document.querySelector('.side-h, #q-info, #quick'), groups: document.querySelectorAll('#list .group-h').length, counts: document.querySelectorAll('#list .group-h .n').length,
    meta: [...document.querySelectorAll('#list .row-meta')].some((m) => m.querySelector('.mono, .pid')), oneLine: document.querySelector('#filter-btn').getBoundingClientRect().top === document.querySelector('#harnesses').getBoundingClientRect().top })`);
  report("[sidebar] no 会话 heading, counts, model or pid; harness and 筛选 share one line",
    !side.head && side.groups > 0 && !side.counts && !side.meta && side.oneLine, JSON.stringify(side));
  await click("#filter-btn");
  await waitFor(`!document.querySelector('#menu').hidden`, 3_000, "filter menu");
  const fm = await cdp.eval(`[...document.querySelectorAll('#menu [role=menuitemcheckbox]')].map((b) => b.dataset.tok)`);
  await click('#menu [data-tok="s:work"]');
  // Pure structured s:work filter maintains stable working queue order without churn
  const fon = await waitFor(`$('#q').value === 's:work' && document.querySelector('#menu [data-tok="s:work"]').getAttribute('aria-checked') === 'true' && document.querySelector('#filter-btn .n').textContent`, 3_000, "filter on").catch(() => "");
  report("[sidebar] the 筛选 menu offers the five quick filters; ticking 工作中 writes s:work and counts 1 active filter",
    JSON.stringify(fm) === '["s:work","is:live","is:root","since:1d","is:archived"]' && fon === "1", JSON.stringify({ fm, fon }));
  await cdp.eval(`document.body.click(); true`);
  await waitFor(`document.querySelector('.row[data-key="claude:agent-sub2"]') && !document.querySelector('.row[data-key="claude:sess-1"]')`, 8_000, "s:work filter results");
  const filteredBefore = await cdp.eval(`[...document.querySelectorAll('#list .row[data-key]')].map((r) => r.dataset.key)`);
  report("[tree] pure structured s:work filter maintains stable working queue order without churn",
    JSON.stringify(filteredBefore.filter((key) => ["claude:busy", "claude:cleanme", "claude:agent-sub2"].includes(key))) === '["claude:busy","claude:cleanme","claude:agent-sub2"]',
    JSON.stringify(filteredBefore));

  const filteredBump = Date.now();
  appendFileSync(cleanFile, cu("clean-update", filteredBump, "补充清理路径", "/w/clean"));
  await until(async () => (await apiJson(api, "/v1/sessions?limit=500")).find((s) => s.key === "claude:cleanme")?.updated_at >= filteredBump, 8_000, "filtered update indexed");
  await cdp.eval(`runSearch().then(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))))`);
  const filteredAfter = await cdp.eval(`[...document.querySelectorAll('#list .row[data-key]')].map((r) => r.dataset.key)`);
  report("[tree] activity update under s:work filter does not churn row order",
    JSON.stringify(filteredBefore) === JSON.stringify(filteredAfter),
    JSON.stringify({ before: filteredBefore, after: filteredAfter }));

  await cdp.eval(`$('#q').value = ''; $('#q').dispatchEvent(new Event('input'))`);
  await waitFor(`document.querySelector('.row[data-key="claude:sess-1"]')`, 8_000, "filter reset");

  // Clean up cleanme so it is idle for runManage
  appendFileSync(cleanFile, ca("clean-done", Date.now(), [{ type: "text", text: "清理完成。" }], "end_turn"));
  await waitFor(`document.querySelector('.row[data-key="claude:cleanme"]')?.dataset.status === 'idle'`, 8_000, "cleanme idle again");
  await scheme("dark");
  await sleep(300);
  await shot("tree-dark.png");
  await scheme("light");
  await sleep(300);
  await shot("tree-light.png");
  await scheme(null);

  await cdp.eval(`${famOf}.querySelector('.kids-more[data-act="more"]').click()`);
  const st2 = await waitFor(`(() => { const s = ${state}; return s && s.kids.length === 2 ? s : null; })()`, 3_000, "load idle").catch(() => null);
  const want = (await apiJson(api, "/v1/sessions?limit=500")).filter((x) => x.parent === "claude:sess-1").map((x) => x.key).sort();
  report("[tree] loading the idle ones lists every child of /v1/sessions, working first",
    !!st2 && JSON.stringify([...st2.kids].sort()) === JSON.stringify(want) && st2.kids[0] === "claude:agent-sub2" && st2.more.includes("只看工作中"), JSON.stringify({ st2, want }));
  await cdp.eval(`${famOf}.querySelector('.kids-more[data-act="auto"]').click()`);
  const st3 = await waitFor(`(() => { const s = ${state}; return s && s.kids.length === 1 ? s : null; })()`, 3_000, "working only").catch(() => null);
  report('[tree] "只看工作中" goes back to the working ones', !!st3 && st3.kids[0] === "claude:agent-sub2", JSON.stringify(st3));

  const before = await cdp.eval(`document.querySelector('.row.sel')?.dataset.key || ''`);
  appendFileSync(sub2, ca("t4-final", Date.now(), [{ type: "text", text: "404 covered." }], "end_turn"));
  const st4 = await waitFor(`(() => { const s = ${state}; return s && s.open === 'false' && s.kids.length === 0 ? s : null; })()`, 8_000, "refold").catch(() => null);
  report("[tree] when the last sub-agent stops, the family folds again", !!st4 && st4.chip === "2 个子代理", JSON.stringify(st4));
  await shot("tree-folded.png");
  await cdp.eval(`${famOf}.querySelector('.kid-tog').click()`);
  const st5 = await waitFor(`(() => { const s = ${state}; return s && s.kids.length === 2 ? s : null; })()`, 3_000, "unfold").catch(() => null);
  const after = await cdp.eval(`document.querySelector('.row.sel')?.dataset.key || ''`);
  report("[tree] the header unfolds an idle family without opening the parent", !!st5 && st5.open === "true" && st5.more.includes("收起") && after === before, JSON.stringify({ st5, before, after }));

  await click('.row[data-key="claude:agent-sub1"]');
  const link = await waitFor(`document.querySelector('#sh-meta .parent-link')?.textContent`, 5_000, "parent link").catch(() => "");
  report("[tree] a sub-agent's header names its parent", String(link).includes("网关新增 /demo 演示页"), String(link).trim());
  await cdp.eval(`${famOf}.querySelector('.kid-tog').click()`);
  const st6 = await waitFor(`(() => { const s = ${state}; return s && s.open === 'false' ? s : null; })()`, 3_000, "fold with selection").catch(() => null);
  report("[tree] the open sub-agent stays listed when its family folds", !!st6 && JSON.stringify(st6.kids) === '["claude:agent-sub1"]' && st6.more[0] === "显示其余 1 个子代理", JSON.stringify(st6));
  await click("#sh-meta .parent-link");
  const opened = await waitFor(`document.querySelector('.row.sel')?.dataset.key === 'claude:sess-1'`, 5_000, "open parent").catch(() => false);
  report("[tree] the parent link opens the parent", !!opened);
}

async function runDetail() {
  const key = "claude:traj-1";
  await cdp.send("Browser.grantPermissions", { permissions: ["clipboardReadWrite", "clipboardSanitizedWrite"], origin: api }).catch(() => {});
  await load(`${api}/demo?token=${TOKEN}&select=${enc(key)}`);
  await waitFor(`document.querySelectorAll('#vtabs .vtab').length === 5 && !!document.querySelector('#sh-cost')`, 8_000, "detail head");
  const tabs = await cdp.eval(`({ shown: [...document.querySelectorAll('#vtabs .vtab:not([hidden])')].map((b) => b.dataset.tab + ':' + b.textContent.trim()),
    old: !!document.querySelector('#steps-toggle, #insp, #insp-toggle, #steps-panel') || [...document.querySelectorAll('button')].some((b) => b.textContent.includes('每步用量')) })`);
  report("[detail] five view tabs under the header; no 每步用量 button or side inspector",
    JSON.stringify(tabs.shown.map((t) => t.split(":")[0])) === '["chat","traj","usage","subs","info"]' && !tabs.old, tabs.shown.join(" | "));
  const s = await apiJson(api, `/v1/sessions/${enc(key)}`);
  const kids = await apiJson(api, `/v1/sessions?q=${enc(`parent:${key}`)}`);
  const head = await cdp.eval(`({ v: Number(document.querySelector('#sh-cost').dataset.v), t: document.querySelector('#sh-cost').textContent.trim(), tip: document.querySelector('#sh-cost').title })`);
  report("[detail] header shows the family total as one amount; the split is in its tooltip",
    s.family?.sessions === 2 && Math.abs(head.v - s.family.cost_usd) < 1e-9 && /^\$[\d.]+$/.test(head.t) && /本会话 .* \+ 2 个子代理/.test(head.tip), `${head.t} · ${head.tip}`);
  report("[detail] only 子代理 carries a number in its tab label",
    JSON.stringify(tabs.shown) === '["chat:对话","traj:链路","usage:用量","subs:子代理2","info:信息"]', tabs.shown.join(" | "));
  await click("#vt-usage");
  await waitFor(`!!document.querySelector('#u-total .big') && !!document.querySelector('.sbars .col')`, 8_000, "usage tab");
  const usage = await apiJson(api, `/v1/sessions/${enc(key)}/usage`);
  const ut = await cdp.eval(`({ all: Number(document.querySelector('#u-total .big').dataset.v), self: Number(document.querySelector('#u-self').dataset.v), ctx: Number(document.querySelector('#u-ctx').dataset.v), url: location.search })`);
  report("[detail] 用量 tab: total = family.cost_usd, own part = usage.cost_usd, context = last /usage step",
    Math.abs(ut.all - s.family.cost_usd) < 1e-9 && Math.abs(ut.self - s.usage.cost_usd) < 1e-9 && Math.abs(ut.ctx - usage.steps.at(-1).context_pct) < 1e-9 && ut.url.includes("tab=usage"), JSON.stringify(ut));
  await click("#vt-subs");
  await waitFor(`document.querySelectorAll('#subs-list .srow').length === 2`, 8_000, "subs tab");
  const subs = await cdp.eval(`[...document.querySelectorAll('#subs-list .srow')].map((r) => [r.dataset.key, Number(r.querySelector('.n.c').dataset.v)])`);
  const subBad = subs.filter(([k, v]) => Math.abs(v - (kids.find((x) => x.key === k)?.usage?.cost_usd ?? NaN)) > 1e-9);
  report("[detail] 子代理 tab lists both sub-agents with their usage.cost_usd", subs.length === 2 && kids.length === 2 && !subBad.length, JSON.stringify(subs));
  await cdp.send("Page.reload");
  await waitFor(`document.readyState === 'complete' && document.querySelector('#vt-subs')?.getAttribute('aria-selected') === 'true' && !document.querySelector('#p-subs').hidden && document.querySelectorAll('#subs-list .srow').length === 2`, 8_000, "reload keeps tab").catch(() => {});
  const kept = await cdp.eval(`({ tab: document.querySelector('#vtabs [aria-selected=true]')?.dataset.tab, url: location.search, chat: document.querySelector('#timeline').hidden })`);
  report("[detail] a reload keeps the tab (URL tab=)", kept.tab === "subs" && kept.url.includes("tab=subs") && kept.chat, JSON.stringify(kept));
  await click("#vt-info");
  await waitFor(`!!document.querySelector('#info-resume [data-act="copy-resume-quick"]') && document.querySelector('#info-kv').textContent.includes('源文件')`, 8_000, "info tab");
  await cdp.send("Emulation.setFocusEmulationEnabled", { enabled: true }).catch(() => {});
  await click('#info-resume [data-act="copy-resume-quick"]');
  await sleep(300);
  const resume = await apiJson(api, `/v1/sessions/${enc(key)}/resume`);
  const clip0 = await cdp.eval(`navigator.clipboard.readText()`).catch((e) => "ERR " + e.message);
  const mac = process.platform === "darwin";
  const termBtn = await cdp.eval(`document.querySelector('#info-resume [data-act="open-term"]')?.textContent || ''`);
  report("[detail] 信息 tab: session info, \"复制恢复命令\" copies the resume command, terminal button on macOS",
    clip0 === resume.command && !!resume.command && (mac ? termBtn.includes("终端") : !termBtn), `${clip0} · ${termBtn.trim()}`);
  await click("#resume-btn");
  await waitFor(`!document.querySelector('#menu').hidden`, 3_000, "resume menu");
  const items = await cdp.eval(`[...document.querySelectorAll('#menu button')].map((b) => b.textContent.trim())`);
  report("[detail] resume menu offers \"在终端打开\" on macOS", mac ? items.includes("在 Terminal 中打开") : !items.some((t) => t.includes("终端")), items.join(" / "));
  await click('#menu [data-act="copy-resume"]');
  await sleep(300);
  const clip = await cdp.eval(`navigator.clipboard.readText()`).catch((e) => "ERR " + e.message);
  report("[detail] copy resume command puts the resume command on the clipboard", clip === resume.command && !!resume.command, clip);
  // Never open a real terminal window: intercept the write request inside the page.
  await cdp.eval(`window.__term = []; const f0 = window.fetch; window.fetch = (u, o) => { if (String(u).includes('/open-terminal')) {
    window.__term.push({ url: String(u), method: o?.method, write: o?.headers?.['X-Uniflo-Write'] });
    if (window.__termFail) return Promise.resolve(new Response(JSON.stringify({ error: '无法打开 Terminal：stub', reason: '无法打开 Terminal：stub', command: 'cd /w && claude --resume s1' }), { status: 500, headers: { 'content-type': 'application/json' } }));
    return Promise.resolve(new Response(JSON.stringify({ opened: true, terminal: 'terminal' }), { status: 200, headers: { 'content-type': 'application/json' } })); }
    return f0(u, o); }; true`);
  if (mac) {
    await click("#resume-btn");
    await waitFor(`!document.querySelector('#menu').hidden`, 3_000, "resume menu again");
    await click('#menu [data-term="terminal"]');
    const term = await waitFor(`window.__term.length && window.__term[0]`, 3_000, "open-terminal call").catch(() => null);
    report("[detail] \"在 Terminal 中打开\" posts open-terminal with X-Uniflo-Write (stubbed, no window)",
      !!term && term.method === "POST" && term.write === "1" && term.url.includes(`/v1/sessions/${enc(key)}/open-terminal`) && term.url.includes("terminal=terminal"), term?.url || "");
  }
  if (mac) {
    await cdp.eval(`window.__termFail = true`);
    await click("#resume-btn");
    await waitFor(`!document.querySelector('#menu').hidden`, 3_000, "resume menu for failure");
    await click('#menu [data-term="terminal"]');
    const failed = await waitFor(`document.querySelector('#toasts .toast.sticky [data-act="copy-recover"]') && document.querySelector('#toasts .toast.sticky').textContent`, 3_000, "failure toast").catch(() => "");
    await sleep(3_600);
    const kept = await cdp.eval(`!!document.querySelector('#toasts .toast.sticky')`);
    await click('#toasts .toast.sticky [data-act="copy-recover"]');
    await sleep(300);
    const clip2 = await cdp.eval(`navigator.clipboard.readText()`).catch((e) => "ERR " + e.message);
    report("[detail] open-terminal failure keeps a toast with the reason and a working \"复制恢复命令\"",
      failed.includes("无法打开 Terminal：stub") && kept && clip2 === "cd /w && claude --resume s1", `${failed} | kept=${kept} | ${clip2}`);
    await cdp.eval(`window.__termFail = false`);
  }
  await shot("detail.png");
  report("[detail] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
}

// 链路 tab: turn → step → record rows agree with /trajectory and /usage, sub-agents expand in place,
// the record pane explains the cost, j/k/Esc walk and close it; the parent's family total follows
// a sub-agent's new usage live.
async function runTraj() {
  const key = "claude:traj-1", ek = enc(key);
  await viewport(1480, 920);
  await load(`${api}/demo?token=${TOKEN}&select=${ek}&tab=traj`);
  await waitFor(`document.querySelectorAll('#tt tbody tr[data-sel]').length > 2`, 8_000, "trajectory table");
  const traj = await apiJson(api, `/v1/sessions/${ek}/trajectory`);
  const usage = await apiJson(api, `/v1/sessions/${ek}/usage`);
  const steps = traj.turns.flatMap((t) => t.steps);
  await click(`#tt tr[data-sel="t:1"] [data-tw]`);
  await waitFor(`document.querySelectorAll('#tt tr.r-step:not(.r-sub)').length === ${steps.length}`, 5_000, "all steps").catch(() => {});
  const cols = await cdp.eval(`[...document.querySelectorAll('#tt thead th')].map((th) => th.dataset.col || 'rec')`);
  const rows = await cdp.eval(`[...document.querySelectorAll('#tt tr.r-step:not(.r-sub)')].map((tr) => ({ id: tr.dataset.sel, tok: Number(tr.children[${cols.indexOf("tok")}]?.dataset.v), cost: Number(tr.querySelector('td.cost')?.dataset.v) }))`);
  const bad = [];
  rows.forEach((r, i) => {
    const s = steps[i], u = usage.steps[i];
    if (!s || r.id !== `s:${key}#${s.index}` || s.index !== i + 1) bad.push(`#${i}.id`);
    if (Math.abs(r.cost - s.cost_usd) > 1e-9 || Math.abs(s.cost_usd - u.cost_usd) > 1e-9) bad.push(`#${i}.cost`);
    if (r.tok !== s.input + s.cache_read + s.cache_write + s.output) bad.push(`#${i}.tok`);
    for (const k of ["input", "cache_read", "cache_write", "output"]) if (s[k] !== u[k]) bad.push(`#${i}.${k}≠usage`);
  });
  report("[traj] columns are 时长 / Token / 费用", JSON.stringify(cols) === '["rec","dur","tok","cost"]', cols.join(","));
  report("[traj] step rows equal /trajectory and /usage (index, token total, cost)", rows.length === steps.length && steps.length === usage.steps.length && !bad.length, bad.join(" ") || `${rows.length} steps`);
  const t1 = traj.turns[0], k1 = traj.children.filter((c) => t1.steps.some((s) => s.index === c.step));
  const want1 = t1.steps.reduce((a, s) => a + s.cost_usd, 0) + k1.reduce((a, c) => a + (c.family?.cost_usd ?? c.usage?.cost_usd ?? 0), 0);
  const turn1 = await cdp.eval(`Number(document.querySelector('#tt tr[data-sel="t:1"] td.cost').dataset.v)`);
  report("[traj] turn row cost includes the sub-agents it started", k1.length === 2 && Math.abs(turn1 - want1) < 1e-9, `${turn1} vs ${want1}`);
  const tools = await cdp.eval(`({ failed: [...document.querySelectorAll('#tt tr.r-item')].filter((tr) => tr.querySelector('.bad')).map((tr) => tr.querySelector('.nm').textContent),
    running: document.querySelectorAll('#tt tr.r-item .spin').length, timed: [...document.querySelectorAll('#tt tr.r-item')].filter((tr) => tr.querySelector('.ok') && /\\d(ms|s)/.test(tr.textContent)).length,
    agents: [...document.querySelectorAll('#tt tr.r-agent')].map((tr) => tr.dataset.sel) })`);
  report("[traj] tool rows show duration, the failed call is marked, the running call spins",
    tools.failed.includes("Bash") && tools.running === 1 && tools.timed >= 1, JSON.stringify(tools));
  const sub1 = "claude:agent-trajsub1";
  const sub1s = await apiJson(api, `/v1/sessions/${enc(sub1)}`);
  await click(`#tt tr[data-sel="a:${sub1}"] [data-tw]`);
  await waitFor(`document.querySelectorAll('#tt tr.r-sub.r-step').length >= 2`, 5_000, "sub-agent steps").catch(() => {});
  const sub = await cdp.eval(`({ steps: document.querySelectorAll('#tt tr.r-sub.r-step').length, tools: document.querySelectorAll('#tt tr.r-sub.r-item').length, cost: Number(document.querySelector('#tt tr[data-sel="a:${sub1}"] td.cost').dataset.v),
    agentFailed: !!document.querySelector('#tt tr[data-sel="a:${sub1}"] .bad') })`);
  report("[traj] a sub-agent expands in place with its own steps and tools; its cost = its usage.cost_usd",
    sub.steps === sub1s.usage.steps && sub.tools >= 1 && Math.abs(sub.cost - sub1s.usage.cost_usd) < 1e-9 && tools.agents.length === 2 && sub.agentFailed, JSON.stringify(sub));
  const lanes = await cdp.eval(`['m', 't', 'a'].map((l) => document.querySelectorAll('.ov-lane.' + l + ' .b').length)`);
  report("[traj] the time overview has model, tool and sub-agent bars", lanes.every((n) => n > 0), lanes.join("/"));
  await cdp.eval(`document.querySelector('#tt tr[data-sel="s:${key}#1"] td:nth-child(2)').click(); true`);
  await waitFor(`!!document.querySelector('#ti h3') && !!document.querySelector('#ti-formula')`, 5_000, "record pane");
  const s1 = steps[0];
  const pane = await cdp.eval(`({ parts: [...document.querySelectorAll('#ti-formula [data-part]')].map((n) => [n.dataset.part, Number(n.dataset.v)]),
    req: Object.fromEntries([...document.querySelectorAll('#ti [data-k]')].map((n) => [n.dataset.k, Number(n.dataset.v)])),
    tabs: document.querySelectorAll('#ti [role=tab]').length, extra: !!document.querySelector('#ti [data-cum]') || /会话累计|吞吐|TTFT/.test(document.querySelector('#ti').textContent),
    cols: [...document.querySelectorAll('#tt th[data-col]')].map((th) => th.dataset.col) })`);
  const sum = pane.parts.reduce((a, [, v]) => a + v, 0);
  const partsOk = pane.parts.length === 4 && pane.parts.every(([k, v]) => Math.abs(v - s1.cost_parts[k]) < 1e-12);
  const reqOk = ["input", "cache_read", "cache_write", "output"].every((k) => pane.req[k] === s1[k]) && Math.abs(pane.req.cost_usd - s1.cost_usd) < 1e-12;
  report("[traj] record pane: token × unit price per category sums to the step cost and equals the API",
    partsOk && Math.abs(sum - s1.cost_usd) < 1e-4 && reqOk, `Σ ${sum} vs ${s1.cost_usd} · ${JSON.stringify(pane.req)}`);
  report("[traj] the record pane is one scroll (no inner tabs, no 会话累计 / 吞吐) and the table keeps its three columns",
    pane.tabs === 0 && !pane.extra && pane.cols.length === 3, JSON.stringify({ tabs: pane.tabs, extra: pane.extra, cols: pane.cols }));
  await shot("traj-detail.png");
  const order = await cdp.eval(`[...document.querySelectorAll('#tt tbody tr[data-sel]')].map((tr) => tr.dataset.sel)`);
  const press = (k) => cdp.eval(`document.body.dispatchEvent(new KeyboardEvent('keydown', { key: '${k}', bubbles: true })); document.querySelector('#tt tr.sel')?.dataset.sel || ''`);
  const i1 = order.indexOf(`s:${key}#1`);
  const afterJ = await press("j"), afterK = await press("k");
  await press("Escape");
  await sleep(100);
  const closed = await cdp.eval(`({ pane: !!document.querySelector('#ti h3') && getComputedStyle(document.querySelector('#ti')).display !== 'none', cols: document.querySelectorAll('#tt th[data-col]').length })`);
  report("[traj] j/k move the selection to the adjacent rows; Esc closes the pane",
    afterJ === order[i1 + 1] && afterK === order[i1] && !closed.pane && closed.cols === 3, `${afterJ} · ${afterK} · ${JSON.stringify(closed)}`);
  await cdp.eval(`(() => { const q = document.querySelector('#t-q'); q.value = 'verify.sh'; q.dispatchEvent(new Event('input', { bubbles: true })); return true; })()`);
  await sleep(400);
  const found = await cdp.eval(`[...document.querySelectorAll('#tt tbody tr[data-sel]')].map((tr) => tr.dataset.sel)`);
  await cdp.eval(`(() => { const q = document.querySelector('#t-q'); q.value = ''; q.dispatchEvent(new Event('input', { bubbles: true })); return true; })()`);
  report("[traj] 搜索链路 keeps only matching records and their turn and step", found.length === 3 && found[0] === "t:2" && found[1] === `s:${key}#5` && found[2].startsWith(`i:${key}#5:`), found.join(" "));
  await sleep(300);
  await click('[data-tact="equal"]');
  const eq = await cdp.eval(`!!document.querySelector('.ov-axis.eq') && document.querySelector('[data-tact="equal"]').getAttribute('aria-pressed') === 'true'`);
  await click('[data-tact="real"]');
  report("[traj] 实际时长 / 等宽 switches the overview scale", eq);
  await click("#vt-usage");
  await waitFor(`!!document.querySelector('.sbars .col')`, 5_000, "usage bars");
  await click(`.sbars .col[data-goto="s:${key}#2"]`);
  const jumped = await waitFor(`!document.querySelector('#p-traj').hidden && document.querySelector('#tt tr.sel')?.dataset.sel`, 3_000, "bar jump").catch(() => "");
  report("[traj] clicking a 每步费用 bar opens that step in 链路", jumped === `s:${key}#2`, jumped);
  await shot("traj.png");
  // Family total follows a sub-agent's new usage, without a reload.
  const sub1File = join(home, ".claude/projects/-w-traj/traj-1/subagents/agent-trajsub1.jsonl");
  const before = (await apiJson(api, `/v1/sessions/${ek}`)).family.cost_usd;
  const rowV = `Number(document.querySelector('.row[data-key="${key}"] .row-cost')?.dataset.v)`;
  const row0 = await cdp.eval(rowV);
  const t0 = Date.now();
  appendFileSync(sub1File, line({ type: "assistant", uuid: "trajsub1-live", isSidechain: true, timestamp: iso(t0), message: { id: "m-trajsub1-live", model: "claude-haiku-4-5", stop_reason: "end_turn", usage: cuse([5, 400, 10000, 2000]), content: [{ type: "text", text: "再补一句。" }] } }));
  const seen = await waitFor(`${rowV} !== ${row0} && Number(document.querySelector('#sh-cost')?.dataset.v) !== ${before} && Date.now()`, 6_000, "family live").catch(() => 0);
  const after = (await apiJson(api, `/v1/sessions/${ek}`)).family.cost_usd;
  await click(`.node.fam:has(> .row[data-key="${key}"]) > .kids > .kh .kid-tog`);
  await waitFor(`!!document.querySelector('.row[data-key="${sub1}"] .row-cost')`, 3_000, "kid row").catch(() => {});
  const dom = await cdp.eval(`({ row: ${rowV}, head: Number(document.querySelector('#sh-cost').dataset.v), tip: document.querySelector('.row[data-key="${key}"] .row-cost').title, kid: Number(document.querySelector('.row[data-key="${sub1}"] .row-cost')?.dataset.v ?? -1) })`);
  const kidNow = (await apiJson(api, `/v1/sessions/${enc(sub1)}`)).usage.cost_usd;
  report("[traj] a sub-agent's new usage moves the parent's family total in the list and header within 3 s",
    !!seen && seen - t0 < 3_000 && after > before && Math.abs(dom.row - after) < 1e-9 && Math.abs(dom.head - after) < 1e-9 && /本会话 .* \+ 2 个子代理/.test(dom.tip),
    `${seen ? seen - t0 : "-"} ms · ${before} → ${after} · ${JSON.stringify(dom)}`);
  report("[traj] an unfolded sub-agent row keeps its own cost", Math.abs(dom.kid - kidNow) < 1e-9, `${dom.kid} vs ${kidNow}`);
  report("[traj] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
  await checkTrajNavigation();
}

// The 30-turn search fixture is longer than the viewport. Walk up across a turn boundary
// with the current row just below the sticky header, then navigate back via the detail pane.
async function checkTrajNavigation() {
  const key = "claude:search-target";
  await load(`${api}/demo?token=${TOKEN}&select=${enc(key)}&tab=traj`);
  await waitFor(`document.querySelectorAll('#tt .r-turn').length === 30`, 8_000, "long trajectory");
  await click('[data-tact="expand"]');
  await click('#tt tr[data-sel="s:claude:search-target#16"]');
  const nav = await cdp.eval(`(async () => {
    const frame = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    const el = s => document.querySelector(s);
    await frame();
    const wrap = el('#tt-wrap'), first = el('#tt tbody tr'), bar = el('.ov .b');
    wrap.scrollTop += el('#tt tr.sel').getBoundingClientRect().top - el('#tt th').getBoundingClientRect().bottom;
    const states = [];
    for (const key of ['k', 'ArrowUp', 'k', 'next', 'prev']) {
      if (key === 'next' || key === 'prev') el('[data-tact=' + key + ']').click();
      else document.body.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true }));
      await frame();
      const row = el('#tt tr.sel'), r = row.getBoundingClientRect();
      states.push({ id: row.dataset.sel, title: el('#ti h3').textContent, turn: el('.ov-turns .on')?.textContent,
        bar: el('.ov .b.on')?.dataset.sel || '', visible: r.top >= el('#tt th').getBoundingClientRect().bottom - .5 &&
          r.bottom <= el('#tt-wrap').getBoundingClientRect().bottom + .5 && document.querySelectorAll('#tt tr.sel').length === 1 });
    }
    return { stable: wrap.isConnected && first.isConnected && bar.isConnected, states };
  })()`);
  const step = `s:${key}#15`, reply = `i:${key}#15:0`;
  const ids = ["t:16", reply, step, reply, step], titles = ["第 16 轮", "回复", "第 15 步", "回复", "第 15 步"];
  report("[traj] navigation retains the table, rows and overview bars", nav.stable);
  report("[traj] selected row stays visible below the sticky header", nav.states.every((s) => s.visible));
  report("[traj] keyboard and detail controls move row, pane, turn and bar together across turns",
    nav.states.every((s, i) => s.id === ids[i] && s.title === titles[i] && s.turn === (i ? "第 15 轮" : "第 16 轮") && s.bar === (ids[i] === step ? step : "")));
  await click('[data-tact="collapse"]');
  await click(`.ov .b[data-sel="${step}"]`);
  report("[traj] overview click reveals a folded step", await cdp.eval(`document.querySelector('#tt tr.sel')?.dataset.sel === '${step}' && !!document.querySelector('#ti-formula')`));
  report("[traj] no navigation errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
  await viewport(390, 844, true);
  try {
    await load(`${api}/demo?token=${TOKEN}&select=${enc("claude:traj-1")}&tab=traj`);
    await waitFor(`!!document.querySelector('#tt tr.r-step')`, 8_000, "phone trajectory");
    await click("#tt tr.r-step td");
    const visible = await cdp.eval(`(async () => {
      const el = s => document.querySelector(s);
      for (const act of ['', 'prev', 'next', 'next']) {
        if (act) el('[data-tact=' + act + ']').click();
        await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
        const row = el('#tt tr.sel'), r = row.getBoundingClientRect(), pane = el('#ti').getBoundingClientRect();
        if (document.elementFromPoint(r.left + 8, r.top + r.height / 2)?.closest('tr') !== row ||
          r.bottom > pane.top + .5 || pane.bottom > innerHeight || !el('#ti h3')?.offsetHeight) return false;
      }
      return true;
    })()`);
    report("[traj] phone: selection and bottom detail pane remain visible together", visible && !cdp.errors.length);
  } finally { await viewport(1480, 920); }
}

async function runFts() {
  await until(async () => { const s = await apiJson(api, "/v1/stats"); return s.fts && !s.fts.indexing; }, 30_000, "fts index").catch(() => {});
  await load(`${api}/demo?token=${TOKEN}&view=search`);
  await waitFor(`!document.querySelector('#v-search').hidden`, 5_000, "search view");
  await cdp.eval(`document.querySelector('#s-q').focus(); true`);
  await cdp.send("Input.insertText", { text: SEARCH_WORD });
  await cdp.eval(`document.querySelector('#s-q').form.requestSubmit(); true`);
  const hit = await waitFor(`(() => { const h = document.querySelector('.hit[data-event]'); return h && { s: h.dataset.session, e: h.dataset.event, mark: h.querySelector('mark')?.textContent }; })()`, 8_000, "search hit").catch(() => null);
  const api_ = await apiJson(api, `/v1/search?q=${enc(SEARCH_WORD)}`);
  const want = api_.results[0];
  report("[search] hit shows a highlighted snippet in its session group",
    !!hit && hit.s === "claude:search-target" && hit.e === want?.hits[0]?.event && hit.mark === SEARCH_WORD, JSON.stringify(hit));
  report("[search] query is in the URL", (await cdp.eval("location.search")).includes(`sq=${enc(SEARCH_WORD).replace(/%20/g, "+")}`));
  await click(".hit[data-event]");
  // the list marks the selection on the next frame, so wait for both the timeline and the list to settle
  const at = await waitFor(`(() => { const n = document.querySelector('#timeline .hit-target[data-id="${hit?.e}"]'); if (!n || !document.querySelector('.row.sel')) return null;
    const r = n.getBoundingClientRect(), t = document.querySelector('#timeline').getBoundingClientRect();
    return { inView: r.top >= t.top - 1 && r.bottom <= t.bottom + 1, before: !!n.previousElementSibling?.dataset?.id, after: !!n.nextElementSibling?.dataset?.id,
      selected: document.querySelector('.row.sel')?.dataset.key, view: !document.querySelector('#app').hidden, url: location.search }; })()`, 8_000, "jump").catch(() => null);
  report("[search] clicking the hit opens the session, scrolls to the event and highlights it",
    !!at && at.inView && at.before && at.after && at.selected === "claude:search-target" && at.view && at.url.includes(`at=${hit?.e}`), JSON.stringify(at));
  await shot("search-jump.png");
  report("[search] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
}

// The view has to explain itself and say what state the index is in (ready / building / off).
async function runSearchHelp() {
  await load(`${api}/demo?token=${TOKEN}&view=search`);
  await waitFor(`!document.querySelector('#v-search').hidden && document.querySelector('#s-index').dataset.state === 'ready'`, 10_000, "index ready state");
  const help = await cdp.eval(`({ text: document.querySelector('#v-search .page-h').textContent, chips: [...document.querySelectorAll('.s-ex [data-example]')].map((c) => c.dataset.example),
    index: document.querySelector('#s-index').textContent })`);
  report("[search-help] the view says what it searches and how it differs from the sidebar search",
    help.text.includes("会话里说过的话") && help.text.includes("侧栏的搜索框") && help.text.includes("工具参数与工具输出"), help.text.slice(0, 80));
  report("[search-help] ready state names the index and its size", /全文索引已就绪 · \d+(\.\d+)? (KB|MB|GB)/.test(help.index), help.index);
  report("[search-help] two example queries are offered", help.chips.length === 2 && help.chips[1].startsWith('"'), help.chips.join(" | "));
  const home = await cdp.eval(`({ vis: !document.querySelector('#s-home').hidden, sec: document.querySelector('#h-sessions h2').textContent, rows: document.querySelectorAll('#h-sessions .hrow[data-open]').length,
    running: [...document.querySelectorAll('#h-sessions .hrow .age.work')].length, tries: document.querySelectorAll('#s-home .s-try').length,
    idx: document.querySelector('#h-index').textContent, syn: document.querySelector('#s-home .hsyn').textContent })`);
  const runningNow = (await apiJson(api, "/v1/sessions?q=s:work&limit=50")).length;
  report("[search-home] empty state lists what is running (or recent sessions) as clickable rows",
    home.vis && home.rows > 0 && (runningNow ? home.sec.includes("正在运行") && home.running > 0 : home.sec.includes("最近会话")), `${home.sec} · ${home.rows} rows · ${runningNow} running`);
  report("[search-home] empty state has the index card, several examples and the syntax cheat sheet",
    /已索引会话/.test(home.idx) && /索引大小/.test(home.idx) && home.tries >= 6 && home.syn.includes("-a") && home.syn.includes("h:claude") && home.syn.includes("since:7d"), `${home.tries} examples`);
  for (const [w, h, mobile] of [[1480, 920, false], [390, 844, true]]) {
    await viewport(w, h, mobile);
    for (const theme of ["dark", "light"]) {
      await scheme(theme);
      await sleep(200);
      const audit = await cdp.eval(`__e2e.audit('#v-search')`);
      report(`[search-home] ${w}px ${theme}: no overflow, no overlap, AA contrast`, !audit.overflow.length && !audit.overlap.length && !audit.contrast.length, [...audit.overflow, ...audit.overlap, ...audit.contrast].slice(0, 4).join(" | "));
      await shot(`search-home-${w}-${theme}.png`);
    }
  }
  await viewport(1480, 920);
  await scheme(null);
  await click('#h-sessions .hrow[data-open]');
  const opened = await waitFor(`!document.querySelector('#app').hidden && !!document.querySelector('.row.sel')`, 5_000, "open session").catch(() => false);
  report("[search-home] clicking a session row opens it", !!opened);
  await load(`${api}/demo?token=${TOKEN}&view=search`);
  await waitFor(`!document.querySelector('#s-home').hidden && document.querySelector('#s-index').dataset.state === 'ready'`, 10_000, "home again");
  await click('#s-home .s-try[data-filter="since:7d"]');
  const withFilter = await waitFor(`(() => { const st = document.querySelector('#s-status').textContent; return st && !st.startsWith('搜索中') && !st.startsWith('输入要找的词') ? { q: document.querySelector('#s-q').value, f: document.querySelector('#s-f').value } : null; })()`, 8_000, "try chip").catch(() => null);
  report("[search-home] clicking a \"试试这些\" example fills query and filter and runs the search", withFilter?.q === "refactor" && withFilter?.f === "since:7d", JSON.stringify(withFilter));
  await load(`${api}/demo?token=${TOKEN}&view=search`);
  await waitFor(`!document.querySelector('#h-recent').hidden`, 8_000, "recent searches").catch(() => {});
  const rec = await cdp.eval(`({ shown: !document.querySelector('#h-recent').hidden, text: document.querySelector('#h-recent').textContent })`);
  report("[search-home] recent searches are kept in this browser and listed", rec.shown && rec.text.includes("refactor"), rec.text.slice(0, 60));
  await click('#h-recent [data-clear-recent]');
  report("[search-home] \"清除\" empties the recent searches", await cdp.eval(`document.querySelector('#h-recent').hidden && !localStorage.getItem('uniflo.recentSearches') || document.querySelector('#h-recent').hidden`));
  await waitFor(`document.querySelector('#s-index').dataset.state === 'ready'`, 5_000).catch(() => {});
  await click('.s-ex [data-example]');
  const ran = await waitFor(`(() => { const q = document.querySelector('#s-q').value, st = document.querySelector('#s-status').textContent;
    return st && !st.startsWith('搜索中') && !st.startsWith('输入要找的词') ? { q, st, url: location.search } : null; })()`, 8_000, "example search").catch(() => null);
  report("[search-help] clicking an example fills the input and runs the search",
    !!ran && ran.q === help.chips[0] && ran.url.includes(`sq=${enc(help.chips[0])}`) && /个会话命中|没有找到/.test(ran.st + (await cdp.eval(`document.querySelector('#s-results').textContent`))), JSON.stringify(ran));
  await shot("search-help.png");

  // Building: stub /v1/stats so the progress, the "estimating" ETA and the switch to ready are deterministic.
  await cdp.eval(`window.__done = 0; const f1 = window.fetch; window.fetch = async (u, o) => { const r = await f1(u, o);
    if (!String(u).includes('/v1/stats')) return r;
    const j = await r.json(); window.__done += 20; const building = window.__done < 100;
    j.fts = { ...(j.fts || {}), indexing: building, progress: { done: Math.min(window.__done, 100), total: 100 } };
    return new Response(JSON.stringify(j), { status: 200, headers: { 'content-type': 'application/json' } }); }; true`);
  await cdp.eval(`document.querySelector('[data-view=sessions]').click(); true`);
  await sleep(100);
  await cdp.eval(`document.querySelector('[data-view=search]').click(); true`);
  const first = await waitFor(`document.querySelector('#s-index[data-state=building]')?.textContent`, 5_000, "building state").catch(() => "");
  report("[search-help] building state shows done/total and \"估算中\" before two samples", /20 \/ 100/.test(first) && first.includes("估算中") && first.includes("结果可能不全"), first.slice(0, 120));
  const eta = await waitFor(`(() => { const t = document.querySelector('#s-index[data-state=building]')?.textContent || ''; return /剩余时间约/.test(t) ? t : null; })()`, 12_000, "eta").catch(() => "");
  report("[search-help] ETA appears once the rate is known and the page refreshes by itself", /剩余时间约 \d+ (秒|分钟)/.test(eta), eta.slice(0, 120));
  await shot("search-building.png");
  const done = await waitFor(`document.querySelector('#s-index').dataset.state === 'ready' && document.querySelector('#s-index').textContent`, 15_000, "ready again").catch(() => "");
  report("[search-help] the notice turns into the ready line when the index finishes", done.includes("全文索引已就绪"), done);

  report("[search-help] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
  // Off (the page's own search self-check gets the expected 503 there): a daemon started with --no-fts.
  await load(`${noFtsApi}/demo?token=${TOKEN}&view=search`);
  await waitFor(`document.querySelector('#s-index').dataset.state === 'off'`, 10_000, "off state").catch(() => {});
  const off = await cdp.eval(`({ text: document.querySelector('#s-index').textContent, q: document.querySelector('#s-q').disabled, chip: document.querySelector('.s-ex .chip').disabled })`);
  report("[search-help] --no-fts daemon: says search is off and how to turn it on, and disables the form",
    off.text.includes("全文检索未启用") && off.text.includes("--no-fts") && off.text.includes("重启守护进程") && off.q && off.chip, off.text.slice(0, 120));
  await shot("search-off.png");
}

const METRICS = { sessions: (r) => r.sessions, prompts: (r) => r.prompts, tokens: (r) => r.input + r.output + r.cache_read + r.cache_write, cost: (r) => r.cost_usd || 0, steps: (r) => r.steps };
async function runInsights() {
  await load(`${api}/demo?token=${TOKEN}&view=insights`);
  await waitFor(`document.querySelectorAll('#i-heat rect[data-day]').length > 300 && document.querySelectorAll('#i-ranks li').length > 0`, 10_000, "insights");
  const since = await cdp.eval(`document.querySelector('#v-insights').dataset.since`);
  const tz = await cdp.eval(`Intl.DateTimeFormat().resolvedOptions().timeZone`);
  const q = (g, extra = "") => apiJson(api, `/v1/usage?group_by=${g}&since=${since}&tz=${enc(tz)}${extra}`);
  const [day, wh, wd, hr] = await Promise.all([q("day"), q("weekday_hour"), q("weekday"), q("hour")]);
  const cells = (sel, attr) => cdp.eval(`[...document.querySelectorAll('${sel}')].map((n) => [n.dataset.${attr}, Number(n.dataset.v)])`);
  const compare = (dom, rows, f) => { const m = new Map(rows.map((r) => [r.key, f(r)])); return dom.filter(([k, v]) => Math.abs((m.get(k) || 0) - v) > 1e-9).map(([k]) => k); };
  const nonzero = day.rows.filter((r) => r.key).length;
  for (const metric of ["sessions", "tokens"]) {
    if (metric !== "sessions") {
      await click(`#i-metric [data-metric="${metric}"]`);
      await waitFor(`location.search.includes('metric=${metric}')`, 3_000, metric);
      await sleep(200);
    }
    const heat = await cells("#i-heat rect[data-day]", "day");
    const badHeat = compare(heat, day.rows, METRICS[metric]);
    const activeDom = heat.filter(([, v]) => v > 0).length;
    report(`[insights] heatmap (${metric}) equals /v1/usage?group_by=day`, badHeat.length === 0 && activeDom === day.rows.filter((r) => METRICS[metric](r) > 0).length && nonzero >= 40,
      badHeat.slice(0, 5).join(" ") || `${activeDom} active days of ${heat.length}`);
    const badCells = compare(await cells("#i-punch rect[data-cell]", "cell"), wh.rows, METRICS[metric]);
    const badWd = compare(await cells("#i-punch rect[data-weekday]", "weekday"), wd.rows, METRICS[metric]);
    const badHr = compare(await cells("#i-punch rect[data-hour]", "hour"), hr.rows, METRICS[metric]);
    report(`[insights] weekday × hour (${metric}) equals weekday_hour, weekday and hour groups`, !badCells.length && !badWd.length && !badHr.length,
      [...badCells, ...badWd, ...badHr].slice(0, 5).join(" ") || `${wh.rows.length} cells`);
  }
  for (const rank of ["cost", "tokens"]) {
    if (rank !== "cost") {
      await click(`#i-rank [data-rank="${rank}"]`);
      await waitFor(`location.search.includes('rank=${rank}')`, 3_000, rank);
      await sleep(400);
    }
    const bad = [];
    for (const g of ["project", "model", "harness"]) {
      const r = await q(g, `&sort=${rank}&limit=5`);
      const want = r.rows.filter((x) => x.key !== "(other)").map((x) => `${x.key}=${METRICS[rank](x)}`);
      const got = await cdp.eval(`[...document.querySelectorAll('#i-ranks [data-dim="${g}"] li')].map((li) => li.dataset.key + '=' + Number(li.dataset.v))`);
      if (JSON.stringify(got) !== JSON.stringify(want)) bad.push(`${g}: ${got.join(",")} ≠ ${want.join(",")}`);
    }
    report(`[insights] top-5 rankings by ${rank} equal the grouped /v1/usage`, bad.length === 0, bad.join(" | "));
  }
  await shot("insights.png");
  report("[insights] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
}

async function runNotify() {
  await load(`${api}/demo?token=${TOKEN}`);
  await waitFor(`!!document.querySelector('.row[data-key="claude:notify2"]') && document.querySelector('#conn').dataset.state === 'live'`, 8_000, "list");
  await cdp.eval(`window.__notes = [];
    window.Notification = class { constructor(title, opts) { this.title = title; this.opts = opts; window.__notes.push(this); } close() {}
      static requestPermission() { window.Notification.permission = 'granted'; return Promise.resolve('granted'); } };
    window.Notification.permission = 'default';
    Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'hidden' }); true`);
  const notes = () => cdp.eval(`window.__notes.map((n) => n.title)`);
  const flip = async (file, key, id) => {
    appendFileSync(file, cu(`${id}-u`, Date.now(), "再跑一轮", "/w/notify"));
    await waitFor(`document.querySelector('.row[data-key="${key}"]')?.dataset.status === 'work'`, 4_000, `${key} work`);
    appendFileSync(file, ca(`${id}-a`, Date.now(), [{ type: "text", text: "好了。" }], "end_turn", "claude-sonnet-4-5"));
    await waitFor(`document.querySelector('.row[data-key="${key}"]')?.dataset.status === 'idle'`, 4_000, `${key} idle`);
    await sleep(400);
  };
  const n2 = join(home, ".claude/projects/-w-notify/notify2.jsonl"), n3 = join(home, ".claude/projects/-w-notify/notify3.jsonl");
  await flip(claudeFile, "claude:sess-1", "nt-a");
  report("[notify] off by default: no notification", (await notes()).length === 0);
  await click("#notify");
  await waitFor(`document.querySelector('#notify').getAttribute('aria-pressed') === 'true'`, 3_000, "notify on");
  await flip(claudeFile, "claude:sess-1", "nt-b");
  await flip(claudeFile, "claude:sess-1", "nt-c");
  await flip(n2, "claude:notify2", "nt-d");
  const got = await notes();
  report("[notify] one per session within 30 s, titled with the session title", JSON.stringify(got) === JSON.stringify(["网关新增 /demo 演示页", "通知测试 notify2"]), got.join(" | "));
  const icon = await cdp.eval(`window.__notes[0]?.opts.icon.startsWith('data:image/svg+xml') && window.__notes[0].opts.body.includes('用时')`);
  report("[notify] carries the harness icon and the turn duration", icon);
  await cdp.eval(`window.__notes[1].onclick(); true`);
  const opened = await waitFor(`document.querySelector('.row.sel')?.dataset.key === 'claude:notify2' && location.search.includes('select=claude:notify2')`, 3_000, "click opens").catch(() => false);
  report("[notify] clicking the notification opens that session", !!opened);
  await click("#notify");
  await flip(n3, "claude:notify3", "nt-e");
  report("[notify] switched off: no further notifications", (await notes()).length === 2);
  report("[notify] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
}

const openCombo = async (id) => {
  await click(`#${id} + .ts-wrapper .ts-control`);
  await waitFor(`document.querySelector('#${id}').tomselect.isOpen`, 3_000, `${id} open`);
};
const comboRows = (id) => cdp.eval(`[...document.querySelector('#${id}').tomselect.dropdown.querySelectorAll('.option')].map((o) => ({ v: o.dataset.value, name: o.querySelector('.h-name')?.textContent, sub: o.querySelector('.c-sub')?.textContent || '', sessions: o.querySelector('.h-count')?.textContent, cost: o.querySelector('.h-cost')?.textContent, icon: !!o.querySelector('svg.hi, .hi') }))`);
const typeInto = async (text) => { await cdp.send("Input.insertText", { text }); await sleep(150); };
const dayStr = (d) => `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
async function runUsageControls() {
  const tz = Intl.DateTimeFormat().resolvedOptions().timeZone;
  const since = dayStr(new Date(Date.now() - 29 * 86400_000));
  const api30 = (g, extra = "") => apiJson(api, `/v1/usage?group_by=${g}&since=${since}&tz=${enc(tz)}${extra}`);
  const money = (v) => (v == null ? "—" : v === 0 ? "$0.00" : v < 0.01 ? "<$0.01" : "$" + v.toLocaleString("en-US", { minimumFractionDigits: v >= 1000 ? 0 : 2, maximumFractionDigits: v >= 1000 ? 0 : 2 }));
  const costOrder = (rows) => rows.filter((r) => r.key).sort((a, b) => (b.cost_usd ?? -1) - (a.cost_usd ?? -1) || b.sessions - a.sessions);
  await scheme(null);
  await viewport(1480, 920);
  await load(`${api}/demo?token=${TOKEN}&view=usage&range=30d`);
  await waitFor(`!!document.querySelector('#v-usage').dataset.query && !document.querySelector('#v-usage').hidden && ['u-h','u-m','u-p'].every((i) => document.querySelector('#' + i).tomselect.options[''] && Object.keys(document.querySelector('#' + i).tomselect.options).length > 1)`, 10_000, "usage filters");
  const native = await cdp.eval(`[...document.querySelectorAll('#v-usage select, #v-usage input[type=date], #v-usage input[type=time], #v-usage input[type=checkbox], #v-usage input[type=number], #v-usage input[type=range]')].filter((n) => { const r = n.getBoundingClientRect(); return r.width > 2 && r.height > 2; }).map((n) => n.id || n.type)`);
  const wrappers = await cdp.eval(`['u-h','u-m','u-p'].map((i) => !!document.querySelector('#' + i + ' + .ts-wrapper.combo'))`);
  report("[usage-ui] filters are Tom Select combos; no visible native select or date input", native.length === 0 && wrappers.every(Boolean), `native=${native.join(",") || "none"} wrappers=${wrappers}`);

  // harness: options ranked by cost with icon, sessions and cost
  const hApi = costOrder((await api30("harness")).rows);
  await openCombo("u-h");
  const hRows = await comboRows("u-h");
  const hGood = hRows.length === hApi.length + 1 && hRows[0].v === "" && hRows[0].name === "全部 harness"
    && hApi.every((r, i) => hRows[i + 1].v === r.key && hRows[i + 1].sessions === String(r.sessions) && hRows[i + 1].cost === money(r.cost_usd) && hRows[i + 1].icon);
  report("[usage-ui] harness options: brand icon, sessions and cost for the range, sorted by cost", hGood, hRows.slice(0, 4).map((r) => `${r.v}:${r.sessions}/${r.cost}`).join(" "));
  await shot("usage-ui-harness-open.png");
  await typeInto("claud");
  const hNarrow = (await comboRows("u-h")).map((r) => r.v);
  report("[usage-ui] typing narrows the harness options", hNarrow.length >= 1 && hNarrow.includes("claude") && hNarrow.length < hApi.length, hNarrow.join(","));
  await cdp.eval(`document.querySelector('#u-h').tomselect.dropdown.querySelector('.option[data-value="claude"]').click(); true`);
  await waitFor(`location.search.includes('uh=claude') && document.querySelector('#v-usage').dataset.query.includes('q=h%3Aclaude')`, 5_000, "harness chosen");
  const claudeTotals = (await api30("model", "&q=h:claude")).totals, allTotals = (await api30("model")).totals;
  await usageAgrees("harness = claude");
  report("[usage-ui] choosing a harness moves the KPI totals to that harness", claudeTotals.sessions < allTotals.sessions && claudeTotals.sessions > 0, `claude ${claudeTotals.sessions} < all ${allTotals.sessions} sessions`);

  // model
  await openCombo("u-m");
  const mRows = await comboRows("u-m");
  await typeInto("opus");
  const mNarrow = (await comboRows("u-m")).map((r) => r.v);
  report("[usage-ui] model options list every model with cost; typing narrows", mRows.length > 2 && mRows.every((r) => r.cost) && mNarrow.length >= 1 && mNarrow.every((v) => v.includes("opus")), `${mRows.length} options · ${mNarrow.join(",")}`);
  await cdp.eval(`document.querySelector('#u-m').tomselect.dropdown.querySelector('.option[data-value="claude-opus-4-5"]').click(); true`);
  await waitFor(`document.querySelector('#v-usage').dataset.query.includes('model=claude-opus-4-5')`, 5_000, "model chosen");
  await usageAgrees("claude + opus");
  // reset both through the "全部" rows
  await openCombo("u-m");
  await cdp.eval(`document.querySelector('#u-m').tomselect.dropdown.querySelector('.option[data-value=""]').click(); true`);
  await openCombo("u-h");
  await cdp.eval(`document.querySelector('#u-h').tomselect.dropdown.querySelector('.option[data-value=""]').click(); true`);
  await waitFor(`!location.search.includes('uh=') && !location.search.includes('um=') && !document.querySelector('#v-usage').dataset.query.includes('model=')`, 5_000, "reset");
  report("[usage-ui] the 全部 rows reset the filters (URL and data)", true);

  // projects: same basename, different paths
  const pApi = costOrder((await api30("project")).rows);
  await openCombo("u-p");
  const pRows = await comboRows("u-p");
  const webs = pRows.filter((r) => r.name === "web");
  report("[usage-ui] same-named projects appear once each and differ by path", webs.length >= 2 && new Set(webs.map((r) => r.sub)).size === webs.length && webs.some((r) => r.sub === "/w/alpha/web") && webs.some((r) => r.sub === "/w/beta/web") && pRows.length === new Set(pRows.map((r) => r.v)).size && pRows.length === pApi.length + 1, JSON.stringify(webs.map((r) => r.sub)));
  await shot("usage-ui-project-open.png");
  await typeInto("beta");
  const pNarrow = (await comboRows("u-p")).map((r) => r.v);
  report("[usage-ui] project search matches the path", pNarrow.includes("/w/beta/web") && pNarrow.length < pApi.length && pNarrow.every((v) => v.includes("beta")), pNarrow.join(","));
  await cdp.eval(`document.querySelector('#u-p').tomselect.dropdown.querySelector('.option[data-value="/w/beta/web"]').click(); true`);
  await waitFor(`document.querySelector('#v-usage').dataset.query.includes('under=%2Fw%2Fbeta%2Fweb')`, 5_000, "project chosen");
  const { table } = await usageAgrees("project = /w/beta/web");
  const betaSessions = (await api30("model", "&under=%2Fw%2Fbeta%2Fweb")).totals.sessions;
  report("[usage-ui] choosing a project scopes the KPI totals to its three sessions", betaSessions === 3 && table.totals.sessions === 3, `${betaSessions} sessions`);
  await cdp.eval(`document.querySelector('#u-p').tomselect.setValue('', false); true`);
  await waitFor(`!location.search.includes('up=')`, 5_000, "project reset");

  // keyboard: arrow + enter picks an option
  await openCombo("u-h");
  await cdp.send("Input.dispatchKeyEvent", { type: "keyDown", key: "ArrowDown", code: "ArrowDown", windowsVirtualKeyCode: 40 });
  await cdp.send("Input.dispatchKeyEvent", { type: "keyUp", key: "ArrowDown", code: "ArrowDown", windowsVirtualKeyCode: 40 });
  await cdp.send("Input.dispatchKeyEvent", { type: "keyDown", key: "Enter", code: "Enter", windowsVirtualKeyCode: 13, text: "\r" });
  await cdp.send("Input.dispatchKeyEvent", { type: "keyUp", key: "Enter", code: "Enter", windowsVirtualKeyCode: 13 });
  await waitFor(`/[?&]uh=/.test(location.search)`, 3_000, "keyboard pick").catch(() => {});
  const kb = await cdp.eval(`new URLSearchParams(location.search).get('uh')`);
  report("[usage-ui] keyboard navigation picks an option", !!kb, `uh=${kb}`);
  await cdp.eval(`document.querySelector('#u-h').tomselect.setValue('', false); true`);
  await waitFor(`!location.search.includes('uh=')`, 5_000, "harness reset");

  // date range
  await click('#u-range [data-range="custom"]');
  await waitFor(`!!document.querySelector('.air-datepicker.-active-')`, 3_000, "date picker opens");
  await click("#v-usage h1");
  await waitFor(`!document.querySelector('.air-datepicker.-active-')`, 3_000, "date picker closes on outside click");
  await click("#u-dates");
  await waitFor(`!!document.querySelector('.air-datepicker.-active-')`, 3_000, "date picker reopens on input click");
  report("[usage-ui] date picker closes on outside click and reopens on input click", true);
  const cells = await cdp.eval(`[...document.querySelectorAll('.air-datepicker.-active- .air-datepicker-cell.-day-:not(.-disabled-):not(.-other-month-)')].map((c) => c.dataset.year + '-' + String(+c.dataset.month + 1).padStart(2, '0') + '-' + String(c.dataset.date).padStart(2, '0'))`);
  const a = cells[0], b = cells[Math.min(cells.length - 1, 3)];
  await shot("usage-ui-date-open.png");
  for (const d of [a, b]) await cdp.eval(`(() => { const [y, m, dd] = '${d}'.split('-').map(Number); const c = [...document.querySelectorAll('.air-datepicker.-active- .air-datepicker-cell.-day-')].find((n) => +n.dataset.year === y && +n.dataset.month === m - 1 && +n.dataset.date === dd && !n.classList.contains('-other-month-')); c.click(); return true; })()`);
  const [from, to] = [a, b].sort();
  await waitFor(`location.search.includes('range=custom') && location.search.includes('from=${from}') && location.search.includes('to=${to}')`, 5_000, "range in URL");
  const until1 = dayStr(new Date(new Date(to + "T00:00:00").getTime() + 86400_000 + 3600_000));
  await waitFor(`document.querySelector('#v-usage').dataset.query.includes('since=${from}') && document.querySelector('#v-usage').dataset.query.includes('until=${until1}')`, 5_000, "range in query");
  await usageAgrees(`custom ${from}..${to}`);
  const shown = await cdp.eval(`document.querySelector('#u-dates').value`);
  report("[usage-ui] date picker applies a start-end range to URL, query and input", shown === `${from} 至 ${to}` && !(await cdp.eval(`!!document.querySelector('.air-datepicker.-active-')`)), shown);
  const noDate = await cdp.eval(`document.querySelectorAll('#v-usage input[type=date]').length`);
  report("[usage-ui] no native date input remains", noDate === 0);
  report("[usage-ui] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));

  // Evidence screenshots: dropdown and picker open, both themes, wide and narrow
  for (const [w, h, mobile] of [[1480, 920, false], [390, 844, true]]) {
    await viewport(w, h, mobile);
    for (const theme of ["dark", "light"]) {
      await scheme(theme);
      await load(`${api}/demo?token=${TOKEN}&view=usage&range=30d`);
      await waitFor(`!!document.querySelector('#v-usage').dataset.query && Object.keys(document.querySelector('#u-p').tomselect.options).length > 1`, 10_000, "usage ready");
      await sleep(400);
      await openCombo("u-p");
      await sleep(250);
      await shot(`usage-${w}-${theme}-project.png`);
      await cdp.eval(`document.querySelector('#u-p').tomselect.close(); true`);
      await click('#u-range [data-range="custom"]');
      await waitFor(`!!document.querySelector('.air-datepicker.-active-')`, 3_000, "picker");
      await sleep(400);
      await shot(`usage-${w}-${theme}-date.png`);
    }
  }
  await viewport(1480, 920);
  await scheme(null);
}

async function runManage() {
  // Keep `busy` inside its working window however long the earlier steps took.
  appendFileSync(join(home, ".claude/projects/-w-clean/busy.jsonl"), cu("busy-u2", Date.now(), "还在迁移", "/w/clean"));
  await load(`${api}/demo?token=${TOKEN}&view=manage&mq=${enc("in:/w/clean")}`);
  await waitFor(`document.querySelector('#m-table tr[data-key="claude:cleanme"]')?.dataset.eligible === 'true' && document.querySelector('#m-table tr[data-key="claude:busy"]')?.dataset.eligible === 'false'`, 10_000, "manage list");
  const row = await cdp.eval(`(() => { const r = document.querySelector('#m-table tr[data-key="claude:cleanme"]'); const b = document.querySelector('#m-table tr[data-key="claude:busy"]');
    return { size: Number(r.querySelector('[data-k=bytes]').dataset.v), sizeText: r.querySelector('[data-k=bytes]').textContent, busy: b.querySelector('[data-k=eligible]').textContent.trim() }; })()`);
  report("[manage] list shows each session's size and whether it can be cleaned", row.size > 0 && row.busy === "会话运行中", `${row.sizeText} · busy: ${row.busy}`);
  await click('[data-pick="claude:cleanme"]');
  const partial = await cdp.eval(`(() => { const all = [...document.querySelectorAll('#m-table input[type=checkbox]')], p = document.querySelector('#m-pickall');
    return { n: all.length, custom: all.every((c) => c.classList.contains('cb') && getComputedStyle(c).appearance === 'none'), one: document.querySelector('[data-pick="claude:cleanme"]').checked && !document.querySelector('[data-pick="claude:busy"]').checked,
      indeterminate: p.indeterminate, checked: p.checked }; })()`);
  report("[manage] checkboxes use the component style and select-all turns indeterminate on a partial pick", partial.n >= 3 && partial.custom && partial.one && partial.indeterminate && !partial.checked, JSON.stringify(partial));
  await click('[data-pick="claude:busy"]');
  await click("#m-plan");
  await sleep(300);
  const toasts = await cdp.eval(`[...document.querySelectorAll('#toasts > *')].map((n) => n.textContent).join(' | ')`);
  if (toasts) console.log("  toasts:", toasts);
  const plan = await waitFor(`(() => { if (document.querySelector('#m-review').hidden || !document.querySelector('#m-plan-kpis')) return null;
    return { freed: Number(document.querySelector('#m-plan-kpis [data-k=freed_bytes]').dataset.v), archive: Number(document.querySelector('#m-plan-kpis [data-k=archive_bytes]').dataset.v),
      reason: document.querySelector('#m-no [data-key="claude:busy"] [data-reason]')?.textContent, ok: [...document.querySelectorAll('#m-ok [data-key]')].map((n) => n.dataset.key) }; })()`, 5_000, "review").catch(() => null);
  report("[manage] review shows space to free, archive size and why the running session is excluded",
    !!plan && plan.freed === row.size && plan.archive > 0 && plan.reason === "会话运行中" && JSON.stringify(plan.ok) === '["claude:cleanme"]', JSON.stringify(plan));
  await shot("manage-review.png");
  await click("#m-exec");
  const res = await waitFor(`(() => { const a = [...document.querySelectorAll('#m-ok [data-status]')].map((n) => n.closest('[data-key]').dataset.key + '=' + n.dataset.status); return a.length && a; })()`, 10_000, "execute").catch(() => []);
  const moved = readdirSync(trash).length > 0 && !existsSync(join(home, ".claude/projects/-w-clean/cleanme.jsonl"));
  report("[manage] execution reports each session; source moved into the injected trash", JSON.stringify(res) === '["claude:cleanme=archived"]' && moved, res.join(" "));
  await shot("manage-result.png");
  await click("#m-done");
  const badge = await waitFor(`document.querySelector('#m-table tr[data-key="claude:cleanme"] .tag.acc')?.textContent`, 8_000, "archived badge").catch(() => "");
  await click('#nav [data-view="sessions"]');
  const listBadge = await waitFor(`document.querySelector('.row[data-key="claude:cleanme"] .tag')?.textContent`, 8_000, "list badge").catch(() => "");
  report("[manage] cleaned session carries the archived badge in both lists", badge === "已归档" && listBadge === "已归档", `${badge} / ${listBadge}`);
  await click('#nav [data-view="manage"]');
  await click('[data-mtab="archive"]');
  const inArchive = await waitFor(`!!document.querySelector('#m-arch-table tr[data-key="claude:cleanme"]')`, 5_000, "archive tab").catch(() => false);
  report("[manage] archive tab lists the archived session", !!inArchive);
  await shot("manage-archive.png");
  await click('[data-del="claude:cleanme"]');
  await click('[data-del="claude:cleanme"]');
  const gone = await waitFor(`!document.querySelector('#m-arch-table tr[data-key="claude:cleanme"]')`, 5_000, "delete").catch(() => false);
  const arch = await apiJson(api, "/v1/archive");
  report("[manage] deleting an archive (confirmed twice) removes it", !!gone && !arch.archives.some((a) => a.key === "claude:cleanme"));
  report("[manage] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
}

async function runReadOnly() {
  const health = await apiJson(roApi, "/v1/health");
  await load(`${roApi}/demo?token=${TOKEN}&view=manage`);
  const ro = await waitFor(`(() => { if (document.querySelector('#m-ro').hidden || !document.querySelector('#m-table tr[data-key]')) return null;
    return { checkboxes: document.querySelectorAll('#m-table input[type=checkbox]').length, plan: !!document.querySelector('#m-plan')?.offsetParent, selall: !!document.querySelector('#m-selall')?.offsetParent,
      note: document.querySelector('#m-ro').textContent.includes('--read-only') }; })()`, 10_000, "read-only notice").catch(() => null);
  await shot("readonly-manage.png");
  await click('[data-mtab="archive"]');
  await sleep(500);
  const del = await cdp.eval(`document.querySelectorAll('[data-del]').length`);
  await load(`${roApi}/demo?token=${TOKEN}&select=${enc("claude:ro-1")}`);
  await waitFor(`!!document.querySelector('#resume-btn')`, 8_000, "ro detail");
  await click("#resume-btn");
  await waitFor(`!document.querySelector('#menu').hidden`, 3_000, "ro menu").catch(() => {});
  const head = await cdp.eval(`({ clean: !!document.querySelector('#clean-btn'), term: document.querySelectorAll('#menu [data-act="open-term"]').length, composerHidden: !!document.querySelector('#chat-composer')?.hidden })`);
  report("[read-only] write controls are hidden with an explanation", health.read_only === true && !!ro && ro.checkboxes === 0 && !ro.plan && !ro.selall && ro.note && del === 0 && !head.clean && head.term === 0 && head.composerHidden,
    JSON.stringify({ ...ro, del, ...head }));
  report("[read-only] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
}

// ?redact is for screen recording: no session title or working directory is readable on any view.
async function runRedact() {
  const list = await apiJson(api, "/v1/sessions?limit=500");
  const titles = [...new Set(list.map((s) => s.title).filter((t) => t && t.length >= 4))];
  const dirs = [...new Set(list.map((s) => s.cwd).filter(Boolean))];
  // a directory named like a harness (/w/claude) would flag the harness tag, which is not private
  const harnesses = new Set(list.map((s) => s.harness));
  const bases = [...new Set(dirs.map((d) => d.split("/").filter(Boolean).pop()))].filter((b) => !harnesses.has(b));
  const leaksOnPage = `((titles, dirs, bases) => {
    bases = new Set(bases);
    const out = new Set();
    const walk = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
    for (let n; (n = walk.nextNode()); ) {
      const t = n.textContent.trim(), el = n.parentElement;
      if (!t || !el.getClientRects().length) continue;
      if (!titles.some((x) => t.includes(x)) && !dirs.some((d) => t.includes(d)) && !bases.has(t)) continue;
      let blurred = false;
      for (let e = el; e && !blurred; e = e.parentElement) blurred = getComputedStyle(e).filter.includes('blur');
      if (!blurred) out.add(el.tagName.toLowerCase() + (el.className ? '.' + String(el.className).trim().split(/\\s+/).join('.') : '') + ' in #' + (el.closest('[id]')?.id || 'body'));
    }
    return [...out];
  })(${JSON.stringify(titles)}, ${JSON.stringify(dirs)}, ${JSON.stringify(bases)})`;
  const views = [
    ["sessions", `select=${enc(list[0].key)}`, "#timeline [data-id]"],
    ["search home", "view=search", "#h-sessions .hrow"],
    ["search hits", `view=search&sq=${enc(SEARCH_WORD)}`, ".hit[data-event]"],
    ["manage", "view=manage", "#m-table tr[data-key]"],
    ["usage by project", "view=usage&group=project", "#u-table tbody tr"],
    ["usage by directory", "view=usage&group=dir", "#u-table tbody tr"],
    ["insights", "view=insights", "#i-ranks li"],
  ];
  const leaks = [];
  for (const [name, q, ready] of views) {
    await load(`${api}/demo?token=${TOKEN}&redact&${q}`);
    await waitFor(`!!document.querySelector(${JSON.stringify(ready)})`, 10_000, name);
    await sleep(300);
    const bad = await cdp.eval(leaksOnPage);
    if (bad.length) leaks.push(`${name}: ${bad.join(", ")}`);
    await shot(`redact-${name.replace(/ /g, "-")}.png`);
  }
  report("[redact] session titles and directories are blurred on every view", titles.length > 0 && leaks.length === 0, leaks.join(" | ") || `${views.length} views, ${titles.length} titles, ${dirs.length} dirs`);
  report("[redact] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
}

// API explorer: every route in docs/api.md is listed; read routes answer from the daemon and render as
// a tree whose raw JSON equals a direct request; write routes are never sent; the live stream shows
// envelopes; the rail's bottom buttons carry text labels.
async function runApi() {
  await viewport(1480, 920);
  await scheme("dark");
  await load(`${api}/demo?token=${TOKEN}&view=api`);
  await waitFor(`document.querySelectorAll('#a-list [data-ep]').length > 20`, 8_000, "api list");
  const paths = await cdp.eval(`[...document.querySelectorAll('#a-list [data-ep] .pth')].map((n) => n.textContent)`);
  const doc = readFileSync(join(ROOT, "docs/api.md"), "utf8");
  const routes = [...new Set([...doc.matchAll(/^\| `(?:GET|POST|DELETE) (\/[^`?\s]*)/gm)].map((m) => m[1]))].filter((r) => r !== "/demo");
  const missing = routes.filter((r) => !paths.includes(r));
  report("[api] every route in docs/api.md is listed", routes.length > 20 && missing.length === 0, missing.join(", ") || `${routes.length} documented, ${paths.length} listed`);
  const labels = await cdp.eval(`["#open-palette", "#notify", "#theme"].map((s) => document.querySelector(s + " > span")?.textContent || "")`);
  report("[api] rail buttons carry text labels", labels.join() === "命令,通知,主题", labels.join());
  const send = async (ep, set = {}) => {
    await click(`#a-list [data-ep="${ep}"]`);
    await waitFor(`!!document.querySelector('#a-req [data-p], #a-req .a-noparam') && document.querySelector('#a-req h2')?.textContent.length > 0`, 4_000, `${ep} form`);
    for (const [k, v] of Object.entries(set)) {
      await cdp.eval(`(() => { const i = document.querySelector('#a-req input[data-p="${k}"]'); i.value = ${JSON.stringify(v)}; i.dispatchEvent(new Event("input", { bubbles: true })); return true; })()`);
    }
    await click("#a-send");
    await waitFor(`!!document.querySelector('#a-res .a-st')`, 8_000, `${ep} response`);
    return cdp.eval(`document.querySelector('#a-res .a-st').textContent`);
  };
  const raw = async () => {
    await click('#a-tab [data-atab="raw"]');
    const text = await cdp.eval(`document.querySelector('#a-res pre.a-raw')?.textContent || ""`);
    await click('#a-tab [data-atab="tree"]');
    return JSON.parse(text);
  };
  let st = await send("health");
  const tree = await cdp.eval(`document.querySelector('#a-res .jt')?.textContent || ""`);
  report("[api] health answers 200 and renders as a tree", st.startsWith("200") && tree.includes("version"), st);
  st = await send("search", { q: SEARCH_WORD });
  const mine = await raw(), direct = await apiJson(api, `/v1/search?q=${enc(SEARCH_WORD)}`);
  report("[api] search output equals a direct request", st.startsWith("200") && mine.total === direct.total && JSON.stringify(mine.results?.map((x) => x.session)) === JSON.stringify(direct.results?.map((x) => x.session)), `${st} · total ${mine.total}/${direct.total}`);
  await sleep(700);
  await shot("api-search-dark.png");
  st = await send("events");
  const url = await cdp.eval(`document.querySelector('#a-url').textContent`);
  report("[api] path parameters default to a real session and are encoded", st.startsWith("200") && /\/v1\/sessions\/[^/{}]+%3A[^/]+\/events/.test(url), `${st} · ${url.replace(/\?.*/, "")}`);
  const snips = [];
  for (const k of ["curl", "js", "rust"]) {
    await click(`#a-snip [data-snip="${k}"]`);
    snips.push(await cdp.eval(`document.querySelector('#a-code').textContent`));
  }
  report("[api] curl, JavaScript and Rust snippets follow the form", snips[0].startsWith("curl") && snips[1].includes("fetch(") && snips[2].includes("client.events("), snips.map((x) => x.split("\n")[0].slice(0, 40)).join(" | "));
  const before = await apiJson(api, "/v1/archive");
  await click('#a-list [data-ep="archive-delete"]');
  const blocked = await cdp.eval(`!document.querySelector('#a-send') && !!document.querySelector('#a-req .btn[disabled]') && !!document.querySelector('#a-req .notice.warn')`);
  st = await send("cleanup-plan");
  const plan = await raw();
  const after = await apiJson(api, "/v1/archive");
  report("[api] write routes are shown but not sent; the cleanup plan only plans", blocked && st.startsWith("200") && !!plan.plan_id && after.archives.length === before.archives.length, `${st} · plan ${plan.plan_id ? "ok" : "missing"}`);
  await click('#a-list [data-ep="sse"]');
  await click("#a-send");
  await waitFor(`[...document.querySelectorAll('#a-log summary .mth')].some((n) => n.textContent === "hello")`, 8_000, "sse hello");
  await click('#a-log details summary');
  const envTree = await cdp.eval(`document.querySelector('#a-log details[open] .jt')?.textContent || ""`);
  report("[api] the live stream lists envelopes and expands them", envTree.includes("seq"), envTree.slice(0, 60));
  await sleep(700);
  await shot("api-stream-dark.png");
  await click("#a-send");
  await scheme("light");
  await click('#a-list [data-ep="usage"]');
  await send("usage");
  await sleep(700);
  await shot("api-usage-light.png");
  await cdp.eval(`document.querySelector("#v-api").scrollTop = 0; true`);
  await sleep(150);
  await shot("api-form-light.png");
  await scheme("dark");
  report("[api] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
}

// Console chrome added with the redesign: session tab keys, command palette, diagnostics drawer, theme
// switch, insights scope filters and detail card, whole-row selection in manage.
async function runDesign() {
  const key = "claude:proj-0", dir = join(SHOTS, "visual");
  mkdirSync(dir, { recursive: true });
  await viewport(1480, 920);
  await scheme("dark");
  await load(`${api}/demo?token=${TOKEN}&select=${enc(key)}`);
  await waitFor(`document.querySelectorAll('#timeline [data-id]').length > 3 && !!document.querySelector('#vtabs')`, 8_000, "detail");
  // ] / [ cycle the session tabs, arrows move inside the tab bar; 子代理 is skipped without sub-agents.
  const key1 = (k) => cdp.eval(`document.body.dispatchEvent(new KeyboardEvent('keydown', { key: '${k}', bubbles: true })); document.querySelector('#vtabs [aria-selected=true]')?.dataset.tab`);
  const cyc = [await key1("]"), await key1("]"), await key1("]"), await key1("[")];
  await cdp.eval(`document.querySelector('#vt-usage').focus(); document.querySelector('#vt-usage').dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true })); true`);
  const arrow = await cdp.eval(`({ tab: document.querySelector('#vtabs [aria-selected=true]')?.dataset.tab, focus: document.activeElement?.id, subs: document.querySelector('#vt-subs').hidden })`);
  await click("#vt-chat");
  report("[design] ] / [ cycle the session tabs; arrows move within the tab bar",
    JSON.stringify(cyc) === '["traj","usage","info","usage"]' && arrow.tab === "info" && arrow.focus === "vt-info" && arrow.subs, JSON.stringify({ cyc, arrow }));
  // ⌘K opens the palette; typing filters; Enter runs the first match.
  await cdp.eval(`(document.activeElement || document.body).dispatchEvent(new KeyboardEvent('keydown', { key: 'k', metaKey: true, bubbles: true })); true`);
  const pal = await waitFor(`!document.querySelector('#palette').hidden && document.activeElement?.id === 'pal-q' && document.querySelectorAll('#pal-list .pal-item').length`, 3_000, "palette").catch(() => 0);
  await cdp.eval(`const q = document.querySelector('#pal-q'); q.value = '用量'; q.dispatchEvent(new Event('input')); true`);
  await sleep(100);
  await shot(join("visual", "design-palette-1480-dark.png"));
  await cdp.eval(`document.querySelector('#pal-q').dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })); true`);
  const went = await waitFor(`document.querySelector('#palette').hidden && location.search.includes('view=usage') && !document.querySelector('#v-usage').hidden`, 3_000, "palette run").catch(() => false);
  report("[design] ⌘K palette lists views, actions and sessions; Enter runs the match", pal > 5 && !!went, `${pal} items`);
  // Connection pill opens the diagnostics drawer with the self-check; Esc closes it.
  await click("#conn");
  const drawer = await waitFor(`document.querySelector('#diag').classList.contains('in') && !document.querySelector('#scrim').hidden && document.querySelectorAll('#diag [data-check]').length`, 3_000, "drawer").catch(() => 0);
  await sleep(300);
  await shot(join("visual", "design-diag-1480-dark.png"));
  await cdp.eval(`(document.activeElement || document.body).dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true })); true`);
  const shut = await waitFor(`!document.querySelector('#diag').classList.contains('in') && document.querySelector('#scrim').hidden && document.querySelector('#diag').inert`, 3_000, "drawer closed").catch(() => false);
  report("[design] connection pill opens the diagnostics drawer; Esc closes it", drawer >= 10 && !!shut, `${drawer} checks`);
  // Theme: system → light → dark → system, stored across reloads.
  const seq = [];
  for (let i = 0; i < 3; i++) { await click("#theme"); seq.push(await cdp.eval(`(document.documentElement.dataset.scheme || 'auto') + ':' + getComputedStyle(document.body).backgroundColor`)); }
  await click("#theme");
  await cdp.send("Page.reload");
  await waitFor(`document.readyState === 'complete'`, 5_000, "reload");
  const kept = await cdp.eval(`document.documentElement.dataset.scheme || 'auto'`);
  await click("#theme"); await click("#theme");
  report("[design] theme button cycles system → light → dark and survives a reload",
    seq[0].startsWith("light:rgb(255, 255, 255)") && seq[1].startsWith("dark:rgb(15, 15, 17)") && seq[2].startsWith("auto:") && kept === "light", `${seq.join(" | ")} · after reload ${kept}`);
  // Insights: a ranked harness scopes every card; the busiest day opens the detail card.
  await load(`${api}/demo?token=${TOKEN}&view=insights`);
  await waitFor(`document.querySelectorAll('#i-heat rect[data-day]').length > 300 && document.querySelectorAll('#i-ranks li').length > 2`, 10_000, "insights");
  const since = await cdp.eval(`document.querySelector('#v-insights').dataset.since`), tz = await cdp.eval(`Intl.DateTimeFormat().resolvedOptions().timeZone`);
  await click('#i-ranks [data-dim="harness"] li[data-key="claude"]');
  await waitFor(`location.search.includes('ih=claude') && !!document.querySelector('#i-ranks [data-dim="harness"] li.on[data-key="claude"]')`, 5_000, "rank filter");
  await sleep(300);
  const want = await apiJson(api, `/v1/usage?group_by=day&since=${since}&tz=${enc(tz)}&q=${enc("h:claude")}`);
  const heat = await cdp.eval(`[...document.querySelectorAll('#i-heat rect[data-day]')].map((n) => [n.dataset.day, Number(n.dataset.v)])`);
  const m = new Map(want.rows.map((r) => [r.key, r.sessions]));
  const bad = heat.filter(([k, v]) => (m.get(k) || 0) !== v).map(([k]) => k);
  const scoped = await cdp.eval(`({ combo: document.querySelector('#i-h').value, reset: !document.querySelector('#i-reset').hidden, dim: document.querySelectorAll('#i-ranks [data-dim="harness"] li.dim').length })`);
  report("[design] clicking a ranked harness scopes the heatmap to it (equals q=h:claude)", !bad.length && scoped.combo === "claude" && scoped.reset && scoped.dim > 0, bad.slice(0, 4).join(" ") || JSON.stringify(scoped));
  await click("#i-reset");
  await waitFor(`!location.search.includes('ih=') && document.querySelector('#i-reset').hidden`, 5_000, "reset");
  await click("[data-pop-day]");
  const day = await cdp.eval(`document.querySelector('[data-pop-day]').dataset.popDay`);
  const card = await waitFor(`!document.querySelector('#i-pop').hidden && document.querySelector('#i-pop .pop-row') && document.querySelector('#i-pop h3').textContent`, 5_000, "day card").catch(() => "");
  const dayRow = (await apiJson(api, `/v1/usage?group_by=day&since=${since}&tz=${enc(tz)}`)).rows.find((r) => r.key === day);
  const kpiSessions = await cdp.eval(`document.querySelector('#i-pop .pop-kpis > div b')?.textContent`);
  await sleep(200);
  await shot(join("visual", "design-daycard-1480-dark.png"));
  await cdp.eval(`(document.activeElement || document.body).dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowUp', bubbles: true })); true`);
  const prev = await waitFor(`document.querySelector('#i-pop h3')?.textContent !== ${JSON.stringify(card)} && document.querySelector('#i-pop h3')?.textContent`, 3_000, "arrow").catch(() => "");
  report("[design] busiest day opens a detail card matching group_by=day; arrows move to the next cell",
    card.startsWith(day) && kpiSessions === String(dayRow?.sessions) && prev.startsWith(new Date(new Date(day + "T00:00:00").getTime() - 86400_000).toLocaleDateString("sv")), `${card} · ${kpiSessions} · → ${prev}`);
  await cdp.eval(`(document.activeElement || document.body).dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true })); true`);
  const slotKey = await cdp.eval(`[...document.querySelectorAll('#i-punch rect[data-cell]')].find((n) => Number(n.dataset.v) > 0)?.dataset.cell`);
  await cdp.eval(`document.querySelector('#i-punch rect[data-cell="${slotKey}"]').dispatchEvent(new MouseEvent("click", { bubbles: true })); true`);
  const slot = await waitFor(`!document.querySelector('#i-pop').hidden && document.querySelector('#i-pop .pop-kpis .on b')?.textContent`, 3_000, "slot card").catch(() => "");
  const slotV = await cdp.eval(`Number(document.querySelector('#i-punch rect[data-cell="${slotKey}"]').dataset.v)`);
  await click("#i-pop [data-pop-close]");
  const gone = await cdp.eval(`document.querySelector('#i-pop').hidden && !document.querySelector('#i-punch rect.sel')`);
  report("[design] weekday × hour cell opens its slot card; close button dismisses it", slot === String(slotV) && gone, `${slotKey} ${slot}`);
  // Manage: clicking anywhere on a row toggles it; the bulk bar follows the selection.
  await load(`${api}/demo?token=${TOKEN}&view=manage&mq=${enc("in:/w")}`);
  await waitFor(`document.querySelectorAll('#m-table tbody tr[data-eligible="true"]').length > 1`, 10_000, "manage rows");
  const before = await cdp.eval(`document.querySelector('#m-selbar').hidden`);
  await cdp.eval(`document.querySelector('#m-table tbody tr[data-eligible="true"] td[data-k=bytes]').click(); true`);
  const after = await cdp.eval(`({ picked: document.querySelector('#m-table tbody tr[data-eligible="true"] .cb').checked, bar: !document.querySelector('#m-selbar').hidden, info: document.querySelector('#m-selinfo').textContent })`);
  await sleep(250);
  await shot(join("visual", "design-bulkbar-1480-dark.png"));
  await click("#m-clear2");
  const cleared = await cdp.eval(`document.querySelector('#m-selbar').hidden && !document.querySelector('#m-table .cb:checked')`);
  report("[design] manage rows toggle on click and the bulk bar appears only with a selection", before && after.picked && after.bar && cleared, after.info);
  // Mid width: the record pane floats over the right of the table; the table drops columns instead of overflowing.
  await viewport(1000, 800);
  await load(`${api}/demo?token=${TOKEN}&select=${enc("claude:traj-1")}&tab=traj`);
  await waitFor(`document.querySelectorAll('#tt tbody tr[data-sel]').length > 2`, 8_000, "mid trajectory");
  await cdp.eval(`document.querySelector('#tt tr.r-step td:nth-child(2)').click(); true`);
  await waitFor(`!!document.querySelector('#ti h3')`, 3_000, "mid record pane");
  await sleep(200);
  const mid = await cdp.eval(`({ pane: Math.round(document.querySelector('#ti').getBoundingClientRect().width), pos: getComputedStyle(document.querySelector('#ti')).position, rec: Math.round(document.querySelector('#tt thead th').getBoundingClientRect().width),
    cols: [...document.querySelectorAll('#tt th[data-col]')].map((th) => th.dataset.col) })`);
  await shot(join("visual", "design-traj-1000-dark.png"));
  const audit = await cdp.eval(`__e2e.audit('#app')`);
  report("[design] at 1000 px the record pane floats over a readable table without overflow or overlap",
    mid.pane === 320 && mid.pos === "absolute" && mid.rec >= 240 && mid.cols.includes("cost") && !audit.overflow.length && !audit.overlap.length && !audit.contrast.length,
    JSON.stringify({ mid, issues: [...audit.overflow, ...audit.overlap, ...audit.contrast].slice(0, 3) }));
  await viewport(1480, 920);
  await scheme(null);
  report("[design] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
}

// Every view, wide and narrow, dark and light: screenshots plus overflow / overlap / contrast audits.
const TAB_READY = {
  traj: `document.querySelectorAll('#tt tbody tr[data-sel]').length > 2 && document.querySelectorAll('.ov-lane .b').length > 2`,
  usage: `!!document.querySelector('#u-total .big') && !!document.querySelector('.sbars .col')`,
  subs: `document.querySelectorAll('#subs-list .srow').length === 2`,
  info: `!!document.querySelector('#info-resume .cmd, #info-resume .muted')`,
};
async function runVisual() {
  const dir = join(SHOTS, "visual");
  mkdirSync(dir, { recursive: true });
  const ready = {
    sessions: `document.querySelectorAll('#timeline [data-id]').length > 3 && !!document.querySelector('#sh-cost')`,
    usage: `!!document.querySelector('#u-chart svg') && document.querySelectorAll('#u-table tbody tr').length > 1`,
    search: `document.querySelectorAll('.hit').length > 2`,
    manage: `document.querySelectorAll('#m-table tbody tr[data-eligible="true"], #m-table tbody tr[data-eligible="false"]').length > 3`,
    insights: `document.querySelectorAll('#i-heat rect').length > 300 && document.querySelectorAll('#i-ranks li').length > 2`,
    api: `document.querySelectorAll('#a-list [data-ep]').length > 20 && !!document.querySelector('#a-req .a-params')`,
  };
  const extra = { api: "&ep=usage", sessions: `&select=${enc("claude:proj-0")}`, search: `&sq=${enc("分页逻辑")}`, manage: `&mq=${enc("in:/w")}` };
  const issues = { overflow: [], overlap: [], contrast: [] };
  let n = 0;
  for (const [w, h, mobile] of [[1480, 920, false], [390, 844, true]]) {
    await viewport(w, h, mobile);
    for (const theme of ["dark", "light"]) {
      await scheme(theme);
      for (const v of Object.keys(ready)) {
        await load(`${api}/demo?token=${TOKEN}&view=${v}${extra[v] || ""}`);
        await waitFor(ready[v], 10_000, `${v} ready`).catch(() => {});
        await sleep(500);
        await shot(join("visual", `${v}-${w}-${theme}.png`));
        n++;
        const audit = await cdp.eval(`__e2e.audit('${v === "sessions" ? "#app" : "#v-" + v}')`);
        for (const k of Object.keys(issues)) for (const x of audit[k]) issues[k].push(`${v}@${w}/${theme}: ${x}`);
      }
      for (const t of ["traj", "traj+sel", "usage", "subs", "info"]) {
        const tab = t.split("+")[0];
        await load(`${api}/demo?token=${TOKEN}&select=${enc("claude:traj-1")}&tab=${tab}`);
        await waitFor(TAB_READY[tab], 10_000, `${t} ready`).catch(() => {});
        if (t === "traj+sel") {
          await cdp.eval(`document.querySelector('#tt tr.r-step td:nth-child(2)')?.click(); true`);
          await waitFor(`!!document.querySelector('#ti h3')`, 3_000, "record pane").catch(() => {});
        }
        await sleep(400);
        await shot(join("visual", `tab-${t.replace("+", "-")}-${w}-${theme}.png`));
        n++;
        const audit = await cdp.eval(`__e2e.audit('#app')`);
        for (const k of Object.keys(issues)) for (const x of audit[k]) issues[k].push(`tab:${t}@${w}/${theme}: ${x}`);
      }
    }
  }
  await viewport(1480, 920);
  await scheme(null);
  report("[visual] screenshots: 6 views and 5 session tabs (链路 with and without the record pane) × 1480/390 px × dark/light", n === 44, dir);
  report("[visual] no horizontal overflow", issues.overflow.length === 0, issues.overflow.slice(0, 5).join(" | "));
  report("[visual] no overlapping elements in bars, toolbars and tiles", issues.overlap.length === 0, issues.overlap.slice(0, 5).join(" | "));
  report("[visual] text contrast meets WCAG AA", issues.contrast.length === 0, issues.contrast.slice(0, 6).join(" | "));
}

// In-page audit helpers, installed before the page's own scripts on every navigation.
const AUDIT = `window.__e2e = (() => {
  const cv = document.createElement('canvas'); cv.width = cv.height = 1;
  const cx = cv.getContext('2d', { willReadFrequently: true });
  const rgba = (c) => { cx.clearRect(0, 0, 1, 1); cx.fillStyle = '#000'; cx.fillStyle = c; cx.fillRect(0, 0, 1, 1); const d = cx.getImageData(0, 0, 1, 1).data; return [d[0], d[1], d[2], d[3] / 255]; };
  const over = (top, bot) => [0, 1, 2].map((i) => top[i] * top[3] + bot[i] * (1 - top[3])).concat(1);
  const lum = (c) => { const f = (v) => { v /= 255; return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; }; return 0.2126 * f(c[0]) + 0.7152 * f(c[1]) + 0.0722 * f(c[2]); };
  const ratio = (a, b) => { const x = lum(a), y = lum(b); return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05); };
  const bgOf = (el) => { const chain = []; for (let n = el; n && n.nodeType === 1; n = n.parentElement) chain.push(getComputedStyle(n).backgroundColor);
    let c = rgba(getComputedStyle(document.documentElement).backgroundColor); if (c[3] < 1) c = over(c, [255, 255, 255, 1]);
    for (const b of chain.reverse()) { const x = rgba(b); if (x[3] > 0) c = over(x, c); } return c; };
  const fgOf = (el, prop = 'color') => { const s = getComputedStyle(el); let c = rgba(s[prop]); let o = 1; for (let n = el; n && n.nodeType === 1; n = n.parentElement) o *= Number(getComputedStyle(n).opacity); return [c[0], c[1], c[2], c[3] * o]; };
  const contrastOf = (el, against) => { const bg = bgOf(against || el); return ratio(over(fgOf(el), bg), bg); };
  const desc = (el) => el.tagName.toLowerCase() + (el.id ? '#' + el.id : '') + (el.className && typeof el.className === 'string' ? '.' + el.className.trim().split(/\\s+/).slice(0, 2).join('.') : '');
  function audit(rootSel) {
    const root = document.querySelector(rootSel), vw = document.documentElement.clientWidth, out = { overflow: [], overlap: [], contrast: [] };
    if (document.scrollingElement.scrollWidth > vw + 1) out.overflow.push('document ' + document.scrollingElement.scrollWidth);
    const scope = [document.querySelector('.top'), root];
    for (const r0 of scope) for (const el of r0.querySelectorAll('*')) {
      const r = el.getBoundingClientRect();
      if (!r.width || !r.height) continue;
      if (r.right > vw + 1) { let clip = false; for (let p = el.parentElement; p && p !== r0.parentElement; p = p.parentElement) { if (p === root) break; if (getComputedStyle(p).overflowX !== 'visible') { clip = true; break; } } if (!clip) out.overflow.push(desc(el) + ' right=' + Math.round(r.right)); }
      if (r.bottom < 0 || r.top > innerHeight || el.closest('svg, [aria-hidden=true], .sk, :disabled, .shimmer')) continue;
      const own = [...el.childNodes].some((n) => n.nodeType === 3 && n.textContent.trim());
      if (!own || getComputedStyle(el).visibility === 'hidden') continue;
      const fg = fgOf(el);
      if (fg[3] < 0.05) continue;
      const bg = bgOf(el), c = ratio(over(fg, bg), bg), fs = parseFloat(getComputedStyle(el).fontSize), bold = Number(getComputedStyle(el).fontWeight) >= 700;
      const need = fs >= 24 || (fs >= 18.66 && bold) ? 3 : 4.5;
      if (c < need - 0.005) out.contrast.push(desc(el) + ' ' + c.toFixed(2) + ' "' + el.textContent.trim().slice(0, 16) + '"');
    }
    for (const box of document.querySelectorAll('.top, ' + ['.toolbar', '.page-h', '.kpi-grid', '.ch-title', '.ch-meta', '.ch-actions', '.vtabs', '.ttools', '.ti-h', '.rec', '.srow', '.bulkbar', '.row-main', '.row-meta', '.row-side', '.legend', '.big-search', '.hint-row', '.stat-strip', '.card-h', '.h-actions'].map((s) => rootSel + ' ' + s).join(', '))) {
      const kids = [...box.children].map((k) => [k, k.getBoundingClientRect()]).filter(([k, r]) => r.width && r.height && getComputedStyle(k).position !== 'absolute');
      for (let i = 0; i < kids.length; i++) for (let j = i + 1; j < kids.length; j++) {
        const [a, ra] = kids[i], [b, rb] = kids[j];
        const w = Math.min(ra.right, rb.right) - Math.max(ra.left, rb.left), h = Math.min(ra.bottom, rb.bottom) - Math.max(ra.top, rb.top);
        if (w > 1 && h > 1) out.overlap.push(desc(a) + ' × ' + desc(b));
      }
    }
    for (const k of Object.keys(out)) out[k] = [...new Set(out[k])].slice(0, 12);
    return out;
  }
  return { contrastOf, audit };
})();`;

// ---------------------------------------------------------------- minimal CDP client
async function connectCdp(url) {
  const ws = new WebSocket(url);
  await new Promise((ok, bad) => { ws.onopen = ok; ws.onerror = bad; });
  let id = 0;
  const pending = new Map();
  const errors = [];
  ws.onmessage = (m) => {
    const msg = JSON.parse(m.data);
    if (msg.id && pending.has(msg.id)) {
      const { ok, bad } = pending.get(msg.id);
      pending.delete(msg.id);
      msg.error ? bad(new Error(msg.error.message)) : ok(msg.result);
    } else if (msg.method === "Runtime.exceptionThrown") {
      errors.push(msg.params.exceptionDetails.exception?.description || msg.params.exceptionDetails.text);
    } else if (msg.method === "Runtime.consoleAPICalled" && msg.params.type === "error") {
      errors.push(msg.params.args.map((a) => a.value ?? a.description).join(" "));
    } else if (msg.method === "Log.entryAdded" && msg.params.entry.level === "error") {
      errors.push(`${msg.params.entry.source}: ${msg.params.entry.text} ${msg.params.entry.url || ""}`);
    }
  };
  const send = (method, params = {}) =>
    new Promise((ok, bad) => {
      pending.set(++id, { ok, bad });
      ws.send(JSON.stringify({ id, method, params }));
    });
  const evaluate = async (expression) => {
    const r = await send("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
    if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description || r.exceptionDetails.text);
    return r.result.value;
  };
  return { send, eval: evaluate, errors, close: () => ws.close() };
}

async function runChatComposer() {
  await viewport(1480, 920);
  await scheme("light");
  // 1. Unsupported harness (codex): composer stays hidden.
  await load(`${api}/demo?token=${TOKEN}&select=${enc(`codex:${CODEX_ID}`)}`);
  await waitFor(`document.querySelector('#detail-head') && !document.querySelector('#detail-head').hidden`, 8_000, "codex head");
  const codexHidden = await cdp.eval(`!!document.querySelector('#chat-composer')?.hidden`);
  report("[chat] composer hidden on unsupported harness (codex)", codexHidden, `hidden=${codexHidden}`);

  // 2. Supported native-watchdog harness (claude): composer visible and sends message via POST /v1/messages.
  await load(`${api}/demo?token=${TOKEN}&select=${enc("claude:proj-0")}`);
  await waitFor(`!document.querySelector('#chat-composer').hidden && !!document.querySelector('#composer-peer-chip').textContent.trim()`, 8_000, "composer visible");
  await cdp.eval(`(() => { const el = document.querySelector('#chat-input'); el.value = '来自控制台的一条测试消息'; el.dispatchEvent(new Event('input', { bubbles: true })); return true; })()`);
  await waitFor(`!document.querySelector('#composer-send').disabled`, 2_000, "send enabled");
  await click("#composer-send");
  const bubble = await waitFor(`document.querySelector('#thread .k-bus_msg.out .bus-bubble')?.textContent?.trim()`, 6_000, "sent bubble").catch(() => "");
  await shot(join("visual", "chat-composer-1480-light.png"));
  const inbox = await apiJson(api, `/v1/messages?to=${enc("claude:proj-0")}`);
  report("[chat] watchdog composer sends message via POST /v1/messages and renders inline bubble",
    bubble === "来自控制台的一条测试消息" && inbox.messages.some((m) => m.text === "来自控制台的一条测试消息" && m.from === "web-demo"),
    `bubble=${bubble} · inbox=${inbox.messages.length}`);

  // 3. Dedicated cross-agent relay cards + bidirectional jump between claude:proj-0 <-> omp:omp1.
  const postMsg = async (body) => {
    const r = await fetch(`${api}/v1/messages`, {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-Uniflo-Write": "1", Authorization: `Bearer ${TOKEN}` },
      body: JSON.stringify(body),
    });
    return r.json();
  };
  const longMsgText = [
    "诊断结论（只读，未改文件）：",
    "[verified] oracle_reachable_ceiling_v9.json: same_singer_oracle_f0 bypass overall mae_octfold_c=127.24c、rule_physics=125.81c（仅 -1.43c）。",
    "[处方 A] render_single_rollout 增加显式 f0_mode/oracle_f0_override，重建 controller obs64 pitch fields 与误差 EMA/速度/加速度，审计拆分 judge-only / oracle。",
    "[处方 B] 用 e_oct=min(abs(py-px),abs(py-px-1200),abs(py-px+1200)) 统计八度误差并同步校验 `limit=0` 边界行为。",
    "```rust\nassert_eq!(page.len(), 0);\n```",
    "请核对上述 3 项结论并回复确认。",
  ].join("\n");
  const m1 = await postMsg({
    from: "claude:proj-0",
    to: "omp:omp1",
    text: longMsgText,
    deliver: "inbox",
  });
  await postMsg({
    from: "omp:omp1",
    to: "claude:proj-0",
    reply_to: m1.message.id,
    kind: "reply",
    text: "已核对完成，3 项结论与 `limit=0` 边界全部通过。",
    deliver: "inbox",
  });

  await load(`${api}/demo?token=${TOKEN}&select=${enc("claude:proj-0")}`);
  await waitFor(`document.querySelectorAll('#thread .xagent-card').length >= 2`, 8_000, "xagent cards on claude");
  await shot(join("visual", "xagent-1480-light.png"));
  const lightAudit = await cdp.eval(`__e2e.audit('#app')`);
  await scheme("dark");
  await sleep(260);
  await shot(join("visual", "xagent-1480-dark.png"));
  const darkAudit = await cdp.eval(`__e2e.audit('#app')`);
  await scheme("light");
  await sleep(200);

  const cards = await cdp.eval(`(() => [...document.querySelectorAll('#thread .xagent-card')].map((c) => ({
    dir: c.classList.contains('in') ? 'in' : 'out',
    id: c.dataset.xagentId || '',
    peer: c.querySelector('.xagent-peer')?.dataset.jumpPeer || '',
    peerText: c.querySelector('.xagent-peer')?.textContent?.trim() || '',
    body: c.querySelector('.xagent-body')?.textContent?.trim() || '',
    moreText: c.querySelector('.xagent-more')?.textContent?.trim() || '',
    height: Math.round(c.getBoundingClientRect().height),
  })))()`);
  const outCard = cards.find((c) => c.dir === "out" && c.peer === "omp:omp1");
  const inCard = cards.find((c) => c.dir === "in" && c.peer === "omp:omp1");
  const hasBoth = Boolean(outCard && inCard);
  report("[chat] cross-agent messages render compact relay cards with peer identity", hasBoth && outCard.height <= 125 && outCard.moreText.includes("查看全文"),
    `outH=${outCard?.height}px · more=${outCard?.moreText} · ${JSON.stringify(cards.map((c) => `${c.dir}:${c.peer}`))}`);
  report("[chat] compact cross-agent cards pass light/dark WCAG AA and layout audit",
    !lightAudit.overflow.length && !lightAudit.overlap.length && !lightAudit.contrast.length && !darkAudit.overflow.length && !darkAudit.overlap.length && !darkAudit.contrast.length,
    [...lightAudit.contrast, ...darkAudit.contrast, ...lightAudit.overflow, ...darkAudit.overflow].slice(0, 4).join(" | "));

  // Open full-content slide-over drawer from long card, verify Markdown & Esc close.
  await click(`#thread .xagent-card.out .xagent-more`);
  await waitFor(`document.querySelector('#xagent-drawer')?.classList.contains('in') && document.querySelector('#xad-md pre code')?.textContent?.includes('page.len()')`, 4_000, "xagent drawer open");
  await sleep(260);
  await shot(join("visual", "xagent-drawer-1480-light.png"));
  const drawerLightAudit = await cdp.eval(`__e2e.audit('#xagent-drawer')`);
  await scheme("dark");
  await sleep(260);
  await shot(join("visual", "xagent-drawer-1480-dark.png"));
  const drawerDarkAudit = await cdp.eval(`__e2e.audit('#xagent-drawer')`);
  await scheme("light");
  await sleep(180);
  report("[chat] clicking 查看全文 opens slide-over reader drawer with full Markdown and AA contrast",
    !drawerLightAudit.overflow.length && !drawerLightAudit.contrast.length && !drawerDarkAudit.overflow.length && !drawerDarkAudit.contrast.length,
    [...drawerLightAudit.contrast, ...drawerDarkAudit.contrast].slice(0, 4).join(" | "));

  // Jump Claude -> omp directly from the reader drawer's peer button (also closes drawer).
  await click(`#xagent-drawer .xagent-peer[data-jump-peer="omp:omp1"]`);
  await waitFor(`!document.querySelector('#xagent-drawer').classList.contains('in') && new URL(location.href).searchParams.get('select') === 'omp:omp1' && !!document.querySelector('#thread .xagent-card.in .xagent-peer[data-jump-peer="claude:proj-0"]')`, 8_000, "jump to omp from drawer");
  const jumpedHit = await cdp.eval(`!!document.querySelector('#thread .xagent-card.in.hit-target')`);
  // Jump back omp -> Claude by clicking the incoming card's inline peer pill.
  await click(`#thread .xagent-card.in .xagent-peer[data-jump-peer="claude:proj-0"]`);
  await waitFor(`new URL(location.href).searchParams.get('select') === 'claude:proj-0' && !!document.querySelector('#thread .xagent-card.out.hit-target')`, 8_000, "jump back to claude");
  report("[chat] cross-agent relay cards support two-way jump with target highlight", jumpedHit, `claude -> omp (hit=${jumpedHit}) -> claude`);

  // 4. Multi-tab regression: 3 simultaneous /demo tabs never exhaust Chrome's 6-connection HTTP/1.1 pool.
  const extraTabs = [];
  try {
    for (let i = 0; i < 2; i++) {
      const t = await fetch(`http://127.0.0.1:${CDP_PORT}/json/new?${enc(`${api}/demo?token=${TOKEN}&select=${enc("claude:proj-0")}`)}`, { method: "PUT" }).then((r) => r.json());
      extraTabs.push(t.id);
    }
    await sleep(600);
    const t0 = performance.now();
    await click(`.row[data-key="omp:omp1"]`);
    await waitFor(`new URL(location.href).searchParams.get('select') === 'omp:omp1' && !document.querySelector('#thread .sk') && document.querySelectorAll('#thread .ev').length > 0`, 3_000, "3-tab switch");
    const dt = Math.round(performance.now() - t0);
    report("[chat] 3 simultaneous /demo tabs switch sessions without HTTP/1.1 pool stall", dt < 2000, `${dt} ms`);
  } finally {
    for (const id of extraTabs) await fetch(`http://127.0.0.1:${CDP_PORT}/json/close/${id}`).catch(() => {});
  }
  report("[chat] no page errors", cdp.errors.length === 0, cdp.errors.slice(0, 3).join(" | "));
}

// ---------------------------------------------------------------- run
let daemon;
let cdp;
const api = `http://127.0.0.1:${PORT}`;
const roApi = `http://127.0.0.1:${RO_PORT}`;
const noFtsApi = `http://127.0.0.1:${NOFTS_PORT}`;

async function runContinuity() {
  const { checkContinuity } = await import("./console-continuity.mjs");
  await checkContinuity({ cdp, report, load, waitFor, shot, viewport, demo: `${api}/demo?token=${TOKEN}`, word: SEARCH_WORD });
}

async function main() {
daemon = start(BIN, ["daemon", "--bind", `127.0.0.1:${PORT}`, "--no-cache", "--no-price-sync", "--token", TOKEN], { UNIFLO_HOME: home, UNIFLO_TRASH_DIR: trash, UNIFLO_NO_TERM_PROBE: "1" });
start(BIN, ["daemon", "--bind", `127.0.0.1:${RO_PORT}`, "--no-cache", "--no-price-sync", "--read-only", "--token", TOKEN], { UNIFLO_HOME: roHome, UNIFLO_NO_TERM_PROBE: "1" });
start(BIN, ["daemon", "--bind", `127.0.0.1:${NOFTS_PORT}`, "--no-cache", "--no-price-sync", "--read-only", "--no-fts", "--token", TOKEN], { UNIFLO_HOME: roHome, UNIFLO_NO_TERM_PROBE: "1" });
const profile = mkdtempSync(join(tmpdir(), "uniflo-e2e-chrome-"));
try {
  await until(async () => (await fetch(`${api}/v1/health?token=${TOKEN}`)).ok, 15_000, "daemon health");
  await until(async () => (await fetch(`${roApi}/v1/health?token=${TOKEN}`)).ok, 15_000, "read-only daemon health");
  await until(async () => (await fetch(`${noFtsApi}/v1/health?token=${TOKEN}`)).ok, 15_000, "no-fts daemon health");
  report("daemon without token answers 401", (await fetch(`${api}/v1/health`)).status === 401);

  // Same page served from a different loopback origin: the third-party integration path (CORS).
  Bun.serve({ port: STATIC_PORT, hostname: "127.0.0.1", fetch: () => new Response(readFileSync(join(ROOT, "examples/web/index.html")), { headers: { "content-type": "text/html; charset=utf-8" } }) });

  start(CHROME, [
    "--headless=new", `--remote-debugging-port=${CDP_PORT}`, `--user-data-dir=${profile}`, "--no-first-run",
    "--no-default-browser-check", "--disable-gpu", "--window-size=1480,920", "about:blank",
  ]);
  const wsUrl = await until(async () => {
    const list = await (await fetch(`http://127.0.0.1:${CDP_PORT}/json/list`)).json();
    return list.find((t) => t.type === "page")?.webSocketDebuggerUrl;
  }, 15_000, "chrome devtools");
  cdp = await connectCdp(wsUrl);
  await cdp.send("Runtime.enable");
  await cdp.send("Log.enable");
  await cdp.send("Page.enable");
  await cdp.send("Page.addScriptToEvaluateOnNewDocument", { source: AUDIT });
  await viewport(1480, 920);

  mkdirSync(SHOTS, { recursive: true });
  await until(async () => (await apiJson(api, "/v1/usage")).indexing?.ready, 20_000, "usage index").catch(() => {});
  // E2E_ONLY=runManage,runVisual runs a subset while iterating; the full run is the gate.
  const only = (process.env.E2E_ONLY || "").split(",").filter(Boolean);
  if (!only.length) {
    for (const transport of ["sse", "ws", "ndjson"]) await runTransport(transport);
    await runCrossOrigin();
  }
  for (const step of [runHistoryBoundary, runHistoryTop, runIdentity, runIcons, runUsage, runUsageControls, runTree, runUpgrade, runDetail, runTraj, runFts, runSearchHelp, runInsights, runNotify, runVisual, runDesign, runApi, runChatComposer, runManage, runReadOnly, runRedact, runContinuity]) {
    if (only.length && !only.includes(step.name)) continue;
    try { await step(); } catch (e) { report(`${step.name}`, false, String(e.message || e)); }
  }
} catch (e) {
  report("harness", false, String(e.message || e) + (daemon.lastErr() ? ` · daemon: ${daemon.lastErr().trim().slice(-300)}` : ""));
} finally {
  try { cdp?.close(); } catch {}
  for (const p of procs) p.kill("SIGTERM");
  await sleep(300);
  for (const d of [home, roHome, trash, profile]) rmSync(d, { recursive: true, force: true });
  console.log(JSON.stringify({ ok: !failed, passed: results.filter((r) => r.ok).length, failed: results.filter((r) => !r.ok).length }));
  process.exit(failed ? 1 : 0);
}
}

await main();
