/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Abstractions for testing code that interacts with the operating system:
//! - Reading environment variables
//! - Reading from the file system

use std::collections::HashMap;
use std::env::VarError;
use std::ffi::OsString;
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::os_shim_internal::fs::Fake;

/// File system abstraction
///
/// Simple abstraction enabling in-memory mocking of the file system
///
/// # Examples
/// Construct a file system which delegates to `std::fs`:
/// ```rust
/// let fs = aws_types::os_shim_internal::Fs::real();
/// ```
///
/// Construct an in-memory file system for testing:
/// ```rust
/// use std::collections::HashMap;
/// let fs = aws_types::os_shim_internal::Fs::from_map({
///     let mut map = HashMap::new();
///     map.insert("/home/.aws/config".to_string(), "[default]\nregion = us-east-1");
///     map
/// });
/// ```
#[derive(Clone, Debug)]
pub struct Fs(fs::Inner);

impl Default for Fs {
    fn default() -> Self {
        Fs::real()
    }
}

impl Fs {
    /// Create `Fs` representing a real file system.
    pub fn real() -> Self {
        Fs(fs::Inner::Real)
    }

    /// Create `Fs` from a map of `OsString` to `Vec<u8>`.
    pub fn from_raw_map(fs: HashMap<OsString, Vec<u8>>) -> Self {
        Fs(fs::Inner::Fake(Arc::new(Fake::MapFs(Mutex::new(fs)))))
    }

    /// Create `Fs` from a map of `String` to `Vec<u8>`.
    pub fn from_map(data: HashMap<String, impl Into<Vec<u8>>>) -> Self {
        let fs = data
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        Self::from_raw_map(fs)
    }

    /// Create a test filesystem rooted in real files
    ///
    /// Creates a test filesystem from the contents of `test_directory` rooted into `namespaced_to`.
    ///
    /// Example:
    /// Given:
    /// ```bash
    /// $ ls
    /// ./my-test-dir/aws-config
    /// ./my-test-dir/aws-config/config
    /// $ cat ./my-test-dir/aws-config/config
    /// test-config
    /// ```
    /// ```rust,no_run
    /// # async fn docs() {
    /// use aws_types::os_shim_internal::{Env, Fs};
    /// let env = Env::from_slice(&[("HOME", "/Users/me")]);
    /// let fs = Fs::from_test_dir("my-test-dir/aws-config", "/Users/me/.aws/config");
    /// assert_eq!(fs.read_to_end("/Users/me/.aws/config").await.unwrap(), b"test-config");
    /// # }
    pub fn from_test_dir(
        test_directory: impl Into<PathBuf>,
        namespaced_to: impl Into<PathBuf>,
    ) -> Self {
        Self(fs::Inner::Fake(Arc::new(Fake::NamespacedFs {
            real_path: test_directory.into(),
            namespaced_to: namespaced_to.into(),
        })))
    }

    /// Create a fake process environment from a slice of tuples.
    ///
    /// # Examples
    /// ```rust
    /// # async fn example() {
    /// use aws_types::os_shim_internal::Fs;
    /// let mock_fs = Fs::from_slice(&[
    ///     ("config", "[default]\nretry_mode = \"standard\""),
    /// ]);
    /// assert_eq!(mock_fs.read_to_end("config").await.unwrap(), b"[default]\nretry_mode = \"standard\"");
    /// # }
    /// ```
    pub fn from_slice<'a>(files: &[(&'a str, &'a str)]) -> Self {
        let fs: HashMap<String, Vec<u8>> = files
            .iter()
            .map(|(k, v)| {
                let k = (*k).to_owned();
                let v = v.as_bytes().to_vec();
                (k, v)
            })
            .collect();

