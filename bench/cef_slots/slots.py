"""Compare native Linux CEF browser-process owners in disposable namespaces."""

import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
from time import monotonic_ns, sleep

from bench.eval_contract import isolated_state_dir, pleb_env, sha256_file


def require(ok, detail):
    if not ok:
        raise RuntimeError(detail)


def millis(start):
    return round((monotonic_ns() - start) / 1e6, 3)


def live():
    # This /proc contains only the fixture and its children. Reap adopted
    # helpers after a browser process dies. Top-level owners use Popen.wait.
    result = {}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit() or entry.name == "1":
            continue
        try:
            info = dict(line.split(":", 1) for line in (entry / "status").read_text().splitlines())
            if info["State"].strip().startswith("Z"):
                if int(info["PPid"]) == 1:
                    os.waitpid(int(entry.name), os.WNOHANG)
                continue
            rss = info.get("VmRSS")  # Can vanish between exit and the zombie notification.
            result[int(entry.name)] = int(rss.split()[0]) if rss else None
        except (FileNotFoundError, ProcessLookupError):
            continue
    return result


def trial(binary, runtime, root, size, shared):
    width = size if shared else 1

    def launch(first, attempt):
        home = root / f"slot-{first}-{attempt}"
        home.mkdir(mode=0o700)
        env = dict(pleb_env(home), TMPDIR=str(home))
        return subprocess.Popen(
            [binary, runtime, home / "cache", str(first), str(width)],
            env=env, cwd=home, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        )

    def exercise(command, held=False):
        verified = 0
        for process in owners.values():
            process.stdin.write(command)
            process.stdin.flush()
        for first, process in owners.items():
            slots = set(range(first, first + width))
            stage = {slot: "active" if command == b"g" else "fresh" for slot in slots}
            for _ in range(width if held or command == b"g" else width * 2):
                line = process.stdout.readline()
                require(line, ("missing reply", first, command, process.poll()))
                kind, index, generation = line.split()
                index = int(index)
                require(index in slots and generation == (b"6" if command == b"g" else command),
                        ("owner or generation", first, line))
                if kind == b"begin" and stage[index] == "fresh":
                    stage[index] = "active"
                elif kind == b"done" and stage[index] == "active":
                    stage[index] = "done"
                    verified += 1
                else:
                    raise RuntimeError(("invalid receipt", index, kind, stage))
            require(set(stage.values()) == ({"active"} if held else {"done"}), stage)
        return verified

    start = monotonic_ns()
    owners = {i: launch(i, 0) for i in range(0, size, width)}
    verified = exercise(b"1")
    cold = millis(start)
    start = monotonic_ns()
    for sequence in (b"2", b"3", b"4", b"5"):
        verified += exercise(sequence)
    warm = millis(start)
    exercise(b"6", held=True)
    for _ in range(100):
        memory = live()
        sleep(0.003)
        if None not in memory.values() and memory.keys() == live().keys():
            break
    else:
        raise RuntimeError("unstable process population")
    require(len(memory) > len(owners), "no CEF children")
    browser_rss = sum(memory[p.pid] for p in owners.values())
    # Some kernels restrict smaps for sandboxed processes. Do not
    # substitute the sum of a subset for an observation of the whole tree.
    pss = 0
    for pid in memory:
        try:
            fields = Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines()
            pss += next(int(line.split()[1]) for line in fields if line.startswith("Pss:"))
        except (PermissionError, FileNotFoundError, ProcessLookupError):
            pss = None
            break
    require(sum(memory.values()) <= 4 * 1024**2, "trial exceeds the 4 GiB RSS budget")
    crashed = owners.pop(0)
    crashed.kill()
    require(crashed.wait(timeout=5) == -signal.SIGKILL, "unexpected crash outcome")
    survived = exercise(b"g")  # Release active pages on every surviving owner.
    require(survived == (0 if shared else size - 1), "survivors")
    start = monotonic_ns()
    owners[0] = launch(0, 1)
    verified += exercise(b"7")
    require(verified == 6 * size, "incomplete replies")
    recovery = millis(start)
    for process in owners.values():
        process.stdin.write(b"q")
        process.stdin.flush()
    for process in owners.values():
        require(process.wait(timeout=10) == 0 and not process.stdout.read(), "unclean shutdown")
    require(not crashed.stdout.read(), "unexpected reply from dead owner")
    for _ in range(100):
        if not live():
            break
        sleep(0.02)
    require(not live(), "live process after shutdown")
    return dict(slots=size, owners=len(owners), cold_ms=cold, warm_four_ms=warm,
                active_processes=len(memory), browser_rss_kib=browser_rss,
                process_tree_rss_kib=sum(memory.values()), process_tree_pss_kib=pss,
                survivors=survived,
                recovery_ms=recovery, verified_replies=verified + survived)


def timeout(*_):
    raise TimeoutError("native renderer trial exceeded 35 seconds")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("runtime", type=Path)
    parser.add_argument("--repeats", type=int, default=6, choices=range(1, 13))
    parser.add_argument("--trial", type=int, choices=(2, 4))
    parser.add_argument("--shared", action="store_true")
    args = parser.parse_args()
    binary, runtime = args.binary.resolve(strict=True), args.runtime.resolve(strict=True)
    if args.trial:
        signal.signal(signal.SIGALRM, timeout)
        signal.alarm(35)
        interfaces = Path("/proc/net/dev").read_text().splitlines()[2:]
        names = {line.split(":")[0].strip() for line in interfaces}
        require(os.getpid() == 1 and names == {"lo"}, "expected isolated namespaces")
        with isolated_state_dir() as root:
            print(json.dumps(trial(binary, runtime, root, args.trial, args.shared)))
        return
    artifacts = [binary, runtime / "libcef.so", runtime / "pleb-helper"]
    hashes = {p.name: sha256_file(p) for p in artifacts}
    rows = []
    for n in range(args.repeats):
        for slots in (2, 4):
            for shared in ((True, False) if n % 2 else (False, True)):
                cmd = [
                    "unshare", "--user", "--map-current-user", "--net", "--pid", "--fork",
                    "--mount-proc", "--", sys.executable, "-B", "-E", "-S", "-O", "-m",
                    "bench.cef_slots.slots", str(binary), str(runtime), "--trial", str(slots),
                ]
                if shared:
                    cmd.append("--shared")
                response = subprocess.check_output(cmd, timeout=45)
                row = json.loads(response)
                require(row["slots"] == slots and row["owners"] == (1 if shared else slots), row)
                rows.append(dict(pair=n + 1, **row))
    require(all(hashes[p.name] == sha256_file(p) for p in artifacts), "artifact changed")
    print(json.dumps(dict(sha256=hashes, results=rows), indent=2))


if __name__ == "__main__":
    main()
