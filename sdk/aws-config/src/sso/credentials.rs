/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! SSO Credentials Provider
//!
//! This credentials provider enables loading credentials from `~/.aws/sso/cache`. For more information,
//! see [Using AWS SSO Credentials](https://docs.aws.amazon.com/toolkit-for-vscode/latest/userguide/sso-credentials.html)
//!
//! This provider is included automatically when profiles are loaded.

use super::cache::{load_cached_token, CachedSsoTokenError};
use super::token::SsoTokenProviderError;
use crate::identity::IdentityCache;
use crate::provider_config::ProviderConfig;
use crate::sso::SsoTokenProvider;
use aws_credential_types::credential_feature::AwsCredentialFeature;
use aws_credential_types::provider::{
    self,
    error::{CredentialsError, TokenError},
    future, ProvideCredentials,
};
use aws_credential_types::Credentials;
use aws_credential_types::StaticStabilityEligible;
use aws_sdk_sso::operation::get_role_credentials::GetRoleCredentialsError;
use aws_sdk_sso::types::RoleCredentials;
use aws_sdk_sso::Client as SsoClient;
use aws_smithy_async::time::SharedTimeSource;
use aws_smithy_types::DateTime;
use aws_types::os_shim_internal::{Env, Fs};
use aws_types::region::Region;
use aws_types::SdkConfig;
use std::error::Error as _;

/// SSO Credentials Provider
///
/// _Note: This provider is part of the default credentials chain and is integrated with the profile-file provider._
///
/// This credentials provider will use cached SSO tokens stored in `~/.aws/sso/cache/<hash>.json`.
/// Two different values will be tried for `<hash>` in order:
/// 1. The configured [`session_name`](Builder::session_name).
/// 2. The configured [`start_url`](Builder::start_url).
#[derive(Debug)]
pub struct SsoCredentialsProvider {
    fs: Fs,
    env: Env,
    sso_provider_config: SsoProviderConfig,
    sdk_config: SdkConfig,
    token_provider: Option<SsoTokenProvider>,
    time_source: SharedTimeSource,
}

impl SsoCredentialsProvider {
    /// Creates a builder for [`SsoCredentialsProvider`]
    pub fn builder() -> Builder {
        Builder::new()
    }

    pub(crate) fn new(
        provider_config: &ProviderConfig,
        sso_provider_config: SsoProviderConfig,
    ) -> Self {
        let fs = provider_config.fs();
        let env = provider_config.env();

        let token_provider = if let Some(session_name) = &sso_provider_config.session_name {
            Some(
                SsoTokenProvider::builder()
                    .configure(&provider_config.client_config())
                    .start_url(&sso_provider_config.start_url)
                    .session_name(session_name)
                    .region(sso_provider_config.region.clone())
                    .build_with(env.clone(), fs.clone()),
            )
        } else {
            None
        };

        SsoCredentialsProvider {
            fs,
            env,
            sso_provider_config,
            sdk_config: provider_config.client_config(),
            token_provider,
            time_source: provider_config.time_source(),
        }
    }

    async fn credentials(&self) -> provider::Result {
        load_sso_credentials(
            &self.sso_provider_config,
            &self.sdk_config,
            self.token_provider.as_ref(),
            &self.env,
            &self.fs,
            self.time_source.clone(),
        )
        .await
        .map(|mut creds| {
            creds
                .get_property_mut_or_default::<Vec<AwsCredentialFeature>>()
                .push(AwsCredentialFeature::CredentialsSso);
            creds.set_property(StaticStabilityEligible::default());
            creds
        })
    }
}

impl ProvideCredentials for SsoCredentialsProvider {
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        future::ProvideCredentials::new(self.credentials())
    }
}

/// Builder for [`SsoCredentialsProvider`]
#[derive(Default, Debug, Clone)]
pub struct Builder {
    provider_config: Option<ProviderConfig>,
    account_id: Option<String>,
    region: Option<Region>,
    role_name: Option<String>,
    start_url: Option<String>,
    session_name: Option<String>,
}

impl Builder {
    /// Create a new builder for [`SsoCredentialsProvider`]
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the configuration used for this provider
    pub fn configure(mut self, provider_config: &ProviderConfig) -> Self {
        self.provider_config = Some(provider_config.clone());
        self
    }

    /// Set the account id used for SSO
    ///
    /// This is a required field.
    pub fn account_id(mut self, account_id: impl Into<String>) -> Self {
        self.account_id = Some(account_id.into());
        self
    }

