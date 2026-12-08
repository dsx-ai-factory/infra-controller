// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::io::Read;
use std::os::unix::fs::PermissionsExt;

/// Replaces an executable completely and preserves the installed copy if its image source is absent.
/// Existing CNI readers retain the previous executable so publication cannot overwrite its contents.
#[test]
fn installation_replaces_executable_and_preserves_it_on_source_failure() {
    // Use different old and new contents so a failed replacement cannot pass as successful installation.
    let directory = tempfile::tempdir().expect("CNI directory");
    let source = directory.path().join("image-ipam");
    let installed = directory.path().join("nico-service-vpc-ipam");
    std::fs::write(&source, b"new executable").expect("image executable");
    std::fs::write(&installed, b"old executable").expect("installed executable");

    // Keep the previous executable open to distinguish replacement from overwriting its contents.
    let mut previous_executable =
        std::fs::File::open(&installed).expect("open previous executable");

    // Publish the image executable with host-executable permissions.
    crate::install_service_vpc_ipam(&source, directory.path()).expect("atomic installation");
    assert_eq!(
        std::fs::read(&installed).expect("installed contents"),
        b"new executable"
    );
    assert_eq!(
        std::fs::metadata(&installed)
            .expect("installed mode")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );

    // Existing CNI readers must keep the complete previous executable after publication.
    let mut previous_executable_contents = Vec::new();
    previous_executable
        .read_to_end(&mut previous_executable_contents)
        .expect("read previous executable");
    assert_eq!(previous_executable_contents, b"old executable");

    // A missing source must fail without disturbing the executable retained for CNI teardown.
    std::fs::remove_file(&source).expect("remove image source");
    assert!(crate::install_service_vpc_ipam(&source, directory.path()).is_err());
    assert_eq!(
        std::fs::read(&installed).expect("retained contents"),
        b"new executable"
    );
}

/// Preserves the installed executable when its source opens but cannot be read, preventing a
/// failed update from publishing an empty executable that would break later CNI teardown.
#[cfg(target_os = "linux")]
#[test]
fn installation_preserves_executable_on_source_read_failure() {
    // Use a directory source to fail during copying after File::open has succeeded on Linux.
    let directory = tempfile::tempdir().expect("CNI directory");
    let source = directory.path().join("image-ipam");
    let installed = directory.path().join("nico-service-vpc-ipam");
    std::fs::create_dir(&source).expect("unreadable image source");
    std::fs::File::open(&source).expect("directory source opens before copying");
    std::fs::write(&installed, b"retained executable").expect("installed executable");

    // Attempt replacement with an unreadable source while a usable executable remains installed.
    let error = crate::install_service_vpc_ipam(&source, directory.path())
        .expect_err("source read must fail");

    // Identify the read failure so an unrelated installation error cannot satisfy the preservation proof.
    assert_eq!(
        error
            .downcast_ref::<std::io::Error>()
            .expect("source read error")
            .kind(),
        std::io::ErrorKind::IsADirectory
    );
    // Retain the installed bytes so CNI teardown can still use the executable after replacement fails.
    assert_eq!(
        std::fs::read(&installed).expect("retained contents"),
        b"retained executable"
    );
}
