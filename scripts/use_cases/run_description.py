#!/usr/bin/env python3
"""One description of a scheduled run: the workload (spec, schedule, data), the replay settings, the systems under
benchmark with their parameters, sweep axes over those parameters, and the host each system runs on. Each sweep
point becomes one invocation of run_scheduled_on_systems.py, built by the system's generator in system_configs.py.

    run_description.py points DESC                  list the sweep points
    run_description.py command DESC --point ID      print one point's runner command
    run_description.py run DESC --point ID          run one point here, logging START/EXIT to <out>/progress.log
    run_description.py launch DESC                  copy DESC to each host's <out> and start every point with a
                                                    host on it, over SSH, detached; the points of one host run one
                                                    after another
    run_description.py copy-data DESC --from SSH --to SSH...
                                                    copy the spec's data files and their prepared data from one
                                                    host to the others, keeping paths and modification times (the
                                                    prepared-data cache key depends on both); the source is read once
    run_description.py data-files DESC              list those files, relative to / (copy-data runs it on the source)

A description (JSON):

    {"name": "replay", "spec": "/data/replay/spec.json", "schedule": "s1",
     "data_root": "/data/bundle", "prepared_root": "/data/prepared", "out": "/data/runs",
     "repo": "/data/ASAPBench",
     "binaries": {"approxbench": ".../approxbench", "victoriametrics": ".../victoria-metrics",
                  "asapquery-backend": ".../release", "merge-plans-script": ".../merge_plans.py",
                  "asapquery": ".../release"},
     "replay": {"speed": 1, "senders": 8, "flush_each_write": "false", "write_batch_samples": 10000},
     "systems": {"victoriametrics": {"flags": ["-search.maxQueryDuration=10m"]},
                 "asapquery-backend": {"max_error": 0.05},
                 "asapquery": {}},
     "sweep": {"asapquery-backend.max_error": [0.01, 0.05]},
     "hosts": {"victoriametrics": "user@host-a", "asapquery-backend": "user@host-b", "asapquery": "user@host-c"}}

Paths are paths on the hosts that run the points; `repo` is this repository's checkout there.
"""

import argparse
import itertools
import json
import os
import shlex
import subprocess
import sys

import system_configs

RUNNER = os.path.join("scripts", "use_cases", "run_scheduled_on_systems.py")
REPLAY_SETTINGS = {"speed", "senders", "idle_check_interval_ms", "joint_plan_timeout", "flush_each_write",
                   "write_batch_samples", "write_flush_interval_ms", "write_connections", "written_through",
                   "written_through_lag_ms", "request_timeout_seconds", "harness_late_limit_ms", "probe_timeout",
                   "probe_parallel"}
REQUIRED = ("name", "spec", "schedule", "data_root", "out", "repo", "binaries", "systems")
COPY_CHUNK_BYTES = 1 << 20


def load(path):
    with open(path) as f:
        description = json.load(f)
    missing = [key for key in REQUIRED if key not in description]
    if missing:
        raise ValueError(f"{path} has no {missing}")
    unknown_systems = sorted(set(description["systems"]) - set(system_configs.GENERATORS))
    if unknown_systems:
        raise ValueError(f"no generator for systems {unknown_systems}; known: {sorted(system_configs.GENERATORS)}")
    unknown_settings = sorted(set(description.get("replay", {})) - REPLAY_SETTINGS)
    if unknown_settings:
        raise ValueError(f"unknown replay settings {unknown_settings}; known: {sorted(REPLAY_SETTINGS)}")
    for axis in description.get("sweep", {}):
        system, _, parameter = axis.partition(".")
        if system not in description["systems"] or not parameter:
            raise ValueError(f"sweep axis {axis} is not <system>.<parameter> of a described system")
    for point in points(description):
        generate(description, point)  # refuses unknown parameters before anything runs
    return description


def value_text(value):
    return json.dumps(value, separators=(",", ":")) if isinstance(value, (list, dict)) else str(value).lower() \
        if isinstance(value, bool) else str(value)


def points(description):
    """Every (system, parameters) of the description: each system once per combination of its sweep axes."""
    out = []
    for system, base in description["systems"].items():
        axes = sorted((axis.partition(".")[2], values) for axis, values in description.get("sweep", {}).items()
                      if axis.partition(".")[0] == system)
        for combination in itertools.product(*(values for _, values in axes)):
            swept = dict(zip((name for name, _ in axes), combination))
            name = "-".join([system] + [f"{key}={value_text(value)}" for key, value in swept.items()])
            out.append({"id": name, "system": system, "parameters": {**base, **swept}})
    return out


def find(description, point_id):
    for point in points(description):
        if point["id"] == point_id:
            return point
    raise ValueError(f"no point {point_id}; points: {[p['id'] for p in points(description)]}")


def generate(description, point):
    return system_configs.GENERATORS[point["system"]](point["parameters"], description["binaries"])


def command(description, point):
    out = os.path.join(description["out"], point["id"])
    cmd = [sys.executable, os.path.join(description["repo"], RUNNER), "--spec", description["spec"],
           "--schedule", description["schedule"], "--data-root", description["data_root"],
           "--approxbench", description["binaries"]["approxbench"],
           "--victoriametrics", description["binaries"]["victoriametrics"], "--raw-out", out,
           "--data", os.path.join(out, "grafana-data")]
    if "prepared_root" in description:
        cmd += ["--prepared-root", description["prepared_root"]]
    for key, value in sorted(description.get("replay", {}).items()):
        cmd += [f"--{key.replace('_', '-')}", value_text(value)]
    reference_flags = description["systems"].get("victoriametrics", {}).get("flags", [])
    return cmd + [f"--victoriametrics-flag={flag}" for flag in reference_flags] + generate(description, point)


