#!/usr/bin/env python3

import json
import os
import tempfile
import unittest

import inject_errors
from approx_rows import read_index
from cases import uc4_canary_release
from inject_errors import (HIGH, LOW, RANDOM, Windows, approx_document, first_changes, inject, injections_of,
                           rank_distance, shifted_by_rank, write_injected)
from run_use_case import USE_CASES

WINDOW = [float(v) for v in range(100)]


class RankShiftTest(unittest.TestCase):
    def test_moves_the_answer_by_the_error_in_ranks(self):
        self.assertEqual(shifted_by_rank(WINDOW, 50.0, 0.05), 56.0)
        self.assertEqual(shifted_by_rank(WINDOW, 50.0, -0.05), 44.0)
        self.assertEqual(rank_distance(WINDOW, 50.0, 56.0), 0.05)
        self.assertEqual(rank_distance(WINDOW, 50.0, 44.0), 0.05)

    def test_an_answer_between_samples_moves_from_its_neighbours(self):
        self.assertEqual(shifted_by_rank(WINDOW, 50.5, 0.02), 53.0)
        self.assertEqual(rank_distance(WINDOW, 50.5, 53.0), 0.02)

    def test_less_than_one_sample_keeps_the_answer(self):
        self.assertEqual(shifted_by_rank(WINDOW, 50.0, 0.009), 50.0)
        self.assertEqual(shifted_by_rank(WINDOW, 50.0, 0.0), 50.0)

    def test_stops_at_the_smallest_and_largest_sample(self):
        self.assertEqual(shifted_by_rank(WINDOW, 99.0 * 0.99, 1.0), 99.0)
        self.assertEqual(shifted_by_rank(WINDOW, 1.0, -0.5), 0.0)


def answers(values, start=60_000):
    return [{"time": start + i * 60_000, "series": {"version": "canary"}, "value": v} for i, v in enumerate(values)]


def exact_document():
    queries = {"p99_canary": [0.3] * 70 + [0.45] * 30, "p95_canary": [0.2] * 100,
               "p99_stable": [0.29] * 100, "success_rate_canary": [0.999] * 80 + [0.98] * 20}
    return {"use_case": "canary_release", "planner_rev": "r",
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
        values, ranks = inject(exact, self.windows(), injections)
        for k in range(len(injections)):
            for q in exact["queries"]:
                self.assertEqual(list(values[k][q["id"]]), [a["value"] for a in q["answers"]])
            self.assertEqual(set(ranks[k]["p99_canary"]), {0.0})

    def test_shapes_and_seeds(self):
        exact = exact_document()
        injections = injections_of([0.1], (HIGH, LOW, RANDOM), 2)
        self.assertEqual(injections, [(0.1, HIGH, None), (0.1, LOW, None), (0.1, RANDOM, 1), (0.1, RANDOM, 2)])
        values, ranks = inject(exact, self.windows(), injections)
        rate = [a["value"] for a in exact["queries"][3]["answers"]]
        self.assertEqual(list(values[0]["success_rate_canary"]), [v * 1.1 for v in rate])
        self.assertEqual(list(values[1]["success_rate_canary"]), [v * 0.9 for v in rate])
        for k in (2, 3):
            self.assertTrue(all(abs(v / e - 1) <= 0.1 for v, e in zip(values[k]["success_rate_canary"], rate)))
            self.assertTrue(all(r <= 0.1 for r in ranks[k]["p99_canary"]))
        self.assertNotEqual(list(values[2]["success_rate_canary"]), list(values[3]["success_rate_canary"]))
        again, _ = inject(exact, self.windows(), injections)
        self.assertEqual(list(again[2]["success_rate_canary"]), list(values[2]["success_rate_canary"]))
        p99 = [a["value"] for a in exact["queries"][0]["answers"]]
        self.assertTrue(all(h > e > low for h, e, low in zip(values[0]["p99_canary"], p99, values[1]["p99_canary"])))

    def test_a_series_without_samples_is_an_error(self):
        exact = exact_document()
        exact["queries"][0]["answers"][0]["series"] = {"version": "stable"}
        with self.assertRaises(ValueError):
            inject(exact, self.windows(), injections_of([0.1], (HIGH,), 1))


class WriteTest(unittest.TestCase):
    def run_size(self, size, shape):
        exact = exact_document()
        injections = injections_of([size], (shape,), 1)
        values, ranks = inject(exact, InjectTest.windows(self), injections)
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

    def test_a_large_error_changes_a_decision(self):
        run_id, fidelity, entry = self.run_size(0.5, LOW)
        self.assertEqual(run_id, "uc4-inject-low-0.5")
        self.assertLess(fidelity["argo_rollouts"]["agreement"], 1.0)
        self.assertEqual(entry["details"]["arm"]["shape"], LOW)


class FirstChangesTest(unittest.TestCase):
    def test_smallest_size_with_any_disagreement(self):
        table = [{"signal": "a", "shape": RANDOM, "size": s, "agreement": g}
                 for s, g in ((0.01, 1.0), (0.1, 0.9), (0.05, 0.95))]
        table += [{"signal": "a", "shape": HIGH, "size": 0.5, "agreement": 1.0}]
        found, text = first_changes(table, [0.01, 0.05, 0.1, 0.5])
        self.assertEqual(found, {("a", RANDOM): 0.05})
        self.assertIn("> 0.5", text)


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


if __name__ == "__main__":
    unittest.main()
