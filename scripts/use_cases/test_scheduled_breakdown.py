#!/usr/bin/env python3

import json
import os
import shutil
import subprocess
import tempfile
import unittest

import scheduled_breakdown


def write_zstd(path, rows):
    with open(path + ".plain", "w") as f:
        for row in rows:
            f.write(json.dumps(row) + "\n")
    subprocess.run(["zstd", "-q", "--rm", "-f", path + ".plain", "-o", path], check=True)


def run(directory, name, latencies, outcomes=None, series=None, memory=None, components=None):
    base = os.path.join(directory, name)
    rows = []
    for index, (query, ms) in enumerate(latencies, start=1):
        outcome = (outcomes or {}).get(index, "answered")
        rows.append({"index": index, "query": query, "outcome": outcome, "wall_ns": int(ms * 1e6),
                     "response": {"series": [[{"i": str(i)}, "1"] for i in range((series or {}).get(query, 1))]}})
    write_zstd(base + ".requests.jsonl.zst", rows)
    write_zstd(base + ".server-cpu-by-second.jsonl.zst",
               [{"wall_second": i, "server_memory_bytes": m, **({"component_memory_bytes": c} if c else {})}
                for i, (m, c) in enumerate(zip(memory or [10], components or [None]))])
    with open(base + ".scheduled.json", "w") as f:
        json.dump({"server_cpu_ns_whole_run": 2e9, "server_memory_after": {"lifetime_peak_bytes": None},
                   "writes_before_first_request": {"server_cpu_ns": 1e9, "wall_ns": 3e9}}, f)
    return base


@unittest.skipUnless(shutil.which("zstd"), "needs zstd")
class BreakdownTest(unittest.TestCase):
    def test_totals_and_the_extra_time_by_trait(self):
        with tempfile.TemporaryDirectory() as d:
            queries = os.path.join(d, "queries.jsonl")
            with open(queries, "w") as f:
                for query_id, text in (("wide", "rate(a[5m])"), ("long", "avg_over_time(b[7d])"),
                                       ("plain", "rate(c[1m])")):
                    f.write(json.dumps({"id": query_id, "texts": [{"language": "PromQl", "text": text}]}) + "\n")
            order = ["wide", "long", "plain", "wide", "long", "plain", "plain"]
            reference = run(d, "ref", [(q, 1.0) for q in order], series={"wide": 400})
            system = run(d, "sys", [(q, ms) for q, ms in zip(order, [5, 5, 5, 3, 4, 2, 9])], outcomes={7: "failed"},
                         memory=[30, 50, 40], components=[{"e": 20, "s": 10}, {"e": 45, "s": 5}, {"e": 30, "s": 10}])
            out = os.path.join(d, "out.json")
            scheduled_breakdown.main([out, "--reference", reference, "--run", f"system={system}",
                                      "--queries", queries, "--wide-series", "300"])
            with open(out) as f:
                result = json.load(f)
        totals = result["systems"]["system"]
        self.assertEqual((totals["requests"], totals["answered"], totals["failed"]), (7, 6, 1))
        self.assertEqual(totals["latency_ms"]["max"], 5.0)
        self.assertAlmostEqual(totals["total_latency_all_s"], 0.033)
        self.assertEqual(totals["peak_memory_bytes"], 50)
        self.assertEqual(totals["component_peak_memory_sampled_bytes"], {"e": 45, "s": 10})
        breakdown = result["breakdown"]["system"]
        self.assertEqual(breakdown["first request of its query"]["requests"], 3)
        self.assertAlmostEqual(breakdown["answer has more than 300 series"]["extra_s"], 0.002)
        self.assertAlmostEqual(breakdown["window longer than one day"]["extra_s"], 0.003)
        self.assertAlmostEqual(breakdown["the rest"]["extra_s"], 0.001)
        self.assertEqual(breakdown["failed on the system"], {"queries": 1, "requests": 1, "extra_s": 0.008})

    def test_the_longest_range_of_a_query_is_its_window(self):
        self.assertEqual(scheduled_breakdown.window_ms("rate(a[5m]) / rate(b[2h])"), 7_200_000)
        self.assertEqual(scheduled_breakdown.window_ms("max_over_time((sum(x))[10m:1m])"), 600_000)
        self.assertEqual(scheduled_breakdown.window_ms("sum(x)"), 0)


if __name__ == "__main__":
    unittest.main()
