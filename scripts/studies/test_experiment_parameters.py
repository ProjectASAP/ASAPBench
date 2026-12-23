#!/usr/bin/env python3

import glob
import json
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
FAKE = """#!/usr/bin/env python3
import json, os, sys
with open(os.environ["LOG"], "a") as f:
    f.write(json.dumps(sys.argv[1:]) + "\\n")
if "--output" in sys.argv:
    with open(sys.argv[sys.argv.index("--output") + 1], "a") as f:
        f.write("{}\\n")
print(json.dumps({"bench": {"accuracy": {"mean_rank_err": 0.01}}}), flush=True)
print("x, 0 skipped", file=sys.stderr)
"""


class ExperimentParametersTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.dir = self.temporary.name
        self.fake = self.program("asapbench", FAKE)
        self.program("taskset", '#!/bin/bash\nshift 2\nexec "$@"\n')
        self.log = os.path.join(self.dir, "log")

    def tearDown(self):
        self.temporary.cleanup()

    def program(self, name, text):
        path = os.path.join(self.dir, name)
        with open(path, "w") as f:
            f.write(text)
        os.chmod(path, 0o755)
        return path

    def run_script(self, name, *args, **environment):
        if os.path.exists(self.log):
            os.remove(self.log)
        program = "bash" if name.endswith(".sh") else sys.executable
        return subprocess.run(
            [program, os.path.join(HERE, name), *args], cwd=self.dir, capture_output=True, text=True,
            env={**os.environ, "LOG": self.log, "PATH": f"{self.dir}:{os.environ['PATH']}", **environment})

    def commands(self):
        with open(self.log) as f:
            return [json.loads(line) for line in f]

    def used(self, *path):
        with open(os.path.join(self.dir, *path)) as f:
            return json.load(f)["parameters"]

    def value(self, command, flag):
        return command[command.index(flag) + 1]

    def test_help_lists_the_parameters_and_an_unknown_name_is_refused(self):
        for name in ("study_saturation.py", "autosketch_benchmark_time.py", "case_study_tables.py",
                     "export_case_studies.py", "export_autosketch_eval_table.py", "recommend_config.py"):
            with self.subTest(name):
                self.assertIn("cannot be compared", self.run_script(name, "--help").stdout)
                refused = self.run_script(name, "--parameter", "no_such=1")
                self.assertEqual(refused.returncode, 2)
                self.assertIn("no parameter named no_such", refused.stderr)

    def test_the_study_uses_and_records_a_changed_value(self):
        study = ("study_saturation.py", "--asapbench", self.fake, "--phase", "accuracy", "--families", "quantile",
                 "--sketches", "kll-percall", "--alphas", "2", "--n-max", "1e4", "--seeds", "1", "--out", "out")
        self.assertEqual(self.run_script(*study).returncode, 0)
        before = self.commands()
        self.assertEqual({self.value(c, "--pareto-scale") for c in before}, {"1000"})
        self.assertEqual({self.value(c, "--config") for c in before},
                         {"k=25", "k=50", "k=100", "k=200", "k=400", "k=800"})
        used = self.used("out", "parameters-accuracy.json")
        self.assertEqual((used["pareto_scale"], used["seeds"], used["cpu_warmup_seconds"]), (1000, 1, 0))
        changed = ("--parameter", "pareto_scale=500", "--parameter", "kll_configs=k=30,k=60")
        refused = self.run_script(*study, "--resume", *changed)
        self.assertIn("pareto_scale=1000", refused.stderr)
        self.assertNotEqual(refused.returncode, 0)
        self.assertEqual(self.run_script(*study, *changed).returncode, 0)
        self.assertEqual({(self.value(c, "--pareto-scale"), self.value(c, "--config")) for c in self.commands()},
                         {("500", "k=30"), ("500", "k=60")})
        self.assertEqual(self.used("out", "parameters-accuracy.json")["kll_configs"], ["k=30", "k=60"])

    def test_saved_benchmark_times_are_not_mixed_with_other_parameters(self):
        probe = {"sketch": "kll-percall", "params": {"k": 200}, "zipf_s": None, "distinct_keys": None,
                 "tail_index": 2.0}
        with open(os.path.join(self.dir, "result.json"), "w") as f:
            json.dump({"autosketch": {"probed_configs": [probe]}}, f)
        script = ("autosketch_benchmark_time.py", "--asapbench", self.fake, "--out", "times.json", "result.json")
        self.assertEqual(self.run_script(*script, "--parameter", "seed=5").returncode, 0)
        self.assertEqual(self.value(self.commands()[0], "--seed"), "5")
        self.assertEqual(self.used("times.json")["seed"], 5)
        self.assertIn("pass those values", self.run_script(*script).stderr)

    def test_the_case_study_tables_take_changed_values(self):
        self.assertEqual(self.run_script("case_study_tables.py", "--out", "a").returncode, 0)
        self.assertEqual(self.run_script(
            "case_study_tables.py", "--out", "b", "--parameter", "perf_series=20000",
            "--parameter", "sweep_anomaly_statuses=3").returncode, 0)

        def groups(directory):
            with open(os.path.join(self.dir, directory, "perf-base-0.json")) as f:
                return max(r["label_set"]["groups"] for r in json.load(f)["workloads"][0]["rqes"])

        self.assertEqual((groups("a"), groups("b")), (10_000, 20_000))
        self.assertEqual([os.path.basename(p) for p in glob.glob(os.path.join(self.dir, "b", "anomaly-statuses-*"))],
                         ["anomaly-statuses-3.json"])
        self.assertEqual(self.used("a", "parameters.json")["perf_series"], 10_000)
        self.assertEqual(self.used("b", "parameters.json")["perf_series"], 20_000)

    def test_the_evaluation_tables_take_changed_values(self):
        for directory, changed in (("a", []), ("b", ["--parameter", "synthetic_series=20000", "--parameter",
                                                    "http_region_count=8", "--parameter", "target_rank_err=0.02"])):
            self.assertEqual(self.run_script("export_autosketch_eval_table.py", "--synthetic", "--revision", "x",
                                             "--out", directory, *changed).returncode, 0)

        def first(directory):
            with open(os.path.join(self.dir, directory, "synthetic-templates=all-shared=1.json"
                                   .replace("=", ""))) as f:
                workload = json.load(f)["workloads"][0]
            targets = {f["target"] for r in workload["rqes"] for f in r["families"] if f["family"] == "kll"}
            http = workload["schemas"]["http"]
            return http["labels"][0]["cardinality"], http["rate"], targets

        self.assertEqual(first("a"), (4, 2_000_000, {0.01}))
        self.assertEqual(first("b"), (8, 4_000_000, {0.02}))
        self.assertEqual(self.used("b", "parameters.json")["http_region_count"], 8)
        refused = self.run_script("export_autosketch_eval_table.py", "--synthetic", "--out", "c",
                                  "--parameter", "schema_windows=7m")
        self.assertIn("no 7m", refused.stderr)

    def test_the_case_studies_take_changed_values(self):
        self.assertEqual(self.run_script("export_case_studies.py", "a", "--parameter", "long_interval_seconds=900",
                                         "--parameter", "samples_per_second_per_series=100").returncode, 0)
        with open(os.path.join(self.dir, "a", "perf-monitoring.json")) as f:
            rqes = json.load(f)["workloads"][0]["rqes"]
        self.assertEqual((rqes[-1]["interval_secs"], rqes[-1]["label_set"]["arrival_rate_per_sec"]), (900, 1_000_000))
        self.assertEqual(self.used("a", "parameters.json")["long_interval_seconds"], 900)

    def test_the_recommendation_uses_a_changed_target_and_merge_count(self):
        import recommend_config
        row = {"memory_bytes": "8", "insert_cpu_secs": "1", "merge_cpu_secs": "3", "query_cpu_secs": "1"}
        key = ("s", "rows=3 cols=1", "zipf", 1.0, "1")
        changed = {"merge_shards": 4, "target_rank_err": 0.5}
        try:
            self.assertEqual(recommend_config.cost_of({key: row}, key, 1)[2], 3e6 / 15)
            recommend_config.named_parameters.use(
                recommend_config.SETTINGS, recommend_config.EXPERIMENT_PARAMETERS, changed)
            self.assertEqual(recommend_config.cost_of({key: row}, key, 1)[2], 1e6)
            self.assertEqual(recommend_config.default_targets()["target_rank_err"], 0.5)
        finally:
            recommend_config.named_parameters.use(
                recommend_config.SETTINGS, recommend_config.EXPERIMENT_PARAMETERS, {})

    def test_the_shell_scripts_take_environment_variables(self):
        for name, path in (("run_profiles.sh", ("output", "profiles", "parameters.json")),
                           ("export_atomic_costs.sh", ("out", "atomic_costs_parameters.json"))):
            with self.subTest(name):
                self.assertEqual(self.run_script(name, "--asapbench", self.fake).returncode, 0)
                self.assertEqual({self.value(c, "--size") for c in self.commands() if "--size" in c}, {"1000000"})
                self.assertEqual(self.used(*path)["SIZE"], 1_000_000)
                self.assertEqual(self.run_script(name, "--asapbench", self.fake, SIZE="1000", KLL_KS="7",
                                                 KLL_CONFIGS="k=7").returncode, 0)
                runs = [c for c in self.commands() if "--size" in c]
                self.assertEqual({self.value(c, "--size") for c in runs}, {"1000"})
                self.assertEqual({self.value(c, "--config") for c in runs if "kll-percall" in c}, {"k=7"})
                self.assertEqual(self.used(*path)["SIZE"], 1000)

    def test_the_throughput_script_warms_up_once(self):
        for environment, seconds in (({}, "12"), ({"WARMUP_SECONDS": "3"}, "3")):
            ran = self.run_script("run_throughput_fast.sh", "--asapbench", self.fake, "kll", **environment)
            self.assertEqual(ran.returncode, 0, ran.stderr)
            [command] = self.commands()
            self.assertEqual(self.value(command, "--cpu-warmup-seconds"), seconds)
            used = json.loads(next(line for line in ran.stderr.splitlines() if line.startswith("{")))
            self.assertEqual(used["parameters"]["WARMUP_SECONDS"], int(seconds))


if __name__ == "__main__":
    unittest.main()
