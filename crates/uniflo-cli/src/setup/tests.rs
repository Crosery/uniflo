//! The setup flow against a temporary home with no harness executables on `PATH`: every write
//! goes through the file editors, nothing outside the temp directory is touched.

use super::*;
use serde_json::{Value, json};

const BIN: &str = "/opt/uniflo/bin/uniflo";

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Home {
        Home { dir: tempfile::tempdir().unwrap() }
    }

    fn path(&self, rel: &str) -> PathBuf {
        rel.split('/').filter(|s| !s.is_empty()).fold(self.dir.path().to_path_buf(), |p, c| p.join(c))
    }

    fn write(&self, rel: &str, text: &str) {
        let p = self.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.path(rel)).unwrap()
    }

    fn json(&self, rel: &str) -> Value {
        serde_json::from_str(&self.read(rel)).unwrap()
    }

    fn ctx(&self) -> Ctx {
        Ctx {
            env: Env { home: self.path(""), path: vec![], sandboxed: true, claude_config_dir: None, codex_home: None },
            bin: BIN.into(),
            state_path: self.path("config/uniflo/setup.json"),
            stamp: "20261009-120000".into(),
            var: |_| None,
        }
    }

    fn setup(&self, args: SetupArgs, tty: bool, input: &str) -> String {
        let mut out = Vec::new();
        flow(&self.ctx(), &args, tty, &mut input.as_bytes(), &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn state(&self) -> State {
        State::load(&self.path("config/uniflo/setup.json")).unwrap()
    }

    /// Every file and symlink under the home: relative path → content or `-> target`.
    fn snapshot(&self) -> BTreeMap<String, String> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                let rel = p.strip_prefix(root).unwrap().display().to_string().replace('\\', "/");
                let ft = e.file_type().unwrap();
                if ft.is_symlink() {
                    out.insert(
                        rel,
                        format!("-> {}", std::fs::read_link(&p).unwrap().display().to_string().replace('\\', "/")),
                    );
                } else if ft.is_dir() {
                    walk(root, &p, out);
                } else {
                    out.insert(rel, std::fs::read_to_string(&p).unwrap_or_default());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(self.dir.path(), self.dir.path(), &mut out);
        out
    }
}

fn args(f: impl FnOnce(&mut SetupArgs)) -> SetupArgs {
    let mut a = SetupArgs::default();
    f(&mut a);
    a
}

const CURSOR: &str = "{\n  \"mcpServers\": {\n    \"zeta\": {\"command\": \"z\"},\n    \"alpha\": {\"command\": \"a\"}\n  },\n  \"theme\": \"dark\"\n}\n";
const OMP: &str = "{\n  \"$schema\": \"x\",\n  \"mcpServers\": {\n    \"codegraph\": {\"type\": \"stdio\", \"command\": \"cg\", \"args\": []}\n  }\n}\n";
const OPENCODE: &str = "{\n  \"$schema\": \"https://opencode.ai/config.json\",\n  \"model\": \"m\"\n}\n";
const QWEN: &str = "{\n  // user comment\n  \"mcpServers\": {}\n}\n";
const KIRO: &str =
    "{\n  \"mcpServers\": {\n    \"uniflo\": {\"command\": \"npx\", \"args\": [\"someone-elses-uniflo\"]}\n  }\n}\n";

fn fixture() -> Home {
    let h = Home::new();
    h.write(".cursor/mcp.json", CURSOR);
    h.write(".omp/agent/mcp.json", OMP);
    h.write(".config/opencode/opencode.json", OPENCODE);
    h.write(".qwen/settings.json", QWEN);
    h.write(".kiro/settings/mcp.json", KIRO);
    std::fs::create_dir_all(h.path(".claude/skills/existing-skill")).unwrap();
    std::fs::create_dir_all(h.path(".codex")).unwrap();
    std::fs::create_dir_all(h.path(".gemini")).unwrap();
    h
}

/// Scenario: 直接编辑配置文件与 Skill 软链（隔离 HOME）.
#[test]
fn both_edits_files_links_skill_and_uninstalls_symmetrically() {
    let h = fixture();
    let before = h.snapshot();
    let out = h.setup(args(|a| (a.both, a.yes) = (true, true)), false, "");

    // New entries appended, existing ones and their order untouched.
    let cursor = h.json(".cursor/mcp.json");
    let keys: Vec<&String> = cursor["mcpServers"].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["zeta", "alpha", "uniflo"]);
    assert_eq!(cursor["mcpServers"]["uniflo"], json!({"command": BIN, "args": ["mcp"]}));
    let top: Vec<&String> = cursor.as_object().unwrap().keys().collect();
    assert_eq!(top, ["mcpServers", "theme"]);
    assert_eq!(
        h.json(".omp/agent/mcp.json")["mcpServers"]["uniflo"],
        json!({"type":"stdio","command":BIN,"args":["mcp"]})
    );
    let oc = h.json(".config/opencode/opencode.json");
    assert_eq!(oc["mcp"]["uniflo"]["command"], json!([BIN, "mcp"]), "opencode command is an array");
    assert_eq!(oc.as_object().unwrap().keys().collect::<Vec<_>>(), ["$schema", "model", "mcp"]);
    for f in [".cursor/mcp.json", ".omp/agent/mcp.json", ".config/opencode/opencode.json"] {
        let b = h.path(&format!("{f}.bak-uniflo-20261009-120000"));
        assert_eq!(std::fs::read_to_string(&b).unwrap(), before[f], "{f} backed up before the change");
    }
    // Codex has no CLI on PATH: its TOML is written with toml_edit.
    assert!(h.read(".codex/config.toml").contains("[mcp_servers.uniflo]"));

    // Parse failure and someone else's entry: reported, untouched.
    assert_eq!(h.read(".qwen/settings.json"), QWEN);
    assert!(out.lines().any(|l| l.contains("qwen") && l.contains("解析失败")), "{out}");
    assert_eq!(h.read(".kiro/settings/mcp.json"), KIRO);
    assert!(
        out.lines().any(|l| l.contains("kiro") && l.contains(crate::update::MARKS[2]) && l.contains("未覆盖")),
        "{out}"
    );
    assert!(!h.path(".qwen/settings.json.bak-uniflo-20261009-120000").exists());

    // The Skill: one real file, relative links only where the harness does not read ~/.agents/skills.
    let skill = h.path(".agents/skills/uniflo/SKILL.md");
    assert!(skill.is_file() && !skill.is_symlink());
    assert_eq!(std::fs::read_to_string(&skill).unwrap(), crate::agent::SKILL);
    let link = h.path(".claude/skills/uniflo");
    assert!(
        std::fs::read_link(&link).unwrap() == Path::new("../../.agents/skills/uniflo")
            || std::fs::canonicalize(&link).ok() == std::fs::canonicalize(h.path(".agents/skills/uniflo")).ok()
    );
    assert!(link.join("SKILL.md").is_file());
    assert!(std::fs::read_link(h.path(".kiro/skills/uniflo")).is_ok());
    for shared in [".codex/skills", ".gemini/skills", ".omp/agent/skills", ".config/opencode/skills"] {
        assert!(!h.path(shared).exists(), "{shared}: reads ~/.agents/skills, no link");
    }
    assert!(!h.path(".pi").exists() && !h.path(".copilot").exists(), "undetected harnesses get nothing");

    let st = h.state();
    assert_eq!(st.mode, Some(Mode::Both));
    assert_eq!(st.harnesses["qwen"].result, "skipped");
    assert_eq!(st.harnesses["kiro"].result, "occupied");
    assert_eq!(st.harnesses["cursor"].result, "connected");
    assert!(st.links.iter().any(|l| l.replace('\\', "/").ends_with(".claude/skills/uniflo")));
    assert_eq!(st.backups.len(), 3);

    // Again: nothing to do, no new backups.
    let harness_files = |h: &Home| {
        let mut s = h.snapshot();
        s.retain(|k, _| !k.starts_with("config/"));
        s
    };
    let snap = harness_files(&h);
    let out = h.setup(args(|a| (a.both, a.yes) = (true, true)), false, "");
    assert_eq!(harness_files(&h), snap, "second run changes nothing:\n{out}");
    assert!(out.contains("已就绪"), "{out}");

    // Uninstall: only Uniflo's entries and links go; backups stay; everything else as before.
    h.setup(args(|a| (a.uninstall, a.yes) = (true, true)), false, "");
    let after = h.snapshot();
    for (k, v) in &before {
        if k.ends_with(".json") {
            assert_eq!(
                serde_json::from_str::<Value>(&after[k]).ok(),
                serde_json::from_str::<Value>(v).ok(),
                "{k} back to the original content"
            );
        } else {
            assert_eq!(&after[k], v, "{k}");
        }
    }
    let cursor = h.json(".cursor/mcp.json");
    assert_eq!(cursor["mcpServers"].as_object().unwrap().keys().collect::<Vec<_>>(), ["zeta", "alpha"]);
    assert!(!h.path(".claude/skills/uniflo").exists() && h.path(".claude/skills/existing-skill").is_dir());
    assert!(!skill.exists());
    assert!(!h.path(".codex/config.toml").exists(), "created by setup, removed when empty again");
    assert!(after.keys().filter(|k| k.contains(".bak-uniflo-")).count() >= 3, "backups kept");
    let st = h.state();
    assert!(st.harnesses.is_empty() && st.asked && st.mode.is_none());
}

