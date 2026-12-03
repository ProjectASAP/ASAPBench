#!/usr/bin/env python3
import argparse
import glob
import json
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
TEXTS = os.path.join(HERE, "leaderboard-catalog.json")
SIDECAR = "leaderboard.json"
CATALOG_VERSION = 2
SECTIONS = ("benchmarks", "systems", "configurations", "workloads")
MEASUREMENTS = ("time", "cpu", "memory", "accuracy", "decision")
MODES = ("exact", "approximate")

DESCRIPTION = ("Write leaderboard.json beside saved results: what each query set compares, and the display names "
               "and descriptions.")

EPILOG = """\
leaderboard.json holds
  catalog     {"benchmarks"|"systems"|"workloads": {id: {"name", "description"}},
               "configurations": {"<system>/<configuration>": {"name", "description"}}}
  query_sets  {"<benchmark>/<workload>": {
                 "benchmark": "one-shot" | "periodic", "workload": id,
                 "queries": [query id, ...],
                 "truth": "<system>/<configuration>" or another id, "truth_description": text,
                 "participants": {"<system>/<configuration>": {
                     "mode": "exact" | "approximate",
                     "reference": "<system>/<configuration>" this one is compared with, or null,
                     "pending": measurements not to show, of time, cpu, memory, accuracy, decision}},
                 "pending_reason": text}}
The names and descriptions come from scripts/leaderboard-catalog.json and the --texts files;
an existing leaderboard.json is merged, later entries winning, participant by participant.

one-shot   a run directory of scripts/one-shot-workload.sh: results/<system>/*.one-shot.json;
           exact is the configuration named exact, every other one is approximate and compared
           with its own system's exact, or with --truth when its system has none
use-cases  the runs/ directory scripts/use_cases/run_use_case_on_systems.py writes, holding index.json
spec       a directory holding <arm>-summary.json files of run_use_case_on_systems.py --spec
pending    mark measurements of participants as not to be shown, with --query-set, --participant,
           --measurements and --reason
"""


def empty_catalog():
    return {"catalog_version": CATALOG_VERSION, **{section: {} for section in SECTIONS}}


def read_json(path):
    with open(path) as file:
        return json.load(file)


def merge_catalogs(base, extra):
    for section in SECTIONS:
        base.setdefault(section, {}).update((extra or {}).get(section) or {})
    return base


def merge_query_sets(base, extra):
    for key, declared in (extra or {}).items():
        current = base.setdefault(key, {})
        participants = {**(current.get("participants") or {})}
        for name, participant in (declared.get("participants") or {}).items():
            participants[name] = {**participants.get(name, {}), **participant}
        current.update({k: v for k, v in declared.items() if k != "participants" and v is not None})
        current["participants"] = participants
    return base


def load_texts(extra_paths=()):
    texts = empty_catalog()
    for path in (TEXTS, *extra_paths):
        merge_catalogs(texts, read_json(path))
    return texts


class Options(dict):
    def __missing__(self, key):
        return "{" + key + "}"


def entry(texts, section, key, options=None):
    found = texts.get(section, {})
    candidates = [key]
    if section == "configurations" and "/" in key:
        system, configuration = key.split("/", 1)
        candidates += [f"{system}/*", f"*/{configuration}"]
    for candidate in candidates:
        if candidate in found:
            values = Options({k: v for k, v in (options or {}).items() if not isinstance(v, (dict, list))})
            return {field: text.format_map(values) for field, text in found[candidate].items()}
    return None


def put(catalog, texts, section, key, options=None):
    found = entry(texts, section, key, options)
    if found:
        catalog[section][key] = found


def percent(value):
    return f"{value * 100:g}%"


def arm_entry(arm, details):
    details = details or {}
    parts = []
    if details.get("raw_data_retained"):
        store = details.get("raw_store")
        parts.append("keeps raw samples" + (f" in a raw store ({store})" if store else ""))
    else:
        parts.append("keeps no raw samples")
    if details.get("max_error") is not None:
        target = f"relative error at most {percent(details['max_error'])}"
        if details.get("failure_probability") is not None:
            target += f" with failure probability {percent(details['failure_probability'])}"
        parts.append(target)
    if details.get("ignore_guarantees"):
        parts.append("plans without an accuracy guarantee accepted")
    text = "; ".join(parts)
    return {"name": arm, "description": text[0].upper() + text[1:] + "."}


def read_sidecar(directory):
    path = os.path.join(directory, SIDECAR)
    return read_json(path) if os.path.isfile(path) else {}


