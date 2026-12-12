#!/usr/bin/env python3
"""Read the DAG out of a version 2 run record, and check the record holds
together: every job names a plan node by its name, and every event names
nodes and executors that exist.

    bench/sim/check_record.py RECORD [EXPR]

Prints the builds and fetches with the ones each waits for, through
substitutes and prefetches, as `dag_from_expr.py` does. With EXPR (a pinned
bench expression such as bench/wide.nix), that DAG is rebuilt from the
expression too, and the two must be the same.
"""
import functools, json, os, sys

RUNS = ("build", "fetch")


def record_dag(rec):
    nodes = rec["plan"]["nodes"]
    assert all(n["id"] == i for i, n in enumerate(nodes)), "node ids are their positions"

    @functools.lru_cache(None)
    def nearest(i):
        out = frozenset()
        for d in nodes[i]["deps"]:
            out |= {d} if nodes[d]["class"] in RUNS else nearest(d)
        return out

    runs = [n for n in nodes if n["class"] in RUNS]
    names = [n["name"] for n in runs]
    if len(set(names)) != len(names):
        sys.exit("names are not unique: match on something else")
    return {n["name"]: sorted(nodes[d]["name"] for d in nearest(n["id"])) for n in runs}


def check(rec):
    """What does not hold together, as messages."""
    bad = []
    nodes, execs = rec["plan"]["nodes"], rec["executors"]
    for j in rec["jobs"]:
        if not 0 <= j["node"] < len(nodes) or nodes[j["node"]]["name"] != j["name"]:
            bad.append(f"job {j['name']} names node {j['node']}")
        if not 0 <= j["on"] < len(execs) or execs[j["on"]]["name"] != j["executor"]:
            bad.append(f"job {j['name']} names executor {j['on']}")
    for e in rec["events"]:
        if "node" in e and not 0 <= e["node"] < len(nodes):
            bad.append(f"{e['kind']} at {e['t']} names node {e['node']}")
        for k in ("on", "winner"):
            if k in e and not 0 <= e[k] < len(execs):
                bad.append(f"{e['kind']} at {e['t']} names executor {e[k]}")
    tickets = {e["ticket"] for e in rec["events"] if e["kind"] == "start"}
    for j in rec["jobs"]:
        if j["ticket"] not in tickets:
            bad.append(f"job {j['name']} ticket {j['ticket']} has no start")
    return bad


def main(path, expr=None):
    rec = json.load(open(path))
    if not isinstance(rec, dict) or rec.get("version") != 2:
        sys.exit(f"{path}: not a version 2 record")
    edges = record_dag(rec)
    kinds = {}
    for e in rec["events"]:
        kinds[e["kind"]] = kinds.get(e["kind"], 0) + 1
    out = {
        "nodes": len(edges),
        "events": dict(sorted(kinds.items())),
        "growths": [(e["t"], e["first"], e["nodes"]) for e in rec["events"] if e["kind"] == "growth"],
        "edges": {n: e for n, e in sorted(edges.items()) if e},
    }
    bad = check(rec)
    if expr:
        sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
        import dag_from_expr
        theirs, _ = dag_from_expr.dag(expr)
        out["same_as_expr"] = theirs == edges
        if theirs != edges:
            out["only_in_record"] = {n: e for n, e in edges.items() if theirs.get(n) != e}
            out["only_in_expr"] = {n: e for n, e in theirs.items() if edges.get(n) != e}
            bad.append("the record's DAG is not the expression's")
    print(json.dumps(out, indent=1))
    for b in bad:
        print(b, file=sys.stderr)
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main(*sys.argv[1:3])
