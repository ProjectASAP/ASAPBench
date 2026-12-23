#!/usr/bin/env python3

import argparse
import json
import os
import subprocess
import sys
import time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "dataset_tools"))

import apply_rules
import bounds
import cases
import data_root
from apply_rules import USE_CASES, max_error_of

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
ANSWERS_ONLY = ["--runs", "1", "--warmup-runs", "0"]


def arm_flags(arm):
    flags = []
    for part in arm.split("-"):
        if part == "noraw":
            flags.append("--no-raw")
        elif part == "ignore":
            flags.append("--ignore-guarantees")
        elif part.startswith("eps"):
            flags += ["--max-error", part[3:]]
        elif part != "raw":
            raise ValueError(f"arm {arm}: unknown part {part}")
    return flags


def add_benchmark_setting_argument(parser):
    parser.add_argument("--benchmark-setting", action="append", default=[], metavar="NAME=VALUE",
                        help="repeatable; one of asapbench's own settings, given to every asapbench command this script "
                             "runs; asapbench benchmark-settings lists them")


def benchmark_setting_flags(args):
    return [word for setting in args.benchmark_setting for word in ("--benchmark-setting", setting)]


def run_binary(asapbench, spec, out, flags, includes_bound_queries=None):
    """Run asapbench system-bench plan-in-process and return its output, with the process's peak resident memory
    and CPU time."""
    cmd = [asapbench, "system-bench", "plan-in-process", "--workload", spec, "--output", out] + flags
    print("$ " + " ".join(cmd), file=sys.stderr)
    started = time.monotonic()
    proc = subprocess.Popen(cmd)
    _, status, usage = os.wait4(proc.pid, 0)
    proc.returncode = os.waitstatus_to_exitcode(status)
    if proc.returncode:
        raise subprocess.CalledProcessError(proc.returncode, cmd)
    with open(out) as f:
        document = json.load(f)
    document["process"] = {
        "peak_memory_bytes": usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024),
        "cpu_seconds": usage.ru_utime + usage.ru_stime,
        "wall_seconds": time.monotonic() - started,
    }
    if includes_bound_queries is not None:
        document["process"]["includes_bound_queries"] = includes_bound_queries
    with open(out, "w") as f:
        json.dump(document, f)
    return document


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Run a use case through ASAPPlanner in process: the exact plan, then each approximate arm"
    )
    parser.add_argument("use_case", choices=sorted(USE_CASES))
    parser.add_argument("--asapbench", default=os.environ.get("ASAPBENCH", "asapbench"),
                        help="the asapbench binary, built with --features planeval; default $ASAPBENCH, else "
                             "asapbench on PATH")
    parser.add_argument("--grafana-data", default=os.path.join(REPO, "target", "grafana-data"),
                        help="where scripts/use_cases/apply_rules.py writes the rows, from the answers saved under "
                             "--runs-root")
    parser.add_argument("--runs-root", default=os.path.join(REPO, "target", "planeval"))
    parser.add_argument("--arm", action="append", help="repeatable; default every arm of the use case")
    parser.add_argument("--trials", type=int, default=1,
                        help="runs of each approximate arm, each with fresh sketch seeds")
    parser.add_argument("--real", nargs="?", const="", metavar="DATASET",
                        help="read the use case's recorded data from --data-root instead of generating it: its "
                             "_real spec, or with DATASET (e.g. caida-2019) its _real_<DATASET> spec")
    parser.add_argument("--data-root", default=data_root.default(),
                        help=f"default ${data_root.ENV}, else datasets/ in the current directory")
    parser.add_argument("--policy", action="append", choices=bounds.POLICIES,
                        help="repeatable; how a rule treats an answer whose error bound leaves its check open: "
                             "plain ignores the bound, bound takes no action, rerun asks the exact plan; "
                             "default every policy the use case supports")
    parser.add_argument("--core", type=int,
                        help="pin each evaluation to this core and check the core is idle around it; "
                             "default not pinned and not checked")
    parser.add_argument("--runs", type=int, default=5,
                        help="measured runs of each evaluation's query, odd; the median is kept")
    parser.add_argument("--warmup-runs", type=int, default=1,
                        help="runs of each evaluation's query before the measured ones")
    add_benchmark_setting_argument(parser)
    parser.add_argument("--max-core-busy", type=float, default=0.10,
                        help="a core busier than this fraction before an evaluation refuses it")
    cases.add_rule_parameter_argument(parser)
    args = parser.parse_args(argv)
    try:
        case = cases.with_rule_parameters(args.use_case, args.rule_parameter)
    except ValueError as e:
        parser.error(str(e))
    real = args.real is not None
    suffix = f"real-{args.real}" if args.real else "real"
    prefix = f"uc{args.use_case}-{suffix}" if real else f"uc{args.use_case}"
    spec_name = case["spec"].replace(".json", f"_{suffix.replace('-', '_')}.json") if real else case["spec"]
    spec = os.path.join(cases.WORKLOADS, spec_name)
    if not os.path.exists(spec):
        parser.error(f"use case {args.use_case} has no {spec_name}")
    for arm in args.arm or []:
        if arm not in case["arms"]:
            parser.error(f"arm {arm} is not one of {case['arms']}")
    os.makedirs(args.runs_root, exist_ok=True)
    exact_out = os.path.join(args.runs_root, f"{prefix}-exact.json")
    with open(spec) as f:
        spec_doc = json.load(f)
    if real:
        for metric in spec_doc["metrics"]:
            table = metric.get("import", {}).get("table")
            if table:
                data_root.existing(os.path.join(args.data_root, table["dataset"]), args.data_root)
    extra = case.get("planeval_flags", []) + (["--data-root", args.data_root] if real else [])
    extra += ["--runs", str(args.runs), "--warmup-runs", str(args.warmup_runs),
              "--max-core-busy", str(args.max_core_busy), *benchmark_setting_flags(args)]
    if args.core is not None:
        extra += ["--core", str(args.core)]
    exact = run_binary(args.asapbench, spec, exact_out, extra)
    for q in exact["queries"]:
        if "unsupported" in q:
            sys.exit(f"the exact plan of {q['id']} is unsupported: {q['unsupported']}")
    policies = args.policy or (bounds.POLICIES if case.get("bounds", True) else (bounds.PLAIN,))
    if not case.get("bounds", True) and set(policies) != {bounds.PLAIN}:
        parser.error(f"use case {args.use_case} supports only the plain policy")
    for arm in args.arm or case["arms"]:
        max_error = max_error_of(arm)
        arm_spec = spec
        if max_error is not None and set(policies) != {bounds.PLAIN}:
            widened = bounds.with_bound_queries(spec_doc, max_error)
            arm_spec = os.path.join(args.runs_root, f"{prefix}-{arm}-spec.json")
            with open(arm_spec, "w") as f:
                json.dump(widened, f)
        for trial in range(1, args.trials + 1):
            name = arm if trial == 1 else f"{arm}-trial{trial}"
            approx_out = os.path.join(args.runs_root, f"{prefix}-{name}.json")
            run_binary(args.asapbench, arm_spec, approx_out, arm_flags(arm) + extra + ["--exact", exact_out],
                       arm_spec != spec)
            record = apply_rules.save_record(args.runs_root, f"{prefix}-{name}", {
                "answers_from": apply_rules.IN_PROCESS, "use_case": args.use_case, "prefix": prefix, "arm": arm,
                "trial": trial, "policies": list(policies), "rule_parameters": case["parameters"],
                "benchmark_settings": args.benchmark_setting or None, "spec": os.path.abspath(spec),
                "exact": os.path.basename(exact_out), "approx": os.path.basename(approx_out)})
            apply_rules.apply_record(record, args.grafana_data)

if __name__ == "__main__":
    main()
