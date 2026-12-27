"""Isolated paired trials. Invoke through the ignored Cargo test in docs/75."""
from hashlib import sha256
from itertools import permutations
import json
import os
from pathlib import Path
import platform
import shutil
import signal
from statistics import median
import subprocess
import sys

HERE = Path(__file__).resolve().parent


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


def process(args, arm):
    env = dict(os.environ, RUNTIME_STUDY_ARM=json.dumps(arm))
    with subprocess.Popen(args, env=env, stdout=subprocess.PIPE, text=True,
                          start_new_session=True) as child:
        try:
            output = child.communicate(timeout=45)[0]
        except BaseException:
            if child.poll() is None:
                os.killpg(child.pid, signal.SIGKILL)
            child.wait()
            raise
    check(child.returncode == 0, f"failed arm {arm!r}: {output[-1000:]}")
    return output


def execute(binary, mode, pattern, width, count):
    arm = mode, pattern, width, count
    if pattern == "tls":
        return json.loads(process(["node", HERE / "network.mjs", mode, str(width), str(count)], arm))
    if pattern == "slots":
        return json.loads(process([sys.executable, "-I", HERE / "renderer.py", mode, str(width), str(count)], arm))
    output = process([binary, "--ignored", "--exact", "runtime_study_arm", "--nocapture"], arm)
    rows = [line.partition("W5_RESULT=")[2] for line in output.splitlines() if "W5_RESULT=" in line]
    check(len(rows) == 1, f"expected one observation for {arm!r}")
    return json.loads(rows[0])


def plan(large):
    for pattern in ("tight", "all"):
        yield pattern, 4, 64 if large else 12, ["full", "cutoff"]
    for width in (4, 16):
        for pattern in ("grouped", "alternating"):
            yield pattern, width, width * (8 if large else 3), ["batch", "ready"]
    for size in (1, 32 if large else 8):
        yield "raw", 1, size, ["buffered", "stream"]
    for width in (1, 2):
        yield "tls", width, 128 if large else 16, ["fresh", "pooled", "h2"]
    for slots in (2, 4):
        yield "slots", slots, 16 if large else 4, ["per_slot", "shared"]


def collect(binary):
    count = int(os.environ.get("RUNTIME_STUDY_TRIALS", 6))
    check(1 <= count <= 24, "use 1..24 trials")
    large = os.environ.get("RUNTIME_STUDY_LARGE") == "1"
    source = sha256()
    for path in sorted([*HERE.glob("*.rs"), *HERE.glob("*.py"), *HERE.glob("*.mjs"),
                        Path("tests/runtime_study.rs"), Path("Cargo.lock")]):
        source.update(path.read_bytes())
    observations = {
        "version": 1, "trials": count, "large": large, "study_sha256":source.hexdigest(),
        "host": [platform.system(), platform.release(), platform.machine()],
        "controls": {}, "pairs": [], "unavailable": ["native_cef", "pinned_rust_http2"],
    }
    for control in ["production_crawl","production_daemon","renderer_lifecycle","rust_public_only","frame_faults"]:
        observations["controls"][control] = execute(binary,control,"control",0,0)
    for pattern, width, size, modes in plan(large):
        if pattern == "tls" and not (shutil.which("node") and shutil.which("openssl")):
            observations["unavailable"].append(f"tls/{width}")
            continue
        observations["pairs"].append({
            "pattern":pattern, "width":width, "size":size, "modes":modes, "rounds":[],
        })
    for trial in range(count):
        for pair in observations["pairs"]:
            orders = list(permutations(pair["modes"]))
            order = orders[trial % len(orders)]
            measured = {
                mode:execute(binary,mode,pair["pattern"],pair["width"],pair["size"])
                for mode in order
            }
            check(len({m["output_sha256"] for m in measured.values()}) == 1,
                  f"mismatched outputs {pair['pattern']}/{trial}")
            pair["rounds"].append(measured)
        print(f"paired trial {trial+1}/{count} passed",flush=True)
    if path := os.environ.get("RUNTIME_STUDY_OUTPUT"):
        with Path(path).open("x",encoding="utf8") as output:
            json.dump(observations, output, separators=(",",":"))
            output.write("\n")
    return observations


def summary(report):
    print("Controls",report["controls"],"Unavailable",report["unavailable"])
    for pair in report["pairs"]:
        p, w, size, modes = (pair[k] for k in ["pattern","width","size","modes"])
        rows = pair["rounds"]
        check(len(rows) == report["trials"], "missing pairs")
        for i,mode in enumerate(modes):
            values = [r[mode] for r in rows]
            def samples(key):
                return [v[key] for v in values if v.get(key) is not None]
            def describe(seq):
                return (median(seq),min(seq),max(seq)) if seq else None
            relevant = ["elapsed_us","rss_kib","requests","peak_waiting","first_fast_us",
                        "cold_us","worker_peak_sum_kib","recovery_us","lost_inflight"]
            measures = {k:describe(samples(k)) for k in relevant if samples(k)}
            if i:
                delta = [r[mode]["elapsed_us"] - r[modes[i-1]]["elapsed_us"] for r in rows]
                measures["delta_vs_prior_us"] = describe(delta)
                measures["lower_latency_pairs"] = sum(d<0 for d in delta)
            print(f"{p}/{w}/{size}/{mode}",measures)


if __name__ == "__main__":
    if sys.argv[1] == "report":
        summary(json.loads(Path(sys.argv[2]).read_text()))
    else:
        summary(collect(sys.argv[1]))
