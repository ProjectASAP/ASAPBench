import json
import os
import shutil
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import clickhouse_baselines as cb  # noqa: E402

REPO = os.path.dirname(HERE)
SUITES = os.path.join(REPO, "suites")


def run_directory(suite):
    """A run directory holding `suite`'s workloads, as plan-suite.sh copies them."""
    run = tempfile.mkdtemp()
    os.makedirs(os.path.join(run, "workloads"))
    for name in sorted(os.listdir(os.path.join(SUITES, suite))):
        if name.endswith(".workload.json"):
            shutil.copy(os.path.join(SUITES, suite, name),
                        os.path.join(run, "workloads", name.replace(".workload.json", ".json")))
    return run


def read(path):
    with open(path) as file:
        return json.load(file)


class ParseTests(unittest.TestCase):
    def test_showcase_shapes(self):
        shape = cb.parse_query("sum by (job) (rate(requests_total[1m]))")
        self.assertEqual((shape.outer, shape.by, shape.inner, shape.metric, shape.range_ms),
                         ("sum", ["job"], "rate", "requests_total", 60_000))
        shape = cb.parse_query("quantile_over_time(0.99, latency[1h])")
        self.assertEqual((shape.outer, shape.inner, shape.level, shape.range_ms),
                         (None, "quantile", 0.99, 3_600_000))
        shape = cb.parse_query("avg by (job) (quantile_over_time(0.9, latency[1m]))")
        self.assertEqual((shape.outer, shape.by, shape.inner, shape.level), ("avg", ["job"], "quantile", 0.9))
        self.assertEqual(cb.parse_query("max_over_time(latency[1m])").inner, "max")
        self.assertEqual(cb.parse_query("sum by (job) (count_over_time(latency[1m]))").inner, "count")

    def test_unknown_shape_has_no_rule(self):
        for text in ["topk(5, latency)", "irate(x[1m])", "sum without (job) (rate(x[1m]))",
                     "quantile_over_time(1.5, latency[1m])", "latency"]:
            with self.assertRaises(cb.NoRule, msg=text):
                cb.parse_query(text)

    def test_bucket_is_gcd_of_window_and_interval(self):
        self.assertEqual(cb.bucket_ms(60_000, 10_000), 10_000)
        self.assertEqual(cb.bucket_ms(3_600_000, 60_000), 60_000)
        self.assertEqual(cb.bucket_ms(90_000, 60_000), 30_000)


