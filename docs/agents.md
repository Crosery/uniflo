# agent 接入

> 让 agent 直接查询本机所有会话：stdio MCP 服务器 `uniflo mcp`、随二进制分发的 Skill、一条命令全局接入的 `uniflo setup`，以及恢复会话、记忆与指令文件、接力上下文。

状态：`current` · 更新：2026-11-29

同一能力有三个入口：REST（`docs/api.md`）、CLI `--json`、MCP `structuredContent`（工具参数传 `structured: true` 才带）。MCP 工具内部就是对网关 REST 路由的 `GET`，所以三者的数值与 id 一致（`crates/uniflo-cli/tests/agent.rs` 的 `mcp_cli_and_rest_agree` 逐项比对）。浮点也逐位一致：`serde_json` 开启了 `float_roundtrip`，响应解析后再输出不会改动最后一位。唯一会随时间变的是全文检索的 `score`：它带最近活动加权，隔一段时间再查会略有变化，比对时去掉它。

## MCP 服务器 `uniflo mcp`

- **协议**：stdio，每行一条 JSON-RPC 2.0 消息，也接受批量数组。支持 `initialize`、`ping`、`tools/list`、`tools/call`，通知（`notifications/initialized` 等）不回复。协议版本按 `2025-11-25`、`2025-06-18`、`2025-03-26`、`2024-11-05` 协商，客户端给的不在列表里时回最新的。只声明 `tools` 能力。协议层手写在 `crates/uniflo-cli/src/mcp.rs`，没有引入 `rmcp`。
- **stdout 只有协议消息**：诊断写 stderr；服务器从不提问，也不触发 `uniflo setup` 的首次询问。
- **数据来源**：先连 `UNIFLO_URL`（默认 `http://127.0.0.1:7311`，带 `UNIFLO_TOKEN`）。连不上时在进程内建一次索引，用网关自己的路由回答（`uniflo_gateway::agent::get_in_process`，与守护进程同一段代码）；用量账本、全文索引在第一次需要时才建（全文索引最多等 20 s，未建完时结果带 `indexing: true`）。此时第一个结果的文本以"守护进程未运行，结果来自一次性索引"开头。`--local` 直接走进程内索引。
- **守护进程恢复**：未指定 `--local` 时，后续请求仍优先探测守护进程；连通后释放进程内索引并切回守护进程，不会长期留在旧快照。进程内索引只在建索引时探测一次存活进程，不起文件监听、定时存活探测和热轮询。没有后续请求时，进程内索引（连同用量账本、全文索引的写租约和全部连接）在最后一个请求 5 分钟后释放，并用 `util::trim_heap` 把空闲堆页还给系统；下一个请求仍先找守护进程，找不到才从缓存重建（本机真实数据约 1 s，全文索引追平另计）。agent 会把 MCP 进程留好几天，不释放的话一次回退就会一直占着一整份索引；窗口取 5 分钟，是因为 agent 两次调用之间常停顿几分钟，每次都重建更费电。进程内全文索引追平后即释放写租约、保留只读查询，不会因为 MCP 长期驻留而挡住后来启动的守护进程。多个新版进程共享全文索引时只有租约持有者写入，其余进程只读，持有者释放后可接管。
- **错误**：JSON 无效 `-32700`；不是请求对象 `-32600`；未知方法 `-32601`；未知工具、`arguments` 不是对象、参数类型不对（如 `limit: "many"`、`limit: 2.5`、布尔参数给字符串）、缺必填参数 `-32602`。数值越界不报错，夹到边界。会话不存在、守护进程返回错误时是正常结果，`isError: true`，`structuredContent`（开启时）为 `{error}`。
- **结果**：每个工具返回 `content`（紧凑文本，见下）和 `isError`，都标注 `readOnlyHint: true`。每个工具的 `inputSchema` 都多一个可选布尔 `structured`（默认 `false`）：为 `true` 时结果再带上 `structuredContent`（REST 原始 JSON，数组包一层对象，数值精确）；默认省略它以省 token。

