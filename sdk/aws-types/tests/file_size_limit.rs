/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

// The file size limit and the signal it sends belong to the whole process, so this test is the
// only one in its test binary
#![cfg(unix)]

use aws_types::os_shim_internal::Fs;

#[tokio::test]
async fn real_fs_write_reports_write_errors() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointers passed are to live `rlimit` values
    unsafe {
        // With the signal ignored, writing past the limit returns an error instead of ending the
        // process
        assert_ne!(libc::SIG_ERR, libc::signal(libc::SIGXFSZ, libc::SIG_IGN));
        assert_eq!(0, libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit));
        let no_bytes = libc::rlimit {
            rlim_cur: 0,
            rlim_max: limit.rlim_max,
        };
        assert_eq!(0, libc::setrlimit(libc::RLIMIT_FSIZE, &no_bytes));
    }

    // The file is created, then writing goes past the 0-byte size limit
    let result = Fs::real()
        .write(dir.path().join("file.txt"), b"contents")
        .await;
    // SAFETY: as above
    assert_eq!(0, unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) });
    assert_eq!(
        std::io::ErrorKind::FileTooLarge,
        result.expect_err("write fails").kind()
    );
}
