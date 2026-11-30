#!/usr/bin/env python3

import os
import tempfile
import unittest

import bounds
from approx_rows import read_index
from run_use_case import USE_CASES, write_arm
from sweep_rollout_parameters import agreement_table, grid_text, parameter_suffix, sweep

ARM = "noraw-eps0.01"
RUN = "uc4-noraw-eps0.01"
PLAN = {"sketches": [], "materialized_views": [], "planning_ms": 1.0}


def files(root):
    out = {}
    for folder, _, names in os.walk(root):
        for name in names:
            with open(os.path.join(folder, name), "rb") as f:
                out[os.path.relpath(os.path.join(folder, name), root)] = f.read()
    return out


def document(values, arm=None, exact=None):
    queries = []
    for q, series in values.items():
        answers = []
        for i, v in enumerate(series):
            a = {"time": 60_000 * (i + 1), "series": {"version": "canary"}, "value": v}
            if exact is not None:
                truth = exact[q][i]
                a["exact_plan"] = {"relative_error": abs(v - truth) / truth}
            answers.append(a)
        queries.append({"id": q, "promql": q, "unit": "s", "threshold": None, "plan": PLAN, "answers": answers})
    out = {"use_case": "canary_release", "planner_rev": "r", "queries": queries}
    if arm is not None:
        out["arm"] = arm
    return out


EXACT = {"p99_canary": [0.3] * 60 + [0.52] * 40, "p95_canary": [0.2] * 100, "p99_stable": [0.29] * 100,
         "success_rate_canary": [0.999] * 70 + [0.96] * 30}
APPROX = {"p99_canary": [0.31] * 60 + [0.49] * 40, "p95_canary": [0.21] * 100, "p99_stable": [0.28] * 100,
          "success_rate_canary": [0.998] * 70 + [0.94] * 30}
SPEC = {"use_case": "canary_release", "metrics": [], "queries": []}


class SweepTest(unittest.TestCase):
    def test_multipliers_of_one_write_what_run_use_case_writes(self):
        case = USE_CASES["4"]
        exact = document(EXACT)
        approx = document(APPROX, {"max_error": 0.01, "failure_probability": 0.01}, EXACT)
        approx.update(harness_version="0.1.0+c", machine={"logical_cores": 4})
        with tempfile.TemporaryDirectory() as swept, tempfile.TemporaryDirectory() as plain:
            written = sweep(swept, case, exact, approx, ARM, 1, (bounds.PLAIN,), [(1.0, 1.0), (0.8, 2.0)], SPEC)
            write_arm(plain, case, "uc4", ARM, exact, approx, 1, bounds.PLAIN, None, SPEC)
            self.assertEqual([w["run_id"] for w in written], [RUN, f"{RUN}-threshold0.8x-count2x"])
            run = os.path.join("runs", RUN)
            self.assertEqual(files(os.path.join(swept, run)), files(os.path.join(plain, run)))
            entries = {e["run_id"]: e for e in read_index(swept)}
            self.assertEqual(entries[RUN], read_index(plain)[0])
            changed = entries[f"{RUN}-threshold0.8x-count2x"]["details"]
            self.assertEqual(changed["rule_parameters"]["tolerance"], 1.08)
            self.assertEqual(changed["rule_multipliers"], {"threshold": 0.8, "count": 2.0})
            self.assertEqual((changed["harness_version"], changed["machine"]), ("0.1.0+c", {"logical_cores": 4}))
            table = agreement_table(swept, written)
        self.assertEqual({r["rule"] for r in table}, set(case["signals"]("p99_canary")) | {"argo_rollouts", "keptn"})
        at = {(r["rule"], r["threshold"]): r["agreement"] for r in table}
        self.assertLess(at[("cloudwatch", 1.0)], 1.0)
        self.assertEqual(at[("cloudwatch", 0.8)], 1.0)
        self.assertIn("threshold x0.8", grid_text(table, [1.0, 0.8], [1.0, 2.0]))

    def test_suffix(self):
        self.assertEqual(parameter_suffix(1.0, 1.0), "")
        self.assertEqual(parameter_suffix(1.25, 0.5), "-threshold1.25x-count0.5x")


if __name__ == "__main__":
    unittest.main()
