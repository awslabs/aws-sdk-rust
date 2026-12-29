/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

/* Automatically managed default lints */
#![cfg_attr(docsrs, feature(doc_cfg))]
/* End of automatically managed default lints */
//! Provides functions for calculating Sigv4 signing keys, signatures, and
//! optional utilities for signing HTTP requests and Event Stream messages.
//!
//! # Crypto backends
//!
//! HMAC-SHA256, SHA-256, and (under the `sigv4a` feature) ECDSA-P256 signing are performed by
//! one of three backends, chosen by feature at compile time:
//!
//! | Selected by | Implementation | FIPS 140-3 validated |
//! |---|---|---|
//! | nothing (the default) | the [RustCrypto](https://github.com/RustCrypto) crates | no |
//! | `aws-lc-rs` | [aws-lc-rs](https://github.com/aws/aws-lc-rs) on the standard AWS-LC build | no |
//! | `aws-lc-rs-fips` | aws-lc-rs on the FIPS build of AWS-LC | yes, for the module it binds |
//! | `openssl` | the system OpenSSL library | depends on the OpenSSL installation and its runtime configuration |
//!
//! On OpenSSL 3, the same library can sign through the default provider or the FIPS provider,
//! depending on the runtime configuration.
//!
//! For SigV4a, AWS-LC runs the SP 800-108 key derivation function inside the module. The OpenSSL
//! backend implements it in Rust using OpenSSL's HMAC, so it does not use the module's KBKDF service.
//!
//! `aws-lc-rs-fips` takes precedence over `aws-lc-rs`, either over `openssl`, and any of them over
//! RustCrypto, so enabling more than one — which Cargo feature unification does routinely —
//! resolves to the strongest backend rather than failing to build.
//!
//! ## Platform support
//!
//! RustCrypto is the default because the AWS-LC backends do not cover every target the SDK builds.
//! Both are per-target; see
//! [aws-lc-rs platform support](https://aws.github.io/aws-lc-rs/platform_support.html) for the
//! authoritative table. `aws-lc-rs` needs a C toolchain for the target, libc headers included: it
//! does not support `wasm32-unknown-unknown`, which this SDK builds, and the WASM targets it does
//! support need a wasi-sdk or emscripten toolchain. `aws-lc-rs-fips` additionally needs CMake, Go
//! and Perl, and covers fewer targets still, notably not i686, WASM, iOS or Android. Enabling
//! either on an unsupported target fails while building `aws-lc-sys` or `aws-lc-fips-sys`, before
//! this crate is reached.
//!
//! Which AWS-LC-FIPS module `aws-lc-rs-fips` binds follows the resolved `aws-lc-rs` version; this
//! crate's `Cargo.toml` documents the declared floor.
//!
//! `openssl` links the OpenSSL already on the system rather than building one, so that build needs
//! its development headers and a way to find them: `pkg-config` and `libssl-dev`, or the
//! equivalent, on Unix, and on Windows an installation discoverable through `vcpkg`. `OPENSSL_DIR`
//! points the build at a specific one. This crate never enables the `openssl` crate's `vendored`
//! feature, so nothing here falls back to compiling OpenSSL from source. A dependency declaration
//! reaches no further than that: features are additive, so another crate in the same graph
//! enabling `openssl/vendored` enables it for the whole build. `OPENSSL_NO_VENDOR=1` is what
//! settles it for a build either way.
//!
//! OpenSSL 3 resolves algorithms through providers at call time. If the active provider cannot
//! supply a required algorithm, signing functions that return `Result` report a `SigningError`;
//! the infallible signature and key-generation helpers panic.
//!
//! ## What ends up in the dependency tree
//!
//! Selecting an AWS-LC backend changes which implementation runs, but `hmac` and `sha2` are not
//! behind a feature, so they are compiled either way. To keep them out of the build as well,
//! set the `aws_sdk_fips_only` cfg, which is what their `[target."cfg(not(aws_sdk_fips_only))"]`
//! declaration responds to:
//!
//! ```sh
//! RUSTFLAGS="--cfg aws_sdk_fips_only" \
//!   cargo build --no-default-features --features sign-http,http1,aws-lc-rs-fips
//! ```
//!
//! `RUSTFLAGS` overrides `.cargo/config.toml`'s `[build] rustflags` rather than adding to it, so
//! append where a pipeline already sets one: `RUSTFLAGS="${RUSTFLAGS:-} --cfg aws_sdk_fips_only"`.
//!
//! A Cargo feature could not do this: features are additive, so "RustCrypto unless AWS-LC" cannot
//! be expressed as one. `RUSTFLAGS` is global, so one flag also covers `aws-smithy-checksums`.
//!
//! `openssl` behaves the same way: it imposes the system library requirement above whether or not
//! it is the backend that wins, so a build that unifies it with `aws-lc-rs` runs AWS-LC and still
//! links OpenSSL.
//!
//! Under `--cfg aws_sdk_fips_only`, `openssl` is enough for `aws-sigv4`. If your build also
//! includes `aws-smithy-checksums`, that crate needs an AWS-LC feature because it has no
//! OpenSSL backend.
//!
//! S3 is currently the only AWS service that models `@httpChecksum`. To keep signing S3 requests
//! with OpenSSL, depend directly on `aws-smithy-checksums` with its `aws-lc-rs` or `aws-lc-rs-fips`
//! feature. Enabling `aws-sdk-s3/aws-lc-fips` also enables `aws-sigv4/aws-lc-rs-fips`, which takes
//! precedence over `openssl` for signing.
//!
//! `p256`, `ecdsa`, `hmac`, and `sha2` are the RustCrypto dependencies. The
//! `aws_sdk_fips_only` cfg removes them from the normal/build graph even when `sigv4a` is enabled;
//! `p256` remains as a dev-dependency so tests can verify signatures from the other backends.
//! `crypto-bigint` does the FIPS 186-5 A.2.2 candidate test in
//! [`sign::v4a::generate_signing_key`], with the derivation itself going through the backend.
//!
//! SigV4 output does not depend on the backend: HMAC-SHA256 is deterministic, and all three are
//! held to the same known-answer vectors and signing test suite in source.
//!
//! SigV4a output does. ECDSA leaves the per-signature nonce to the implementation. RustCrypto
//! derives it per RFC 6979, so the same inputs always produce the same signature and
//! [`sign::v4a`]'s tests compare it against `p256`'s own signer byte for byte; AWS-LC and OpenSSL
//! both randomize it, so signing one input twice yields two different signatures and those tests
//! verify instead. All of them are valid over the same string to sign.

