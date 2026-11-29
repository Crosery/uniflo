//! `uniflo setup`: connect the agent harnesses on this machine to Uniflo — register the MCP
//! server (`uniflo mcp`) and/or install the Skill — and undo it again.
//!
//! Only harness *configuration* is written (ADR-0007): the `uniflo` entry of an MCP config
//! (through the harness's own `mcp add` where it has one), a `uniflo` symlink in a skills
//! directory, and optionally one Claude Code SessionStart hook. Files are backed up before they
//! change and replaced atomically; entries Uniflo did not write are never touched. What was done
//! is recorded in `<config dir>/setup.json`, which `--uninstall` and `--reload` follow.
//!
//! Nothing is written without a confirmation: in a terminal the user confirms the plan, elsewhere
//! only `--yes` does; otherwise the plan is printed and nothing changes.

mod edit;
mod harness;
mod watchdog;

use crate::i18n::tr;
use crate::ui;
use crate::update::{Mark, step};
use anyhow::{Context, Result, bail};
use clap::Args;
use edit::Outcome;
use harness::{Detected, Env, HookFormat, Mcp, Probe, Skill, Spec, WatchdogKind};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

#[derive(Args, Default)]
pub struct SetupArgs {
    /// Register the MCP server (the default).
    #[arg(long, group = "how")]
    pub mcp: bool,
    /// Install the Skill.
    #[arg(long, group = "how")]
    pub skill: bool,
    /// MCP server and Skill.
    #[arg(long, group = "how")]
    pub both: bool,
    /// Connect nothing (remembered: no automatic prompt afterwards).
    #[arg(long, group = "how")]
    pub none: bool,
    /// Only these harnesses, comma-separated ids (`claude,codex`); default: every one detected.
    #[arg(long, value_delimiter = ',')]
    pub agents: Vec<String>,
    /// Also add SessionStart context hooks for supported harnesses (Claude, Codex, Gemini, CodeBuddy, Qoder, WorkBuddy, Reasonix, Devin).
    #[arg(long)]
    pub hook: bool,
    /// Enable optional cross-agent messaging (native background watchdogs for supported harnesses + MCP message tools; off by default).
    #[arg(long)]
    pub message: bool,
    /// Apply without asking (outside a terminal nothing is written without it).
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Only print the detected harnesses and the planned changes.
    #[arg(long)]
    pub dry_run: bool,
    /// Undo what setup recorded: remove `uniflo` entries and links, keep backups.
    #[arg(long, conflicts_with_all = ["mcp", "skill", "both", "none", "reload", "hook", "message"])]
    pub uninstall: bool,
    /// Point recorded entries at this executable and connect newly detected harnesses.
    #[arg(long)]
    pub reload: bool,
    /// The step `uniflo update` runs after installing (TTY only).
    #[arg(long, hide = true)]
    pub after_update: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Mcp,
    Skill,
    Both,
    None,
}

impl Mode {
    fn parse(s: &str) -> Option<Mode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "mcp" => Some(Mode::Mcp),
            "skill" => Some(Mode::Skill),
            "both" => Some(Mode::Both),
            "none" | "skip" => Some(Mode::None),
            _ => None,
        }
    }

    fn mcp(self) -> bool {
        matches!(self, Mode::Mcp | Mode::Both)
    }

    fn skill(self) -> bool {
        matches!(self, Mode::Skill | Mode::Both)
    }

    fn label(self) -> String {
        match self {
            Mode::Mcp => "MCP".into(),
            Mode::Skill => "Skill".into(),
            Mode::Both => "MCP + Skill".into(),
            Mode::None => tr!("跳过", "skip"),
        }
    }
}

/// Major optional features tracked in `setup.json`; `uniflo update` only prompts again when a new
/// feature appears that is not yet listed in `State::seen_features`.
pub const FEATURE_MESSAGE: &str = "message";
pub const CURRENT_FEATURES: &[&str] = &[FEATURE_MESSAGE];

/// `setup.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub version: u32,
    /// The user answered a setup question (a refusal included): no automatic prompt again.
    #[serde(default)]
    pub asked: bool,
    /// Last applied mode; `None` = never configured.
    #[serde(default)]
    pub mode: Option<Mode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<String>,
    #[serde(default)]
    pub harnesses: BTreeMap<String, Rec>,
    /// The Skill file written (`~/.agents/skills/uniflo/SKILL.md`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    /// Legacy single-harness Claude context hook record (kept for backward compatibility).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook: Option<FileRec>,
    /// Per-harness SessionStart context hooks (harness id → record).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub context_hooks: BTreeMap<String, HookRec>,
    /// Whether optional cross-agent messaging (`--message`) was opted into (off by default).
    #[serde(default)]
    pub message: bool,
    /// Legacy pull-hook records written by versions ≤ 0.2.12; kept for cleanup-only migration.
    #[serde(rename = "message_hook", default, skip_serializing_if = "Option::is_none")]
    pub legacy_message_hook: Option<FileRec>,
    /// Per-harness legacy pull-hook records written by versions ≤ 0.2.12; removed automatically on reload/uninstall.
    #[serde(rename = "message_hooks", default, skip_serializing_if = "BTreeMap::is_empty")]
    pub legacy_message_hooks: BTreeMap<String, LegacyHookRec>,
    /// Per-harness asynchronous re-wake background watchdog hooks (e.g. Claude Code `asyncRewake`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rewake_hooks: BTreeMap<String, HookRec>,
    /// Per-harness managed in-process native watchdog extensions/plugins (Pi/omp/Prime, OpenCode/Kilo/MiMo).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub watchdogs: BTreeMap<String, WatchdogRec>,
    /// Features already offered to / configured by this user; prevents nagging on routine updates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seen_features: Vec<String>,
    /// Every file setup has written, symlink it created and backup it made.
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub links: Vec<String>,
    #[serde(default)]
    pub backups: Vec<String>,
    #[serde(default)]
    pub updated_at: i64,
}

/// Outcome for one harness.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Rec {
    /// `connected`, `unchanged`, `skipped`, `occupied`, `failed` or `declined`.
    pub result: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpRec>,
    /// The `uniflo` symlink in its skills directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "via", rename_all = "lowercase")]
