#!/usr/bin/env python3

import json
import math
import os
import random
import tempfile
import unittest
from contextlib import redirect_stderr
from io import StringIO

import inject_errors
import rules
import topk_set
from approx_rows import read_index
from cases import uc4_canary_release
from inject_errors import (HIGH, LEGEND, LOW, RANDOM, Windows, approx_document, first_changes, flagged_queries, inject,
                           injections_of, not_in_table, queries_of_signals, rank_distance, reached_rows,
                           shifted_by_rank, write_injected)
from apply_rules import USE_CASES

WINDOW = [float(v) for v in range(100)]


class RankShiftTest(unittest.TestCase):
    def test_moves_the_answer_by_the_error_in_ranks(self):
        self.assertEqual(shifted_by_rank(WINDOW, 50.0, 0.05), (56.0, False))
        self.assertEqual(shifted_by_rank(WINDOW, 50.0, -0.05), (44.0, False))
        self.assertEqual(rank_distance(WINDOW, 50.0, 56.0), 0.05)
        self.assertEqual(rank_distance(WINDOW, 50.0, 44.0), 0.05)

    def test_an_answer_between_samples_moves_from_its_neighbours(self):
        self.assertEqual(shifted_by_rank(WINDOW, 50.5, 0.02), (53.0, False))
        self.assertEqual(rank_distance(WINDOW, 50.5, 53.0), 0.02)

    def test_less_than_one_sample_keeps_the_answer(self):
        self.assertEqual(shifted_by_rank(WINDOW, 50.0, 0.009), (50.0, False))
        self.assertEqual(shifted_by_rank(WINDOW, 50.0, 0.0), (50.0, False))

    def test_stops_at_the_smallest_and_largest_sample(self):
        self.assertEqual(shifted_by_rank(WINDOW, 99.0 * 0.99, 1.0), (99.0, True))
        self.assertEqual(shifted_by_rank(WINDOW, 1.0, -0.5), (0.0, True))

    def test_a_p99_answer_moved_up_by_more_than_one_percent_stops_at_the_largest_sample(self):
        self.assertEqual(shifted_by_rank(WINDOW, 97.0, 0.01), (99.0, False))
        self.assertEqual(shifted_by_rank(WINDOW, 97.0, 0.05), (99.0, True))


def answers(values, start=60_000):
    return [{"time": start + i * 60_000, "series": {"version": "canary"}, "value": v} for i, v in enumerate(values)]


def exact_document():
    queries = {"p99_canary": [0.3] * 70 + [0.45] * 30, "p95_canary": [0.2] * 100,
               "p99_stable": [0.29] * 100, "success_rate_canary": [0.999] * 80 + [0.98] * 20}
    return {"use_case": "canary_release", "planner_rev": "r", "harness_version": "0.1.0+c",
            "machine": {"logical_cores": 4},
            "queries": [{"id": q, "promql": q, "unit": "s", "threshold": None, "answers": answers(v)}
                        for q, v in queries.items()]}


def samples():
    return [{"labels": {"__name__": "request_latency", "version": "canary"},
             "times": list(range(0, 6_060_000, 600)), "values": [(i % 100) / 200 for i in range(10_100)]}]


def spec():
    truth = {"statistic": {"quantile": 0.99}, "metric": "request_latency", "matchers": {"version": "canary"}}
    return {"use_case": "canary_release", "metrics": [],
            "queries": [{"id": "p99_canary", "window_ms": 300_000, "truth": truth}]}


