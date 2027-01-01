# Harness 适配

> 已支持的 harness、各自的存储与回合信号、是否支持会话清理，跨平台路径映射（macOS、Linux、Windows），以及新增一个 harness 的步骤。

状态：`current` · 更新：2027-01-01

## 已支持

| id | 名称 | 存储（`~` = 家目录 / `%USERPROFILE%`） | 格式 | 回合结束信号 | 进程映射 | 恢复命令 |
|---|---|---|---|---|---|---|
| `claude` | Claude Code | `~/.claude/projects/<slug>/<id>.jsonl`，子代理 `<id>/subagents/**/agent-*.jsonl` | JSONL | `stop_reason` end_turn/stop_sequence、`turn_duration`、中断 | `~/.claude/sessions/<pid>.json` | `claude --resume <id>`（需 cwd） |
| `qoder` | Qoder | `~/.qoder{,-cn}/projects` | 同 Claude | 同 Claude | — | `qodercli --resume <id>`（需 cwd） |
| `qwen` | Qwen Work | `~/.qwenworkcn/projects` | 同 Claude | 同 Claude | — | — |
| `codex` | Codex | `~/.codex/{sessions,archived_sessions}/**/rollout-*.jsonl` | JSONL | `task_complete` / `turn_aborted` | —（app-server 一进程多会话） | `codex resume <id>` |
| `pi` | Pi | `~/.pi/agent/sessions/<slug>/<ts>_<id>.jsonl` | JSONL | `stopReason` | `ps` + `lsof`（Win: PowerShell） | `pi --session <id>` |
| `omp` | oh-my-pi | `~/.omp/agent/sessions/…` | 同 Pi | 同 Pi | `ps` + `lsof`（Win: PowerShell） | `omp --resume <id>` |
| `crosery` | Crosery Agent | `~/.crosery/agent-sessions` | 同 Pi | 同 Pi | — | — |
| `commandcode` | Command Code | `~/.commandcode/projects` | 同 Pi（Anthropic 块） | 纯文本回复 | — | — |
| `prime` | Prime Agent | `~/.prime/agent/sessions/<uuid>.jsonl`（根会话），子代理 `~/.prime/agent/session-artifacts/<uuid>/**/<sub-uuid>.jsonl` | JSONL（扁平根 + 递归工件） | `stopReason` | `~/.prime/agent/daemon-workers/<id>/*.json` + `ps` | — |
| `cline` | Cline | `~/Library/Application Support/...`（Linux: `~/.config/...`，Windows: `%APPDATA%\...\User\globalStorage\saoudrizwan.claude-dev\tasks\<id>`） | 完整 JSON 数组 | `completion_result` / `ask_followup` / `end_turn` | — | — |
| `roo` | Roo Code | 同 Cline 路径结构，覆盖 `rooveterinaryinc.roo-cline`, `roovscode.roo-cline`, `kilocode.kilo-code` | 同 Cline | 同 Cline | — | — |
| `kodu` | Kodu | 同 Cline 路径结构，`kodu-ai.kodu` | 同 Cline | 同 Cline | — | — |
| `gemini` | Gemini CLI | `~/.gemini/tmp/<project>/chats/session-*.jsonl`（旧版 `.json`） | JSONL，消息原地重写 | 无工具调用的回复 | — | — |
| `antigravity` | Antigravity | `~/.gemini/antigravity{,-cli}/brain/<id>/…/transcript.jsonl`，旁路 `annotations/<id>.pbtxt`、`conversations/<id>.db`、`conversation_summaries.db`、`cache/last_conversations.json` | 步骤 JSONL + 旁路元数据（标题含 `agent_name` 兜底、cwd、父会话、步骤用量） | 无工具调用的规划步骤 `DONE`（或 `CANCELED`）、`swarm_wait` 工具完成 | `ps` + `lsof` 打开 `conversations/<id>.db*` / `presence/<id>.lock`（Win: PowerShell） | `agy --conversation=<id>` |
| `opencode` | OpenCode | `~/.local/share/opencode/opencode.db`（Windows: `%LOCALAPPDATA%\opencode\opencode.db`） | SQLite | 助手消息完成且 `finish != tool-calls` | `ps` + cwd 查询（Win: PowerShell） | `opencode --session <id>` |
| `kilo` | Kilo Code | `~/.local/share/kilo/kilo.db`（Windows: `%LOCALAPPDATA%\kilo\kilo.db`） | 同 OpenCode | 同 OpenCode | `ps` + cwd 查询（Win: PowerShell） | `kilo --session <id>`（需 cwd） |
| `zcode` | ZCode | `~/.zcode/cli/db/db.sqlite` | 同 OpenCode | 同 OpenCode | `ps` + cwd 查询（Win: PowerShell） | — |
| `mimocode` | MiMo Code | `~/.local/share/mimocode/mimocode.db`（Windows: `%LOCALAPPDATA%\mimocode\mimocode.db`） | 同 OpenCode | 同 OpenCode | `ps` + cwd 查询（Win: PowerShell） | — |
| `deveco` | DevEco Code | 独立 CLI：`~/.local/share/deveco/deveco*.db`（含 `$XDG_DATA_HOME/deveco`、`DEVECO_DB`、Windows `%LOCALAPPDATA%\deveco`）；DevEco Studio 内置插件：macOS `~/Library/Caches/Huawei/DevEcoStudio*/deveco-code/v1/data/deveco*.db`，Windows `%LOCALAPPDATA%\Huawei\DevEcoStudio*\deveco-code\v1\data\deveco*.db`（常见 `deveco.db` / `deveco-stable.db`） | 同 OpenCode（另忽略 `snip`、`debug-state` 标记 part） | 同 OpenCode | `ps` + cwd 查询（仅独立 CLI 进程，跳过 IDE 共享 `deveco acp` 与 `__hdc-shim`） | `deveco --session <id>`（独立 CLI 会话） |
| `workbuddy` | WorkBuddy | `~/.workbuddy/projects/<slug>/<id>.jsonl` | JSONL | 助手消息完成 | `~/.workbuddy/sessions/<pid>.json` | — |
| `minimax` | MiniMax Code | `~/.minimax/v2/sqlite/runtime-state.sqlite` | SQLite（WAL，助手行原地重写） | `turn_ingress` completed/failed/aborted | `turn_ingress` accepted + `ps`/`lsof`（Win: PowerShell） | — |
| `hermes` | Hermes | `~/.hermes/state.db` | SQLite | 终止型 `finish_reason` | — | `hermes --resume <id>` |
| `factory` | Factory Droid | `~/.factory/sessions/<slug>/<id>.jsonl` | JSONL | 纯文本回复 | — | — |
| `reasonix` | Reasonix | `~/.reasonix/projects/<slug>/sessions/*.events.jsonl` | 追加 / 替换日志 | 纯文本回复 | — | — |
| `cursor` | Cursor Agent | `~/.cursor/projects/**/agent-transcripts/<id>/<id>.jsonl`；IDE 全局库 `state.vscdb`（macOS `~/Library/Application Support/Cursor/User/globalStorage/`，Linux `$XDG_CONFIG_HOME`（默认 `~/.config`）`/Cursor/User/globalStorage/`，Windows `%APPDATA%\Cursor\User\globalStorage\`） | JSONL（无 id、无时间）；IDE 库是 SQLite 键值表，补标题、cwd、模型、时间、父会话，并列出消息只存在库里的旧版 IDE 会话 | 纯文本回复 | — | `cursor-agent --resume <id>` |
| `dsh` | DeepSeek Harness | `~/.dsh/sessions/<cwd-slug>/<id>/session[.v4].jsonl.zstd` | zstd 帧批量 JSONL（帧 = 一次 flush 的若干整行；行永不跨帧） | `turn/end` reason completed/aborted/interrupted/error | `session.lock` 被 harness 进程持有 → `lsof`（Win 无 lsof，退化为事件规则） | — |
| `grok` | Grok CLI | `~/.grok/sessions/<百分号编码的 cwd>/<uuid>/`：`updates.jsonl`，旁路 `summary.json`、`usage.json`、`events.jsonl`，子代理 `<父会话>/subagents/*/meta.json`（三平台同一相对路径） | ACP 风格 JSONL（消息与思考是流式片段，合并不 trim）+ 原地重写的 JSON 旁路文件；只有 hook 行的空壳会话不列出 | `turn_completed`（`stop_reason`）；没有它的版本用 `events.jsonl` 的 `turn_ended` | — | `grok --resume <id>` |
| `kiro` | Kiro CLI | `~/.kiro/sessions/cli/<uuid>.jsonl` + 同名 `.json` 旁路（三平台同一相对路径） | JSONL（无 id，位置 id）+ JSON 旁路（cwd、标题、模型、时间） | 助手文本消息 | — | — |
| `kimi` | Kimi Code | `$KIMI_CODE_HOME`（含 `sessions/` 时）或 `~/.kimi-code`：`sessions/wd_*/<session>/agents/main/wire.jsonl`，旁路 `state.json`、`<home>/session_index.jsonl` | 操作日志 JSONL（`turn.*`、`context.*`、`usage.record`） | 无工具调用的 `step.end`；记录了 `turn.ended` 的旧版以它为准，`turn.cancel` 也结束回合 | — | `kimi --session <id>` |
| `copilot` | GitHub Copilot CLI | `$COPILOT_HOME`（含库文件时）或 `~/.copilot`：`session-store.db` | SQLite（`turns` 每行一个完成的回合） | 每个 `turns` 行 | — | `copilot --resume=<id>` |
| `openclaw` | OpenClaw | `$OPENCLAW_STATE_DIR`、`~/.openclaw`、`~/.clawdbot` 中第一个含 `agents/` 的：`agents/<agent>/agent/openclaw-agent.sqlite`；旧版 `agents/<agent>/sessions/<id>.jsonl` + `sessions.json` | SQLite（Pi 会话树条目，按可见分支展示）；旧版同 Pi | 同 Pi | — | — |
| `codebuddy` | CodeBuddy | `$CODEBUDDY_CONFIG_DIR`（含 `projects/` 时）或 `~/.codebuddy`：`projects/<slug>/<id>.jsonl`，子代理 `<id>/subagents/agent-*.jsonl` | 同 WorkBuddy | 同 WorkBuddy | `~/.codebuddy/sessions/<pid>.json`（同 WorkBuddy 内核） | `codebuddy --resume <id>`（需 cwd） |
| `craft` | Craft Agents | `~/.craft-agent/workspaces/<工作区>/sessions/<会话>/session.jsonl`，id 为 `<工作区>/<会话>`；不读工作区 `config.json`（含 token） | JSONL，首行 SessionHeader；整文件重写（临时文件 → 删除 → 改名），每次整源重读 | 末条助手文本之后没有工具行 | — | — |
| `devin` | Devin CLI | `cli/sessions.db`，数据根依次 `$XDG_DATA_HOME/devin`、`~/.local/share/devin`、`~/Library/Application Support/devin`、`%APPDATA%\devin`，取第一个有库的 | SQLite（消息树，展示 `main_chain_id` 主链；`hidden = 1` 不列出） | 无工具调用的助手消息 | — | `devin --resume <id>`（需 cwd） |

- **未经真机验证**：`deveco`、`kiro`、`copilot`、`openclaw`、`craft`、`devin` 本机没有数据；`kimi` 本机只有不含对话的空壳会话（不列出），对话映射同样未经真机验证；`cursor` 的 IDE 元数据补全与旧版 IDE 会话本机无可匹配数据（transcript id 与 IDE composer 不重合，库里没有消息行）。这些映射只由合成夹具测试覆盖。
- 环境变量覆盖（`KIMI_CODE_HOME`、`COPILOT_HOME`、`OPENCLAW_STATE_DIR`、`CODEBUDDY_CONFIG_DIR`、`XDG_DATA_HOME` / `APPDATA`）只在该目录确有会话数据时采用，否则回落默认位置。
- 恢复命令列只记录各 harness 的命令行写法，Uniflo 不执行；"需 cwd" 表示要在会话的工作目录下执行。
- `craft` 的 id 含 `/`，请求 `/v1/sessions/{key}` 时 key 必须百分号编码（CLI 与网页演示已编码）。Craft 的 Claude 引擎同时在 `~/.claude/projects` 写自己的 transcript（索引为 `claude`），同一对话会在两个 harness 各出现一次；用量只记在 `claude`。

Pi 系列和 Prime 共用 `pi_message.rs` 解析消息块。`pi.rs` 与 `prime.rs` 分别处理计费、报错与回合结束信号。纯文本回复缺少 `stopReason` 时，前者补 `stop`，后者保留空原因。

## 旁路记录和补充事件

会话与旁路日志可以共用扩展名。识别时同时检查来源和结构；未识别的新类型继续进入 `stats.unknown`。以下按各适配器的合成回归和 2027-01-01 本机只读结构统计核实：

- Claude 的 `api-request-route` 只记录请求路由，不能作为会话目录、模型或正文。Codex 的 `additional_tools` 声明可用工具，`configuration_update` 记录推理档位，均不代表执行；`magpie_reasoning` 只取 `summary_text` 文本，不展开扩展对象。
- omp 专用的 `<项目>/<时间戳>_<id>/changes.jsonl` 是 `call/change/commit` 变更日志，不是子会话。主转录出现同名记录仍报警。账户绑定 `credential_pin` 不进入消息；Pi 系列 `custom` 角色仅在显式 `display=true` 时展示为系统消息，不从隐藏扩展块计费。
- Prime 在 `session-artifacts/<id>/inbox.jsonl` 中的 `kind=counter` 与非负整型 `nextId` 是计数器，既不是会话也不是清理目标。Gemini 仅识别独立的 `$rewindTo` 字符串标记。历史是归档视角，回退前的消息仍保留，不重发也不删除。其他无类型对象仍报告。
- WorkBuddy 和 CodeBuddy 的 `context-usage` 是上下文占用快照，不重复累加费用。CodeBuddy 编排日志 `run_started/run_finished/agent_started/agent_finished` 不复述工作会话。嵌套 `ptc-execution` 的工具调用与返回按容器和内层 ID 一起配对，`call_id` 为 `ptc:<容器 UTF-8 字节数>:<容器>:<内层>`；外置输出只显示占位符，不访问引用。缺口显示系统提示，单边记录不补造。
- Factory 的 `agent_turn_outcome` 完成记录不重复结束已由文本回复结束的回合。dsh 的可忽略翻译请求与结果仅装饰原消息，`working-directory/change` 则按序号更新目录，比旧头记录优先。

## usage 口径

`usage` 事件统一为：`input` 不含缓存、`output` 含思考、`reasoning ⊂ output`（口径表见 `docs/schema.md#usage-口径`）。各家原始字段的换算（2026-10-09 按本机真实数据核对计数）：