class GenerateTests(unittest.TestCase):
    def setUp(self):
        self.run = run_directory("showcase-1m")
        cb.generate(self.run)

    def tearDown(self):
        shutil.rmtree(self.run)

    def variant(self, name):
        return os.path.join(self.run, "plans", name)

    def test_five_variants_with_their_flags(self):
        self.assertEqual(sorted(os.listdir(os.path.join(self.run, "plans"))), sorted(cb.VARIANTS))
        for name, approximate in cb.VARIANTS.items():
            self.assertEqual(read(os.path.join(self.variant(name), "variant.json")),
                             {"substitutions_allowed": approximate})

    def test_every_workload_has_a_plan_or_a_no_plan(self):
        workloads = sorted(n[:-5] for n in os.listdir(os.path.join(self.run, "workloads")))
        for name in cb.VARIANTS:
            files = os.listdir(self.variant(name))
            for workload in workloads:
                has = [f"{workload}.plan.json" in files, f"{workload}.no-plan.json" in files]
                self.assertEqual(sum(has), 1, (name, workload, files))

    def test_exact_variants_plan_every_workload(self):
        for name in ["clickhouse.native", "clickhouse.hand-mv"]:
            self.assertFalse([f for f in os.listdir(self.variant(name)) if f.endswith(".no-plan.json")], name)

    def test_sketch_variants_skip_workloads_without_a_quantile(self):
        for name in ["clickhouse.sketch-functions", "clickhouse.sketch-functions-dd", "clickhouse.sketch-mv"]:
            planned = sorted(f[:-10] for f in os.listdir(self.variant(name)) if f.endswith(".plan.json"))
            self.assertEqual(planned, ["avg_quantile", "joint", "quantile", "quantile_rank"], name)
            reason = read(os.path.join(self.variant(name), "sum_rate.no-plan.json"))["reason"]
            self.assertIn("no quantile", reason)

    def test_plan_file_answers_the_workload_queries_in_order(self):
        workload = read(os.path.join(self.run, "workloads", "joint.json"))
        plan = read(os.path.join(self.variant("clickhouse.native"), "joint.plan.json"))["clickhouse_hand_written"]
        self.assertEqual([q["query_text"] for q in plan["queries"]],
                         [q["texts"][0]["text"] for q in workload["queries"]])
        self.assertTrue(all(q["step_ms"] == 1 for q in plan["queries"]))
        self.assertEqual(plan["stored_tables"], [])
        self.assertEqual([s["metric"] for s in plan["sources"]], ["latency", "requests_total"])
        self.assertEqual(plan["sources"][0]["label_columns"], ["job", "instance"])

    def test_hand_mv_has_one_view_per_query_and_a_null_source(self):
        plan = read(os.path.join(self.variant("clickhouse.hand-mv"), "joint.plan.json"))["clickhouse_hand_written"]
        views = [s for s in plan["statements"] if s.startswith("CREATE MATERIALIZED VIEW")]
        self.assertEqual(len(views), 5)
        self.assertEqual(len(plan["stored_tables"]), 5)
        self.assertTrue(all("ENGINE = Null" in s for s in plan["statements"] if s.startswith("CREATE TABLE src_")))
        self.assertTrue(all(q["step_ms"] == 10_000 for q in plan["queries"]))
        # q1 and q2 both keep per-series quantile states: no sharing across queries.
        self.assertIn("quantileExactInclusiveState(0.99)", views[0])
        self.assertIn("quantileExactInclusiveState(0.5)", views[1])

    def test_exact_variants_have_no_approximation_and_sketch_variants_name_theirs(self):
        for name in ["clickhouse.native", "clickhouse.hand-mv"]:
            plan = read(os.path.join(self.variant(name), "joint.plan.json"))["clickhouse_hand_written"]
            self.assertTrue(all(q["approximation"] is None for q in plan["queries"]), name)
        for name, function in [("clickhouse.sketch-functions", "quantileTDigest(0.99)"),
                               ("clickhouse.sketch-functions-dd", "quantileDD(0.01, 0.99)"),
                               ("clickhouse.sketch-mv", "quantileTDigestMerge(0.99)")]:
            plan = read(os.path.join(self.variant(name), "joint.plan.json"))["clickhouse_hand_written"]
            approximated = [q["query_text"] for q in plan["queries"] if q["approximation"]]
            self.assertEqual(len(approximated), 3, name)
            self.assertIn(function, plan["queries"][0]["sql"], name)
            self.assertIsNone(plan["queries"][3]["approximation"], name)

    def test_rules_are_named(self):
        plan = read(os.path.join(self.variant("clickhouse.hand-mv"), "sum_rate.plan.json"))["clickhouse_hand_written"]
        self.assertIn("rate", plan["queries"][0]["rule"])
        self.assertTrue(plan["notes"])

    def test_an_existing_variant_is_never_overwritten(self):
        with self.assertRaises(SystemExit):
            cb.generate(self.run)


class OneHourSuite(unittest.TestCase):
    def test_buckets_of_the_hour_suite_are_a_minute(self):
        run = run_directory("showcase-1h")
        try:
            cb.generate(run)
            plan = read(os.path.join(run, "plans", "clickhouse.hand-mv", "joint.plan.json"))["clickhouse_hand_written"]
            self.assertTrue(all(q["step_ms"] == 60_000 for q in plan["queries"]))
            self.assertIn("3600000", plan["queries"][0]["sql"])
        finally:
            shutil.rmtree(run)


if __name__ == "__main__":
    unittest.main()
