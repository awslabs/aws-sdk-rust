/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use crate::date_time::{format_date, format_date_time};
use crate::http_request::error::CanonicalRequestError;
use crate::http_request::settings::SessionTokenMode;
use crate::http_request::settings::UriPathNormalizationMode;
use crate::http_request::sign::SignableRequest;
use crate::http_request::uri_path_normalization::normalize_uri_path;
use crate::http_request::url_escape::percent_encode_path;
use crate::http_request::{PayloadChecksumKind, SignableBody, SignatureLocation, SigningParams};
use crate::http_request::{PercentEncodingMode, SigningSettings};
use crate::sign::v4::{sha256_hex_string, EMPTY_PAYLOAD_SHA256, HMAC_SHA256};
use crate::SignatureVersion;
use aws_smithy_http::query_writer::QueryWriter;
use http::header::{AsHeaderName, HeaderName, HOST};
use http::uri::{Port, Scheme};
use http::{HeaderMap, HeaderValue, Uri};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt::{self, Write as _};
use std::str::FromStr;
use std::time::SystemTime;

/// Header names whose values are redacted when a canonical or signable request is logged.
///
/// Keep in sync with `DENYLIST` in aws-smithy-runtime-api's `http/headers.rs`.
const SIGV4_SENSITIVE_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-amz-security-token",
    "x-amz-s3session-token",
    "x-amz-sso_bearer_token",
    "authentication",
    // EC2 instance metadata (IMDS) session token
    "x-aws-ec2-metadata-token",
    // Tokens that service models bind to headers (Connect Participant, Managed Grafana), and the
    // DPoP proof that the `aws-config` login credentials provider sends
    "x-amz-bearer",
    "grafana-token",
    "dpop",
    "cookie",
    "set-cookie",
    "x-amz-server-side-encryption-customer-key",
    "x-amz-server-side-encryption-customer-key-md5",
    "x-amz-copy-source-server-side-encryption-customer-key",
    "x-amz-copy-source-server-side-encryption-customer-key-md5",
    // Header values that AWS service models mark `@sensitive`: Amazon S3 SSE-KMS encryption
    // context and key ID, also as S3 Object Lambda forwards it
    "x-amz-server-side-encryption-context",
    "x-amz-server-side-encryption-aws-kms-key-id",
    "x-amz-fwd-header-x-amz-server-side-encryption-aws-kms-key-id",
    // Amazon Lex runtime V1 and V2
    "x-amz-lex-active-contexts",
    "x-amz-lex-encoded-input-transcript",
    "x-amz-lex-encoded-message",
    "x-amz-lex-message",
    "x-amz-lex-request-attributes",
    "x-amz-lex-session-attributes",
    "x-amz-lex-session-state",
    // Amazon Bedrock runtime request metadata
    "x-amzn-bedrock-request-metadata",
    // Amazon SageMaker runtime custom attributes and SageMaker Gateway Runtime identity token
    "x-amzn-sagemaker-custom-attributes",
    "x-amzn-sagemaker-customer-identity-token",
    // AWS Wickr Admin API client token
    "x-client-token",
];

pub(super) fn is_sensitive_sigv4(name: &str) -> bool {
    SIGV4_SENSITIVE_HEADERS
        .iter()
        .any(|d| name.eq_ignore_ascii_case(d))
}

/// Query params the signer adds whose values are redacted when `SigningInstructions` are logged:
/// the signature and the session token of a request signed with query parameters, such as a
/// presigned URL.
const SIGV4_SENSITIVE_QUERY_PARAMS: &[&str] = &[
    param::X_AMZ_SIGNATURE,
    param::X_AMZ_SECURITY_TOKEN,
    // S3 Express One Zone session token
    "X-Amz-S3session-Token",
];

/// Returns true if the value of the signing param `name` is redacted when `SigningInstructions`
/// are logged: it is in `SIGV4_SENSITIVE_QUERY_PARAMS`, or it is the name the session token is
/// signed under (see `SigningSettings::session_token_name_override`).
pub(super) fn is_sensitive_query_param(
    name: &str,
    session_token_name_override: Option<&str>,
) -> bool {
    SIGV4_SENSITIVE_QUERY_PARAMS
        .iter()
        .any(|p| name.eq_ignore_ascii_case(p))
        || session_token_name_override
            .is_some_and(|token_name| name.eq_ignore_ascii_case(token_name))
}

/// Query params the signer adds when it signs with query params, such as for a presigned URL,
/// whose values are written when a request is logged.
const SIGV4_LOGGED_QUERY_PARAMS: &[&str] = &[
    param::X_AMZ_ALGORITHM,
    param::X_AMZ_CREDENTIAL,
    param::X_AMZ_DATE,
    param::X_AMZ_EXPIRES,
    param::X_AMZ_SIGNED_HEADERS,
    // SigV4a
    "X-Amz-Region-Set",
];

/// Writes the query string `query` with every param value redacted, except the values of the
/// params in `SIGV4_LOGGED_QUERY_PARAMS`. Any other value is whatever a caller or a service model
/// put in the query, so only its length is written. A param without a value is written as it is.
pub(super) fn write_redacted_query(f: &mut fmt::Formatter<'_>, query: &str) -> fmt::Result {
    for (i, pair) in query.split('&').enumerate() {
        if i > 0 {
            f.write_str("&")?;
        }
        match pair.split_once('=') {
            Some((name, value))
                if !value.is_empty() && !SIGV4_LOGGED_QUERY_PARAMS.contains(&name) =>
            {
                write!(f, "{name}=** redacted (length={}) **", value.len())?
            }
            _ => f.write_str(pair)?,
        }
    }
    Ok(())
}

#[cfg(feature = "sigv4a")]
pub(crate) mod sigv4a;

pub(crate) mod header {
    pub(crate) const X_AMZ_CONTENT_SHA_256: &str = "x-amz-content-sha256";
    pub(crate) const X_AMZ_DATE: &str = "x-amz-date";
    pub(crate) const X_AMZ_SECURITY_TOKEN: &str = "x-amz-security-token";
    pub(crate) const X_AMZ_USER_AGENT: &str = "x-amz-user-agent";
    pub(crate) const X_AMZ_CHECKSUM_MODE: &str = "x-amz-checksum-mode";
}

pub(crate) mod param {
    pub(crate) const X_AMZ_ALGORITHM: &str = "X-Amz-Algorithm";
    pub(crate) const X_AMZ_CREDENTIAL: &str = "X-Amz-Credential";
    pub(crate) const X_AMZ_DATE: &str = "X-Amz-Date";
    pub(crate) const X_AMZ_EXPIRES: &str = "X-Amz-Expires";
    pub(crate) const X_AMZ_SECURITY_TOKEN: &str = "X-Amz-Security-Token";
    pub(crate) const X_AMZ_SIGNED_HEADERS: &str = "X-Amz-SignedHeaders";
    pub(crate) const X_AMZ_SIGNATURE: &str = "X-Amz-Signature";
}

const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";
const STREAMING_UNSIGNED_PAYLOAD_TRAILER: &str = "STREAMING-UNSIGNED-PAYLOAD-TRAILER";
const STREAMING_SIGNED_PAYLOAD_TRAILER: &str = "STREAMING-AWS4-HMAC-SHA256-PAYLOAD-TRAILER";

