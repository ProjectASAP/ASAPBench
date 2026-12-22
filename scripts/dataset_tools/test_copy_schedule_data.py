#!/usr/bin/env python3

import json
import os
import subprocess
import tempfile
import unittest

import copy_schedule_data


class CopyScheduleDataTest(unittest.TestCase):
    def tree(self, root, data_files):
        data, prepared = os.path.join(root, "data"), os.path.join(root, "prepared")
        os.makedirs(os.path.join(data, "s"))
        for name in ("a.jsonl", "b.jsonl", "other.jsonl"):
            with open(os.path.join(data, "s", name), "w") as f:
                f.write("{}\n")
        for key, source in (("k1", "s/a.jsonl"), ("k2", "s/other.jsonl")):
            os.makedirs(os.path.join(prepared, key))
            with open(os.path.join(prepared, key, "manifest.json"), "w") as f:
                json.dump({"source": {"path": source}}, f)
        spec = os.path.join(root, "spec.json")
        with open(spec, "w") as f:
            json.dump({"data_files": data_files, "schedules": [{"name": "s"}]}, f)
        return ["--spec", spec, "--schedule", "s", "--data-root", data, "--prepared-root", prepared]

    def test_the_data_files_and_only_their_prepared_directories_are_listed_below_their_roots(self):
        with tempfile.TemporaryDirectory() as root:
            flags = self.tree(root, [{"path": "s/a.jsonl", "region": "s"}, {"path": "s/b.jsonl", "region": "s"},
                                     {"path": "s/other.jsonl", "region": "t"}])
            listed = subprocess.run(["python3", "-I", "copy_schedule_data.py", "list", *flags],
                                    capture_output=True, text=True, check=True,
                                    cwd=os.path.dirname(os.path.abspath(__file__))).stdout
            data = os.path.join(root, "data")
            names = subprocess.run(["tar", "-tf", "-"], capture_output=True, check=True, input=subprocess.run(
                ["tar", "-C", data, "-cf", "-", *json.loads(listed)["data"]], capture_output=True,
                check=True).stdout).stdout.decode()
        self.assertEqual(json.loads(listed), {"data": ["s/a.jsonl", "s/b.jsonl"], "prepared": ["k1"]})
        self.assertEqual(sorted(names.split()), ["s/a.jsonl", "s/b.jsonl"])

    def test_nothing_outside_the_roots_and_no_root_at_slash(self):
        with tempfile.TemporaryDirectory() as root:
            flags = self.tree(root, [{"path": "../etc/passwd", "region": "s"}])
            with self.assertRaises(SystemExit) as raised:
                copy_schedule_data.main(["list", *flags])
            self.assertIn("outside --data-root", str(raised.exception))
        with self.assertRaises(SystemExit) as raised:
            copy_schedule_data.main(["copy", "--spec", "s.json", "--schedule", "s", "--data-root", "/",
                                     "--from", "a", "--to", "b"])
        self.assertIn("refused", str(raised.exception))


if __name__ == "__main__":
    unittest.main()