def write_sidecar(directory, catalog=None, query_sets=None):
    current = read_sidecar(directory)
    out = {
        "catalog": merge_catalogs(merge_catalogs(empty_catalog(), current.get("catalog")), catalog),
        "query_sets": merge_query_sets(merge_query_sets({}, current.get("query_sets")), query_sets),
    }
    path = os.path.join(directory, SIDECAR)
    with open(path + ".partial", "w") as file:
        json.dump(out, file, indent=1, sort_keys=True)
    os.replace(path + ".partial", path)
    return path


def query_set_key(benchmark, workload):
    return f"{benchmark}/{workload}"


def query_set(benchmark, workload, queries, truth, truth_description, participants):
    return {query_set_key(benchmark, workload): {
        "benchmark": benchmark,
        "workload": workload,
        "queries": queries,
        "truth": truth,
        "truth_description": truth_description,
        "participants": participants,
    }}


def one_shot_catalog(run_directory, truth, texts):
    catalog = empty_catalog()
    put(catalog, texts, "benchmarks", "one-shot")
    by_workload = {}
    for path in sorted(glob.glob(os.path.join(run_directory, "results", "*", "*.one-shot.json"))):
        result = read_json(path)
        system = result["engine"]["id"]
        key = f"{system}/{result['configuration']}"
        workload = result.get("workload") or ""
        found = by_workload.setdefault(workload, {"configurations": [], "queries": []})
        found["configurations"].append(key)
        for query in result.get("queries") or []:
            if query.get("id") not in found["queries"]:
                found["queries"].append(query.get("id"))
        put(catalog, texts, "systems", system)
        put(catalog, texts, "configurations", key, result.get("configuration_options"))
        put(catalog, texts, "workloads", workload)
    query_sets = {}
    for workload, found in by_workload.items():
        configurations = found["configurations"]
        participants = {}
        for key in configurations:
            if key.endswith("/exact"):
                participants[key] = {"mode": "exact", "reference": None}
            else:
                own = key.split("/", 1)[0] + "/exact"
                participants[key] = {"mode": "approximate", "reference": own if own in configurations else truth}
        query_sets.update(query_set("one-shot", workload, found["queries"], truth,
                                    f"{truth}'s answers" if truth else None, participants))
    return catalog, query_sets


PLANEVAL_TRUTH = "planeval"
PLANEVAL_TRUTH_DESCRIPTION = ("planeval's exact answers over the same samples, or the reference system's where "
                              "planeval has none")


def use_case_catalog(index_path, texts):
    catalog = empty_catalog()
    put(catalog, texts, "benchmarks", "periodic")
    query_sets = {}
    for run in read_json(index_path):
        details = run.get("details") or {}
        use_case = run.get("use_case") or ""
        put(catalog, texts, "workloads", use_case)
        reference, candidate = periodic_roles(details)
        for system in details.get("systems") or {}:
            put(catalog, texts, "systems", system)
        participants = {}
        if reference:
            put(catalog, texts, "configurations", f"{reference}/exact")
            participants[f"{reference}/exact"] = {"mode": "exact", "reference": None}
        if candidate:
            arm = arm_name(run)
            catalog["configurations"][f"{candidate}/{arm}"] = arm_entry(arm, details.get("arm"))
            participants[f"{candidate}/{arm}"] = {
                "mode": "approximate", "reference": f"{reference}/exact" if reference else None}
        merge_query_sets(query_sets, query_set("periodic", use_case, list(details.get("promql") or {}),
                                               PLANEVAL_TRUTH, PLANEVAL_TRUTH_DESCRIPTION, participants))
    return catalog, query_sets


def spec_catalog(summary_paths, texts):
    catalog = empty_catalog()
    put(catalog, texts, "benchmarks", "periodic")
    query_sets = {}
    for path in summary_paths:
        summary = read_json(path)
        reference, candidate = summary_roles(summary)
        workload = spec_workload(summary)
        for system in summary.get("systems") or {}:
            put(catalog, texts, "systems", system)
        put(catalog, texts, "workloads", workload)
        put(catalog, texts, "configurations", f"{reference}/exact")
        arm = summary_arm(path, summary)
        deployment = summary.get(f"{candidate} deployment") or {}
        requirement = deployment.get("accuracy requirement") or {}
        details = {"raw_data_retained": deployment.get("raw_data_retained"), "raw_store": deployment.get("raw store"),
                   "max_error": requirement.get("max_error"),
                   "failure_probability": requirement.get("failure_probability"),
                   "ignore_guarantees": "ignore" in arm.split("-")}
        catalog["configurations"][f"{candidate}/{arm}"] = arm_entry(arm, details)
        participants = {f"{reference}/exact": {"mode": "exact", "reference": None},
                        f"{candidate}/{arm}": {"mode": "approximate", "reference": f"{reference}/exact"}}
        merge_query_sets(query_sets, query_set("periodic", workload, list(summary.get("per query") or {}),
                                               f"{reference}/exact", f"{reference}'s answers", participants))
    return catalog, query_sets