/// Uninstall leaves a link that no longer points at the Skill, and a `uniflo` entry a user put
/// back, alone.
#[test]
fn uninstall_only_touches_what_is_still_uniflos() {
    let h = fixture();
    h.setup(args(|a| (a.both, a.yes) = (true, true)), false, "");
    super::unlink(&h.path(".claude/skills/uniflo")).unwrap();
    let other = h.path("somewhere-else");
    std::fs::create_dir_all(&other).unwrap();
    super::symlink(&other, &h.path(".claude/skills/uniflo")).unwrap();
    let mut cursor = h.json(".cursor/mcp.json");
    cursor["mcpServers"]["uniflo"] = json!({"command": "npx", "args": ["mine"]});
    h.write(".cursor/mcp.json", &cursor.to_string());
    let out = h.setup(args(|a| (a.uninstall, a.yes) = (true, true)), false, "");
    assert_eq!(std::fs::canonicalize(h.path(".claude/skills/uniflo")).unwrap(), std::fs::canonicalize(&other).unwrap());
    assert_eq!(h.json(".cursor/mcp.json")["mcpServers"]["uniflo"]["command"], "npx");
    assert!(out.contains("保留"), "{out}");
}

/// Scenario: 非交互、dry-run 与触发时机 — no terminal, no `--yes`: plan only.
#[test]
fn without_a_terminal_only_the_plan_is_printed() {
    let h = fixture();
    let before = h.snapshot();
    for a in [args(|_| {}), args(|a| a.dry_run = true), args(|a| (a.dry_run, a.yes) = (true, true))] {
        let out = h.setup(a, false, "");
        assert!(out.contains("cursor") && out.contains("编辑 ~/.cursor/mcp.json"), "{out}");
        assert!(out.contains("未写入任何文件"), "{out}");
    }
    let out = h.setup(args(|a| a.dry_run = true), true, "");
    assert!(out.contains("预演"), "a terminal does not turn a dry run into a write: {out}");
    assert_eq!(h.snapshot(), before);
    assert!(!h.path("config/uniflo/setup.json").exists());
}

