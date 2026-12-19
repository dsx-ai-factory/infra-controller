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
# The crds/ of the fake chart, one file per CRD. As in Kamaji 1.4.0, only the first file starts with "---".
CRD_NAMES = ["datastores.kamaji.clastix.io", "kubeconfiggenerators.kamaji.clastix.io",
             "tenantcontrolplanes.kamaji.clastix.io"]
CRD = "apiVersion: apiextensions.k8s.io/v1\nkind: CustomResourceDefinition\nmetadata:\n  name: {name}\n"

FAKE_HELM = """#!/usr/bin/env bash
# Like helm pull --untar: unpack the chart into <destination>/<chart name>.
# FAKE_HELM_FAIL fails the pull after it has written files.
set -eu
printf '%s\\n' "$*" >> "${FAKE_LOG}/helm.args"
chart="${2##*/}"
while [[ "$1" != --destination ]]; do shift; done
printf '%s\\n' "$2" > "${FAKE_LOG}/helm.destination"
cp -R "${FAKE_LOG}/chart" "$2/${chart}"
[[ -z "${FAKE_HELM_FAIL:-}" ]] || exit 1
"""
FAKE_KUBECTL = """#!/usr/bin/env bash
# Like kubectl -f: a directory is read file by file, "-" is stdin, and a missing path is an error.
# A "---" line starts a document, and a key repeated in one document replaces the earlier one.
set -euo pipefail
printf '%s\\n' "$*" >> "${FAKE_LOG}/kubectl.args"
manifests=("${!#}")
if [[ "${manifests[0]}" != - && ! -e "${manifests[0]}" ]]; then
    echo "error: the path \\"${manifests[0]}\\" does not exist" >&2
    exit 1
fi
[[ ! -d "${manifests[0]}" ]] || manifests=("${manifests[0]}"/*)
awk -v call="$1" '
    FNR == 1 || /^---$/ { if (name) call = call " " name; name = "" }
    /^  name: / { name = $2 }
    END { if (name) call = call " " name; print call }
' "${manifests[@]}" >> "${FAKE_LOG}/kubectl.crds"
"""


def run_presync_hook(test, name, directory, crds=CRD_NAMES, **env):
    """Run the release's presync hook against fake helm and kubectl. The fake chart holds the given CRDs."""
    hooks = [hook for hook in RELEASES[name].get("hooks", []) if hook["events"] == ["presync"]]
    test.assertEqual(len(hooks), 1, f"{name} needs one presync hook")
    for tool, script in (("helm", FAKE_HELM), ("kubectl", FAKE_KUBECTL)):
        path = pathlib.Path(directory) / tool
        path.write_text(script)
        path.chmod(0o755)
    chart = pathlib.Path(directory) / "chart"
    chart.mkdir()
    if crds:
        (chart / "crds").mkdir()
    for index, crd in enumerate(crds):
        (chart / "crds" / f"{crd}.yaml").write_text(("" if index else "---\n") + CRD.format(name=crd))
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

    def test_presync_hook_applies_every_crd_of_the_release_chart_and_waits_for_them(self):
        for name in CRD_RELEASES:
            with self.subTest(release=name), tempfile.TemporaryDirectory() as directory:
                result = run_presync_hook(self, name, directory)
                self.assertEqual(result.returncode, 0, result.stderr)
                log = pathlib.Path(directory)
                chart, version = RELEASES[name]["chart"], RELEASES[name]["version"]
                self.assertEqual((log / "kubectl.crds").read_text(),
                                 "".join(f"{call} {' '.join(CRD_NAMES)}\n" for call in ("apply", "wait")))
                destination = (log / "helm.destination").read_text().rstrip("\n")
                self.assertEqual((log / "helm.args").read_text(),
                                 f"pull {chart} --version {version} --untar --destination {destination}\n")
                crds = f"{destination}/{chart.rpartition('/')[2]}/crds"
                self.assertEqual((log / "kubectl.args").read_text(),
                                 f"apply --server-side --field-manager=helmfile --force-conflicts -f {crds}\n"
                                 f"wait --for=condition=Established --timeout=60s -f {crds}\n")
                self.assertFalse(pathlib.Path(destination).exists(), "the pulled chart was not removed")

    def test_presync_hook_fails_and_applies_nothing_when_the_chart_cannot_be_pulled(self):
        for name in CRD_RELEASES:
            with self.subTest(release=name), tempfile.TemporaryDirectory() as directory:
                result = run_presync_hook(self, name, directory, FAKE_HELM_FAIL="1")
                self.assertNotEqual(result.returncode, 0)
                log = pathlib.Path(directory)
                self.assertFalse((log / "kubectl.args").exists())
                destination = (log / "helm.destination").read_text().rstrip("\n")
                self.assertFalse(pathlib.Path(destination).exists(), "the pulled chart was not removed")

    def test_presync_hook_fails_when_the_chart_has_no_crds(self):
        for name in CRD_RELEASES:
            with self.subTest(release=name), tempfile.TemporaryDirectory() as directory:
                result = run_presync_hook(self, name, directory, crds=[])
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("crds", result.stderr)
                calls = (pathlib.Path(directory) / "kubectl.args").read_text().splitlines()
                self.assertEqual(len(calls), 1, "kubectl ran again after the failed apply")


if __name__ == "__main__":
    unittest.main()