def mark_pending(directory, key, participants, measurements, reason):
    unknown = sorted(set(measurements) - set(MEASUREMENTS))
    if unknown:
        sys.exit(f"unknown measurements {', '.join(unknown)}; known: {', '.join(MEASUREMENTS)}")
    declared = (read_sidecar(directory).get("query_sets") or {}).get(key)
    if not declared:
        sys.exit(f"{os.path.join(directory, SIDECAR)} declares no query set {key}")
    missing = [p for p in participants if p not in (declared.get("participants") or {})]
    if missing:
        sys.exit(f"query set {key} has no participant {', '.join(missing)}")
    update = {key: {"pending_reason": reason, "participants": {
        p: {"pending": sorted(set(declared["participants"][p].get("pending") or []) | set(measurements))}
        for p in participants}}}
    return write_sidecar(directory, None, update)


RUN_ARM = re.compile(r"-systems-(?:bulk|speed[^-]*)-(?P<arm>.+?)(?:-trial\d+)?$")


def arm_name(run):
    details = run.get("details") or {}
    if details.get("arm_name"):
        return details["arm_name"]
    match = RUN_ARM.search(run["run_id"])
    return match.group("arm") if match else run["run_id"]


REFERENCE_OF_RUNS_WITHOUT_ONE = "VictoriaMetrics"


def periodic_roles(details):
    systems = list(details.get("systems") or {})
    reference = details.get("reference") or (
        REFERENCE_OF_RUNS_WITHOUT_ONE if REFERENCE_OF_RUNS_WITHOUT_ONE in systems else (systems[0] if systems else None))
    candidate = details.get("candidate") or next((s for s in systems if s != reference), None)
    return reference, candidate


def summary_roles(summary):
    systems = list(summary.get("systems") or {})
    reference = summary.get("reference") or (systems[0] if systems else None)
    candidate = summary.get("candidate") or next((s for s in systems if s != reference), None)
    return reference, candidate


def summary_arm(path, summary):
    if summary.get("arm"):
        return summary["arm"]
    name = os.path.basename(path)
    return name[: -len("-summary.json")] if name.endswith("-summary.json") else name


def spec_workload(summary):
    if summary.get("workload"):
        return summary["workload"]
    return os.path.splitext(os.path.basename(summary.get("spec") or ""))[0] or summary.get("use_case") or "spec"


def main():
    parser = argparse.ArgumentParser(description=DESCRIPTION, epilog=EPILOG,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("kind", choices=("one-shot", "use-cases", "spec", "pending"))
    parser.add_argument("directory")
    parser.add_argument("--truth", help="one-shot: the configuration answers are compared with [none]")
    parser.add_argument("--texts", action="append", default=[], metavar="CATALOG_JSON",
                        help="repeatable; more names and descriptions, over scripts/leaderboard-catalog.json")
    parser.add_argument("--query-set", metavar="BENCHMARK/WORKLOAD", help="pending: the query set")
    parser.add_argument("--participant", action="append", default=[], metavar="SYSTEM/CONFIGURATION",
                        help="pending: repeatable")
    parser.add_argument("--measurements", default="", help=f"pending: comma-separated, of {', '.join(MEASUREMENTS)}")
    parser.add_argument("--reason", help="pending: why the measurements are not shown")
    args = parser.parse_args()
    if args.kind == "pending":
        if not args.query_set or not args.participant or not args.measurements:
            sys.exit("pending needs --query-set, --participant and --measurements")
        print(mark_pending(args.directory, args.query_set, args.participant,
                           [m for m in args.measurements.split(",") if m], args.reason))
        return
    texts = load_texts(args.texts)
    if args.kind == "one-shot":
        catalog, query_sets = one_shot_catalog(args.directory, args.truth, texts)
    elif args.kind == "use-cases":
        index = os.path.join(args.directory, "index.json")
        if not os.path.isfile(index):
            sys.exit(f"no {index}")
        catalog, query_sets = use_case_catalog(index, texts)
    else:
        summaries = sorted(glob.glob(os.path.join(args.directory, "*-summary.json")))
        if not summaries:
            sys.exit(f"no *-summary.json in {args.directory}")
        catalog, query_sets = spec_catalog(summaries, texts)
    print(write_sidecar(args.directory, catalog, query_sets))


if __name__ == "__main__":
    main()