#[test]
fn interactive_questions_and_confirmation() {
    let h = fixture();
    // Skill only, harnesses 1 and claude by id, no hook, no messaging, then decline the plan.
    let out = h.setup(args(|_| {}), true, "2\n1,cursor\nn\nn\nn\n");
    assert!(out.contains("接入方式") && out.contains("检测到") && out.contains("已取消"), "{out}");
    assert!(!h.path(".agents").exists());
    // The same questions in English.
    crate::i18n::set_zh(false);
    let out = h.setup(args(|_| {}), true, "2\n1,cursor\nn\nn\nn\n");
    crate::i18n::set_zh(true);
    assert!(
        out.contains("How should agents connect?") && out.contains("harnesses found") && out.contains("Apply?"),
        "{out}"
    );
    assert!(out.contains("cancelled, nothing written") && !out.contains("接入"), "{out}");
    assert!(!h.path(".agents").exists());
    // MCP for claude + cursor with the SessionStart hook, messaging left at default (no), confirmed.
    let out = h.setup(args(|_| {}), true, "\nclaude,cursor\ny\n\n\n");
    assert!(out.contains("SessionStart"), "{out}");
    let settings = h.json(".claude/settings.json");
    let cmd = settings["hooks"]["SessionStart"][0]["hooks"][0]["command"].as_str().unwrap();
    assert_eq!(cmd, edit::hook_command(BIN));
    assert!(settings["hooks"].get("Stop").is_none(), "asyncRewake hook stays off by default");
    assert_eq!(h.json(".cursor/mcp.json")["mcpServers"]["uniflo"], json!({"command": BIN, "args": ["mcp"]}));
    assert_eq!(h.state().harnesses["claude"].result, "skipped", "no claude CLI on PATH");
    assert!(h.state().hook.is_some());
    assert!(!h.state().message && h.state().rewake_hooks.is_empty() && h.state().watchdogs.is_empty());
    h.setup(args(|a| (a.uninstall, a.yes) = (true, true)), false, "");
    assert!(!h.path(".claude/settings.json").exists(), "created only for the hook, removed with it");
    // Choosing "skip" is remembered.
    let h = fixture();
    h.setup(args(|_| {}), true, "4\n");
    let st = h.state();
    assert!(st.asked && st.mode.is_none());
    assert!(!should_ask_first_run(true, |_| None, Some(&st)));
}

#[test]
fn first_run_prompt_gating() {
    let none = |_: &str| None;
    assert!(should_ask_first_run(true, none, None));
    assert!(!should_ask_first_run(false, none, None), "never outside a terminal");
    assert!(!should_ask_first_run(true, |k| (k == "CI").then(|| "true".into()), None));
    assert!(!should_ask_first_run(true, |k| (k == "UNIFLO_NO_SETUP").then(|| "1".into()), None));
    assert!(should_ask_first_run(true, |k| (k == "UNIFLO_NO_SETUP").then(|| "0".into()), None));
    let declined = State { asked: true, ..Default::default() };
    assert!(!should_ask_first_run(true, none, Some(&declined)), "a refusal is remembered");
    let configured = State { mode: Some(Mode::Mcp), ..Default::default() };
    assert!(!should_ask_first_run(true, none, Some(&configured)));
}

