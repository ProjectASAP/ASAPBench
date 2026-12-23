import json
import os
import random
import tempfile
import unittest
from unittest import mock

import clickbench_workload
import real_data
import real_data_video
import video_spec


class ExperimentParametersTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.dir = self.temporary.name

    def tearDown(self):
        self.temporary.cleanup()
        video_spec.use_parameters({})

    def read(self, *path):
        with open(os.path.join(self.dir, *path)) as f:
            return json.load(f)

    def test_the_defaults_write_the_committed_video_workload_s_series(self):
        with open(video_spec.OUT) as f:
            committed = json.load(f)
        written = json.loads(json.dumps(video_spec.spec(120)))
        self.assertEqual(written["metrics"], committed["metrics"])

    def test_the_video_workload_takes_and_records_changed_values(self):
        workloads = os.path.join(self.dir, "workloads")
        os.makedirs(workloads)
        video_spec.main(["--out", os.path.join(workloads, "v.json"), "--minutes", "10", "--parameter",
                         "bitrate_levels=5", "--parameter", "startup_incident_factor=3"])
        self.assertEqual(os.listdir(workloads), ["v.json"])
        metrics = {m["name"]: m["series"] for m in self.read("workloads", "v.json")["metrics"]}
        self.assertEqual(metrics["bitrate"][0]["baseline"]["population_size"], 5)
        self.assertEqual({p["change"]["scale"]["factor"] for s in metrics["startup_time"] for p in s.get("phases", [])},
                         {3.0})
        used = self.read("workload-parameters", "v.parameters.json")["parameters"]
        self.assertEqual((used["minutes"], used["bitrate_levels"], used["cities"]), (10, 5, 6))

    def test_unknown_names_are_refused(self):
        for main, arguments in ((video_spec.main, []), (real_data.main, ["2"]), (real_data_video.main, []),
                                (clickbench_workload.main, ["x"])):
            with self.assertRaises(SystemExit), mock.patch("sys.stderr"):
                main([*arguments, "--parameter", "no_such=1"])

    def test_real_data_takes_and_records_changed_values(self):
        rng = random.Random(1)
        self.assertEqual(real_data.canary_latency(90, 1.0, rng), 1.25)
        os.makedirs(os.path.join(self.dir, "converted"))
        seen = []
        try:
            with mock.patch.dict(real_data.CASES, {"4": lambda *_: seen.append(real_data.canary_latency(90, 1.0, rng))}):
                real_data.main(["4", "--data-root", self.dir, "--parameter", "canary_slowdown_2_amount=2"])
        finally:
            real_data.named_parameters.use(real_data.SETTINGS, real_data.EXPERIMENT_PARAMETERS, {})
        self.assertEqual(seen, [2.0])
        used = self.read("converted", "use-case-4.parameters.json")["parameters"]
        self.assertEqual((used["canary_slowdown_2_amount"], used["caida_2019_keep_every"]), (2.0, 48))


if __name__ == "__main__":
    unittest.main()