| harness | 来源 | 换算 | `model` | `cost_usd` |
|---|---|---|---|---|
| claude / qoder / qwen | `message.usage`（Anthropic 形） | 原样：`input_tokens` 本就不含缓存，`output_tokens` 含思考 | `message.model`；`<synthetic>` 模型的占位用量跳过 | — |
| codex | `token_usage_record.usage`（权威，id `<response_id>:usage`）；没有时 `token_count.info.last_token_usage` | `input = input_tokens − cached_input_tokens − cache_write_input_tokens`；`output_tokens` 已含 `reasoning_output_tokens` | 最近的 `turn_context.model` | — |
| pi / omp / crosery / commandcode | 助手消息 `usage` | 原样；`reasoning > output` 的行（output 未含思考）把思考加回 output | `message.model` | `usage.cost.total` |
| prime | 助手消息 `usage` | 读取 `input`、`output`、`cacheRead`、`cacheWrite`，`reasoning` 记 0 | `message.model` | `usage.cost.total` |
| cline / roo / kodu | `api_req_started` | 原样（Cline 已把缓存从 `tokensIn` 拆出） | 记录里的 `model` | `cost` |
| gemini | 消息 `tokens` | `input = input + tool − cached`；`output = output + thoughts`；`reasoning = thoughts` | 消息 `model` | — |
| antigravity | `transcript.jsonl` 的 `PLANNER_RESPONSE` / `CHECKPOINT` token 字段 + `conversations/<id>.db` 的 `steps.metadata`（`ModelUsageStats`） | `input = input_tokens`（本就不含缓存），`cache_read = cache_read_tokens`，`cache_write = cache_write_tokens`，`output = output_tokens`（已含思考），`reasoning = thinking_output_tokens` | 步骤 `model`；旧版无该字段时按 `steps.metadata` 的模型枚举 / `model_info` 映射 | — |
| opencode / kilo / zcode / mimocode / deveco | `step-finish` part 的 `tokens` | `total = i+o+r+c` 的版本 output 不含思考 → 加回；`total = i+o+c` 的版本已含 → 原样；无 `total` 时同 Pi 的启发式 | 消息 `modelID` | part 的 `cost` |
| workbuddy | 助手消息与工具调用记录的 `providerData.usage`（OpenAI completions 形） | `input = inputTokens − Σ inputTokensDetails[].cached_tokens`，后者记为 `cache_read`；`reasoning = Σ outputTokensDetails[].reasoning_tokens` | `providerData.model` | —（`credit` 不是美元） |
| minimax | 助手行 `usage` | 原样（`input_tokens` 不含缓存） | `context_usage_telemetry.model` | — |
| dsh | `assistant/message` 的 `usage` | 原样 | 无；由引擎用 `request/context` 元数据里的模型补 | — |
| hermes | `sessions` 表的 token 与成本列 | 每会话一条会话级 usage（id `session:usage`，无 `pos`），随会话行重发 | `sessions.model` | `actual_cost_usd`，否则 `estimated_cost_usd` |
| grok | `usage.json` 的 `turns[]`，每回合一条（id `turn<n>:usage`） | 用 `totalTokens` 判断：`= input + 缓存 + output (+ 思考)` 时缓存不在 input 内、原样；否则 `input = inputTokens − cachedReadTokens − cacheCreationTokens`。`= … + reasoningTokens` 时思考不在 output 内 → 加回；无 `totalTokens` 时按缓存含于 input、思考同 Pi 的启发式 | 回合 `_meta.modelId` | — |
| kimi | `usage.record`（每次模型调用一条） | `input = inputOther`（本就不含缓存），`cache_read = inputCacheRead`，`cache_write = inputCacheCreation`，`output` 原样 | 记录里的 `model`，否则最近的 `llm.request.model` / `config.update.modelAlias` | — |
| codebuddy | 同 workbuddy；记录没有 `providerData.usage` 时用 `providerData.rawUsage`（OpenAI completions 形） | `input = prompt_tokens − cached_tokens`（或 `prompt_tokens_details.cached_tokens`），后者记为 `cache_read`；`output = completion_tokens`；`reasoning = completion_tokens_details.reasoning_tokens`（或 `completion_thinking_tokens`），output 未含时加回 | `providerData.model`，否则 `requestModelName` | — |
| openclaw | 同 Pi（条目由 Pi 解码） | 同 Pi | `message.model` | `usage.cost.total` |
| devin | 消息 `metadata.metrics` | 原样（`input_tokens` 不含缓存，`cache_read_tokens` / `cache_creation_tokens` 分列） | `metadata.generation_model` | — |
| cursor（IDE 旧版会话） | 气泡的 `tokenCount` | 原样（`inputTokens` / `outputTokens`） | 气泡 `modelInfo.modelName`，否则会话的 `modelConfig.modelName`，再否则 `usageData` 里唯一的模型名（`""` 与 `default` 都算没记录；`usageData` 有多个模型时不猜） | — |
| cursor（transcript）/ factory / reasonix / kiro / copilot / craft | 不记录用量（craft 头部的 `tokenUsage` 是会话合计，且已由 `claude` 逐步计入） | — | — | — |

