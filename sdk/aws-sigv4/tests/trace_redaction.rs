/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

#![cfg(feature = "sign-http")]

// This is the only test in this binary on purpose: `tracing` caches whether a callsite is enabled
// when a thread first reaches it, so tests signing on other threads of the same binary could hide
// events from the thread-local subscriber used here.

use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    sign, SignableBody, SignableRequest, SignatureLocation, SigningParams, SigningSettings,
};
use aws_sigv4::sign::v4;
use aws_smithy_runtime_api::client::identity::Identity;
use std::fmt::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

/// A subscriber that records the fields of every event
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<String>>);

impl Visit for Recorder {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let mut events = self.0.lock().unwrap();
        writeln!(events, "{}={:?}", field.name(), value).unwrap();
    }
}

impl Subscriber for Recorder {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        event.record(&mut self.clone());
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

/// Returns SigV4 signing params, and SigV4a ones when that feature is enabled
fn signing_params<'a>(
    identity: &'a Identity,
    settings: &SigningSettings,
) -> Vec<(&'static str, SigningParams<'a>)> {
    // 2015-08-30T12:36:00Z
    let time = UNIX_EPOCH + Duration::from_secs(1_440_938_160);
    #[allow(unused_mut)]
    let mut params = vec![(
        "SigV4",
        v4::SigningParams::builder()
            .identity(identity)
            .region("us-east-1")
            .name("s3")
            .time(time)
            .settings(settings.clone())
            .build()
            .unwrap()
            .into(),
    )];
    #[cfg(feature = "sigv4a")]
    params.push((
        "SigV4a",
        aws_sigv4::sign::v4a::SigningParams::builder()
            .identity(identity)
            .region_set("us-east-1")
            .name("s3")
            .time(time)
            .settings(settings.clone())
            .build()
            .unwrap()
            .into(),
    ));
    params
}

#[test]
fn trace_events_redact_session_token_and_sensitive_headers() {
    let customer_key = "bm90LWEtcmVhbC1jdXN0b21lci1rZXk=";
    let creds = Credentials::for_tests_with_session_token();
    let identity = creds.clone().into();
    for (signature_location, session_token_name_override) in [
        (SignatureLocation::Headers, None),
        (SignatureLocation::Headers, Some("x-amz-s3session-token")),
        (SignatureLocation::Headers, Some("x-custom-session-token")),
        (SignatureLocation::QueryParams, None),
        (
            SignatureLocation::QueryParams,
            Some("X-Amz-S3session-Token"),
        ),
        (
            SignatureLocation::QueryParams,
            Some("X-Custom-Session-Token"),
        ),
    ] {
        let mut settings = SigningSettings::default();
        settings.signature_location = signature_location;
        settings.session_token_name_override = session_token_name_override;
        settings.expires_in = Some(Duration::from_secs(300));
        for (version, params) in signing_params(&identity, &settings) {
            let request = SignableRequest::new(
                "PUT",
                "https://bucket.s3.us-east-1.amazonaws.com/key?key=notarealqueryvalue",
                [
                    ("x-amz-server-side-encryption-customer-algorithm", "AES256"),
                    ("x-amz-server-side-encryption-customer-key", customer_key),
                    (
                        "x-amz-copy-source-server-side-encryption-customer-key",
                        customer_key,
                    ),
                ]
                .into_iter(),
                SignableBody::Bytes(b"body"),
            )
            .unwrap();

            let recorder = Recorder::default();
            tracing::subscriber::with_default(recorder.clone(), || {
                sign(request, &params).unwrap();
            });
            let events = recorder.0.lock().unwrap().clone();

            let case =
                format!("{version} {signature_location:?} with {session_token_name_override:?}");
            assert!(events.contains("message=signing request"), "{case}");
            assert!(events.contains("canonical_request="), "{case}");
            assert!(events.contains("** redacted (length="), "{case}");
            for sensitive in [
                customer_key,
                creds.session_token().unwrap(),
                creds.secret_access_key(),
                "notarealqueryvalue",
            ] {
                assert!(!events.contains(sensitive), "{case}: expected redaction");
            }
            // Values that are not sensitive are still logged
            assert!(events.contains("AES256"), "{case}");
            if signature_location == SignatureLocation::QueryParams {
                assert!(
                    events.contains("X-Amz-Credential=ANOTREAL%2F20150830%2F"),
                    "{case}"
                );
                // The params the signer adds keep their values
                let mut signer_params = vec![
                    "X-Amz-Algorithm",
                    "X-Amz-Credential",
                    "X-Amz-Date",
                    "X-Amz-Expires",
                    "X-Amz-SignedHeaders",
                ];
                if version == "SigV4a" {
                    signer_params.push("X-Amz-Region-Set");
                }
                for param in signer_params {
                    assert!(events.contains(&format!("{param}=")), "{case}: {param}");
                    assert!(
                        !events.contains(&format!("{param}=** redacted")),
                        "{case}: {param}"
                    );
                }
            }
        }
    }
}