pub enum McpRec {
    /// Registered through the harness's own CLI.
    Cli,
    /// Uniflo edited this JSON (`created`: containers / the file it added).
    Json {
        path: String,
        key: String,
        #[serde(default)]
        created: Vec<String>,
    },
    Toml {
        path: String,
        #[serde(default)]
        created: Vec<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileRec {
    pub path: String,
    #[serde(default)]
    pub created: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookRec {
    pub harness: String,
    pub path: String,
    pub format: HookFormat,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub created: Vec<String>,
}

/// Legacy pull-hook record from versions ≤ 0.2.12 (`format` kept as string to cover retired formats like `antigravity`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyHookRec {
    pub harness: String,
    pub path: String,
    pub format: String,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub created: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchdogRec {
    pub harness: String,
    pub path: String,
    pub kind: WatchdogKind,
}

impl State {
    fn load(p: &Path) -> Option<State> {
        serde_json::from_slice(&std::fs::read(p).ok()?).ok()
    }

    fn save(&mut self, p: &Path) -> Result<()> {
        self.version = 2;
        self.updated_at = uniflo_core::util::now_ms();
        dedup(&mut self.files);
        dedup(&mut self.links);
        dedup(&mut self.backups);
        dedup(&mut self.seen_features);
        std::fs::create_dir_all(p.parent().context("setup.json has no parent")?)?;
        std::fs::write(p, serde_json::to_vec_pretty(self)?).with_context(|| format!("write {}", p.display()))
    }

    fn mark_features_seen(&mut self) {
        for &f in CURRENT_FEATURES {
            if !self.seen_features.iter().any(|x| x == f) {
                self.seen_features.push(f.to_owned());
            }
        }
    }

    fn has_context_hooks(&self) -> bool {
        self.hook.is_some() || !self.context_hooks.is_empty()
    }

    fn has_any_recorded(&self) -> bool {
        !self.harnesses.is_empty()
            || self.skill.is_some()
            || self.hook.is_some()
            || !self.context_hooks.is_empty()
            || self.legacy_message_hook.is_some()
            || !self.legacy_message_hooks.is_empty()
            || !self.rewake_hooks.is_empty()
            || !self.watchdogs.is_empty()
    }

    fn all_legacy_message_hook_recs(&self) -> Vec<LegacyHookRec> {
        let mut out: Vec<LegacyHookRec> = self.legacy_message_hooks.values().cloned().collect();
        if let Some(h) = &self.legacy_message_hook
            && !out.iter().any(|r| r.path == h.path)
        {
            out.push(LegacyHookRec {
                harness: "claude".into(),
                path: h.path.clone(),
                format: "claude".into(),
                events: vec!["PostToolUse".into(), "UserPromptSubmit".into()],
                created: h.created.clone(),
            });
        }
        out
    }

    fn all_context_hook_recs(&self) -> Vec<HookRec> {
        let mut out: Vec<HookRec> = self.context_hooks.values().cloned().collect();
        if let Some(h) = &self.hook
            && !out.iter().any(|r| r.path == h.path)
        {
            out.push(HookRec {
                harness: "claude".into(),
                path: h.path.clone(),
                format: HookFormat::Claude,
                events: vec!["SessionStart".into()],
                created: h.created.clone(),
            });
        }
        out
    }

    fn connected(&self) -> impl Iterator<Item = &str> {
        self.harnesses
            .iter()
            .filter(|(_, r)| r.mcp.is_some() || r.link.is_some() || r.result == "connected")
            .map(|(k, _)| k.as_str())
    }
}

fn dedup(v: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    v.retain(|x| seen.insert(x.clone()));
}

/// Everything the flow reads from the machine, so tests can point it at a temporary home.
pub struct Ctx {
    pub env: Env,
    /// The uniflo executable that MCP entries and links point at.
    pub bin: String,
    pub state_path: PathBuf,
    /// Suffix of backups made in this run.
    pub stamp: String,
    pub var: fn(&str) -> Option<String>,
}

impl Ctx {
    pub fn from_process() -> Result<Ctx> {
        let exe = std::env::current_exe().context("locate the uniflo executable")?;
        let exe = uniflo_core::install::canon(&exe);
        Ok(Ctx {
            env: Env::from_process(),
            bin: exe.display().to_string(),
            state_path: uniflo_core::paths::config_dir().join("setup.json"),
            stamp: chrono::Local::now().format("%Y%m%d-%H%M%S").to_string(),
            var: |k| std::env::var(k).ok().filter(|v| !v.is_empty()),
        })
    }

    fn skill_dir(&self) -> PathBuf {
        self.env.file(".agents/skills/uniflo")
    }
}

fn tty() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Automatic prompts are for people at a terminal only, never CI, never when switched off.
fn prompts_allowed(tty: bool, var: fn(&str) -> Option<String>) -> bool {
    tty && var("CI").is_none() && var("UNIFLO_NO_SETUP").is_none_or(|v| v == "0")
}

pub fn run(a: &SetupArgs) -> Result<()> {
    if a.after_update {
        crate::update::refresh_daemon();
        if !prompts_allowed(tty(), |k| std::env::var(k).ok().filter(|v| !v.is_empty())) {
            return Ok(());
        }
    }
    let ctx = Ctx::from_process()?;
    if !a.after_update && !a.dry_run && tty() {
        println!("{}", ui::banner(uniflo_core::update::current_version()));
    }
    let mut input = std::io::stdin().lock();
    flow(&ctx, a, tty(), &mut input, &mut std::io::stdout())
}

/// Ask once on the first interactive run of any command (not `daemon`, `mcp`, `setup`…).
pub fn first_run() {
    let Ok(ctx) = Ctx::from_process() else { return };
    let state = State::load(&ctx.state_path);
    if !should_ask_first_run(tty(), ctx.var, state.as_ref()) {
        return;
    }
    let mut input = std::io::stdin().lock();
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{}\n{}", ui::banner(uniflo_core::update::current_version()), intro());
    let q = tr!(
        "现在接入吗？选 n 后不再询问，之后可随时运行 `uniflo setup`",
        "Connect them now? Answer n to never be asked again; run `uniflo setup` any time"
    );
    let yes = ask_yes(&mut input, &mut out, &q, true);
    let res = if yes {
        flow(&ctx, &SetupArgs::default(), true, &mut input, &mut out)
    } else {
        let mut s = state.unwrap_or_default();
        s.asked = true;
        s.save(&ctx.state_path)
    };
    if let Err(e) = res {
        eprintln!("uniflo setup: {e:#}");
    }
    let _ = writeln!(out);
}

fn intro() -> String {
    tr!(
        "接入 agent：让本机的 Claude Code、Codex 等通过 MCP 服务器或 Skill 直接查询所有会话",
        "Connect your agents: let Claude Code, Codex and others on this machine query every session through the MCP server or a Skill"
    )
}

pub fn should_ask_first_run(tty: bool, var: fn(&str) -> Option<String>, state: Option<&State>) -> bool {
    prompts_allowed(tty, var) && state.is_none_or(|s| !s.asked && s.mode.is_none())
}

#[derive(Debug, PartialEq)]
pub enum AfterUpdate {
    /// Never configured: the full interactive setup, once.
    Ask,
    /// Configured: silently refresh existing harnesses and auto-connect newly detected ones;
    /// prompt ONLY when `new_features` contains a newly shipped capability not yet seen by user.
    Reload { new: Vec<&'static str>, new_features: Vec<&'static str> },
    /// Declined before.
    Nothing,
}

pub fn after_update_decision(state: Option<&State>, detected: &[&'static str]) -> AfterUpdate {
    let Some(s) = state else { return AfterUpdate::Ask };
    match s.mode {
        None if !s.asked => AfterUpdate::Ask,
        None | Some(Mode::None) => AfterUpdate::Nothing,
        Some(_) => {
            let new = detected.iter().copied().filter(|id| !s.harnesses.contains_key(*id)).collect();
            let new_features = CURRENT_FEATURES
                .iter()
                .copied()
                .filter(|&f| {
                    if s.seen_features.iter().any(|seen| seen == f) {
                        return false;
                    }
                    !(f == FEATURE_MESSAGE && s.message)
                })
                .collect();
            AfterUpdate::Reload { new, new_features }
        }
    }
}

/// One harness's planned work.
struct Item {
    spec: &'static Spec,
    steps: Vec<Step>,
}

enum Step {
    /// Run a harness CLI; `first` runs before it (removing an entry that points elsewhere).
    Run {
        argv: Vec<String>,
        first: Option<Vec<String>>,
    },
    Json {
        path: PathBuf,
        key: String,
        want: serde_json::Value,
    },
    Toml {
        path: PathBuf,
        message: bool,
    },
    Link {
        link: PathBuf,
        target: PathBuf,
    },
    /// The harness reads `~/.agents/skills` itself.
    Shared,
    RunRemove {
        argv: Vec<String>,
    },
    JsonRemove {
        path: PathBuf,
        key: String,
        created: Vec<String>,
    },
    TomlRemove {
        path: PathBuf,
        created: Vec<String>,
    },
    Unlink {
        link: PathBuf,
    },
    Note(Note, String),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Note {
    Unchanged,
    Skipped,
    Occupied,
}

struct HookAction {
    harness: &'static str,
    path: PathBuf,
    format: HookFormat,
    events: Vec<&'static str>,
    command: String,
}

struct WatchdogAction {
    harness: &'static str,
    path: PathBuf,
    kind: WatchdogKind,
    content: String,
}

struct Plan {
    mode: Mode,
    items: Vec<Item>,
    /// Write SKILL.md here first (some harness gets the Skill).
    skill: Option<PathBuf>,
    context_hooks: Vec<HookAction>,
    rewake_hooks: Vec<HookAction>,
    watchdogs: Vec<WatchdogAction>,
    /// Uninstall / toggle-off / legacy migration: remove these.
    unskill: Option<PathBuf>,
    uncontext_hooks: Vec<HookRec>,
    unlegacy_message_hooks: Vec<LegacyHookRec>,
    unrewake_hooks: Vec<HookRec>,
    unwatchdogs: Vec<WatchdogRec>,
    undo: bool,
}

/// The whole command; `tty` decides whether questions are asked.
fn flow(ctx: &Ctx, a: &SetupArgs, tty: bool, input: &mut dyn BufRead, out: &mut dyn Write) -> Result<()> {
    let mut state = State::load(&ctx.state_path);
    if a.uninstall {
        let Some(st) = state.as_mut().filter(|s| s.has_any_recorded()) else {
            writeln!(
                out,
                "{}",
                tr!(
                    "uniflo setup：没有可撤销的记录（{}）",
                    "uniflo setup: nothing recorded to undo ({})",
                    ctx.state_path.display()
                )
            )?;
            return Ok(());
        };
        let plan = uninstall_plan(ctx, st);
        print_plan(ctx, &plan, out)?;
        if !confirmed(a, tty, input, out)? {
            return Ok(());
        }
        apply(ctx, &plan, st, out)?;
        st.harnesses.clear();
        st.skill = None;
        st.hook = None;
        st.context_hooks.clear();
        st.message = false;
        st.legacy_message_hook = None;
        st.legacy_message_hooks.clear();
        st.rewake_hooks.clear();
        st.watchdogs.clear();
        st.mode = None;
        st.asked = true;
        st.save(&ctx.state_path)?;
        writeln!(
            out,
            "{}",
            tr!("已撤销，备份文件保留。记录：{}", "undone; backups kept. Record: {}", ctx.state_path.display())
        )?;
        return Ok(());
    }
    let detected = harness::detect(&ctx.env);
    let interactive = tty && !a.yes && !a.dry_run;

    if a.after_update {
        let ids: Vec<&'static str> = detected.iter().map(|d| d.spec.id).collect();
        match after_update_decision(state.as_ref(), &ids) {
            AfterUpdate::Nothing => return Ok(()),
            AfterUpdate::Ask => return flow(ctx, &SetupArgs::default(), tty, input, out),
            AfterUpdate::Reload { new, new_features } => {
                let st = state.as_mut().context("state")?;
                let mode = st.mode.unwrap_or(Mode::Mcp);
                // Refresh all previously connected harnesses AND seamlessly auto-connect newly detected ones.
                let active: Vec<&Detected> = detected
                    .iter()
                    .filter(|d| st.connected().any(|id| id == d.spec.id) || new.contains(&d.spec.id))
                    .collect();
                let hook = st.has_context_hooks();
                let message = st.message;
                let legacy_hooks = st.all_legacy_message_hook_recs();
                let refresh = plan(ctx, mode, &active, hook, message, legacy_hooks, Vec::new(), Vec::new());
                apply(ctx, &refresh, st, &mut std::io::sink())?;
                st.legacy_message_hook = None;
                st.legacy_message_hooks.clear();
                st.binary = Some(ctx.bin.clone());
                if new_features.is_empty() {
                    st.mark_features_seen();
                }
                st.save(&ctx.state_path)?;
                refreshed(st, &active, &new, mode, out)?;

                // Only prompt when a genuinely NEW feature has been shipped since the last setup.
                if !new_features.is_empty() && tty {
                    if new_features.contains(&FEATURE_MESSAGE) {
                        let wd_count = active
                            .iter()
                            .filter(|d| {
                                d.spec.watchdog.is_some() || d.spec.hooks.is_some_and(|h| !h.rewake_events.is_empty())
                            })
                            .count();
                        let q = tr!(
                            "发现新功能：跨 Agent 消息与原生后台看门狗（{wd_count} 个原生零 input 看门狗 + MCP 消息工具）——现在开启吗？",
                            "New feature: cross-agent messaging & native background watchdogs ({wd_count} native zero-input watchdogs + MCP message tools). Enable now?"
                        );
                        if ask_yes(input, out, &q, false) {
                            let upgrade = plan(ctx, mode, &active, hook, true, Vec::new(), Vec::new(), Vec::new());
                            apply(ctx, &upgrade, st, out)?;
                            st.message = true;
                        }
                    }
                    st.mark_features_seen();
                    st.save(&ctx.state_path)?;
                }
                return Ok(());
            }
        }
    }

    let env_mode = (ctx.var)("UNIFLO_SETUP").and_then(|v| Mode::parse(&v));
    let flag_mode = [(a.mcp, Mode::Mcp), (a.skill, Mode::Skill), (a.both, Mode::Both), (a.none, Mode::None)]
        .into_iter()
        .find_map(|(on, m)| on.then_some(m))
        .or(env_mode);
    let recorded = state.as_ref().and_then(|s| s.mode);
    if a.reload && flag_mode.is_none() && recorded.is_none() {
        writeln!(
            out,
            "{}",
            tr!(
                "uniflo setup --reload：还没有配置过，先运行 `uniflo setup`",
                "uniflo setup --reload: not set up yet, run `uniflo setup` first"
            )
        )?;
        return Ok(());
    }
    let mode = match flag_mode.or(if a.reload { recorded } else { None }) {
        Some(m) => m,
        None if interactive => ask_mode(input, out)?,
        None => Mode::Mcp,
    };
    if mode == Mode::None {
        writeln!(
            out,
            "{}",
            tr!(
                "uniflo setup：跳过，不接入任何 harness；之后可随时运行 `uniflo setup`",
                "uniflo setup: skipped, no harness connected; run `uniflo setup` any time"
            )
        )?;
        if a.yes || interactive {
            let mut s = state.unwrap_or_default();
            s.asked = true;
            s.save(&ctx.state_path)?;
        }
        return Ok(());
    }

    let mut picked: Vec<&Detected> = if !a.agents.is_empty() {
        let mut v = Vec::new();
        for id in &a.agents {
            let Some(spec) = harness::lookup(id) else {
                bail!(tr!(
                    "不认识 harness `{id}`；可选：{}",
                    "unknown harness `{id}`; known: {}",
                    harness::SPECS.iter().map(|s| s.id).collect::<Vec<_>>().join(", ")
                ))
            };
            match detected.iter().find(|d| d.spec.id == spec.id) {
                Some(d) => v.push(d),
                None => {
                    let (bin, dir) = (spec.bins[0], spec.dirs[0]);
                    let why = tr!(
                        "未检测到（PATH 中没有 {bin}，也没有 ~/{dir}），跳过",
                        "not found (no {bin} on PATH, no ~/{dir}), skipped"
                    );
                    writeln!(out, "{}", step(Mark::Info, &format!("{:<10} {why}", spec.id)))?
                }
            }
        }
        v
    } else if a.reload {
        let st = state.as_ref();
        detected
            .iter()
            .filter(|d| st.and_then(|s| s.harnesses.get(d.spec.id)).is_none_or(|r| r.result != "declined"))
            .collect()
    } else if interactive {
        ask_agents(input, out, &detected)?
    } else {
        detected.iter().collect()
    };
    let mut seen = std::collections::HashSet::new();
    picked.retain(|d| seen.insert(d.spec.id));
    if picked.is_empty() {
        writeln!(out, "{}", tr!("uniflo setup：没有可接入的 harness", "uniflo setup: no harness to connect"))?;
        return Ok(());
    }
    let ctx_hook_ids: Vec<&str> =
        picked.iter().filter(|d| d.spec.hooks.is_some_and(|h| h.context_event.is_some())).map(|d| d.spec.id).collect();
    let wd_ids: Vec<&str> = picked
        .iter()
        .filter(|d| d.spec.watchdog.is_some() || d.spec.hooks.is_some_and(|h| !h.rewake_events.is_empty()))
        .map(|d| d.spec.id)
        .collect();
    let hook = !ctx_hook_ids.is_empty()
        && (a.hook
            || (a.reload && state.as_ref().is_some_and(State::has_context_hooks))
            || (interactive
                && ask_yes(
                    input,
                    out,
                    &tr!(
                        "为支持原生 Hook 的 harness（{}）加 SessionStart 上下文注入？",
                        "Add SessionStart context hooks for {} (recent project sessions on start)?",
                        ctx_hook_ids.join(", ")
                    ),
                    false,
                )));
    let message = a.message
        || (a.reload && state.as_ref().is_some_and(|s| s.message))
        || (interactive
            && (mode.mcp() || !wd_ids.is_empty())
            && ask_yes(
                input,
                out,
                &if wd_ids.is_empty() {
                    tr!(
                        "启用可选跨 Agent 消息与看门狗（MCP 消息工具，默认否）？",
                        "Enable optional cross-agent messaging (MCP message tools, off by default)?"
                    )
                } else {
                    tr!(
                        "启用可选跨 Agent 消息与原生后台看门狗（{} 零 input 后台看门狗 + MCP 消息工具，默认否）？",
                        "Enable optional cross-agent messaging & native background watchdogs ({} zero-input watchdogs + MCP message tools, off by default)?",
                        wd_ids.join(", ")
                    )
                },
                false,
            ));
    let old_legacy_hooks = state.as_ref().map(State::all_legacy_message_hook_recs).unwrap_or_default();
    let old_rewake_hooks = if !message {
        state.as_ref().map(|s| s.rewake_hooks.values().cloned().collect()).unwrap_or_default()
    } else {
        Vec::new()
    };
    let old_watchdogs = if !message {
        state.as_ref().map(|s| s.watchdogs.values().cloned().collect()).unwrap_or_default()
    } else {
        Vec::new()
    };
    let todo = plan(ctx, mode, &picked, hook, message, old_legacy_hooks, old_rewake_hooks, old_watchdogs);
    print_plan(ctx, &todo, out)?;
    if !confirmed(a, tty, input, out)? {
        return Ok(());
    }
    let mut st = state.unwrap_or_default();
    apply(ctx, &todo, &mut st, out)?;
    st.asked = true;
    st.mode = Some(mode);
    st.message = message;
    st.legacy_message_hook = None;
    st.legacy_message_hooks.clear();
    if !message {
        st.rewake_hooks.clear();
        st.watchdogs.clear();
    }
    st.mark_features_seen();
    st.binary = Some(ctx.bin.clone());
    st.save(&ctx.state_path)?;
    let n = todo.items.len();
    writeln!(
        out,
        "\n{}",
        step(
            Mark::Ok,
            &tr!(
                "完成：{n} 个 harness 已配置 · 记录 {} · 撤销 `uniflo setup --uninstall`",
                "Done: {n} harnesses configured · record {} · undo `uniflo setup --uninstall`",
                ctx.env.show(&ctx.state_path)
            )
        )
    )?;
    Ok(())
}

/// The summary `uniflo update` prints after silently refreshing existing + newly detected harnesses.
fn refreshed(st: &State, active: &[&Detected], newly_added: &[&str], mode: Mode, out: &mut dyn Write) -> Result<()> {
    if active.is_empty() {
        return Ok(());
    }
    let ids: Vec<&str> = active.iter().map(|d| d.spec.id).collect();
    let (list, label) = (ids.join(", "), mode.label());
    writeln!(
        out,
        "{}",
        step(Mark::Ok, &tr!("agent 接入已自动同步：{list}（{label}）", "agent setup synced: {list} ({label})"))
    )?;
    if !newly_added.is_empty() {
        let added = newly_added.join(", ");
        writeln!(
            out,
            "{}",
            step(Mark::Ok, &tr!("已自动补接新检测到的 harness：{added}", "auto-connected new harnesses: {added}"))
        )?;
    }
    for id in ids {
        if let Some(r) = st.harnesses.get(id).filter(|r| matches!(r.result.as_str(), "failed" | "occupied")) {
            let detail = r.detail.as_deref().unwrap_or("");
            writeln!(out, "{}", step(Mark::Warn, &format!("{id:<12} {detail}")))?;
        }
    }
    Ok(())
}

/// Whether to write: `--yes`, or a confirmed prompt in a terminal. Prints why not otherwise.
fn confirmed(a: &SetupArgs, tty: bool, input: &mut dyn BufRead, out: &mut dyn Write) -> Result<bool> {
    if a.dry_run {
        writeln!(out, "{}", tr!("（预演：未写入任何文件）", "(dry run: nothing written)"))?;
        return Ok(false);
    }
    if a.yes {
        return Ok(true);
    }
    if !tty {
        writeln!(
            out,
            "{}",
            tr!(
                "（非交互环境：只打印计划，未写入任何文件；确认无误后加 --yes 执行）",
                "(not a terminal: plan only, nothing written; add --yes to apply it)"
            )
        )?;
        return Ok(false);
    }
    let yes = ask_yes(input, out, &tr!("确认执行？", "Apply?"), true);
    if !yes {
        writeln!(out, "{}", tr!("已取消，未写入任何文件", "cancelled, nothing written"))?;
    }
    Ok(yes)
}

fn read_answer(input: &mut dyn BufRead) -> Option<String> {
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim().to_owned()),
    }
}

/// Yes/no with a default on Enter; end of input counts as "no".
fn ask_yes(input: &mut dyn BufRead, out: &mut dyn Write, q: &str, default: bool) -> bool {
    if ui::available() {
        // a cancelled or undrivable picker falls through to the typed question
        match ui::confirm(q, default) {
            Ok(Some(a)) => return a,
            Ok(None) => return false,
            Err(_) => {}
        }
    }
    let _ = write!(out, "{q} {} ", if default { "[Y/n]" } else { "[y/N]" });
    let _ = out.flush();
    match read_answer(input) {
        None => false,
        Some(a) if a.is_empty() => default,
        Some(a) => matches!(a.to_ascii_lowercase().as_str(), "y" | "yes" | "是" | "好"),
    }
}

fn ask_mode(input: &mut dyn BufRead, out: &mut dyn Write) -> Result<Mode> {
    let options = [
        (
            tr!("MCP（推荐）", "MCP (recommended)"),
            tr!(
                "agent 直接调用 uniflo 工具查会话、检索、用量",
                "agents call uniflo tools for sessions, search and usage"
            ),
            Mode::Mcp,
        ),
        (
            "Skill".into(),
            tr!("agent 按说明使用 uniflo 命令行 / REST", "agents follow instructions to use the uniflo CLI / REST"),
            Mode::Skill,
        ),
        (tr!("两者", "both"), tr!("MCP 服务器和 Skill 都装", "the MCP server and the Skill"), Mode::Both),
        (
            tr!("跳过", "skip"),
            tr!("现在不接入，之后可随时运行 uniflo setup", "not now; run uniflo setup any time"),
            Mode::None,
        ),
    ];
    if ui::available() {
        let items = options.iter().map(|(l, h, _)| ui::Item::new(l.clone(), h.clone())).collect();
        match ui::select(&tr!("接入方式", "How should agents connect?"), items, 0) {
            Ok(Some(i)) => return Ok(options[i].2),
            Ok(None) => return Ok(Mode::None),
            Err(_) => {}
        }
    }
    writeln!(out, "{}", tr!("接入方式：", "How should agents connect?"))?;
    for (n, name, what) in [
        (
            1,
            tr!("MCP（推荐）", "MCP (recommended)"),
            tr!(
                "agent 直接调用 uniflo 工具查会话、检索、用量",
                "agents call uniflo tools for sessions, search and usage"
            ),
        ),
        (
            2,
            "Skill".into(),
            tr!("agent 按说明使用 uniflo 命令行 / REST", "agents follow instructions to use the uniflo CLI / REST"),
        ),
        (3, tr!("两者", "both"), String::new()),
        (4, tr!("跳过", "skip"), String::new()),
    ] {
        let pad = if what.is_empty() { 0 } else { 18usize.saturating_sub(crate::update::width(&name)) };
        writeln!(out, "  {n}) {name}{}{what}", " ".repeat(pad))?;
    }
    loop {
        write!(out, "{}", tr!("选择 [1]：", "Choose [1]: "))?;
        out.flush()?;
        let Some(a) = read_answer(input) else { return Ok(Mode::None) };
        match a.as_str() {
            "" | "1" => return Ok(Mode::Mcp),
            "2" => return Ok(Mode::Skill),
            "3" => return Ok(Mode::Both),
            "4" => return Ok(Mode::None),
            other => match Mode::parse(other) {
                Some(m) => return Ok(m),
                None => writeln!(out, "{}", tr!("请输入 1–4", "enter 1–4"))?,
            },
        }
    }
}

fn ask_agents<'a>(input: &mut dyn BufRead, out: &mut dyn Write, detected: &'a [Detected]) -> Result<Vec<&'a Detected>> {
    if detected.is_empty() {
        return Ok(Vec::new());
    }
    if ui::available() {
        let items = detected.iter().map(|d| ui::Item::new(d.spec.id, d.spec.name)).collect();
        let title = tr!("接入哪些 harness？（检测到 {} 个）", "Connect which harnesses? ({} found)", detected.len());
        match ui::multiselect(&title, items, vec![true; detected.len()]) {
            Ok(Some(on)) => return Ok(detected.iter().zip(on).filter(|(_, on)| *on).map(|(d, _)| d).collect()),
            Ok(None) => return Ok(Vec::new()),
            Err(_) => {}
        }
    }
    writeln!(out, "\n{}", tr!("检测到 {} 个 harness：", "{} harnesses found:", detected.len()))?;
    for (i, d) in detected.iter().enumerate() {
        writeln!(out, "  {:>2}) {:<10} {}", i + 1, d.spec.id, d.spec.name)?;
    }
    loop {
        write!(
            out,
            "{}",
            tr!(
                "接入哪些？编号或 id，逗号分隔；回车 = 全部：",
                "Which ones? Numbers or ids, comma-separated; Enter = all: "
            )
        )?;
        out.flush()?;
        let Some(a) = read_answer(input) else { return Ok(Vec::new()) };
        if a.is_empty() {
            return Ok(detected.iter().collect());
        }
        let mut v = Vec::new();
        let mut bad = None;
        for w in a.split([',', ' ', '，']).filter(|w| !w.is_empty()) {
            let hit = w
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|i| detected.get(i))
                .or_else(|| harness::lookup(w).and_then(|s| detected.iter().find(|d| d.spec.id == s.id)));
            match hit {
                Some(d) => v.push(d),
                None => bad = Some(w.to_owned()),
            }
        }
        match bad {
            Some(w) => writeln!(out, "{}", tr!("不认识 `{w}`，请重新输入", "unknown `{w}`, try again"))?,
            None => return Ok(v),
        }
    }
}

