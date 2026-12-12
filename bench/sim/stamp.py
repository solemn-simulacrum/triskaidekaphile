#!/usr/bin/env python3
"""Timestamp Nix's `--log-format internal-json` stream for the simulator.

Nix's internal-json events carry no time, and the simulator's Nix baseline
(docs/research/simulator.md, step 0) needs each build's start, stop and
machine. Reads stderr of `nix build --log-format internal-json` on stdin,
writes every event with `t` (unix seconds) to EVENTS as JSON lines, and the
human-readable messages to LOG, so the run's log stays readable.

usage: nix build --log-format internal-json ... 2>&1 >/dev/null | stamp.py EVENTS LOG
"""

import json
import re
import sys
import time

ANSI = re.compile(r"\x1b\[[0-9;]*m")


def main(events_path: str, log_path: str) -> None:
    with open(events_path, "w") as events, open(log_path, "w") as log:
        for line in sys.stdin:
            t = time.time()
            if not line.startswith("@nix "):
                log.write(line)
                continue
            try:
                ev = json.loads(line[5:])
            except json.JSONDecodeError:
                log.write(line)
                continue
            ev["t"] = t
            events.write(json.dumps(ev, separators=(",", ":")) + "\n")
            if ev.get("action") == "msg" and ev.get("level", 0) <= 3:
                log.write(ANSI.sub("", ev.get("msg", "")) + "\n")
            elif ev.get("action") == "start" and ev.get("type") == 105:
                log.write(ANSI.sub("", ev.get("text", "")) + "\n")
            log.flush()


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
