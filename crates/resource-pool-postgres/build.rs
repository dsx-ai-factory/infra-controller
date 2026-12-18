// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

fn main() {
    // Stable SQLx builds must notice newly added migration files as well as edits.
    println!("cargo:rerun-if-changed=migrations");
}
