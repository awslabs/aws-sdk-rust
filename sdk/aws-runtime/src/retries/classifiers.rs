/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use aws_smithy_runtime_api::client::interceptors::context::InterceptorContext;
use aws_smithy_runtime_api::client::orchestrator::OrchestratorError;
use aws_smithy_runtime_api::client::retries::classifiers::{
    ClassifyRetry, RetryAction, RetryClassifierPriority, RetryReason,
};
use aws_smithy_types::error::metadata::ProvideErrorMetadata;
use aws_smithy_types::retry::ErrorKind;
use std::borrow::Cow;
use std::error::Error as StdError;
use std::marker::PhantomData;

/// Parse the AWS-specific `x-amz-retry-after` response header (milliseconds) into
/// a [`Duration`](std::time::Duration). Returns `None` when the header is absent
/// or does not parse as an integer, in which case the SDK falls back to
/// exponential backoff.
fn retry_after_from_ctx(ctx: &InterceptorContext) -> Option<std::time::Duration> {
    ctx.response()
        .and_then(|res| res.headers().get("x-amz-retry-after"))
        .and_then(|header| header.parse::<u64>().ok())
        .map(std::time::Duration::from_millis)
}

/// AWS error codes that represent throttling errors.
pub const THROTTLING_ERRORS: &[&str] = &[
    "Throttling",
    "ThrottlingException",
    "ThrottledException",
    "RequestThrottledException",
    "TooManyRequestsException",
    "ProvisionedThroughputExceededException",
    "TransactionInProgressException",
    "RequestLimitExceeded",
    "BandwidthLimitExceeded",
    "LimitExceededException",
    "RequestThrottled",
    "SlowDown",
    "PriorRequestNotComplete",
    "EC2ThrottledException",
];

/// AWS error codes that represent transient errors.
pub const TRANSIENT_ERRORS: &[&str] = &["RequestTimeout", "RequestTimeoutException"];

// AWS error codes that mean the credentials signing the request are no longer valid.
//
// When a service rejects a request with one of the codes in this list, the identity cache
// invalidates the rejected credentials at the end of that attempt. `AwsErrorCodeClassifier`
// retries a code only when it is passed to `invalid_credential_errors`. The retry resolves
// identity again and carries refreshed credentials.
pub(crate) const INVALID_CREDENTIAL_ERRORS: &[&str] = &["ExpiredToken", "ExpiredTokenException"];

/// A retry classifier for determining if the response sent by an AWS service requires a retry.
#[derive(Debug)]
pub struct AwsErrorCodeClassifier<E> {
    throttling_errors: Cow<'static, [&'static str]>,
    transient_errors: Cow<'static, [&'static str]>,
    invalid_credential_errors: Cow<'static, [&'static str]>,
    _inner: PhantomData<E>,
}

impl<E> Default for AwsErrorCodeClassifier<E> {
    fn default() -> Self {
        Self {
            throttling_errors: THROTTLING_ERRORS.into(),
            transient_errors: TRANSIENT_ERRORS.into(),
            invalid_credential_errors: Cow::Borrowed(&[]),
            _inner: PhantomData,
        }
    }
}

/// Builder for [`AwsErrorCodeClassifier`]
#[derive(Debug)]
pub struct AwsErrorCodeClassifierBuilder<E> {
    throttling_errors: Option<Cow<'static, [&'static str]>>,
    transient_errors: Option<Cow<'static, [&'static str]>>,
    invalid_credential_errors: Option<Cow<'static, [&'static str]>>,
    _inner: PhantomData<E>,
}

impl<E> AwsErrorCodeClassifierBuilder<E> {
    /// Set `transient_errors` for the builder
    pub fn transient_errors(
        mut self,
        transient_errors: impl Into<Cow<'static, [&'static str]>>,
    ) -> Self {
        self.transient_errors = Some(transient_errors.into());
        self
    }

    /// Set `invalid_credential_errors` for the builder
    pub fn invalid_credential_errors(
        mut self,
        invalid_credential_errors: impl Into<Cow<'static, [&'static str]>>,
    ) -> Self {
        self.invalid_credential_errors = Some(invalid_credential_errors.into());
        self
    }

    /// Build a new [`AwsErrorCodeClassifier`]
    pub fn build(self) -> AwsErrorCodeClassifier<E> {
        AwsErrorCodeClassifier {
            throttling_errors: self.throttling_errors.unwrap_or(THROTTLING_ERRORS.into()),
            transient_errors: self.transient_errors.unwrap_or(TRANSIENT_ERRORS.into()),
            invalid_credential_errors: self.invalid_credential_errors.unwrap_or(Cow::Borrowed(&[])),
            _inner: self._inner,
        }
    }
}

