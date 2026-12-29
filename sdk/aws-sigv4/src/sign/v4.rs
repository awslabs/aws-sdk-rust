/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use crate::crypto::{sha256, Error as CryptoError, HmacSha256, Sha256Hasher};
use crate::{
    date_time::{format_date, format_date_time},
    http_request::SigningError,
    SigningOutput,
};
use aws_credential_types::Credentials;
use aws_smithy_runtime_api::{client::identity::Identity, http::Headers};
use bytes::Bytes;
use std::time::SystemTime;

/// HashedPayload = Lowercase(HexEncode(Hash(requestPayload)))
#[allow(dead_code)] // Unused when compiling without certain features
pub(crate) fn sha256_hex_string(bytes: impl AsRef<[u8]>) -> Result<String, CryptoError> {
    Ok(hex::encode(sha256(bytes.as_ref())?))
}

/// `sha256_hex_string` of `value.to_string()`, without building that string: the
/// `Display` output is fed to the hasher as it is written.
pub(crate) fn sha256_hex_string_of_display(
    value: &impl std::fmt::Display,
) -> Result<String, CryptoError> {
    struct HashWriter {
        hasher: Sha256Hasher,
        error: Option<CryptoError>,
    }

    impl std::fmt::Write for HashWriter {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.hasher.update(s.as_bytes()).map_err(|error| {
                self.error = Some(error);
                std::fmt::Error
            })
        }
    }

    let mut writer = HashWriter {
        hasher: Sha256Hasher::new()?,
        error: None,
    };
    let result = std::fmt::write(&mut writer, format_args!("{value}"));
    if let Some(error) = writer.error {
        return Err(error);
    }
    result.expect("a Display impl returned an error");
    Ok(hex::encode(writer.hasher.finalize()?))
}

/// `sha256_hex_string` of an empty input.
pub(crate) const EMPTY_PAYLOAD_SHA256: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Calculates a Sigv4 signature
///
/// # Panics
/// Panics if the selected cryptographic backend fails. With OpenSSL, this can happen when its
/// provider configuration cannot supply HMAC-SHA256.
pub fn calculate_signature(signing_key: impl AsRef<[u8]>, string_to_sign: &[u8]) -> String {
    try_calculate_signature(signing_key, string_to_sign)
        .expect("the selected cryptographic backend must be available")
}

pub(crate) fn try_calculate_signature(
    signing_key: impl AsRef<[u8]>,
    string_to_sign: &[u8],
) -> Result<String, CryptoError> {
    let mut mac = HmacSha256::new(signing_key.as_ref())?;
    mac.update(string_to_sign);
    Ok(hex::encode(mac.finalize()?))
}

/// Generates a signing key for Sigv4
///
/// # Panics
/// Panics if the selected cryptographic backend fails. With OpenSSL, this can happen when its
/// provider configuration cannot supply HMAC-SHA256.
pub fn generate_signing_key(
    secret: &str,
    time: SystemTime,
    region: &str,
    service: &str,
) -> impl AsRef<[u8]> {
    try_generate_signing_key(secret, time, region, service)
        .expect("the selected cryptographic backend must be available")
}

pub(crate) fn try_generate_signing_key(
    secret: &str,
    time: SystemTime,
    region: &str,
    service: &str,
) -> Result<[u8; 32], CryptoError> {
    // kSecret = your secret access key
    // kDate = HMAC("AWS4" + kSecret, Date)
    // kRegion = HMAC(kDate, Region)
    // kService = HMAC(kRegion, Service)
    // kSigning = HMAC(kService, "aws4_request")

    let secret = format!("AWS4{secret}");
    let mut mac = HmacSha256::new(secret.as_ref())?;
    mac.update(format_date(time).as_bytes());
    let tag = mac.finalize()?;

    // sign region
    let mut mac = HmacSha256::new(&tag)?;
    mac.update(region.as_bytes());
    let tag = mac.finalize()?;

    // sign service
    let mut mac = HmacSha256::new(&tag)?;
    mac.update(service.as_bytes());
    let tag = mac.finalize()?;

    // sign request
    let mut mac = HmacSha256::new(&tag)?;
    mac.update("aws4_request".as_bytes());
    mac.finalize()
}

/// Parameters to use when signing.
#[derive(Debug)]
#[non_exhaustive]
pub struct SigningParams<'a, S> {
    /// The identity to use when signing a request
    pub(crate) identity: &'a Identity,

    /// Region to sign for.
    pub(crate) region: &'a str,
    /// Service Name to sign for.
    ///
    /// NOTE: Endpoint resolution rules may specify a name that differs from the typical service name.
    pub(crate) name: &'a str,
    /// Timestamp to use in the signature (should be `SystemTime::now()` unless testing).
    pub(crate) time: SystemTime,

    /// Additional signing settings. These differ between HTTP and Event Stream.
    pub(crate) settings: S,
}

