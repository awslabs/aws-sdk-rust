/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Permissions for the token cache files that aws-config creates.

use aws_types::os_shim_internal::{Env, FilePermissions};

/// `USER_READ_WRITE`, the default, creates cache files that only their owner can read and write.
/// `UNRESTRICTED` creates them with the default permissions for the process's umask.
const RESTRICT_FILE_PERMISSIONS: &str = "AWS_RESTRICT_FILE_PERMISSIONS";

/// Returns the permissions for a new cache file, from `AWS_RESTRICT_FILE_PERMISSIONS`.
///
/// Values are case-insensitive. An unrecognized value is logged and ignored, so a typo keeps the
/// default instead of failing the credentials provider.
pub(crate) fn cache_file_permissions(env: &Env) -> FilePermissions {
    let Ok(value) = env.get(RESTRICT_FILE_PERMISSIONS) else {
        return FilePermissions::UserReadWrite;
    };
    if value.eq_ignore_ascii_case("USER_READ_WRITE") {
        FilePermissions::UserReadWrite
    } else if value.eq_ignore_ascii_case("UNRESTRICTED") {
        FilePermissions::Unrestricted
    } else {
        tracing::warn!(
            value = %value,
            "ignoring invalid `AWS_RESTRICT_FILE_PERMISSIONS` value: expected `USER_READ_WRITE` or `UNRESTRICTED`"
        );
        FilePermissions::UserReadWrite
    }
}

#[cfg(test)]
mod tests {
    use super::cache_file_permissions;
    use aws_types::os_shim_internal::{Env, FilePermissions};

    #[test]
    fn user_read_write_is_the_default() {
        assert_eq!(
            FilePermissions::UserReadWrite,
            cache_file_permissions(&Env::from_slice(&[]))
        );
    }

    #[test]
    #[tracing_test::traced_test]
    fn values_are_case_insensitive() {
        for (value, expected) in [
            ("USER_READ_WRITE", FilePermissions::UserReadWrite),
            ("user_read_write", FilePermissions::UserReadWrite),
            ("UNRESTRICTED", FilePermissions::Unrestricted),
            ("Unrestricted", FilePermissions::Unrestricted),
        ] {
            let env = Env::from_slice(&[("AWS_RESTRICT_FILE_PERMISSIONS", value)]);
            assert_eq!(expected, cache_file_permissions(&env), "{value}");
        }
        assert!(
            !logs_contain("ignoring invalid"),
            "a valid value is not reported as invalid"
        );
    }

    #[test]
    #[tracing_test::traced_test]
    fn an_invalid_value_keeps_the_default() {
        // Only the two names are accepted: an empty or padded value is invalid too
        let invalid = [
            "OPEN",
            "",
            " UNRESTRICTED",
            "UNRESTRICTED ",
            "USER-READ-WRITE",
        ];
        for value in invalid {
            let env = Env::from_slice(&[("AWS_RESTRICT_FILE_PERMISSIONS", value)]);
            assert_eq!(
                FilePermissions::UserReadWrite,
                cache_file_permissions(&env),
                "{value:?}"
            );
        }
        logs_assert(|lines: &[&str]| {
            let warnings = lines
                .iter()
                .filter(|line| {
                    line.contains(" WARN ")
                        && line.contains("ignoring invalid `AWS_RESTRICT_FILE_PERMISSIONS` value")
                })
                .count();
            match warnings == invalid.len() {
                true => Ok(()),
                false => Err(format!("{warnings} warnings for {} values", invalid.len())),
            }
        });
        assert!(logs_contain("value=OPEN"), "the warning names the value");
    }
}