class InjectTest(unittest.TestCase):
    def windows(self):
        q = spec()["queries"][0]
        return {"p99_canary": Windows(samples(), q["truth"], q["window_ms"])}

    def test_size_zero_gives_the_exact_answers_in_every_shape(self):
        exact = exact_document()
        injections = injections_of([0.0], (HIGH, LOW, RANDOM), 2)
        values, ranks, reached = inject(exact, self.windows(), injections)
        for k in range(len(injections)):
            for q in exact["queries"]:
                self.assertEqual(list(values[k][q["id"]]), [a["value"] for a in q["answers"]])
                self.assertEqual((reached[k][q["id"]]["max"], reached[k][q["id"]]["not_expressed"],
                                  reached[k][q["id"]]["capped"]), (0.0, 0, 0))
            self.assertEqual(set(ranks[k]["p99_canary"]), {0.0})

    def test_shapes_and_seeds(self):
        exact = exact_document()
        injections = injections_of([0.1], (HIGH, LOW, RANDOM), 2)
        self.assertEqual(injections, [(0.1, HIGH, None), (0.1, LOW, None), (0.1, RANDOM, 1), (0.1, RANDOM, 2)])
        values, ranks, _ = inject(exact, self.windows(), injections)
        rate = [a["value"] for a in exact["queries"][3]["answers"]]
        self.assertEqual(list(values[0]["success_rate_canary"]), [v * 1.1 for v in rate])
        self.assertEqual(list(values[1]["success_rate_canary"]), [v * 0.9 for v in rate])
        for k in (2, 3):
            self.assertTrue(all(abs(v / e - 1) <= 0.1 for v, e in zip(values[k]["success_rate_canary"], rate)))
            self.assertTrue(all(r <= 0.1 for r in ranks[k]["p99_canary"]))
        self.assertNotEqual(list(values[2]["success_rate_canary"]), list(values[3]["success_rate_canary"]))
        again, _, _ = inject(exact, self.windows(), injections)
        self.assertEqual(list(again[2]["success_rate_canary"]), list(values[2]["success_rate_canary"]))
        p99 = [a["value"] for a in exact["queries"][0]["answers"]]
        self.assertTrue(all(h > e > low for h, e, low in zip(values[0]["p99_canary"], p99, values[1]["p99_canary"])))

    def test_a_series_without_samples_is_an_error(self):
        exact = exact_document()
        exact["queries"][0]["answers"][0]["series"] = {"version": "stable"}
        with self.assertRaises(ValueError):
            inject(exact, self.windows(), injections_of([0.1], (HIGH,), 1))

    def test_a_size_under_one_sample_of_the_window_is_not_expressed(self):
        exact = exact_document()
        values, ranks, reached = inject(exact, self.windows(), injections_of([0.001], (HIGH,), 1))
        self.assertEqual(list(values[0]["p99_canary"]), [a["value"] for a in exact["queries"][0]["answers"]])
        self.assertEqual(reached[0]["p99_canary"],
                         {"answers": 100, "not_expressed": 100, "capped": 0, "total": 0.0, "max": 0.0})
        self.assertEqual(reached[0]["success_rate_canary"]["not_expressed"], 0)
        self.assertAlmostEqual(reached[0]["success_rate_canary"]["max"], 0.001)

    def test_a_shift_past_the_largest_sample_is_capped_and_reaches_less(self):
        exact = exact_document()
        _, _, reached = inject(exact, self.windows(), injections_of([0.1], (HIGH, LOW), 1))
        high, low = reached[0]["p99_canary"], reached[1]["p99_canary"]
        self.assertEqual((high["not_expressed"], high["capped"]), (0, 30))
        self.assertLess(high["total"] / high["answers"], low["total"] / low["answers"])
        self.assertEqual((low["capped"], low["max"]), (0, 0.1))

    def test_a_random_draw_under_one_sample_of_the_window_is_not_expressed(self):
        exact = exact_document()
        windows = self.windows()
        values, _, reached = inject(exact, windows, injections_of([0.05], (RANDOM,), 1))
        stream = random.Random(1)
        draws = [stream.uniform(-1.0, 1.0) for _ in exact["queries"][0]["answers"]]
        sizes = [len(windows["p99_canary"].sorted_at(a["time"], a["series"])) for a in exact["queries"][0]["answers"]]
        kept = [n for n, (draw, size) in enumerate(zip(draws, sizes)) if math.floor(abs(0.05 * draw) * size) == 0]
        self.assertGreater(len(kept), 0)
        self.assertEqual(reached[0]["p99_canary"]["not_expressed"], len(kept))
        self.assertTrue(all(values[0]["p99_canary"][n] == exact["queries"][0]["answers"][n]["value"] for n in kept))

    def test_a_relative_error_on_an_answer_of_zero_is_not_expressed(self):
        exact = exact_document()
        exact["queries"][3]["answers"][0]["value"] = 0.0
        values, _, reached = inject(exact, self.windows(), injections_of([0.5], (HIGH,), 1))
        self.assertEqual(values[0]["success_rate_canary"][0], 0.0)
        self.assertEqual(reached[0]["success_rate_canary"]["not_expressed"], 1)
        self.assertAlmostEqual(reached[0]["success_rate_canary"]["max"], 0.5)

    def test_a_negative_exact_answer_is_scored_by_its_magnitude(self):
        self.assertEqual(inject_errors.scalar_error(-4.0, -3.0)["relative_error"], 0.25)

    def test_rows_of_the_error_each_query_reached(self):
        exact = exact_document()
        injections = injections_of([0.1], (HIGH,), 1)
        _, _, reached = inject(exact, self.windows(), injections)
        rows = {r["query"]: r for r in reached_rows("run", injections[0], reached[0], {"p99_canary"})}
        self.assertEqual(set(rows), {q["id"] for q in exact["queries"]})
        self.assertEqual((rows["p99_canary"]["error_metric"], rows["p99_canary"]["answers_capped"]), ("rank", 30))
        self.assertEqual(rows["success_rate_canary"]["error_metric"], "relative")
        self.assertAlmostEqual(rows["success_rate_canary"]["mean_achieved_error"], 0.1)
        self.assertEqual((rows["success_rate_canary"]["shape"], rows["success_rate_canary"]["seed"]), (HIGH, ""))


