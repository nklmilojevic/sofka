import importlib.util
import json
from pathlib import Path
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("benchmark_k9s", Path(__file__).with_name("benchmark-k9s.py"))
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)


class BenchmarkK9sTest(unittest.TestCase):
    def test_missing_k9s_on_path_exits_cleanly(self):
        with patch.object(bench.shutil, "which", return_value=None):
            with self.assertRaises(SystemExit) as ctx:
                bench.main(["--context", "test", "--output", "out.json"])
        self.assertEqual(str(ctx.exception), "k9s not found on PATH; pass --k9s")

    def test_select_unique_running_pod_picks_unique_running_name(self):
        pods = [
            {"metadata": {"name": "web"}, "status": {"phase": "Running"}},
            {"metadata": {"name": "web-canary"}, "status": {"phase": "Pending"}},
            {"metadata": {"name": "api-1"}, "status": {"phase": "Running"}},
        ]
        self.assertEqual(bench.select_unique_running_pod(pods), "api-1")

    def test_select_unique_running_pod_exits_cleanly_when_none_exist(self):
        cases = [
            [],
            [{"metadata": {"name": "pending-only"}, "status": {"phase": "Pending"}}],
            [
                {"metadata": {"name": "app"}, "status": {"phase": "Running"}},
                {"metadata": {"name": "app-extra"}, "status": {"phase": "Pending"}},
            ],
            [
                {"metadata": {"name": "dup"}, "status": {"phase": "Running"}},
                {"metadata": {"name": "dup"}, "status": {"phase": "Running"}},
            ],
        ]
        for pods in cases:
            with self.subTest(pods=pods), self.assertRaises(SystemExit) as ctx:
                bench.select_unique_running_pod(pods)
            self.assertIn("No running pod", str(ctx.exception))

    def test_main_exits_cleanly_when_cluster_has_no_unique_running_pod(self):
        payload = json.dumps({
            "items": [
                {"metadata": {"name": "app"}, "status": {"phase": "Running"}},
                {"metadata": {"name": "app-2"}, "status": {"phase": "Pending"}},
            ]
        })
        with patch.object(bench, "run", return_value=payload):
            with self.assertRaises(SystemExit) as ctx:
                bench.main(["--context", "test", "--k9s", "/usr/bin/k9s", "--output", "out.json"])
        self.assertIn("No running pod", str(ctx.exception))


if __name__ == "__main__":
    unittest.main()