        Self::from_map(fs)
    }

    /// Read the entire contents of a file
    ///
    /// _Note: This function is currently `async` primarily for forward compatibility. Currently,
    /// this function does not use Tokio (or any other runtime) to perform IO, the IO is performed
    /// directly within the function._
    pub async fn read_to_end(&self, path: impl AsRef<Path>) -> std::io::Result<Vec<u8>> {
        use fs::Inner;
        let path = path.as_ref();
        match &self.0 {
            // TODO(https://github.com/awslabs/aws-sdk-rust/issues/867): Use async IO below
            Inner::Real => std::fs::read(path),
            Inner::Fake(fake) => match fake.as_ref() {
                Fake::MapFs(fs) => fs
                    .lock()
                    .unwrap()
                    .get(path.as_os_str())
                    .cloned()
                    .ok_or_else(|| std::io::ErrorKind::NotFound.into()),
                Fake::NamespacedFs {
                    real_path,
                    namespaced_to,
                } => {
                    let actual_path = path
                        .strip_prefix(namespaced_to)
                        .map_err(|_| std::io::Error::from(std::io::ErrorKind::NotFound))?;
                    std::fs::read(real_path.join(actual_path))
                }
            },
        }
    }

    /// Write a slice as the entire contents of a file.
    /// A new file gets [`FilePermissions::UserReadWrite`].
    pub async fn write(
        &self,
        path: impl AsRef<Path>,
        contents: impl AsRef<[u8]>,
    ) -> std::io::Result<()> {
        self.write_with_permissions(path, contents, FilePermissions::UserReadWrite)
            .await
    }

    /// Write a slice as the entire contents of a file.
    /// A new file gets `permissions`; an existing file keeps its own.
    pub async fn write_with_permissions(
        &self,
        path: impl AsRef<Path>,
        contents: impl AsRef<[u8]>,
        permissions: FilePermissions,
    ) -> std::io::Result<()> {
        use fs::Inner;
        match &self.0 {
            // TODO(https://github.com/awslabs/aws-sdk-rust/issues/867): Use async IO below
            Inner::Real => {
                use std::io::Write;

                let mut file = fs::open_options(permissions).open(path)?;
                file.write_all(contents.as_ref())?;
            }
            Inner::Fake(fake) => match fake.as_ref() {
                Fake::MapFs(fs) => {
                    fs.lock()
                        .unwrap()
                        .insert(path.as_ref().as_os_str().into(), contents.as_ref().to_vec());
                }
                Fake::NamespacedFs {
                    real_path,
                    namespaced_to,
                } => {
                    let actual_path = path
                        .as_ref()
                        .strip_prefix(namespaced_to)
                        .map_err(|_| std::io::Error::from(std::io::ErrorKind::NotFound))?;
                    std::fs::write(real_path.join(actual_path), contents)?;
                }
            },
        }
        Ok(())
    }
}

mod fs {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug)]
    pub(super) enum Inner {
        Real,
        Fake(Arc<Fake>),
    }

    #[derive(Debug)]
    pub(super) enum Fake {
        MapFs(Mutex<HashMap<OsString, Vec<u8>>>),
        NamespacedFs {
            real_path: PathBuf,
            namespaced_to: PathBuf,
        },
    }

    /// Options that open a file to replace its contents, creating it if it doesn't exist.
    ///
    /// On unix, with [`super::FilePermissions::UserReadWrite`], a missing file is created with
    /// mode `0o600` by the same call that creates it. An existing file keeps its mode.
    pub(super) fn open_options(permissions: super::FilePermissions) -> std::fs::OpenOptions {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        if permissions == super::FilePermissions::UserReadWrite {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = permissions;
        options
    }
}

/// Permissions for a file created by [`Fs::write_with_permissions`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FilePermissions {
    /// Owner read and write only (`0o600`) on unix.
    #[default]
    UserReadWrite,
    /// The platform default (on unix, `0o666` minus the umask).
    Unrestricted,
}

/// Environment variable abstraction
///
/// Environment variables are global to a process, and, as such, are difficult to test with a multi-
/// threaded test runner like Rust's. This enables loading environment variables either from the
/// actual process environment ([`std::env::var`]) or from a hash map.
///
/// Process environments are cheap to clone:
/// - Faked process environments are wrapped in an internal Arc
/// - Real process environments are pointer-sized
#[derive(Clone, Debug)]
pub struct Env(env::Inner);

impl Default for Env {
    fn default() -> Self {
        Self::real()
    }
}

impl Env {
    /// Retrieve a value for the given `k` and return `VarError` is that key is not present.
    pub fn get(&self, k: &str) -> Result<String, VarError> {
        use env::Inner;
        match &self.0 {
            Inner::Real => std::env::var(k),
            Inner::Fake(map) => map.get(k).cloned().ok_or(VarError::NotPresent),
        }
    }

    /// Create a fake process environment from a slice of tuples.
    ///
    /// # Examples
    /// ```rust
    /// use aws_types::os_shim_internal::Env;
    /// let mock_env = Env::from_slice(&[
    ///     ("HOME", "/home/myname"),
    ///     ("AWS_REGION", "us-west-2")
    /// ]);
    /// assert_eq!(mock_env.get("HOME").unwrap(), "/home/myname");
    /// ```
    pub fn from_slice<'a>(vars: &[(&'a str, &'a str)]) -> Self {
        let map: HashMap<_, _> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Self::from(map)
    }

    /// Create a process environment that uses the real process environment
    ///
    /// Calls will be delegated to [`std::env::var`].
    pub fn real() -> Self {
        Self(env::Inner::Real)
    }
}

impl From<HashMap<String, String>> for Env {
    fn from(hash_map: HashMap<String, String>) -> Self {
        Self(env::Inner::Fake(Arc::new(hash_map)))
    }
}

mod env {
    use std::collections::HashMap;
    use std::sync::Arc;

    #[derive(Clone, Debug)]
    pub(super) enum Inner {
        Real,
        Fake(Arc<HashMap<String, String>>),
    }
}

#[cfg(test)]
mod test {
    use std::env::VarError;

    use crate::os_shim_internal::{Env, FilePermissions, Fs};

