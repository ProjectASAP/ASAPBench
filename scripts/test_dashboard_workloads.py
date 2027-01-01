#!/usr/bin/env python3
"""The dashboards' facts for the planner agree with the data and the schedule they describe."""

import json
import re
import unittest
from pathlib import Path

WORKLOADS = Path(__file__).resolve().parent.parent / "workloads"


def schedule_of(path):
    """The query texts, periods and span of a schedule file, whose queries and rules are one line each."""
    text = path.read_text()
    texts = dict(re.findall(r'^  - id: (\S+)\n(?:    .*\n)*?      - \{language: PromQl, text: "(.*)"\}$', text, re.M))
    rules = re.findall(r"^  - \{query: ([^,]+),.*?\bperiod_ms: (\d+)", text, re.M)
    span = re.search(r"^span: \{start_ms: (\d+), duration_ms: (\d+)\}$", text, re.M)
    return texts, {query: int(period) for query, period in rules}, tuple(map(int, span.groups()))


class DashboardWorkloadsTest(unittest.TestCase):
    def test_the_planner_gets_the_schedules_queries_and_the_datas_shape(self):
        for name in ("dashboard", "many-panel-dashboard"):
            with self.subTest(name):
                directory = WORKLOADS / name
                workload = json.loads((directory / f"{name}.json").read_text())
                planner = json.loads((directory / f"{name}.planner.json").read_text())
                texts, periods, span = schedule_of(directory / f"{name}.schedule.yaml")

                self.assertEqual(texts.keys(), periods.keys())
                self.assertEqual(
                    sorted((query["query"], query["demand"]["fixed_interval_at"]["interval"])
                           for query in planner["query_workload"]["repeating_queries"]),
                    sorted((texts[query], period) for query, period in periods.items()))

                facts = planner["data_workload"]
                sources, rows_per_second = {}, 0
                self.assertEqual(span, (workload["start_ms"], workload["duration_ms"]))
                for data in workload["data"]:
                    data, metric = data["description"], data["metric"]
                    self.assertEqual(span, (data["start_ms"], data["duration_ms"]))
                    rows_per_second += data["series_num"] * 1000 / data["sample_interval_ms"]
                    sources[metric] = (data["series_num"], data["sample_interval_ms"],
                                       "counter" if data["counter"] else "gauge",
                                       {label["name"]: label["cardinality"] for label in data["labels"]})
                self.assertEqual(
                    {metric: (source["series_count"], source["sample_interval"], source["metric_type"],
                              source["distinct_values_per_label"]) for metric, source in facts["sources"].items()},
                    sources)
                self.assertEqual(facts["arrival"]["ingesting"]["rows_per_second"], rows_per_second)


if __name__ == "__main__":
    unittest.main()
