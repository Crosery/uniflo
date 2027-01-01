# Uniflo v2：万会话与大历史消费

> 补充 [v1](../v1/README.md) 的非全文大规模场景，不替换 v1，不与 v1 混算。

状态：`current` · 更新：2027-01-01

**冻结**：整目录只读，任何新增实验或纠错另起 v3。复用冻结 v1 的 HTTP 驱动、环境白名单、序列化和统计；运行前核验 v1 代码及清单、v2 外部封条，结束时复核。验收方另存可信提交 `FREEZE2` 和清单摘要 `SEAL2`，禁止从候选重算。报告在目录外以 O_EXCL、0400 新建；不覆盖失败记录。权限并非签名，照 v1 独立保存每次尝试及摘要。

在仓库根目录，macOS/Linux、Python ≥3.10，指定同机同配置 release 绝对路径 `BASE`、`CANDIDATE`。候选锁定后验收人给出 64 位非负整数 `SALT`，两边同值可重放。至少三组不同盐，交替 AB/BA 顺序，先做 A/A 量噪声。冒烟用 `--profile smoke`，不参与对照。

```sh
set -eu
: "${FREEZE2:?}" "${SEAL2:?}" "${BASE:?}" "${CANDIDATE:?}" "${SALT:?}"
git diff --exit-code "$FREEZE2" -- benchmark/v1 benchmark/v2
test -z "$(git ls-files -o -- benchmark/v1 benchmark/v2)"
D=$(mktemp -d)
git archive "$FREEZE2" benchmark/v1 benchmark/v2 | tar -x -C "$D"
cd "$D/benchmark/v2"
echo "$SEAL2  SHA256SUMS" | shasum -a 256 -c -
shasum -a 256 -c SHA256SUMS
chmod -R a-w "$D/benchmark"
python3 -IB run.py --seal "$SEAL2" --salt "$SALT" "$BASE" "$D/a.json"
python3 -IB run.py --seal "$SEAL2" --salt "$SALT" "$CANDIDATE" "$D/b.json"
python3 -IB run.py --seal "$SEAL2" --compare "$D/a.json" "$D/b.json"
```

## 测量与判读

- 每轮临时 HOME 生成 10,000 个单消息 Claude 会话和一个约 31 MiB、4,096 条唯一消息的大会话。隔离缓存与数据，回环随机端口、禁用更新与价格同步、`--read-only --no-fts`。只对本轮合成文件追加。跨版本须同输入、同输出摘要，正文字段、排序、事件 ID 变化都需排查。
- 启动：`cold/warm_health`、`ready` 从创建进程到可服务、用量就绪。应用冷缓存后复用同一目录重启；核对解析错误、完整会话计数、关闭全文索引、热启动恢复量。不是清空操作系统文件缓存。
- `fuzzy_unique`：每进程 40 个从未查询过的非连续字符模糊词，组内 125 个合成会话；精确核对全组键集合。查扫描和匹配开销，不把重复请求缓存当首查收益；不声称关闭了内部索引。
- `oldest_first/varied`：首次取最早 37 条，再取十种页长。文件末尾已包含两次对第一页的同 ID 覆盖，不能截读开头。热启动后追加另一处覆盖和新尾记录，以更新时间可见为界，复核首屏与全历史每条正文；`append_visible` 含轮询，`oldest_after_append` 衡量失效后重读，`complete_history` 含大响应传输。
- `rss_bytes`：对单个守护进程由系统 `/bin/ps` 各采 3 次（约 30 ms 间隔），取中位数。ready → searched → paged → consumed → idle 依次在就绪、查询、首屏、整份历史、停发请求 2 秒后观察。用于区分常驻索引、排序暂存、分页缓存、大响应缓冲及短时保留；不推断长期泄漏。和 wait4 的 CPU 秒、进程高水位分列。
- HTTP 样本与 v1 同口径；少于 20 条不算 p95。比较器先查封条、配对环境、样本和内容摘要才显示差异，负值表示减少。只比较同阶段，单轮不作提速结论。不能代表真实历史库、全适配器或 FTS 性能。
