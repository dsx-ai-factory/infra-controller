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

// dhcp package is built for x86_64 and aarch64 architectures
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn main() {
    use std::env;
    use std::path::PathBuf;

    println!("cargo:rerun-if-env-changed=KEA_INCLUDE_PATH");
    println!("cargo:rerun-if-env-changed=KEA_LIB_PATH");

    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=cbindgen.toml");
    println!("cargo:rerun-if-changed=src");

    let kea_include_path =
        env::var("KEA_INCLUDE_PATH").unwrap_or_else(|_| "/usr/include/kea".to_string());

    #[cfg(target_arch = "x86_64")]
    let default_kea_lib_path = PathBuf::from("/usr/lib/x86_64-linux-gnu");
    #[cfg(target_arch = "aarch64")]
    let default_kea_lib_path = PathBuf::from("/usr/lib/aarch64-linux-gnu");

    let kea_lib_paths = env::var_os("KEA_LIB_PATH")
        .map(|path| vec![PathBuf::from(path)])
        .unwrap_or_else(|| {
            // pkg-config variables are host paths and do not apply the cross-compilation sysroot.
            let metadata_path = if env::var_os("HOST") == env::var_os("TARGET") {
                pkg_config::get_variable("kea", "libdir")
                    .ok()
                    .filter(|path| !path.is_empty())
            } else {
                None
            };
            metadata_path
                .map(PathBuf::from)
                .into_iter()
                .chain([default_kea_lib_path.join("kea"), default_kea_lib_path])
                .collect()
        });
    let (kea_lib_path, kea_dhcp_lib) = build_support::find_kea_dhcp_library(&kea_lib_paths)
        .unwrap_or_else(|error| panic!("{error}"));

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by Cargo"));
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by Cargo");
    cbindgen::Builder::new()
        .with_crate(manifest_dir)
        .with_config(cbindgen::Config::from_file("cbindgen.toml").expect("Config file missing"))
        .generate()
        .expect("Unable to generate bindings")
        .write_to_file(out_dir.join("carbide_rust.h"));

    cc::Build::new()
        .cpp(true)
        .files([
            "src/kea/logger.cc",
            "src/kea/loader.cc",
            "src/kea/callouts.cc",
            "src/kea/carbide_logger.cc",
        ])
        // Angle-bracket includes resolve the generated header here even if
        // an older build left a copy beside the C++ sources.
        .include(out_dir)
        .include(kea_include_path)
        .pic(true)
        .compile("keashim");

    println!("cargo:rustc-link-search=native={}", kea_lib_path.display());
    println!("cargo:rustc-link-lib=keashim");
    println!("cargo:rustc-link-lib=stdc++");
    println!("cargo:rustc-link-lib=kea-asiolink");
    println!("cargo:rustc-link-lib=kea-dhcpsrv");
    println!("cargo:rustc-link-lib={kea_dhcp_lib}");
    println!("cargo:rustc-link-lib=kea-hooks");
    println!("cargo:rustc-link-lib=kea-log");
    println!("cargo:rustc-link-lib=kea-util");
    println!("cargo:rustc-link-lib=kea-exceptions");
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod build_support {
    use std::fmt::Write;
    use std::path::{Path, PathBuf};

    pub(crate) fn find_kea_dhcp_library(
        lib_paths: &[PathBuf],
    ) -> Result<(&Path, &'static str), String> {
        for lib_path in lib_paths {
            // Autotools calls this library kea-dhcp++; Meson calls it kea-dhcp.
            for name in ["kea-dhcp++", "kea-dhcp"] {
                if ["so", "a"]
                    .iter()
                    .any(|extension| lib_path.join(format!("lib{name}.{extension}")).is_file())
                {
                    return Ok((lib_path, name));
                }
            }
        }

        let mut message = String::from("No linkable libkea-dhcp++ or libkea-dhcp found in [");
        for (index, path) in lib_paths.iter().enumerate() {
            if index != 0 {
                message.push_str(", ");
            }
            write!(message, "{}", path.display()).expect("writing to a String cannot fail");
        }
        message.push_str(
            "]. Install the Kea development package or set KEA_LIB_PATH to its library directory.",
        );
        Err(message)
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn main() {}
