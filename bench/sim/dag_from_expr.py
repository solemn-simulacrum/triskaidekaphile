#!/usr/bin/env python3
"""Rebuild a recorded bench run's DAG from its pinned expression.

Version 1 run records (`--trace`, `runs/*.json`) name each job but carry no
edges. The bench expressions are pinned, and the salt changes hashes, not
shape, so instantiating with two salts and keeping what differs gives the
salted derivations, and their input edges (through derivations already
valid) give the plan's edges. Names are matched to the trace's.

    bench/sim/dag_from_expr.py bench/wide.nix bench/results/2026-12-10-wide-full2/r1-triskaidekaphile-pool.json

A version 2 record carries its plan: `check_record.py` reads the DAG from
it and compares it with this one.
"""
import functools, json, subprocess, sys


def closure(expr, salt):
    drv = subprocess.run(["nix-instantiate", expr, "--argstr", "salt", salt],
                         capture_output=True, text=True, check=True).stdout.strip()
    out = json.loads(subprocess.run(["nix", "derivation", "show", "-r", drv],
                                    capture_output=True, text=True, check=True).stdout)
    return out.get("derivations", out)


def dag(expr):
    """{name: sorted names of the salted derivations it waits for}, and
    {name: what the scheduler reads of each besides its edges}"""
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

    def view(env, truthy):
        features = env.get("requiredSystemFeatures") or []
        return {
            "prefer_local": truthy(env.get("preferLocalBuild")),
            "parallel": truthy(env.get("enableParallelBuilding")),
            "features": sorted(features.split() if isinstance(features, str) else features),
        }

    def attrs(k):
        # What triskaidekaphile reads: the derivation's environment, where a
        # structured-attrs derivation keeps only `__json` (src/store/drv.rs
        # does not look inside it). Nix's own view is kept beside it.
        tk = view(a[k].get("env", {}), lambda v: v == "1")
        structured = a[k].get("structuredAttrs")
        if structured is not None:
            tk["nix"] = view(structured, lambda v: v not in (None, False, "", "0", 0))
        return tk

    return ({name[k]: sorted(name[d] for d in nearest(k)) for k in salted},
            {name[k]: attrs(k) for k in salted})


def jobs(record):
    # a v2 record keeps its jobs under "jobs"; v1 was the bare array
    return record["jobs"] if isinstance(record, dict) else record


def main(expr, trace_path):
    edges, attrs = dag(expr)
    ran = {j["name"] for j in jobs(json.load(open(trace_path))) if j["class"] in ("build", "fetch")}
    print(json.dumps({
        "nodes": len(edges),
        "in_trace_not_in_dag": sorted(ran - set(edges)),
        "in_dag_not_in_trace": sorted(set(edges) - ran),
        "edges": {n: e for n, e in sorted(edges.items()) if e},
        # for the replay simulator's plans (`src/sim/case.rs`)
        "attrs": dict(sorted(attrs.items())),
    }, indent=1))


if __name__ == "__main__":
    main(*sys.argv[1:3])