| 工具 | 输入 | `structuredContent`（`structured: true` 时） | 对应 REST |
|---|---|---|---|
| `uniflo_sessions` | `q`（会话搜索语法）、`limit` 1–100，默认 20 | `{sessions: Session[]}` | `/v1/sessions?q=&limit=` |
| `uniflo_session` | `key`（必填，也接受 `uniflo://session/<key>#<event-id>`，以及唯一的 key / id 前缀）、`before`、`limit` 1–200 默认 60、`max_text`（默认 4000，`around` 设了而没传 `max_text` 时默认改为 600）、`include_tools`、`include_reasoning`（默认都不含）、`around`（事件 id，可带前导 `#`） | `{session, events, next_before, omitted: {tool_events, reasoning}, around?}` | `/v1/sessions/{key}` + `/v1/sessions/{key}/events` |
| `uniflo_search` | `q`（必填）、`filter`、`limit` 1–30 默认 10、`offset` 默认 0（翻页）、`context` 0–3 默认 0（内联邻近事件） | `SearchResponse` | `/v1/search` |
| `uniflo_usage` | `group_by`、`q`、`since`、`until`、`under`、`depth` 1–32、`limit` 1–1000 | `UsageReport` | `/v1/usage` |
| `uniflo_session_usage` | `key` | `SessionUsageDetail` | `/v1/sessions/{key}/usage` |
| `uniflo_models` | — | `{models: ModelUsage[]}` | `/v1/models` |
| `uniflo_resume` | `key` | `ResumeInfo`（只给命令，不执行） | `/v1/sessions/{key}/resume` |
| `uniflo_memory` | `cwd`（可选）、`path`（读一个文件） | `{files: MemoryFile[]}`；给 `path` 时 `MemoryContent` | `/v1/memory`、`/v1/memory/file` |
| `uniflo_context` | `cwd`（必填，绝对路径，可用 `~`）、`limit` 1–50 默认 5、`since` 默认 `14d` | `ContextReport` | 与 `uniflo context --json` 相同 |
| `uniflo_status` | — | `{health, harnesses}` | `/v1/health` + `/v1/harnesses` |

- `uniflo_session` 的 `events` 是 REST 那一页去掉工具与思考事件后的结果，`omitted` 给出去掉的条数；翻更早一页传 `before=next_before`。
- 文本格式（`content`）：只留能直接行动的信息，重复的部分只写一次。服务器 `instructions` 里有同样的约定说明。
  - 列表是表格：第一行是图例，列出 `|` 分隔的列名，例如 `key|title|model|status|updated|cost|steps`。之后每行一个条目，单元格里的 `|` 和换行替换成空格。
  - `@ <dir>` 行给出下面各行的 cwd，cwd 变化时才再打印一次。父会话也在列表里时，子代理以 `↳` 行挂在父会话下面；cwd 与父会话不同时，行尾再加 `@ <dir>`。父会话不在列表里时，状态列写 `sub of <key>`。
  - 数值格式：
    - 计数在 10k 以下照原样输出，以上保留 3 位有效数字（`12.3k`、`1.23M`、`36.2G`）。
    - 金额 ≥ $1 保留两位小数，更小的金额保留两位有效数字。
    - 时间：时长写成相对时间（`3m`、`2d`），日期写成 `MM-DD HH:MM`，不是今年时带年份。
    - `-` 表示未知或未定价。
    - 精确值传 `structured: true` 取。
  - 从不输出图标、得分、`seq` 这类对 agent 没用的字段。`Session.source` 只在 `uniflo_session` 的头部出现（`~` 缩短）。
