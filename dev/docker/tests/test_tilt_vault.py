# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Exercise the Tilt DPF Vault hook without starting a cluster."""

import os
from pathlib import Path
import subprocess
import unittest

import yaml


ROOT = Path(__file__).resolve().parents[3]


class TiltVaultTest(unittest.TestCase):
    def test_dpf_post_start_configures_kubernetes_url(self):
        tilt_values = yaml.safe_load((ROOT / "dev/deployment/tilt/values.yaml").read_text())["tilt"]
        # Compose the two values as the Tiltfile does when DPF is enabled.
        command = tilt_values["vault"]["server"]["postStart"]
        command[-1] += tilt_values["vaultDpfPostStart"]
        stubs = r'''
# The hook redirects Vault output. Keep the call trace separate from its diagnostics.
exec 3>&1 >/dev/null
vault() {
    case "$1 $2" in
        'auth list') ;;  # A fresh Vault has no Kubernetes auth mount.
        'auth enable'|'policy write') printf '%s %s %s\n' "$1" "$2" "$3" >&3 ;;
        'write auth/kubernetes/role/'*) printf '%s\n' "$2" >&3 ;;
        'write auth/kubernetes/config')
            shift 2
            printf '%s\n' "$@" >&3
            ;;
        'status '*|'secrets enable'|'read certs/cert/ca'|\
        'write certs/roles/nico-cluster'|'kv put') ;;
        *) printf 'Unexpected Vault command: %s\n' "$*" >&2; return 1 ;;
    esac
}
sleep() { printf 'Unexpected Vault readiness retry\n' >&2; exit 1; }
'''
        command[-1] = stubs + command[-1]
        cases = (
            ("IPv6", "fd00:1:2:3:4:5:6:7", "6443", "https://[fd00:1:2:3:4:5:6:7]:6443"),
            ("IPv4", "10.96.0.1", "443", "https://10.96.0.1:443"),
            ("DNS", "kubernetes.default.svc", "7443", "https://kubernetes.default.svc:7443"),
        )
        for label, host, port, expected in cases:
            with self.subTest(host_type=label):
                result = subprocess.run(
                    command,
                    env={"PATH": os.defpath, "KUBERNETES_SERVICE_HOST": host,
                         "KUBERNETES_SERVICE_PORT": port},
                    capture_output=True, text=True, timeout=10,
                )
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(result.stdout.splitlines(), [
                    "auth enable kubernetes", f"kubernetes_host={expected}",
                    "policy write nico-dev-admin", "auth/kubernetes/role/nico-api",
                ])


if __name__ == "__main__":
    unittest.main()