#[derive(Debug, PartialEq)]
pub(crate) struct HeaderValues<'a> {
    pub(crate) content_sha256: Cow<'a, str>,
    pub(crate) date_time: String,
    pub(crate) security_token: Option<&'a str>,
    pub(crate) signed_headers: SignedHeaders,
    #[cfg(feature = "sigv4a")]
    pub(crate) region_set: Option<&'a str>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct QueryParamValues<'a> {
    pub(crate) algorithm: &'static str,
    pub(crate) content_sha256: Cow<'a, str>,
    pub(crate) credential: String,
    pub(crate) date_time: String,
    pub(crate) expires: String,
    pub(crate) security_token: Option<&'a str>,
    pub(crate) signed_headers: SignedHeaders,
    #[cfg(feature = "sigv4a")]
    pub(crate) region_set: Option<&'a str>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum SignatureValues<'a> {
    Headers(HeaderValues<'a>),
    QueryParams(QueryParamValues<'a>),
}

impl<'a> SignatureValues<'a> {
    pub(crate) fn signed_headers(&self) -> &SignedHeaders {
        match self {
            SignatureValues::Headers(values) => &values.signed_headers,
            SignatureValues::QueryParams(values) => &values.signed_headers,
        }
    }

    fn content_sha256(&self) -> &str {
        match self {
            SignatureValues::Headers(values) => &values.content_sha256,
            SignatureValues::QueryParams(values) => &values.content_sha256,
        }
    }

    pub(crate) fn as_headers(&self) -> Option<&HeaderValues<'_>> {
        match self {
            SignatureValues::Headers(values) => Some(values),
            _ => None,
        }
    }

    #[allow(clippy::result_large_err)]
    /*
       QueryParams(QueryParamValues<'a>),
       --------------------------------- the largest variant contains at least 192 bytes

       Suppressing the Clippy warning, as the variant above is always returned wrapped in `Ok`.
    */
    pub(crate) fn into_query_params(self) -> Result<QueryParamValues<'a>, Self> {
        match self {
            SignatureValues::QueryParams(values) => Ok(values),
            _ => Err(self),
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct CanonicalRequest<'a> {
    pub(crate) method: &'a str,
    pub(crate) path: Cow<'a, str>,
    pub(crate) params: Option<String>,
    pub(crate) headers: HeaderMap,
    pub(crate) values: SignatureValues<'a>,
}

impl CanonicalRequest<'_> {
    /// Construct a CanonicalRequest from a [`SignableRequest`] and [`SigningParams`].
    ///
    /// The returned canonical request includes information required for signing as well
    /// as query parameters or header values that go along with the signature in a request.
    ///
    /// ## Behavior
    ///
    /// There are several settings which alter signing behavior:
    /// - If a `security_token` is provided as part of the credentials it will be included in the signed headers
    /// - If `settings.percent_encoding_mode` specifies double encoding, `%` in the URL will be re-encoded as `%25`
    /// - If `settings.payload_checksum_kind` is XAmzSha256, add a x-amz-content-sha256 with the body
    ///   checksum. This is the same checksum used as the "payload_hash" in the canonical request
    /// - If `settings.session_token_mode` specifies X-Amz-Security-Token to be
    ///   included before calculating the signature, add it, otherwise omit it.
    /// - `settings.signature_location` determines where the signature will be placed in a request,
    ///   and also alters the kinds of signing values that go along with it in the request.
    pub(crate) fn from<'b>(
        req: &'b SignableRequest<'b>,
        params: &'b SigningParams<'b>,
    ) -> Result<CanonicalRequest<'b>, CanonicalRequestError> {
        let creds = params
            .credentials()
            .map_err(|_| CanonicalRequestError::unsupported_identity_type())?;
        // Path encoding: if specified, re-encode % as %25
        // Set method and path into CanonicalRequest
        let path = req.uri().path();
        let path = match params.settings().uri_path_normalization_mode {
            UriPathNormalizationMode::Enabled => normalize_uri_path(path),
            UriPathNormalizationMode::Disabled => Cow::Borrowed(path),
        };
        let path = match params.settings().percent_encoding_mode {
            // The string is already URI encoded, we don't need to encode everything again, just `%`
            PercentEncodingMode::Double => Cow::Owned(percent_encode_path(&path)),
            PercentEncodingMode::Single => path,
        };
        let payload_hash = Self::payload_hash(req.body())?;

        let date_time = format_date_time(*params.time());
        let (signed_headers, canonical_headers) =
            Self::headers(req, params, &payload_hash, &date_time)?;
        let signed_headers = SignedHeaders::new(signed_headers);

        let security_token = match params.settings().session_token_mode {
            SessionTokenMode::Include => creds.session_token(),
            SessionTokenMode::Exclude => None,
        };

        let values = match params.settings().signature_location {
            SignatureLocation::Headers => SignatureValues::Headers(HeaderValues {
                content_sha256: payload_hash,
                date_time,
                security_token,
                signed_headers,
                #[cfg(feature = "sigv4a")]
                region_set: params.region_set(),
            }),
            SignatureLocation::QueryParams => {
                let credential = match params {
                    SigningParams::V4(params) => {
                        format!(
                            "{}/{}/{}/{}/aws4_request",
                            creds.access_key_id(),
                            format_date(params.time),
                            params.region,
                            params.name,
                        )
                    }
                    #[cfg(feature = "sigv4a")]
                    SigningParams::V4a(params) => {
                        format!(
                            "{}/{}/{}/aws4_request",
                            creds.access_key_id(),
                            format_date(params.time),
                            params.name,
                        )
                    }
                };

                SignatureValues::QueryParams(QueryParamValues {
                    algorithm: params.algorithm(),
                    content_sha256: payload_hash,
                    credential,
                    date_time,
                    expires: params
                        .settings()
                        .expires_in
                        .expect("presigning requires expires_in")
                        .as_secs()
                        .to_string(),
                    security_token,
                    signed_headers,
                    #[cfg(feature = "sigv4a")]
                    region_set: params.region_set(),
                })
            }
        };

        let creq = CanonicalRequest {
            method: req.method(),
            path,
            params: Self::params(req.uri(), &values, params.settings()),
            headers: canonical_headers,
            values,
        };
        Ok(creq)
    }

    fn headers(
        req: &SignableRequest<'_>,
        params: &SigningParams<'_>,
        payload_hash: &str,
        date_time: &str,
    ) -> Result<(Vec<CanonicalHeaderName>, HeaderMap), CanonicalRequestError> {
        // Header computation:
        // The canonical request will include headers not present in the input. We need to clone and
        // normalize the headers from the original request and add:
        // - host
        // - x-amz-date
        // - x-amz-security-token (if provided)
        // - x-amz-content-sha256 (if requested by signing settings)
        let mut canonical_headers = HeaderMap::with_capacity(req.headers().len());
        for (name, value) in req.headers().iter() {
            // Header names and values need to be normalized according to Step 4 of https://docs.aws.amazon.com/general/latest/gr/sigv4-create-canonical-request.html
            // Using append instead of insert means this will not clobber headers that have the same lowercased name
            canonical_headers.append(canonical_header_name(name)?, normalize_header_value(value)?);
        }

        Self::insert_host_header(&mut canonical_headers, req.uri());

        let token_header_name = params
            .settings()
            .session_token_name_override
            .unwrap_or(header::X_AMZ_SECURITY_TOKEN);

        if params.settings().signature_location == SignatureLocation::Headers {
            let creds = params
                .credentials()
                .map_err(|_| CanonicalRequestError::unsupported_identity_type())?;
            Self::insert_date_header(&mut canonical_headers, date_time);

            if let Some(security_token) = creds.session_token() {
                let mut sec_header = HeaderValue::from_bytes(security_token.as_bytes())?;
                sec_header.set_sensitive(true);
                canonical_headers.insert(token_header_name, sec_header);
            }

            if params.settings().payload_checksum_kind == PayloadChecksumKind::XAmzSha256 {
                let header = HeaderValue::from_bytes(payload_hash.as_bytes())?;
                canonical_headers.insert(header::X_AMZ_CONTENT_SHA_256, header);
            }

            #[cfg(feature = "sigv4a")]
            if let Some(region_set) = params.region_set() {
                let header = HeaderValue::from_bytes(region_set.as_bytes())?;
                canonical_headers.insert(sigv4a::header::X_AMZ_REGION_SET, header);
            }
        }

        let mut signed_headers = Vec::with_capacity(canonical_headers.len());
        for name in canonical_headers.keys() {
            if let Some(excluded_headers) = params.settings().excluded_headers.as_ref() {
                if excluded_headers.iter().any(|it| name.as_str() == it) {
                    continue;
                }
            }

            if params.settings().session_token_mode == SessionTokenMode::Exclude
                && name == HeaderName::from_static(token_header_name)
            {
                continue;
            }

            if params.settings().signature_location == SignatureLocation::QueryParams {
                // The X-Amz-User-Agent and x-amz-checksum-mode headers should not be signed if this is for a presigned URL
                if name == HeaderName::from_static(header::X_AMZ_USER_AGENT)
                    || name == HeaderName::from_static(header::X_AMZ_CHECKSUM_MODE)
                {
                    continue;
                }
            }
            signed_headers.push(CanonicalHeaderName(name.clone()));
        }

        Ok((signed_headers, canonical_headers))
    }

    fn payload_hash<'b>(body: &'b SignableBody<'b>) -> Result<Cow<'b, str>, CanonicalRequestError> {
        // Payload hash computation
        //
        // Based on the input body, set the payload_hash of the canonical request:
        // Either:
        // - compute a hash, or use the known hash of an empty body
        // - use the precomputed hash
        // - use `UnsignedPayload`
        // - use `UnsignedPayload` for streaming requests
        // - use `StreamingUnsignedPayloadTrailer` for streaming requests with trailers
        // - use `StreamingSignedPayloadTrailer` for streaming requests with trailers
        match body {
            SignableBody::Bytes([]) => Ok(Cow::Borrowed(EMPTY_PAYLOAD_SHA256)),
            SignableBody::Bytes(data) => Ok(Cow::Owned(sha256_hex_string(data)?)),
            SignableBody::Precomputed(digest) => Ok(Cow::Borrowed(digest.as_str())),
            SignableBody::UnsignedPayload => Ok(Cow::Borrowed(UNSIGNED_PAYLOAD)),
            SignableBody::StreamingUnsignedPayloadTrailer => {
                Ok(Cow::Borrowed(STREAMING_UNSIGNED_PAYLOAD_TRAILER))
            }
            SignableBody::StreamingSignedPayloadTrailer => {
                Ok(Cow::Borrowed(STREAMING_SIGNED_PAYLOAD_TRAILER))
            }
        }
    }

    fn params(
        uri: &Uri,
        values: &SignatureValues<'_>,
        settings: &SigningSettings,
    ) -> Option<String> {
        // Nothing to canonicalize: no query string, and header signing adds no parameters.
        // This is what the general path below returns in that case, without re-building the URI.
        // A URI with no path at all (authority form, `host:port`) still takes the general path,
        // which panics on it, so header and query signing keep treating it the same way.
        if uri.query().unwrap_or_default().is_empty()
            && uri.path_and_query().is_some()
            && !matches!(values, SignatureValues::QueryParams(_))
        {
            return None;
        }
        let mut params: Vec<(Cow<'_, str>, Cow<'_, str>)> =
            form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()).collect();
        fn add_param<'a>(params: &mut Vec<(Cow<'a, str>, Cow<'a, str>)>, k: &'a str, v: &'a str) {
            params.push((Cow::Borrowed(k), Cow::Borrowed(v)));
        }

        if let SignatureValues::QueryParams(values) = values {
            add_param(&mut params, param::X_AMZ_DATE, &values.date_time);
            add_param(&mut params, param::X_AMZ_EXPIRES, &values.expires);

            #[cfg(feature = "sigv4a")]
            if let Some(regions) = values.region_set {
                add_param(&mut params, sigv4a::param::X_AMZ_REGION_SET, regions);
            }

            add_param(&mut params, param::X_AMZ_ALGORITHM, values.algorithm);
            add_param(&mut params, param::X_AMZ_CREDENTIAL, &values.credential);
            add_param(
                &mut params,
                param::X_AMZ_SIGNED_HEADERS,
                values.signed_headers.as_str(),
            );

            if let Some(security_token) = values.security_token {
                add_param(
                    &mut params,
                    settings
                        .session_token_name_override
                        .unwrap_or(param::X_AMZ_SECURITY_TOKEN),
                    security_token,
                );
            }
        }

        // Sort on the _encoded_ key/value pairs
        let mut params: Vec<(String, String)> = params
            .into_iter()
            .map(|x| {
                use aws_smithy_http::query::fmt_string;
                let enc_k = fmt_string(&x.0);
                let enc_v = fmt_string(&x.1);
                (enc_k, enc_v)
            })
            .collect();

        params.sort();

        let mut query = QueryWriter::new(uri);
        query.clear_params();
        for (key, value) in params {
            query.insert_encoded(&key, &value);
        }

        let query = query.build_query();
        if query.is_empty() {
            None
        } else {
            Some(query)
        }
    }

    fn insert_host_header(
        canonical_headers: &mut HeaderMap<HeaderValue>,
        uri: &Uri,
    ) -> HeaderValue {
        match canonical_headers.get(&HOST) {
            Some(header) => header.clone(),
            None => {
                let port = uri.port();
                let scheme = uri.scheme();
                let authority = uri
                    .authority()
                    .expect("request uri authority must be set for signing")
                    .as_str();
                let host = uri
                    .host()
                    .expect("request uri host must be set for signing");

                // Check if port is default (80 for HTTP, 443 for HTTPS) and if so exclude it from the
                // Host header when signing since RFC 2616 indicates that the default port should not be
                // sent in the Host header (and Hyper strips default ports if they are present)
                // https://datatracker.ietf.org/doc/html/rfc2616#section-14.23
                // https://github.com/awslabs/aws-sdk-rust/issues/1244
                let header_value = if is_port_scheme_default(scheme, port) {
                    host
                } else {
                    authority
                };

                let header = HeaderValue::try_from(header_value)
                    .expect("endpoint must contain valid header characters");
                canonical_headers.insert(HOST, header.clone());
                header
            }
        }
    }

    fn insert_date_header(
        canonical_headers: &mut HeaderMap<HeaderValue>,
        date_time: &str,
    ) -> HeaderValue {
        let x_amz_date = HeaderName::from_static(header::X_AMZ_DATE);
        let date_header = HeaderValue::try_from(date_time).expect("date is valid header value");
        canonical_headers.insert(x_amz_date, date_header.clone());
        date_header
    }

    fn header_values_for(&self, key: impl AsHeaderName) -> String {
        let mut out = String::new();
        self.write_header_values(&mut out, key)
            .expect("writing to a String cannot fail");
        out
    }

    /// Writes the values of `key`, comma separated, as `header_values_for` returns them.
    fn write_header_values(
        &self,
        out: &mut impl fmt::Write,
        key: impl AsHeaderName,
    ) -> fmt::Result {
        for (i, value) in self.headers.get_all(key).into_iter().enumerate() {
            if i > 0 {
                out.write_char(',')?;
            }
            out.write_str(
                std::str::from_utf8(value.as_bytes())
                    .expect("SDK request header values are valid UTF-8"),
            )?;
        }
        Ok(())
    }

    fn redacted_header_values_for(&self, key: &HeaderName) -> String {
        let values = self.headers.get_all(key);
        // The signer marks the session token it adds as sensitive, whatever its header name
        // (`session_token_name_override`).
        if is_sensitive_sigv4(key.as_str()) || values.iter().any(HeaderValue::is_sensitive) {
            let total_len: usize = values.iter().map(|v| v.as_bytes().len()).sum();
            format!("** redacted (length={total_len}) **")
        } else {
            self.header_values_for(key)
        }
    }

    /// Returns a wrapper whose `Display` impl redacts sensitive header values, and every query
    /// param value except those in `SIGV4_LOGGED_QUERY_PARAMS`. The session token is redacted
    /// too, whether it is signed as a header or as a query param.
    /// Use this for logging; use the plain `Display` impl (`to_string()`) when the
    /// raw canonical request is required (e.g. for signature computation).
    pub(crate) fn redacted(&self) -> RedactedCanonicalRequest<'_, '_> {
        RedactedCanonicalRequest(self)
    }
}

