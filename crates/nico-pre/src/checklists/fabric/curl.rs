/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! The `curl` output the fabric checks that run `curl` read: the exit status the script prints
//! after the command, curl's own message, and the plain reason for an exit status.

/// The exit status a script prints as `status=<n>` after a command; -1 when there is none.
pub(super) fn exit_status(text: &str) -> i32 {
    text.lines()
        .rev()
        .find_map(|l| l.strip_prefix("status="))
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(-1)
}

/// The message `curl` printed on a line of its own (`curl: (7) ...`).
pub(super) fn curl_message(text: &str) -> Option<String> {
    text.lines()
        .find(|l| l.starts_with("curl:"))
        .map(|l| l.trim_start_matches("curl:").trim().to_string())
}

/// What a `curl` exit status means.
pub(super) fn curl_reason(status: i32) -> String {
    match status {
        6 => "the name did not resolve".to_string(),
        7 => "connection refused or the host is unreachable".to_string(),
        18 => "the connection closed before the whole file arrived".to_string(),
        28 => "timed out".to_string(),
        35 => "the TLS handshake failed".to_string(),
        52 => "the server sent an empty reply".to_string(),
        56 => "the connection was reset".to_string(),
        n => format!("curl exit {n}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_and_the_message_are_read_from_the_script_output() {
        assert_eq!(exit_status("body\nstatus=7\n"), 7);
        assert_eq!(exit_status("no status"), -1);
        assert_eq!(
            curl_message("x\ncurl: (7) Failed to connect to h port 9\n").as_deref(),
            Some("(7) Failed to connect to h port 9")
        );
        assert_eq!(curl_message("nothing"), None);
    }

    #[test]
    fn an_exit_status_has_a_plain_reason() {
        for (status, reason) in [
            (6, "the name did not resolve"),
            (7, "connection refused or the host is unreachable"),
            (28, "timed out"),
            (35, "the TLS handshake failed"),
            (99, "curl exit 99"),
        ] {
            assert_eq!(curl_reason(status), reason);
        }
    }
}
