"""Tests of questdb_variants.py over the showcase suite: python3 -m unittest scripts/test_questdb_variants.py"""
import json
import pathlib
import shutil
import sys
import tempfile
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).parent))
import questdb_variants  # noqa: E402

SUITE = pathlib.Path(__file__).parent.parent / "suites" / "showcase-1m"


class QuestDbVariants(unittest.TestCase):
    def test_showcase_cells(self):
        with tempfile.TemporaryDirectory() as tmp:
            run = pathlib.Path(tmp)
            (run / "workloads").mkdir()
            for spec in SUITE.glob("*.workload.json"):
                shutil.copy(spec, run / "workloads" / spec.name.replace(".workload", ""))
            questdb_variants.write_variants(run)
            cells = {}
            for variant in questdb_variants.VARIANTS:
                for path in (run / "plans" / variant).iterdir():
                    if path.name != "variant.json":
                        workload, kind = path.name.split(".", 1)
                        cells[(variant, workload)] = kind
            planned = lambda v: sorted(w for (x, w), k in cells.items() if x == v and k == "plan.json")
            self.assertEqual(len(planned("questdb.native")), 8)
            self.assertEqual(planned("questdb.approximate"),
                             ["avg_quantile", "joint", "quantile", "quantile_rank"])
            self.assertEqual(planned("questdb.materialized-views"),
                             ["count", "joint", "max", "sum_over_time", "sum_rate"])
            plan = json.loads((run / "plans/questdb.approximate/joint.plan.json").read_text())
            self.assertEqual(plan, {"questdb_variant": "approximate"})
            native = json.loads((run / "plans/questdb.native/variant.json").read_text())
            self.assertEqual(native, {"substitutions_allowed": False})
            with self.assertRaises(SystemExit):
                questdb_variants.write_variants(run)


if __name__ == "__main__":
    unittest.main()