class WriteTest(unittest.TestCase):
    def run_size(self, size, shape):
        exact = exact_document()
        injections = injections_of([size], (shape,), 1)
        values, ranks, _ = inject(exact, InjectTest.windows(self), injections)
        arm = {"injected_error": size, "shape": shape, "seed": injections[0][2]}
        with tempfile.TemporaryDirectory() as data:
            run_id, fidelity = write_injected(data, USE_CASES["4"], "uc4", exact,
                                              approx_document(exact, values[0], ranks[0], arm), spec())
            (entry,) = read_index(data)
        return run_id, fidelity, entry

    def test_error_zero_agrees_with_every_exact_decision(self):
        run_id, fidelity, entry = self.run_size(0.0, HIGH)
        self.assertEqual(run_id, "uc4-inject-high-0")
        self.assertEqual(set(fidelity), set(uc4_canary_release.RULES))
        self.assertEqual({signal: found["agreement"] for signal, found in fidelity.items()},
                         {signal: 1.0 for signal in uc4_canary_release.RULES})
        self.assertEqual(entry["details"]["max_rank_error"], {"p99_canary": 0.0})
        self.assertEqual(entry["use_case"], "canary_release")
        self.assertNotIn("not_in_injection_table", entry["details"])
        self.assertEqual((entry["details"]["harness_version"], entry["details"]["machine"]),
                         ("0.1.0+c", {"logical_cores": 4}))

    def test_a_large_error_changes_a_decision(self):
        run_id, fidelity, entry = self.run_size(0.5, LOW)
        self.assertEqual(run_id, "uc4-inject-low-0.5")
        self.assertLess(fidelity["argo_rollouts"]["agreement"], 1.0)
        self.assertEqual(entry["details"]["arm"]["shape"], LOW)