pub(crate) const HMAC_SHA256: &str = "AWS4-HMAC-SHA256";
const HMAC_SHA256_PAYLOAD: &str = "AWS4-HMAC-SHA256-PAYLOAD";
const HMAC_SHA256_TRAILER: &str = "AWS4-HMAC-SHA256-TRAILER";

impl<S> SigningParams<'_, S> {
    /// Returns the region that will be used to sign SigV4 requests
    pub fn region(&self) -> &str {
        self.region
    }

    /// Returns the signing name that will be used to sign requests
    pub fn name(&self) -> &str {
        self.name
    }

    /// Return the name of the algorithm used to sign requests
    pub fn algorithm(&self) -> &'static str {
        HMAC_SHA256
    }
}

impl<'a, S: Default> SigningParams<'a, S> {
    /// Returns a builder that can create new `SigningParams`.
    pub fn builder() -> signing_params::Builder<'a, S> {
        Default::default()
    }
}

/// Builder and error for creating [`SigningParams`]
pub mod signing_params {
    use super::SigningParams;
    use aws_smithy_runtime_api::client::identity::Identity;
    use std::error::Error;
    use std::fmt;
    use std::time::SystemTime;

    /// [`SigningParams`] builder error
    #[derive(Debug)]
    pub struct BuildError {
        reason: &'static str,
    }
    impl BuildError {
        fn new(reason: &'static str) -> Self {
            Self { reason }
        }
    }

    impl fmt::Display for BuildError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}", self.reason)
        }
    }

    impl Error for BuildError {}

    /// Builder that can create new [`SigningParams`]
    #[derive(Debug, Default)]
    pub struct Builder<'a, S> {
        identity: Option<&'a Identity>,
        region: Option<&'a str>,
        name: Option<&'a str>,
        time: Option<SystemTime>,
        settings: Option<S>,
    }

    impl<'a, S> Builder<'a, S> {
        builder_methods!(
            set_identity,
            identity,
            &'a Identity,
            "Sets the identity (required)",
            set_region,
            region,
            &'a str,
            "Sets the region (required)",
            set_name,
            name,
            &'a str,
            "Sets the name (required)",
            set_time,
            time,
            SystemTime,
            "Sets the time to be used in the signature (required)",
            set_settings,
            settings,
            S,
            "Sets additional signing settings (required)"
        );

        /// Builds an instance of [`SigningParams`]. Will yield a [`BuildError`] if
        /// a required argument was not given.
        pub fn build(self) -> Result<SigningParams<'a, S>, BuildError> {
            Ok(SigningParams {
                identity: self
                    .identity
                    .ok_or_else(|| BuildError::new("identity is required"))?,
                region: self
                    .region
                    .ok_or_else(|| BuildError::new("region is required"))?,
                name: self
                    .name
                    .ok_or_else(|| BuildError::new("name is required"))?,
                time: self
                    .time
                    .ok_or_else(|| BuildError::new("time is required"))?,
                settings: self
                    .settings
                    .ok_or_else(|| BuildError::new("settings are required"))?,
            })
        }
    }
}

/// Signs `chunk` with the given `running_signature` and `params`.
///
/// See [signature calculation details](https://docs.aws.amazon.com/AmazonS3/latest/API/sigv4-streaming.html#sigv4-chunked-body-definition).
pub fn sign_chunk<'a, S>(
    chunk: &Bytes,
    running_signature: &'a str,
    params: &'a SigningParams<'a, S>,
) -> Result<SigningOutput<()>, SigningError> {
    let payload_hash = format!("{EMPTY_PAYLOAD_SHA256}\n{}", sha256_hex_string(chunk)?);
    sign_streaming_payload(
        HMAC_SHA256_PAYLOAD,
        running_signature,
        params,
        &payload_hash,
    )
}