/// Scenario: update 收尾 — never configured / configured / auto-connect new harnesses / prompt only on new features.
#[test]
fn after_update_three_states() {
    assert_eq!(after_update_decision(None, &["claude"]), AfterUpdate::Ask);
    let mut st =
        State { mode: Some(Mode::Mcp), asked: true, seen_features: vec![FEATURE_MESSAGE.into()], ..Default::default() };
    st.harnesses
        .insert("claude".into(), Rec { result: "connected".into(), mcp: Some(McpRec::Cli), ..Default::default() });
    st.harnesses
        .insert("codex".into(), Rec { result: "connected".into(), mcp: Some(McpRec::Cli), ..Default::default() });
    assert_eq!(
        after_update_decision(Some(&st), &["claude", "codex"]),
        AfterUpdate::Reload { new: vec![], new_features: vec![] }
    );
    assert_eq!(
        after_update_decision(Some(&st), &["claude", "codex", "cursor"]),
        AfterUpdate::Reload { new: vec!["cursor"], new_features: vec![] }
    );
    st.harnesses.insert("cursor".into(), Rec { result: "declined".into(), ..Default::default() });
    assert_eq!(
        after_update_decision(Some(&st), &["claude", "codex", "cursor"]),
        AfterUpdate::Reload { new: vec![], new_features: vec![] }
    );
    // Old state without `seen_features` surfaces the new `message` feature once.
    let legacy = State { mode: Some(Mode::Mcp), asked: true, ..Default::default() };
    assert_eq!(
        after_update_decision(Some(&legacy), &["claude"]),
        AfterUpdate::Reload { new: vec!["claude"], new_features: vec![FEATURE_MESSAGE] }
    );
    let declined = State { asked: true, ..Default::default() };
    assert_eq!(after_update_decision(Some(&declined), &["claude"]), AfterUpdate::Nothing);
}

