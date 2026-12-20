#!/usr/bin/env python3
"""A guided tour of `--config`: how to build a sketch at the parameters you name.

There is no built-in configuration to override. Every invocation states its own
construction point, and the row either builds at exactly that point or refuses
it and says what bound it has. Nothing is clamped to a library's range, rounded
to a shape it prefers, or dropped because the row has no knob for it.

That is the whole contract, and this script demonstrates it end to end:

  1. a run states its own construction point, and the record carries it back
  2. the knob moves the sketch, so a sweep measures something
  3. an odd point is honoured exactly, not snapped to a convenient one
  4. a point the library cannot honour is refused by name
  5. one point crosses every library and variant in an algorithm

Usage:

    scripts/sketch_runs/example_config_override.py              # the whole tour
    scripts/sketch_runs/example_config_override.py 2 4          # only those sections
    scripts/sketch_runs/example_config_override.py --size 1000000

The workload is small by default so the tour finishes in under a minute. It is
a demonstration of the parameter surface, not a measurement: read the numbers
for whether they move, not for what they are.
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import subprocess
import sys

REPO = pathlib.Path(__file__).resolve().parents[2]
BIN = os.environ.get("APPROXBENCH", "approxbench")

# Which accuracy metric to show per algorithm. Each algorithm is scored by its
# own comparator, so there is no one column that means the same thing across them.
ERROR_KEY = {
    "hyperloglog": "relative_error",
    "kll": "mean_rank_err",
    "count-min-sketch": "relative_error_mean",
    "count-sketch": "relative_error_mean",
    "hydra-count-min-sketch": "relative_error_mean",
    "hydra-hyperloglog": "relative_error_mean",
    "hydra-kll": "mean_rank_err",
}

# The rows that ingest labelled records read a column list instead of a single
# stream, so they need a spec file. The inline flags cannot describe one.
# `hydra-kll` takes an f64 value column, so it reads the f64 spec.
HYDRA_SPEC = REPO / "configs" / "datagen" / "hydra_columns.yaml"
HYDRA_SPEC_F64 = REPO / "configs" / "datagen" / "hydra_columns_f64.yaml"


class Result:
    """What one invocation produced: a built cell, or the refusal it printed."""

    def __init__(self, record=None, error=None):
        self.record = record
        self.error = error

    @property
    def ok(self) -> bool:
        return self.record is not None

    def cell(self, algorithm: str) -> str:
        """One line of numbers, or the refusal, whichever the run produced."""
        if not self.ok:
            return f"REFUSED  {self.error}"
        bench = self.record["bench"]
        memory = bench.get("memory_bytes")
        accuracy = bench.get("accuracy") or {}
        err = accuracy.get(ERROR_KEY.get(algorithm, ""))
        parts = [f"memory={memory:>10,} B" if memory is not None else " " * 20]
        if err is not None:
            parts.append(f"error={err:<12.6g}")
        return "  ".join(parts)


def run(variant: str, impl: str, config: str, args) -> Result:
    """One cell: one variant, one impl, one construction point."""
    cmd = [
        str(BIN), "sketch-bench", "run",
        "--variant", variant,
        "--library", impl,
        "--config", config,
        "--runs", "1",
        "--warmup-runs", "0",
        "--operations", "query",
        "--metrics", "accuracy",
    ]
    if variant == "hydra-kll":
        cmd += ["--generated-table", str(HYDRA_SPEC_F64), "--dtype", "f64"]
    elif variant.startswith("hydra"):
        cmd += ["--generated-table", str(HYDRA_SPEC), "--dtype", "i64"]
    else:
        cmd += [
            "--dataset", "uniform",
            "--size", str(args.size),
            "--cardinality", str(args.cardinality),
            "--dtype", "i64",
        ]
    proc = subprocess.run(cmd, capture_output=True, text=True)
    for line in proc.stdout.splitlines():
        if line.startswith("{"):
            record = json.loads(line)
            # The accuracy record carries both the footprint and the
            # comparator's verdict.
            if (record.get("bench") or {}).get("metric") == "accuracy":
                return Result(record=record)
    # A refusal is the point of half this script, so it is a result and not a
    # crash. The wrapper's own message is the last line of stderr.
    message = next(
        (l for l in reversed(proc.stderr.splitlines()) if l.startswith("Error:")),
        proc.stderr.strip() or "(no output)",
    )
    return Result(error=message.replace("Error: ", "", 1))


def show(variant: str, impl: str, config: str, args, note: str = "") -> Result:
    result = run(variant, impl, config, args)
    algorithm = result.record["algorithm"] if result.ok else _algorithm_guess(variant)
    label = f"{variant}/{impl}"
    print(f"    {label:<46} {config:<40} {result.cell(algorithm)}")
    if note:
        print(f"    {'':46} {note}")
    return result


def _algorithm_guess(variant: str) -> str:
    """The algorithm of a row that did not build, for picking its error column."""
    for algorithm in sorted(ERROR_KEY, key=len, reverse=True):
        if variant == algorithm or variant.startswith(algorithm + "-"):
            return algorithm
    return variant


def heading(number: int, title: str, body: str) -> None:
    print()
    print(f"=== {number}. {title} " + "=" * max(0, 76 - len(title)))
    print()
    for line in body.strip().split("\n"):
        print(f"  {line}")
    print()


# --------------------------------------------------------------------------
# the tour
# --------------------------------------------------------------------------


def section_1(args) -> None:
    heading(1, "a run states its own construction point", """