/// Signs trailing headers with the given `running_signature` and `params`.
///
/// See [signature calculation details](https://docs.aws.amazon.com/AmazonS3/latest/API/sigv4-streaming-trailers.html#example-signature-calculations-trailing-header).
pub fn sign_trailer<'a, S>(
    headers: &'a Headers,
    running_signature: &'a str,
    params: &'a SigningParams<'a, S>,
) -> Result<SigningOutput<()>, SigningError> {
    fn canonical_headers(headers: &Headers) -> Vec<u8> {
        let mut sorted_headers: Vec<_> = headers.iter().collect();
        sorted_headers.sort_by_key(|(name, _)| name.to_lowercase());
        let mut buf = Vec::with_capacity(sorted_headers.len());
        for (name, value) in sorted_headers.iter() {
            buf.extend_from_slice(name.to_lowercase().as_bytes());
            buf.extend_from_slice(b":");
            buf.extend_from_slice(value.trim().as_bytes());
            buf.extend_from_slice(b"\n");
        }
        buf
    }

    let payload_hash = sha256_hex_string(canonical_headers(headers))?;
    sign_streaming_payload(
        HMAC_SHA256_TRAILER,
        running_signature,
        params,
        &payload_hash,
    )
}

fn sign_streaming_payload<'a, S>(
    algorithm: &str,
    running_signature: &'a str,
    params: &'a SigningParams<'a, S>,
    payload_hash: &str,
) -> Result<SigningOutput<()>, SigningError> {
    let creds = params
        .identity
        .data::<Credentials>()
        .expect("identity must contain credentials");

    let signing_key = try_generate_signing_key(
        creds.secret_access_key(),
        params.time,
        params.region,
        params.name,
    )?;

    let scope = format!(
        "{}/{}/{}/aws4_request",
        format_date(params.time),
        params.region,
        params.name
    );

    let string_to_sign = format!(
        "{}\n{}\n{}\n{}\n{}",
        algorithm,
        format_date_time(params.time),
        scope,
        running_signature,
        payload_hash,
    );

    let signature = try_calculate_signature(signing_key, string_to_sign.as_bytes())?;
    Ok(SigningOutput::new((), signature))
}

#[cfg(test)]
mod tests {
    use super::{
        calculate_signature, generate_signing_key, sha256_hex_string, EMPTY_PAYLOAD_SHA256,
    };
    use crate::date_time::test_parsers::parse_date_time;
    #[cfg(all(feature = "openssl", not(feature = "__aws-lc-rs")))]
    use aws_credential_types::Credentials;
    #[cfg(all(feature = "openssl", not(feature = "__aws-lc-rs")))]
    use aws_smithy_runtime_api::client::identity::Identity;

    #[test]
    fn test_signature_calculation() {
        let secret = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
        let creq = r#"AWS4-HMAC-SHA256
20150830T123600Z
20150830/us-east-1/iam/aws4_request
f536975d06c0309214f805bb90ccff089219ecd68b2577efef23edd43b7e1a59"#;
        let time = parse_date_time("20150830T123600Z").unwrap();

        let derived_key = generate_signing_key(secret, time, "us-east-1", "iam");
        let signature = calculate_signature(derived_key, creq.as_bytes());

        let expected = "5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7";
        assert_eq!(expected, &signature);
    }

    #[test]
    fn sign_payload_empty_string() {
        let expected = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let actual = sha256_hex_string([]).unwrap();
        assert_eq!(expected, actual);
        assert_eq!(EMPTY_PAYLOAD_SHA256, actual);
    }

    #[cfg(all(feature = "openssl", not(feature = "__aws-lc-rs")))]
    #[test]
    fn streaming_signing_returns_an_error_instead_of_panicking_when_openssl_is_unavailable() {
        // Providers arrived in OpenSSL 3, so the null-provider configuration below is inert on
        // anything older: the fetches succeed, signing returns `Ok`, and the assertion at the end
        // would fail on a backend that is working correctly. LibreSSL reports `0x20000000` and is
        // skipped the same way. Only the fault injection is unavailable there -- this backend
        // itself signs on those versions, it just has no way to be made to fail.
        if openssl::version::number() < 0x3000_0000 {
            return;
        }
        if crate::http_request::test::run_with_null_openssl_provider(
            "sign::v4::tests::streaming_signing_returns_an_error_instead_of_panicking_when_openssl_is_unavailable",
        ) {
            return;
        }

        let identity: Identity = Credentials::for_tests().into();
        let params = super::SigningParams {
            identity: &identity,
            region: "us-east-1",
            name: "service",
            time: parse_date_time("20150830T123600Z").unwrap(),
            settings: (),
        };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            super::sign_streaming_payload(
                super::HMAC_SHA256_PAYLOAD,
                "previous-signature",
                &params,
                super::EMPTY_PAYLOAD_SHA256,
            )
        }));
        assert!(
            outcome.is_ok(),
            "streaming signing must return an error rather than panic when OpenSSL is unavailable"
        );
        assert!(
            outcome.unwrap().is_err(),
            "the unavailable OpenSSL provider must be reported as a signing error"
        );
    }
}