/// What connecting `picked` in `mode` takes. Reads (never writes) the files involved.
#[allow(clippy::too_many_arguments)]
fn plan(
    ctx: &Ctx,
    mode: Mode,
    picked: &[&Detected],
    hook: bool,
    message: bool,
    unlegacy_message_hooks: Vec<LegacyHookRec>,
    unrewake_hooks: Vec<HookRec>,
    unwatchdogs: Vec<WatchdogRec>,
) -> Plan {
    let shared = ctx.skill_dir();
    let mut items = Vec::new();
    let mut needs_skill = false;
    let mut context_hooks = Vec::new();
    let mut rewake_hooks = Vec::new();
    let mut watchdogs = Vec::new();
    for d in picked {
        let spec = d.spec;
        let mut steps = Vec::new();
        if mode.mcp() {
            steps.extend(mcp_steps(ctx, d, message));
        }
        if mode.skill() || (mode.mcp() && matches!(spec.mcp, Mcp::None)) {
            needs_skill = true;
            steps.push(match spec.skill {
                Skill::Shared => Step::Shared,
                Skill::Link(dir) => {
                    let link = ctx.env.file(dir).join("uniflo");
                    let target = relative(link.parent().unwrap_or(Path::new("/")), &shared);
                    match link_state(&link, &target, &shared) {
                        LinkState::Missing => Step::Link { link, target },
                        LinkState::Ours => {
                            let l = ctx.env.show(&link);
                            Step::Note(Note::Unchanged, tr!("Skill 软链已就绪（{l}）", "Skill link in place ({l})"))
                        }
                        LinkState::Other => {
                            let l = ctx.env.show(&link);
                            Step::Note(
                                Note::Occupied,
                                tr!(
                                    "{l} 已被占用（不是指向 Uniflo Skill 的软链），未改动",
                                    "{l} is taken (not a link to the Uniflo Skill), left alone"
                                ),
                            )
                        }
                    }
                }
            });
        }
        if let Some(h) = spec.hooks {
            if hook && let Some(ev) = h.context_event {
                context_hooks.push(HookAction {
                    harness: spec.id,
                    path: ctx.env.file(h.file),
                    format: h.format,
                    events: vec![ev],
                    command: edit::context_hook_command_for(&ctx.bin, spec.id),
                });
            }
            if message && !h.rewake_events.is_empty() {
                rewake_hooks.push(HookAction {
                    harness: spec.id,
                    path: ctx.env.file(h.file),
                    format: h.format,
                    events: h.rewake_events.to_vec(),
                    command: edit::rewake_hook_command_for(&ctx.bin, spec.id),
                });
            }
        }
        if message && let Some(w) = spec.watchdog {
            watchdogs.push(WatchdogAction {
                harness: spec.id,
                path: ctx.env.file(w.file),
                kind: w.kind,
                content: watchdog::render(w.kind, spec.id),
            });
        }
        items.push(Item { spec, steps });
    }
    let skill_file = shared.join("SKILL.md");
    let skill = (needs_skill && std::fs::read_to_string(&skill_file).ok().as_deref() != Some(crate::agent::SKILL))
        .then_some(skill_file);
    Plan {
        mode,
        items,
        skill,
        context_hooks,
        rewake_hooks,
        watchdogs,
        unskill: None,
        uncontext_hooks: Vec::new(),
        unlegacy_message_hooks,
        unrewake_hooks,
        unwatchdogs,
        undo: false,
    }
}