    /// Set the account id used for SSO
    ///
    /// This is a required field.
    pub fn set_account_id(&mut self, account_id: Option<String>) -> &mut Self {
        self.account_id = account_id;
        self
    }

    /// Set the region used for SSO
    ///
    /// This is a required field.
    pub fn region(mut self, region: Region) -> Self {
        self.region = Some(region);
        self
    }

    /// Set the region used for SSO
    ///
    /// This is a required field.
    pub fn set_region(&mut self, region: Option<Region>) -> &mut Self {
        self.region = region;
        self
    }

    /// Set the role name used for SSO
    ///
    /// This is a required field.
    pub fn role_name(mut self, role_name: impl Into<String>) -> Self {
        self.role_name = Some(role_name.into());
        self
    }

    /// Set the role name used for SSO
    ///
    /// This is a required field.
    pub fn set_role_name(&mut self, role_name: Option<String>) -> &mut Self {
        self.role_name = role_name;
        self
    }

    /// Set the start URL used for SSO
    ///
    /// This is a required field.
    pub fn start_url(mut self, start_url: impl Into<String>) -> Self {
        self.start_url = Some(start_url.into());
        self
    }

    /// Set the start URL used for SSO
    ///
    /// This is a required field.
    pub fn set_start_url(&mut self, start_url: Option<String>) -> &mut Self {
        self.start_url = start_url;
        self
    }

    /// Set the session name used for SSO
    pub fn session_name(mut self, session_name: impl Into<String>) -> Self {
        self.session_name = Some(session_name.into());
        self
    }

    /// Set the session name used for SSO
    pub fn set_session_name(&mut self, session_name: Option<String>) -> &mut Self {
        self.session_name = session_name;
        self
    }

    /// Construct an SsoCredentialsProvider from the builder
    ///
    /// # Panics
    /// This method will panic if the any of the following required fields are unset:
    /// - [`start_url`](Self::start_url)
    /// - [`role_name`](Self::role_name)
    /// - [`account_id`](Self::account_id)
    /// - [`region`](Self::region)
    pub fn build(self) -> SsoCredentialsProvider {
        let provider_config = self.provider_config.unwrap_or_default();
        let sso_config = SsoProviderConfig {
            account_id: self.account_id.expect("account_id must be set"),
            region: self.region.expect("region must be set"),
            role_name: self.role_name.expect("role_name must be set"),
            start_url: self.start_url.expect("start_url must be set"),
            session_name: self.session_name,
        };
        SsoCredentialsProvider::new(&provider_config, sso_config)
    }
}

#[derive(Debug)]
pub(crate) struct SsoProviderConfig {
    pub(crate) account_id: String,
    pub(crate) role_name: String,
    pub(crate) start_url: String,
    pub(crate) region: Region,
    pub(crate) session_name: Option<String>,
}

fn resolved_token_error_is_non_recoverable(err: &TokenError) -> bool {
    err.source()
        .and_then(|source| source.downcast_ref::<SsoTokenProviderError>())
        .is_some_and(|e| matches!(e, SsoTokenProviderError::FailedToLoadToken { .. }))
}

// Classifies a failure from the legacy `load_cached_token` path. A cached SSO token that is missing
// or malformed is non-recoverable: it requires re-authentication (`aws sso login`) and retrying the
// load will not fix it. Transient or environmental failures are left recoverable so that static
// stability continues serving the last successfully cached credentials.
fn cached_sso_token_error_is_non_recoverable(err: &CachedSsoTokenError) -> bool {
    match err {
        // Malformed token file, or a required field that is missing or cannot be parsed.
        CachedSsoTokenError::MissingField(_)
        | CachedSsoTokenError::InvalidField { .. }
        | CachedSsoTokenError::JsonError(_)
        | CachedSsoTokenError::FailedToFormatDateTime { .. } => true,
        // A missing token file is non-recoverable; other I/O errors (e.g. a transient permission or
        // resource issue) may succeed on a later attempt, so they remain recoverable.
        CachedSsoTokenError::IoError { source, .. } => {
            source.kind() == std::io::ErrorKind::NotFound
        }
        // No positive knowledge that a retry will fail, so keep these recoverable.
        CachedSsoTokenError::NoHomeDirectory | CachedSsoTokenError::Other(_) => false,
    }
}

