import contextlib
import csv
import importlib.util
import io
import json
import os
import sys
import tempfile
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import leaderboard_catalog  # noqa: E402

spec = importlib.util.spec_from_file_location("system_leaderboard_data",
                                              os.path.join(HERE, "system-leaderboard-data.py"))
converter = importlib.util.module_from_spec(spec)
spec.loader.exec_module(converter)

SUMMARY_FIELDS = ["workload", "engine", "configuration", "query", "status", "runs", "first_run_wall_seconds",
                  "hot_min_wall_seconds", "hot_median_wall_seconds", "hot_min_engine_seconds",
                  "max_relative_error", "max_missing_groups", "max_extra_groups", "differing_text_cells",
                  "truth_runs_agree", "hot_median_peak_memory_bytes", "cpu_and_memory_source",
                  "hot_median_harness_cpu_seconds"]


def write_json(path, value):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as file:
        json.dump(value, file)


def one_shot_run(directory, rows, results, summary_md=None):
    with open(os.path.join(directory, "one-shot-summary.csv"), "w", newline="") as file:
        writer = csv.DictWriter(file, SUMMARY_FIELDS)
        writer.writeheader()
        for row in rows:
            writer.writerow({field: row.get(field, "") for field in SUMMARY_FIELDS})
    with open(os.path.join(directory, "one-shot-tables.csv"), "w", newline="") as file:
        writer = csv.DictWriter(file, ["engine", "configuration", "load_seconds", "data_size_bytes"])
        writer.writeheader()
    for system, configuration, options in results:
        write_json(os.path.join(directory, "results", system, f"w__{configuration}.one-shot.json"),
                   {"engine": {"id": system}, "configuration": configuration, "workload": "w",
                    "configuration_options": options, "queries": []})
    if summary_md:
        with open(os.path.join(directory, "one-shot-summary.md"), "w") as file:
            file.write(summary_md)


def row(system, configuration, query, seconds, status="ok", error="0"):
    return {"workload": "w", "engine": system, "configuration": configuration, "query": query,
            "status": status, "runs": "3", "hot_min_wall_seconds": seconds if status == "ok" else "",
            "max_relative_error": error, "truth_runs_agree": "true"}


def declared(truth, participants, benchmark="one-shot", workload="w"):
    return {f"{benchmark}/{workload}": {"benchmark": benchmark, "workload": workload, "truth": truth,
                                        "truth_description": f"{truth}'s answers", "participants": participants}}


