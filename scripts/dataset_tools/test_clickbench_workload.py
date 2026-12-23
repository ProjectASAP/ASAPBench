import json
import os
import tempfile
import unittest

import clickbench_workload

CREATE = """CREATE TABLE hits
(
    WatchID BIGINT NOT NULL,
    EventTime TIMESTAMP NOT NULL,
    EventDate Date NOT NULL,
    UserID BIGINT NOT NULL,
    URL TEXT NOT NULL
);
"""
QUERIES = {
    "duckdb": ["SELECT COUNT(*) FROM hits;", "SELECT COUNT(DISTINCT UserID) FROM hits;"],
    "clickhouse": ["SELECT count() FROM hits;", "SELECT COUNT(DISTINCT UserID) FROM hits;"],
    "timescaledb": ["SELECT COUNT(*) FROM hits;", "SELECT COUNT(DISTINCT UserID) FROM hits;"],
    "druid": ["SELECT COUNT(*) FROM hits WHERE EventTime > 0;", "SELECT COUNT(DISTINCT UserID) FROM hits;"],
}


class ClickBenchWorkloadTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.checkout = os.path.join(self.dir.name, "ClickBench")
        for engine, queries in QUERIES.items():
            os.makedirs(os.path.join(self.checkout, engine))
            with open(os.path.join(self.checkout, engine, "queries.sql"), "w") as file:
                file.write("\n".join(queries) + "\n\n")
            if engine != "druid":
                with open(os.path.join(self.checkout, engine, "create.sql"), "w") as file:
                    file.write(CREATE)

    def tearDown(self):
        self.dir.cleanup()

    def written(self, *arguments):
        output = os.path.join(self.dir.name, "workloads", "clickbench-hits.json")
        clickbench_workload.main([self.checkout, "--output", output, *arguments])
        with open(output) as file:
            return json.load(file)

    def test_every_query_has_each_dialect_and_only_count_distinct_has_the_approximate_variant(self):
        workload = self.written()
        self.assertEqual(workload["name"], "clickbench-hits")
        self.assertEqual([query["id"] for query in workload["one_shot_queries"]], ["1", "2"])
        first, second = workload["one_shot_queries"]
        self.assertEqual([text["dialect"] for text in first["texts"]], ["DuckDb", "ClickHouse", "PostgreSql", "Druid"])
        self.assertEqual(first["texts"][3]["text"], "SELECT COUNT(*) FROM hits WHERE __time > 0;")
        self.assertNotIn("variants", first)
        self.assertEqual({text["dialect"]: text["text"] for text in second["variants"]["approximate"]}, {
            "ClickHouse": "SELECT uniq(UserID) FROM hits;",
            "PostgreSql": "SELECT distinct_count(approx_count_distinct(UserID)) FROM hits;",
            "Druid": "SELECT APPROX_COUNT_DISTINCT(UserID) FROM hits;",
        })

    def test_tables_load_from_hits_parquet_in_each_dialect(self):
        table = self.written("--duckdb-program", "/opt/duckdb/duckdb")["tables"][0]
        self.assertEqual(table["file_name"], "hits.parquet")
        self.assertEqual([load["dialect"] for load in table["load_statements"]],
                         ["DuckDb", "ClickHouse", "PostgreSql", "Druid"])
        self.assertTrue(table["load_statements"][0]["statements"][0].startswith("CREATE TABLE hits"))
        copy = [statement for statement in table["load_statements"][2]["statements"] if statement.startswith("\\copy")]
        self.assertEqual(len(copy), 1)
        self.assertIn("PROGRAM '/opt/duckdb/duckdb -c", copy[0])
        druid = table["load_statements"][3]["statements"][0]
        self.assertIn('MILLIS_TO_TIMESTAMP("EventTime" * 1000) AS __time', druid)
        self.assertIn('"URL" VARCHAR', druid)

    def test_a_missing_file_or_queries_of_different_lengths_stop_it(self):
        with open(os.path.join(self.checkout, "druid", "queries.sql"), "a") as file:
            file.write("SELECT 1;\n")
        with self.assertRaises(SystemExit):
            self.written()
        os.remove(os.path.join(self.checkout, "duckdb", "create.sql"))
        with self.assertRaises(SystemExit) as stopped:
            self.written()
        self.assertIn("no duckdb/create.sql", str(stopped.exception))

    def test_timescaledb_settings_are_written(self):
        self.assertIn("'1GB'", json.dumps(self.written()))
        try:
            text = json.dumps(self.written("--parameter", "timescaledb_work_mem=2GB"))
        finally:
            clickbench_workload.named_parameters.use(
                clickbench_workload.SETTINGS, clickbench_workload.EXPERIMENT_PARAMETERS, {})
        self.assertIn("SET work_mem TO '2GB'", text)
        self.assertNotIn("1GB", text)
        self.assertEqual(os.listdir(os.path.join(self.dir.name, "workloads")), ["clickbench-hits.json"])


if __name__ == "__main__":
    unittest.main()