A cell is one variant, one impl, one construction point, one workload.
`--config` is that point, and it is not optional: omitting it is an error
naming the first field the row needs.

The record carries the point back in `sketch_config`, so a reader never has to
guess what a number was measured at.
""")
    show("hyperloglog", "sketch_oxide", "lg_k=11", args)
    result = run("hyperloglog", "sketch_oxide", "lg_k=11", args)
    if result.ok:
        print()
        print("    the record says, verbatim:")
        for field in ("algorithm", "sketch", "impl", "sketch_config"):
            print(f"      {field:<14} {json.dumps(result.record[field])}")
    print()
    print("    omitting it is refused, naming the field the row needs:")
    proc = subprocess.run(
        [str(BIN), "sketch-bench", "run", "--variant", "hyperloglog", "--library", "sketch_oxide",
         "--dataset", "uniform", "--size", "1000", "--cardinality", "100",
         "--dtype", "i64", "--runs", "1", "--warmup-runs", "0",
         "--operations", "insert", "--metrics", "throughput"],
        capture_output=True, text=True,
    )
    print(f"      {proc.stderr.strip().splitlines()[-1]}")


def section_2(args) -> None:
    heading(2, "the knob moves the sketch", """
The parameter reaches the structure, so a sweep measures something: more space
buys less error. If a knob were being dropped, every row of a sweep would come
back with one footprint and one error under three different labels, which is
exactly the defect this contract exists to prevent.
""")
    print("  HyperLogLog: `lg_k` is the log2 register count.")
    for lg_k in (12, 14, 16):
        show("hyperloglog", "asap_sketchlib", f"lg_k={lg_k}", args)
    print()
    print("  KLL: `k` sizes the compactors.")
    for k in (8, 137, 4096):
        show("kll-percall", "asap_sketchlib", f"k={k}", args)
    print()
    print("  Count-Min: `rows` x `cols` is the counter matrix.")
    for cols in (512, 2048, 8192):
        show("count-min-sketch", "sketch_oxide", f"rows=5 cols={cols}", args)


def section_3(args) -> None:
    heading(3, "an odd point is honoured exactly", """
Nothing here is a round number, and nothing is snapped to one. A point is legal
whenever the library can build at it, and whether it is a sensible point to
measure is the caller's business.