class OneShotTest(unittest.TestCase):
    def test_mode_reference_and_truth_come_from_the_query_set(self):
        with tempfile.TemporaryDirectory() as run:
            one_shot_run(run, [row("a", "exact", "1", "2"), row("b", "exact", "1", "1"),
                               row("b", "fast", "1", "0.5", error="0.1")],
                         [("a", "exact", {}), ("b", "exact", {}), ("b", "fast", {})])
            query_sets = declared("a/exact", {"a/exact": {"mode": "exact"}, "b/exact": {"mode": "exact"},
                                              "b/fast": {"mode": "approximate", "reference": "a/exact"}})
            records = {r["system"] + "/" + r["configuration"]: r for r in converter.one_shot(run, query_sets)}
        self.assertEqual(records["b/fast"]["baseline"], "a/exact")
        self.assertEqual(records["b/fast"]["mode"], "approximate")
        self.assertEqual(records["b/fast"]["error_reference"], "a/exact's answers")
        self.assertAlmostEqual(records["b/fast"]["speedup_over_baseline"], 4.0)
        self.assertIsNone(records["a/exact"]["baseline"])

    def test_the_generated_query_set_compares_with_the_own_exact_else_the_truth(self):
        with tempfile.TemporaryDirectory() as run:
            one_shot_run(run, [row("duckdb", "exact", "1", "1"), row("pilotdb", "p", "1", "0.5"),
                               row("druid", "exact", "1", "1"), row("druid", "defaults", "1", "1")],
                         [("duckdb", "exact", {}), ("pilotdb", "p", {}), ("druid", "exact", {}),
                          ("druid", "defaults", {})])
            _, query_sets = leaderboard_catalog.one_shot_catalog(run, "duckdb/exact", leaderboard_catalog.load_texts())
        participants = query_sets["one-shot/w"]["participants"]
        self.assertEqual(participants["pilotdb/p"], {"mode": "approximate", "reference": "duckdb/exact"})
        self.assertEqual(participants["druid/defaults"], {"mode": "approximate", "reference": "druid/exact"})
        self.assertEqual(participants["druid/exact"]["mode"], "exact")
        self.assertEqual(query_sets["one-shot/w"]["truth"], "duckdb/exact")

    def test_the_truth_is_read_from_a_report_without_a_declaration(self):
        for line in ("Accuracy against duckdb/exact.",
                     "Accuracy against duckdb/exact. The rows of a query without group columns are matched."):
            with tempfile.TemporaryDirectory() as run:
                with open(os.path.join(run, "one-shot-summary.md"), "w") as file:
                    file.write(f"# Report\n\n{line}\n")
                self.assertEqual(converter.summary_truth(run), "duckdb/exact")

    def test_cpu_per_query_only_where_the_harness_measured_the_engine_s_process(self):
        with tempfile.TemporaryDirectory() as run:
            measured = {**row("duckdb", "exact", "1", "1"), "cpu_and_memory_source": "the engine's process",
                        "hot_median_harness_cpu_seconds": "0.25"}
            server = {**row("clickhouse", "exact", "1", "1"), "hot_median_harness_cpu_seconds": "0.01"}
            one_shot_run(run, [measured, server], [("duckdb", "exact", {}), ("clickhouse", "exact", {})])
            records = {r["system"]: r for r in converter.one_shot(run, {})}
        self.assertAlmostEqual(records["duckdb"]["queries"][0]["cpu_seconds"], 0.25)
        self.assertIsNone(records["clickhouse"]["queries"][0]["cpu_seconds"])

    def test_pending_measurements_are_left_out_and_so_is_a_speedup_over_a_pending_reference(self):
        with tempfile.TemporaryDirectory() as run:
            one_shot_run(run, [row("duckdb", "exact", "1", "1"), row("pilotdb", "p", "1", "0.5", error="0.2")],
                         [("duckdb", "exact", {}), ("pilotdb", "p", {})])
            query_sets = declared("duckdb/exact", {
                "duckdb/exact": {"mode": "exact", "pending": ["time"]},
                "pilotdb/p": {"mode": "approximate", "reference": "duckdb/exact"}})
            records = {r["system"]: r for r in converter.one_shot(run, query_sets)}
            converter.withhold_pending(list(records.values()), query_sets)
        self.assertEqual(records["duckdb"]["pending"], ["time"])
        self.assertIsNone(records["duckdb"]["geomean_hot_seconds"])
        self.assertIsNone(records["duckdb"]["queries"][0]["hot_min_seconds"])
        self.assertIsNone(records["pilotdb"]["speedup_over_baseline"])
        self.assertAlmostEqual(records["pilotdb"]["geomean_hot_seconds"], 0.5)
        self.assertAlmostEqual(records["pilotdb"]["max_relative_error"], 0.2)


def periodic_run(run_id, use_case, details):
    return {"run_id": run_id, "use_case": use_case, "start": 0, "end": 1, "details": details}


def system(median_ms, peaks, cpu=1.0):
    return {"median query ms": median_ms, "p99 query ms": median_ms * 2, "cpu seconds": cpu,
            "per instance": [{"peak resident bytes": p, "insert samples per second": 10.0, "disk bytes": 5}
                             for p in peaks]}