fn get_role_credentials_error_is_non_recoverable(err: &GetRoleCredentialsError) -> bool {
    matches!(err, GetRoleCredentialsError::UnauthorizedException(_))
}

async fn load_sso_credentials(
    sso_provider_config: &SsoProviderConfig,
    sdk_config: &SdkConfig,
    token_provider: Option<&SsoTokenProvider>,
    env: &Env,
    fs: &Fs,
    time_source: SharedTimeSource,
) -> provider::Result {
    let token = if let Some(token_provider) = token_provider {
        token_provider
            .resolve_token(time_source.clone())
            .await
            .map_err(|err| {
                let expired = err
                    .source()
                    .and_then(|source| source.downcast_ref::<SsoTokenProviderError>())
                    .is_some_and(|e| matches!(e, SsoTokenProviderError::ExpiredToken));
                // Role credentials issued with the token can still be used until they expire.
                if expired {
                    CredentialsError::source_expired(err)
                } else if resolved_token_error_is_non_recoverable(&err) {
                    CredentialsError::non_recoverable(err)
                } else {
                    CredentialsError::provider_error(err)
                }
            })?
    } else {
        // Backwards compatible token loading that uses `start_url` instead of `session_name`
        load_cached_token(env, fs, &sso_provider_config.start_url)
            .await
            .map_err(|err| {
                if cached_sso_token_error_is_non_recoverable(&err) {
                    CredentialsError::non_recoverable(err)
                } else {
                    CredentialsError::provider_error(err)
                }
            })?
    };
    // The token stays expired when the provider cannot refresh it. The token can lack the refresh
    // metadata, or the refresh attempt can fail. The provider returns an error and does not call
    // `GetRoleCredentials` with the expired token.
    if token.expires_at <= time_source.now() {
        return Err(CredentialsError::source_expired(
            SsoTokenProviderError::ExpiredToken,
        ));
    }

    let config = sdk_config
        .to_builder()
        .region(sso_provider_config.region.clone())
        .identity_cache(IdentityCache::no_cache())
        .build();
    // TODO(enableNewSmithyRuntimeCleanup): Use `customize().config_override()` to set the region instead of creating a new client once middleware is removed
    let client = SsoClient::new(&config);
    let resp = client
        .get_role_credentials()
        .role_name(&sso_provider_config.role_name)
        .access_token(&*token.access_token)
        .account_id(&sso_provider_config.account_id)
        .send()
        .await
        .map_err(|err| {
            if err
                .as_service_error()
                .is_some_and(get_role_credentials_error_is_non_recoverable)
            {
                CredentialsError::non_recoverable(err)
            } else {
                CredentialsError::provider_error(err)
            }
        })?;
    let credentials: RoleCredentials = resp
        .role_credentials
        .ok_or_else(|| CredentialsError::unhandled("SSO did not return credentials"))?;
    let akid = credentials
        .access_key_id
        .ok_or_else(|| CredentialsError::unhandled("no access key id in response"))?;
    let secret_key = credentials
        .secret_access_key
        .ok_or_else(|| CredentialsError::unhandled("no secret key in response"))?;
    // The SSO model sets `expiration` to 0 by default. By design, the provider treats 0 as a
    // missing expiration. Without this, the identity cache would see credentials that expired in
    // 1970 and refresh them on every call.
    let expiration = match credentials.expiration {
        0 => None,
        millis => Some(DateTime::from_millis(millis).try_into().map_err(|err| {
            CredentialsError::unhandled(format!(
                "expiration could not be converted into a system time: {err}",
            ))
        })?),
    };
    let mut builder = Credentials::builder()
        .access_key_id(akid)
        .secret_access_key(secret_key)
        .account_id(&sso_provider_config.account_id)
        .provider_name("SSO");
    builder.set_expiry(expiration);
    builder.set_session_token(credentials.session_token);
    Ok(builder.build())
}

#[cfg(test)]
mod test {
    use super::*;
    use aws_sdk_sso::types::error::UnauthorizedException;
    use aws_smithy_types::error::ErrorMetadata;

