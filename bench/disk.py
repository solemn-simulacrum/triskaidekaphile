#!/usr/bin/env python3
"""Each run's disk numbers on luna's root SSD, from Prometheus.

usage: bench/disk.py RESULTS_DIR [PROMETHEUS_URL]

A run's window is its log's mtime minus its wall time (times.tsv). Columns:
IO full and some stall as a share of the run, GB written to sda, mean ms per
write and per flush. update-8 found the real deploy bound by this disk.
"""
import datetime
import json
import os
import sys
import urllib.parse
import urllib.request

out = sys.argv[1]
prom = sys.argv[2] if len(sys.argv) > 2 else "http://127.0.0.1:9090"
DISK = 'instance="luna",device="sda"'


def at(expr, t):
    u = f"{prom}/api/v1/query?" + urllib.parse.urlencode({"query": expr, "time": t})
    r = json.load(urllib.request.urlopen(u))["data"]["result"]
    return float(r[0]["value"][1]) if r else 0.0


rows = []
for line in open(os.path.join(out, "times.tsv")).read().splitlines()[1:]:
    tag, variant, wall, status = line.split("\t")
    log = os.path.join(out, f"{tag}-{variant}.log")
    end = os.path.getmtime(log)
    rows.append((end - float(wall), end, tag, variant, float(wall), status))

print(f"{'run':24} {'wall':>6} {'full':>5} {'some':>5} {'GB':>5} {'w ms':>6} {'fl ms':>6}  start")
for start, end, tag, variant, wall, status in sorted(rows):
    d = lambda m: at(m, end) - at(m, start)
    full = d('node_pressure_io_stalled_seconds_total{instance="luna"}')
    some = d('node_pressure_io_waiting_seconds_total{instance="luna"}')
    gb = d(f"node_disk_written_bytes_total{{{DISK}}}") / 1e9
    w = d(f"node_disk_write_time_seconds_total{{{DISK}}}") / max(d(f"node_disk_writes_completed_total{{{DISK}}}"), 1)
    fl = d(f"node_disk_flush_requests_time_seconds_total{{{DISK}}}") / max(d(f"node_disk_flush_requests_total{{{DISK}}}"), 1)
    when = datetime.datetime.fromtimestamp(start).strftime("%H:%M")
    print(f"{tag + ' ' + variant:24} {wall:6.0f} {full / wall:5.0%} {some / wall:5.0%} {gb:5.1f} {w * 1000:6.1f} {fl * 1000:6.1f}  {when} {status}")