class PeriodicTest(unittest.TestCase):
    def test_reference_and_arm_come_from_the_run_and_latency_per_query_from_its_rows(self):
        details = {"reference": "Ref", "candidate": "Cand", "arm_name": "raw-x",
                   "systems": {"Ref": system(2.0, [100]), "Cand": system(1.0, [30, 50])},
                   "promql": {"q1": "sum(x)", "q2": "max(x)"}, "unsupported": {},
                   "max_relative_error": {"q1": 0.1}, "reference_vs_truth": {"q1": {"max relative error": 0.0}},
                   "fidelity": {"rule": {"agreement": 0.9}}}
        with tempfile.TemporaryDirectory() as runs:
            write_json(os.path.join(runs, "index.json"), [periodic_run("uc-systems-speed2-whatever-trial2", "uc",
                                                                       details)])
            write_json(os.path.join(runs, "uc-systems-speed2-whatever-trial2", "low_level.json"), [
                {"metric": "query_latency", "unit": "s", "value": 0.004, "labels": {"arm": "approx", "query": "q1"}},
                {"metric": "query_latency", "unit": "s", "value": 0.002, "labels": {"arm": "approx", "query": "q1"}},
                {"metric": "query_latency", "unit": "s", "value": 0.010, "labels": {"arm": "exact", "query": "q1"}},
            ])
            index = os.path.join(runs, "index.json")
            _, query_sets = leaderboard_catalog.use_case_catalog(index, leaderboard_catalog.load_texts())
            records = {r["system"]: r for r in converter.periodic(index, query_sets)}
        self.assertEqual(records["Ref"]["configuration"], "exact")
        self.assertEqual(records["Ref"]["mode"], "exact")
        self.assertEqual(records["Cand"]["configuration"], "raw-x")
        self.assertEqual(records["Cand"]["baseline"], "Ref/exact")
        self.assertEqual(records["Cand"]["peak_memory_bytes"], 80)
        self.assertEqual(records["Cand"]["largest_instance_peak_memory_bytes"], 50)
        self.assertEqual(records["Cand"]["instances"], 2)
        by_query = {q["query"]: q for q in records["Cand"]["queries"]}
        self.assertAlmostEqual(by_query["q1"]["median_query_ms"], 3.0)
        self.assertIsNone(by_query["q2"]["median_query_ms"])
        self.assertAlmostEqual({q["query"]: q for q in records["Ref"]["queries"]}["q1"]["median_query_ms"], 10.0)
        self.assertEqual(records["Cand"]["decision_agreement"], {"rule": 0.9})
        self.assertEqual(query_sets["periodic/uc"]["queries"], ["q1", "q2"])
        self.assertEqual(query_sets["periodic/uc"]["truth"], "planeval")

    def test_an_older_run_names_its_arm_in_the_run_id(self):
        run = periodic_run("uc4-systems-speed1.5-noraw-eps0.01-trial2", "uc", {})
        self.assertEqual(leaderboard_catalog.arm_name(run), "noraw-eps0.01")
        run = periodic_run("uc4-systems-bulk-noraw-ignore-eps0.01", "uc", {})
        self.assertEqual(leaderboard_catalog.arm_name(run), "noraw-ignore-eps0.01")


def spec_summary(arm, per_query, candidate_instances):
    return {
        "spec": "/x/js_one.json", "use_case": "promql_workload", "machine": None, "write mode": "bulk",
        "ASAPQuery-backend deployment": {"raw_data_retained": True, "raw store": "VictoriaMetrics v1",
                                         "accuracy requirement": {"max_error": 0.01, "failure_probability": 0.01}},
        "systems": {"VictoriaMetrics": {"median query ms": 1.0, "cpu seconds": 5.0, "peak resident bytes": 9},
                    "ASAPQuery-backend": {"median query ms": 2.0, "cpu seconds": 50.0,
                                          "per instance": candidate_instances}},
        "per query": per_query,
    }


