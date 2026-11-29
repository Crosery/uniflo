# ADR-0012 · 可选跨 Agent 消息总线与按需接入

> 在单一常驻 Uniflo 守护进程内提供懒初始化的本地消息信箱与 SSE 实时推流，供多个本地 Agent 会话低延迟互通；对所有 harness 会话文件仍严格只读，`uniflo setup` 默认关闭该能力，仅在用户显式开启（`--message` 或交互选择）时写入带 `--message` 的 MCP 条目与可选拉取 Hook，并记入 `setup.json` 对称撤销。

状态：`accepted` · 更新：2026-11-29

## 背景

用户常在同一台机器上同时运行多个 Agent（Claude Code、Codex、Antigravity 等），希望一个 Agent 能像 `claude message` 一样低延迟地给另一个正在工作或空闲的 Agent 发消息，而不必手工切窗口复制粘贴。

Uniflo 已经以单守护进程维护全机所有会话的实时索引（`key`、`harness`、`cwd`、`status`、`pid`、`resume` 恢复命令），并已将网关并发读优化到毫秒级。如果每个 Agent 各自再挂一个后台轮询看门狗进程，不仅会放大 CPU/内存开销、争抢全文索引写租约，也无法突破「不能直接改写 harness 会话文件」的只读契约。同时，并非所有 Uniflo 用户都需要跨 Agent 发信能力，默认安装的 `uniflo mcp` 应保持纯只读零侵入。

## 决策

1. **单共享守护进程 + 懒初始化消息总线（`uniflo-core::message::MessageBus`）**：
   - 守护进程持有内存 `RwLock` 索引 + `tokio::sync::broadcast` 实时推送通道，持久化使用追加写 NDJSON 日志 `<数据目录>/messages/log.jsonl`（最多保留最近 10,000 条，启动重放并在冗余翻倍时自动压缩），不新增外部依赖。
   - **零开销懒创建**：只要从未发送过消息，不创建 `messages/` 目录和日志文件。
   - 收件目标支持精确会话 key、唯一 key/id 前缀、或 `cwd:<目录>` / 目录路径（优先命中该目录下 `work` 会话，其次存活 `idle` 会话，再其次最近会话），并返回按目标当前状态判定的投递提示（`hook` / `pty_or_hook` / `resume`）及恢复命令。
2. **单一原生后台看门狗投递引擎（`uniflo-core::deliver`）+ 严格保持 harness 会话数据只读**：
   - 消息绝不直接改写任何 harness 的 transcript 文件或数据库，**也不使用**终端 PTY 键鼠注入（无 Herdr/tmux 注入）、无头 CLI 续跑或同步拉取 Hook。
   - 唯一主动投递机制为 **原生后台看门狗（零 PTY input、零终端依赖、活会话两边实时可见）**：
     - 由 `GET /v1/messages/stream?to=<key>&watchdog=<kind>&cwd=<cwd>` 实时登记在 `MessageBus`（RAII 断链即销、同 `(key, kind)` 新连接自动发送 `event: superseded` 顶替旧连接，并在广播前原子快照活跃状态防一次性等待器竞态）。命中时直接返回 `delivery_channel = "watchdog"`；即便会话刚启动尚未落盘（Turn-0），也能凭看门狗登记的 `cwd` 被发现并直接唤醒。
     - 覆盖 7 个全自动启动挂载 + 1 个后台命令等待器：
       - Pi 家族扩展（`pi` / `omp` / `prime`：`~/.{pi,omp,prime}/agent/extensions/uniflo-watchdog.ts`），调 `pi.sendUserMessage()`（空闲直发、忙碌降级 `followUp`）；
       - OpenCode 家族插件（`opencode` / `kilo` / `mimocode`：`uniflo-watchdog.js`），调 `client.session.promptAsync()`；
       - Claude Code 异步唤醒钩子（`claude`：`SessionStart` / `Stop` + `asyncRewake: true`），运行 `uniflo message wait --rewake --harness claude --timeout 540`；
       - 后台命令等待器：`uniflo message wait --once [--timeout 0]`（适配 `antigravity` `run_command` 等后台任务唤醒模型）。
     - 目标未挂载原生看门狗时仅写入本地消息总线与收件箱（`delivery_channel = "inbox"`）。
   - 若调用方传入 `wait_secs`，网关在投递前即同时订阅消息总线与 `Engine` 实时事件流（过滤早于发信时间的旧回合回放事件），对方无论回复在消息总线还是直接输出到会话正文（`AssistantMessage` + `TurnEnd`），都会自动捕获并内联返回给发信方；服务端限制 `MAX_AUTO_WAKE_HOPS = 2` 防循环。
   - `uniflo mcp --message` 进程启动时按环境变量与祖先 PID（`/v1/messages/peers?pid=…`）自动识别自身 `self_key`，发信自动补 `from`、按目录寻址自动排除发信方自身。