impl fmt::Display for CanonicalRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{}", self.method)?;
        writeln!(f, "{}", self.path)?;
        writeln!(f, "{}", self.params.as_deref().unwrap_or(""))?;
        // write out _all_ the headers
        for header in &self.values.signed_headers().headers {
            f.write_str(header.0.as_str())?;
            f.write_char(':')?;
            self.write_header_values(f, &header.0)?;
            f.write_char('\n')?;
        }
        writeln!(f)?;
        // write out the signed headers
        writeln!(f, "{}", self.values.signed_headers().as_str())?;
        write!(f, "{}", self.values.content_sha256())?;
        Ok(())
    }
}

/// A wrapper around `CanonicalRequest` whose `Display` impl redacts sensitive
/// header values. Use this when logging a canonical request, to avoid leaking
/// credentials or session tokens into log output. Query param values are redacted
/// too, except those in `SIGV4_LOGGED_QUERY_PARAMS`. The plain `Display` impl on
/// `CanonicalRequest` remains unchanged and produces the raw canonical form
/// required for signature computation.
pub(crate) struct RedactedCanonicalRequest<'a, 'b>(&'a CanonicalRequest<'b>);

impl fmt::Display for RedactedCanonicalRequest<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{}", self.0.method)?;
        writeln!(f, "{}", self.0.path)?;
        write_redacted_query(f, self.0.params.as_deref().unwrap_or(""))?;
        writeln!(f)?;
        for header in &self.0.values.signed_headers().headers {
            write!(f, "{}:", header.0.as_str())?;
            writeln!(f, "{}", self.0.redacted_header_values_for(&header.0))?;
        }
        writeln!(f)?;
        writeln!(f, "{}", self.0.values.signed_headers().as_str())?;
        write!(f, "{}", self.0.values.content_sha256())?;
        Ok(())
    }
}