class SpecTest(unittest.TestCase):
    def test_both_systems_become_records_with_errors_against_the_reference(self):
        per_query = {
            "q1": {"promql": "sum(x)", "VictoriaMetrics": {"evaluations": 3},
                   "ASAPQuery-backend": {"supported": True, "plan": "exact",
                                         "answers against VictoriaMetrics": {"max relative error": 0.25}}},
            "q2": {"promql": "y", "VictoriaMetrics": {"evaluations": 3},
                   "ASAPQuery-backend": {"supported": False, "reason": "no valid candidate"}},
        }
        instances = [{"queries": ["q1"], "median query ms": 4.0, "peak resident bytes": 7}]
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "raw-eps0.01-summary.json")
            write_json(path, spec_summary("raw-eps0.01", per_query, instances))
            catalog, query_sets = leaderboard_catalog.spec_catalog([path], leaderboard_catalog.load_texts())
            records = {r["system"]: r for r in converter.spec([path], query_sets)}
        backend, reference = records["ASAPQuery-backend"], records["VictoriaMetrics"]
        self.assertEqual(backend["workload"], "js_one")
        self.assertEqual(backend["configuration"], "raw-eps0.01")
        self.assertEqual(backend["baseline"], "VictoriaMetrics/exact")
        self.assertEqual(backend["error_reference"], "VictoriaMetrics's answers")
        self.assertEqual(query_sets["periodic/js_one"]["participants"]["ASAPQuery-backend/raw-eps0.01"],
                         {"mode": "approximate", "reference": "VictoriaMetrics/exact"})
        self.assertEqual(backend["answered_count"], 1)
        by_query = {q["query"]: q for q in backend["queries"]}
        self.assertEqual(by_query["q1"]["max_relative_error"], 0.25)
        self.assertEqual(by_query["q1"]["median_query_ms"], 4.0)
        self.assertEqual(by_query["q2"]["status"], "unsupported")
        self.assertEqual(reference["mode"], "exact")
        self.assertIsNone(reference["max_relative_error"])
        self.assertIn("raw store (VictoriaMetrics v1)",
                      catalog["configurations"]["ASAPQuery-backend/raw-eps0.01"]["description"])


class CatalogTest(unittest.TestCase):
    def test_wildcards_fill_in_the_options(self):
        texts = {"configurations": {"pilotdb/*": {"name": "e {relative_error}", "description": "{missing}"}}}
        self.assertEqual(leaderboard_catalog.entry(texts, "configurations", "pilotdb/x", {"relative_error": 0.05}),
                         {"name": "e 0.05", "description": "{missing}"})

    def test_a_sidecar_is_merged_participant_by_participant(self):
        with tempfile.TemporaryDirectory() as directory:
            leaderboard_catalog.write_sidecar(directory, {"systems": {"a": {"name": "A"}}},
                                              declared("a/exact", {"a/exact": {"mode": "exact"}}))
            leaderboard_catalog.write_sidecar(directory, {"systems": {"b": {"name": "B"}}},
                                              declared("a/exact", {"b/x": {"mode": "approximate",
                                                                           "reference": "a/exact"}}))
            leaderboard_catalog.mark_pending(directory, "one-shot/w", ["b/x"], ["cpu"], "old run")
            sidecar = leaderboard_catalog.read_sidecar(directory)
        self.assertEqual(set(sidecar["catalog"]["systems"]), {"a", "b"})
        participants = sidecar["query_sets"]["one-shot/w"]["participants"]
        self.assertEqual(set(participants), {"a/exact", "b/x"})
        self.assertEqual(participants["b/x"], {"mode": "approximate", "reference": "a/exact", "pending": ["cpu"]})
        self.assertEqual(sidecar["query_sets"]["one-shot/w"]["pending_reason"], "old run")

    def test_the_converter_writes_the_merged_catalog_beside_the_records(self):
        with tempfile.TemporaryDirectory() as data, tempfile.TemporaryDirectory() as out:
            directory = os.path.join(data, "spec", "js")
            os.makedirs(directory)
            write_json(os.path.join(directory, "noraw-summary.json"), spec_summary("noraw", {}, []))
            leaderboard_catalog.write_sidecar(directory, *leaderboard_catalog.spec_catalog(
                [os.path.join(directory, "noraw-summary.json")], leaderboard_catalog.load_texts()))
            leaderboard_catalog.write_sidecar(directory, {"workloads": {"js_one": {"name": "Private"}}})
            argv = ["x", "--data", data, "--output", os.path.join(out, "all.jsonl")]
            with mock.patch.object(sys, "argv", argv), contextlib.redirect_stdout(io.StringIO()):
                converter.main()
            with open(os.path.join(out, "catalog.json")) as file:
                catalog = json.load(file)
            with open(os.path.join(out, "all.jsonl")) as file:
                records = [json.loads(line) for line in file]
        self.assertEqual(catalog["workloads"]["js_one"]["name"], "Private")
        self.assertEqual({r["configuration"] for r in records}, {"exact", "noraw"})
        self.assertIn("periodic/js_one", catalog["query_sets"])


if __name__ == "__main__":
    unittest.main()
