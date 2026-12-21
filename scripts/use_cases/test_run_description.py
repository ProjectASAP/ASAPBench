#!/usr/bin/env python3

import json
import os
import subprocess
import tempfile
import unittest

import run_description
import system_configs


def description(**changes):
    out = {"name": "r", "spec": "spec.json", "schedule": "s", "data_root": "/d", "prepared_root": "/p",
           "out": "/o", "repo": "/repo",
           "binaries": {"approxbench": "ab", "victoriametrics": "vm", "asapquery-backend": "be",
                        "merge-plans-script": "merge.py", "asapquery": "aq"},
           "replay": {"speed": 1, "senders": 8, "flush_each_write": False},
           "systems": {"victoriametrics": {"flags": ["-search.maxQueryDuration=10m"]},
                       "asapquery-backend": {"max_error": 0.05}, "asapquery": {}},
           "sweep": {"asapquery-backend.max_error": [0.01, 0.05], "asapquery-backend.raw_retained": [True, False]},
           "hosts": {"victoriametrics": "a", "asapquery-backend": "b"}}
    out.update(changes)
    return out


def loaded(value):
    with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as f:
        json.dump(value, f)
    try:
        return run_description.load(f.name)
    finally:
        os.unlink(f.name)


class PointsTest(unittest.TestCase):
    def test_each_system_runs_once_per_combination_of_its_own_sweep_axes(self):
        ids = [p["id"] for p in run_description.points(description())]
        self.assertEqual(ids, ["victoriametrics",
                               "asapquery-backend-max_error=0.01-raw_retained=true",
                               "asapquery-backend-max_error=0.01-raw_retained=false",
                               "asapquery-backend-max_error=0.05-raw_retained=true",
                               "asapquery-backend-max_error=0.05-raw_retained=false",
                               "asapquery"])

    def test_a_parameter_no_generator_takes_is_refused_before_anything_runs(self):
        with self.assertRaisesRegex(ValueError, "no parameters \\['cores'\\]"):
            loaded(description(sweep={"asapquery.cores": [8, 16]}))
        with self.assertRaisesRegex(ValueError, "<system>.<parameter>"):
            loaded(description(sweep={"clickhouse.cores": [8]}))
        with self.assertRaisesRegex(ValueError, "unknown replay settings"):
            loaded(description(replay={"speeed": 1}))


class CommandTest(unittest.TestCase):
    def test_a_point_is_the_runner_with_the_replay_settings_and_its_systems_arguments(self):
        desc = description()
        point = run_description.find(desc, "asapquery-backend-max_error=0.01-raw_retained=false")
        cmd = run_description.command(desc, point)
        self.assertEqual(cmd[1], "/repo/scripts/use_cases/run_scheduled_on_systems.py")
        self.assertIn("--raw-out", cmd)
        self.assertEqual(cmd[cmd.index("--raw-out") + 1], "/o/asapquery-backend-max_error=0.01-raw_retained=false")
        self.assertEqual(cmd[cmd.index("--flush-each-write") + 1], "false")
        self.assertEqual(cmd[cmd.index("--arm") + 1], "noraw-eps0.01")
        self.assertEqual(cmd[cmd.index("--merge-plans-script") + 1], "merge.py")
        self.assertIn("--victoriametrics-flag=-search.maxQueryDuration=10m", cmd)

    def test_each_system_has_its_own_generator(self):
        binaries = description()["binaries"]
        self.assertEqual(system_configs.victoriametrics({"flags": ["-x=1"]}, binaries), ["--victoriametrics-only"])
        self.assertEqual(system_configs.backend_arm(True, 0.05, True), "raw-eps0.05-ignore")
        self.assertEqual(system_configs.asapquery({"ingestion_interval_ms": 10000,
                                                   "engine_overrides": {"precompute_engine.num_workers": 16}},
                                                  binaries)[-3:],
                         ["--asapquery-ingestion-interval-ms", "10000",
                          "--asapquery-flag=precompute_engine.num_workers=16"])

    def test_each_host_runs_its_points_one_after_another_and_hostless_points_are_not_launched(self):
        launched = run_description.launch_commands(description(), "/repo/desc.json")
        self.assertEqual([host for host, _ in launched], ["a", "b"])
        _, cmd = launched[1]
        self.assertEqual(cmd[:2], ["ssh", "b"])
        self.assertEqual(cmd[2].count(" run /repo/desc.json --point "), 4)


class CopyDataTest(unittest.TestCase):
    def test_the_data_files_and_only_their_prepared_directories_are_copied_with_their_paths(self):
        with tempfile.TemporaryDirectory() as root:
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
                json.dump({"data_files": [{"path": "s/a.jsonl", "region": "s"}, {"path": "s/b.jsonl", "region": "s"},
                                          {"path": "s/other.jsonl", "region": "t"}],
                           "schedules": [{"name": "s"}]}, f)
            desc = description(spec=spec, data_root=data, prepared_root=prepared)
            listed = run_description.data_files(desc)
            tar = subprocess.run(["tar", "-C", "/", "-cf", "-", *listed], capture_output=True, check=True).stdout
            names = subprocess.run(["tar", "-tf", "-"], input=tar, capture_output=True, check=True).stdout.decode()
        relative = root.lstrip("/")
        self.assertEqual(listed, [f"{relative}/data/s/a.jsonl", f"{relative}/data/s/b.jsonl", f"{relative}/prepared/k1"])
        self.assertEqual(sorted(names.split()), [f"{relative}/data/s/a.jsonl", f"{relative}/data/s/b.jsonl",
                                                 f"{relative}/prepared/k1/", f"{relative}/prepared/k1/manifest.json"])


if __name__ == "__main__":
    unittest.main()
