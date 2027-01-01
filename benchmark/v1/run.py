"""Uniflo v1 • independent loopback black-box workloads. See README.md."""

import argparse
import concurrent.futures
import contextlib
import datetime as dt
import hashlib
import http.client
import json
import os
import platform
import random
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import traceback
import uuid
from pathlib import Path
from urllib.parse import quote, urlencode

ROOT = Path(__file__).resolve().parent
CLOCK = time.perf_counter_ns
HOST = "127.0.0.1"
SEEDS = (11029, 84071, 370241)


def check(value, message):
    if not value:
        raise ValueError(message)


def digest(blob):
    return hashlib.sha256(blob).hexdigest()


def canonical(data):
    return json.dumps(data, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode()


def home_env(home, port):
    return {
        "HOME": str(home),
        "UNIFLO_HOME": str(home),
        "UNIFLO_DATA_DIR": str(home / "data"),
        "UNIFLO_CACHE_DIR": str(home / "cache"),
        "TMPDIR": str(home),
        "TZ": "UTC",
        "UNIFLO_URL": f"http://{HOST}:{port}",
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        "UNIFLO_LANG": "en",
    }


def line(sid, instant, uid, role, text, cost):
    msg = {"role": role, "content": [{"type": "text", "text": text}]}
    if role == "assistant":
        msg.update(
            id=uid,
            model="claude-sonnet-4-5",
            stop_reason="end_turn",
            usage={"input_tokens": cost, "output_tokens": 7},
        )
    return (
        canonical(
            {
                "sessionId": sid,
                "cwd": "/synthetic/work",
                "type": role,
                "uuid": uid,
                "timestamp": instant,
                "message": msg,
            }
        )
        + b"\n"
    )


def generate(home, seed, day, n, depth):
    rng = random.Random(seed)

    def uid():
        return str(uuid.UUID(int=rng.getrandbits(128), version=4))

    marker = "probe" + uid()[:8]
    terms = [prefix + str(i) + marker[-4:] for prefix in ("测试检索", "dispatch_fn") for i in range(10)]
    sessions = {}
    start = dt.datetime.fromisoformat(day + "T00:00:00+00:00")
    for i in range(n):
        sid = uid()
        codex = i % 3 == 1
        harness = "codex" if codex else "claude"
        key = harness + ":" + sid
        base = start - dt.timedelta(days=1 if i % 2 else 32, seconds=7200 * i)

        def ts(index, base=base):
            return (base + dt.timedelta(seconds=index)).isoformat().replace("+00:00", "Z")

        if codex:
            path = (
                home
                / ".codex/sessions"
                / base.strftime("%Y/%m/%d")
                / f"rollout-{base:%Y-%m-%dT%H-%M-%S}-{sid}.jsonl"
            )
            data = (
                canonical(
                    {
                        "type": "session_meta",
                        "timestamp": ts(0),
                        "payload": {"id": sid, "cwd": "/synthetic/work"},
                    }
                )
                + b"\n"
            )
        else:
            path = home / ".claude/projects/-synthetic-work" / (sid + ".jsonl")
            data = b""
        count = depth if i == 0 else rng.randrange(4, 12) * 2
        expected, costs, rows = [], [], []
        for j in range(count):
            role = "user" if j % 2 == 0 else "assistant"
            text = f"{uid()[:12]} record {i}/{j} " + "segment 数据 " * rng.randrange(1, 16)
            if j == 0:
                text = (
                    f"{marker} 归档 "
                    + text
                    + " ".join(t for k, t in enumerate(terms) if (i + k) % (2 + k % 5) == 0)
                )
            if j == 2 and i == 0:
                text += " " + " ".join(terms)
            if i == 0 and j == 1:
                text += "section / 中文 " * 4096
            expected.append((role + "_message", text))
            if codex:
                part = "input_text" if role == "user" else "output_text"
                rows.append(
                    canonical(
                        {
                            "timestamp": ts(j + 1),
                            "type": "response_item",
                            "payload": {
                                "type": "message",
                                "role": role,
                                "content": [{"type": part, "text": text}],
                            },
                        }
                    )
                    + b"\n"
                )
            else:
                cost = rng.randrange(15, 128)
                if role == "assistant":
                    costs.append(cost)
                rows.append(line(sid, ts(j + 1), uid(), role, text, cost))
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data + b"".join(rows))
        end = base.timestamp() + count
        os.utime(path, (end, end))
        sessions[key] = {"messages": expected, "costs": costs, "path": path, "updated": int(end * 1000)}
    return marker, terms, sessions


