"""Portable negative regressions for native fixture process environment."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from ci_build_env import build_env, selected_go, PATH


class BuildEnvironment(unittest.TestCase):
    def test_synthetic_runner_credential_and_tool_overrides_not_forwarded(self):
        # Replacing the environment object neither reads nor snapshots actual
        # runner credentials. All values below are invented test sentinels.
        ambient = {"ACTIONS_RUNTIME_TOKEN": "fixture-not-a-token",
                   "ACTIONS_RESULTS_URL": "https://invalid.fixture/",
                   "GITHUB_TOKEN": "fixture-not-a-token",
                   "OPENAI_API_KEY": "fixture-not-a-key",
                   "PATH": "/ambient/bin", "HOME": "/ambient",
                   "GOROOT": "/ambient/go", "GOFLAGS": "-toolexec=/ambient/plugin",
                   "GOENV": "/ambient/goenv", "GOTOOLCHAIN": "auto",
                   "CC": "/ambient/compiler", "CXX": "/ambient/compiler",
                   "AR": "/ambient/ar", "CGO_CFLAGS": "-include/ambient/header",
                   "DEVELOPER_DIR": "/ambient/Xcode", "SDKROOT": "/ambient/sdk",
                   "LD_PRELOAD": "/ambient/library", "DYLD_INSERT_LIBRARIES": "/ambient/library",
                   "PYTHONPATH": "/ambient/python", "JAVA_TOOL_OPTIONS": "-javaagent:/ambient/agent"}
        with tempfile.TemporaryDirectory() as temp, patch("os.environ",ambient):
            root=Path(temp).resolve()
            fake=root/"verified-input/bin/go";fake.parent.mkdir(parents=True);fake.write_bytes(b"fixture")
            expected=build_env(root/"child",go=fake)
            result=subprocess.check_output([sys.executable,"-I","-c",
                "import os,json;print(json.dumps(dict(os.environ)))"],env=expected,text=True)
            live=json.loads(result)
            for key in ambient:
                self.assertNotEqual(live.get(key),ambient[key],key)
            self.assertEqual(live["GOROOT"],str(fake.parent.parent))
            self.assertEqual(live["PATH"],PATH)
            self.assertEqual(live["CC"],"/usr/bin/cc")
            self.assertEqual(live["AR"],"/usr/bin/ar")
            for key in ("GOENV","GOWORK","GOPROXY","GOSUMDB"):
                self.assertEqual(live[key],"off")
            self.assertEqual(live["GOTOOLCHAIN"],"local")
            for key in ("GOPATH","GOCACHE","GOMODCACHE","HOME","TMPDIR"):
                self.assertEqual(Path(live[key]).parent,root/"child")

    def test_refuses_reuse_and_relative_sdk(self):
        with tempfile.TemporaryDirectory() as temp:
            root=Path(temp).resolve()
            build_env(root/"child")
            with self.assertRaises(FileExistsError):build_env(root/"child")
            with self.assertRaises(ValueError):selected_go("somewhere/bin/go")

if __name__=="__main__":unittest.main()
