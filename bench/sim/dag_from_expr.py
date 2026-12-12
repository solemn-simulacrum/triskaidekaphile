#!/usr/bin/env python3
"""Rebuild a recorded bench run's DAG from its pinned expression.

Run records (`--trace`, `runs/*.json`) name each job but carry no edges.
The bench expressions are pinned, and the salt changes hashes, not shape,
so instantiating with two salts and keeping what differs gives the salted
derivations, and their input edges (through derivations already valid)
give the plan's edges. Names are matched to the trace's.

    bench/sim/dag_from_expr.py bench/wide.nix bench/results/2026-12-10-wide-full2/r1-triskaidekaphile-pool.json
"""
import functools, json, subprocess, sys


def closure(expr, salt):
    drv = subprocess.run(["nix-instantiate", expr, "--argstr", "salt", salt],
                         capture_output=True, text=True, check=True).stdout.strip()
    out = json.loads(subprocess.run(["nix", "derivation", "show", "-r", drv],
                                    capture_output=True, text=True, check=True).stdout)
    return out.get("derivations", out)


def main(expr, trace_path):
    a, b = closure(expr, "dag-from-expr-a"), closure(expr, "dag-from-expr-b")
    salted = set(a) - set(b)

    def inputs(k):
        v = a[k]
        return (v["inputs"]["drvs"] if "inputs" in v else v["inputDrvs"]).keys()

    @functools.lru_cache(None)
    def nearest(k):
        # the salted derivations k waits for, through unsalted (valid) ones
        out = frozenset()
        for i in (i.split("/")[-1] for i in inputs(k)):
            out |= {i} if i in salted else (nearest(i) if i in a else frozenset())
        return out

    name = {k: a[k]["name"] for k in salted}
    if len(set(name.values())) != len(name):
        sys.exit("names are not unique: match on something else")
    edges = {name[k]: sorted(name[d] for d in nearest(k)) for k in salted}
    ran = {j["name"] for j in json.load(open(trace_path)) if j["class"] in ("build", "fetch")}
    print(json.dumps({
        "nodes": len(edges),
        "in_trace_not_in_dag": sorted(ran - set(edges)),
        "in_dag_not_in_trace": sorted(set(edges) - ran),
        "edges": {n: e for n, e in sorted(edges.items()) if e},
    }, indent=1))


if __name__ == "__main__":
    main(*sys.argv[1:3])