impl<E> AwsErrorCodeClassifier<E> {
    /// Create a new [`AwsErrorCodeClassifier`]
    pub fn new() -> Self {
        Self::default()
    }

    /// Return a builder that can create a new [`AwsErrorCodeClassifier`]
    pub fn builder() -> AwsErrorCodeClassifierBuilder<E> {
        AwsErrorCodeClassifierBuilder {
            throttling_errors: None,
            transient_errors: None,
            invalid_credential_errors: None,
            _inner: PhantomData,
        }
    }
}

impl<E> ClassifyRetry for AwsErrorCodeClassifier<E>
where
    E: StdError + ProvideErrorMetadata + Send + Sync + 'static,
{
    fn classify_retry(&self, ctx: &InterceptorContext) -> RetryAction {
        // Check for a result
        let output_or_error = ctx.output_or_error();
        // Check for an error
        let error = match output_or_error {
            Some(Ok(_)) | None => return RetryAction::NoActionIndicated,
            Some(Err(err)) => err,
        };

        let retry_after = retry_after_from_ctx(ctx);

        let error_code = OrchestratorError::as_operation_error(error)
            .and_then(|err| err.downcast_ref::<E>())
            .and_then(|err| err.code());

        if let Some(error_code) = error_code {
            if self.throttling_errors.contains(&error_code) {
                return RetryAction::RetryIndicated(RetryReason::RetryableError {
                    kind: ErrorKind::ThrottlingError,
                    retry_after,
                });
            }
            if self.transient_errors.contains(&error_code) {
                return RetryAction::RetryIndicated(RetryReason::RetryableError {
                    kind: ErrorKind::TransientError,
                    retry_after,
                });
            }
            // The token bucket draws `timeout_retry_cost` for a `TransientError`, and an expired
            // or invalid token is not a timeout. `ClientError` draws the plain `retry_cost`.
            if self.invalid_credential_errors.contains(&error_code) {
                return RetryAction::RetryIndicated(RetryReason::RetryableError {
                    kind: ErrorKind::ClientError,
                    retry_after,
                });
            }
        };

        // A bare HTTP 429 with no modeled error code is a throttling error. This check runs after
        // the error-code checks above. The classifier runs before `ModeledAsRetryableClassifier`,
        // so a modeled error's retryable trait still wins.
        let is_too_many_requests = ctx
            .response()
            .map(|res| res.status().into())
            .map(|status: u16| status == 429)
            .unwrap_or(false);
        if is_too_many_requests {
            return RetryAction::RetryIndicated(RetryReason::RetryableError {
                kind: ErrorKind::ThrottlingError,
                retry_after,
            });
        }

        RetryAction::NoActionIndicated
    }

    fn classify_retry_v2(&self, ctx: &InterceptorContext, previous: &RetryAction) -> RetryAction {
        // First, run our own error-code-based classification. When it
        // recognizes an AWS error code it already attaches x-amz-retry-after,
        // so that result stands unchanged.
        let own = self.classify_retry(ctx);
        if own != RetryAction::NoActionIndicated {
            return own;
        }

        // No modeled error code matched. Per the Retry Behavior 2.1 spec,
        // x-amz-retry-after MUST be incorporated into the backoff for ANY
        // retryable error -- including transient errors classified purely by
        // HTTP status (e.g. a bare 500) by HttpStatusCodeClassifier, which
        // cannot read this AWS-specific header. If an earlier-running
        // classifier already marked the response retryable but without an
        // explicit delay, tuck the server-directed delay into that verdict,
        // preserving the upstream error kind. The header alone does not make a
        // response retryable, so we only refine an already-retryable `previous`;
        // an unparsable header leaves retry_after as None and the request falls
        // back to exponential backoff.
        if let RetryAction::RetryIndicated(RetryReason::RetryableError {
            kind,
            retry_after: None,
        }) = previous
        {
            if let Some(retry_after) = retry_after_from_ctx(ctx) {
                return RetryAction::RetryIndicated(RetryReason::RetryableError {
                    kind: *kind,
                    retry_after: Some(retry_after),
                });
            }
        }

        RetryAction::NoActionIndicated
    }

    fn name(&self) -> &'static str {
        "AWS Error Code"
    }

    fn priority(&self) -> RetryClassifierPriority {
        RetryClassifierPriority::run_before(
            RetryClassifierPriority::modeled_as_retryable_classifier(),
        )
    }
}

