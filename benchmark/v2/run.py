"""Large-corpus black-box consumer benchmark. Read README.md before use."""

import argparse
import datetime as dt
import hashlib
import json
import os
import platform
import random
import signal
import statistics
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path
from urllib.parse import quote

ROOT = Path(__file__).resolve().parent
V1 = ROOT.parent / "v1"
V1_SEAL = "4414edfc992c48ba32451b7bf3b3f2f87117625fdef4748bd44d31b28a9e98e8"
if (
    hashlib.sha256((V1 / "run.py").read_bytes()).hexdigest()
    != "f9164dbf7753a6c93e22bda6d4a2b00a0bb6b6dad080d9576c2a70e1a5f8b675"
):
    raise ValueError("v1 runner drift")

sys.dont_write_bytecode = True
sys.path.insert(0, str(V1))
import run as v1

check = v1.check


def verify(anchor):
    v1.verify(V1_SEAL)
    manifest = ROOT / "SHA256SUMS"
    check(v1.digest(manifest.read_bytes()) == anchor, "v2 seal mismatch")
    names = {"SHA256SUMS"}
    for row in manifest.read_text().splitlines():
        sha, name = row.split("  ")
        path = ROOT / name
        check(not path.is_symlink() and v1.digest(path.read_bytes()) == sha, "v2 file drift")
        names.add(name)
    check({p.name for p in ROOT.iterdir()} == names, "v2 directory drift")


def rss(pid):
    # BSD ps and procps both report RSS in KiB.
    size = int(subprocess.check_output(["/bin/ps", "-p", str(pid), "-o", "rss="], timeout=3))
    check(size > 0, "missing RSS")
    return size * 1024