/// The after-update run end to end: silently refreshes existing harnesses AND auto-connects new
/// harnesses without prompting; only prompts when an unseen new feature appears, and remembers it.
#[test]
fn after_update_refreshes_silently_and_prompts_only_for_new_features() {
    let h = Home::new();
    h.write(".cursor/mcp.json", "{}");
    h.setup(args(|a| (a.mcp, a.yes) = (true, true)), false, "");
    assert_eq!(h.json(".cursor/mcp.json")["mcpServers"]["uniflo"]["command"], BIN);
    // Add a newly detected harness (Kiro) — after-update auto-connects it silently without asking.
    h.write(".kiro/settings/mcp.json", "{}");
    let mut ctx = h.ctx();
    ctx.bin = "/new/place/uniflo".into();
    let mut out = Vec::new();
    flow(&ctx, &args(|a| a.after_update = true), true, &mut "".as_bytes(), &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(!out.contains("[Y/n]"), "routine update must not nag when no new feature appeared:\n{out}");
    assert_eq!(h.json(".cursor/mcp.json")["mcpServers"]["uniflo"]["command"], "/new/place/uniflo");
    assert_eq!(h.json(".kiro/settings/mcp.json")["mcpServers"]["uniflo"]["command"], "/new/place/uniflo");

    // Simulate upgrading from an older version before `message` existed (`seen_features` cleared):
    // now after-update prompts once for the new feature, applies it on `y`, and never re-asks.
    let mut st = h.state();
    st.seen_features.clear();
    st.save(&ctx.state_path).unwrap();
    let mut out = Vec::new();
    flow(&ctx, &args(|a| a.after_update = true), true, &mut "y\n".as_bytes(), &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert_eq!(out.matches("[Y/n]").count() + out.matches("[y/N]").count(), 1, "one prompt for new feature:\n{out}");
    assert!(h.state().message, "new feature enabled");
    assert_eq!(h.json(".cursor/mcp.json")["mcpServers"]["uniflo"]["args"], json!(["mcp", "--message"]));

    // Next update: silent again.
    let mut out = Vec::new();
    flow(&ctx, &args(|a| a.after_update = true), true, &mut "".as_bytes(), &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(!out.contains("[Y/n]") && !out.contains("[y/N]"), "not asked again:\n{out}");
}

#[test]
fn reload_points_entries_at_the_current_executable_and_adds_new_harnesses() {
    let h = Home::new();
    h.write(".cursor/mcp.json", "{}");
    h.setup(args(|a| (a.mcp, a.yes) = (true, true)), false, "");
    h.write(".omp/agent/mcp.json", "{}");
    let mut ctx = h.ctx();
    ctx.bin = "/moved/uniflo".into();
    let mut out = Vec::new();
    flow(&ctx, &args(|a| (a.reload, a.yes) = (true, true)), false, &mut "".as_bytes(), &mut out).unwrap();
    assert_eq!(h.json(".cursor/mcp.json")["mcpServers"]["uniflo"]["command"], "/moved/uniflo");
    assert_eq!(h.json(".omp/agent/mcp.json")["mcpServers"]["uniflo"]["command"], "/moved/uniflo");
}

#[test]
fn antigravity_mcp_and_skill_install_and_uninstall() {
    let h = Home::new();
    let existing = "{\n  \"mcpServers\": {\n    \"other\": {\"command\": \"x\", \"args\": []}\n  }\n}\n";
    h.write(".gemini/config/mcp_config.json", existing);
    let out = h.setup(args(|a| (a.both, a.yes, a.agents) = (true, true, vec!["agy".into()])), false, "");
    assert!(out.contains("antigravity"), "{out}");

    let mcp = h.json(".gemini/config/mcp_config.json");
    assert_eq!(mcp["mcpServers"].as_object().unwrap().keys().collect::<Vec<_>>(), ["other", "uniflo"]);
    assert_eq!(mcp["mcpServers"]["uniflo"], json!({"command": BIN, "args": ["mcp"]}));
    assert_eq!(h.read(".gemini/config/mcp_config.json.bak-uniflo-20261009-120000"), existing);

    let link = h.path(".gemini/config/skills/uniflo");
    assert!(
        std::fs::read_link(&link).unwrap() == Path::new("../../../.agents/skills/uniflo")
            || std::fs::canonicalize(&link).ok() == std::fs::canonicalize(h.path(".agents/skills/uniflo")).ok()
    );
    assert_eq!(std::fs::read_to_string(link.join("SKILL.md")).unwrap(), crate::agent::SKILL);

    let out = h.setup(args(|a| (a.both, a.yes, a.agents) = (true, true, vec!["antigravity".into()])), false, "");
    assert!(out.contains("已就绪"), "{out}");

    h.setup(args(|a| (a.uninstall, a.yes) = (true, true)), false, "");
    let mcp = h.json(".gemini/config/mcp_config.json");
    assert_eq!(mcp["mcpServers"].as_object().unwrap().keys().collect::<Vec<_>>(), ["other"]);
    assert!(!link.exists());
    assert!(!h.path(".agents/skills/uniflo/SKILL.md").exists());
}

#[test]
fn message_opt_in_is_off_by_default_and_uninstalls_symmetrically() {
    let h = fixture();
    // Default setup leaves messaging completely off.
    h.setup(args(|a| (a.both, a.yes) = (true, true)), false, "");
    assert!(!h.state().message);
    assert!(h.state().rewake_hooks.is_empty());
    assert!(h.state().watchdogs.is_empty());
    assert!(!h.path(".claude/settings.json").exists());
    assert!(!h.path(".omp/agent/extensions/uniflo-watchdog.ts").exists());
    assert!(!h.path(".config/opencode/plugins/uniflo-watchdog.js").exists());
    assert_eq!(h.json(".cursor/mcp.json")["mcpServers"]["uniflo"]["args"], json!(["mcp"]));

    // Explicit `--message` adds `--message` to MCP configs, Claude asyncRewake hooks, and native watchdogs (NO pull hooks).
    h.setup(args(|a| (a.both, a.message, a.yes) = (true, true, true)), false, "");
    assert!(h.state().message);
    assert!(h.state().rewake_hooks.contains_key("claude"));
    assert!(h.state().watchdogs.contains_key("omp"));
    assert!(h.state().watchdogs.contains_key("opencode"));
    assert!(h.read(".omp/agent/extensions/uniflo-watchdog.ts").contains("uniflo-managed-watchdog:"));
    assert!(h.read(".config/opencode/plugins/uniflo-watchdog.js").contains("uniflo-managed-watchdog:"));
    assert_eq!(h.json(".cursor/mcp.json")["mcpServers"]["uniflo"]["args"], json!(["mcp", "--message"]));
    assert_eq!(h.json(".config/opencode/opencode.json")["mcp"]["uniflo"]["command"], json!([BIN, "mcp", "--message"]));
    assert!(h.read(".codex/config.toml").contains("--message"));
    let settings = h.json(".claude/settings.json");
    assert!(settings["hooks"].get("PostToolUse").is_none());
    assert!(settings["hooks"].get("UserPromptSubmit").is_none());
    assert_eq!(
        settings["hooks"]["SessionStart"][0]["hooks"][0]["command"].as_str().unwrap(),
        edit::rewake_hook_command_for(BIN, "claude")
    );
    assert_eq!(settings["hooks"]["SessionStart"][0]["hooks"][0]["asyncRewake"], true);
    assert_eq!(
        settings["hooks"]["Stop"][0]["hooks"][0]["command"].as_str().unwrap(),
        edit::rewake_hook_command_for(BIN, "claude")
    );
    assert_eq!(settings["hooks"]["Stop"][0]["hooks"][0]["asyncRewake"], true);
    assert!(!h.path(".codex/hooks.json").exists(), "codex has no native watchdog; no pull hooks installed");
    assert!(!h.path(".gemini/settings.json").exists(), "gemini has no native watchdog; no pull hooks installed");

    // Re-running `--message` is idempotent.
    let out_idem = h.setup(args(|a| (a.both, a.message, a.yes) = (true, true, true)), false, "");
    assert!(out_idem.contains("已就绪"), "{out_idem}");

    // `--reload` keeps `--message` enabled when binary moves and refreshes rewake hook paths.
    let mut ctx = h.ctx();
    ctx.bin = "/moved/uniflo".into();
    let mut out = Vec::new();
    flow(&ctx, &args(|a| (a.reload, a.yes) = (true, true)), false, &mut "".as_bytes(), &mut out).unwrap();
    assert_eq!(
        h.json(".cursor/mcp.json")["mcpServers"]["uniflo"],
        json!({"command": "/moved/uniflo", "args": ["mcp", "--message"]})
    );
    assert_eq!(
        h.json(".claude/settings.json")["hooks"]["SessionStart"][0]["hooks"][0]["command"].as_str().unwrap(),
        edit::rewake_hook_command_for("/moved/uniflo", "claude")
    );
    assert_eq!(
        h.json(".claude/settings.json")["hooks"]["Stop"][0]["hooks"][0]["command"].as_str().unwrap(),
        edit::rewake_hook_command_for("/moved/uniflo", "claude")
    );
    assert!(h.path(".omp/agent/extensions/uniflo-watchdog.ts").is_file());
    assert!(h.path(".config/opencode/plugins/uniflo-watchdog.js").is_file());

    // Turning `--message` back off strips `--message` and removes rewake hooks and watchdogs cleanly.
    h.setup(args(|a| (a.both, a.yes) = (true, true)), false, "");
    assert!(!h.state().message && h.state().rewake_hooks.is_empty() && h.state().watchdogs.is_empty());
    assert_eq!(h.json(".cursor/mcp.json")["mcpServers"]["uniflo"]["args"], json!(["mcp"]));
    assert!(!h.path(".claude/settings.json").exists(), "file created only for rewake hooks is removed");
    assert!(!h.path(".omp/agent/extensions/uniflo-watchdog.ts").exists());
    assert!(!h.path(".config/opencode/plugins/uniflo-watchdog.js").exists());

    // Opting in again and running `--uninstall` cleans up symmetrically across all harnesses.
    h.setup(args(|a| (a.both, a.message, a.yes) = (true, true, true)), false, "");
    assert!(h.path(".claude/settings.json").is_file());
    assert!(h.path(".omp/agent/extensions/uniflo-watchdog.ts").is_file());
    assert!(h.path(".config/opencode/plugins/uniflo-watchdog.js").is_file());
    h.setup(args(|a| (a.uninstall, a.yes) = (true, true)), false, "");
    assert!(!h.path(".claude/settings.json").exists());
    assert!(!h.path(".omp/agent/extensions/uniflo-watchdog.ts").exists());
    assert!(!h.path(".config/opencode/plugins/uniflo-watchdog.js").exists());
    assert!(!h.state().message && h.state().rewake_hooks.is_empty() && h.state().watchdogs.is_empty());
}

#[test]
fn multi_harness_extra_configs_and_reasonix_context_hook_roundtrip() {
    let h = Home::new();
    h.write(".reasonix/settings.json", "{\"hooks\":{\"Stop\":[{\"match\":\"*\",\"command\":\"echo keep\"}]}}\n");
    h.write(".zcode/cli/config.json", "{\"mcp\":{\"servers\":{\"other\":{\"type\":\"url\",\"url\":\"http://x\"}}}}\n");
    h.write(".workbuddy/mcp.json", "{\"mcpServers\":{}}\n");
    h.write(".pi/agent/mcp.json", "{\"mcpServers\":{}}\n");
    h.setup(args(|a| (a.both, a.hook, a.message, a.yes) = (true, true, true, true)), false, "");

    // Reasonix flat `{match, command}` SessionStart context hook preserves `Stop` and adds no pull hooks.
    let rx_hooks = h.json(".reasonix/settings.json");
    assert_eq!(rx_hooks["hooks"]["Stop"].as_array().unwrap().len(), 1);
    assert_eq!(
        rx_hooks["hooks"]["SessionStart"][0]["command"].as_str().unwrap(),
        edit::context_hook_command_for(BIN, "reasonix")
    );
    assert!(rx_hooks["hooks"].get("PostToolUse").is_none());
    // Nested ZCode `mcp.servers.uniflo` + WorkBuddy + Pi MCP configs all carry `--message`, and Pi gets its watchdog.
    assert_eq!(h.json(".zcode/cli/config.json")["mcp"]["servers"]["uniflo"]["args"], json!(["mcp", "--message"]));
    assert_eq!(h.json(".workbuddy/mcp.json")["mcpServers"]["uniflo"]["args"], json!(["mcp", "--message"]));
    assert_eq!(h.json(".pi/agent/mcp.json")["mcpServers"]["uniflo"]["args"], json!(["mcp", "--message"]));
    assert!(h.path(".pi/agent/extensions/uniflo-watchdog.ts").is_file());

    // Uninstall removes only Uniflo entries and preserves user configs.
    h.setup(args(|a| (a.uninstall, a.yes) = (true, true)), false, "");
    let rx_after = h.json(".reasonix/settings.json");
    assert_eq!(rx_after["hooks"]["Stop"].as_array().unwrap().len(), 1);
    assert!(rx_after["hooks"].get("SessionStart").is_none());
    assert!(h.json(".zcode/cli/config.json")["mcp"]["servers"].get("uniflo").is_none());
    assert!(h.json(".zcode/cli/config.json")["mcp"]["servers"].get("other").is_some());
    assert!(!h.path(".pi/agent/extensions/uniflo-watchdog.ts").exists());
}

#[test]
fn native_watchdogs_cover_all_six_harnesses_and_respect_foreign_files() {
    let h = Home::new();
    for rel in
        [".claude", ".pi/agent", ".omp/agent", ".prime/agent", ".config/opencode", ".config/kilo", ".config/mimocode"]
    {
        std::fs::create_dir_all(h.path(rel)).unwrap();
    }
    let foreign = "// my custom pi extension\nexport default function () {}\n";
    h.write(".pi/agent/extensions/uniflo-watchdog.ts", foreign);
    h.write(
        ".claude/settings.json",
        "{\"hooks\":{\"Stop\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"echo user-stop\"}]}]}}\n",
    );

    let out = h.setup(args(|a| (a.both, a.hook, a.message, a.yes) = (true, true, true, true)), false, "");
    assert!(
        out.contains("不是 Uniflo 写入的") || out.contains("not written by Uniflo"),
        "foreign pi watchdog reported:\n{out}"
    );

    // Foreign pi watchdog is untouched and NOT recorded in state.watchdogs.
    assert_eq!(h.read(".pi/agent/extensions/uniflo-watchdog.ts"), foreign);
    assert!(!h.state().watchdogs.contains_key("pi"));

    // The other 5 harnesses receive managed native watchdogs with harness-specific identifiers.
    for (id, rel, needle) in [
        ("omp", ".omp/agent/extensions/uniflo-watchdog.ts", r#"const HARNESS = "omp";"#),
        ("prime", ".prime/agent/extensions/uniflo-watchdog.ts", r#"const HARNESS = "prime";"#),
        ("opencode", ".config/opencode/plugins/uniflo-watchdog.js", r#"const HARNESS = "opencode";"#),
        ("kilo", ".config/kilo/plugin/uniflo-watchdog.js", r#"const HARNESS = "kilo";"#),
        ("mimocode", ".config/mimocode/plugin/uniflo-watchdog.js", r#"const HARNESS = "mimocode";"#),
    ] {
        assert!(h.state().watchdogs.contains_key(id), "watchdog recorded for {id}");
        let body = h.read(rel);
        assert!(body.contains("uniflo-managed-watchdog:"), "{rel}");
        assert!(body.contains(needle), "{rel} missing {needle}");
    }

    // Claude settings holds context SessionStart + asyncRewake SessionStart/Stop + user Stop hook (no pull hooks).
    let claude = h.json(".claude/settings.json");
    assert_eq!(claude["hooks"]["SessionStart"].as_array().unwrap().len(), 2);
    assert_eq!(claude["hooks"]["Stop"].as_array().unwrap().len(), 2);
    assert!(claude["hooks"].get("PostToolUse").is_none());
    assert!(claude["hooks"].get("UserPromptSubmit").is_none());

    // Turning off `--message` keeps `--hook` (context SessionStart) and user Stop hook, removes rewake + watchdogs,
    // and never touches the foreign pi watchdog.
    h.setup(args(|a| (a.both, a.hook, a.yes) = (true, true, true)), false, "");
    assert_eq!(h.read(".pi/agent/extensions/uniflo-watchdog.ts"), foreign);
    for rel in [
        ".omp/agent/extensions/uniflo-watchdog.ts",
        ".prime/agent/extensions/uniflo-watchdog.ts",
        ".config/opencode/plugins/uniflo-watchdog.js",
        ".config/kilo/plugin/uniflo-watchdog.js",
        ".config/mimocode/plugin/uniflo-watchdog.js",
    ] {
        assert!(!h.path(rel).exists(), "{rel} should be removed");
    }
    let claude_after = h.json(".claude/settings.json");
    assert_eq!(claude_after["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
    assert_eq!(claude_after["hooks"]["Stop"].as_array().unwrap().len(), 1);

    // Uninstall leaves user Stop hook and foreign pi watchdog intact.
    h.setup(args(|a| (a.uninstall, a.yes) = (true, true)), false, "");
    assert_eq!(h.read(".pi/agent/extensions/uniflo-watchdog.ts"), foreign);
    let claude_final = h.json(".claude/settings.json");
    assert!(claude_final["hooks"].get("SessionStart").is_none());
    assert_eq!(claude_final["hooks"]["Stop"].as_array().unwrap().len(), 1);
}

#[test]
fn reload_cleans_up_legacy_pull_hooks_from_v0212() {
    let h = Home::new();
    h.write(
        ".claude/settings.json",
        r#"{
  "hooks": {
    "SessionStart": [{"hooks":[{"type":"command","command":"'/opt/bin/uniflo' context --cwd \"$CLAUDE_PROJECT_DIR\" --limit 5 --since 14d 2>/dev/null || true"}]}],
    "PostToolUse": [
      {"hooks":[{"type":"command","command":"echo user-post"}]},
      {"hooks":[{"type":"command","command":"'/opt/bin/uniflo' message hook --harness claude 2>/dev/null || true"}]}
    ],
    "UserPromptSubmit": [
      {"hooks":[{"type":"command","command":"'/opt/bin/uniflo' message hook --harness claude 2>/dev/null || true"}]}
    ]
  }
}"#,
    );
    h.write(
        ".gemini/config/hooks.json",
        r#"{
  "other": {"PreInvocation": [{"type":"command","command":"echo keep"}]},
  "uniflo": {
    "PreInvocation": [{"type":"command","command":"'/opt/bin/uniflo' message hook --harness antigravity 2>/dev/null || true","timeout":5}],
    "PostToolUse": [{"matcher":".*","hooks":[{"type":"command","command":"'/opt/bin/uniflo' message hook --harness antigravity 2>/dev/null || true","timeout":5}]}]
  }
}"#,
    );
    h.write(
        ".reasonix/settings.json",
        r#"{
  "hooks": {
    "PostToolUse": [
      {"match":"*","command":"echo keep-reasonix"},
      {"match":"*","command":"'/opt/bin/uniflo' message hook --harness reasonix 2>/dev/null || true"}
    ]
  }
}"#,
    );
    let legacy_state = serde_json::json!({
        "version": 2,
        "asked": true,
        "mode": "mcp",
        "binary": "/opt/bin/uniflo",
        "harnesses": {
            "claude": {"result": "connected"},
            "antigravity": {"result": "connected"},
            "reasonix": {"result": "skipped"}
        },
        "context_hooks": {
            "claude": {
                "harness": "claude",
                "path": h.path(".claude/settings.json").display().to_string(),
                "format": "claude",
                "events": ["SessionStart"],
                "created": []
            }
        },
        "message": true,
        "message_hook": {
            "path": h.path(".claude/settings.json").display().to_string(),
            "created": []
        },
        "message_hooks": {
            "antigravity": {
                "harness": "antigravity",
                "path": h.path(".gemini/config/hooks.json").display().to_string(),
                "format": "antigravity",
                "events": ["PreInvocation", "PostToolUse"],
                "created": ["uniflo"]
            },
            "claude": {
                "harness": "claude",
                "path": h.path(".claude/settings.json").display().to_string(),
                "format": "claude",
                "events": ["PostToolUse", "UserPromptSubmit"],
                "created": ["hooks.UserPromptSubmit"]
            },
            "reasonix": {
                "harness": "reasonix",
                "path": h.path(".reasonix/settings.json").display().to_string(),
                "format": "reasonix",
                "events": ["PostToolUse"],
                "created": []
            }
        }
    });
    h.write("config/uniflo/setup.json", &serde_json::to_string_pretty(&legacy_state).unwrap());

    h.setup(args(|a| (a.reload, a.message, a.yes) = (true, true, true)), false, "");

    // Claude: legacy pull hooks removed, user PostToolUse & SessionStart context preserved, asyncRewake installed.
    let claude = h.json(".claude/settings.json");
    assert_eq!(claude["hooks"]["PostToolUse"].as_array().unwrap().len(), 1);
    assert_eq!(claude["hooks"]["PostToolUse"][0]["hooks"][0]["command"], "echo user-post");
    assert!(claude["hooks"].get("UserPromptSubmit").is_none(), "created empty event removed");
    assert_eq!(claude["hooks"]["SessionStart"].as_array().unwrap().len(), 2, "context + asyncRewake");
    assert_eq!(claude["hooks"]["Stop"].as_array().unwrap().len(), 1, "Stop asyncRewake");

    // Antigravity: `uniflo` block removed, sibling `other` preserved.
    let agy = h.json(".gemini/config/hooks.json");
    assert!(agy.get("uniflo").is_none());
    assert!(agy.get("other").is_some());

    // Reasonix: legacy pull hook removed, user hook preserved.
    let rx = h.json(".reasonix/settings.json");
    assert_eq!(rx["hooks"]["PostToolUse"].as_array().unwrap().len(), 1);
    assert_eq!(rx["hooks"]["PostToolUse"][0]["command"], "echo keep-reasonix");

    // State no longer serializes legacy pull-hook fields.
    let raw_state = h.read("config/uniflo/setup.json");
    assert!(!raw_state.contains("message_hook"), "legacy fields cleared: {raw_state}");
}

#[test]
fn relative_links() {
    assert_eq!(
        relative(Path::new("/h/.claude/skills"), Path::new("/h/.agents/skills/uniflo")),
        PathBuf::from("../../.agents/skills/uniflo")
    );
    assert_eq!(
        relative(Path::new("/h/.gemini/config/skills"), Path::new("/h/.agents/skills/uniflo")),
        PathBuf::from("../../../.agents/skills/uniflo")
    );
    assert_eq!(
        relative(Path::new("/h/.pi/agent/skills"), Path::new("/h/.agents/skills/uniflo")),
        PathBuf::from("../../../.agents/skills/uniflo")
    );
}

#[test]
fn deveco_setup_writes_jsonc_mcp_and_skill_and_uninstalls_cleanly() {
    let h = Home::new();
    h.write(
        ".config/deveco/deveco.jsonc",
        r#"{"mcp":{"other":{"type":"local","command":["echo","keep"],"enabled":true}}}"#,
    );

    h.setup(args(|a| (a.both, a.yes, a.agents) = (true, true, vec!["deveco".into()])), false, "");

    let cfg = h.json(".config/deveco/deveco.jsonc");
    assert_eq!(cfg["mcp"]["uniflo"]["type"], "local");
    assert_eq!(cfg["mcp"]["uniflo"]["enabled"], true);
    assert_eq!(cfg["mcp"]["uniflo"]["command"][1], "mcp");
    assert!(cfg["mcp"].get("other").is_some());
    assert!(h.path(".config/deveco/skills/uniflo").exists());
    assert!(h.state().harnesses.contains_key("deveco"));

    h.setup(args(|a| (a.uninstall, a.yes) = (true, true)), false, "");
    let cfg_after = h.json(".config/deveco/deveco.jsonc");
    assert!(cfg_after["mcp"].get("uniflo").is_none());
    assert!(cfg_after["mcp"].get("other").is_some());
    assert!(!h.path(".config/deveco/skills/uniflo").exists());
}