- 各工具的文本：
  - `uniflo_sessions`：上面的表格。工作中的会话，状态列带持续时长、原因和上下文占用（`work 3m tool_call ctx 169k/1M 16%`）；已归档的标 `archived`。条数等于 `limit` 时有一行提示可能还有更多；没有结果时提示放宽条件。
  - `uniflo_session`：
    - 头部三到四行：
      - 第一行 key 和标题。
      - 第二行模型、状态与起始时间和原因、父会话、cwd、开始与更新时间、pid、source。
      - `usage:` 一行（费用、步数、各项 token、上下文占用、未定价步数）。
      - 有标题时再给 `first prompt:`。
    - 之后每个事件一行 `[时间 类型 …] 正文`，日期只在变化时打印。用户与助手消息带 `#<event id>`，可传给 `around`。工具调用和结果带 `@<call_id 末 4 位>` 用来配对，失败的结果标 `error`，harness 注入的用户消息标 `(injected)`。被 `max_text` 截断的事件标 `#id cut`，末尾一行说明用 `around=<id> max_text=0` 取全文。
    - 回合结束只在原因像中断、出错或超长时出现。
    - 末尾是 `hidden:`（隐藏的工具或思考事件条数，以及打开它们的参数）和翻页用的 `older events: before=<n>`。
  - `uniflo_search`：
    - 第一行是匹配的会话数和图例。短词子串扫描时总数是下限，写成 `23+`，并注明按时间倒序、不排序；扫描到时间预算、索引仍在构建（带进度）、零结果时各有一句说明。
    - 会话行 `- <key>|<标题>|<更新时间>`，cwd 用 `@` 行分组。命中挂在下面：`  #<event> [<kind> <多久前>] <snippet>`。匹配的会话数超过本页时有 `more: offset=<n>` 页脚。
    - `context` 为 1–3 时，对前 3 个会话的最佳命中，把前后各 `context` 个邻近事件缩进内联在那条命中下面（复用 `/v1/sessions/{key}/events?around=&max_text=400`），一次调用就能“找到并读到”。
  - `uniflo_usage`：
    - 头部写分组维度、时间窗口、`under`、时区；价格过期时注明上次获取时间。
    - 之后是图例 `label|cost|sessions|prompts|steps|in|out|cache_r|cache_w|reasoning|unpriced`，每组一行，最后一行 `total|…`。`label` 与机器键不同时写成 `label (key)`。
    - 用量索引未建完时附进度。
  - `uniflo_session_usage`：
    - 总计一行。
    - 用到的模型及各自步数与费用。
    - 峰值上下文，以及所在回合和事件。
    - 最贵的 3 步（`#event`、回合、模型、费用、token）。
    - 计价来源不只一种时给出分布。
    - 最后是回合表 `turn|started|cost|prompts|steps|in|out|cache_r|cache_w|reasoning|unpriced`，只列最近 50 个回合，更早的给出条数。
  - `uniflo_models`：
    - 图例 `model|sessions|steps|cost|unpriced|USD per 1M in/out/cache_r/cache_w|ctx|out`。
    - 模型名后跟 `→ <目录 id>`（与原名不同时）、`(<provider>)`；不是精确匹配时注明 `approx` / `none`。
    - 价格只给当前一段，分档写成 `>272k 20/75/2/25`；有更早的价格段时注明段数。
  - `uniflo_status`：
    - 版本、schema、运行时长、会话数；只读模式和有新版本时各有一句注明。
    - 有会话的 harness，每个一行，带读取根目录。
    - 没有会话的 harness 合成一行 `no sessions: …`。
  - `uniflo_resume`：给出本机 shell 的命令（Windows 上给 `command_powershell`）。
  - `uniflo_memory`：列表每行带大小与更新时间。
  - 会话 key 前缀有歧义时，错误里列出最多 5 个候选 key。

## Skill

`crates/uniflo-cli/skill/SKILL.md` 用 `include_str!` 编进二进制，`uniflo skill print` 输出它。内容是给 agent 的用法：会话 key、`uniflo ls/show/tail/grep/usage/resume/context --json`、对应的 REST 路由，以及守护进程不在时的行为。`uniflo setup --skill` 把它装到 `~/.agents/skills/uniflo/SKILL.md`。

