"""Validate paired full reports before comparing. No composite score."""

import argparse
import json
import statistics
from pathlib import Path

from run import SEEDS, check, digest, summary, verify


def load(path, seal):
    data = path.read_bytes()
    report = json.loads(data)
    check(
        report["seal"] == seal and report["v"] == 1 and report["profile"] == "full" and report["passed"],
        "missing or failed full run",
    )
    trials = report["trials"]
    check([t["seed"] for t in trials] == [s ^ report["salt"] for s in SEEDS], "seed set/order mismatch")
    for t in trials:
        check(t["passed"] and t["sessions"] == 96 and t["messages"] >= 1784, "missing trial data")
        check(
            len(t["latency_ms"]["fts_cjk_repeat"]) == 40
            and len(t["latency_ms"]["append_stream"]) == 5
            and len(t["latency_ms"]["concurrent_decode"]) == 200,
            "incomplete measurements",
        )
    metrics = summary(trials)
    check(metrics == report["summary_ms"], "bad summary")
    for stage in ("cold", "warm"):
        stats = [t["resources"][stage] for t in trials]
        metrics[stage + "_rss_MiB"] = {
            "p50": statistics.median(s["peak_rss_bytes"] for s in stats) / 2**20
        }
        metrics[stage + "_cpu_ms"] = {
            "p50": 1000 * statistics.median(s["user_s"] + s["sys_s"] for s in stats)
        }
        metrics[stage + "_fts_MiB"] = {
            "p50": statistics.median(t[stage + "_cache"]["fts_bytes"] for t in trials) / 2**20
        }
    print("report", digest(data), "binary", report["binary_sha256"])
    return report, metrics


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("before", type=Path)
    p.add_argument("after", type=Path)
    p.add_argument("--seal", required=True)
    args = p.parse_args()
    verify(args.seal)
    a, ma = load(args.before, args.seal)
    b, mb = load(args.after, args.seal)
    for k in ("day", "salt", "os", "python", "cpu_count"):
        check(a[k] == b[k], "environment mismatch: " + k)
    for x, y in zip(a["trials"], b["trials"]):
        for k in ("fixture_sha256", "events_sha256", "rank_sha256", "messages", "fixture_bytes"):
            check(x[k] == y[k], "input or output drift: " + k)
        check(
            {n: len(ms) for n, ms in x["latency_ms"].items()}
            == {n: len(ms) for n, ms in y["latency_ms"].items()},
            "sample count changed",
        )
    print(f"{'metric':<32} {'before':>11} {'after':>11} {'change':>9}")
    for k, v in ma.items():
        for q in ("p50", "p95"):
            x = v.get(q)
            if x is not None:
                y = mb[k][q]
                diff = f"{y / x - 1:+.1%}" if x else "n/a"
                print(f"{k + '.' + q:<32} {x:11.4f} {y:11.4f} {diff:>9}")


if __name__ == "__main__":
    main()
