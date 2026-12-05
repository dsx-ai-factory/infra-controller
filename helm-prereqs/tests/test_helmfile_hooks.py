#!/usr/bin/env python3
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
"""Test the release hooks in helmfile.yaml."""

import os
import pathlib
import subprocess
import tempfile
import unittest

import yaml

ROOT = pathlib.Path(__file__).resolve().parents[1]
RELEASES = {release["name"]: release
            for release in yaml.safe_load((ROOT / "helmfile.yaml").read_text())["releases"]}
# helmfile compares event names by exact string and skips a hook with any other name.
HELMFILE_EVENTS = {"prepare", "preapply", "presync", "preuninstall", "postuninstall", "postsync", "cleanup"}
# Releases with a hook for the CRDs in their chart's crds/, which helm installs once and never upgrades.
CRD_RELEASES = ["kamaji", "maintenance-operator"]
CRDS = "kind: CustomResourceDefinition\n"

FAKE_HELM = f"""#!/usr/bin/env bash
printf '%s\\n' "$*" >> "${{FAKE_LOG}}/helm.args"
[[ -z "${{FAKE_HELM_FAIL:-}}" ]] || exit 1
printf '{CRDS}'
"""
FAKE_KUBECTL = """#!/usr/bin/env bash
printf '%s\\n' "$*" >> "${FAKE_LOG}/kubectl.args"
cat >> "${FAKE_LOG}/kubectl.stdin"
"""


def run_presync_hook(test, name, directory, **env):
    """Run the release's presync hook against fake helm and kubectl."""
    hooks = [hook for hook in RELEASES[name].get("hooks", []) if hook["events"] == ["presync"]]
    test.assertEqual(len(hooks), 1, f"{name} needs one presync hook")
    for tool, script in (("helm", FAKE_HELM), ("kubectl", FAKE_KUBECTL)):
        path = pathlib.Path(directory) / tool
        path.write_text(script)
        path.chmod(0o755)
    return subprocess.run(
        [hooks[0]["command"], *hooks[0]["args"]], stdin=subprocess.DEVNULL, capture_output=True, text=True,
        env={**os.environ, **env, "FAKE_LOG": directory, "PATH": f"{directory}:{os.environ['PATH']}"})


class HelmfileHookTests(unittest.TestCase):
    def test_hook_events_are_helmfile_events(self):
        for name, release in RELEASES.items():
            for hook in release.get("hooks", []):
                for event in hook["events"]:
                    with self.subTest(release=name, event=event):
                        self.assertIn(event, HELMFILE_EVENTS)

    def test_presync_hook_applies_the_crds_of_the_release_chart_and_waits_for_them(self):
        for name in CRD_RELEASES:
            with self.subTest(release=name), tempfile.TemporaryDirectory() as directory:
                result = run_presync_hook(self, name, directory)
                self.assertEqual(result.returncode, 0, result.stderr)
                log = pathlib.Path(directory)
                release = RELEASES[name]
                self.assertEqual((log / "helm.args").read_text(),
                                 f"show crds {release['chart']} --version {release['version']}\n")
                self.assertEqual((log / "kubectl.args").read_text(),
                                 "apply --server-side --field-manager=helmfile --force-conflicts -f -\n"
                                 "wait --for=condition=Established --timeout=60s -f -\n")
                self.assertEqual((log / "kubectl.stdin").read_text(), CRDS * 2)

    def test_presync_hook_fails_and_applies_nothing_when_the_crds_cannot_be_read(self):
        for name in CRD_RELEASES:
            with self.subTest(release=name), tempfile.TemporaryDirectory() as directory:
                result = run_presync_hook(self, name, directory, FAKE_HELM_FAIL="1")
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse((pathlib.Path(directory) / "kubectl.args").exists())


if __name__ == "__main__":
    unittest.main()