## `uniflo setup`

只改 harness 的**配置**（MCP 条目、Skill 软链、可选的 hook），不碰会话数据。这是"只读 harness 数据"契约的两个例外之一（另一个是会话清理），边界见 `docs/decisions/ADR-0007-setup-写-harness-配置.md`。

### 流程与参数

- **交互**（stdin、stdout 都是终端）：选接入方式（MCP 默认 / Skill / 两者 / 跳过）→ 多选检测到的 harness（默认全选）→ 检测到 Claude Code 时问是否装 SessionStart hook（默认否）→ 问是否启用可选跨 Agent 消息（默认否，ADR-0012）→ 列出要改的文件和命令 → 确认后执行。macOS / Linux 上是带颜色的方向键界面：`↑↓`（或 `j`/`k`）移动，空格勾选，`a` 全选/清空，回车确认，`Esc` 取消，数字键直接选单选项；Windows 和 `TERM=dumb` 回落到输入编号的文字提问，`NO_COLOR` 关闭颜色。`uniflo clean` 的确认同样用单键 `y`/`n`。
- **非交互**：只打印计划，不写任何文件；要执行加 `--yes`。`--dry-run` 在任何环境下都只打印。
- 参数：`--mcp` / `--skill` / `--both` / `--none`（互斥）、`--agents claude,codex`、`--hook`、`--message`（默认关闭，仅显式开启时给 MCP 条目加 `--message` 并为 Claude Code 写入静默拉取 hook）、`-y/--yes`、`--dry-run`、`--uninstall`、`--reload`。环境变量 `UNIFLO_SETUP=mcp|skill|both|none` 等同对应参数；`UNIFLO_NO_SETUP=1` 关掉自动询问。
- **检测**：PATH 里有它的可执行文件，或它的配置目录存在，就算已安装；都没有就跳过，也不建目录。
- MCP 条目里写的是当前 `uniflo` 可执行文件的绝对路径（`canonicalize` 后），换了安装位置用 `--reload` 刷新。

### MCP 与 Skill 接入（覆盖全部 34 个 harness）

`uniflo setup` 识别 Uniflo 支持的全部 **34 个 harness**：

- **官方 CLI 注册（6 个）**：`claude`、`codex`（无 CLI 时用 `toml_edit` 改 `~/.codex/config.toml`）、`gemini`、`factory`（别名 `droid`）、`codebuddy`、`qoder`（别名 `qodercli`）。
- **原子 JSON 编辑（16 个）**：`antigravity`（`~/.gemini/config/mcp_config.json`）、`cursor`、`omp`、`opencode`、`pi`（`~/.pi/agent/mcp.json`）、`workbuddy`（`~/.workbuddy/mcp.json`）、`commandcode`（`~/.commandcode/mcp.json`）、`kilo`（`~/.config/kilo/kilo.jsonc`）、`mimocode`（`~/.config/mimocode/mimocode.jsonc`）、`zcode`（`~/.zcode/cli/config.json` 的 `mcp.servers`）、`deveco`（`~/.config/deveco/deveco.jsonc`）、`prime`（`~/.prime/agent/settings.json`）、`kimi`、`kiro`、`copilot`、`qwen`。
- **Skill / CLI 接入（12 个）**：`reasonix`、`devin`、`hermes`、`minimax`、`grok`、`dsh`、`crosery`、`openclaw`、`craft`、`cline`、`roo`、`kodu`（选择 MCP 模式时也会自动安装 Skill，使所有 harness 均可用）。

编辑规则：

