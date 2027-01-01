"""comparison.py against small HTTP servers standing in for the systems."""
import http.server
import json
import math
import os
import tempfile
import threading
import time
import unittest
from unittest import mock


def serve(answers):
    """A query API that answers each query text with (status, plan header, body)."""

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            status, execution, body = answers[self.path.split("query=")[1].split("&")[0]]
            self.send_response(status)
            self.send_header("x-asap-execution", execution)
            # The answer "cut" promises more bytes than it has.
            self.send_header("Content-Length", str(len(body) + (body == b"cut")))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return f"http://127.0.0.1:{server.server_port}"


def vector(*series):
    return json.dumps({"data": {"resultType": "vector", "result": [
        {"metric": {"job": job}, "value": [0, value]} for job, value in series]}}).encode()


ANSWERS = {"up": (200, "plan", vector(("a", "1.1"), ("b", "2"))),
           "gone": (422, "refused", b""), "none": (200, "plan", vector()),
           "other": (200, "forwarded", vector(("a", "1"))),
           "cut": (200, "plan", b"cut"), "text": (200, "plan", b"<html>"),
           "null": (200, "plan", b'{"data": null}')}
os.environ |= {"ASAPDB_URL": serve(ANSWERS), "COMPARED_URL": serve(ANSWERS),
               "COMPARED_NAME": "prometheus"}
import comparison  # noqa: E402  (reads its settings when imported)


def ask(query, system="AsapDB"):
    return comparison.read(*comparison.ask(system, query, 0, None))


def metric(lines, name):
    """{labels: value} of the metric `name` in Prometheus text lines."""
    return {line[len(name):].rsplit(" ", 1)[0]: float(line.rsplit(" ", 1)[1])
            for line in lines if line.startswith(name + "{")}


class Comparison(unittest.TestCase):
    def test_a_request_is_classified_by_its_answer(self):
        outcome, seconds, answer = ask("up")
        self.assertEqual((outcome, answer),
                         ("answered", {"job=a": {0.0: 1.1}, "job=b": {0.0: 2.0}}))
        self.assertGreater(seconds, 0)
        self.assertEqual(ask("gone")[0], "refused")
        self.assertEqual(ask("none")[0], "empty")
        self.assertEqual(ask("other")[0], "forwarded")
        self.assertEqual(ask("other", "Prometheus")[0], "answered")

    def test_a_broken_answer_is_a_failed_request(self):
        for query in "cut", "text", "null":
            self.assertEqual(ask(query)[0], "failed", query)

    def test_a_failure_replaces_the_last_error_and_counters_start_at_zero(self):
        comparison.start_at_zero("Q1")
        failed = '{system="AsapDB",query="Q1",outcome="failed"}'
        name = "comparison_requests_total"
        comparison.record("Q1", comparison.ask_both("up", 0, None, "AsapDB"))
        lines = comparison.metrics([]).splitlines()
        self.assertEqual(metric(lines, name)[failed], 0)
        self.assertEqual(len(metric(lines, "comparison_relative_error")), 2)
        comparison.record("Q1", comparison.ask_both("text", 0, None, "Prometheus"))
        lines = comparison.metrics([]).splitlines()
        self.assertEqual(metric(lines, name)[failed], 1)
        self.assertEqual(metric(lines, "comparison_relative_error"), {})

    def test_parsing_one_answer_does_not_count_in_the_other_latency(self):
        arrived = []

        def slow_to_arrive(system, *_):
            time.sleep(0.05 if system == "AsapDB" else 0)
            arrived.append(system)
            return "answered", 0.0, vector()

        def parse(body):
            self.assertEqual(len(arrived), 2)
            return {"data": {"resultType": "vector", "result": []}}

        with mock.patch.object(comparison, "ask", slow_to_arrive), \
                mock.patch.object(comparison.json, "loads", parse):
            results = comparison.ask_both("up", 0, None, "Prometheus")
        self.assertEqual({outcome for outcome, _, _ in results.values()}, {"empty"})

    def test_errors_are_relative_to_the_compared_system(self):
        lines = comparison.compare("Q1", {"job=a": {0: 1.1}, "job=b": {0: 2.0}},
                                   {"job=a": {0: 1.0}, "job=b": {0: 2.0}, "job=c": {0: 3.0}})
        errors = metric(lines, "comparison_relative_error")
        self.assertAlmostEqual(errors['{query="Q1",over="max"}'], 0.1)
        self.assertAlmostEqual(errors['{query="Q1",over="mean"}'], 0.05)
        self.assertEqual(metric(lines, "comparison_unmatched_series"), {'{query="Q1"}': 1})
        self.assertEqual(metric(lines, "comparison_unmatched_points"), {'{query="Q1"}': 0})

    def test_points_missing_from_a_range_answer_are_counted(self):
        lines = comparison.compare("Q1", {"job=a": {0: 1.0, 15: 1.0}},
                                   {"job=a": {0: 1.0, 30: 1.0, 45: 1.0}})
        self.assertEqual(metric(lines, "comparison_unmatched_points"), {'{query="Q1"}': 3})

    def test_disk_use_counts_blocks_of_nested_files(self):
        with tempfile.TemporaryDirectory() as folder:
            os.mkdir(f"{folder}/wal")
            for name in "a", "wal/b":
                with open(f"{folder}/{name}", "wb") as file:
                    file.write(os.urandom(100_000))
                    os.fsync(file.fileno())
            with open(f"{folder}/sparse", "wb") as file:
                file.truncate(10**9)
            self.assertGreaterEqual(comparison.disk_bytes(folder), 200_000)
            self.assertLess(comparison.disk_bytes(folder), 10**6)

    def test_an_error_without_bound_is_infinite(self):
        inf = math.inf
        for ours, theirs in (1, 0), (5, inf), (inf, 5), (inf, -inf), (math.nan, 1), (1, math.nan):
            self.assertEqual(comparison.relative_error(ours, theirs), inf, (ours, theirs))
        for value in 0.0, 2.0, inf, math.nan:
            self.assertEqual(comparison.relative_error(value, value), 0)


if __name__ == "__main__":
    unittest.main()