def run(description, point):
    out = os.path.join(description["out"], point["id"])
    os.makedirs(out, exist_ok=True)
    progress = os.path.join(description["out"], "progress.log")
    with open(progress, "a") as log:
        log.write(f"START {point['id']} {subprocess.run(['date', '-Is'], capture_output=True, text=True).stdout}")
    with open(os.path.join(out, "run.out"), "w") as stdout, open(os.path.join(out, "run.err"), "w") as stderr:
        code = subprocess.run(command(description, point), stdout=stdout, stderr=stderr).returncode
    with open(progress, "a") as log:
        log.write(f"EXIT {point['id']} {code} {subprocess.run(['date', '-Is'], capture_output=True, text=True).stdout}")
    return code


def launch_commands(description, description_path):
    """Per host, one detached shell that runs that host's points one after another, from a copy of the description
    at `description_path` on that host."""
    by_host = {}
    for point in points(description):
        host = description.get("hosts", {}).get(point["system"])
        if host:
            by_host.setdefault(host, []).append(point["id"])
    script = os.path.join(description["repo"], "scripts", "use_cases", "run_description.py")
    out = []
    for host, ids in by_host.items():
        steps = " ; ".join(f"python3 {shlex.quote(script)} run {shlex.quote(description_path)} --point "
                           f"{shlex.quote(i)}" for i in ids)
        remote = f"ulimit -n 1048576 2>/dev/null; setsid nohup bash -c {shlex.quote(steps)} > /dev/null 2>&1 < /dev/null &"
        out.append((host, ["ssh", host, remote]))
    return out


def data_paths(description):
    """The spec's data files of the described schedule's regions, and their prepared directories."""
    with open(description["spec"]) as f:
        spec = json.load(f)
    scope = next(s for s in spec["schedules"] if s["name"] == description["schedule"])
    regions = scope.get("regions", [scope["name"]])
    return [os.path.join(description["data_root"], f["path"]) for f in spec["data_files"]
            if f.get("region") in regions]


def data_files(description):
    """The data files and every prepared directory whose source is one of them, relative to /, as tar lists them."""
    files = data_paths(description)
    out = [os.path.abspath(f).lstrip("/") for f in files]
    prepared = description.get("prepared_root")
    if prepared and os.path.isdir(prepared):
        wanted = {os.path.relpath(f, description["data_root"]) for f in files}
        for key in sorted(os.listdir(prepared)):
            manifest = os.path.join(prepared, key, "manifest.json")
            if os.path.isfile(manifest):
                with open(manifest) as f:
                    if json.load(f)["source"]["path"] in wanted:
                        out.append(os.path.abspath(os.path.join(prepared, key)).lstrip("/"))
    return out


def remote_description(description):
    return os.path.join(description["out"], f"{description['name']}.description.json")


def copy_to(host, description_path, description):
    with open(description_path) as f:
        subprocess.run(["ssh", host, f"mkdir -p {shlex.quote(description['out'])} && cat > "
                                     f"{shlex.quote(remote_description(description))}"], stdin=f, check=True)


def copy_data(description, description_path, source, destinations):
    copy_to(source, description_path, description)
    script = os.path.join(description["repo"], "scripts", "use_cases", "run_description.py")
    listing = f"python3 {shlex.quote(script)} data-files {shlex.quote(remote_description(description))}"
    reader = subprocess.Popen(["ssh", source, f"{listing} | tar -C / -cf - --files-from=-"], stdout=subprocess.PIPE)
    writers = [subprocess.Popen(["ssh", host, "tar -C / -xpf -"], stdin=subprocess.PIPE) for host in destinations]
    while True:
        chunk = reader.stdout.read(COPY_CHUNK_BYTES)
        if not chunk:
            break
        for writer in writers:
            writer.stdin.write(chunk)
    codes = [reader.wait()]
    for writer in writers:
        writer.stdin.close()
        codes.append(writer.wait())
    return max(codes)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("action", choices=["points", "command", "run", "launch", "copy-data", "data-files"])
    parser.add_argument("description")
    parser.add_argument("--point")
    parser.add_argument("--from", dest="source")
    parser.add_argument("--to", action="append", default=[])
    parser.add_argument("--dry-run", action="store_true", help="launch: print the commands only")
    args = parser.parse_args(argv)
    try:
        description = load(args.description)
        if args.action in ("command", "run") and not args.point:
            parser.error(f"{args.action} needs --point")
        if args.action == "points":
            for point in points(description):
                print(point["id"], json.dumps(point["parameters"], sort_keys=True))
        elif args.action == "command":
            print(shlex.join(command(description, find(description, args.point))))
        elif args.action == "run":
            return run(description, find(description, args.point))
        elif args.action == "launch":
            for host, cmd in launch_commands(description, remote_description(description)):
                print(shlex.join(cmd))
                if not args.dry_run:
                    copy_to(host, args.description, description)
                    subprocess.run(cmd, check=True)
        elif args.action == "data-files":
            print("\n".join(data_files(description)))
        elif args.action == "copy-data":
            if not args.source or not args.to:
                parser.error("copy-data needs --from and at least one --to")
            return copy_data(description, args.description, args.source, args.to)
    except ValueError as error:
        parser.error(str(error))
    return 0


if __name__ == "__main__":
    sys.exit(main())