class Scale(v1.Trial):
    def __init__(self, binary, home, report):
        self.binary = binary
        self.home = home
        self.port = v1.available_port()
        self.env = v1.home_env(home, self.port)
        self.report = report
        self.samples = report["latency_ms"] = {}
        self.full = report["profile"] == "full"
        self.n, self.depth, self.queries = (10000, 4096, 40) if self.full else (128, 128, 4)
        self.rng = random.Random(report["salt"] ^ 129047)
        self.contract = hashlib.sha256()
        self.generate()

    def uid(self):
        return str(uuid.UUID(int=self.rng.getrandbits(128), version=4))

    def generate(self):
        root = self.home / ".claude/projects/-synthetic-work"
        root.mkdir(parents=True)
        self.terms = [
            "".join(self.rng.choices("GHJKLMNPQRSTUVWXYZ", k=10)) for _ in range(2 * self.queries)
        ]
        check(len(set(self.terms)) == len(self.terms), "term collision")
        self.groups = {q: [] for q in self.terms}
        self.keys = []
        expected = hashlib.sha256()
        base = dt.datetime(2026, 1, 1, tzinfo=dt.timezone.utc)
        self.start = base
        for i in range(self.n):
            sid = self.uid()
            key = "claude:" + sid
            term = self.terms[i % len(self.terms)]
            self.groups[term].append(key)
            self.keys.append(key)
            text = "-".join(term) + " 工作区 " + self.uid()[:16]
            row = v1.line(sid, (base + dt.timedelta(seconds=i)).isoformat(), self.uid(), "user", text, 0)
            (root / (sid + ".jsonl")).write_bytes(row)
            expected.update(row)

        self.sid = self.uid()
        self.key = "claude:" + self.sid
        self.keys.append(self.key)
        self.path = root / (self.sid + ".jsonl")
        self.endpoint = "sessions/" + quote(self.key) + "/events"
        self.texts = []
        self.ids = []
        self.head = 37
        with self.path.open("wb") as stream:
            for i in range(self.depth):
                self.ids.append(self.uid())
                text = self.uid() + " " + ("代码 / payload data segment " * 258)
                self.texts.append(text)
                stream.write(self.row(i))
            # Same UUID far outside the first page: stopping at its first N rows is wrong.
            for i in (2, self.head - 1):
                self.texts[i] = "revised " + self.uid()
                stream.write(self.row(i))
        self.small_sha256 = expected.hexdigest()
        self.initial = self.path.read_bytes()
        expected.update(self.initial)
        self.report.update(
            fixture_sha256=expected.hexdigest(),
            history_bytes=len(self.initial),
            sessions=len(self.keys),
            history_messages=self.depth,
        )

    def row(self, index):
        stamp = (self.start + dt.timedelta(seconds=50000 + index)).isoformat()
        return v1.line(self.sid, stamp, self.ids[index], "user", self.texts[index], 0)

    def sample_rss(self, pid, phase, name):
        samples = []
        for _ in range(3):
            samples.append(rss(pid))
            time.sleep(0.03)
        self.report[phase]["rss_bytes"][name] = samples

    def oldest(self, phase, limit, name):
        data = self.get(self.endpoint, phase + "_" + name, oldest="true", limit=limit, max_text=0)
        rows = data["events"]
        check(
            data["session"] == self.key
            and data["next_before"] is None
            and [r["text"] for r in rows] == self.texts[:limit]
            and all(
                r["kind"] == "user_message" and r["session"] == self.key and not r.get("truncated")
                for r in rows
            )
            and len({r["id"] for r in rows}) == limit,
            "oldest content/identity mismatch",
        )
        self.contract.update(v1.canonical(rows))
        return rows

    def consume(self, phase, pid):
        offset = 0 if phase == "cold" else self.queries
        for term in self.terms[offset : offset + self.queries]:
            results = self.get("sessions", phase + "_fuzzy_unique", q=term, limit=200)
            keys = [r["key"] for r in results]
            check(keys and sorted(keys) == sorted(self.groups[term]), "fuzzy cohort mismatch")
            self.contract.update(v1.canonical(keys))
        self.sample_rss(pid, phase, "searched")
        first = self.oldest(phase, self.head, "oldest_first")
        for i in range(10 if self.full else 2):
            size = self.head + (i * 11) % 23
            check(
                self.oldest(phase, size, "oldest_varied")[: self.head] == first,
                "oldest inconsistent prefix",
            )
        self.sample_rss(pid, phase, "paged")
        if phase == "warm":
            self.texts[1] = "fresh " + self.uid()
            self.texts.append("tail " + self.uid())
            self.ids.append(self.uid())
            delta = self.row(1) + self.row(self.depth)
            start = v1.CLOCK()
            with self.path.open("ab") as stream:
                stream.write(delta)
            # An increment in metadata is a barrier, not a sleep-based correctness check.
            cutoff = int((self.start + dt.timedelta(seconds=50000 + self.depth)).timestamp() * 1000)
            while True:
                info = self.get("sessions/" + quote(self.key))
                if info["updated_at"] == cutoff:
                    break
                check(v1.elapsed(start) < 10000, "append metadata visibility timeout")
                time.sleep(0.03)
            self.record("warm_append_visible", v1.elapsed(start))
            changed = self.oldest(phase, self.head, "oldest_after_append")
            check(
                changed[1]["id"] == first[1]["id"] and changed[1]["text"] != first[1]["text"],
                "stale same-id update",
            )
            self.initial += delta
        all_rows = self.get(self.endpoint, phase + "_complete_history", limit=10000, max_text=0)
        events = all_rows["events"]
        check(
            all_rows["next_before"] is None
            and [r["text"] for r in events] == self.texts
            and len({r["id"] for r in events}) == len(self.texts)
            and all(r["kind"] == "user_message" and r["session"] == self.key for r in events),
            "incomplete large history",
        )
        self.contract.update(v1.canonical(events))

    def phase(self, name):
        block = self.report[name] = {"rss_bytes": {}}
        start = v1.CLOCK()
        proc = subprocess.Popen(
            [
                self.binary,
                "daemon",
                "-f",
                "--bind",
                f"127.0.0.1:{self.port}",
                "--no-fts",
                "--no-price-sync",
                "--no-update-check",
                "--read-only",
            ],
            cwd=self.home,
            env=self.env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            while True:
                check(v1.elapsed(start) < 90000, "health timeout")
                try:
                    health = self.get("health")
                    break
                except ConnectionRefusedError:
                    time.sleep(0.01)
            self.record(name + "_health", v1.elapsed(start))
            check(
                health["ok"] and health["read_only"] and health["sessions"] == len(self.keys), "health"
            )
            self.report["version"] = health["version"]
            while True:
                stats = self.get("stats")
                if stats["usage"]["ready"]:
                    break
                check(v1.elapsed(start) < 120000, "usage readiness timeout")
                time.sleep(0.05)
            self.record(name + "_ready", v1.elapsed(start))
            v1.stats_ok(stats, len(self.keys))
            block["restored"] = stats["restored_from_cache"]
            check(
                not stats.get("fts")
                and (block["restored"] == 0 if name == "cold" else block["restored"] >= self.n),
                "cache/FTS mismatch",
            )
            self.sample_rss(proc.pid, name, "ready")
            self.consume(name, proc.pid)
            self.sample_rss(proc.pid, name, "consumed")
            time.sleep(2 if self.full else 0.2)
            self.sample_rss(proc.pid, name, "idle")
            v1.stats_ok(self.get("stats"), len(self.keys))
            check(self.path.read_bytes() == self.initial, "unexpected source mutation")
        finally:
            try:
                os.kill(proc.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            stop = v1.CLOCK()
            while True:
                pid, status, usage = os.wait4(proc.pid, os.WNOHANG)
                if pid:
                    break
                if v1.elapsed(stop) > 5000:
                    os.kill(proc.pid, signal.SIGKILL)
                time.sleep(0.01)
            proc.returncode = os.waitstatus_to_exitcode(status)
            block.update(
                exit=proc.returncode,
                cpu_s=usage.ru_utime + usage.ru_stime,
                peak_rss_bytes=usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024),
            )
            check(proc.returncode in (0, -signal.SIGTERM), "daemon exit")


def compare(a, b, anchor):
    def load(path):
        blob = path.read_bytes()
        data = json.loads(blob)
        check(
            data["passed"] and data["v"] == 2 and data["profile"] == "full" and data["seal"] == anchor,
            "not a successful v2 full report",
        )
        check(
            data["sessions"] == 10001
            and data["history_messages"] == 4096
            and data["history_bytes"] > 30 * 2**20,
            "corpus size",
        )
        check(data["summary_ms"] == v1.summary([data]), "summary drift")
        m = {}
        for metric, s in sorted(data["summary_ms"].items()):
            m[metric + "_p50_ms"] = s["p50"]
            if s["p95"] is not None:
                m[metric + "_p95_ms"] = s["p95"]
        for phase in ("cold", "warm"):
            check(
                len(data["latency_ms"][phase + "_fuzzy_unique"]) == 40
                and len(data["latency_ms"][phase + "_oldest_varied"]) == 10,
                "sample count",
            )
            for stage in ("ready", "searched", "paged", "consumed", "idle"):
                samples = data[phase]["rss_bytes"][stage]
                check(len(samples) == 3 and min(samples) > 0, "invalid RSS")
                m[phase + "_" + stage + "_MiB"] = statistics.median(samples) / 2**20
            m[phase + "_peak_MiB"] = data[phase]["peak_rss_bytes"] / 2**20
            m[phase + "_cpu_s"] = data[phase]["cpu_s"]
        print("report", v1.digest(blob), "binary", data["binary_sha256"])
        return data, m

    left, x = load(a)
    right, y = load(b)
    for k in ("salt", "fixture_sha256", "output_sha256", "os", "python", "cpu_count"):
        check(left[k] == right[k], "unpaired " + k)
    check(x.keys() == y.keys(), "metrics mismatch")
    print(f"{'metric':<38} {'before':>10} {'after':>10} {'change':>10}")
    for k, v in x.items():
        print(f"{k:<38} {v:10.3f} {y[k]:10.3f} {y[k] / v - 1:+10.1%}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--seal", required=True)
    parser.add_argument("--profile", choices=["smoke", "full"], default="full")
    parser.add_argument("--salt", type=int, default=0)
    parser.add_argument(
        "--compare", action="store_true", help="treat positional arguments as full report paths"
    )
    args = parser.parse_args()
    verify(args.seal)
    if args.compare:
        return compare(args.binary, args.output, args.seal)
    check(0 <= args.salt < 2**64 and ROOT.parent not in args.output.resolve().parents, "salt/output")
    binary = args.binary.resolve(strict=True)
    report = {
        "v": 2,
        "seal": args.seal,
        "profile": args.profile,
        "salt": args.salt,
        "passed": False,
        "binary_sha256": v1.digest(binary.read_bytes()),
        "started": time.time(),
        "python": platform.python_version(),
        "os": platform.platform(),
        "cpu_count": os.cpu_count(),
        "load": os.getloadavg(),
    }
    fd = os.open(args.output, os.O_WRONLY | os.O_EXCL | os.O_CREAT, 0o400)
    with os.fdopen(fd, "wb") as stream:
        try:
            with tempfile.TemporaryDirectory() as tmp:
                trial = Scale(binary, Path(tmp), report)
                trial.phase("cold")
                trial.phase("warm")
                small = hashlib.sha256()
                for key in trial.keys[:-1]:
                    small.update((trial.path.parent / (key.split(":")[1] + ".jsonl")).read_bytes())
                check(small.hexdigest() == trial.small_sha256, "source corpus mutation")
                report["output_sha256"] = trial.contract.hexdigest()
            verify(args.seal)
            check(report["binary_sha256"] == v1.digest(binary.read_bytes()), "binary changed")
            report["summary_ms"] = v1.summary([report])
            report["passed"] = True
        except Exception as exc:
            report["failure"] = {"type": type(exc).__name__}
            if type(exc) is ValueError:
                report["failure"]["reason"] = str(exc)[:100]
            raise
        finally:
            report["finished"] = time.time()
            stream.write(v1.canonical(report) + b"\n")
            stream.flush()
            os.fsync(stream)
    for phase in ("cold", "warm"):
        values = report[phase]["rss_bytes"]
        print(phase, "RSS MiB", {k: round(statistics.median(v) / 2**20, 2) for k, v in values.items()})
    print("passed", args.output)


if __name__ == "__main__":
    main()
