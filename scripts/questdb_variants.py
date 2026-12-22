#!/usr/bin/env python3
"""Add the QuestDB variants to a benchmark-external run directory.

    scripts/questdb_variants.py <run-directory>

For each workload in <run-directory>/workloads/, writes
plans/<variant>/<workload>.plan.json, a file naming the variant that engine
`questdb` builds its SQL from (`{"questdb_variant": "native"}`), or
<workload>.no-plan.json when the variant's SQL would be the same as
questdb.native's, so identical SQL is not run twice:

  questdb.native               every query at query time, exact
  questdb.materialized-views   a materialized view per query, quantiles at query time;
                               no plan when every query is a quantile
  questdb.approximate          approx_percentile for quantiles; no plan without a quantile

Example: scripts/questdb_variants.py /data/run-1
"""
import json
import pathlib
import re
import sys

VARIANTS = {
    # name: (questdb_variant, substitutions_allowed)
    "questdb.native": ("native", False),
    "questdb.materialized-views": ("materialized-views", True),
    "questdb.approximate": ("approximate", True),
}

QUANTILE = re.compile(r"\bquantile_over_time\s*\(")


def promql_texts(workload):
    """The PromQL text of each query, e.g. ["quantile_over_time(0.99, latency[1m])"]."""
    texts = []
    for query in workload["queries"]:
        promql = [t["text"] for t in query["texts"] if t["language"] == "PromQl"]
        texts.append(promql[0] if promql else "")
    return texts


def no_plan_reason(variant, texts):
    """Why `variant` has no plan for a workload of `texts`, or None."""
    quantiles = [bool(QUANTILE.search(text)) for text in texts]
    if variant == "questdb.approximate" and not any(quantiles):
        return "no quantile query: its SQL equals questdb.native's"
    if variant == "questdb.materialized-views" and all(quantiles):
        return "only quantile queries, which read the raw table: its SQL equals questdb.native's"
    return None


def write_variants(run):
    run = pathlib.Path(run)
    workloads = sorted((run / "workloads").glob("*.json"))
    if not workloads:
        raise SystemExit(f"{run}/workloads holds no workload")
    for variant, (name, substitutions) in VARIANTS.items():
        directory = run / "plans" / variant
        if directory.exists():
            raise SystemExit(f"{directory} exists; runs are never overwritten")
    for variant, (name, substitutions) in VARIANTS.items():
        directory = run / "plans" / variant
        directory.mkdir(parents=True)
        (directory / "variant.json").write_text(
            json.dumps({"substitutions_allowed": substitutions}) + "\n")
        for path in workloads:
            texts = promql_texts(json.loads(path.read_text()))
            reason = no_plan_reason(variant, texts)
            if reason is None:
                (directory / f"{path.stem}.plan.json").write_text(
                    json.dumps({"questdb_variant": name}) + "\n")
                print(f"{path.stem} {variant}: plan")
            else:
                (directory / f"{path.stem}.no-plan.json").write_text(
                    json.dumps({"reason": reason}) + "\n")
                print(f"{path.stem} {variant}: no plan ({reason})")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    write_variants(sys.argv[1])
