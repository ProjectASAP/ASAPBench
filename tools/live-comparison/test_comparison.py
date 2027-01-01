"""comparison.py against small HTTP servers standing in for the systems."""
import http.server
import io
import json
import math
import os
import queue
import tempfile
import threading
import time
import unittest
from unittest import mock


def serve(answers):
    """A query API that answers each query text with (status, plan header, body)."""

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if "endless" in self.path:  # one byte at a time, far beyond any deadline
                self.send_response(200)
                self.end_headers()
                try:
                    while True:
                        self.wfile.write(b" ")
                        time.sleep(0.05)
                except OSError:
                    return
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
           "null": (200, "plan", b'{"data": null}'), "down": (503, "", b""),
           "deep": (200, "plan", b"[" * 100_000),
           "huge": (200, "plan", vector(("a", 10 ** 400)))}
os.environ |= {"ASAPDB_URL": serve(ANSWERS), "COMPARED_URL": serve(ANSWERS),
               "COMPARED_NAME": "prometheus"}
import comparison  # noqa: E402  (reads its settings when imported)


def ask(query, system="AsapDB"):
    return comparison.read(*comparison.ask(system, query, 0, None))


def metric(lines, name):
    """{labels: value} of the metric `name` in Prometheus text lines."""
    return {line[len(name):].rsplit(" ", 1)[0]: float(line.rsplit(" ", 1)[1])
            for line in lines if line.startswith(name + "{")}