fn mcp_steps(ctx: &Ctx, d: &Detected, message: bool) -> Vec<Step> {
    let bin = ctx.bin.as_str();
    match &d.spec.mcp {
        Mcp::None => {
            let name = d.spec.name;
            vec![Step::Note(
                Note::Skipped,
                tr!("{name} 没有 MCP 客户端，改装 Skill", "{name} has no MCP client, Skill instead"),
            )]
        }
        Mcp::File { file, key, shape } => {
            let path = ctx.env.file(file);
            let want = edit::entry_with(*shape, bin, message);
            let text = std::fs::read_to_string(&path).ok();
            let key_str = key.join(".");
            match edit::json_set_path(text.as_deref(), key, &want) {
                Outcome::Write { .. } => vec![Step::Json { path, key: key_str, want }],
                o => vec![note_for(ctx, &path, &format!("{key_str}.uniflo"), o)],
            }
        }
        Mcp::Cli { add, remove, probe, toml_fallback } => {
            let (probe_path, found) = probe_cli(ctx, probe);
            let Some(cli) = &d.cli else {
                if *toml_fallback {
                    let text = std::fs::read_to_string(&probe_path).ok();
                    return match edit::toml_set_with(text.as_deref(), bin, message) {
                        Outcome::Write { .. } => vec![Step::Toml { path: probe_path, message }],
                        o => vec![note_for(ctx, &probe_path, "mcp_servers.uniflo", o)],
                    };
                }
                let bin = d.spec.bins[0];
                return vec![Step::Note(
                    Note::Skipped,
                    tr!(
                        "PATH 中没有 {bin}，无法用它的 mcp add 注册",
                        "no {bin} on PATH to register through its mcp add"
                    ),
                )];
            };
            let argv = |tpl: &[&str], with_msg: bool| -> Vec<String> {
                let mut v: Vec<String> = std::iter::once(cli.display().to_string())
                    .chain(tpl.iter().map(|w| if *w == "{bin}" { bin.to_owned() } else { (*w).to_owned() }))
                    .collect();
                if with_msg {
                    v.push("--message".to_owned());
                }
                v
            };
            match found {
                Some(Ok(Some((p, has_msg)))) if p == bin && has_msg == message => {
                    let f = ctx.env.show(&probe_path);
                    vec![Step::Note(Note::Unchanged, tr!("MCP 已就绪（{f}）", "MCP in place ({f})"))]
                }
                Some(Ok(Some(_))) => vec![Step::Run { argv: argv(add, message), first: Some(argv(remove, false)) }],
                Some(Err(())) => {
                    let f = ctx.env.show(&probe_path);
                    vec![Step::Note(
                        Note::Occupied,
                        tr!(
                            "{f} 中的 uniflo 条目不是 Uniflo 写入的，未覆盖",
                            "the uniflo entry in {f} was not written by Uniflo, left alone"
                        ),
                    )]
                }
                Some(Ok(None)) | None => vec![Step::Run { argv: argv(add, message), first: None }],
            }
        }
    }
}