- 重复计数：Codex 一旦出现 `token_usage_record`，同文件的 `token_count` 都是它的重复，全部跳过；旧 rollout 只有 `token_count`，`total_token_usage` 未变化的重复行（限流刷新）跳过。Pi / Prime 的 `child_usage_attributed` 是子代理文件自身用量的合计（真实数据逐 token 相等），子代理会话本身已计，故不再产出 usage。
- `cost_usd` 只在 harness 自报正数时填写；≤ 0 视为未报，由价格目录计算。
- 新适配器：先确认原始 input 是否含缓存、output 是否含思考（看 `total` 字段或 `cache_read > input` 这类不可能关系），再按上表口径换算，并在测试里断言换算后的四项。

## 会话清理

用户确认的清理会把下表"清理目标"移入系统回收站（流程、条件与安全边界见 `docs/api.md#会话清理`、ADR-0006）。目标由适配器声明：`LineDecoder::cleanup_targets(src)` 或 `Adapter::cleanup_targets(src, id)`，默认 `None` 即不支持。只有一个文件对应一个会话的 JSONL/JSON harness 声明，且只声明该会话独占的文件；子代理会话随父会话一起清理，共享目录、数据库和用户自己的产物永不列入。

| id | 支持 | 清理目标（`src` = 会话主文件） |
|---|---|---|
| `claude` / `qoder` / `qwen` | 是 | `src` + 同目录下的 `<id>/`（子代理、工具结果）与 `<id>.*` 附属文件 |
| `codex` | 是 | `src`（rollout 文件） |
| `pi` / `omp` / `crosery` / `commandcode` | 是 | `src` + 同目录下的 `<文件名去扩展名>/` 与 `<文件名去扩展名>.*` |
| `prime` | 是 | 根会话：`src` + `session-artifacts/<id>/`（子代理、内核状态）；子代理随根会话 |
| `workbuddy` | 是 | 同 Claude |
| `factory` | 是 | `src` + `<id>.*`（如 `<id>.settings.json`） |
| `gemini` | 是 | `src`（`chats/` 目录与项目临时目录是共享的） |
| `antigravity` | 是 | 只有 `transcript.jsonl`：`brain/<id>/` 其余内容是用户的产物与上传 |
| `reasonix` | 是 | `<名字>.events.jsonl` + 同名快照 `<名字>.jsonl` 与 `<名字>.*` |
| `cursor` | 是 | `agent-transcripts/<id>/`（只含该会话的转录）；只在 IDE 库里的会话不支持（`state.vscdb` 由所有对话共用） |
| `dsh` | 是 | 会话目录 `<id>/`（转录与 `session.lock`） |
| `codebuddy` | 是 | 同 WorkBuddy |
| `grok` | 是 | 会话目录 `<会话 uuid>/`（`updates.jsonl` 与 `summary.json`、`usage.json`、`events.jsonl`、`subagents/`）；子会话是各自独立的目录 |
| `kiro` | 是 | `src` + 同名 `<uuid>.json` |
| `kimi` | 是 | 会话目录 `session_<uuid>/`（`state.json` 与各 agent 的 `wire.jsonl`）；共享的会话索引不动 |
| `opencode` / `kilo` / `zcode` / `mimocode` / `deveco` / `minimax` / `hermes` / `copilot` / `devin` | 否 | SQLite，多会话共用一个库 |
| `openclaw` | 否 | 新版是多会话共用的库；旧版 JSONL 与之合并显示，不单独移走 |
| `craft` | 否 | Craft 整份重写会话文件并自行管理会话目录，不单独移走 |
| `cline` / `roo` / `kodu` | 否 | 任务目录由 VS Code 扩展管理（扩展另有任务历史），不单独移走 |

