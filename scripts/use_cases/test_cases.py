#!/usr/bin/env python3

import glob
import json
import os
import unittest

import cases
import named_parameters


def workloads():
    out = {}
    for path in sorted(glob.glob(os.path.join(cases.WORKLOADS, "*.json"))):
        with open(path) as f:
            out[os.path.splitext(os.path.basename(path))[0]] = json.load(f)
    return out


class RuleParametersTest(unittest.TestCase):
    def test_the_names_are_unique_across_the_use_cases_and_the_defaults_are_the_case(self):
        modules = cases.load().values()
        self.assertEqual(len(cases.all_parameters()), sum(len(m.PARAMETERS) for m in modules))
        for module in modules:
            self.assertEqual(module.CASE["parameters"], named_parameters.defaults(module.PARAMETERS))
            self.assertEqual(cases.rule_parameter_suffix(module.ID, module.CASE), "")
            again = cases.with_rule_parameters(module.ID, {})
            self.assertEqual({n: r["description"] for n, r in again.get("rules", {}).items()},
                             {n: r["description"] for n, r in module.CASE.get("rules", {}).items()})

    def test_a_changed_value_changes_the_rule_its_description_and_the_name(self):
        case = cases.with_rule_parameters("5", {"aws_waf_requests": 100.0})
        rule = case["rules"]["aws_waf"]
        self.assertEqual(rule["condition"]({"top10_clients": [101]}), [True])
        self.assertEqual(cases.load()["5"].CASE["rules"]["aws_waf"]["condition"]({"top10_clients": [101]}), [False])
        self.assertIn("more than 100 requests", rule["description"])
        self.assertEqual(cases.rule_parameter_suffix("5", case), "-aws_waf_requests-100")

    def test_every_parameter_changes_its_use_cases_name(self):
        for module in cases.load().values():
            for name, parameter in module.PARAMETERS.items():
                case = cases.with_rule_parameters(module.ID, {name: parameter.default * 2})
                self.assertIn(name, cases.rule_parameter_suffix(module.ID, case))

    def test_a_name_of_another_use_case_is_refused(self):
        with self.assertRaisesRegex(ValueError, "use case 5: no parameter named streak"):
            cases.with_rule_parameters("5", {"streak": 2})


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