/// The file a harness's `mcp add` writes, and what its `uniflo` entry is: `None` unreadable,
/// `Ok(None)` absent, `Ok(Some((program, message)))` Uniflo's, `Err(())` someone else's.
fn probe_cli(ctx: &Ctx, probe: &Probe) -> (PathBuf, Option<edit::ProbeResult>) {
    let (p, json) = match probe {
        Probe::Json(f) => (ctx.env.file(f), true),
        Probe::Toml(f) => (ctx.env.file(f), false),
    };
    let text = std::fs::read_to_string(&p).ok();
    let found = text.and_then(|t| if json { edit::probe_json_info(&t) } else { edit::probe_toml_info(&t) });
    (p, found)
}

fn note_for(ctx: &Ctx, path: &Path, what: &str, o: Outcome) -> Step {
    let f = ctx.env.show(path);
    match o {
        Outcome::Unchanged => Step::Note(Note::Unchanged, tr!("MCP 已就绪（{f}）", "MCP in place ({f})")),
        Outcome::Occupied => Step::Note(
            Note::Occupied,
            tr!(
                "{f} 中的 {what} 已被占用（不是 Uniflo 写入的），未覆盖",
                "{what} in {f} is taken (not written by Uniflo), left alone"
            ),
        ),
        Outcome::Invalid(e) => {
            Step::Note(Note::Skipped, tr!("{f} 解析失败，跳过：{e}", "cannot parse {f}, skipped: {e}"))
        }
        Outcome::Write { .. } => unreachable!("writes are steps"),
    }
}

fn uninstall_plan(ctx: &Ctx, st: &State) -> Plan {
    let detected = harness::detect(&ctx.env);
    let mut items = Vec::new();
    for (id, rec) in &st.harnesses {
        let Some(spec) = harness::lookup(id) else { continue };
        let mut steps = Vec::new();
        match &rec.mcp {
            Some(McpRec::Cli) => {
                let cli = detected.iter().find(|d| d.spec.id == spec.id).and_then(|d| d.cli.as_ref());
                match (&spec.mcp, cli) {
                    (Mcp::Cli { remove, probe, .. }, Some(cli)) => match probe_cli(ctx, probe) {
                        (_, Some(Ok(None))) => {}
                        (path, Some(Err(()))) => {
                            let f = ctx.env.show(&path);
                            steps.push(Step::Note(
                                Note::Occupied,
                                tr!(
                                    "{f} 中的 uniflo 已不是 Uniflo 写入的，保留",
                                    "the uniflo entry in {f} is no longer Uniflo's, kept"
                                ),
                            ))
                        }
                        _ => steps.push(Step::RunRemove {
                            argv: std::iter::once(cli.display().to_string())
                                .chain(remove.iter().map(|w| (*w).to_owned()))
                                .collect(),
                        }),
                    },
                    _ => {
                        let bin = spec.bins[0];
                        steps.push(Step::Note(
                            Note::Skipped,
                            tr!(
                                "PATH 中没有 {bin}，请手动移除 uniflo 条目",
                                "no {bin} on PATH: remove the uniflo entry yourself"
                            ),
                        ))
                    }
                }
            }
            Some(McpRec::Json { path, key, created }) => {
                steps.push(Step::JsonRemove { path: path.into(), key: key.clone(), created: created.clone() })
            }
            Some(McpRec::Toml { path, created }) => {
                steps.push(Step::TomlRemove { path: path.into(), created: created.clone() })
            }
            None => {}
        }
        if let Some(l) = &rec.link {
            steps.push(Step::Unlink { link: l.into() });
        }
        if !steps.is_empty() {
            items.push(Item { spec, steps });
        }
    }
    Plan {
        mode: Mode::None,
        items,
        skill: None,
        context_hooks: Vec::new(),
        rewake_hooks: Vec::new(),
        watchdogs: Vec::new(),
        unskill: st.skill.as_ref().map(PathBuf::from),
        uncontext_hooks: st.all_context_hook_recs(),
        unlegacy_message_hooks: st.all_legacy_message_hook_recs(),
        unrewake_hooks: st.rewake_hooks.values().cloned().collect(),
        unwatchdogs: st.watchdogs.values().cloned().collect(),
        undo: true,
    }
}

