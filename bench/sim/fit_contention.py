#!/usr/bin/env python3
"""Which contention model explains recorded build times?

Leave one run out within each set: a build's solo time on a host is fitted
from the set's other runs, then its time in the held-out run is predicted
from the load beside it in that run's trace, as
solo * max(1, load / physical cores). Load is counted four ways:

  none    no contention
  count   runs overlapping it
  charge  their cpu charges (what `place::crowding` uses)
  par     their measured parallelism, cpu_s / wall on home (1.0 unknown)

Prints the error as a ratio (median, p80, p90 of max(pred/real, real/pred)).

    cd bench/results && ../sim/fit_contention.py '2026-12-1*-wide-*' 2026-12-11-mixed-1
"""
import json, glob, math, statistics as st, sys, collections
PC = {'daemon': 4, 'callisto': 4, 'saturn': 8}
def host(e): return next(k for k in PC if k in e)
def jobs(d): return d['jobs'] if isinstance(d, dict) else d  # a v2 record, or v1's bare array
def runs_of(s): return {f.split('/')[-1].split('-')[0]: jobs(json.load(open(f))) for f in sorted(glob.glob(f'{s}/*-triskaidekaphile-pool.json'))}
def overlap(a0, a1, b0, b1): return max(0.0, min(a1, b1) - max(a0, b0))
def par_table(runs):
    # cores a build keeps busy, measured where cgroups exist (home)
    xs = collections.defaultdict(list)
    for r in runs.values():
        for j in r:
            w = j['end_s'] - j['start_s'] - j['stage_s']
            if j['cpu_s'] and w > 1 and not j['cancelled']: xs[j['pname']].append(j['cpu_s'] / w)
    return {k: st.median(v) for k, v in xs.items()}
def loads(run, par):
    out = []
    for j in run:
        if not j['ok'] or j['cancelled'] or j['class'] != 'build': continue
        s0, s1 = j['start_s'] + j['stage_s'], j['end_s']
        w = s1 - s0
        if w < 2: continue
        h = host(j['executor'])
        L = {'none': 0.0, 'count': 0.0, 'charge': 0.0, 'par': 0.0}
        for k in run:
            if host(k['executor']) != h: continue
            o = overlap(s0, s1, k['start_s'] + k['stage_s'], k['end_s']) / w
            L['count'] += o
            L['charge'] += o * k['charge_cpu_milli'] / 1000
            L['par'] += o * par.get(k['pname'], 1.0)
        out.append((j['pname'], h, w, {m: max(1.0, v / PC[h]) for m, v in L.items()}))
    return out
def evaluate(sets):
    err = collections.defaultdict(list)
    for s in sets:
        runs = runs_of(s)
        if len(runs) < 3: continue
        par = par_table(runs)
        L = {r: loads(run, par) for r, run in runs.items()}
        for held in L:
            for m in ['none', 'count', 'charge', 'par']:
                solo = collections.defaultdict(list)
                for r, xs in L.items():
                    if r == held: continue
                    for p, h, w, f in xs: solo[(p, h)].append(w / f[m])
                for p, h, w, f in L[held]:
                    if (p, h) in solo:
                        err[m].append(abs(math.log(st.median(solo[(p, h)]) * f[m] / w)))
    for m, e in err.items():
        e.sort()
        q = lambda x: math.exp(e[int(x * (len(e) - 1))])
        print(f'  {m:7s} n={len(e):4d} median x{q(.5):.2f}  p80 x{q(.8):.2f}  p90 x{q(.9):.2f}')
for group in sys.argv[1:]:
    sets = sorted(glob.glob(group))
    print(group, len(sets), 'sets')
    evaluate(sets)