新增 harness 时：一文件一会话的 JSONL/JSON，在 decoder 里加一行声明，用 `uniflo_core::cleanup::targets` 的 `file(src)`（只有主文件）、`with_siblings(src, stem)`（主文件 + 同目录 `<stem>/`、`<stem>.*`、`.<文件名>.*`）或 `parent_dir(src)`（会话独占的目录），并把 id 加进 `crates/uniflo-adapters/tests/cleanup.rs` 的 `SUPPORTED` / `UNSUPPORTED`。目录里若混有其他会话的源，计划会以 `shared_target` 拒绝；不确定目录是否独占时只声明 `file(src)`。

## 跨平台路径解析规约

1. **家目录与用户配置**：统一通过 `uniflo_core::util::home()` 获取。在 macOS/Linux 上解析为 `$HOME`，在 Windows 上解析为 `%USERPROFILE%`（如 `C:\Users\Username`）。
2. **应用全局漫游存储（VS Code / Cursor / Windsurf 等扩展）**：
   - macOS: `~/Library/Application Support/<app>/User/globalStorage`
   - Linux: `~/.config/<app>/User/globalStorage`
   - Windows: `%APPDATA%\<app>\User\globalStorage`（如 `C:\Users\Username\AppData\Roaming\<app>\User\globalStorage`）
