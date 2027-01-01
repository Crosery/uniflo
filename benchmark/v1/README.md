# Uniflo 独立消费者基准 v1

> 从合成源文件到真实进程的黑盒测量。先证明工作做完，再看耗时；不生成综合分。

状态：`current` · 更新：2027-01-01

## 冻结与复跑

验收人独立保管首次冻结提交 `FREEZE` 和清单 SHA-256 `SEAL`，**不得从待验收分支重取**。旧版本整个目录冻结；扩展、纠错另增 `benchmark/v2/` 等，并继续跑旧版。审查每个发布分支相对受信提交的旧目录 diff，拒绝删除、替换、改名和就地增项。Git 不能持久化普通文件只读位，故从受信提交导出、外部核验、物理只读后执行。每个后续版本都要独立保留锚点并重复此门禁。

在仓库根目录运行，环境变量 `BASE`、`CANDIDATE` 指同机同配置 release 的绝对路径。Python ≥3.10，macOS 或 Linux，无第三方包。固定日期为 UTC，跨日配对传同一 `--day YYYY-MM-DD`（与当天相差最多一天，保持热冷层比例）。

```sh
set -eu
: "${FREEZE:?}" "${SEAL:?}" "${BASE:?}" "${CANDIDATE:?}"
git diff --exit-code "$FREEZE" -- benchmark/v1
test -z "$(git ls-files -o -- benchmark/v1)"
D=$(mktemp -d)
git archive "$FREEZE" benchmark/v1 | tar -x -C "$D"
cd "$D/benchmark/v1"
echo "$SEAL  SHA256SUMS" | shasum -a 256 -c -
shasum -a 256 -c SHA256SUMS
chmod a-w . ./*
python3 -IB run.py --seal "$SEAL" --profile smoke "$BASE" "$D/smoke.json"
python3 -IB run.py --seal "$SEAL" "$BASE" "$D/a.json"
python3 -IB run.py --seal "$SEAL" "$CANDIDATE" "$D/b.json"
python3 -EB compare.py --seal "$SEAL" "$D/a.json" "$D/b.json"
```

- 报告只写基准目录外，`O_EXCL` 独占新建、模式 0400。执行中失败非零退出，保留失败报告和已测样本，不算汇总；被强杀可能留下空文件，视作失败。校验失败或同名路径在开跑前拒绝，不覆盖。保存全部尝试的报告及独立哈希、源码提交、编译参数和机器信息。同账户所有者仍可删文件或改权限；不能把本地清单当签名或防恶意代码的沙箱。
- smoke 只验证链路，不能用来比较。正式版每次使用三个 seed；另由验收人在候选锁定后生成未公开的 64 位 `--salt`，两边同值复测，留存后可重放。禁止按夹具、变量、进程名或输入规模特判。建议空闲同机先做 A/A 量噪声，再至少三组 AB/BA 交替；逐指标查配对方向和幅度，不剔除慢样本、不把单轮变化当收益。
- 比较器复算汇总；拒绝未通过、环境/日期/种子不同、事件内容或检索排序摘要漂移、样本数量变化。负值表示减少。任何门禁失败先排查正确性，不能以速度抵消。入口每次在测前、测后检查清单和目录文件集，不能代替执行前的外部检查。

## 负载和判读

每个 seed 独立临时 HOME、数据与缓存目录、随机回环端口，禁用更新与价格同步，守护进程 `--read-only`。只对本轮生成的 Claude/Codex JSONL 做追加模拟，绝不接触真实会话。完整负载 96 个会话，最长 1024 条消息，含超长 Unicode 文本。原始输入和输出只留摘要，不记正文。接口依据 [API](../../docs/api.md)、[schema](../../docs/schema.md)、[搜索](../../docs/search.md)、[MCP](../../docs/agents.md)。

| 指标 | 硬断言与优化指向 |
|---|---|
| scan_uncached、cold/warm_health、cold/warm_ready | 源和会话数、解析错误、两层 FTS、用量就绪和重启缓存命中。区分扫描、可服务时间、后台补建；冷指应用缓存为空，不清系统页缓存。 |
| list、filter、fuzzy、detail、list_ndjson | 按已知键、更新时间、过滤集合验收；定位全量排序、模糊匹配、详情生成与传输成本。 |
| full_read(_long)、latest、older、oldest、around | 逐条核对种类、顺序、正文、用量，长历史翻至末尾无重漏，最早页和定位窗口对照完整序列；同一源行多事件按 pos 保组。区分长文件解码、翻页和随机定位。 |
| fts_code/cjk/short_first/repeat、fts_page | 10 中文、10 代码词，加公共标记和短词，各 5 次。逐词验非空、精确会话和事件集合、片段、重复顺序、跨页无重漏。区分首次解压/建缓存、复用、短词扫描和分页。 |
| usage、session_usage、trajectory | 每会话和总计、步数与输入输出量、链路步骤逐项比对；区分聚合与重读构建开销。 |
| concurrent_decode、batch_wall | 4 个并发消费者每人 25 次，各自完整解码，结果须与单读相等；查锁竞争和排队。前者含客户端解码，后者还含校验，不是纯服务端耗时。 |
| append_stream、append_search | 追加至 NDJSON 客户端收取、断线回放、快照一致、新事件可搜。查监听与索引追赶；后者从同一追加起算，含首条回放及约 20 ms 轮询间隔。 |
| cli_list、cli_search、mcp_start_list | 实际子进程启动到输出完成，CLI 与 MCP 必须返回预期结果；对照 REST 识别进程、协议、序列化开销。 |
| resources、cold/warm_cache | 每个守护进程独立记录 user/sys CPU 秒、峰值 RSS 字节、上下文切换、退出状态与 FTS 字节；检查是否以占用换延迟。两阶段工作量不同，只横比同阶段，不代表整机功耗或长期驻留。 |

普通 HTTP 样本含新建 TCP 到读完响应，不含客户端 JSON 解析；按名称汇集原始毫秒样本，给 n、p50、max、样本数 ≥20 时给 inclusive p95。少样本看原始值，不外推尾部。此处没有 UI、全适配器、真实历史库或长期压力验收，不能代替 [项目性能预算](../../docs/conventions/DEVELOPMENT.md) 的实机检查。

方法参考（2027-01-01 核对）：[pyperf 的独立进程与多轮测量](https://pyperf.readthedocs.io/en/latest/run_benchmark.html)、[SPEC 运行与报告规则](https://www.spec.org/cpu2017/Docs/runrules.html)。实际复用 Python 标准库 [os.wait4](https://docs.python.org/3/library/os.html#os.wait4)、[statistics.quantiles](https://docs.python.org/3/library/statistics.html#statistics.quantiles)、HTTP 与并发库，不依赖被测仓库内部实现。