- 只增改名为 `uniflo` 的条目。判断"是 Uniflo 写的"：条目运行的是名为 `uniflo` 的程序加唯一参数 `mcp`。
- JSON 用 `serde_json` 的 `preserve_order` 读写，原有键的顺序和缩进宽度保留；TOML 用 `toml_edit` 保留注释与格式。
- 内容确实变化时才在原文件旁留 `<文件>.bak-uniflo-<时间戳>`（同一秒内重复时加 `-2`、`-3`），再写临时文件并 `rename` 原子替换；配置是软链时改它指向的文件，保留权限位。
- 解析失败（如带注释的 JSON）就跳过该 harness 并报告"解析失败"，不尝试修复。
- 已知差异：走官方命令的 harness 由它自己的 CLI 改写配置，Uniflo 不另做备份；Codex 的 `codex mcp add/remove` 会把其他条目里的 `args = []` 省掉、把行内 `env = {…}` 展开成子表，所以撤销后 `config.toml` 与原文件语义相同、字节不一定相同。

### Skill 安装

真源写到 `~/.agents/skills/uniflo/SKILL.md`。只给不读 `~/.agents/skills` 的 harness 建**相对**软链 `<skills 目录>/uniflo → …/.agents/skills/uniflo`：claude（`~/.claude/skills`）、factory、codebuddy、qoder、cursor、kiro、copilot、qwen、antigravity（`~/.gemini/config/skills`）、pi（`~/.pi/agent/skills`）、grok。codex、gemini、opencode、omp、kimi 自己读 `~/.agents/skills`，不建软链，避免重复加载。同名的真实目录或指向别处的软链不动，只提示。

### 记录、撤销与刷新

- 记录写在 `<配置目录>/setup.json`（macOS `~/Library/Application Support/uniflo/setup.json`，随 `UNIFLO_CONFIG_DIR` / `UNIFLO_HOME` 变化）：所选方式、每个 harness 的结果与方式（命令 / JSON 路径与新建的容器 / TOML）、写过的文件、建过的软链、做过的备份、是否问过。
- `--uninstall` 按记录对称撤销：再次确认条目仍是 Uniflo 的才删（官方命令的 `mcp remove`，或从文件删掉 `uniflo` 条目，当初新建的空容器 / 文件一并删掉），只删指向 Uniflo Skill 的软链，备份全部保留，用户自己的条目原样不动。
- `--reload`：把记录里已接入的条目刷新到当前可执行文件，并为新检测到、没被拒绝过的 harness 补接入。
- 重复执行是幂等的：内容不变时显示"未变化"，不生成备份。

### 自动触发

- 第一次在终端里运行任意查询类命令（不含 `daemon`、`mcp`、`setup`、`skill`、`context`、`update`）且从未问过时，提示一次；回答"否"会记进 `setup.json`，不再追问。
- `uniflo update` 安装成功后（以及 `install.sh` / `install.ps1` 安装末尾）会运行 `uniflo setup --after-update`：先让守护进程换上新版本（仅 `uniflo update` 且任何环境都做），再处理接入（仅终端里）：从未配置过 → 完整询问一次；已配置 → 自动静默刷新已接入条目并自动补接新检测到的 harness（不再重复打扰）；仅当版本引入了 `setup.json` 的 `seen_features` 尚未记录的新功能时才询问该新功能一次；选过"跳过"→ 什么都不做。
- 安装脚本（`install.sh` / `install.ps1`）结尾：在终端里运行 `uniflo setup`；`--no-setup`、`UNIFLO_NO_SETUP=1` 或非终端时跳过。
- `CI` 有值、`UNIFLO_NO_SETUP=1`、非终端、守护进程、MCP 服务器：从不提问。

### SessionStart 上下文 Hook（可选，8 个支持原生 Hook 的 harness）

对支持 `SessionStart` 原生 Hook 的 harness（`claude`、`codex`、`gemini`、`codebuddy`、`qoder`、`workbuddy`、`reasonix`、`devin`），开启 `--hook` 时按各自配置格式追加 `uniflo context` 命令，改前备份并记入 `setup.json` 的 `context_hooks`，`--uninstall` 对称移除。

