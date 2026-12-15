"""Diagnostic only. One persistent stdio session, held origin and repeated drains."""
import argparse
import json
from pathlib import Path
import shutil
import time

from journey import Client, isolated, origin, digest, complete


def measure(binary, count, rounds=5, reads=100):
    import psutil

    with isolated() as home, origin() as (base, requests, pending, release):
        c = Client(binary, home, "mcp", count)
        snapshots, outcomes = [], []
        completed = 0
        try:
            c.start()
            proc = psutil.Process(c.server.pid)

            def snapshot(label, outstanding=0):
                snapshots.append(dict(phase=label, completed=completed, requests=len(requests),
                                      outstanding=outstanding, children=len(proc.children(recursive=True)),
                                      fds=proc.num_fds(), rss=proc.memory_info().rss))

            def read():
                nonlocal completed
                doc = c.fetch("fetch", base + "/pass")
                complete(doc)
                completed += 1

            read()
            snapshot("warm")
            for i in range(rounds):
                for _ in range(reads):
                    read()
                release.clear()
                pending.clear()
                job = c.send("tools/call", dict(name="pleb_fetch",
                             arguments=dict(url=base + "/slow", no_cache=True)))
                if not pending.wait(10):
                    raise RuntimeError("origin did not receive held call")
                c.send("notifications/cancelled", dict(requestId=job), notification=True)
                ping = c.send("ping")
                replies = []
                deadline = time.monotonic() + .5
                try:
                    while time.monotonic() < deadline:
                        replies.append(c.receive("held", deadline - time.monotonic()))
                except TimeoutError:
                    pass
                early = [m["id"] for m in replies]
                snapshot("held", len({job, ping} - set(early)))
                release.set()
                # A second ping marks the end of this cycle. A cancelled request
                # need not send any response, so do not wait on its ID alone.
                barrier = c.send("ping")
                while not any(m.get("id") == barrier for m in replies):
                    replies.append(c.receive("drain"))
                ids = [m.get("id") for m in replies]
                if len(ids) != len(set(ids)) or not set(ids) <= {job, ping, barrier}:
                    raise RuntimeError("mismatched or duplicate response")
                task = next((m for m in replies if m.get("id") == job), {})
                outcomes.append(dict(ping_while_held=ping in early,
                                     delivered_after_cancel="Slow task completed." in json.dumps(task),
                                     ping_returned=ping in ids, task_returned=job in ids))
                time.sleep(.05)
                snapshot("drain", len({job, ping, barrier} - set(ids)))
        finally:
            release.set()
            c.close()
        return dict(binary=digest(Path(binary).read_bytes()), samples=snapshots,
                    cancellations=outcomes, exit_code=c.server.returncode,
                    reply_bytes=sum(x["bytes"] for x in c.calls),
                    tokens=sum(x["tokens"] for x in c.calls), results=len(c.calls))


if __name__ == "__main__":
    from client import token_counter
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", default="pleb")
    args = parser.parse_args()
    print(json.dumps(measure(shutil.which(args.pleb_bin), token_counter()), indent=2))