    // The cached SSO token expired at 1640437200 (2021-12-25T13:00:00Z). The test clock is 30
    // minutes later, at 1640439000.
    const EXPIRED_TOKEN: &str = r#"
        { "startUrl": "https://d-123.awsapps.com/start",
          "region": "us-west-2",
          "accessToken": "cachedtoken",
          "expiresAt": "2021-12-25T13:00:00Z",
          "clientId": "clientid",
          "clientSecret": "YSBzZWNyZXQ=",
          "registrationExpiresAt": "2022-12-25T13:30:00Z",
          "refreshToken": "cachedrefreshtoken" }
        "#;
    // Cache file for the session name `test`.
    const SESSION_TOKEN_PATH: &str =
        "/home/user/.aws/sso/cache/a94a8fe5ccb19ba61c4c0873d391e987982fbbd3.json";
    // Cache file for the start URL, read when no session name is set.
    const START_URL_TOKEN_PATH: &str =
        "/home/user/.aws/sso/cache/2b829a45f04c9828cb45b7d092d8e4aa30818393.json";

    fn test_time_source() -> SharedTimeSource {
        use aws_smithy_async::time::StaticTimeSource;
        use std::time::{Duration, UNIX_EPOCH};
        SharedTimeSource::new(StaticTimeSource::new(
            UNIX_EPOCH + Duration::from_secs(1640439000),
        ))
    }

    fn test_sso_provider_config(session_name: Option<&str>) -> SsoProviderConfig {
        SsoProviderConfig {
            account_id: "123456789012".into(),
            role_name: "role".into(),
            start_url: "https://d-123.awsapps.com/start".into(),
            region: Region::new("us-west-2"),
            session_name: session_name.map(Into::into),
        }
    }

    // Loads role credentials with an expired SSO token through the session path. A token with a
    // refresh token gets one failed refresh request. Returns the error and the number of HTTP
    // requests sent.
    async fn load_with_expired_token(token: &str) -> (CredentialsError, usize) {
        use aws_smithy_http_client::test_util::{ReplayEvent, StaticReplayClient};
        use aws_smithy_types::body::SdkBody;
        use aws_smithy_types::retry::RetryConfig;

        let fs = Fs::from_slice(&[(SESSION_TOKEN_PATH, token)]);
        let env = Env::from_slice(&[("HOME", "/home/user")]);
        let time_source = test_time_source();
        // The only response is a failed refresh. A `GetRoleCredentials` call would send a second
        // request.
        let http_client = StaticReplayClient::new(vec![ReplayEvent::new(
            http::Request::builder()
                .uri("https://oidc.us-west-2.amazonaws.com/token")
                .body(SdkBody::empty())
                .unwrap(),
            http::Response::builder()
                .status(500)
                .body(SdkBody::empty())
                .unwrap(),
        )]);
        let sdk_config = SdkConfig::builder()
            .http_client(http_client.clone())
            .time_source(time_source.clone())
            .retry_config(RetryConfig::disabled())
            .behavior_version(crate::BehaviorVersion::latest())
            .build();
        let token_provider = SsoTokenProvider::builder()
            .configure(&sdk_config)
            .session_name("test")
            .region(Region::new("us-west-2"))
            .start_url("https://d-123.awsapps.com/start")
            .build_with(env.clone(), fs.clone());

        let err = load_sso_credentials(
            &test_sso_provider_config(Some("test")),
            &sdk_config,
            Some(&token_provider),
            &env,
            &fs,
            time_source,
        )
        .await
        .expect_err("an expired token must fail");
        (err, http_client.actual_requests().count())
    }

    // An expired SSO token with a failed refresh is a source-expired error. The provider does not
    // call `GetRoleCredentials` with the token.
    #[tokio::test]
    async fn expired_token_with_failed_refresh_is_source_expired() {
        let (err, requests) = load_with_expired_token(EXPIRED_TOKEN).await;
        assert!(matches!(err, CredentialsError::SourceExpired(_)), "{err:?}");
        assert_eq!(requests, 1, "only the failed refresh is sent");
    }

    // The provider cannot refresh an expired SSO token that has no refresh token.
    #[tokio::test]
    async fn expired_token_without_refresh_token_is_source_expired() {
        let token = EXPIRED_TOKEN.replace(
            r#",
          "refreshToken": "cachedrefreshtoken""#,
            "",
        );
        assert!(!token.contains("refreshToken"));
        let (err, requests) = load_with_expired_token(&token).await;
        assert!(matches!(err, CredentialsError::SourceExpired(_)), "{err:?}");
        assert_eq!(requests, 0, "no refresh is attempted");
    }

