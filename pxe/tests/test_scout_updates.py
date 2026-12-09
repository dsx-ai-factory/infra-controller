# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Exercise the shipped update checker without contacting servers or rebooting."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[1] / "common_files/check-scout-updates.sh"
BOOT_TIME = "Tue, 24 Nov 2026 13:38:34 GMT"
NEW_TIME = "Tue, 24 Nov 2026 13:38:35 GMT"
DEFAULT_URL = "http://carbide-static-pxe.forge/public/blobs/internal/x86_64/scout.squashfs"
OVERRIDE_URL = "https://images.example.test/custom/scout.cpio.zst?version=42&site=lab"


class ScoutUpdatesTest(unittest.TestCase):
    def run_checker(self, cmdline="", image_url=DEFAULT_URL, arch="x86_64", *,
                    remote_time=BOOT_TIME, boot_time=BOOT_TIME, uptime=86400, curl_status=0):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "cmdline").write_text(cmdline + "\n")
            (root / "uptime").write_text(f"{uptime}.00 0.00\n")
            (root / "rootfs_info.txt").write_text(f"Last-Modified: {boot_time}\n")
            source = SCRIPT.read_text()
            for path in ("/proc/cmdline", "/proc/uptime", "/rootfs_info.txt"):
                source = source.replace(path, Path(path).name)

            # The image server retains the boot timestamp unless changed by the
            # case. A different server returns a different timestamp for the image.
            harness = r'''
uname() { [[ "$*" == "-m" ]] || return 2; printf '%s\n' "$TEST_ARCH"; }
curl() {
    printf '%s\n' "$*" >> "$TEST_DIRECTORY/request"
    if [[ "${!#}" == "$TEST_IMAGE_URL" ]]; then
        printf 'last-modified: %s\r\n' "$TEST_REMOTE_TIME"
    else
        printf 'last-modified: %s\r\n' "$TEST_OTHER_TIME"
    fi
    return "$TEST_CURL_STATUS"
}
reboot() { touch "$TEST_DIRECTORY/reboot"; }
'''
            result = subprocess.run(
                ["bash", "-c", harness + source],
                env={**os.environ, "TEST_DIRECTORY": directory, "TEST_ARCH": arch,
                     "TEST_IMAGE_URL": image_url, "TEST_REMOTE_TIME": remote_time,
                     "TEST_OTHER_TIME": NEW_TIME, "TEST_CURL_STATUS": str(curl_status)},
                cwd=root, capture_output=True, text=True, timeout=10,
            )
            request = root / "request"
            return (result, request.read_text().splitlines() if request.exists() else [],
                    (root / "reboot").exists())

    def test_unchanged_image_uses_loader_url(self):
        cases = [
            ("separate PXE server", "pxe_uri=http://carbide-pxe.forge", "x86_64", DEFAULT_URL),
            ("default ARM image", "", "aarch64", DEFAULT_URL.replace("x86_64", "aarch64")),
            ("explicit rootfs", f"pxe_uri=http://carbide-pxe.forge newrootfs={OVERRIDE_URL} console=ttyS0,115200",
             "x86_64", OVERRIDE_URL),
            ("last rootfs wins", f"newrootfs={DEFAULT_URL} newrootfs={OVERRIDE_URL}",
             "x86_64", OVERRIDE_URL),
        ]
        for name, cmdline, arch, image_url in cases:
            with self.subTest(name=name):
                result, request, rebooted = self.run_checker(cmdline, image_url, arch)

                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(request, [f"-sf --max-time 30 --head {image_url}"])
                self.assertFalse(rebooted, result.stdout)

    def test_update_decision_and_guards(self):
        cases = [
            ("image changed", {"cmdline": f"newrootfs={OVERRIDE_URL}", "image_url": OVERRIDE_URL,
                               "boot_time": NEW_TIME}, 0, OVERRIDE_URL, True),
            ("minimum uptime", {"uptime": 86399}, 0, None, False),
            ("HTTP failure", {"curl_status": 22, "remote_time": NEW_TIME,
                              "cmdline": f"newrootfs={OVERRIDE_URL}", "image_url": OVERRIDE_URL},
             1, OVERRIDE_URL, False),
            ("missing remote timestamp", {"remote_time": ""}, 1, DEFAULT_URL, False),
            ("missing boot timestamp", {"boot_time": ""}, 1, DEFAULT_URL, False),
        ]
        for name, settings, status, expected_url, expected_reboot in cases:
            with self.subTest(name=name):
                result, request, rebooted = self.run_checker(**settings)

                self.assertEqual(result.returncode, status, result.stdout + result.stderr)
                expected_requests = [f"-sf --max-time 30 --head {expected_url}"] if expected_url else []
                self.assertEqual(request, expected_requests)
                self.assertEqual(rebooted, expected_reboot, result.stdout)
                self.assertNotIn(OVERRIDE_URL, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