fn print_plan(ctx: &Ctx, p: &Plan, out: &mut dyn Write) -> Result<()> {
    if p.undo {
        writeln!(out, "\n{}", ui::section(&tr!("撤销计划", "Undo Plan"), ""))?;
    } else {
        let (label, bin) = (p.mode.label(), &ctx.bin);
        writeln!(
            out,
            "\n{}",
            ui::section(
                &tr!("接入计划 · {label}", "Setup Plan · {label}"),
                &tr!("{} 个 harness", "{} harnesses", p.items.len())
            )
        )?;
        writeln!(out, "  {} {}", ui::dim(&format!("{:<16}", "bin")), ui::dim(bin))?;
    }
    if let Some(f) = &p.skill {
        let f = ctx.env.show(f);
        writeln!(out, "  {} {}", ui::accent(&format!("{:<16}", "skill")), tr!("写入 {f}", "write {f}"))?;
    }
    if let Some(f) = &p.unskill {
        let f = ctx.env.show(Path::new(f));
        writeln!(out, "  {} {}", ui::accent(&format!("{:<16}", "skill")), tr!("删除 {f}", "delete {f}"))?;
    }
    for it in &p.items {
        for (i, s) in it.steps.iter().enumerate() {
            let id = if i == 0 { it.spec.id } else { "" };
            writeln!(out, "  {} {}", ui::bold(&format!("{id:<16}")), describe(ctx, s))?;
        }
    }
    for h in &p.context_hooks {
        let f = ctx.env.show(&h.path);
        let evs = h.events.join(" / ");
        writeln!(
            out,
            "  {} {}",
            ui::accent(&format!("{:<16}", format!("hook:{}", h.harness))),
            tr!("编辑 {f}：{evs} 注入上下文（改前备份）", "edit {f}: add {evs} context hook (backed up first)")
        )?;
    }
    for h in &p.uncontext_hooks {
        let f = ctx.env.show(Path::new(&h.path));
        writeln!(
            out,
            "  {} {}",
            ui::accent(&format!("{:<16}", format!("hook:{}", h.harness))),
            tr!(
                "编辑 {f}：移除 uniflo 的 SessionStart hook（改前备份）",
                "edit {f}: remove the uniflo SessionStart hook (backed up first)"
            )
        )?;
    }
    for h in &p.rewake_hooks {
        let f = ctx.env.show(&h.path);
        let evs = h.events.join(" / ");
        writeln!(
            out,
            "  {} {}",
            ui::accent(&format!("{:<16}", format!("rewake:{}", h.harness))),
            tr!(
                "编辑 {f}：{evs} 挂后台异步唤醒看门狗（asyncRewake，改前备份）",
                "edit {f}: add {evs} asyncRewake background watchdog hook (backed up first)"
            )
        )?;
    }
    for h in &p.unrewake_hooks {
        let f = ctx.env.show(Path::new(&h.path));
        writeln!(
            out,
            "  {} {}",
            ui::accent(&format!("{:<16}", format!("rewake:{}", h.harness))),
            tr!(
                "编辑 {f}：移除 uniflo 的 asyncRewake 唤醒 hook（改前备份）",
                "edit {f}: remove the uniflo asyncRewake hooks (backed up first)"
            )
        )?;
    }
    for h in &p.unlegacy_message_hooks {
        let f = ctx.env.show(Path::new(&h.path));
        writeln!(
            out,
            "  {} {}",
            ui::accent(&format!("{:<16}", format!("legacy:{}", h.harness))),
            tr!(
                "编辑 {f}：清理旧版拉取 hook（改前备份）",
                "edit {f}: clean up obsolete legacy pull hook (backed up first)"
            )
        )?;
    }
    for w in &p.watchdogs {
        let f = ctx.env.show(&w.path);
        writeln!(
            out,
            "  {} {}",
            ui::accent(&format!("{:<16}", format!("wd:{}", w.harness))),
            tr!(
                "写入 {f}：原生进程内 SSE 实时看门狗插件（零 input）",
                "write {f}: native in-process SSE watchdog plugin (zero input)"
            )
        )?;
    }
    for w in &p.unwatchdogs {
        let f = ctx.env.show(Path::new(&w.path));
        writeln!(
            out,
            "  {} {}",
            ui::accent(&format!("{:<16}", format!("wd:{}", w.harness))),
            tr!(
                "删除 {f}：移除 uniflo 原生看门狗插件（仅当由 Uniflo 管理）",
                "delete {f}: remove uniflo native watchdog plugin (only if managed by Uniflo)"
            )
        )?;
    }
    Ok(())
}

fn describe(ctx: &Ctx, s: &Step) -> String {
    let cli_name = |argv: &[String]| {
        Path::new(&argv[0]).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| argv[0].clone())
    };
    let show = |p: &Path| ctx.env.show(p);
    match s {
        Step::Run { argv, first: None } => {
            let cli = cli_name(argv);
            if argv.iter().any(|a| a == "--message") {
                tr!("注册 MCP（{cli} mcp add · 含 SSE 看门狗）", "register MCP ({cli} mcp add + SSE watchdog)")
            } else {
                tr!("注册 MCP（{cli} mcp add）", "register MCP ({cli} mcp add)")
            }
        }
        Step::Run { argv, first: Some(_) } => {
            let cli = cli_name(argv);
            if argv.iter().any(|a| a == "--message") {
                tr!(
                    "刷新 MCP（{cli} mcp remove + add · 含 SSE 看门狗）",
                    "refresh MCP ({cli} mcp remove + add + SSE watchdog)"
                )
            } else {
                tr!("刷新 MCP（{cli} mcp remove + add）", "refresh MCP ({cli} mcp remove + add)")
            }
        }
        Step::Json { path, key, want } => {
            if edit::entry_has_message(want) {
                tr!(
                    "编辑 {}：写入 {key}.uniflo（含 SSE 看门狗，改前备份）",
                    "edit {}: set {key}.uniflo (+ SSE watchdog, backed up first)",
                    show(path)
                )
            } else {
                tr!("编辑 {}：写入 {key}.uniflo（改前备份）", "edit {}: set {key}.uniflo (backed up first)", show(path))
            }
        }
        Step::Toml { path, message } => {
            if *message {
                tr!(
                    "编辑 {}：写入 [mcp_servers.uniflo]（含 SSE 看门狗，改前备份）",
                    "edit {}: set [mcp_servers.uniflo] (+ SSE watchdog, backed up first)",
                    show(path)
                )
            } else {
                tr!(
                    "编辑 {}：写入 [mcp_servers.uniflo]（改前备份）",
                    "edit {}: set [mcp_servers.uniflo] (backed up first)",
                    show(path)
                )
            }
        }
        Step::Link { link, target } => tr!("Skill 软链 {} → {}", "Skill link {} → {}", show(link), target.display()),
        Step::Shared => tr!("Skill：读取 ~/.agents/skills，无需软链", "Skill: reads ~/.agents/skills, no link needed"),
        Step::RunRemove { argv } => {
            let cli = cli_name(argv);
            tr!("移除 MCP（{cli} mcp remove）", "remove MCP ({cli} mcp remove)")
        }
        Step::JsonRemove { path, key, .. } => {
            tr!("编辑 {}：移除 {key}.uniflo（改前备份）", "edit {}: remove {key}.uniflo (backed up first)", show(path))
        }
        Step::TomlRemove { path, .. } => tr!(
            "编辑 {}：移除 [mcp_servers.uniflo]（改前备份）",
            "edit {}: remove [mcp_servers.uniflo] (backed up first)",
            show(path)
        ),
        Step::Unlink { link } => tr!(
            "删除软链 {}（仅当它指向 Uniflo Skill）",
            "delete link {} (only if it points at the Uniflo Skill)",
            show(link)
        ),
        Step::Note(_, text) => text.clone(),
    }
}

