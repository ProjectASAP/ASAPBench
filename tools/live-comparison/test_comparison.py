"""comparison.py against two small HTTP servers standing in for the systems."""
import http.server
import json
import os
import threading
import unittest


def serve(answers):
    """A query API that answers each query text with (status, plan header, result)."""

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            status, execution, result = answers[self.path.split("query=")[1].split("&")[0]]
            self.send_response(status)
            self.send_header("x-asap-execution", execution)
            self.end_headers()
            self.wfile.write(json.dumps({"data": {"resultType": "vector", "result": result}}).encode())

        def log_message(self, *_):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return f"http://127.0.0.1:{server.server_port}"


def series(job, value):
    return {"metric": {"job": job}, "value": [0, value]}


URL = serve({"up": (200, "plan", [series("a", "1.1"), series("b", "2")]),
             "gone": (422, "refused", []), "none": (200, "forwarded", [])})
os.environ |= {"ASAPDB_URL": URL, "COMPARED_URL": URL, "COMPARED_NAME": "Prometheus", "PROJECT": "p"}
import comparison  # noqa: E402  (reads its settings when imported)


class Comparison(unittest.TestCase):
    def test_a_request_is_classified_by_its_answer(self):
        outcome, seconds, answer, by_plan = comparison.ask("AsapDB", "up", 0, None)
        self.assertEqual((outcome, answer, by_plan),
                         ("answered", {"job=a": {0.0: 1.1}, "job=b": {0.0: 2.0}}, True))
        self.assertGreater(seconds, 0)
        self.assertEqual(comparison.ask("AsapDB", "gone", 0, None)[0], "refused")
        self.assertEqual(comparison.ask("AsapDB", "none", 0, None)[0], "empty")

    def test_errors_are_relative_to_the_compared_system(self):
        lines = comparison.compare("Q1", {"job=a": {0: 1.1}, "job=b": {0: 2.0}},
                                   {"job=a": {0: 1.0}, "job=b": {0: 2.0}, "job=c": {0: 3.0}})
        errors = {line.split('over="')[1].split('"')[0]: float(line.rsplit(" ", 1)[1])
                  for line in lines if line.startswith("comparison_relative_error")}
        self.assertAlmostEqual(errors["max"], 0.1)
        self.assertAlmostEqual(errors["mean"], 0.05)
        self.assertIn('comparison_unmatched_series{query="Q1"} 1', lines)

    def test_metrics_are_read_from_the_published_port(self):
        ports = [{"PrivatePort": 8428}, {"PrivatePort": 9090, "PublicPort": 9091}]
        self.assertEqual(comparison.published_port(ports), 9090)

    def test_a_wrong_answer_to_zero_has_no_bound(self):
        self.assertEqual(comparison.relative_error(0.0, 0.0), 0)
        self.assertEqual(comparison.relative_error(1.0, 0.0), float("inf"))


if __name__ == "__main__":
    unittest.main()