### 可选跨 Agent 消息与进程级看门狗（`--message`，默认关闭）

遵循 [ADR-0012](decisions/ADR-0012-可选跨Agent消息总线.md)，默认 `uniflo setup` 与 `uniflo mcp` 仍为纯只读（仅暴露 10 个工具，不写消息 hook）。仅在用户显式启用 `uniflo setup --message`（或在交互提问/新功能提示中确认开启）时：

- **原生启动即挂后台看门狗（零 PTY input、活会话 TUI 实时可见）**：
  - **Pi 家族扩展（`pi`、`omp`、`prime`）**：自动写入 `~/.{pi,omp,prime}/agent/extensions/uniflo-watchdog.ts`（零外部依赖，首行带 `// uniflo-managed-watchdog:` 归属标记），随 harness 启动即连 `/v1/messages/stream?to=<harness>:<sid>&watchdog=<harness>_ext&cwd=<cwd>`；空闲时直调 `pi.sendUserMessage(text)` 立即触发活会话回合，忙碌时降级 `{ deliverAs: "followUp" }`，非交互模式跳过且 unref socket/timer 不拖住退出；
  - **OpenCode 家族插件（`opencode`、`kilo`、`mimocode`）**：自动写入 `~/.config/opencode/plugins/uniflo-watchdog.js`、`~/.config/kilo/plugin/uniflo-watchdog.js`、`~/.config/mimocode/plugin/uniflo-watchdog.js`（单命名导出 `UnifloWatchdogPlugin` 避免双重实例化，过滤子会话 `parentID`），跟踪主会话 ID 并通过 `client.session.promptAsync()`（按形参个数自动兼容 SDK v1/v2）零 input 实时注入活 TUI；
  - **Claude Code 后台异步唤醒 Hook（`claude`）**：在 `~/.claude/settings.json` 的 `SessionStart` 与 `Stop` 上写入 `asyncRewake: true`（`timeout: 600`）钩子 `<uniflo> message wait --rewake --harness claude --timeout 540`；空闲活会话收到新消息时输出 `<uniflo-messages>` 至 stderr 并以退出码 2 无感唤醒，回合结束 `Stop` 自动续挂并经服务端 `event: superseded` 顶替旧等待进程（始终仅留 1 个）；超时或守护进程离线静默退出 0，不触发空转循环。
- **后台命令一次性等待器（`uniflo message wait --once [--timeout 0]`）**：面向支持后台命令完成后自动唤醒模型的 harness（如 Antigravity `run_command` 后台任务），注册 `watchdog=wait_once` 后静默阻塞在 SSE 上，消息到达即向 stdout 输出 `<uniflo-messages>` 并以退出码 0 退出（已写入内置 `SKILL.md` 与 MCP `instructions`）。
- **MCP 消息工具（21 个 MCP harness 可用）**：`uniflo mcp --message` 额外暴露 5 个工具：`uniflo_peers`、`uniflo_send_message`、`uniflo_inbox`、`uniflo_ack_messages`、`uniflo_wait_message`（阻塞在进程级 SSE 通道上等待回复）。不再安装任何同步拉取 Hook（如 `PostToolUse` / `UserPromptSubmit`），也不做 Herdr/tmux 终端键鼠注入或无头续跑。
- **Skill 与 CLI**：内置 `SKILL.md` 包含 `uniflo message peers|send|inbox|ack|watch|wait` 用法。
- **对称撤销**：状态记在 `setup.json` 的 `message`、`rewake_hooks`、`watchdogs` 与 `seen_features` 字段；无 `// uniflo-managed-watchdog:` 标记的用户同名文件标为占用且绝不覆盖/删除，关闭 `--message` 或 `--uninstall` 时按逆序干净移除，不影响用户自有条目。

### 测试与沙箱

