#!/usr/bin/env python3

import argparse
import json
import os
import shlex
import subprocess
import sys

COPY_CHUNK_BYTES = 1 << 20
PREPARED_ROOT = ".asapbench-prepared"


def prepared_root(args):
    return args.prepared_root or os.path.join(args.data_root, PREPARED_ROOT)


def inside(path):
    return bool(path) and not os.path.isabs(path) and ".." not in path.split("/")


def listed(args):
    with open(args.spec) as f:
        spec = json.load(f)
    scope = next((s for s in spec["schedules"] if s["name"] == args.schedule), None)
    if scope is None:
        raise SystemExit(f"{args.spec} has no schedule {args.schedule}")
    regions = scope.get("regions", [scope["name"]])
    files = [f["path"] for f in spec["data_files"] if f.get("region") in regions]
    refused = [path for path in files if not inside(os.path.normpath(path))]
    if refused:
        raise SystemExit(f"data files outside --data-root are not copied: {refused}")
    data = [os.path.normpath(path) for path in files]
    prepared, root = [], prepared_root(args)
    if os.path.isdir(root):
        for key in sorted(os.listdir(root)):
            manifest = os.path.join(root, key, "manifest.json")
            if os.path.isfile(manifest):
                with open(manifest) as f:
                    if os.path.normpath(json.load(f)["source"]["path"]) in data:
                        prepared.append(key)
    return {"data": data, "prepared": prepared}


def root_of(args, which):
    root = args.data_root if which == "data" else prepared_root(args)
    if os.path.normpath(root) in ("/", "//") or not os.path.isabs(root):
        raise SystemExit(f"refused: the {which} root {root} is not an absolute directory below /")
    return os.path.normpath(root)


def stream(source, destinations, root, names):
    reader = subprocess.Popen(["ssh", source, f"tar -C {shlex.quote(root)} -cf - --files-from=-"],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    extract = (f"mkdir -p {shlex.quote(root)} && "
               f"tar -C {shlex.quote(root)} --no-same-owner --no-overwrite-dir -xpf -")
    writers = [subprocess.Popen(["ssh", host, extract], stdin=subprocess.PIPE) for host in destinations]
    reader.stdin.write("".join(name + "\n" for name in names).encode())
    reader.stdin.close()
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


def copy(args):
    roots = {which: root_of(args, which) for which in ("data", "prepared")}
    flags = ["--spec", args.spec, "--schedule", args.schedule, "--data-root", roots["data"],
             "--prepared-root", roots["prepared"]]
    with open(os.path.abspath(__file__)) as script:
        found = subprocess.run(["ssh", args.source, shlex.join(["python3", "-I", "-", "list", *flags])],
                               stdin=script, capture_output=True, text=True)
    if found.returncode != 0:
        raise SystemExit(f"listing the files on {args.source}: {found.stderr.strip()}")
    names = json.loads(found.stdout)
    for which in ("data", "prepared"):
        refused = [name for name in names[which] if not inside(name)]
        if refused:
            raise SystemExit(f"{args.source} listed names outside the {which} root: {refused}")
    codes = [stream(args.source, args.destinations, roots[which], names[which])
             for which in ("data", "prepared") if names[which]]
    return max(codes, default=0)


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Copy the data files a schedule of a scheduled spec reads, and their prepared directories, from "
                    "one host to others over SSH, keeping their paths below --data-root and --prepared-root and "
                    "their modification times (the prepared data's cache key depends on both); the source is read "
                    "once, and nothing is written outside the two roots")
    parser.add_argument("action", choices=["list", "copy"],
                        help="list: print, as JSON, the files and prepared directories relative to their roots; "
                             "copy: copy them from --from to every --to")
    parser.add_argument("--spec", required=True, help="the scheduled spec, a path on the hosts")
    parser.add_argument("--schedule", required=True, help="the spec's schedule whose regions' data files are copied")
    parser.add_argument("--data-root", required=True,
                        help="the directory the spec's data file paths are relative to, the same path on every host")
    parser.add_argument("--prepared-root",
                        help=f"the directory of prepared data, the same path on every host; default "
                             f"<data-root>/{PREPARED_ROOT}")
    parser.add_argument("--from", dest="source", help="copy: the SSH destination the files are read from")
    parser.add_argument("--to", dest="destinations", action="append", default=[],
                        help="copy, repeatable: an SSH destination the files are written to")
    args = parser.parse_args(argv)
    if args.action == "list":
        print(json.dumps(listed(args)))
        return 0
    if not args.source or not args.destinations:
        parser.error("copy needs --from and at least one --to")
    return copy(args)


if __name__ == "__main__":
    sys.exit(main())
