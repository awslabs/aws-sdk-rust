/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use aws_credential_types::attributes::AccountId;
use aws_credential_types::provider::{self, error::CredentialsError};
use aws_credential_types::Credentials as AwsCredentials;
use aws_sdk_sts::operation::assume_role::AssumeRoleError;
use aws_sdk_sts::operation::assume_role_with_web_identity::AssumeRoleWithWebIdentityError;
use aws_sdk_sts::types::{AssumedRoleUser, Credentials as StsCredentials};
use aws_smithy_types::error::metadata::ProvideErrorMetadata;

use std::time::{SystemTime, UNIX_EPOCH};

/// Convert STS credentials to aws_auth::Credentials
pub(crate) fn into_credentials(
    sts_credentials: Option<StsCredentials>,
    assumed_role_user: Option<AssumedRoleUser>,
    provider_name: &'static str,
) -> provider::Result {
    let sts_credentials = sts_credentials
        .ok_or_else(|| CredentialsError::unhandled("STS credentials must be defined"))?;
    let expiration = SystemTime::try_from(sts_credentials.expiration).map_err(|_| {
        CredentialsError::unhandled(
            "credential expiration time cannot be represented by a SystemTime",
        )
    })?;
    let mut builder = AwsCredentials::builder()
        .access_key_id(sts_credentials.access_key_id)
        .secret_access_key(sts_credentials.secret_access_key)
        .session_token(sts_credentials.session_token)
        .expiry(expiration)
        .provider_name(provider_name);
    if let Some(AssumedRoleUser { arn, .. }) = assumed_role_user {
        builder.set_account_id(parse_account_id(&arn));
    }
    Ok(builder.build())
}

/// Create a default STS session name
///
/// STS Assume Role providers MUST assign a name to their generated session. When a user does not
/// provide a name for the session, the provider will choose a name composed of a base + a timestamp,
/// e.g. `profile-file-provider-123456789`
pub(crate) fn default_session_name(base: &str, ts: SystemTime) -> String {
    let now = ts.duration_since(UNIX_EPOCH).expect("post epoch");
    format!("{}-{}", base, now.as_millis())
}

// The account ID is optional on credentials, and some S3-compatible STS endpoints return
// an empty ARN, so an ARN without an account ID component is not an error.
//
// TODO(https://github.com/smithy-lang/smithy-rs/issues/4090): Consider making a `pub` Arn parser
fn parse_account_id(arn: &str) -> Option<AccountId> {
    arn.split(':').nth(4).map(AccountId::from)
}

// STS error codes that need the caller to act, such as fixing the role or the identity token.
// The AssumeRole and web identity checks below read the error code, because AssumeRole does not
// model every code in this list.
const NON_RECOVERABLE_STS_CODES: &[&str] = &[
    "AccessDenied",
    "IDPRejectedClaim",
    "InvalidIdentityToken",
    "MalformedPolicyDocument",
    "PackedPolicyTooLarge",
    "RegionDisabledException",
];

pub(crate) fn assume_role_error_is_non_recoverable(err: &AssumeRoleError) -> bool {
    matches!(
        err,
        AssumeRoleError::MalformedPolicyDocumentException(_)
            | AssumeRoleError::PackedPolicyTooLargeException(_)
            | AssumeRoleError::RegionDisabledException(_)
    ) || err
        .code()
        .is_some_and(|c| NON_RECOVERABLE_STS_CODES.contains(&c))
}

pub(crate) fn web_identity_error_is_non_recoverable(err: &AssumeRoleWithWebIdentityError) -> bool {
    matches!(
        err,
        AssumeRoleWithWebIdentityError::IdpRejectedClaimException(_)
            | AssumeRoleWithWebIdentityError::InvalidIdentityTokenException(_)
            | AssumeRoleWithWebIdentityError::MalformedPolicyDocumentException(_)
            | AssumeRoleWithWebIdentityError::PackedPolicyTooLargeException(_)
            | AssumeRoleWithWebIdentityError::RegionDisabledException(_)
    ) || err
        .code()
        .is_some_and(|c| NON_RECOVERABLE_STS_CODES.contains(&c))
}

