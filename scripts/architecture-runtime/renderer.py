"""Process topology control. No browser, CEF memory model or network access."""
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
import json
import multiprocessing as mp
import resource
import sys
from threading import Barrier, Event
from time import perf_counter_ns, sleep


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


def elapsed(start):
    return (perf_counter_ns() - start) // 1_000


def rss_kib():
    return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss // (1024 if sys.platform == "darwin" else 1)


def receive(channel):
    check(channel.poll(6), "renderer fixture did not respond")
    return channel.recv()


def renderer(channel, slots):
    # One synthetic page per slot. Actual CEF subprocesses, JIT, rendering
    # costs and browser context isolation are deliberately not modelled.
    def render(gate, started, slot, sequence):
        started.wait(timeout=5)
        check(gate.wait(timeout=5), "missing release")
        sleep(0.004)
        return slot, sequence, bytes([slot + sequence]) * 8192

    with ThreadPoolExecutor(max_workers=len(slots)) as pool:
        channel.send("ready")
        while True:
            sequence = receive(channel)
            if sequence is None:
                return
            gate = Event()
            started = Barrier(len(slots) + 1)
            futures = [pool.submit(render, gate, started, slot, sequence) for slot in slots]
            started.wait(timeout=5)
            channel.send("active")
            try:
                check(receive(channel) == "release", "invalid release")
            finally:
                gate.set()
            channel.send(([f.result() for f in futures], rss_kib()))


def start_worker(ctx, slots):
    parent, child = ctx.Pipe()
    proc = ctx.Process(target=renderer, args=(child, slots))
    proc.start()
    child.close()
    return proc, parent


def stop(worker):
    proc, channel = worker
    try:
        if proc.is_alive():
            channel.send(None)
        proc.join(3)
    finally:
        if proc.is_alive():
            proc.kill()
            proc.join(3)
        channel.close()
    check(not proc.is_alive(), "worker survived shutdown")


def trial(mode, count, rounds):
    check(mode in {"per_slot", "shared"} and count in {2, 4} and 1 <= rounds <= 48, "invalid arm")
    ctx = mp.get_context("spawn")
    groups = [[i] for i in range(count)] if mode == "per_slot" else [list(range(count))]
    workers = []
    digest = sha256()

    def run(sequence, fault=False):
        for _, channel in workers:
            channel.send(sequence)
        for _, channel in workers:
            check(receive(channel) == "active", "worker did not arm")
        if fault:
            # The first worker is known to be holding its requests. This is
            # our own disposable test child, never a user's renderer.
            proc = workers[0][0]
            proc.kill()
            proc.join(3)
            check(proc.exitcode is not None and proc.exitcode < 0, "fault not delivered")
        live = workers[1:] if fault else workers
        for _, channel in live:
            channel.send("release")
        total_rss = 0
        completed = set()
        for _, channel in live:
            replies, peak = receive(channel)
            total_rss += peak
            for slot, seq, data in replies:
                check(slot not in completed and seq == sequence, "duplicate or stale reply")
                check(data == bytes([slot + seq]) * 8192, "wrong page bytes")
                completed.add(slot)
                if not fault:
                    digest.update(data)
        expected = set(range(count)) - (set(groups[0]) if fault else set())
        check(completed == expected, "wrong set of completed slots")
        return total_rss, count - len(completed)

    try:
        start = perf_counter_ns()
        for group in groups:
            workers.append(start_worker(ctx, group))
        for _, channel in workers:
            check(receive(channel) == "ready", "renderer startup failed")
        run(0)
        cold_us = elapsed(start)
        start = perf_counter_ns()
        peak = max(run(sequence)[0] for sequence in range(1, rounds + 1))
        elapsed_us = elapsed(start)
        _, lost = run(rounds + 1, fault=True)
        start = perf_counter_ns()
        stop(workers[0])
        workers[0] = start_worker(ctx, groups[0])
        check(receive(workers[0][1]) == "ready", "restart failed")
        run(rounds + 2)
        recovery_us = elapsed(start)
    finally:
        for worker in workers:
            stop(worker)
    check(not mp.active_children(), "renderer fixture leaked a worker")
    return {
        "slots": count, "workers": len(groups), "jobs": rounds * count,
        "elapsed_us": elapsed_us, "cold_us": cold_us, "recovery_us": recovery_us,
        "worker_peak_sum_kib": peak, "lost_inflight": lost,
        "surviving_siblings": count - lost, "live_after_shutdown": 0,
        "output_sha256": digest.hexdigest(), "runtime": sys.version.split()[0],
    }


if __name__ == "__main__":
    print(json.dumps(trial(sys.argv[1], int(sys.argv[2]), int(sys.argv[3]))))