    #[test]
    fn env_works() {
        let env = Env::from_slice(&[("FOO", "BAR")]);
        assert_eq!(env.get("FOO").unwrap(), "BAR");
        assert_eq!(
            env.get("OTHER").expect_err("no present"),
            VarError::NotPresent
        )
    }

    #[tokio::test]
    async fn fs_from_test_dir_works() {
        let fs = Fs::from_test_dir(".", "/users/test-data");
        let _ = fs
            .read_to_end("/users/test-data/Cargo.toml")
            .await
            .expect("file exists");

        let _ = fs
            .read_to_end("doesntexist")
            .await
            .expect_err("file doesnt exists");
    }

    #[tokio::test]
    async fn fs_round_trip_file_with_real() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("test-file");

        let fs = Fs::real();
        fs.read_to_end(&path)
            .await
            .expect_err("file doesn't exist yet");

        fs.write(&path, b"test").await.expect("success");

        let result = fs.read_to_end(&path).await.expect("success");
        assert_eq!(b"test", &result[..]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn real_fs_write_sets_owner_only_permissions_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("secret.txt");
        let fs = Fs::real();

        fs.write(&path, b"sensitive").await.expect("write succeeds");

        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777; // mask off file type bits, keep only permission bits
        assert_eq!(mode, 0o600, "file should be owner read/write only");
    }

    #[cfg(unix)]
    #[test]
    fn new_files_are_created_without_group_or_other_access() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create temp dir");
        let file = super::fs::open_options(FilePermissions::UserReadWrite)
            .open(dir.path().join("new.txt"))
            .expect("create file");

        // The mode comes from the call that created the file, and nothing changes it afterwards
        let mode = file.metadata().expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode & 0o077, 0, "created with mode {mode:o}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn real_fs_write_keeps_the_mode_of_an_existing_file() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        // Neither setting narrows a broader mode or widens a narrower one
        for (permissions, existing_mode) in [
            (FilePermissions::UserReadWrite, 0o644),
            (FilePermissions::Unrestricted, 0o600),
        ] {
            let dir = tempfile::tempdir().expect("create temp dir");
            let path = dir.path().join("shared.txt");
            std::fs::write(&path, b"previous contents").expect("create existing file");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(existing_mode))
                .expect("set permissions");
            let inode = std::fs::metadata(&path).expect("metadata").ino();
            // Writing in place doesn't need write access to the directory
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555))
                .expect("set directory permissions");

            let result = Fs::real()
                .write_with_permissions(&path, b"new", permissions)
                .await;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
                .expect("restore directory permissions");

            result.expect("write succeeds");
            assert_eq!(b"new", &std::fs::read(&path).expect("read file")[..]);
            let metadata = std::fs::metadata(&path).expect("metadata");
            assert_eq!(inode, metadata.ino(), "file should be written in place");
            assert_eq!(
                metadata.permissions().mode() & 0o777,
                existing_mode,
                "{permissions:?}: an existing file keeps the mode its owner set"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unrestricted_new_files_get_the_default_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create temp dir");
        // `std::fs::write` creates a file with the default mode for this process's umask
        let reference = dir.path().join("reference.txt");
        std::fs::write(&reference, b"x").expect("create reference file");
        let path = dir.path().join("unrestricted.txt");

        Fs::real()
            .write_with_permissions(&path, b"x", FilePermissions::Unrestricted)
            .await
            .expect("write succeeds");

        let mode = |path: &std::path::Path| {
            std::fs::metadata(path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(&reference), mode(&path));
    }

    #[test]
    fn file_permissions_default_to_user_read_write() {
        assert_eq!(FilePermissions::UserReadWrite, FilePermissions::default());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn real_fs_write_fails_on_an_existing_read_only_file() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("read-only.txt");
        std::fs::write(&path, b"previous").expect("create existing file");
        if std::fs::metadata(&path).expect("metadata").uid() == 0 {
            // root can write any file, so there is nothing to check
            return;
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400))
            .expect("set permissions");

        let err = Fs::real()
            .write(&path, b"new")
            .await
            .expect_err("write fails");

        assert_eq!(std::io::ErrorKind::PermissionDenied, err.kind());
        assert_eq!(b"previous", &std::fs::read(&path).expect("read file")[..]);
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            0o400, mode,
            "the mode isn't changed to make the write succeed"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn real_fs_write_through_a_symlink_keeps_the_target_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("create temp dir");
        let target = dir.path().join("target.txt");
        std::fs::write(&target, b"previous contents").expect("create target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640))
            .expect("set permissions");
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).expect("create symlink");

        Fs::real()
            .write(&link, b"new")
            .await
            .expect("write succeeds");

        let link_metadata = std::fs::symlink_metadata(&link).expect("link metadata");
        assert!(link_metadata.file_type().is_symlink(), "the link is kept");
        assert_eq!(b"new", &std::fs::read(&target).expect("read target")[..]);
        let mode = std::fs::metadata(&target)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(0o640, mode, "the target keeps its mode");
    }
}