3. **网关路由与写守卫（`uniflo-gateway::message`）**：
   - 读接口：`GET /v1/messages`（支持 `peer` 双向查询）、`GET /v1/messages/peers`（按 `pid` 反查 `self_key` 并返回看门狗状态 `watchdog` / `inbox`）、`GET /v1/messages/stream`（SSE 实时推送 + `watchdog=<kind>` 注册）。
   - 写接口：`POST /v1/messages`、`POST /v1/messages/ack`；全部自动经 `uniflo-gateway::write::check` 校验回环 Host/Origin、`X-Uniflo-Write: 1` 与可选 token，`--read-only` 时一律 403。
4. **`uniflo setup` 默认关闭，显式按需启用（扩展 ADR-0007）**：
   - 默认运行 `uniflo setup`（含 `--mcp` / `--skill` / `--both`）**不启用**消息功能：MCP 条目仍注册纯只读的 `<uniflo> mcp`（仅 10 个 `readOnlyHint: true` 工具），不写任何看门狗扩展/插件或 `asyncRewake` Hook。
   - 仅当用户显式传 `--message` 或在交互提问（默认「否」）/ 升级新功能提示中确认开启时：
     - 写入 6 家托管原生看门狗扩展/插件（`pi`/`omp`/`prime`/`opencode`/`kilo`/`mimocode`，带 `// uniflo-managed-watchdog:` 归属标记）与 Claude Code `asyncRewake` 钩子；
     - MCP 条目注册 `<uniflo> mcp --message`，额外暴露 5 个消息工具：`uniflo_peers`、`uniflo_send_message`、`uniflo_inbox`、`uniflo_ack_messages`、`uniflo_wait_message`；
     - 内置 `SKILL.md` 附带 `uniflo message wait --once`（Antigravity 等）与 CLI 用法。
   - 网页控制台 `/demo` 仅在非只读、未归档且支持原生看门狗的会话底部显示发信框，并用专用跨 Agent 传递卡片渲染往来消息（带对端 harness 图标、标题与两边一键互跳）。

## 否决项

- **每个 Agent 启动一个独立的 Uniflo 后台轮询看门狗**：重复扫盘、内存成倍增长、争抢 `fts-v2.sqlite.writer` 租约；单守护进程 + SSE 推流 + Hook 按需拉取延迟更低且零轮询浪费。
- **直接往 harness 的 JSONL / SQLite 会话文件注入消息**：违背 `AGENTS.md` 只读契约，且与运行中的 harness 并发写极易损坏会话文件。
- **在 `uniflo setup` 中默认开启消息工具与 Hook**：会改变现有纯只读 MCP 心智，并给不需要 Agent 间通信的用户增加额外工具与 Hook 钩子。
- **引入独立 SQLite 库存储消息**：`uniflo-core` 不依赖 `rusqlite`，追加写 NDJSON + 内存 `RwLock` 读写在微秒级，重启重放简单且零新依赖。

## 后果

- 收益：开启后任意接入 MCP 的 Agent 可在毫秒级发现同伴并跨 harness 发信，工作中的 Claude Code 会话在工具/回合边界自动无感接收；未开启用户行为、工具列表、配置文件和磁盘状态完全不变。
- 代价：`setup` 对 `is_ours` / `toml_entry` 的识别需同时接受 `["mcp"]` 与 `["mcp", "--message"]`；消息 Hook 首批覆盖 Claude Code 原生 JSON Hook 配置，其他 harness 可通过 `uniflo message hook` / `uniflo message watch` 或 `uniflo mcp --message` 接入。
- 同步：`docs/api.md`（含 `#写接口`）、`docs/schema.md`、`docs/agents.md`、`docs/architecture.md`、`docs/README.md` 及网页控制台 `examples/web/index.html` / `crates/uniflo-gateway/src/index.html` 同步登记新接口。

## 复议触发

- 更多 harness（Codex、Gemini CLI、Antigravity 等）稳定提供统一声明式 Hook 配置文件格式时，扩展 `setup` 的可选消息 Hook 覆盖表。
- 单机消息量或检索需求超出内存 + NDJSON 轻量日志定位时，再评估是否单独落 SQLite 或对接外部编排器。