设了 `UNIFLO_HOME` 时 setup 把它当家目录：探测、编辑都在其下，调用 `claude mcp add` 等命令时子进程的 `HOME` 指向它并去掉 `CLAUDE_CONFIG_DIR`、`CODEX_HOME`。在真实家目录上只允许 `--dry-run`。

## 恢复会话

`GET /v1/sessions/{key}/resume` 返回 `ResumeInfo`：`supported`、`argv`、`cwd`、`command`（POSIX shell 一行）、`command_powershell`，不支持时 `reason`。规则在 `crates/uniflo-core/src/resume.rs`。

| harness | 命令 | 需要 cwd |
|---|---|---|
| claude | `claude --resume <id>`（子代理会话不能单独恢复） | 是 |
| codex | `codex resume <id>` | — |
| qoder | `qodercli --resume <id>`（子代理同上） | 是 |
| cursor | `cursor-agent --resume <id>` | — |
| opencode | `opencode --session <id>` | — |
| kilo | `kilo --session <id>` | 是 |
| pi | `pi --session <id>` | — |
| omp | `omp --resume <id>` | — |
| grok | `grok --resume <id>` | — |
| kimi | `kimi --session <id>` | — |
| copilot | `copilot --resume=<id>` | — |
| codebuddy | `codebuddy --resume <id>` | 是 |
| devin | `devin --resume <id>` | 是 |
| hermes | `hermes --resume <id>` | — |
| antigravity | `agy --conversation=<id>` | — |

- 其余 harness `supported=false`，`reason` 说明原因。按 harness id 匹配，所以之后接入的适配器（grok、kimi、copilot、codebuddy、devin…）无需改这张表。
- **会话 id 校验**：不超过 200 字节，首字符是 ASCII 字母或数字，其余只能是字母、数字、`_`、`.`、`-`、`:`；否则 `supported=false`，`reason` 为"会话 id 不合法"（例如 `--dangerously-skip-permissions`，不会被当成参数）。
- `command`：需要 cwd 的 harness 是 `cd <cwd> && <argv>`，其余是 argv 本身；只含 `[A-Za-z0-9_./:@%+,=-]` 的词原样输出，其余词用单引号包起来（`'` 写成 `'"'"'`），以 `=` 开头的词也加引号（避免 zsh 展开）；路径里的空格、引号、`$`、反引号都不会被当成 shell 片段。`command_powershell` 是 `Set-Location -LiteralPath '<cwd>' -ErrorAction Stop; & 'prog' 'arg'`。
- **`uniflo resume <key>`**：切换到 cwd 后 `exec` argv，继承当前终端；`--print` 只打印 `command`。不支持时退出码 2，stderr 说明原因；需要 cwd 而目录已不存在时报错。

### `POST /v1/sessions/{key}/open-terminal`

写接口，遵循写接口安全边界（见 ADR-0006 / `docs/api.md#写接口`）：回环 Host、Origin、`X-Uniflo-Write: 1`、配置了 token 时带 token，任一不满足 403；网关只读时 403。

- macOS：`terminal=terminal`（默认）、`iterm`、`ghostty` 选终端；在新窗口切到 cwd 并执行恢复命令，返回 `{opened, terminal, command, cwd}`。Terminal、iTerm 把一个自删除的 `.command` 脚本交给 `open -a`：脚本写在随机命名的私有临时目录（目录与文件权限 0700），内容是 `cd <cwd> && <恢复命令>`（均经 POSIX 转义）后接一个交互 shell，运行时先删除自身与目录；Ghostty 用 `open -na Ghostty --args --working-directory=<cwd> -e /bin/sh -c <命令>`，命令是单个 argv 元素（Ghostty 首次执行外部命令会弹出自带的确认框）。全程不使用 AppleScript / Apple events，**不需要「自动化」权限**，所以 launchd 下的守护进程也能开窗。iTerm、Ghostty 只在 `/Applications` 或 `~/Applications` 里找得到时可用。
- 不支持恢复 422（附 `resume`）；终端名无效 400；需要 cwd 而目录不存在、或所选终端没装 422；启动失败（`open` 非零退出、临时脚本写不了）500，返回人话 `reason`（同 `error`）并附可复制的 `command`。
- Windows：`terminal=wt`、`powershell`、`cmd`，默认装了 Windows Terminal 用 `wt`，否则 `powershell`。直接启动 `wt -d <cwd> powershell -NoExit -Command <命令>`、`powershell -NoExit -Command <命令>`（命令取 `command_powershell`）或 `cmd /k cd /d <cwd> && <argv>`（含空格或 cmd 元字符的词加双引号，命令行原样交给 cmd.exe）；`wt` 在 PATH 或 `%LOCALAPPDATA%\Microsoft\WindowsApps` 里找得到才可用。状态码同 macOS。
- 其他平台 501，附 `command`、`command_powershell`、`cwd`，由调用方自己在终端里执行。