INTERVAL_700_MS = 700, 0  # and the phase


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
        for query in "cut", "text", "null", "down", "deep", "huge":
            self.assertEqual(ask(query)[0], "failed", query)

    def test_an_answer_that_never_ends_is_a_failed_request(self):
        outcomes = []
        with mock.patch.object(comparison, "TIMEOUT_S", 0.5):
            request = threading.Thread(daemon=True,
                                       target=lambda: outcomes.append(ask("endless")[0]))
            request.start()
            request.join(5)
        self.assertEqual(outcomes, ["failed"])

    def record(self, system, at, body=None, seconds=0.1, skipped=0, outcome="answered"):
        """Records one reply for "Q1", asked every second."""
        reply = (outcome, seconds, body) if body else ("failed", None, None)
        comparison.record(system, "Q1", at, 1000, skipped, reply)
        return comparison.metrics([]).splitlines()

    def test_a_failure_replaces_the_last_error_and_counters_start_at_zero(self):
        comparison.start_at_zero("Q1")
        failed = '{system="AsapDB",query="Q1",outcome="failed"}'
        name = "comparison_requests_total"
        self.record("AsapDB", 1, vector(("a", "1")))
        lines = self.record("Prometheus", 1, vector(("a", "1")))
        self.assertEqual(metric(lines, name)[failed], 0)
        self.assertEqual(len(metric(lines, "comparison_relative_error")), 2)
        self.record("Prometheus", 2, vector(("a", "1")))
        lines = self.record("AsapDB", 2)
        self.assertEqual(metric(lines, name)[failed], 1)
        self.assertEqual(metric(lines, "comparison_relative_error"), {})
        self.assertEqual(metric(lines, "comparison_compared_total"), {'{query="Q1"}': 1})

    def test_only_answers_for_the_same_time_are_compared(self):
        comparison.start_at_zero("Q1")
        for at in 1, 2, 3, 4:
            self.record("AsapDB", at, vector(("a", str(at))))
        lines = self.record("Prometheus", 1, vector(("a", "1")), seconds=2.5, skipped=2)
        error = '{query="Q1",over="max"}'
        self.assertEqual(metric(lines, "comparison_relative_error")[error], 0)
        lines = self.record("Prometheus", 4, vector(("a", "8")))
        self.assertEqual(metric(lines, "comparison_relative_error")[error], 0.5)
        self.assertEqual(metric(lines, "comparison_compared_total"), {'{query="Q1"}': 2})
        self.assertEqual(comparison.unpaired["Q1"], {})
        counts = metric(lines, "comparison_requests_total")
        for system, outcome, count in (("AsapDB", "answered", 4), ("AsapDB", "skipped", 0),
                                       ("Prometheus", "answered", 1), ("Prometheus", "late", 1),
                                       ("Prometheus", "skipped", 2)):
            self.assertEqual(counts[f'{{system="{system}",query="Q1",outcome="{outcome}"}}'], count)

    def test_each_systems_values_show_when_it_has_answered(self):
        comparison.start_at_zero("Q1")
        self.record("AsapDB", 1, vector(("a", "1")))
        self.record("Prometheus", 1, vector(("a", "1")))
        lines = self.record("AsapDB", 2, vector(("a", "2")))  # the other one still works on it
        values = metric(lines, "comparison_answer")
        self.assertEqual(values, {'{system="AsapDB",query="Q1",series="job=a"}': 2,
                                  '{system="Prometheus",query="Q1",series="job=a"}': 1})
        self.assertEqual(len(metric(self.record("AsapDB", 3), "comparison_answer")), 1)

    def test_an_empty_answer_of_asapdb_lacks_every_series_of_the_other_system(self):
        comparison.start_at_zero("Q1")
        self.record("AsapDB", 1, vector())
        lines = self.record("Prometheus", 1, vector(("a", "1"), ("b", "2")))
        errors = metric(lines, "comparison_relative_error")
        self.assertEqual(errors, {'{query="Q1",over="max"}': 1, '{query="Q1",over="mean"}': 1})
        self.assertEqual(metric(lines, "comparison_answer").keys(),
                         {f'{{system="Prometheus",query="Q1",series="job={job}"}}' for job in "ab"})
        self.record("AsapDB", 2, vector(("a", "1")))
        lines = self.record("Prometheus", 2, vector())  # nothing to compare with
        self.assertEqual(metric(lines, "comparison_relative_error"), {})

    def test_the_program_ends_when_a_sender_has_died(self):
        replies, alive = queue.Queue(), mock.Mock(is_alive=lambda: True)
        replies.put("reply")
        self.assertEqual(comparison.next_reply(replies, [alive, alive]), "reply")
        replies.put("reply of the other sender")
        with self.assertRaises(SystemExit) as end:
            comparison.next_reply(replies, [alive, mock.Mock(is_alive=lambda: False)])
        self.assertNotIn(end.exception.code, (0, None))

    def test_an_answer_of_the_database_behind_asapdb_can_be_late_too(self):
        comparison.start_at_zero("Q1")
        self.record("AsapDB", 1, vector(("a", "1")), outcome="forwarded")
        lines = self.record("AsapDB", 2, vector(("a", "1")), seconds=1.5, outcome="forwarded")
        counts = metric(lines, "comparison_requests_total")
        self.assertEqual([counts[f'{{system="AsapDB",query="Q1",outcome="{outcome}"}}']
                          for outcome in ("forwarded", "late", "answered")], [1, 1, 0])

    def test_both_systems_ask_for_the_same_times_after_a_slow_answer(self):
        """One sender starts anew, the other goes on after a slow answer: the times are equal."""
        now = [1_798_837_646.05]

        def times(slow_first):
            """The times asked for in 60 s of a clock that only `sleep` and a slow answer move."""
            now[0], replies, asked = 1_798_837_646.05, queue.Queue(), []

            def ask_(system, query, at, span):
                if now[0] > 1_798_837_706:
                    raise StopIteration
                asked.append(at)
                now[0] += 2.1 if slow_first and len(asked) == 1 else 0.01

            clock = mock.Mock(time=lambda: now[0], sleep=lambda s: now.__setitem__(0, now[0] + s))
            with mock.patch.object(comparison, "ask", ask_), \
                    mock.patch.object(comparison, "time", clock), self.assertRaises(StopIteration):
                comparison.send_query("AsapDB", "Q1", "q", *INTERVAL_700_MS, None, replies)
            return asked

        fast, slow = times(False), times(True)
        self.assertGreater(len(slow), 70)
        self.assertEqual(set(slow) - set(fast), set())

    def test_a_slow_query_skips_its_own_requests_only(self):
        replies = queue.Queue()

        def slow(system, query, at, span):
            time.sleep(0.25 if query == "slow" else 0)
            return "answered", 0.0, b""

        with mock.patch.object(comparison, "ask", slow):
            for name in "slow", "fast":
                threading.Thread(target=comparison.send_query, daemon=True,
                                 args=("AsapDB", name, name, 100, 0, None, replies)).start()
            time.sleep(1.5)
        got = [replies.get_nowait() for _ in range(replies.qsize())]
        skipped = {name: [reply[4] for reply in got if reply[1] == name] for name in ("slow", "fast")}
        self.assertGreaterEqual(min(skipped["slow"]), 2)
        self.assertGreaterEqual(len(skipped["fast"]), 2 * len(skipped["slow"]))
        for name in "slow", "fast":
            times = [(reply[2], reply[4]) for reply in got if reply[1] == name]
            for (at, missed), (following, _) in zip(times, times[1:]):
                self.assertEqual(following - at, 100 * (missed + 1))
            # Every request that was due has one outcome: sent or skipped.
            self.assertEqual(sum(1 + missed for _, missed in times),
                             (times[-1][0] - times[0][0]) / 100 + 1 + times[-1][1])

    def test_errors_are_relative_to_the_compared_system(self):
        lines = comparison.compare("Q1", {"job=a": {0: 1.1}, "job=b": {0: 2.0}},
                                   {"job=a": {0: 1.0}, "job=b": {0: 2.0}, "job=c": {0: 3.0}})
        # AsapDB did not return job=c, which counts as an error of 100 %.
        errors = metric(lines, "comparison_relative_error")
        self.assertAlmostEqual(errors['{query="Q1",over="max"}'], 1)
        self.assertAlmostEqual(errors['{query="Q1",over="mean"}'], 1.1 / 3)
        lines = comparison.compare("Q1", {"job=a": {0: 1.1}, "job=c": {0: 3.0}},
                                   {"job=a": {0: 1.0}})
        errors = metric(lines, "comparison_relative_error")
        self.assertAlmostEqual(errors['{query="Q1",over="max"}'], 0.1)
        self.assertEqual(metric(lines, "comparison_unmatched_series"), {'{query="Q1"}': 1})
        self.assertEqual(metric(lines, "comparison_unmatched_points"), {'{query="Q1"}': 0})

    def test_points_missing_from_a_range_answer_are_counted(self):
        lines = comparison.compare("Q1", {"job=a": {0: 1.0, 15: 1.0}},
                                   {"job=a": {0: 1.0, 30: 1.0, 45: 1.0}})
        self.assertEqual(metric(lines, "comparison_unmatched_points"), {'{query="Q1"}': 3})

    def test_the_description_follows_the_workload_and_the_plan(self):
        source = {"series_count": 10000, "sample_interval": 1000}
        one, two = ("Q1", ("max(a[5m])", 1000, 0, None)), ("Q2", ("b", 500, 0, None))
        text = ("**Data:** 10,000 series of `a`, one sample per second each: 10,000 samples per "
                "second.\n\n**Queries,** each every 1 s:\n\n```promql\nmax(a[5m])\n```")
        self.assertEqual(comparison.describe({"a": source}, [one], {}), text)
        self.assertEqual(comparison.describe({"a": source}, [one], {"max(a[5m])": "view 1"}),
                         text + "\n\n**AsapDB's plan:** view 1.")
        text = comparison.describe({"a": source, "b": {}}, [one, two], {})
        self.assertIn("one sample per second each; `b`.", text)
        self.assertIn("**Queries:**\n\n```promql\nmax(a[5m])  # every 1 s\nb  # every 0.5 s\n", text)
        text = comparison.describe({"a": source}, [one, two], {"max(a[5m])": "view 1", "b": "raw"})
        self.assertIn("`max(a[5m])  # every 1 s`  \nAsapDB: view 1\n\n"
                      "`b  # every 0.5 s`  \nAsapDB: raw", text)

    def test_the_expected_rate_needs_the_number_of_series_of_every_metric(self):
        a, b = {"series_count": 100, "sample_interval": 10000}, {"series_count": 5}
        self.assertEqual(comparison.samples_per_second({"a": a, "b": b}), 15)
        self.assertIn("comparison_expected_samples_per_second 15", comparison.metrics([], "", 15))
        self.assertIsNone(comparison.samples_per_second({"a": a, "b": {}}))
        self.assertNotIn("comparison_expected", comparison.metrics([]))
        # A histogram's series_count does not count all of its series.
        histogram = {"series_count": 240, "metric_type": "histogram"}
        self.assertIsNone(comparison.samples_per_second({"a": a, "h": histogram}))
        self.assertIsNone(comparison.samples_per_second({"h_bucket": {"series_count": 240}}))

    def test_the_plan_is_what_the_server_reports(self):
        reported = {"queries": ["a", "b"], "query_sources": ["x", "y"]}
        # The second server does not report it.
        for status, plan in (reported, {"a": "x", "b": "y"}), ({"queries": ["a"]}, {}):
            reply = io.BytesIO(json.dumps(status).encode())
            with mock.patch("urllib.request.urlopen", return_value=reply):
                self.assertEqual(comparison.read_plan(), plan)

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
