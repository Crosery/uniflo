# 22 类未识别事件核查

> 用户暂停发布后，从 0.2.19 独立验收适配器，不改公共 wire schema、基准、告警计数器或本机真实服务。

状态：historical · 更新：2027-01-01

## 输入与完成条件

初次 `scan --no-cache --json` 对照 11,914 个会话，22 类共 7,548 条未识别，无坏行、无读错。验收要求同机重跑三类指标均为零；排查每个消失的会话键是否为无正文的旁路记录。仓库内只保留计数。所有新测试是手写合成数据，检查将来新增或畸形类型仍会报警；不复制真实会话、输出正文、账户信息或来源路径。

| 来源 | 扫描中的类型与基线计数 | 处理及判据 |
|---|---|---|
| Claude | api-request-route 24 | 路由不写 cwd、模型或消息。 |
| Codex | additional_tools 84、configuration_update 11、magpie_reasoning 3 | 仅工具声明、配置变更不算执行；显式摘要才能显示，扩展对象不转成字符串。 |
| omp | call 4626、change 1618、commit 43、credential_pin 76、message.role=custom 4 | 三类变更仅属于专用日志；主转录同名类型仍报。账户元数据不展示，扩展消息遵守 display。 |
| Prime | 无 type 745 | 仅特定收件箱的双字段计数器，不把收件箱作为会话或清理目标。 |
| CodeBuddy | agent_finished 7、agent_started 9、run_finished 3、run_started 3、context-usage 4、ptc-execution 173 | 工作流摘要不创会话、分类快照不计费；子工具分容器配对，缺口显示，外置引用不解析。 |
| WorkBuddy | context-usage 63 | 分类快照不生成重复用量。 |
| Factory | agent_turn_outcome 5 | 已完成的文本回复不重复发结束事件，未知原因仍报。 |
| Gemini | message.type 为空 7 | 单键回退标记保留前后归档历史，其他无类型记录仍报。 |
| dsh | plugin:translator/request 11、plugin:translator/result 11、working-directory/change 18 | 只认明确可忽略的翻译装饰；有序目录变更需实际更新元数据。 |

## 证据口径

冷启动扫描按各适配器的头尾预算取样，不是文件全量记录数。辅助的全文件只读结构统计：81 份 omp 变更日志共 6,440 条；Prime 收件箱 747 份；Codex 可见摘要块 239 个；CodeBuddy 嵌套工具 582 次调用、582 条结果（581 对、单边各 1），另有 2 条录制缺口，外置输出 93 条；dsh 97 对翻译记录和 26 条目录变更。20 个目录变更会话中，4 个最新序号在头尾采样外，3 个目录实际不同。动态输入会继续变化，不将扫描计数当作稳定性能基准。

复现：用两个工作树分别构建 `cargo build --release --locked`。每次命令在独立的临时 HOME、缓存、数据、配置及回收站目录执行，只把 `UNIFLO_HOME` 指回原家目录，清除继承的服务地址与其他配置。扫描只取 `report.sessions`、`stats.unknown` 分类数、`stats.bad_lines` 与 `stats.read_errors`。第二次用 `--local ls --limit 100000 --json` 在内存中做键集合差，检查来源类型及有无标题或预览，只输出聚合计数。

第一轮 `scripts/verify.sh` 596 项通过，1 个真实客户端测试按项目默认忽略，daemon smoke 通过；隔离扫描 11,850 个会话，unknown、坏行、读错均为 0。单独键对照 11,933 → 11,851，减少 81 个 omp 变更日志、1 个 Prime 收件箱，标题、预览均空。随后复审补了 CodeBuddy 工作流日志的真实目录层级、嵌套输出和跨容器同 ID，限制 omp 目录匹配、防止 Claude 路由覆盖 cwd，并拒绝未识别的 Codex 摘要结构；上述第一轮数字不代替复审后的结果。

## 复审与回归

- 10:11 复审版用 `cargo build --release --locked`，重新隔离扫描和对照。0.2.19 扫到 11,939 个会话、12,344 个源，unknown 22 类 7,556 条；独立修复版 11,856 个会话、12,263 个源，unknown 0 类 0 条。两端坏行、读错各 0。详见 [基线](baseline.json) 与 [修复](events.json)。这是活跃库，只判断覆盖，不据此计算提速。
- 第二次独立会话键对照：11,939 → 11,856，增加 0、减少 83。逐项核验：81 个 omp changes、1 个 Prime inbox、1 个 CodeBuddy journal，全部无标题、无预览。没有其他消失的键。日志数不等于键数，例如多份收件箱共享同一文件名。未改动或清理任何来源。
- dsh 以同一数据源的账本全读/恢复游标补全中段目录，校验位置、大小、时间、原生 ID 和序号。覆盖缓存恢复、旧格式、重写、并发追赶不回滚、通知不重复；单独 `scan` 与禁用后台用量时仍为头尾采样。
- 复审时检测了含不透明对象的响应块、相似目录下的真实转录、带 cwd 的工作流日志，以及不同容器复用子调用 ID。保留失败反例并修正，遇到未知类型仍走原有诊断。测试中对工具结果的引用不解引用。增量合成回归及 `git diff --check` 通过。一次 Clippy 指出测试用例可用 `as_chunks` 代替常量长度的 `chunks_exact`，已修复，未放宽 lint。

## 二次边界检查

- 再次加入两个目录串写反例：仅保留旧账本，在原路径改写为同长度或更长的新转录，且原生会话 ID 不变、目录序号变小。修复前旧账本会把正确目录改回旧值。修复后等长且时间变化时重建，增长且带旧目录状态时校验对应压缩帧（最多 256 KiB，不重复解压）；缺证据就重新建账。普通追加只解新增帧。该校验是局部连续性检查，不是全文件一致性证明。dsh 专项 20/20。
- 专用 CodeBuddy 编排日志里的 `message`、`topic` 不能按会话解释，否则不同工作流会写到同一个伪会话。先复现失败，再让这些不符合日志协议的条目进入 unknown，CodeBuddy / WorkBuddy 专项 18/18。
- 两项边界修复前的集成预检：在临时源码目录叠加两份本地改动，不动两个分支，`cargo build --release --locked`、`node scripts/daemon-smoke.mjs`、冻结 v1 和 v2 各一轮完整校验均通过，真实只读扫描 11,861 个会话、未识别/坏行/读错全为 0。集成抽查只用于兼容性，不替代性能分支的三组配对结果。
- 最后独立回归：`scripts/verify.sh` 604 项通过、默认忽略 1 项，daemon smoke 通过；期间有测试和注释追加，冻结后重跑 fmt、Clippy、dsh 20/20、适配器 164/164 及 release 构建。只读扫描 11,862 个会话，unknown、坏行、读错均为零。最终合并后另跑完整验证。