#![allow(clippy::derive_partial_eq_without_eq)]
#![warn(
    missing_docs,
    rustdoc::missing_crate_level_docs,
    missing_debug_implementations,
    rust_2018_idioms,
    unreachable_pub
)]

use std::fmt;

pub mod sign;

mod crypto;
mod date_time;

#[cfg(feature = "sign-eventstream")]
pub mod event_stream;

#[cfg(feature = "sign-http")]
pub mod http_request;

/// The version of the signing algorithm to use
#[derive(Debug, Eq, PartialEq, Copy, Clone)]
#[non_exhaustive]
pub enum SignatureVersion {
    /// The SigV4 signing algorithm.
    V4,
    /// The SigV4a signing algorithm.
    V4a,
}

impl fmt::Display for SignatureVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SignatureVersion::V4 => write!(f, "SigV4"),
            SignatureVersion::V4a => write!(f, "SigV4a"),
        }
    }
}

/// Container for the signed output and the signature.
///
/// This is returned by signing functions, and the signed output will be
/// different based on what is being signed (for example, an event stream
/// message, or an HTTP request).
pub struct SigningOutput<T> {
    output: T,
    signature: String,
}

/// Formats the output with the signature redacted.
impl<T: fmt::Debug> fmt::Debug for SigningOutput<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningOutput")
            .field("output", &self.output)
            .field("signature", &"** REDACTED **")
            .finish()
    }
}

impl<T> SigningOutput<T> {
    /// Creates a new [`SigningOutput`]
    pub fn new(output: T, signature: String) -> Self {
        Self { output, signature }
    }

    /// Returns the signed output
    pub fn output(&self) -> &T {
        &self.output
    }

    /// Returns the signature as a lowercase hex string
    pub fn signature(&self) -> &str {
        &self.signature
    }

    /// Decomposes the `SigningOutput` into a tuple of the signed output and the signature
    pub fn into_parts(self) -> (T, String) {
        (self.output, self.signature)
    }
}
