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

//! BlueField DPU/NIC mode changes staged until the next power-on.

use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Dpu,
    Nic,
}

pub(crate) struct ModeState {
    state: Mutex<StagedMode>,
}

struct StagedMode {
    current: Mode,
    pending: Option<Mode>,
}

impl ModeState {
    pub(crate) fn new(initial: Mode) -> Self {
        Self {
            state: Mutex::new(StagedMode {
                current: initial,
                pending: None,
            }),
        }
    }

    pub(crate) fn current(&self) -> Mode {
        self.state.lock().expect("DPU mode mutex poisoned").current
    }

    pub(crate) fn stage(&self, mode: Mode) {
        self.state.lock().expect("DPU mode mutex poisoned").pending = Some(mode);
    }

    pub(crate) fn on_power_on(&self) {
        let mut state = self.state.lock().expect("DPU mode mutex poisoned");
        if let Some(mode) = state.pending.take() {
            state.current = mode;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_change_is_staged_until_power_on() {
        let mode = ModeState::new(Mode::Dpu);
        assert_eq!(mode.current(), Mode::Dpu);

        for requested in [Mode::Nic, Mode::Dpu] {
            let before = mode.current();
            mode.stage(requested);
            assert_eq!(mode.current(), before);

            mode.on_power_on();
            assert_eq!(mode.current(), requested);

            mode.on_power_on();
            assert_eq!(mode.current(), requested);
        }
    }

    #[test]
    fn latest_request_replaces_the_pending_mode() {
        let mode = ModeState::new(Mode::Dpu);
        mode.stage(Mode::Nic);
        mode.stage(Mode::Dpu);
        mode.on_power_on();
        assert_eq!(mode.current(), Mode::Dpu);
    }
}