/// Trims spaces and tabs from both ends of `text` and replaces each remaining run of spaces and
/// tabs with a single space, e.g. "  Some \t example\ttext  " -> "Some example text".
///
/// Only ASCII space (0x20) and horizontal tab (0x09) are affected. Every other character,
/// including non-breaking spaces and other Unicode whitespace, is kept as is. S3 keeps
/// non-breaking spaces when it builds the canonical request, so trimming them breaks the
/// signature.
fn trim_all(text: &str) -> Cow<'_, str> {
    fn is_space_or_tab(c: char) -> bool {
        c == ' ' || c == '\t'
    }
    // `str::trim` would also remove non-breaking spaces, which S3 keeps, so only spaces and
    // tabs are trimmed.
    let text = text.trim_matches(is_space_or_tab);
    if !text.contains('\t') && !text.contains("  ") {
        return Cow::Borrowed(text);
    }
    let mut trimmed = String::with_capacity(text.len());
    let mut previous_was_space_or_tab = false;
    for c in text.chars() {
        if is_space_or_tab(c) {
            if !previous_was_space_or_tab {
                trimmed.push(' ');
            }
            previous_was_space_or_tab = true;
        } else {
            trimmed.push(c);
            previous_was_space_or_tab = false;
        }
    }
    Cow::Owned(trimmed)
}

/// Lowercases and validates a request header name.
///
/// ASCII names go straight to `HeaderName::from_bytes`, which lowercases ASCII itself, so no
/// lowercased copy is built. Other names keep the Unicode `to_lowercase` they always had.
fn canonical_header_name(name: &str) -> Result<HeaderName, CanonicalRequestError> {
    let name = if name.is_ascii() {
        HeaderName::from_bytes(name.as_bytes())
    } else {
        HeaderName::from_str(&name.to_lowercase())
    };
    name.map_err(CanonicalRequestError::from)
}

/// Works just like [trim_all] but acts on HeaderValues instead of bytes.
/// Will ensure that the underlying bytes are valid UTF-8.
fn normalize_header_value(header_value: &str) -> Result<HeaderValue, CanonicalRequestError> {
    let trimmed_value = trim_all(header_value);
    HeaderValue::from_bytes(trimmed_value.as_bytes()).map_err(CanonicalRequestError::from)
}

#[inline]
fn is_port_scheme_default(scheme: Option<&Scheme>, port: Option<Port<&str>>) -> bool {
    if let (Some(scheme), Some(port)) = (scheme, port) {
        return [("http", "80"), ("https", "443")].contains(&(scheme.as_str(), port.as_str()));
    }

    false
}

#[derive(Debug, PartialEq, Default)]
pub(crate) struct SignedHeaders {
    headers: Vec<CanonicalHeaderName>,
    formatted: String,
}

impl SignedHeaders {
    fn new(mut headers: Vec<CanonicalHeaderName>) -> Self {
        headers.sort();
        let formatted = Self::fmt(&headers);
        SignedHeaders { headers, formatted }
    }

    fn fmt(headers: &[CanonicalHeaderName]) -> String {
        let len = headers.iter().map(|h| h.0.as_str().len() + 1).sum();
        let mut value = String::with_capacity(len);
        let mut iter = headers.iter().peekable();
        while let Some(next) = iter.next() {
            value += next.0.as_str();
            if iter.peek().is_some() {
                value.push(';');
            }
        }
        value
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.formatted
    }
}

impl fmt::Display for SignedHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.formatted)
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
struct CanonicalHeaderName(HeaderName);

impl PartialOrd for CanonicalHeaderName {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CanonicalHeaderName {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.as_str().cmp(other.0.as_str())
    }
}

#[derive(PartialEq, Debug, Clone)]
pub(crate) struct SigningScope<'a> {
    pub(crate) time: SystemTime,
    pub(crate) region: &'a str,
    pub(crate) service: &'a str,
}

impl SigningScope<'_> {
    pub(crate) fn v4a_display(&self) -> String {
        format!("{}/{}/aws4_request", format_date(self.time), self.service)
    }
}

impl fmt::Display for SigningScope<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}/{}/{}/aws4_request",
            format_date(self.time),
            self.region,
            self.service
        )
    }
}

#[derive(PartialEq, Debug, Clone)]
pub(crate) struct StringToSign<'a> {
    pub(crate) algorithm: &'static str,
    pub(crate) scope: SigningScope<'a>,
    pub(crate) time: SystemTime,
    pub(crate) region: &'a str,
    pub(crate) service: &'a str,
    pub(crate) hashed_creq: &'a str,
    signature_version: SignatureVersion,
}

impl<'a> StringToSign<'a> {
    pub(crate) fn new_v4(
        time: SystemTime,
        region: &'a str,
        service: &'a str,
        hashed_creq: &'a str,
    ) -> Self {
        let scope = SigningScope {
            time,
            region,
            service,
        };
        Self {
            algorithm: HMAC_SHA256,
            scope,
            time,
            region,
            service,
            hashed_creq,
            signature_version: SignatureVersion::V4,
        }
    }

    #[cfg(feature = "sigv4a")]
    pub(crate) fn new_v4a(
        time: SystemTime,
        region_set: &'a str,
        service: &'a str,
        hashed_creq: &'a str,
    ) -> Self {
        use crate::sign::v4a::ECDSA_256;

        let scope = SigningScope {
            time,
            region: region_set,
            service,
        };
        Self {
            algorithm: ECDSA_256,
            scope,
            time,
            region: region_set,
            service,
            hashed_creq,
            signature_version: SignatureVersion::V4a,
        }
    }
}

impl fmt::Display for StringToSign<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}\n{}\n", self.algorithm, format_date_time(self.time))?;
        match self.signature_version {
            SignatureVersion::V4 => write!(f, "{}", self.scope)?,
            SignatureVersion::V4a => f.write_str(&self.scope.v4a_display())?,
        }
        write!(f, "\n{}", self.hashed_creq)
    }
}

#[cfg(test)]
mod tests {
    use crate::date_time::test_parsers::parse_date_time;
    use crate::http_request::canonical_request::{
        normalize_header_value, trim_all, CanonicalRequest, SigningScope, StringToSign,
    };
    use crate::http_request::test;
    use crate::http_request::test::SigningSuiteTest;
    use crate::http_request::{
        PayloadChecksumKind, SessionTokenMode, SignableBody, SignableRequest, SignatureLocation,
        SigningParams, SigningSettings,
    };
    use crate::sign::v4;
    use crate::sign::v4::{sha256_hex_string, EMPTY_PAYLOAD_SHA256};
    use aws_credential_types::Credentials;
    use aws_smithy_http::query_writer::QueryWriter;
    use aws_smithy_runtime_api::client::identity::Identity;
    use http::{HeaderValue, Uri};
    use pretty_assertions::assert_eq;
    use proptest::{prelude::*, proptest};
    use std::borrow::Cow;
    use std::time::Duration;