/// Carry out a plan, recording into `st` and printing one line per harness.
fn apply(ctx: &Ctx, p: &Plan, st: &mut State, out: &mut dyn Write) -> Result<()> {
    if let Some(f) = &p.skill {
        std::fs::create_dir_all(f.parent().context("skill dir")?)?;
        std::fs::write(f, crate::agent::SKILL).with_context(|| format!("write {}", f.display()))?;
    }
    if p.items.iter().any(|it| it.steps.iter().any(|s| matches!(s, Step::Link { .. } | Step::Shared))) {
        let f = ctx.skill_dir().join("SKILL.md");
        st.skill = Some(f.display().to_string());
        st.files.push(f.display().to_string());
    }
    for it in &p.items {
        let rec = st.harnesses.entry(it.spec.id.to_owned()).or_default();
        let mut worst = 0u8;
        let mut msgs: Vec<String> = Vec::new();
        let mut bump = |rank: u8, msg: String| {
            worst = worst.max(rank);
            msgs.push(msg);
        };
        for s in &it.steps {
            match exec(ctx, s, rec, &mut st.files, &mut st.links, &mut st.backups) {
                Ok(Some(done)) => bump(1, done),
                Ok(None) => {}
                Err(StepErr::Note(Note::Unchanged, m)) => bump(0, m),
                Err(StepErr::Note(Note::Skipped, m)) => bump(2, m),
                Err(StepErr::Note(Note::Occupied, m)) => bump(3, m),
                Err(StepErr::Failed(m)) => bump(4, m),
            }
        }
        let (rank, msg) = (worst, msgs.join(" · "));
        let done = if p.undo { "removed" } else { "connected" };
        rec.result = ["unchanged", done, "skipped", "occupied", "failed"][rank as usize].to_owned();
        rec.detail = (!msg.is_empty()).then(|| msg.clone());
        let mark = [Mark::Ok, Mark::Ok, Mark::Info, Mark::Warn, Mark::Fail][rank as usize];
        writeln!(out, "{}", step(mark, &format!("{:<12} {msg}", it.spec.id)))?;
    }
    for h in &p.context_hooks {
        let text = std::fs::read_to_string(&h.path).ok();
        match edit::multi_hooks_set(text.as_deref(), h.format, &h.events, &h.command) {
            Outcome::Write { text, created } => {
                let b = edit::write(&h.path, &text, &ctx.stamp)?;
                st.backups.extend(b.map(|b| b.display().to_string()));
                st.files.push(h.path.display().to_string());
                let created = match st.context_hooks.get(h.harness) {
                    Some(old) if created.is_empty() => old.created.clone(),
                    _ => created,
                };
                if h.harness == "claude" {
                    st.hook = Some(FileRec { path: h.path.display().to_string(), created: created.clone() });
                }
                st.context_hooks.insert(
                    h.harness.to_owned(),
                    HookRec {
                        harness: h.harness.to_owned(),
                        path: h.path.display().to_string(),
                        format: h.format,
                        events: h.events.iter().map(|s| (*s).to_owned()).collect(),
                        created,
                    },
                );
                writeln!(
                    out,
                    "{}",
                    step(Mark::Ok, &format!("{:<12} {}", format!("hook:{}", h.harness), ctx.env.show(&h.path)))
                )?;
            }
            Outcome::Unchanged => {
                let rec = HookRec {
                    harness: h.harness.to_owned(),
                    path: h.path.display().to_string(),
                    format: h.format,
                    events: h.events.iter().map(|s| (*s).to_owned()).collect(),
                    created: Vec::new(),
                };
                if h.harness == "claude" {
                    st.hook.get_or_insert_with(|| FileRec { path: h.path.display().to_string(), created: Vec::new() });
                }
                st.context_hooks.entry(h.harness.to_owned()).or_insert(rec);
            }
            o => writeln!(out, "{}", step(Mark::Info, &format!("{:<12} {o:?}", format!("hook:{}", h.harness))))?,
        }
    }
    // Remove hooks in LIFO order (rewake -> legacy message -> context) so whichever hook originally
    // created `hooks` / the file removes the empty container/file cleanly last.
    for h in &p.unrewake_hooks {
        let path = PathBuf::from(&h.path);
        let text = std::fs::read_to_string(&path).ok();
        let evs: Vec<&str> = h.events.iter().map(String::as_str).collect();
        if let Outcome::Write { text, .. } = edit::rewake_hooks_remove(text.as_deref(), &evs, &h.created) {
            let b =
                if text.is_empty() { edit::delete(&path, &ctx.stamp)? } else { edit::write(&path, &text, &ctx.stamp)? };
            st.backups.extend(b.map(|b| b.display().to_string()));
            writeln!(
                out,
                "{}",
                step(
                    Mark::Ok,
                    &format!(
                        "{:<12} {}",
                        format!("rewake:{}", h.harness),
                        tr!("已移除 {}", "removed {}", ctx.env.show(&path))
                    )
                )
            )?;
        }
    }
    for h in &p.unlegacy_message_hooks {
        let path = PathBuf::from(&h.path);
        let text = std::fs::read_to_string(&path).ok();
        let evs: Vec<&str> = h.events.iter().map(String::as_str).collect();
        if let Outcome::Write { text, .. } =
            edit::legacy_message_hooks_remove(text.as_deref(), &h.format, &evs, &h.created)
        {
            let b =
                if text.is_empty() { edit::delete(&path, &ctx.stamp)? } else { edit::write(&path, &text, &ctx.stamp)? };
            st.backups.extend(b.map(|b| b.display().to_string()));
            writeln!(
                out,
                "{}",
                step(
                    Mark::Ok,
                    &format!(
                        "{:<12} {}",
                        format!("legacy:{}", h.harness),
                        tr!("已清理旧版拉取 hook {}", "cleaned up legacy pull hook {}", ctx.env.show(&path))
                    )
                )
            )?;
        }
    }
    for h in &p.uncontext_hooks {
        let path = PathBuf::from(&h.path);
        let text = std::fs::read_to_string(&path).ok();
        let evs: Vec<&str> = h.events.iter().map(String::as_str).collect();
        if let Outcome::Write { text, .. } = edit::multi_hooks_remove(text.as_deref(), h.format, &evs, &h.created) {
            let b =
                if text.is_empty() { edit::delete(&path, &ctx.stamp)? } else { edit::write(&path, &text, &ctx.stamp)? };
            st.backups.extend(b.map(|b| b.display().to_string()));
            writeln!(
                out,
                "{}",
                step(
                    Mark::Ok,
                    &format!(
                        "{:<12} {}",
                        format!("hook:{}", h.harness),
                        tr!("已移除 {}", "removed {}", ctx.env.show(&path))
                    )
                )
            )?;
        }
    }
    for h in &p.rewake_hooks {
        let text = std::fs::read_to_string(&h.path).ok();
        match edit::rewake_hooks_set(text.as_deref(), &h.events, &h.command) {
            Outcome::Write { text, created } => {
                let b = edit::write(&h.path, &text, &ctx.stamp)?;
                st.backups.extend(b.map(|b| b.display().to_string()));
                st.files.push(h.path.display().to_string());
                let created = match st.rewake_hooks.get(h.harness) {
                    Some(old) if created.is_empty() => old.created.clone(),
                    _ => created,
                };
                st.rewake_hooks.insert(
                    h.harness.to_owned(),
                    HookRec {
                        harness: h.harness.to_owned(),
                        path: h.path.display().to_string(),
                        format: h.format,
                        events: h.events.iter().map(|s| (*s).to_owned()).collect(),
                        created,
                    },
                );
                writeln!(
                    out,
                    "{}",
                    step(Mark::Ok, &format!("{:<12} {}", format!("rewake:{}", h.harness), ctx.env.show(&h.path)))
                )?;
            }
            Outcome::Unchanged => {
                let rec = HookRec {
                    harness: h.harness.to_owned(),
                    path: h.path.display().to_string(),
                    format: h.format,
                    events: h.events.iter().map(|s| (*s).to_owned()).collect(),
                    created: Vec::new(),
                };
                st.rewake_hooks.entry(h.harness.to_owned()).or_insert(rec);
            }
            o => writeln!(out, "{}", step(Mark::Info, &format!("{:<12} {o:?}", format!("rewake:{}", h.harness))))?,
        }
    }
    for w in &p.watchdogs {
        let existing = std::fs::read_to_string(&w.path).ok();
        match watchdog::file_set(existing.as_deref(), &w.content) {
            Outcome::Write { text, .. } => {
                let b = edit::write(&w.path, &text, &ctx.stamp)?;
                st.backups.extend(b.map(|b| b.display().to_string()));
                st.files.push(w.path.display().to_string());
                st.watchdogs.insert(
                    w.harness.to_owned(),
                    WatchdogRec { harness: w.harness.to_owned(), path: w.path.display().to_string(), kind: w.kind },
                );
                writeln!(
                    out,
                    "{}",
                    step(Mark::Ok, &format!("{:<12} {}", format!("wd:{}", w.harness), ctx.env.show(&w.path)))
                )?;
            }
            Outcome::Unchanged => {
                st.watchdogs.entry(w.harness.to_owned()).or_insert_with(|| WatchdogRec {
                    harness: w.harness.to_owned(),
                    path: w.path.display().to_string(),
                    kind: w.kind,
                });
            }
            Outcome::Occupied => {
                let f = ctx.env.show(&w.path);
                writeln!(
                    out,
                    "{}",
                    step(
                        Mark::Warn,
                        &format!(
                            "{:<12} {}",
                            format!("wd:{}", w.harness),
                            tr!("{f} 不是 Uniflo 写入的，未覆盖", "{f} is not managed by Uniflo, left alone")
                        )
                    )
                )?;
            }
            Outcome::Invalid(e) => {
                writeln!(out, "{}", step(Mark::Info, &format!("{:<12} {e}", format!("wd:{}", w.harness))))?;
            }
        }
    }
    for w in &p.unwatchdogs {
        let path = PathBuf::from(&w.path);
        let existing = std::fs::read_to_string(&path).ok();
        match watchdog::file_remove(existing.as_deref()) {
            Outcome::Write { .. } => {
                let b = edit::delete(&path, &ctx.stamp)?;
                st.backups.extend(b.map(|b| b.display().to_string()));
                writeln!(
                    out,
                    "{}",
                    step(
                        Mark::Ok,
                        &format!(
                            "{:<12} {}",
                            format!("wd:{}", w.harness),
                            tr!("已移除 {}", "removed {}", ctx.env.show(&path))
                        )
                    )
                )?;
            }
            Outcome::Occupied => {
                let f = ctx.env.show(&path);
                writeln!(
                    out,
                    "{}",
                    step(
                        Mark::Warn,
                        &format!(
                            "{:<12} {}",
                            format!("wd:{}", w.harness),
                            tr!("{f} 已不是 Uniflo 写入的，保留", "{f} is no longer Uniflo's, kept")
                        )
                    )
                )?;
            }
            Outcome::Unchanged | Outcome::Invalid(_) => {}
        }
    }
    if let Some(f) = &p.unskill {
        if f.is_file() {
            std::fs::remove_file(f)?;
        }
        if let Some(d) = f.parent() {
            let _ = std::fs::remove_dir(d);
        }
    }
    Ok(())
}