def stats_ok(stats, count):
    check(stats["sessions"] == stats["sources"] == count, "incomplete session/source index")
    check(not stats["unknown"] and stats["bad_lines"] == stats["read_errors"] == 0, "reader errors")


def available_port():
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        return sock.getsockname()[1]


def elapsed(start):
    return (CLOCK() - start) / 1e6


class Trial:
    def __init__(self, binary, home, seed, day, profile, report):
        self.binary, self.home, self.seed, self.report = binary, home, seed, report
        self.day = day
        n, depth, self.rounds = {"smoke": (12, 80, 1), "full": (96, 1024, 5)}[profile]
        self.marker, self.terms, self.sessions = generate(home, seed, day, n, depth)
        self.keys = sorted(self.sessions, key=lambda k: -self.sessions[k]["updated"])
        self.port = available_port()
        self.env = home_env(home, self.port)
        self.samples = report["latency_ms"] = {}
        self.oracle = hashlib.sha256()
        self.files = {k: v["path"].read_bytes() for k, v in self.sessions.items()}
        report.update(
            seed=seed,
            sessions=n,
            messages=sum(len(d["messages"]) for d in self.sessions.values()),
            fixture_bytes=sum(map(len, self.files.values())),
            fixture_sha256=digest(b"".join(self.files.values())),
            resources={},
        )

    def record(self, name, ms):
        if name:
            self.samples.setdefault(name, []).append(round(ms, 6))

    def get(self, path, name=None, **query):
        with contextlib.closing(http.client.HTTPConnection(HOST, self.port, timeout=6)) as conn:
            target = "/v1/" + path + "?" + urlencode(query)
            start = CLOCK()
            conn.request("GET", target)
            res = conn.getresponse()
            body = res.read()
            self.record(name, elapsed(start))
            if path.startswith("sessions"):
                check(res.getheader("x-uniflo-seq") is not None, "snapshot sequence")
            check(res.status == 200, f"bad response: {name} HTTP {res.status}")
            if query.get("format") == "ndjson":
                return [json.loads(row) for row in body.splitlines()]
            return json.loads(body)

    def cli(self, name, *args):
        start = CLOCK()
        data = subprocess.check_output(
            [self.binary, *args, "--json"],
            cwd=self.home,
            env=self.env,
            timeout=25,
            stderr=subprocess.DEVNULL,
        )
        self.record(name, elapsed(start))
        return json.loads(data)

    @contextlib.contextmanager
    def daemon(self, stage):
        start = CLOCK()
        proc = subprocess.Popen(
            [
                self.binary,
                "daemon",
                "-f",
                "--bind",
                f"{HOST}:{self.port}",
                "--no-update-check",
                "--no-price-sync",
                "--read-only",
            ],
            cwd=self.home,
            env=self.env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            while True:
                check(elapsed(start) < 30000, "start timeout")
                try:
                    health = self.get("health")
                    break
                except ConnectionRefusedError:
                    time.sleep(0.005)
            self.record(stage + "_health", elapsed(start))
            check(
                health["ok"] and health["read_only"] and health["sessions"] == len(self.keys),
                "health/read-only/count mismatch",
            )
            self.report["version"] = health["version"]
            while True:
                stats = self.get("stats")
                fts = stats["fts"]
                check(fts and not fts["errors"], "FTS failure")
                if stats["usage"]["ready"] and not fts["indexing"] and not fts.get("warming"):
                    break
                check(elapsed(start) < 45000, "background indexes timeout")
                time.sleep(0.02)
            self.record(stage + "_ready", elapsed(start))
            stats_ok(stats, len(self.keys))
            check(
                fts["progress"]["done"] == fts["progress"]["total"] == len(self.keys)
                and fts["hot_events"] > 0
                and fts["cold_events"] > 0,
                "tier coverage",
            )
            self.report[stage + "_cache"] = {
                "restored": stats["restored_from_cache"],
                "fts_bytes": fts["bytes"],
                "hot": fts["hot_events"],
                "cold": fts["cold_events"],
            }
            if stage == "warm":
                check(stats["restored_from_cache"] > 0, "restart did not reuse index cache")
            yield
        finally:
            # Reap exactly this child. Popen.poll/terminate would consume wait4 data.
            with contextlib.suppress(ProcessLookupError):
                os.kill(proc.pid, signal.SIGTERM)
            stop = CLOCK()
            forced = False
            while True:
                pid, status, usage = os.wait4(proc.pid, os.WNOHANG)
                if pid:
                    break
                if elapsed(stop) > 5000:
                    forced = True
                    os.kill(proc.pid, signal.SIGKILL)
                time.sleep(0.005)
            proc.returncode = os.waitstatus_to_exitcode(status)
            self.report["resources"][stage] = {
                "user_s": usage.ru_utime,
                "sys_s": usage.ru_stime,
                "peak_rss_bytes": usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024),
                "voluntary_switches": usage.ru_nvcsw,
                "involuntary_switches": usage.ru_nivcsw,
                "exit": proc.returncode,
                "forced": forced,
            }
            check(not forced and proc.returncode in (0, -signal.SIGTERM), "abnormal daemon exit")

    def lists(self):
        for r in range(4 * self.rounds):
            subset = [k for k in self.keys if k.startswith("codex:")]
            for name, q, keys in (
                ("list", "", self.keys),
                ("filter", "h:codex", subset),
                ("fuzzy", "'" + self.marker, self.keys),
            ):
                got = self.get("sessions", name, q=q, limit=200)
                actual = [s["key"] for s in got]
                check(
                    (sorted(actual) == sorted(keys) if name == "fuzzy" else actual == keys),
                    f"bad {name} membership or order",
                )
            key = self.keys[r % len(self.keys)]
            detail = self.get("sessions/" + quote(key), "detail")
            check(
                detail["key"] == key and detail["updated_at"] == self.sessions[key]["updated"],
                "wrong session metadata",
            )
        wire = self.get("sessions", "list_ndjson", limit=200, format="ndjson")
        check([s["key"] for s in wire] == self.keys, "bad NDJSON list")
        for r in range(self.rounds):
            got = self.cli("cli_list", "ls", "-n", "200")
            check([s["key"] for s in got] == self.keys, "bad CLI list")

    def events(self):
        for key, d in self.sessions.items():
            path = "sessions/" + quote(key) + "/events"
            ev = self.get(
                path,
                "full_read_long" if key == next(iter(self.sessions)) else "full_read",
                limit=10000,
                max_text=0,
            )
            rows = ev["events"]
            kinds = []
            for kind, _ in d["messages"]:
                kinds.append(kind)
                if kind == "assistant_message" and d["costs"]:
                    kinds.extend(["usage", "turn_end"])
            check(
                ev["session"] == key
                and ev.get("next_before") is None
                and [e["kind"] for e in rows] == kinds,
                "event count/order mismatch",
            )
            check(
                len({e["id"] for e in rows}) == len(rows)
                and all(e["id"] and e["session"] == key and not e.get("truncated") for e in rows),
                "event identity",
            )
            check(
                [(e["kind"], e["text"]) for e in rows if e["kind"].endswith("_message")]
                == d["messages"],
                "lost or altered message",
            )
            check(
                [(e["input"], e["output"]) for e in rows if e["kind"] == "usage"]
                == [(cost, 7) for cost in d["costs"]],
                "event usage mismatch",
            )
            self.oracle.update(canonical(rows))
            d["events"] = rows
        key = next(iter(self.sessions))
        path = "sessions/" + quote(key) + "/events"
        rows = self.sessions[key]["events"]
        cursor = {}
        end = len(rows)
        size = 29 + self.seed % 7
        while end:
            page = self.get(path, "older" if cursor else "latest", limit=size, max_text=0, **cursor)
            n = len(page["events"])
            begin = max(0, end - size)
            while begin and rows[begin - 1]["pos"] == rows[begin]["pos"]:
                begin -= 1
            check(
                n == end - begin and page["events"] == rows[begin:end],
                "page gap/overlap or underfill",
            )
            end -= n
            check((page["next_before"] is None) == (end == 0), "cursor termination")
            cursor = {"before": page["next_before"]}
        for r in range(4 * self.rounds):
            limit = size + r % 5
            first = self.get(path, "oldest", limit=limit, oldest="true", max_text=0)
            total = limit
            while total < len(rows) and rows[total]["pos"] == rows[limit - 1]["pos"]:
                total += 1
            check(first["events"] == rows[:total] and first["next_before"] is None, "oldest page")
            i = (self.seed + 43 * r) % len(rows)
            anchor = rows[i]["id"]
            near = self.get(path, "around", limit=limit, around=anchor, max_text=0)
            window = near["events"]
            begin = rows.index(window[0])
            check(
                near["around"] == anchor
                and len(window) == limit
                and begin <= i < begin + limit
                and window == rows[begin : begin + limit],
                "around result",
            )

    def search(self):
        ranks = hashlib.sha256()
        for term in [self.marker, "归档", *self.terms]:
            expected = {
                k: {e["id"] for e in d["events"] if term in e.get("text", "")}
                for k, d in self.sessions.items()
            }
            wanted = {k: v for k, v in expected.items() if v}
            check(wanted, "empty search oracle")
            group = "short" if len(term) < 3 else "code" if term.isascii() else "cjk"
            for i in range(self.rounds):
                res = self.get(
                    "search", "fts_" + group + ("_first" if i == 0 else "_repeat"), q=term, limit=200
                )
                check(
                    not res["indexing"]
                    and not res.get("partial")
                    and res["total"] == len(res["results"]) == len(wanted),
                    "FTS incomplete",
                )
                keys = [item["session"] for item in res["results"]]
                check(sorted(keys) == sorted(wanted), "FTS membership")
                for item in res["results"]:
                    hits = item["hits"]
                    check(
                        len(hits) == len(wanted[item["session"]])
                        and {h["event"] for h in hits} == wanted[item["session"]]
                        and all(h["kind"] == "user_message" and term in h["snippet"] for h in hits),
                        "FTS event/snippet",
                    )
                if i == 0:
                    order = keys
                check(keys == order, "FTS unstable rank")
            ranks.update(canonical(order))
            if term == self.marker:
                paged = []
                for offset in range(0, len(order), 7):
                    p = self.get("search", "fts_page", q=term, offset=offset, limit=7)
                    check(
                        p["offset"] == offset and p["total"] == len(order) and len(p["results"]) <= 7,
                        "FTS pagination metadata",
                    )
                    paged.extend(item["session"] for item in p["results"])
                check(paged == order, "FTS pages lost or reordered")
                cli = self.cli("cli_search", "grep", "-n", "200", term)
                check([s["session"] for s in cli["results"]] == order, "CLI search divergence")

        self.report["rank_sha256"] = ranks.hexdigest()

    def usage(self):
        expected = {key: v["costs"] for key, v in self.sessions.items() if v["costs"]}
        for i in range(4 * self.rounds):
            report = self.get("usage", "usage", q="h:claude", group_by="session", limit=200)
            rows = report["rows"]
            check(
                report["indexing"]["ready"] and sorted(row["key"] for row in rows) == sorted(expected),
                "usage coverage",
            )
            for row in rows + [report["totals"]]:
                costs = (
                    expected[row["key"]]
                    if row is not report["totals"]
                    else [c for group in expected.values() for c in group]
                )
                check(
                    row["steps"] == row["prompts"] == len(costs)
                    and row["input"] == sum(costs)
                    and row["output"] == 7 * len(costs),
                    "usage aggregate",
                )

        key = next(iter(self.sessions))
        path = "sessions/" + quote(key)
        expected = [
            (e["id"], e["input"], e["output"])
            for e in self.sessions[key]["events"]
            if e["kind"] == "usage"
        ]
        for _ in range(self.rounds):
            steps = self.get(path + "/usage", "session_usage")["steps"]
            turns = self.get(path + "/trajectory", "trajectory")["turns"]
            for group in (steps, [s for turn in turns for s in turn["steps"]]):
                check(
                    [(s["event"], s["input"], s["output"]) for s in group] == expected,
                    "usage/trajectory step mismatch",
                )

    def mcp(self):
        init = {
            "jsonrpc": "2.0",
            "method": "initialize",
            "id": 1,
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "consumer", "version": "1"},
            },
        }
        initialized = {"jsonrpc": "2.0", "method": "notifications/initialized"}
        call = {
            "jsonrpc": "2.0",
            "method": "tools/call",
            "id": 2,
            "params": {"name": "uniflo_sessions", "arguments": {"limit": 100, "structured": True}},
        }
        requests = b"".join(canonical(obj) + b"\n" for obj in (init, initialized, call))
        for _ in range(self.rounds):
            start = CLOCK()
            out = subprocess.check_output(
                [self.binary, "mcp"],
                input=requests,
                timeout=20,
                env=self.env,
                cwd=self.home,
                stderr=subprocess.DEVNULL,
            )
            self.record("mcp_start_list", elapsed(start))
            reply = [json.loads(row) for row in out.splitlines()]
            check([r["id"] for r in reply] == [1, 2] and not reply[1]["result"]["isError"], "MCP error")
            got = reply[1]["result"]["structuredContent"]["sessions"]
            check([s["key"] for s in got] == self.keys, "MCP list mismatch")

    def consumers(self):
        # Independent connections and consumers; no concurrent mutation of report data.
        def worker(slot):
            measurements = []
            for r in range(5 * self.rounds):
                key = self.keys[(r * 17 + slot) % len(self.keys)]
                start = CLOCK()
                data = self.get("sessions/" + quote(key) + "/events", limit=10000, max_text=0)
                measurements.append(elapsed(start))
                check(
                    data["session"] == key and data["events"] == self.sessions[key]["events"],
                    "consumer event divergence",
                )
            return measurements

        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            start = CLOCK()
            samples = list(pool.map(worker, range(4)))
            self.record("batch_wall", elapsed(start))
        for values in samples:
            for ms in values:
                self.record("concurrent_decode", ms)

    def stream(self, key, count):
        d = self.sessions[key]
        params = {"session": key, "types": "event", "kinds": "user_message", "max_text": 0}

        def subscribe(stack, since):
            c = stack.enter_context(
                contextlib.closing(http.client.HTTPConnection(HOST, self.port, timeout=5))
            )
            c.request("GET", "/v1/stream.ndjson?" + urlencode(dict(params, since=since)))
            source = c.getresponse()
            check(
                source.status == 200 and json.loads(source.readline())["type"] == "hello", "NDJSON hello"
            )
            return source

        with contextlib.ExitStack() as stack:
            seq = self.get("health")["seq"]
            source = subscribe(stack, seq)
            for i in range(count):
                text = f"delta{self.marker}{i} 新记录"
                stamp = self.day + f"T00:00:{i:02d}Z"
                uid = str(uuid.uuid5(uuid.NAMESPACE_URL, text))
                data = line(key.split(":")[1], stamp, uid, "user", text, 0)
                start = CLOCK()
                with d["path"].open("ab") as f:
                    f.write(data)
                self.files[key] += data
                result = json.loads(source.readline())
                self.record("append_stream", elapsed(start))
                event = result["event"]
                check(
                    result["type"] == "event"
                    and result["seq"] > seq
                    and event["session"] == key
                    and event["kind"] == "user_message"
                    and event["text"] == text,
                    "stream delivery/order",
                )
                if i == 0:
                    replay = subscribe(stack, seq)
                    check(json.loads(replay.readline()) == result, "reconnect replay mismatch")
                    replay.close()
                seq = result["seq"]
                while True:
                    res = self.get("search", q=text.split()[0], limit=200)
                    if res["results"]:
                        check(
                            [item["session"] for item in res["results"]] == [key]
                            and any(hit["event"] == event["id"] for hit in res["results"][0]["hits"]),
                            "delta search identity",
                        )
                        break
                    check(elapsed(start) < 5000, "delta search not visible")
                    time.sleep(0.02)
                self.record("append_search", elapsed(start))
                page = self.get("sessions/" + quote(key) + "/events", limit=1)
                check(page["events"] == [event], "stream versus snapshot divergence")

    def run(self):
        stats_ok(self.cli("scan_uncached", "scan", "--no-cache")["stats"], len(self.keys))
        with self.daemon("cold"):
            self.lists()
            self.events()
            self.search()
            self.usage()
            self.mcp()
            self.consumers()
        with self.daemon("warm"):
            self.lists()
            self.consumers()
            self.stream(next(k for k in self.keys if k.startswith("claude:")), self.rounds)
            stats = self.get("stats")
            stats_ok(stats, len(self.keys))
            check(stats["fts"]["errors"] == 0, "post-stream errors")
        check(
            all(self.files[k] == d["path"].read_bytes() for k, d in self.sessions.items()),
            "fixture modified",
        )
        self.report.update(events_sha256=self.oracle.hexdigest(), passed=True)