    fn signing_params(identity: &Identity, settings: SigningSettings) -> SigningParams<'_> {
        v4::signing_params::Builder::default()
            .identity(identity)
            .region("test-region")
            .name("testservicename")
            .time(parse_date_time("20210511T154045Z").unwrap())
            .settings(settings)
            .build()
            .unwrap()
            .into()
    }

    #[test]
    fn test_repeated_header() {
        let test = test::SigningSuiteTest::v4("get-vanilla-query-order-key-case");
        let mut req = test.request();
        req.headers.push((
            "x-amz-object-attributes".to_string(),
            "Checksum".to_string(),
        ));
        req.headers.push((
            "x-amz-object-attributes".to_string(),
            "ObjectSize".to_string(),
        ));
        let req = SignableRequest::from(&req);
        let settings = SigningSettings {
            payload_checksum_kind: PayloadChecksumKind::XAmzSha256,
            session_token_mode: SessionTokenMode::Exclude,
            ..Default::default()
        };
        let identity = Credentials::for_tests().into();
        let signing_params = signing_params(&identity, settings);
        let creq = CanonicalRequest::from(&req, &signing_params).unwrap();

        assert_eq!(
            creq.values.signed_headers().to_string(),
            "host;x-amz-content-sha256;x-amz-date;x-amz-object-attributes"
        );
        assert_eq!(
            creq.header_values_for("x-amz-object-attributes"),
            "Checksum,ObjectSize",
        );
    }

    #[test]
    fn header_names_are_lowercased_as_to_lowercase_would() {
        // ASCII names are lowercased by `HeaderName` itself. A non-ASCII name still goes through
        // Unicode `to_lowercase`, which maps the Kelvin sign (U+212A) to an ASCII `k`.
        let req = SignableRequest::new(
            "GET",
            "https://example.amazonaws.com/",
            [("X-Custom-Header", "a"), ("X-\u{212A}ey", "b")].into_iter(),
            SignableBody::Bytes(&[]),
        )
        .unwrap();
        let settings = SigningSettings {
            session_token_mode: SessionTokenMode::Exclude,
            ..Default::default()
        };
        let identity = Credentials::for_tests().into();
        let signing_params = signing_params(&identity, settings);
        let creq = CanonicalRequest::from(&req, &signing_params).unwrap();

        assert_eq!(
            creq.values.signed_headers().to_string(),
            "host;x-amz-date;x-custom-header;x-key"
        );
        assert_eq!(creq.header_values_for("x-custom-header"), "a");
        assert_eq!(creq.header_values_for("x-key"), "b");
    }

    #[test]
    fn short_and_empty_queries_with_header_signing() {
        let identity = Credentials::for_tests().into();
        for (uri, expected) in [
            ("https://example.amazonaws.com/?a=b", Some("a=b")),
            ("https://example.amazonaws.com/?k", Some("k=")),
            ("https://example.amazonaws.com/?", None),
            ("https://example.amazonaws.com/", None),
        ] {
            let req =
                SignableRequest::new("GET", uri, std::iter::empty(), SignableBody::Bytes(&[]))
                    .unwrap();
            let signing_params = signing_params(&identity, SigningSettings::default());
            let creq = CanonicalRequest::from(&req, &signing_params).unwrap();
            assert_eq!(creq.params.as_deref(), expected, "{uri}");
        }
    }

    #[test]
    #[should_panic(expected = "adding query should not invalidate URI")]
    fn uri_without_a_path_panics_with_header_signing() {
        // Pins existing behaviour: a URI in authority form (`host:port`, no path) reaches the
        // query writer, which panics on it, as it does when signing with query parameters.
        let req = SignableRequest::new(
            "GET",
            "example.amazonaws.com:443",
            std::iter::empty(),
            SignableBody::Bytes(&[]),
        )
        .unwrap();
        let identity = Credentials::for_tests().into();
        let signing_params = signing_params(&identity, SigningSettings::default());
        let _ = CanonicalRequest::from(&req, &signing_params);
    }

    #[test]
    fn test_host_header_properly_handles_ports() {
        fn host_header_test_setup(endpoint: String) -> String {
            let test = SigningSuiteTest::v4("get-vanilla");
            let mut req = test.request();
            req.uri = endpoint;
            let req = SignableRequest::from(&req);
            let settings = SigningSettings {
                payload_checksum_kind: PayloadChecksumKind::XAmzSha256,
                session_token_mode: SessionTokenMode::Exclude,
                ..Default::default()
            };
            let identity = Credentials::for_tests().into();
            let signing_params = signing_params(&identity, settings);
            let creq = CanonicalRequest::from(&req, &signing_params).unwrap();
            creq.header_values_for("host")
        }

        // HTTP request with 80 port should not be signed with that port
        let http_80_host_header = host_header_test_setup("http://localhost:80".into());
        assert_eq!(http_80_host_header, "localhost",);

        // HTTP request with non-80 port should be signed with that port
        let http_1234_host_header = host_header_test_setup("http://localhost:1234".into());
        assert_eq!(http_1234_host_header, "localhost:1234",);

        // HTTPS request with 443 port should not be signed with that port
        let https_443_host_header = host_header_test_setup("https://localhost:443".into());
        assert_eq!(https_443_host_header, "localhost",);

        // HTTPS request with non-443 port should be signed with that port
        let https_1234_host_header = host_header_test_setup("https://localhost:1234".into());
        assert_eq!(https_1234_host_header, "localhost:1234",);
    }

    #[test]
    fn test_set_xamz_sha_256() {
        let test = SigningSuiteTest::v4("get-vanilla-query-order-key-case");
        let req = test.request();
        let req = SignableRequest::from(&req);
        let settings = SigningSettings {
            payload_checksum_kind: PayloadChecksumKind::XAmzSha256,
            session_token_mode: SessionTokenMode::Exclude,
            ..Default::default()
        };
        let identity = Credentials::for_tests().into();
        let mut signing_params = signing_params(&identity, settings);
        let creq = CanonicalRequest::from(&req, &signing_params).unwrap();
        assert_eq!(
            creq.values.content_sha256(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // assert that the sha256 header was added
        assert_eq!(
            creq.values.signed_headers().as_str(),
            "host;x-amz-content-sha256;x-amz-date"
        );

        signing_params.set_payload_checksum_kind(PayloadChecksumKind::NoHeader);
        let creq = CanonicalRequest::from(&req, &signing_params).unwrap();
        assert_eq!(creq.values.signed_headers().as_str(), "host;x-amz-date");
    }

    #[test]
    fn test_empty_payload_hash_is_not_computed() {
        assert!(matches!(
            CanonicalRequest::payload_hash(&SignableBody::empty()).unwrap(),
            Cow::Borrowed(EMPTY_PAYLOAD_SHA256)
        ));
    }

    #[test]
    fn test_unsigned_payload() {
        let test = SigningSuiteTest::v4("get-vanilla-query-order-key-case");
        let mut req = test.request();
        req.set_body(SignableBody::UnsignedPayload);
        let req: SignableRequest<'_> = SignableRequest::from(&req);

        let settings = SigningSettings {
            payload_checksum_kind: PayloadChecksumKind::XAmzSha256,
            ..Default::default()
        };
        let identity = Credentials::for_tests().into();
        let signing_params = signing_params(&identity, settings);
        let creq = CanonicalRequest::from(&req, &signing_params).unwrap();
        assert_eq!(creq.values.content_sha256(), "UNSIGNED-PAYLOAD");
        assert!(creq.to_string().ends_with("UNSIGNED-PAYLOAD"));
    }

    #[test]
    fn test_precomputed_payload() {
        let payload_hash = "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072";
        let test = SigningSuiteTest::v4("get-vanilla-query-order-key-case");
        let mut req = test.request();
        req.set_body(SignableBody::Precomputed(String::from(payload_hash)));
        let req = SignableRequest::from(&req);
        let settings = SigningSettings {
            payload_checksum_kind: PayloadChecksumKind::XAmzSha256,
            ..Default::default()
        };
        let identity = Credentials::for_tests().into();
        let signing_params = signing_params(&identity, settings);
        let creq = CanonicalRequest::from(&req, &signing_params).unwrap();
        assert_eq!(creq.values.content_sha256(), payload_hash);
        assert!(creq.to_string().ends_with(payload_hash));
    }

    #[test]
    fn test_generate_scope() {
        let expected = "20150830/us-east-1/iam/aws4_request\n";
        let scope = SigningScope {
            time: parse_date_time("20150830T123600Z").unwrap(),
            region: "us-east-1",
            service: "iam",
        };
        assert_eq!(format!("{}\n", scope), expected);
    }

    #[test]
    fn test_string_to_sign() {
        let time = parse_date_time("20150830T123600Z").unwrap();
        let test = SigningSuiteTest::v4("get-vanilla-query-order-key-case");
        let creq = test.canonical_request(SignatureLocation::Headers);
        let expected_sts = test.string_to_sign(SignatureLocation::Headers);
        let encoded = sha256_hex_string(creq.as_bytes()).unwrap();

        let actual = StringToSign::new_v4(time, "us-east-1", "service", &encoded);
        assert_eq!(expected_sts, actual.to_string());
    }

    #[test]
    fn test_digest_of_canonical_request() {
        let test = SigningSuiteTest::v4("get-vanilla-query-order-key-case");
        let creq = test.canonical_request(SignatureLocation::Headers);
        let expected = "816cd5b414d056048ba4f7c5386d6e0533120fb1fcfa93762cf0fc39e2cf19e0";
        let actual = sha256_hex_string(creq.as_bytes()).unwrap();
        assert_eq!(expected, actual);
    }

    #[test]
    fn test_double_url_encode_path() {
        let test = SigningSuiteTest::v4("double-encode-path");
        let req = test.request();
        let req = SignableRequest::from(&req);
        let identity = Credentials::for_tests().into();
        let signing_params = signing_params(&identity, SigningSettings::default());
        let creq = CanonicalRequest::from(&req, &signing_params).unwrap();

        let expected = test.canonical_request(SignatureLocation::Headers);
        let actual = format!("{}", creq);
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_double_url_encode() {
        let test = SigningSuiteTest::v4("double-url-encode");
        let req = test.request();
        let req = SignableRequest::from(&req);
        let identity = Credentials::for_tests().into();
        let signing_params = signing_params(&identity, SigningSettings::default());
        let creq = CanonicalRequest::from(&req, &signing_params).unwrap();
        let expected = test.canonical_request(SignatureLocation::Headers);
        let actual = format!("{}", creq);
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_tilde_in_uri() {
        let req = http::Request::builder()
            .uri("https://s3.us-east-1.amazonaws.com/my-bucket?list-type=2&prefix=~objprefix&single&k=&unreserved=-_.~").body("").unwrap().into();
        let req = SignableRequest::from(&req);
        let identity = Credentials::for_tests().into();
        let signing_params = signing_params(&identity, SigningSettings::default());
        let creq = CanonicalRequest::from(&req, &signing_params).unwrap();
        assert_eq!(
            Some("k=&list-type=2&prefix=~objprefix&single=&unreserved=-_.~"),
            creq.params.as_deref(),
        );
    }

    #[test]
    fn test_signing_urls_with_percent_encoded_query_strings() {
        let all_printable_ascii_chars: String = (32u8..127).map(char::from).collect();
        let uri = Uri::from_static("https://s3.us-east-1.amazonaws.com/my-bucket");

        let mut query_writer = QueryWriter::new(&uri);
        query_writer.insert("list-type", "2");
        query_writer.insert("prefix", &all_printable_ascii_chars);

        let req = http::Request::builder()
            .uri(query_writer.build_uri())
            .body("")
            .unwrap()
            .into();
        let req = SignableRequest::from(&req);
        let identity = Credentials::for_tests().into();
        let signing_params = signing_params(&identity, SigningSettings::default());
        let creq = CanonicalRequest::from(&req, &signing_params).unwrap();

        let expected = "list-type=2&prefix=%20%21%22%23%24%25%26%27%28%29%2A%2B%2C-.%2F0123456789%3A%3B%3C%3D%3E%3F%40ABCDEFGHIJKLMNOPQRSTUVWXYZ%5B%5C%5D%5E_%60abcdefghijklmnopqrstuvwxyz%7B%7C%7D~";
        let actual = creq.params.unwrap();
        assert_eq!(expected, actual);
    }

    #[test]
    fn test_omit_session_token() {
        let test = SigningSuiteTest::v4("get-vanilla-query-order-key-case");
        let req = test.request();
        let req = SignableRequest::from(&req);
        let settings = SigningSettings {
            session_token_mode: SessionTokenMode::Include,
            ..Default::default()
        };
        let identity = Credentials::for_tests_with_session_token().into();
        let mut signing_params = signing_params(&identity, settings);

        let creq = CanonicalRequest::from(&req, &signing_params).unwrap();
        assert_eq!(
            creq.values.signed_headers().as_str(),
            "host;x-amz-date;x-amz-security-token"
        );
        assert_eq!(
            creq.headers.get("x-amz-security-token").unwrap(),
            "notarealsessiontoken"
        );

        signing_params.set_session_token_mode(SessionTokenMode::Exclude);
        let creq = CanonicalRequest::from(&req, &signing_params).unwrap();
        assert_eq!(
            creq.headers.get("x-amz-security-token").unwrap(),
            "notarealsessiontoken"
        );
        assert_eq!(creq.values.signed_headers().as_str(), "host;x-amz-date");
    }

    // It should exclude authorization, user-agent, x-amzn-trace-id, and transfer-encoding headers from presigning
    #[test]
    fn non_presigning_header_exclusion() {
        let request = http::Request::builder()
            .uri("https://some-endpoint.some-region.amazonaws.com")
            .header("authorization", "test-authorization")
            .header("content-type", "application/xml")
            .header("content-length", "0")
            .header("user-agent", "test-user-agent")
            .header("x-amzn-trace-id", "test-trace-id")
            .header("x-amz-user-agent", "test-user-agent")
            .header("transfer-encoding", "chunked")
            .body("")
            .unwrap()
            .into();
        let request = SignableRequest::from(&request);

        let settings = SigningSettings {
            signature_location: SignatureLocation::Headers,
            ..Default::default()
        };

        let identity = Credentials::for_tests().into();
        let signing_params = signing_params(&identity, settings);
        let canonical = CanonicalRequest::from(&request, &signing_params).unwrap();

        let values = canonical.values.as_headers().unwrap();
        assert_eq!(
            "content-length;content-type;host;x-amz-date;x-amz-user-agent",
            values.signed_headers.as_str()
        );
    }

    // It should exclude authorization, user-agent, x-amz-user-agent, x-amzn-trace-id, and transfer-encoding headers from presigning
    #[test]
    fn presigning_header_exclusion() {
        let request = http::Request::builder()
            .uri("https://some-endpoint.some-region.amazonaws.com")
            .header("authorization", "test-authorization")
            .header("content-type", "application/xml")
            .header("content-length", "0")
            .header("user-agent", "test-user-agent")
            .header("x-amzn-trace-id", "test-trace-id")
            .header("x-amz-user-agent", "test-user-agent")
            .header("transfer-encoding", "chunked")
            .body("")
            .unwrap()
            .into();
        let request = SignableRequest::from(&request);

        let settings = SigningSettings {
            signature_location: SignatureLocation::QueryParams,
            expires_in: Some(Duration::from_secs(30)),
            ..Default::default()
        };

        let identity = Credentials::for_tests().into();
        let signing_params = signing_params(&identity, settings);
        let canonical = CanonicalRequest::from(&request, &signing_params).unwrap();

        let values = canonical.values.into_query_params().unwrap();
        assert_eq!(
            "content-length;content-type;host",
            values.signed_headers.as_str()
        );
    }

    #[allow(clippy::ptr_arg)] // The proptest macro requires this arg to be a Vec instead of a slice.
    fn valid_input(input: &Vec<String>) -> bool {
        [
            "content-length".to_owned(),
            "content-type".to_owned(),
            "host".to_owned(),
        ]
        .iter()
        .all(|element| !input.contains(element))
    }

    proptest! {
        #[test]
        fn presigning_header_exclusion_with_explicit_exclusion_list_specified(
            excluded_headers in prop::collection::vec("[a-z]{1,20}", 1..10).prop_filter(
                "`excluded_headers` should pass the `valid_input` check",
                valid_input,
            )
        ) {
            let mut request_builder = http::Request::builder()
                .uri("https://some-endpoint.some-region.amazonaws.com")
                .header("content-type", "application/xml")
                .header("content-length", "0");
            for key in &excluded_headers {
                request_builder = request_builder.header(key, "value");
            }
            let request = request_builder.body("").unwrap().into();

            let request = SignableRequest::from(&request);

            let settings = SigningSettings {
                signature_location: SignatureLocation::QueryParams,
                expires_in: Some(Duration::from_secs(30)),
                excluded_headers: Some(
                    excluded_headers
                        .into_iter()
                        .map(std::borrow::Cow::Owned)
                        .collect(),
                ),
                ..Default::default()
            };

        let identity = Credentials::for_tests().into();
        let signing_params = signing_params(&identity, settings);
            let canonical = CanonicalRequest::from(&request, &signing_params).unwrap();

            let values = canonical.values.into_query_params().unwrap();
            assert_eq!(
                "content-length;content-type;host",
                values.signed_headers.as_str()
            );
        }
    }

    #[test]
    fn test_trim_all_handles_spaces_correctly() {
        assert_eq!(Cow::Borrowed("don't touch me"), trim_all("don't touch me"));
        assert_eq!("trim left", trim_all("   trim left"));
        assert_eq!("trim right", trim_all("trim right "));
        assert_eq!("trim both", trim_all("   trim both  "));
        assert_eq!("", trim_all(" "));
        assert_eq!("", trim_all("  "));
        assert_eq!("a b", trim_all(" a   b "));
        assert_eq!("Some example text", trim_all("  Some  example   text  "));
    }

    #[test]
    fn test_trim_all_ignores_other_forms_of_whitespace() {
        // \xA0 is a non-breaking space character
        assert_eq!(
            "\u{A0}Some\u{A0} example \u{A0}text\u{A0}\n",
            trim_all("\t\u{A0}Some\u{A0}     example   \u{A0}text\u{A0}\n")
        );
        // Trimming stops at the first character that is not a space or tab.
        assert_eq!("\u{A0}", trim_all("\u{A0}\t"));
        assert_eq!("\u{2003}a\u{3000}", trim_all(" \u{2003}a\u{3000}\t"));
        assert_eq!("\u{85}a\u{85}", trim_all("\u{85}a\u{85}\t"));
    }

    #[test]
    fn test_trim_all_treats_tabs_like_spaces() {
        assert_eq!(
            "text/plain; charset=utf-8",
            trim_all("text/plain;\tcharset=utf-8")
        );
        assert_eq!("a b", trim_all("\t a \t\t b\t "));
        assert_eq!("", trim_all("\t"));
        assert_eq!("tab", trim_all("\ttab"));
    }

    // Every signature location and version builds its canonical headers through the same
    // normalization, so a tab in a signed header value must canonicalize like a space for each.
    #[test]
    fn test_tab_in_signed_header_value_canonicalizes_like_a_space() {
        fn canonical_request(
            params: &SigningParams<'_>,
            label: &str,
            content_type: &str,
        ) -> String {
            let request = http::Request::builder()
                .uri("https://some-endpoint.some-region.amazonaws.com")
                .header("content-type", content_type)
                .body("")
                .unwrap()
                .into();
            let request = SignableRequest::from(&request);
            let creq = CanonicalRequest::from(&request, params).unwrap();
            assert_eq!(
                "text/plain; charset=utf-8",
                creq.header_values_for("content-type"),
                "{label}, Content-Type {content_type:?}"
            );
            creq.to_string()
        }

        let identity = Credentials::for_tests().into();
        for signature_location in [SignatureLocation::Headers, SignatureLocation::QueryParams] {
            let settings = || SigningSettings {
                signature_location,
                expires_in: Some(Duration::from_secs(30)),
                ..Default::default()
            };
            let all_params = [
                ("SigV4", signing_params(&identity, settings())),
                #[cfg(feature = "sigv4a")]
                (
                    "SigV4a",
                    crate::sign::v4a::SigningParams {
                        identity: &identity,
                        region_set: "*",
                        name: "testservicename",
                        time: parse_date_time("20210511T154045Z").unwrap(),
                        settings: settings(),
                    }
                    .into(),
                ),
            ];
            for (version, params) in &all_params {
                let label = format!("{version} {signature_location:?}");
                assert_eq!(
                    canonical_request(params, &label, "text/plain; charset=utf-8"),
                    canonical_request(params, &label, "text/plain;\tcharset=utf-8"),
                    "{label}"
                );
            }
        }
    }

    #[test]
    fn trim_spaces_works_on_single_characters() {
        assert_eq!(trim_all("2").as_ref(), "2");
    }

    proptest! {
        #[test]
        fn test_trim_all_doesnt_elongate_strings(s in ".*") {
            assert!(trim_all(&s).len() <= s.len())
        }

        #[test]
        fn test_trim_all_collapses_runs_of_spaces_and_tabs(s in "[ \t\u{A0}\u{85}\u{2003}\u{3000}a-c\u{E9}]*") {
            let expected = s.split([' ', '\t']).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
            assert_eq!(trim_all(&s).as_ref(), expected);
        }

        #[test]
        fn test_normalize_header_value_works_on_valid_header_value(v in (".*")) {
            assert_eq!(normalize_header_value(&v).is_ok(), HeaderValue::from_bytes(v.as_bytes()).is_ok());
        }

        #[test]
        fn test_trim_all_does_nothing_when_there_are_no_spaces_or_tabs(s in "[^ \t]*") {
            assert_eq!(trim_all(&s).as_ref(), s);
        }
    }

    #[test]
    fn canonical_request_redacted_display_redacts_security_token() {
        let request = http::Request::builder()
            .uri("https://example.amazonaws.com/")
            .header("x-amz-security-token", "SECRETTOKENMARKER_DO_NOT_LOG")
            .body("")
            .unwrap()
            .into();
        let request = SignableRequest::from(&request);
        let settings = SigningSettings {
            payload_checksum_kind: PayloadChecksumKind::XAmzSha256,
            session_token_mode: SessionTokenMode::Include,
            ..Default::default()
        };
        let identity = Credentials::for_tests_with_session_token().into();
        let signing_params = signing_params(&identity, settings);
        let creq = CanonicalRequest::from(&request, &signing_params).unwrap();
        let output = format!("{}", creq.redacted());
        assert!(
            !output.contains("SECRETTOKENMARKER_DO_NOT_LOG"),
            "security token must not appear in redacted Display output"
        );
        assert!(
            output.contains("x-amz-security-token:"),
            "header name must still appear"
        );
        assert!(
            output.contains("** redacted"),
            "redaction marker must appear"
        );
    }

    #[test]
    fn canonical_request_raw_display_preserves_security_token() {
        let request = http::Request::builder()
            .uri("https://example.amazonaws.com/")
            .body("")
            .unwrap()
            .into();
        let request = SignableRequest::from(&request);
        let settings = SigningSettings {
            payload_checksum_kind: PayloadChecksumKind::XAmzSha256,
            session_token_mode: SessionTokenMode::Include,
            ..Default::default()
        };
        let identity = Credentials::for_tests_with_session_token().into();
        let signing_params = signing_params(&identity, settings);
        let creq = CanonicalRequest::from(&request, &signing_params).unwrap();
        let output = format!("{}", creq);
        assert!(
            output.contains("notarealsessiontoken"),
            "security token must appear verbatim in raw Display output"
        );
    }

    #[test]
    fn canonical_request_redacted_display_redacts_renamed_session_token() {
        for name in [
            // Set by the S3 Express runtime plugin
            "x-amz-s3session-token",
            // Not a known sensitive name: redacted because the signer marks the value sensitive
            "x-custom-session-token",
        ] {
            let request = http::Request::builder()
                .uri("https://example.amazonaws.com/")
                .body("")
                .unwrap()
                .into();
            let request = SignableRequest::from(&request);
            let settings = SigningSettings {
                payload_checksum_kind: PayloadChecksumKind::XAmzSha256,
                session_token_mode: SessionTokenMode::Include,
                session_token_name_override: Some(name),
                ..Default::default()
            };
            let identity = Credentials::for_tests_with_session_token().into();
            let signing_params = signing_params(&identity, settings);
            let creq = CanonicalRequest::from(&request, &signing_params).unwrap();
            let output = format!("{}", creq.redacted());
            assert!(!output.contains("notarealsessiontoken"), "{name}: {output}");
            assert!(
                output.contains(&format!("{name}:** redacted (length=20) **")),
                "{name}: {output}"
            );
        }
    }

    #[test]
    fn canonical_request_redacted_display_redacts_request_tokens() {
        for name in [
            "x-amz-sso_bearer_token",
            "x-amz-s3session-token",
            "authentication",
            "x-aws-ec2-metadata-token",
            "x-amz-bearer",
            "grafana-token",
            "dpop",
        ] {
            let request = http::Request::builder()
                .uri("https://example.amazonaws.com/")
                .header(name, "SECRETTOKENMARKER")
                .body("")
                .unwrap()
                .into();
            let request = SignableRequest::from(&request);
            let settings = SigningSettings {
                payload_checksum_kind: PayloadChecksumKind::XAmzSha256,
                session_token_mode: SessionTokenMode::Exclude,
                ..Default::default()
            };
            let identity = Credentials::for_tests().into();
            let signing_params = signing_params(&identity, settings);
            let creq = CanonicalRequest::from(&request, &signing_params).unwrap();
            let output = format!("{}", creq.redacted());
            assert!(!output.contains("SECRETTOKENMARKER"), "{name}: {output}");
            assert!(
                output.contains(&format!("{name}:** redacted")),
                "{name}: {output}"
            );
        }
    }

    #[test]
    fn signer_logs_redact_modeled_sensitive_headers() {
        // `@httpHeader` names whose members target `@sensitive` shapes in AWS service models.
        // aws-sigv4 receives header values as plain strings, so its name list is the only thing
        // that keeps them out of the "signing request" and canonical request TRACE events.
        let mut leaked = Vec::new();
        for name in [
            // Amazon S3 SSEKMSEncryptionContext and SSEKMSKeyId
            "x-amz-server-side-encryption-context",
            "x-amz-server-side-encryption-aws-kms-key-id",
            "x-amz-fwd-header-x-amz-server-side-encryption-aws-kms-key-id",
            // Amazon Lex runtime V1 and V2
            "x-amz-lex-active-contexts",
            "x-amz-lex-encoded-input-transcript",
            "x-amz-lex-encoded-message",
            "x-amz-lex-message",
            "x-amz-lex-request-attributes",
            "x-amz-lex-session-attributes",
            "x-amz-lex-session-state",
            // Amazon Bedrock runtime request metadata
            "x-amzn-bedrock-request-metadata",
            // Amazon SageMaker runtime custom attributes and SageMaker Gateway Runtime identity token
            "x-amzn-sagemaker-custom-attributes",
            "x-amzn-sagemaker-customer-identity-token",
            // AWS Wickr Admin API client token
            "x-client-token",
        ] {
            let request = http::Request::builder()
                .uri("https://example.amazonaws.com/")
                .header(name, "SECRETMODELEDMARKER")
                .body("")
                .unwrap()
                .into();
            let request = SignableRequest::from(&request);
            let identity = Credentials::for_tests().into();
            let signing_params = signing_params(&identity, SigningSettings::default());
            let creq = CanonicalRequest::from(&request, &signing_params).unwrap();
            let canonical_request = format!("{}", creq.redacted());
            let signable_request = format!("{request:?}");
            if canonical_request.contains("SECRETMODELEDMARKER")
                || signable_request.contains("SECRETMODELEDMARKER")
            {
                leaked.push(name);
            }
        }
        assert!(leaked.is_empty(), "logged in clear: {leaked:?}");
    }

    #[test]
    fn canonical_request_redacted_display_redacts_query_session_token() {
        // Presigning puts the session token in the query string. S3 Express renames it.
        for (name_override, param) in [
            (None, "X-Amz-Security-Token"),
            (Some("X-Amz-S3session-Token"), "X-Amz-S3session-Token"),
        ] {
            let request = http::Request::builder()
                .uri("https://example.amazonaws.com/?color=blue")
                .body("")
                .unwrap()
                .into();
            let request = SignableRequest::from(&request);
            let settings = SigningSettings {
                signature_location: SignatureLocation::QueryParams,
                expires_in: Some(Duration::from_secs(60)),
                session_token_mode: SessionTokenMode::Include,
                session_token_name_override: name_override,
                ..Default::default()
            };
            let identity = Credentials::for_tests_with_session_token().into();
            let signing_params = signing_params(&identity, settings);
            let creq = CanonicalRequest::from(&request, &signing_params).unwrap();
            let output = format!("{}", creq.redacted());
            assert!(!output.contains("notarealsessiontoken"), "{output}");
            assert!(
                output.contains(&format!("&{param}=** redacted (length=20) **&")),
                "{output}"
            );
            assert!(output.contains("X-Amz-Expires=60&"), "{output}");
            assert!(
                output.contains("&color=** redacted (length=4) **"),
                "{output}"
            );
            assert!(
                creq.to_string()
                    .contains(&format!("{param}=notarealsessiontoken")),
                "the raw canonical request is unchanged"
            );
        }
    }

    #[test]
    fn canonical_request_redacted_display_redacts_overridden_session_token_param() {
        for (session_token_name_override, expected_params) in [
            (
                "X-Custom-Token",
                "X-Amz-Algorithm=AWS4-HMAC-SHA256\
                &X-Amz-Credential=ANOTREAL%2F20210511%2Ftest-region%2Ftestservicename%2Faws4_request\
                &X-Amz-Date=20210511T154045Z&X-Amz-Expires=30\
                &X-Amz-SignedHeaders=host\
                &X-Custom-Token=** redacted (length=20) **&list-type=** redacted (length=1) **",
            ),
            // The canonical query string holds the percent-encoded name
            (
                "X-Amz-Token!",
                "X-Amz-Algorithm=AWS4-HMAC-SHA256\
                &X-Amz-Credential=ANOTREAL%2F20210511%2Ftest-region%2Ftestservicename%2Faws4_request\
                &X-Amz-Date=20210511T154045Z&X-Amz-Expires=30\
                &X-Amz-SignedHeaders=host\
                &X-Amz-Token%21=** redacted (length=20) **&list-type=** redacted (length=1) **",
            ),
        ] {
            let request = http::Request::builder()
                .uri("https://example.amazonaws.com/?list-type=2")
                .body("")
                .unwrap()
                .into();
            let request = SignableRequest::from(&request);
            let settings = SigningSettings {
                signature_location: SignatureLocation::QueryParams,
                expires_in: Some(Duration::from_secs(30)),
                session_token_name_override: Some(session_token_name_override),
                ..Default::default()
            };
            let identity = Credentials::for_tests_with_session_token().into();
            let signing_params = signing_params(&identity, settings);
            let creq = CanonicalRequest::from(&request, &signing_params).unwrap();
            let output = format!("{}", creq.redacted());
            assert_eq!(Some(expected_params), output.lines().nth(2));
            assert!(
                !output.contains("notarealsessiontoken"),
                "session token must not appear in redacted Display output"
            );
            assert!(creq.to_string().contains("=notarealsessiontoken&"));
        }
    }

    #[test]
    fn canonical_request_display_preserves_non_sensitive() {
        let request = http::Request::builder()
            .uri("https://example.amazonaws.com/")
            .header("x-amz-date", "20210511T154045Z")
            .body("")
            .unwrap()
            .into();
        let request = SignableRequest::from(&request);
        let settings = SigningSettings {
            payload_checksum_kind: PayloadChecksumKind::XAmzSha256,
            session_token_mode: SessionTokenMode::Exclude,
            ..Default::default()
        };
        let identity = Credentials::for_tests().into();
        let signing_params = signing_params(&identity, settings);
        let creq = CanonicalRequest::from(&request, &signing_params).unwrap();
        let output = format!("{}", creq);
        assert!(
            output.contains("host:example.amazonaws.com"),
            "host value must appear verbatim"
        );
        assert!(
            output.contains("x-amz-date:20210511T154045Z"),
            "date value must appear verbatim"
        );
        assert!(
            output.contains("x-amz-content-sha256:"),
            "content-sha256 header must appear"
        );
    }
}