#[cfg(test)]
mod test {
    use super::*;
    use aws_sdk_sts::types::error::{
        ExpiredTokenException, IdpCommunicationErrorException, IdpRejectedClaimException,
        InvalidIdentityTokenException, MalformedPolicyDocumentException,
        PackedPolicyTooLargeException, RegionDisabledException,
    };
    use aws_smithy_types::error::ErrorMetadata;

    fn account_id_for(arn: &str) -> Option<String> {
        let sts_credentials = StsCredentials::builder()
            .access_key_id("akid")
            .secret_access_key("secret")
            .session_token("token")
            .expiration(aws_smithy_types::DateTime::from_secs(1_000_000_000))
            .build()
            .unwrap();
        let assumed_role_user = AssumedRoleUser::builder()
            .assumed_role_id("")
            .arn(arn)
            .build()
            .unwrap();
        let credentials = into_credentials(Some(sts_credentials), Some(assumed_role_user), "test")
            .expect("the ARN must not fail the credentials");
        credentials.account_id().map(|id| id.as_str().to_owned())
    }

    #[test]
    fn account_id_is_taken_from_the_assumed_role_arn() {
        assert_eq!(
            Some("123456789012".to_owned()),
            account_id_for("arn:aws:sts::123456789012:assumed-role/role/session")
        );
    }

    // Some S3-compatible STS endpoints, such as MinIO, return an empty ARN
    #[test]
    fn arn_without_account_id_component_still_yields_credentials() {
        for arn in ["", "FullAccess", "arn:aws:sts:"] {
            assert_eq!(None, account_id_for(arn), "{arn:?}");
        }
    }

    fn error_with_code(code: &str) -> ErrorMetadata {
        ErrorMetadata::builder().code(code).build()
    }

    #[test]
    fn assume_role_non_recoverable_classification() {
        for err in [
            AssumeRoleError::MalformedPolicyDocumentException(
                MalformedPolicyDocumentException::builder().build(),
            ),
            AssumeRoleError::PackedPolicyTooLargeException(
                PackedPolicyTooLargeException::builder().build(),
            ),
            AssumeRoleError::RegionDisabledException(RegionDisabledException::builder().build()),
            AssumeRoleError::generic(error_with_code("AccessDenied")),
            // AssumeRole does not model these codes.
            AssumeRoleError::generic(error_with_code("IDPRejectedClaim")),
            AssumeRoleError::generic(error_with_code("InvalidIdentityToken")),
        ] {
            assert!(
                assume_role_error_is_non_recoverable(&err),
                "expected non-recoverable: {err:?}"
            );
        }
        for err in [
            AssumeRoleError::ExpiredTokenException(ExpiredTokenException::builder().build()),
            AssumeRoleError::generic(error_with_code("ThrottlingException")),
        ] {
            assert!(
                !assume_role_error_is_non_recoverable(&err),
                "expected recoverable: {err:?}"
            );
        }
    }

    #[test]
    fn web_identity_non_recoverable_classification() {
        for err in [
            AssumeRoleWithWebIdentityError::IdpRejectedClaimException(
                IdpRejectedClaimException::builder().build(),
            ),
            AssumeRoleWithWebIdentityError::InvalidIdentityTokenException(
                InvalidIdentityTokenException::builder().build(),
            ),
            AssumeRoleWithWebIdentityError::MalformedPolicyDocumentException(
                MalformedPolicyDocumentException::builder().build(),
            ),
            AssumeRoleWithWebIdentityError::PackedPolicyTooLargeException(
                PackedPolicyTooLargeException::builder().build(),
            ),
            AssumeRoleWithWebIdentityError::RegionDisabledException(
                RegionDisabledException::builder().build(),
            ),
            AssumeRoleWithWebIdentityError::generic(error_with_code("AccessDenied")),
        ] {
            assert!(
                web_identity_error_is_non_recoverable(&err),
                "expected non-recoverable: {err:?}"
            );
        }
        for err in [
            AssumeRoleWithWebIdentityError::IdpCommunicationErrorException(
                IdpCommunicationErrorException::builder().build(),
            ),
            AssumeRoleWithWebIdentityError::ExpiredTokenException(
                ExpiredTokenException::builder().build(),
            ),
        ] {
            assert!(
                !web_identity_error_is_non_recoverable(&err),
                "expected recoverable: {err:?}"
            );
        }
    }
}