3. **本地应用数据与 SQLite 数据库（Kilo / OpenCode / MiMoCode）**：
   - macOS / Linux: `~/.local/share/<app>`
   - Windows: OpenCode 系 CLI 在 Windows 上仍沿用 XDG 布局 `~\.local\share\<app>`（实测），因此两个候选都探测、优先实际存在数据库的路径：`~\.local\share\<app>` 与 `%LOCALAPPDATA%\<app>`。
4. **进程与活体探测**：
   - Unix (macOS / Linux): `libc::kill(pid, 0)` 信号探测，配合 `ps` 与 `/proc` 或 `lsof`。
   - Windows: Win32 原生 API `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `GetExitCodeProcess`（状态码 259 `STILL_ACTIVE`），配合 PowerShell `Get-CimInstance Win32_Process`；工作目录经 `NtQueryInformationProcess` + `ReadProcessMemory` 读 PEB（x64，失败返回 `None`）；没有 `lsof` 等价物，打开文件映射退化为 argv 启发式。

每个模块文件头有格式细节与怪癖（`crates/uniflo-adapters/src/<模块>.rs`）。没有回合结束标记的 harness 依赖超时规则（`docs/architecture.md#状态机`）。

## 新增一个 harness

1. **调研格式**：只看结构不看内容。统计记录类型、字段名、文件布局，输出计数；不要把真实会话正文贴进对话、注释或测试。
2. **选接口**：
   - 一个文件 = 一个会话的 JSONL / JSON → 实现 `uniflo_core::LineDecoder`，用 `JsonlAdapter::new(...)` 包装，自动获得头尾摘要、跟随、分页、去重。
   - 数据库或一文件多会话 → 实现 `uniflo_core::Adapter`；SQLite 用 `crate::sqlite::open_ro`，跟随按 rowid，绝不全表扫描。