    // Builds a provider that reads the token for the start URL. That path never refreshes the
    // token.
    fn start_url_provider(
        token: &str,
        http_client: impl aws_smithy_runtime_api::client::http::HttpClient + 'static,
    ) -> SsoCredentialsProvider {
        let provider_config = ProviderConfig::empty()
            .with_fs(Fs::from_slice(&[(START_URL_TOKEN_PATH, token)]))
            .with_env(Env::from_slice(&[("HOME", "/home/user")]))
            .with_http_client(http_client)
            .with_time_source(test_time_source())
            .with_region(Some(Region::new("us-west-2")));
        SsoCredentialsProvider::new(&provider_config, test_sso_provider_config(None))
    }

    // On the start URL path, the provider cannot refresh an expired token.
    #[tokio::test]
    async fn expired_start_url_token_is_source_expired() {
        let provider = start_url_provider(EXPIRED_TOKEN, crate::test_case::no_traffic_client());
        let err = provider
            .provide_credentials()
            .await
            .expect_err("an expired token must fail");
        assert!(matches!(err, CredentialsError::SourceExpired(_)), "{err:?}");
    }

    // The SSO model's default expiration of 0 means the role credentials have no expiration.
    #[tokio::test]
    async fn zero_expiration_is_missing() {
        use aws_smithy_http_client::test_util::{ReplayEvent, StaticReplayClient};
        use aws_smithy_types::body::SdkBody;

        let valid_token = EXPIRED_TOKEN.replace("2021-12-25T13:00:00Z", "2021-12-25T18:00:00Z");
        let http_client = StaticReplayClient::new(vec![ReplayEvent::new(
            http::Request::builder()
                .uri("https://portal.sso.us-west-2.amazonaws.com/federation/credentials")
                .body(SdkBody::empty())
                .unwrap(),
            http::Response::builder()
                .status(200)
                .body(SdkBody::from(
                    r#"{"roleCredentials":{"accessKeyId":"ABCD","secretAccessKey":"secret","sessionToken":"token","expiration":0}}"#,
                ))
                .unwrap(),
        )]);
        let provider = start_url_provider(&valid_token, http_client);

        let creds = provider.provide_credentials().await.expect("valid creds");
        assert_eq!(creds.expiry(), None);
    }

    #[test]
    fn sso_token_error_classification() {
        assert!(resolved_token_error_is_non_recoverable(
            &TokenError::provider_error(SsoTokenProviderError::FailedToLoadToken {
                source: "missing token file".into(),
            })
        ));
        for err in [
            TokenError::provider_error(SsoTokenProviderError::BadExpirationTimeFromSsoOidc),
            TokenError::provider_error("network error"),
        ] {
            assert!(!resolved_token_error_is_non_recoverable(&err));
        }
    }

    #[test]
    fn get_role_credentials_error_classification() {
        assert!(get_role_credentials_error_is_non_recoverable(
            &GetRoleCredentialsError::UnauthorizedException(
                UnauthorizedException::builder().build()
            )
        ));
        assert!(!get_role_credentials_error_is_non_recoverable(
            &GetRoleCredentialsError::generic(
                ErrorMetadata::builder()
                    .code("TooManyRequestsException")
                    .build()
            )
        ));
    }

    #[test]
    fn cached_sso_token_error_classification() {
        use std::io::{Error as IoError, ErrorKind};
        use std::path::PathBuf;

        // Missing or malformed cached tokens require re-authentication -> non-recoverable.
        for err in [
            CachedSsoTokenError::MissingField("accessToken"),
            CachedSsoTokenError::InvalidField {
                field: "expiresAt",
                source: "invalid".into(),
            },
            CachedSsoTokenError::JsonError("invalid json".into()),
            CachedSsoTokenError::FailedToFormatDateTime {
                source: "bad datetime".into(),
            },
            CachedSsoTokenError::IoError {
                what: "read",
                path: PathBuf::from("/tmp/token.json"),
                source: IoError::from(ErrorKind::NotFound),
            },
        ] {
            assert!(
                cached_sso_token_error_is_non_recoverable(&err),
                "expected non-recoverable: {err}"
            );
        }

        // Transient or environmental failures remain recoverable so static stability applies.
        for err in [
            CachedSsoTokenError::IoError {
                what: "read",
                path: PathBuf::from("/tmp/token.json"),
                source: IoError::from(ErrorKind::PermissionDenied),
            },
            CachedSsoTokenError::NoHomeDirectory,
            CachedSsoTokenError::Other("unexpected".into()),
        ] {
            assert!(
                !cached_sso_token_error_is_non_recoverable(&err),
                "expected recoverable: {err}"
            );
        }
    }
}