Read the footprints: they are what the requested dimensions predict, not what a
convenient nearby shape would give.
""")
    show("count-min-sketch", "sketch_oxide", "rows=11 cols=1024", args,
         note="11 x 1024 x 8 B = 90,112")
    show("count-sketch", "sketch_oxide", "rows=7 cols=4096", args,
         note="7 x 4096 x 8 B = 229,376")
    show("kll-percall", "asap_sketchlib", "k=613", args)
    show("hyperloglog", "sketch_oxide", "lg_k=17", args, note="2^17 = 131,072 registers")
    print()
    print("  The grouped rows take two nested shapes, and both are honoured.")
    show("hydra-count-min-sketch", "asap_sketchlib", "rows=7 cols=33 cell_rows=2 cell_cols=257", args)
    show("hydra-kll", "asap_sketchlib", "rows=5 cols=37 cell_k=613", args)


def section_4(args) -> None:
    heading(4, "a point the library cannot honour is refused", """
Every one of these used to build. The sketch ran at some other parameter and the
record named the one that was asked for, so a plot keyed on `sketch_config` put
one measurement at several x-positions, or several measurements at one.

A refusal names the bound, so the next invocation can be right.
""")
    show("hyperloglog", "asap_sketchlib", "lg_k=13", args)
    show("kll-percall", "asap_sketchlib", "k=4", args)
    show("kll-percall", "asap_sketchlib", "k=40000", args)
    show("count-min-sketch", "sketch_oxide", "rows=5 cols=3000", args)
    show("count-sketch", "sketch_oxide", "rows=2 cols=2048", args)
    show("count-min-sketch-fastpath-fixedmatrix", "asap_sketchlib", "rows=5 cols=4096", args)
    show("hydra-kll", "asap_sketchlib", "rows=3 cols=64 cell_k=1", args)
    print()
    print("  A misspelled key is refused the same way, on a sketch row and on")
    print("  the exact baseline it is scored against alike:")
    show("count-min-sketch", "sketch_oxide", "rows=5 colz=2048", args)
    show("count-min-sketch", "polars", "rows=5 colz=2048", args)


def section_5(args) -> None:
    heading(5, "one point crosses every library and variant", """
`--library` is the library and nothing else, so grouping on it answers "which
library implements this best". `--variant` carries the structural detail, so
grouping on it answers "which variant of this structure wins". The `algorithm`
field groups the variants back together, and it is what a cross-library
comparison is taken over.

One `--config` means the same 5 x 2048 counters everywhere, which is what makes
the comparison a comparison. The byte figures still differ, because a counter is
4 bytes in `asap_sketchlib` and 8 in the other two: that is a choice each
library made, and the footprint column reports it instead of hiding it. The
`polars` row holds the whole stream, since an exact answer is what it is for.
""")
    config = "rows=5 cols=2048"
    for variant, impl in (
        ("count-min-sketch", "sketch_oxide"),
        ("count-min-sketch", "datasketches"),
        ("count-min-sketch", "polars"),
        ("count-min-sketch-fastpath-vector2d", "asap_sketchlib"),
        ("count-min-sketch-regularpath-vector2d", "asap_sketchlib"),
        ("count-min-sketch-fastpath-fixedmatrix", "asap_sketchlib"),
        ("count-sketch", "sketch_oxide"),
        ("count-sketch-fastpath-vector2d", "asap_sketchlib"),
    ):
        show(variant, impl, config, args)
    print()
    print("  `approxbench sketch-bench list` prints every pair, grouped by algorithm.")


SECTIONS = [section_1, section_2, section_3, section_4, section_5]


def main() -> int:
    global BIN
    parser = argparse.ArgumentParser(
        description="A guided tour of approxbench's --config surface.",
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("sections", nargs="*", type=int,
                        help="which sections to run (default: all)")
    parser.add_argument("--size", type=int, default=200_000,
                        help="workload size (default: 200000)")
    parser.add_argument("--cardinality", type=int, default=50_000,
                        help="distinct keys in the workload (default: 50000)")
    parser.add_argument("--approxbench", default=BIN,
                        help="the approxbench binary; default $APPROXBENCH, else approxbench on PATH")
    args = parser.parse_args()
    BIN = args.approxbench

    chosen = args.sections or range(1, len(SECTIONS) + 1)
    for n in chosen:
        if not 1 <= n <= len(SECTIONS):
            print(f"no section {n}; there are {len(SECTIONS)}", file=sys.stderr)
            return 2
        SECTIONS[n - 1](args)
    print()
    return 0


if __name__ == "__main__":
    sys.exit(main())