def summary(trials):
    by_name = {}
    for trial in trials:
        for name, ms in trial.get("latency_ms", {}).items():
            by_name.setdefault(name, []).extend(ms)
    return {
        name: {
            "n": len(ms),
            "p50": statistics.median(ms),
            "max": max(ms),
            "p95": statistics.quantiles(ms, n=100, method="inclusive")[94] if len(ms) >= 20 else None,
        }
        for name, ms in sorted(by_name.items())
    }


def verify(anchor):
    seal = ROOT / "SHA256SUMS"
    check(digest(seal.read_bytes()) == anchor, "untrusted benchmark manifest")
    files = {}
    for row in seal.read_text().splitlines():
        expected, name = row.split("  ")
        files[name] = expected
    check(set(files) | {"SHA256SUMS"} == {p.name for p in ROOT.iterdir()}, "unexpected v1 file set")
    for name, expected in files.items():
        path = ROOT / name
        check(
            path.is_file() and not path.is_symlink() and digest(path.read_bytes()) == expected,
            "benchmark drift",
        )


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument("output", type=Path)
    p.add_argument("--seal", required=True)
    p.add_argument("--profile", choices=("smoke", "full"), default="full")
    p.add_argument("--salt", type=int, default=0)
    p.add_argument("--day", default=dt.datetime.now(dt.timezone.utc).date().isoformat())
    args = p.parse_args()
    check(sys.platform == "darwin" or sys.platform.startswith("linux"), "requires Darwin or Linux")
    verify(args.seal)
    binary = args.binary.resolve(strict=True)
    check(ROOT.parent not in args.output.resolve().parents, "report must live outside benchmark")
    check(
        abs((dt.date.fromisoformat(args.day) - dt.datetime.now(dt.timezone.utc).date()).days) <= 1,
        "day must keep fixtures in both FTS tiers",
    )
    check(0 <= args.salt < 2**64, "salt out of range")
    report = {
        "v": 1,
        "seal": args.seal,
        "profile": args.profile,
        "day": args.day,
        "salt": args.salt,
        "binary_sha256": digest(binary.read_bytes()),
        "os": platform.platform(),
        "python": platform.python_version(),
        "cpu_count": os.cpu_count(),
        "load": os.getloadavg(),
        "started": time.time(),
        "passed": False,
        "trials": [],
    }
    # Exclusive before any product execution. Even a failed run owns its report name.
    fd = os.open(args.output, os.O_CREAT | os.O_WRONLY | os.O_EXCL, 0o400)
    with os.fdopen(fd, "wb") as stream:
        try:
            for fixed in SEEDS[:1] if args.profile == "smoke" else SEEDS:
                trial = {"passed": False}
                report["trials"].append(trial)
                with tempfile.TemporaryDirectory() as tmp:
                    Trial(binary, Path(tmp), fixed ^ args.salt, args.day, args.profile, trial).run()
            verify(args.seal)
            check(report["binary_sha256"] == digest(binary.read_bytes()), "binary changed during run")
            report["passed"] = True
            report["summary_ms"] = summary(report["trials"])
        except Exception as exc:
            # Do not copy CLI output, payloads or environment into the report.
            report["failure"] = {
                "type": type(exc).__name__,
                "line": next(
                    f.lineno
                    for f in reversed(traceback.extract_tb(exc.__traceback__))
                    if f.filename == __file__ and f.name != "check"
                ),
            }
            if type(exc) is ValueError:
                report["failure"]["reason"] = str(exc)[:100]
            raise
        finally:
            report["finished"] = time.time()
            stream.write(canonical(report) + b"\n")
            stream.flush()
            os.fsync(stream)
    print(f"{args.profile}: passed, {len(report['trials'])} seed(s); {args.output}")


if __name__ == "__main__":
    main()
