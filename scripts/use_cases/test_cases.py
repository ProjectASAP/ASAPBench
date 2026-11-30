#!/usr/bin/env python3

import glob
import json
import os
import unittest

import cases


def workloads():
    out = {}
    for path in sorted(glob.glob(os.path.join(cases.WORKLOADS, "*.json"))):
        with open(path) as f:
            out[os.path.splitext(os.path.basename(path))[0]] = json.load(f)
    return out


class WorkloadNameTest(unittest.TestCase):
    def test_every_use_case_workload_is_named_after_its_file(self):
        for stem, spec in workloads().items():
            self.assertEqual(spec["name"], stem)

    def test_every_workload_of_a_use_case_shows_the_use_cases_label(self):
        found = workloads()
        for module in cases.load().values():
            stem = os.path.splitext(module.CASE["spec"])[0]
            mine = [name for name in found if name == stem or name.startswith(stem + "_real")]
            self.assertIn(stem, mine)
            for name in mine:
                self.assertEqual(cases.use_case_of(found[name]), module.CASE["use_case"])
        self.assertEqual({cases.use_case_of(spec) for spec in found.values()},
                         {"ddos_syn_flood", "k8s_autoscaling", "video_experience", "canary_release", "top_clients"})

    def test_a_spec_of_no_use_case_shows_its_own_name(self):
        self.assertEqual(cases.use_case_of({"name": "uc"}), "uc")


if __name__ == "__main__":
    unittest.main()