enum StepErr {
    Note(Note, String),
    Failed(String),
}

/// One step; `Ok(Some(msg))` when it changed something.
fn exec(
    ctx: &Ctx,
    s: &Step,
    rec: &mut Rec,
    files: &mut Vec<String>,
    links: &mut Vec<String>,
    backups: &mut Vec<String>,
) -> Result<Option<String>, StepErr> {
    let failed = |e: anyhow::Error| StepErr::Failed(format!("{e:#}"));
    match s {
        Step::Note(n, m) => Err(StepErr::Note(*n, m.clone())),
        Step::Run { argv, first } => {
            if let Some(f) = first {
                run_cli(ctx, f).map_err(StepErr::Failed)?;
            }
            run_cli(ctx, argv).map_err(StepErr::Failed)?;
            rec.mcp = Some(McpRec::Cli);
            let cli = Path::new(&argv[0]).file_name().unwrap_or_default().to_string_lossy().into_owned();
            Ok(Some(tr!("已用 {cli} mcp add 注册", "registered with {cli} mcp add")))
        }
        Step::RunRemove { argv } => {
            run_cli(ctx, argv).map_err(StepErr::Failed)?;
            rec.mcp = None;
            Ok(Some(tr!("已移除 uniflo", "removed uniflo")))
        }
        Step::Json { path, key, want } => {
            let text = std::fs::read_to_string(path).ok();
            match edit::json_set(text.as_deref(), key, want) {
                Outcome::Write { text, created } => {
                    let b = edit::write(path, &text, &ctx.stamp).map_err(failed)?;
                    backups.extend(b.map(|b| b.display().to_string()));
                    files.push(path.display().to_string());
                    let created = match &rec.mcp {
                        Some(McpRec::Json { created: old, .. }) if created.is_empty() => old.clone(),
                        _ => created,
                    };
                    rec.mcp = Some(McpRec::Json { path: path.display().to_string(), key: key.clone(), created });
                    Ok(Some(tr!("已写入 {}", "wrote {}", ctx.env.show(path))))
                }
                o => match note_for(ctx, path, &format!("{key}.uniflo"), o) {
                    Step::Note(n, m) => Err(StepErr::Note(n, m)),
                    _ => Ok(None),
                },
            }
        }
        Step::Toml { path, message } => {
            let text = std::fs::read_to_string(path).ok();
            match edit::toml_set_with(text.as_deref(), &ctx.bin, *message) {
                Outcome::Write { text, created } => {
                    let b = edit::write(path, &text, &ctx.stamp).map_err(failed)?;
                    backups.extend(b.map(|b| b.display().to_string()));
                    files.push(path.display().to_string());
                    let created = match &rec.mcp {
                        Some(McpRec::Toml { created: old, .. }) if created.is_empty() => old.clone(),
                        _ => created,
                    };
                    rec.mcp = Some(McpRec::Toml { path: path.display().to_string(), created });
                    Ok(Some(tr!("已写入 {}", "wrote {}", ctx.env.show(path))))
                }
                o => match note_for(ctx, path, "mcp_servers.uniflo", o) {
                    Step::Note(n, m) => Err(StepErr::Note(n, m)),
                    _ => Ok(None),
                },
            }
        }
        Step::JsonRemove { path, key, created } => {
            remove_file_entry(ctx, path, created, backups, rec, |t, c| edit::json_remove(t, key, c))
        }
        Step::TomlRemove { path, created } => remove_file_entry(ctx, path, created, backups, rec, edit::toml_remove),
        Step::Link { link, target } => {
            std::fs::create_dir_all(link.parent().unwrap_or(Path::new("."))).map_err(|e| failed(e.into()))?;
            symlink(target, link)
                .map_err(|e| failed(anyhow::Error::from(e).context(format!("link {}", link.display()))))?;
            links.push(link.display().to_string());
            rec.link = Some(link.display().to_string());
            Ok(Some(tr!("Skill 软链 {}", "Skill link {}", ctx.env.show(link))))
        }
        Step::Shared => Ok(Some(tr!("Skill 在 ~/.agents/skills", "Skill in ~/.agents/skills"))),
        Step::Unlink { link } => {
            let shared = ctx.skill_dir();
            let target = relative(link.parent().unwrap_or(Path::new("/")), &shared);
            match link_state(link, &target, &shared) {
                LinkState::Ours => {
                    unlink(link).map_err(|e| failed(e.into()))?;
                    rec.link = None;
                    Ok(Some(tr!("已删除软链 {}", "deleted link {}", ctx.env.show(link))))
                }
                LinkState::Missing => {
                    rec.link = None;
                    Ok(None)
                }
                LinkState::Other => {
                    let l = ctx.env.show(link);
                    Err(StepErr::Note(
                        Note::Occupied,
                        tr!("{l} 不再指向 Uniflo Skill，保留", "{l} no longer points at the Uniflo Skill, kept"),
                    ))
                }
            }
        }
    }
}

fn remove_file_entry(
    ctx: &Ctx,
    path: &Path,
    created: &[String],
    backups: &mut Vec<String>,
    rec: &mut Rec,
    f: impl Fn(Option<&str>, &[String]) -> Outcome,
) -> Result<Option<String>, StepErr> {
    let text = std::fs::read_to_string(path).ok();
    match f(text.as_deref(), created) {
        Outcome::Write { text, .. } => {
            let b = if text.is_empty() { edit::delete(path, &ctx.stamp) } else { edit::write(path, &text, &ctx.stamp) };
            let b = b.map_err(|e| StepErr::Failed(format!("{e:#}")))?;
            backups.extend(b.map(|b| b.display().to_string()));
            rec.mcp = None;
            Ok(Some(tr!("已从 {} 移除 uniflo", "removed uniflo from {}", ctx.env.show(path))))
        }
        Outcome::Unchanged => {
            rec.mcp = None;
            Ok(None)
        }
        Outcome::Occupied => {
            let f = ctx.env.show(path);
            Err(StepErr::Note(
                Note::Occupied,
                tr!("{f} 中的 uniflo 不是 Uniflo 写入的，保留", "the uniflo entry in {f} is not Uniflo's, kept"),
            ))
        }
        Outcome::Invalid(e) => {
            let f = ctx.env.show(path);
            Err(StepErr::Note(Note::Skipped, tr!("{f} 解析失败，未改动：{e}", "cannot parse {f}, left unchanged: {e}")))
        }
    }
}

/// Run a harness CLI without a terminal, at most a minute. In a sandbox (`UNIFLO_HOME`) it sees
/// that directory as `HOME` and none of its own config-dir overrides.
fn run_cli(ctx: &Ctx, argv: &[String]) -> Result<(), String> {
    let mut cmd = uniflo_core::util::silent_cmd(&argv[0]);
    cmd.args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if ctx.env.sandboxed {
        cmd.env("HOME", &ctx.env.home).env_remove("CLAUDE_CONFIG_DIR").env_remove("CODEX_HOME");
    }
    let mut child = cmd.spawn().map_err(|e| format!("{}: {e}", argv[0]))?;
    let t0 = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if t0.elapsed() > Duration::from_secs(60) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} timed out", argv[0]));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e.to_string()),
        }
    };
    if status.success() {
        return Ok(());
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    let last = text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("").to_owned();
    Err(format!("exit {}: {last}", status.code().unwrap_or(-1)))
}

enum LinkState {
    Missing,
    /// A symlink to the Uniflo Skill directory.
    Ours,
    Other,
}

fn link_state(link: &Path, target: &Path, shared: &Path) -> LinkState {
    match std::fs::symlink_metadata(link) {
        Err(_) => LinkState::Missing,
        Ok(md) if md.file_type().is_symlink() => {
            let same = std::fs::read_link(link).is_ok_and(|t| t == target)
                || std::fs::canonicalize(link)
                    .ok()
                    .zip(std::fs::canonicalize(shared).ok())
                    .is_some_and(|(a, b)| a == b);
            if same { LinkState::Ours } else { LinkState::Other }
        }
        Ok(_) => LinkState::Other,
    }
}

fn unlink(link: &Path) -> std::io::Result<()> {
    std::fs::remove_file(link).or_else(|_| std::fs::remove_dir(link))
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    match std::os::windows::fs::symlink_dir(target, link) {
        Err(e) if e.raw_os_error() == Some(1314) => {
            let abs = if target.is_absolute() {
                target.to_path_buf()
            } else {
                link.parent().unwrap_or(Path::new(".")).join(target)
            };
            let abs = uniflo_core::install::canon(&abs);
            let out = uniflo_core::util::silent_cmd("cmd").args(["/c", "mklink", "/J"]).arg(link).arg(&abs).output()?;
            if out.status.success() { Ok(()) } else { Err(e) }
        }
        other => other,
    }
}

/// `to` relative to the directory `from` (both absolute): `~/.claude/skills` → `../../.agents/skills/uniflo`.
fn relative(from: &Path, to: &Path) -> PathBuf {
    let f: Vec<Component> = from.components().collect();
    let t: Vec<Component> = to.components().collect();
    let common = f.iter().zip(&t).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..f.len() {
        out.push("..");
    }
    for c in &t[common..] {
        out.push(c.as_os_str());
    }
    out
}

#[cfg(test)]
mod tests;
