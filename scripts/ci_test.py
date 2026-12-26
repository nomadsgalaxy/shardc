#!/usr/bin/env python3
"""Runs the whole test suite and fails only on tests that aren't in .github/known-failures.txt.

Usage: scripts/ci_test.py [--jobs N] [extra cargo arguments]

Each line of the list is `<test target> <test name>`. A test that fails is run once more on its own,
because many of these tests start a small cluster and depend on timing. Logs go to target/ci-test.
"""
import concurrent.futures
import json
import os
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
LOGS = ROOT / "target" / "ci-test"
TIMEOUT_SECS = 45 * 60


def build(extra):
    """Compiles every test target and returns [(target name, executable)]."""
    cmd = ["cargo", "test", "--locked", "--no-run", "--message-format=json-render-diagnostics", *extra]
    out = subprocess.run(cmd, cwd=ROOT, stdout=subprocess.PIPE, text=True)
    if out.returncode:
        sys.exit("the tests don't compile")
    found = []
    for line in out.stdout.splitlines():
        msg = json.loads(line)
        if msg.get("reason") == "compiler-artifact" and msg["profile"]["test"] and msg.get("executable"):
            kind = msg["target"]["kind"][0]
            found.append((msg["target"]["name"] if kind == "test" else kind, msg["executable"]))
    return found


def log_path(name):
    # GitHub refuses artifacts with these characters in a file name.
    return LOGS / f"{name.replace('::', '.').replace('*', 'all')}.log"


def run(target, exe, args, log_name):
    """Runs one test executable and returns its failed tests, or ["*"] if it died or hung."""
    env = dict(os.environ, CARGO_MANIFEST_DIR=str(ROOT))
    # These settings are for building the tests. The tests run cargo themselves and expect its defaults.
    for name in ("CARGO_PROFILE_DEV_DEBUG", "CARGO_INCREMENTAL"):
        env.pop(name, None)
    log = log_path(log_name)
    with open(log, "wb") as fh:
        try:
            code = subprocess.run([exe, *args], cwd=ROOT, env=env, stdin=subprocess.DEVNULL,
                                  stdout=fh, stderr=subprocess.STDOUT, timeout=TIMEOUT_SECS).returncode
        except subprocess.TimeoutExpired:
            code = -1
    text = log.read_text(errors="replace")
    # The final "failures:" block lists names only, and test output can't split its lines.
    blocks = re.findall(r"^failures:\n((?:    \S+\n)+)\ntest result:", text, re.M)
    failed = blocks[-1].split() if blocks else []
    return failed if failed or code == 0 else ["*"]


def main():
    args = sys.argv[1:]
    jobs = 1
    if args[:1] == ["--jobs"]:
        jobs, args = int(args[1]), args[2:]
    known = {
        tuple(line.split())
        for line in (ROOT / ".github" / "known-failures.txt").read_text().splitlines()
        if line.strip() and not line.startswith("#")
    }
    LOGS.mkdir(parents=True, exist_ok=True)
    targets = build(args)
    if not targets:
        sys.exit("found no tests")
    failed, fixed = [], []
    with concurrent.futures.ThreadPoolExecutor(jobs) as pool:
        first = pool.map(lambda t: (t, run(t[0], t[1], [], t[0])), targets)
        for (target, exe), names in first:
            print(f"{target}: {f'{len(names)} failed' if names else 'ok'}", flush=True)
            failed += [(target, name, exe) for name in names]
    new = []
    for target, name, exe in failed:
        if (target, name) in known:
            continue
        again = run(target, exe, [] if name == "*" else ["--exact", name], f"{target}.{name}.retry")
        (new if again else fixed).append((target, name))
    print(f"\n{len(targets)} test programs, {len(failed)} failed tests, {len(failed) - len(new) - len(fixed)} of them known")
    for target, name in fixed:
        print(f"passed on the second try: {target} {name}")
    for target, name in sorted(known - {(t, n) for t, n, _ in failed}):
        print(f"known failure that passed: {target} {name}")
    for target, name in new:
        print(f"NEW FAILURE: {target} {name}")
        print("\n".join(log_path(f"{target}.{name}.retry").read_text(errors="replace").splitlines()[-40:]))
    sys.exit(bool(new))


if __name__ == "__main__":
    main()
