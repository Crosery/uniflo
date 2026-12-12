"""Check complete response equality and report local HTTP timings for two release binaries."""

import concurrent.futures
import hashlib
import http.client
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


PORT = 7488
# The relative filter disables the endpoint cache. The later fixed lower bound wins,
# so both processes return identical JSON even though their clocks differ.
SINCE = int(time.time() - 14 * 86400) * 1000
COUNT = 6000


def fixture(home):
    directory = home / '.claude/projects/-synthetic'
    directory.mkdir(parents=True)
    for i in range(COUNT):
        t = SINCE + (i + 1) * 1000
        user = dict(type='user', uuid=f'u{i}', timestamp=t, cwd='/synthetic',
                    message=dict(role='user', content='synthetic'))
        msg = dict(id=f'm{i}', role='assistant', model=f'synthetic-{i % 4}',
                   content=[dict(type='text', text='ok')], stop_reason='end_turn',
                   usage=dict(input_tokens=1000 + i, output_tokens=30))
        answer = dict(type='assistant', uuid=f'a{i}', timestamp=t + 1, message=msg)
        (directory / f'{i}.jsonl').write_text(json.dumps(user) + '\n' + json.dumps(answer) + '\n')


def read(conn, path):
    conn.request('GET', path)
    r = conn.getresponse()
    body = r.read()
    assert r.status == 200, r.status
    return body


def exercise(binary, home, out, expected, stress):
    env = dict(os.environ, HOME=str(home), UNIFLO_HOME=str(home), UNIFLO_DATA_DIR=str(out / 'data'),
               UNIFLO_CACHE_DIR=str(out / 'cache'), UNIFLO_CONFIG_DIR=str(out / 'config'))
    for k in ('UNIFLO_TOKEN', 'CLAUDE_CONFIG_DIR', 'CODEX_HOME'):
        env.pop(k, None)
    args = [binary, 'daemon', '--foreground', '--bind', f'127.0.0.1:{PORT}', '--no-cache',
            '--no-fts', '--no-update-check', '--no-price-sync', '--read-only']
    with subprocess.Popen(args, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as proc:
        conn = http.client.HTTPConnection('127.0.0.1', PORT, timeout=30)
        try:
            deadline = time.monotonic() + 120
            while time.monotonic() < deadline:
                assert proc.poll() is None, 'test daemon exited'
                try:
                    stats = json.loads(read(conn, '/v1/stats'))
                    if stats['usage']['ready'] and stats['sessions'] == COUNT:
                        break
                except (OSError, http.client.HTTPException):
                    conn.close()
                time.sleep(.1)
            else:
                raise TimeoutError('fixture did not load')
            for dim in ('session', 'model'):
                path = f'/v1/usage?group_by={dim}&q=since:365d&since={SINCE}&limit=10'
                samples = []
                for i in range(104):
                    start = time.perf_counter_ns()
                    data = read(conn, path)
                    elapsed = (time.perf_counter_ns() - start) / 1e6
                    if i >= 3:
                        samples.append(elapsed)
                    assert data == expected.setdefault(path, data), (dim, i, 'response changed')
                totals = json.loads(data)['totals']
                assert totals['sessions'] == totals['steps'] == totals['prompts'] == COUNT, totals
                samples.sort()
                print(json.dumps(dict(version=out.name, group=dim, n=len(samples), sessions=COUNT,
                                      ms=[samples[j] for j in (50, 90, 99)], sha256=hashlib.sha256(data).hexdigest())), flush=True)
            if stress:
                def batch(i):
                    c = http.client.HTTPConnection('127.0.0.1', PORT, timeout=30)
                    try:
                        for n in range(32):
                            path = list(expected)[(i + n) % 2]
                            if n % 8 == 0:
                                c.close()
                            assert read(c, path) == expected[path]
                    finally:
                        c.close()
                with concurrent.futures.ThreadPoolExecutor(max_workers=32) as pool:
                    list(pool.map(batch, range(32)))
                print(json.dumps(dict(concurrency=32, requests=1024, matched=True)), flush=True)
        finally:
            conn.close()
            proc.terminate()
            proc.wait(timeout=15)


if __name__ == '__main__':
    before, after = sys.argv[1:]
    with tempfile.TemporaryDirectory(prefix='uniflo-compare-') as temp:
        root = Path(temp)
        fixture(root / 'input')
        expected = {}
        exercise(before, root / 'input', root / 'before', expected, False)
        exercise(after, root / 'input', root / 'after', expected, True)