#[cfg(test)]
mod test {
    use crate::retries::classifiers::{AwsErrorCodeClassifier, INVALID_CREDENTIAL_ERRORS};
    use aws_smithy_runtime_api::client::interceptors::context::InterceptorContext;
    use aws_smithy_runtime_api::client::interceptors::context::{Error, Input};
    use aws_smithy_runtime_api::client::orchestrator::OrchestratorError;
    use aws_smithy_runtime_api::client::retries::classifiers::{ClassifyRetry, RetryAction};
    use aws_smithy_types::body::SdkBody;
    use aws_smithy_types::error::metadata::ProvideErrorMetadata;
    use aws_smithy_types::error::ErrorMetadata;
    use aws_smithy_types::retry::ErrorKind;
    use std::fmt;
    use std::time::Duration;

    #[derive(Debug)]
    struct CodedError {
        metadata: ErrorMetadata,
    }

    impl CodedError {
        fn new(code: &'static str) -> Self {
            Self {
                metadata: ErrorMetadata::builder().code(code).build(),
            }
        }
    }

    impl fmt::Display for CodedError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "Coded Error")
        }
    }

    impl std::error::Error for CodedError {}

    impl ProvideErrorMetadata for CodedError {
        fn meta(&self) -> &ErrorMetadata {
            &self.metadata
        }
    }

    #[test]
    fn classify_by_error_code() {
        let policy = AwsErrorCodeClassifier::<CodedError>::new();
        let mut ctx = InterceptorContext::new(Input::doesnt_matter());
        ctx.set_output_or_error(Err(OrchestratorError::operation(Error::erase(
            CodedError::new("Throttling"),
        ))));

        assert_eq!(policy.classify_retry(&ctx), RetryAction::throttling_error());

        let mut ctx = InterceptorContext::new(Input::doesnt_matter());
        ctx.set_output_or_error(Err(OrchestratorError::operation(Error::erase(
            CodedError::new("RequestTimeout"),
        ))));
        assert_eq!(policy.classify_retry(&ctx), RetryAction::transient_error())
    }

    #[test]
    fn classify_generic() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::new();
        let err = ErrorMetadata::builder().code("SlowDown").build();
        let test_response = http_1x::Response::new("OK").map(SdkBody::from);

        let mut ctx = InterceptorContext::new(Input::doesnt_matter());
        ctx.set_response(test_response.try_into().unwrap());
        ctx.set_output_or_error(Err(OrchestratorError::operation(Error::erase(err))));

        assert_eq!(policy.classify_retry(&ctx), RetryAction::throttling_error());
    }

    #[test]
    fn test_retry_after_header() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::new();
        let err = ErrorMetadata::builder().code("SlowDown").build();
        let res = http_1x::Response::builder()
            .header("x-amz-retry-after", "5000")
            .body("retry later")
            .unwrap()
            .map(SdkBody::from);
        let mut ctx = InterceptorContext::new(Input::doesnt_matter());
        ctx.set_response(res.try_into().unwrap());
        ctx.set_output_or_error(Err(OrchestratorError::operation(Error::erase(err))));

        assert_eq!(
            policy.classify_retry(&ctx),
            RetryAction::retryable_error_with_explicit_delay(
                ErrorKind::ThrottlingError,
                Duration::from_secs(5)
            )
        );
    }

    #[test]
    fn test_invalid_retry_after_header_is_ignored() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::new();
        let err = ErrorMetadata::builder().code("SlowDown").build();
        let res = http_1x::Response::builder()
            .header("x-amz-retry-after", "invalid")
            .body("retry later")
            .unwrap()
            .map(SdkBody::from);
        let mut ctx = InterceptorContext::new(Input::doesnt_matter());
        ctx.set_response(res.try_into().unwrap());
        ctx.set_output_or_error(Err(OrchestratorError::operation(Error::erase(err))));

        // Invalid header ignored — retryable_error() has retry_after: None,
        // so the retry strategy will fall back to exponential backoff.
        assert_eq!(
            policy.classify_retry(&ctx),
            RetryAction::retryable_error(ErrorKind::ThrottlingError)
        );
    }

    /// Build a context whose response optionally carries an `x-amz-retry-after`
    /// header (whose value is a count of **milliseconds**) and whose error
    /// optionally carries an error code (`None` models a bare response with no
    /// identifiable AWS error code, e.g. an unparsable 5xx).
    fn ctx_with(
        retry_after_header_millis: Option<&str>,
        error_code: Option<&'static str>,
    ) -> InterceptorContext {
        let mut builder = http_1x::Response::builder();
        if let Some(millis) = retry_after_header_millis {
            builder = builder.header("x-amz-retry-after", millis);
        }
        let res = builder.body("nope").unwrap().map(SdkBody::from);

        let err = match error_code {
            Some(code) => ErrorMetadata::builder().code(code).build(),
            None => ErrorMetadata::builder().build(),
        };

        let mut ctx = InterceptorContext::new(Input::doesnt_matter());
        ctx.set_response(res.try_into().unwrap());
        ctx.set_output_or_error(Err(OrchestratorError::operation(Error::erase(err))));
        ctx
    }

    // The headline scenario: a bare 5xx with no identifiable AWS error code that
    // an earlier classifier (`HttpStatusCodeClassifier`) marked transient.
    // `classify_retry_v2` attaches the server-directed delay from
    // `x-amz-retry-after`, which that earlier classifier cannot read. The header
    // is a count of milliseconds, so 5000ms == 5s. The clamping
    // to `[t_i, 5 + t_i]` happens later in the backoff strategy, so the
    // classifier stores the raw parsed duration.
    #[test]
    fn classify_retry_v2_attaches_server_delay_on_bare_5xx() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::new();
        // No error code -> this classifier's own classification is `NoActionIndicated`.
        let ctx = ctx_with(Some("5000"), None);

        let previous = RetryAction::transient_error();
        assert_eq!(
            policy.classify_retry_v2(&ctx, &previous),
            RetryAction::retryable_error_with_explicit_delay(
                ErrorKind::TransientError,
                Duration::from_secs(5)
            ),
        );
    }

    // Same refinement occurs when there is an error code that this classifier
    // simply doesn't recognize ("InternalError" is not in its throttling/transient
    // lists), so its own classification is still `NoActionIndicated`.
    #[test]
    fn classify_retry_v2_attaches_server_delay_on_unrecognized_error_code() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::new();
        let ctx = ctx_with(Some("5000"), Some("InternalError"));

        let previous = RetryAction::transient_error();
        assert_eq!(
            policy.classify_retry_v2(&ctx, &previous),
            RetryAction::retryable_error_with_explicit_delay(
                ErrorKind::TransientError,
                Duration::from_secs(5)
            ),
        );
    }

    // The `kind` of the previous (already-retryable) verdict must be preserved
    // when the server-directed delay is tucked in.
    #[test]
    fn classify_retry_v2_preserves_previous_kind() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::new();
        let ctx = ctx_with(Some("2500"), None);

        let previous = RetryAction::retryable_error(ErrorKind::ServerError);
        assert_eq!(
            policy.classify_retry_v2(&ctx, &previous),
            RetryAction::retryable_error_with_explicit_delay(
                ErrorKind::ServerError,
                Duration::from_millis(2500)
            ),
        );
    }

    // When this classifier recognizes the error code itself, its own verdict
    // (which already attaches `x-amz-retry-after`) stands unchanged, regardless
    // of what an earlier classifier decided. `SlowDown` is a
    // throttling error (not transient).
    #[test]
    fn classify_retry_v2_prefers_own_error_code_verdict() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::new();
        let ctx = ctx_with(Some("5000"), Some("SlowDown"));

        // Even with a `previous` transient verdict, the modeled throttling code wins.
        let previous = RetryAction::transient_error();
        assert_eq!(
            policy.classify_retry_v2(&ctx, &previous),
            RetryAction::retryable_error_with_explicit_delay(
                ErrorKind::ThrottlingError,
                Duration::from_secs(5)
            ),
        );
    }

    // The header alone must not make a response retryable: if no earlier
    // classifier marked the response retryable, `classify_retry_v2` indicates no
    // action even when `x-amz-retry-after` is present.
    #[test]
    fn classify_retry_v2_ignores_header_without_retryable_previous() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::new();
        let ctx = ctx_with(Some("5000"), None);

        assert_eq!(
            policy.classify_retry_v2(&ctx, &RetryAction::NoActionIndicated),
            RetryAction::NoActionIndicated,
        );
    }

    // When the previous verdict already carries an explicit delay, the
    // refinement branch (which only matches `retry_after: None`) is skipped and
    // this classifier abstains by returning `NoActionIndicated`. Abstaining is
    // precisely how it avoids overriding the existing delay: in
    // `run_classifiers_on_ctx`, a `NoActionIndicated` result is a no-op that
    // leaves the accumulated verdict (here, the `Some(1s)` delay) untouched.
    // That end-to-end preservation is exercised in the aws-smithy-runtime
    // `run_classifiers_on_ctx` test.
    #[test]
    fn classify_retry_v2_abstains_when_previous_has_explicit_delay() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::new();
        let ctx = ctx_with(Some("5000"), None);

        let previous = RetryAction::retryable_error_with_explicit_delay(
            ErrorKind::TransientError,
            Duration::from_secs(1),
        );
        assert_eq!(
            policy.classify_retry_v2(&ctx, &previous),
            RetryAction::NoActionIndicated,
        );
    }

    // Invalid values in `x-amz-retry-after` must be ignored (fall
    // back to exponential backoff). With no header, or an unparsable one, an
    // already-retryable `previous` is left as-is (this classifier returns
    // `NoActionIndicated`).
    #[test]
    fn classify_retry_v2_falls_back_without_valid_header() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::new();

        let previous = RetryAction::transient_error();
        // Absent header.
        assert_eq!(
            policy.classify_retry_v2(&ctx_with(None, None), &previous),
            RetryAction::NoActionIndicated,
        );
        // Unparsable header.
        assert_eq!(
            policy.classify_retry_v2(&ctx_with(Some("invalid"), None), &previous),
            RetryAction::NoActionIndicated,
        );
    }

    #[test]
    fn classify_invalid_credential_errors() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::builder()
            .invalid_credential_errors(INVALID_CREDENTIAL_ERRORS)
            .build();
        for code in ["ExpiredToken", "ExpiredTokenException"] {
            assert_eq!(
                policy.classify_retry(&ctx_with(None, Some(code))),
                RetryAction::retryable_error(ErrorKind::ClientError),
                "{code} should be a retryable client error"
            );
            assert_eq!(
                policy.classify_retry_v2(
                    &ctx_with(None, Some(code)),
                    &RetryAction::NoActionIndicated
                ),
                RetryAction::retryable_error(ErrorKind::ClientError),
                "{code} should be a retryable client error (v2)"
            );
        }
    }

    #[test]
    fn invalid_credential_errors_are_not_retried_by_default() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::new();
        for code in INVALID_CREDENTIAL_ERRORS {
            assert_eq!(
                policy.classify_retry(&ctx_with(None, Some(code))),
                RetryAction::NoActionIndicated,
                "{code} should not be retried"
            );
        }
    }

    #[test]
    fn codes_outside_the_list_are_not_retried() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::builder()
            .invalid_credential_errors(INVALID_CREDENTIAL_ERRORS)
            .build();
        for code in ["InvalidToken", "AccessDenied", "InvalidTokenException"] {
            assert_eq!(
                policy.classify_retry(&ctx_with(None, Some(code))),
                RetryAction::NoActionIndicated,
                "{code} should not be retried"
            );
        }
    }

    #[test]
    fn invalid_credential_error_carries_retry_after() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::builder()
            .invalid_credential_errors(INVALID_CREDENTIAL_ERRORS)
            .build();
        assert_eq!(
            policy.classify_retry(&ctx_with(Some("2000"), Some("ExpiredToken"))),
            RetryAction::retryable_error_with_explicit_delay(
                ErrorKind::ClientError,
                Duration::from_secs(2)
            )
        );
    }

    // Build a context with the given HTTP status, an optional `x-amz-retry-after` (milliseconds)
    // header, and an error carrying no identifiable AWS error code.
    fn ctx_with_status(status: u16, retry_after_header_millis: Option<&str>) -> InterceptorContext {
        let mut builder = http_1x::Response::builder().status(status);
        if let Some(millis) = retry_after_header_millis {
            builder = builder.header("x-amz-retry-after", millis);
        }
        let res = builder.body("nope").unwrap().map(SdkBody::from);
        let mut ctx = InterceptorContext::new(Input::doesnt_matter());
        ctx.set_response(res.try_into().unwrap());
        ctx.set_output_or_error(Err(OrchestratorError::operation(Error::erase(
            ErrorMetadata::builder().build(),
        ))));
        ctx
    }

    // A bare 429 with no modeled error code is a throttling error.
    #[test]
    fn bare_429_is_throttling() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::new();
        assert_eq!(
            policy.classify_retry(&ctx_with_status(429, None)),
            RetryAction::throttling_error()
        );
    }

    // The 429 throttling verdict still honors x-amz-retry-after (5000ms == 5s).
    #[test]
    fn bare_429_carries_retry_after() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::new();
        assert_eq!(
            policy.classify_retry(&ctx_with_status(429, Some("5000"))),
            RetryAction::retryable_error_with_explicit_delay(
                ErrorKind::ThrottlingError,
                Duration::from_secs(5)
            )
        );
    }

    #[test]
    fn invalid_credential_errors_builder_override() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::builder()
            .invalid_credential_errors(&["CustomExpired"][..])
            .build();
        assert_eq!(
            policy.classify_retry(&ctx_with(None, Some("CustomExpired"))),
            RetryAction::retryable_error(ErrorKind::ClientError)
        );
        assert_eq!(
            policy.classify_retry(&ctx_with(None, Some("ExpiredToken"))),
            RetryAction::NoActionIndicated
        );
    }

    // A non-429 response with no error code is not retried by this classifier.
    #[test]
    fn non_429_without_code_is_no_action() {
        let policy = AwsErrorCodeClassifier::<ErrorMetadata>::new();
        assert_eq!(
            policy.classify_retry(&ctx_with_status(418, None)),
            RetryAction::NoActionIndicated
        );
    }

    // A modeled error's retryable trait wins over the bare-429 rule, because
    // AwsErrorCodeClassifier runs before ModeledAsRetryableClassifier.
    #[test]
    fn modeled_retryable_wins_over_bare_429() {
        use aws_smithy_runtime::client::retries::classifiers::{
            run_classifiers_on_ctx, ModeledAsRetryableClassifier,
        };
        use aws_smithy_runtime_api::client::retries::classifiers::SharedRetryClassifier;
        use aws_smithy_types::retry::ProvideErrorKind;

        #[derive(Debug)]
        struct TestError {
            meta: ErrorMetadata,
            retryable: Option<ErrorKind>,
        }
        impl fmt::Display for TestError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "test error")
            }
        }
        impl std::error::Error for TestError {}
        impl ProvideErrorMetadata for TestError {
            fn meta(&self) -> &ErrorMetadata {
                &self.meta
            }
        }
        impl ProvideErrorKind for TestError {
            fn retryable_error_kind(&self) -> Option<ErrorKind> {
                self.retryable
            }
            fn code(&self) -> Option<&str> {
                None
            }
        }

        fn ctx_for(retryable: Option<ErrorKind>) -> InterceptorContext {
            let res = http_1x::Response::builder()
                .status(429)
                .body("nope")
                .unwrap()
                .map(SdkBody::from);
            let mut ctx = InterceptorContext::new(Input::doesnt_matter());
            ctx.set_response(res.try_into().unwrap());
            ctx.set_output_or_error(Err(OrchestratorError::operation(Error::erase(TestError {
                meta: ErrorMetadata::builder().build(),
                retryable,
            }))));
            ctx
        }

        // Priority order: AwsErrorCodeClassifier runs before the modeled classifier.
        let classifiers = || {
            vec![
                SharedRetryClassifier::new(AwsErrorCodeClassifier::<TestError>::new()),
                SharedRetryClassifier::new(ModeledAsRetryableClassifier::<TestError>::new()),
            ]
        };

        // Modeled retryable -> the trait wins over the 429 throttling rule.
        assert_eq!(
            run_classifiers_on_ctx(
                classifiers().into_iter(),
                &ctx_for(Some(ErrorKind::ServerError))
            ),
            RetryAction::retryable_error(ErrorKind::ServerError),
        );

        // Not modeled-retryable -> the bare-429 throttling rule stands.
        assert_eq!(
            run_classifiers_on_ctx(classifiers().into_iter(), &ctx_for(None)),
            RetryAction::throttling_error(),
        );
    }
}