3. **映射**：每条原始记录 → `cx.emit(id, ts, Body)`。`id` 要在会话内稳定，同一条消息被原地更新时复用同一 id。工具调用与结果用同一个 `call_id` 配对。有显式回合边界时发 `TurnStart` / `TurnEnd`；不要在适配器里推断状态。一条消息跨多行（流式片段）或事件依赖前文（回合序号）时：合并后的事件 `pos` 取首个片段，`finish` 发出未闭合的部分，`page_start` 只在「从这一行用全新状态解码与整文件解码结果相同」的行返回 `true`，历史分页只从这种行开始（见 grok、kimi）。
4. **元数据**：`cx.meta()` 填 `cwd`、`model`、`started_at`、`title`（带优先级：1 摘要 < 2 自动标题 < 3 用户命名）、`parent`。
5. **未知记录**：`cx.unknown("type=…")`；确认无用的类型加进模块的 `IGNORED`。
6. **注册**：`Cargo.toml` 加 feature 并放进 `default`；`lib.rs` 加 `#[cfg(feature = "…")] pub mod …;` 并在 `all()` 中注册。
7. **测试**：`common::testkit::Fixture` 写合成文件，至少断言一个完整回合的事件 kind 序列、最终状态、元数据、`unknown` 为空；有子代理/分叉时测 `identify()` 的 id 与 parent；有用量时断言换算后的 `input` / `output` / `cache_read` / `reasoning` / `model`。
8. **真实数据验收**：`cargo build --release && ./target/release/uniflo scan --no-cache --json`，看该 harness 的会话数，以及 `stats.unknown` 为空、`bad_lines`、`read_errors` 为 0。
9. **会话清理**：按 [会话清理](#会话清理) 声明目标或保持不支持，并登记到 `crates/uniflo-adapters/tests/cleanup.rs`。
10. **进程映射（可选）**：harness 有 pid 注册表时实现 `live()` + `live_roots()`；没有时可用 `uniflo_core::procs::ProcCache` 探测进程，并优先用确定性证据（命令行参数、打开的文件）。