class SignalTest(unittest.TestCase):
    def test_each_rule_reads_its_queries(self):
        reads = queries_of_signals(USE_CASES["4"], exact_document()["queries"])
        self.assertEqual(reads["ours"], {"p99_canary", "p99_stable"})
        self.assertEqual(reads["argo_rollouts"], {"success_rate_canary"})
        reached = {"p99_canary": {"capped": 3}, "p99_stable": {"capped": 0}}
        self.assertEqual(flagged_queries(reads["ours"], reached, "capped"), "p99_canary")

    def test_a_top_k_membership_signal_is_left_out_with_its_reason(self):
        fidelity = {"top_clients": {"application": topk_set.APP, "agreement": 1.0},
                    "aws_waf": {"application": rules.APP, "agreement": 0.9}}
        excluded = not_in_table(fidelity)
        self.assertEqual(list(excluded), ["top_clients"])
        self.assertIn("beyond the top 10", excluded["top_clients"])


class FirstChangesTest(unittest.TestCase):
    def test_smallest_size_with_any_disagreement(self):
        table = [{"signal": "a", "shape": RANDOM, "size": s, "agreement": g}
                 for s, g in ((0.01, 1.0), (0.1, 0.9), (0.05, 0.95))]
        table += [{"signal": "a", "shape": HIGH, "size": 0.5, "agreement": 1.0}]
        found, text = first_changes(table, [0.01, 0.05, 0.1, 0.5])
        self.assertEqual(found, {("a", RANDOM): 0.05})
        self.assertIn("> 0.5", text)
        self.assertNotIn(LEGEND, text)

    def test_a_change_at_a_size_a_query_could_not_take_is_marked(self):
        table = [{"signal": "a", "shape": HIGH, "size": 0.001, "agreement": 0.9,
                  "queries_not_expressed": "p99", "queries_capped": ""},
                 {"signal": "a", "shape": HIGH, "size": 0.05, "agreement": 0.8,
                  "queries_not_expressed": "", "queries_capped": "p99"},
                 {"signal": "b", "shape": HIGH, "size": 0.05, "agreement": 1.0,
                  "queries_not_expressed": "", "queries_capped": "p99"},
                 {"signal": "c", "shape": HIGH, "size": 0.05, "agreement": 0.5,
                  "queries_not_expressed": "", "queries_capped": ""}]
        found, text = first_changes(table, [0.001, 0.05])
        self.assertEqual(found, {("a", HIGH): 0.001, ("c", HIGH): 0.05})
        lines = text.splitlines()
        self.assertEqual(lines[1].split()[1:], ["0.001", "n"])
        self.assertEqual(lines[2].split()[1:], [">", "0.05", "c"])
        self.assertEqual(lines[3].split()[1:], ["0.05"])
        self.assertIn(LEGEND, text)


class ReadSamplesTest(unittest.TestCase):
    def test_keeps_the_series_a_quantile_query_reads(self):
        with tempfile.TemporaryDirectory() as tmp:
            samples_path = os.path.join(tmp, "samples.jsonl")
            with open(samples_path, "w") as f:
                for series in samples() + [{"labels": {"__name__": "requests", "code": "200"}, "times": [0],
                                            "values": [1.0]}]:
                    f.write(json.dumps(series) + "\n")
            loaded = inject_errors.read_samples(samples_path, [spec()["queries"][0]["truth"]])
            self.assertEqual(len(loaded), 1)


class SavedAnswersTest(unittest.TestCase):
    def test_it_reads_saved_exact_answers_and_runs_nothing(self):
        stderr = StringIO()
        with redirect_stderr(stderr), self.assertRaises(SystemExit):
            inject_errors.main(["5"])
        self.assertIn("--exact", stderr.getvalue())
        stderr = StringIO()
        with redirect_stderr(stderr), self.assertRaises(SystemExit):
            inject_errors.main(["4", "--exact", "exact.json"])
        self.assertIn("give --samples", stderr.getvalue())
        self.assertIn("approxbench system-bench plan-in-process --workload ", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
