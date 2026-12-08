/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

// The umask belongs to the whole process, so this test is the only one in its test binary
#![cfg(unix)]

use aws_types::os_shim_internal::{FilePermissions, Fs};
use std::os::unix::fs::PermissionsExt;

#[tokio::test]
async fn new_file_modes_follow_the_umask() {
    let fs = Fs::real();
    for umask in [0o022, 0o000, 0o077, 0o277] {
        // Made before the umask changes: a umask without owner write would make it read-only
        let dir = tempfile::tempdir().expect("create temp dir");
        let mode = |name: &str| {
            std::fs::metadata(dir.path().join(name))
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777
        };

        // SAFETY: `umask` only swaps the process's mask, with no pointers involved
        let previous = unsafe { libc::umask(umask) };
        // `std::fs::write` creates a file with the default mode for the umask
        std::fs::write(dir.path().join("reference.txt"), b"x").expect("create reference file");
        fs.write(dir.path().join("owner-only.txt"), b"x")
            .await
            .expect("write succeeds");
        fs.write_with_permissions(
            dir.path().join("unrestricted.txt"),
            b"x",
            FilePermissions::Unrestricted,
        )
        .await
        .expect("write succeeds");
        // SAFETY: as above
        unsafe { libc::umask(previous) };

        // The umask applies to the mode a file is created with, and nothing changes it afterwards
        assert_eq!(
            mode("reference.txt") & 0o600,
            mode("owner-only.txt"),
            "umask {umask:03o}"
        );
        assert_eq!(
            mode("reference.txt"),
            mode("unrestricted.txt"),
            "umask {umask:03o}"
        );
    }
}