## 记忆与指令文件

`GET /v1/memory?cwd=<绝对路径>` 只读列出 agent 会加载的文件，每项 `MemoryFile{path, scope, harness, bytes, updated_at}`。不给 `cwd` 时只列全局文件。

- **全局**（`scope: global`）：`~/.claude/CLAUDE.md`、`~/.codex/AGENTS.md`、`~/.gemini/GEMINI.md`、`~/.gemini/config/GEMINI.md`、`~/.agents/AGENTS.md`、`~/.config/opencode/AGENTS.md`、`~/.omp/agent/AGENTS.md`、`~/.qwen/QWEN.md`、`~/.kimi-code/AGENTS.md`。
- **项目**（`scope: project`）：从 git 根到 cwd 的每一层目录（不在 git 仓库里时只看 cwd 本身），依次列出该目录的 Claude 项目记忆 `~/.claude/projects/<slug>/memory/*.md`（slug 为路径中每个非字母数字字符换成 `-`；Claude Code 在仓库根启动时记忆挂在根目录的 slug 下，所以从子目录查也要带上它），以及 `AGENTS.md`、`CLAUDE.md`、`GEMINI.md`、`QWEN.md`、`.cursorrules`、`.cursor/rules/*.mdc`、`.agents/rules/*.md`。

`GET /v1/memory/file?path=<绝对路径>` 返回 `MemoryContent`（`MemoryFile` 字段加 `content`，超过 256 KB 截断并带 `truncated: true`）。只读上面这些位置和文件名能产生的路径：相对路径、含 `.` / `..`、其他文件名一律 403；文件不存在 404。判断是无状态的，不需要先调 `/v1/memory`。

## 接力上下文 `uniflo context`

```sh
uniflo context [--cwd .] [-n/--limit 5] [--since 14d] [--json]
```

列出 `--cwd` 所在项目（git 根；不在仓库里时就是该目录）最近的顶层会话，按最近活动倒序，给新会话一个接力的起点：

```text
## Recent agent sessions in /Users/me/work/app

- 修复登录超时 · claude · 2026-10-09 14:02 · `claude:4f1c…` · "登录接口在高峰期超时，先看…" · $0.42
```

每行：标题、harness、本地时间、key、首条输入预览（不超过 80 字符，含省略号）、费用（未知时 `cost unknown`）；末尾一行说明怎么读完整会话（MCP `uniflo_session` / `uniflo_search`，CLI `uniflo show` / `uniflo tail` / `uniflo grep`）。只连守护进程，不在进程内建索引；守护进程不在、出错或没有匹配会话时输出为空、退出码 0，可以直接放进 hook。`--json` 输出 `ContextReport`。MCP 工具 `uniflo_context` 与它同一实现（`crates/uniflo-cli/src/agent.rs` 的 `build_context` + `uniflo_core::context`）。

`--cwd` 不解析软链（相对路径从 `$PWD` 算起），因为 harness 记录的是逻辑路径，如 `/tmp/x` 而不是 `/private/tmp/x`。
