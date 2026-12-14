/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use crate::cache_file_permissions::cache_file_permissions;
use crate::login::token::{LoginToken, LoginTokenError};
use crate::login::PROVIDER_NAME;
use aws_credential_types::Credentials;
use aws_runtime::fs_util::home_dir;
use aws_runtime::fs_util::Os;
use aws_smithy_json::deserialize::token::skip_value;
use aws_smithy_json::deserialize::{json_token_iter, Token};
use aws_smithy_json::serialize::JsonObjectWriter;
use aws_smithy_types::date_time::Format;
use aws_smithy_types::DateTime;
use aws_types::os_shim_internal::Env;
use aws_types::os_shim_internal::Fs;
use aws_types::region::Region;
use sha2::Digest;
use sha2::Sha256;
use std::path::Path;
use std::path::PathBuf;
use zeroize::Zeroizing;

const LOGIN_CACHE_DIRECTORY_ENV_VAR: &str = "AWS_LOGIN_CACHE_DIRECTORY";

/// Get the cache directory for Login (Sign-In) tokens
fn get_cache_dir(env: &Env) -> Result<PathBuf, LoginTokenError> {
    match env.get(LOGIN_CACHE_DIRECTORY_ENV_VAR).ok() {
        Some(cache_dir) => Ok(PathBuf::from(cache_dir)),
        None => {
            let home = home_dir(env, Os::real()).ok_or(LoginTokenError::NoHomeDirectory)?;
            Ok(PathBuf::from(home).join(".aws/login/cache"))
        }
    }
}

/// Determine the cached token path for a login session identifier.
///
/// The `cache_dir` is the directory used for caching AWS Sign-In tokens
fn cached_token_path(cache_dir: &Path, login_session: &str) -> PathBuf {
    let login_sesion_sha256 = hex::encode(Sha256::digest(login_session.trim().as_bytes()));
    let mut out = cache_dir.join(login_sesion_sha256);
    out.set_extension("json");
    out
}

/// Load the token for `identifier` from `~/.aws/login/cache/<hashofidentifier>.json`
///
/// The `identifier` is the `login_session` ARN to load the token for
pub(super) async fn load_cached_token(
    env: &Env,
    fs: &Fs,
    identifier: &str,
) -> Result<LoginToken, LoginTokenError> {
    let cache_dir = get_cache_dir(env)?;
    let path = cached_token_path(&cache_dir, identifier);
    let data =
        Zeroizing::new(
            fs.read_to_end(&path)
                .await
                .map_err(|source| LoginTokenError::IoError {
                    what: "read",
                    path,
                    source,
                })?,
        );
    parse_cached_token(&data)
}

/// Save the token for `identifier` to `~/.aws/login/cache/<hashofidentifier>.json`
///
/// The `identifier` is the `login_session` ARN to save the token for
pub(super) async fn save_cached_token(
    env: &Env,
    fs: &Fs,
    identifier: &str,
    token: &LoginToken,
) -> Result<(), LoginTokenError> {
    let cache_dir = get_cache_dir(env)?;
    let path = cached_token_path(&cache_dir, identifier);

    let expiration = DateTime::from(token.expires_at())
        .fmt(Format::DateTime)
        .map_err(|e| LoginTokenError::FailedToFormatDateTime { source: e.into() })?;

    let mut out = Zeroizing::new(String::new());
    let mut writer = JsonObjectWriter::new(&mut out);

    // Write accessToken object
    let mut access_token = writer.key("accessToken").start_object();
    access_token
        .key("accessKeyId")
        .string(token.access_token.access_key_id());
    access_token
        .key("secretAccessKey")
        .string(token.access_token.secret_access_key());
    access_token
        .key("sessionToken")
        .string(token.access_token.session_token().expect("session token"));
    access_token.key("accountId").string(
        token
            .access_token
            .account_id()
            .expect("account id")
            .as_str(),
    );
    access_token.key("expiresAt").string(&expiration);
    access_token.finish();

    if let Some(token_type) = &token.token_type {
        writer.key("tokenType").string(token_type.as_str());
    }

    writer
        .key("refreshToken")
        .string(token.refresh_token.as_str());
    if let Some(identity_token) = &token.identity_token {
        writer.key("idToken").string(identity_token);
    }
    writer.key("clientId").string(&token.client_id);
    writer.key("dpopKey").string(token.dpop_key.as_str());
    if let Some(region) = &token.sign_in_region {
        writer.key("signInRegion").string(region.as_ref());
    }
    writer.finish();

    fs.write_with_permissions(&path, out.as_bytes(), cache_file_permissions(env))
        .await
        .map_err(|source| LoginTokenError::IoError {
            what: "write",
            path,
            source,
        })?;
    Ok(())
}

/// Parse SSO token JSON from input
fn parse_cached_token(cached_token_file_contents: &[u8]) -> Result<LoginToken, LoginTokenError> {
    use LoginTokenError as Error;

    /*
        {
          "accessToken": {
            "accessKeyId": "AKIAIOSFODNN7EXAMPLE",
            "secretAccessKey": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "sessionToken": "AQoEXAMPLEH4aoAH0gNCAPyJxz4BlCFFxWNE1OPTgk5TthT+FvwqnKwRcOIfrRh3c/LTo6UDdyJwOOvEVPvLXCrrrUtdnniCEXAMPLE/IvU1dYUg2RVAJBanLiHb4IgRmpRV3zrkuWJOgQs8IZZaIv2BXIa2R4OlgkBN9bkUDNCJiBeb/AXlzBBko7b15fjrBs2+cTQtpZ3CYWFXG8C5zqx37wnOE49mRl/+OtkIKGO7fAE"
            "accountId": "012345678901",
            "expiresAt": "2025-09-14T04:05:45Z",
          },
          "tokenType": "aws_sigv4",
          "refreshToken": "<opaque string>",
          "idToken": "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiYWRtaW4iOnRydWV9.EkN-DOsnsuRjRO6BxXemmJDm3HbxrbRzXglbN2S4sOkopdU4IsDxTI8jO19W_A4K8ZPJijNLis4EZsHeY559a4DFOd50_OqgHs3UjpbCqhpuU5K_TGOj3pY-TJXSw",
          "clientId": "arn:aws:signin:::devtools/same-device",
          "dpopKey": "-----BEGIN EC PRIVATE KEY-----\nMHcCAQEEIFDZHUzOG1Pzq+6F0mjMlOSp1syN9LRPBuHMoCFXTcXhoAoGCCqGSM49\nAwEHoUQDQgAE9qhj+KtcdHj1kVgwxWWWw++tqoh7H7UHs7oXh8jBbgF47rrYGC+t\ndjiIaHK3dBvvdE7MGj5HsepzLm3Kj91bqA==\n-----END EC PRIVATE KEY-----\n",
          "signInRegion": "us-west-2"
        }
    */

    let mut access_key_id = None;
    let mut secret_access_key = None;
    let mut session_token = None;
    let mut account_id = None;
    let mut expires_at = None;
    let mut token_type = None;
    let mut refresh_token = None;
    let mut identity_token = None;
    let mut client_id = None;
    let mut dpop_key = None;
    let mut sign_in_region = None;

    let mut tokens = json_token_iter(cached_token_file_contents).peekable();
    if !matches!(tokens.next().transpose()?, Some(Token::StartObject { .. })) {
        return Err(Error::JsonError(
            "expected a JSON document starting with `{`".into(),
        ));
    }

    loop {
        match tokens.next().transpose()? {
            Some(Token::EndObject { .. }) => break,
            Some(Token::ObjectKey { key, .. }) => {
                let key = key.to_unescaped()?;

                if let Some(Ok(token)) = tokens.peek() {
                    if key.eq_ignore_ascii_case("accessToken") {
                        if let Token::StartObject { offset } = token {
                            let start = offset.0;
                            tokens.next(); // consume StartObject

                            loop {
                                match tokens.next().transpose()? {
                                    Some(Token::EndObject { offset }) => {
                                        let end = offset.0 + 1;
                                        let access_token_json = std::str::from_utf8(
                                            &cached_token_file_contents[start..end],
                                        )
                                        .map_err(|e| Error::JsonError(e.into()))?;

                                        let creds =
                                            crate::json_credentials::parse_json_credentials(
                                                access_token_json,
                                            )
                                            .map_err(|e| Error::JsonError(Box::new(e)))?;

                                        match creds {
                                            crate::json_credentials::JsonCredentials::RefreshableCredentials(c) => {
                                                access_key_id = Some(c.access_key_id.into_owned());
                                                secret_access_key = Some(c.secret_access_key.into_owned());
                                                session_token = Some(c.session_token.into_owned());
                                                account_id = c.account_id.map(|a| a.into_owned());
                                                expires_at = Some(c.expiration);
                                            }
                                            crate::json_credentials::JsonCredentials::Error { code, message } => {
                                                return Err(Error::JsonError(format!("error parsing `accessToken`: {code} - {message}").into()))
                                            }
                                        }
                                        break;
                                    }
                                    Some(Token::StartObject { .. }) => {
                                        return Err(Error::JsonError(
                                            "unexpected nested object in `accessToken`".into(),
                                        ));
                                    }
                                    None => {
                                        return Err(Error::JsonError(
                                            "unexpected end of JSON parsing `accessToken`".into(),
                                        ))
                                    }
                                    _ => {}
                                }
                            }
                            continue;
                        }
                    }

                    match (key.as_ref(), token) {
                        (k, Token::ValueString { value, .. })
                            if k.eq_ignore_ascii_case("tokenType") =>
                        {
                            token_type = Some(value.to_unescaped()?.into_owned());
                        }
                        (k, Token::ValueString { value, .. })
                            if k.eq_ignore_ascii_case("refreshToken") =>
                        {
                            refresh_token =
                                Some(Zeroizing::new(value.to_unescaped()?.into_owned()));
                        }
                        (k, Token::ValueString { value, .. })
                            if k.eq_ignore_ascii_case("idToken") =>
                        {
                            identity_token = Some(value.to_unescaped()?.into_owned());
                        }
                        (k, Token::ValueString { value, .. })
                            if k.eq_ignore_ascii_case("clientId") =>
                        {
                            client_id = Some(value.to_unescaped()?.into_owned());
                        }
                        (k, Token::ValueString { value, .. })
                            if k.eq_ignore_ascii_case("dpopKey") =>
                        {
                            dpop_key =
                                Some(Zeroizing::new(value.to_unescaped()?.replace("\\n", "\n")));
                        }
                        (k, Token::ValueString { value, .. })
                            if k.eq_ignore_ascii_case("signInRegion") =>
                        {
                            let value = value.to_unescaped()?;
                            let trimmed = value.trim();
                            sign_in_region = if is_valid_region(trimmed) {
                                Some(Region::new(trimmed.to_owned()))
                            } else {
                                if !trimmed.is_empty() {
                                    tracing::warn!(
                                        sign_in_region = ?trimmed,
                                        "ignoring `signInRegion` in the cached Login token because it is not a valid region"
                                    );
                                }
                                None
                            };
                        }
                        _ => {}
                    }
                }
                skip_value(&mut tokens)?;
            }
            other => {
                return Err(Error::JsonError(
                    format!("expected object key, found: {other:?}").into(),
                ));
            }
        }
    }

    let access_key_id = access_key_id.ok_or(Error::MissingField("accessKeyId"))?;
    let secret_access_key = secret_access_key.ok_or(Error::MissingField("secretAccessKey"))?;
    let session_token = session_token.ok_or(Error::MissingField("sessionToken"))?;
    let account_id = account_id.ok_or(Error::MissingField("accountId"))?;
    let client_id = client_id.ok_or(Error::MissingField("clientId"))?;
    let dpop_key = dpop_key.ok_or(Error::MissingField("dpopKey"))?;
    let refresh_token = refresh_token.ok_or(Error::MissingField("refreshToken"))?;
    let expires_at = expires_at.ok_or(Error::MissingField("expiresAt"))?;

    let credentials = Credentials::builder()
        .access_key_id(access_key_id)
        .secret_access_key(secret_access_key)
        .session_token(session_token)
        .account_id(account_id)
        .provider_name(PROVIDER_NAME)
        .expiry(expires_at)
        .build();

    Ok(LoginToken {
        access_token: credentials,
        token_type,
        identity_token,
        refresh_token,
        client_id,
        dpop_key,
        sign_in_region,
    })
}

/// Whether `region` can be sent as the Sign-In `Region` endpoint parameter. The generated
/// endpoint parameter validation rejects a region that is not a valid host label (dots
/// allowed), even when an endpoint override picks the host.
fn is_valid_region(region: &str) -> bool {
    region.split('.').all(|label| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const TEST_CACHE_DIR: &str = "/home/someuser/.aws/login/cache";

    #[cfg_attr(windows, ignore)]
    #[test]
    fn determine_correct_cache_filenames() {
        let cache_dir = PathBuf::from(TEST_CACHE_DIR);
        assert_eq!(
            "/home/someuser/.aws/login/cache/36db1d138ff460920374e4c3d8e01f53f9f73537e89c88d639f68393df0e2726.json",
            cached_token_path(&cache_dir, "arn:aws:iam::0123456789012:user/Admin").as_os_str()
        );
        assert_eq!(
            "/home/someuser/.aws/login/cache/36db1d138ff460920374e4c3d8e01f53f9f73537e89c88d639f68393df0e2726.json",
            cached_token_path(&cache_dir, "  arn:aws:iam::0123456789012:user/Admin  ").as_os_str()
        );
        assert_eq!(
            "/home/someuser/.aws/login/cache/d19c78f768c6a12874de5f41d7f22cbb834ba205704102da0db20d8496efecb5.json",
            cached_token_path(&cache_dir, "arn:aws:iam::000000000000:user/PowerUser").as_os_str()
        );
    }

    #[test]
    fn parse_valid_token() {
        let file_contents = r#"{
            "accessToken": {
                "accessKeyId": "AKIAIOSFODNN7EXAMPLE",
                "secretAccessKey": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                "sessionToken": "session-token",
                "accountId": "012345678901",
                "expiresAt": "2021-12-25T21:30:00Z"
            },
            "tokenType": "aws_sigv4",
            "refreshToken": "refresh-token-value",
            "idToken": "identity-token-value",
            "clientId": "arn:aws:signin:::devtools/same-device",
            "dpopKey": "-----BEGIN EC PRIVATE KEY-----\ntest\n-----END EC PRIVATE KEY-----\n"
        }"#;
        let token = parse_cached_token(file_contents.as_bytes()).expect("success");
        assert_eq!("AKIAIOSFODNN7EXAMPLE", token.access_token.access_key_id());
        assert_eq!(
            "012345678901",
            token.access_token.account_id().unwrap().as_str()
        );
        assert_eq!(
            std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1640467800),
            token.access_token.expiry().unwrap()
        );
        assert_eq!("refresh-token-value", token.refresh_token.as_str());
        assert_eq!(
            Some("identity-token-value"),
            token.identity_token.as_deref()
        );

        assert_eq!(
            "arn:aws:signin:::devtools/same-device",
            token.client_id.as_str()
        );
        assert_eq!(
            "-----BEGIN EC PRIVATE KEY-----\ntest\n-----END EC PRIVATE KEY-----\n",
            token.dpop_key.as_str()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn save_creates_files_with_the_configured_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let token = parse_cached_token(token_with("").as_bytes()).expect("success");
        let cache_dir = tempfile::tempdir().expect("create temp dir");
        let cache_dir_str = cache_dir.path().to_str().expect("utf-8 path");
        let mode = |path: &Path| {
            std::fs::metadata(path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777
        };
        // `std::fs::write` creates a file with the default mode for this process's umask
        let reference = cache_dir.path().join("reference");
        std::fs::write(&reference, b"x").expect("create reference file");

        for (session, setting, expected) in [
            ("default", None, 0o600),
            ("unrestricted", Some("unrestricted"), mode(&reference)),
        ] {
            let mut vars = vec![(LOGIN_CACHE_DIRECTORY_ENV_VAR, cache_dir_str)];
            vars.extend(setting.map(|value| ("AWS_RESTRICT_FILE_PERMISSIONS", value)));
            save_cached_token(&Env::from_slice(&vars), &Fs::real(), session, &token)
                .await
                .expect("saved");
            let path = cached_token_path(cache_dir.path(), session);
            assert_eq!(expected, mode(&path), "{session}: mode {:o}", mode(&path));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn save_keeps_the_mode_of_an_existing_file() {
        use std::os::unix::fs::PermissionsExt;

        let token = parse_cached_token(token_with("").as_bytes()).expect("success");
        let cache_dir = tempfile::tempdir().expect("create temp dir");
        let path = cached_token_path(cache_dir.path(), "existing");
        std::fs::write(&path, b"{}").expect("create existing cache file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640))
            .expect("set permissions");

        let cache_dir_str = cache_dir.path().to_str().expect("utf-8 path");
        let env = Env::from_slice(&[(LOGIN_CACHE_DIRECTORY_ENV_VAR, cache_dir_str)]);
        save_cached_token(&env, &Fs::real(), "existing", &token)
            .await
            .expect("saved");

        let saved = std::fs::read(&path).expect("read cache file");
        assert_eq!(
            token.refresh_token.as_str(),
            parse_cached_token(&saved)
                .expect("valid token")
                .refresh_token
                .as_str()
        );
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(0o640, mode, "an existing cache file keeps its mode");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn save_does_not_create_a_missing_cache_directory() {
        let token = parse_cached_token(token_with("").as_bytes()).expect("success");
        let parent = tempfile::tempdir().expect("create temp dir");
        // Only the last directory is missing
        let cache_dir = parent.path().join("cache");
        let cache_dir_str = cache_dir.to_str().expect("utf-8 path");

        let env = Env::from_slice(&[(LOGIN_CACHE_DIRECTORY_ENV_VAR, cache_dir_str)]);
        let err = save_cached_token(&env, &Fs::real(), "missing", &token)
            .await
            .expect_err("the cache directory doesn't exist");

        assert!(
            matches!(&err, LoginTokenError::IoError { what: "write", source, .. }
                if source.kind() == std::io::ErrorKind::NotFound),
            "incorrect error: {err:?}"
        );
        // Saving doesn't create directories. If that changes, a new directory needs mode `0o700`
        let entries: Vec<_> = std::fs::read_dir(parent.path())
            .expect("read parent dir")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert!(entries.is_empty(), "created {entries:?}");
    }

    /// Build a valid token file with `extra` inserted as additional top-level members
    fn token_with(extra: &str) -> String {
        format!(
            r#"{{
            "accessToken": {{
                "accessKeyId": "AKIAIOSFODNN7EXAMPLE",
                "secretAccessKey": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                "sessionToken": "session-token",
                "accountId": "012345678901",
                "expiresAt": "2021-12-25T21:30:00Z"
            }},
            "tokenType": "aws_sigv4",
            "refreshToken": "refresh-token-value",
            "clientId": "arn:aws:signin:::devtools/same-device",
            {extra}
            "dpopKey": "-----BEGIN EC PRIVATE KEY-----\ntest\n-----END EC PRIVATE KEY-----\n"
        }}"#
        )
    }

    #[test]
    fn parse_sign_in_region() {
        let region = |extra: &str| {
            parse_cached_token(token_with(extra).as_bytes())
                .expect("success")
                .sign_in_region
        };
        assert_eq!(
            Some(Region::from_static("eu-west-1")),
            region(r#""signInRegion": "eu-west-1","#)
        );
        assert_eq!(
            Some(Region::from_static("eu-west-1")),
            region(r#""signInRegion": " eu-west-1 ","#)
        );
        assert_eq!(None, region(""));
        assert_eq!(None, region(r#""signInRegion": "","#));
        assert_eq!(None, region(r#""signInRegion": "   ","#));
        assert_eq!(None, region(r#""signInRegion": null,"#));
        assert_eq!(None, region(r#""signInRegion": 5,"#));
        // Not a valid host label, so it can't be sent as the `Region` endpoint parameter
        assert_eq!(None, region(r#""signInRegion": "bad region!","#));
        assert_eq!(None, region(r#""signInRegion": "-eu-west-1","#));
        assert_eq!(None, region(r#""signInRegion": "eu-west-1.","#));
    }

    #[tokio::test]
    async fn save_round_trips_sign_in_region() {
        use std::collections::HashMap;
        let env = Env::from_slice(&[("HOME", "/home/user")]);
        let session = "arn:aws:iam::0123456789012:user/Admin";
        let path = "/home/user/.aws/login/cache/36db1d138ff460920374e4c3d8e01f53f9f73537e89c88d639f68393df0e2726.json";

        for (extra, expected) in [
            (r#""signInRegion": "eu-west-1","#, Some("eu-west-1")),
            ("", None),
        ] {
            let fs = Fs::from_map(HashMap::<String, Vec<u8>>::new());
            let token = parse_cached_token(token_with(extra).as_bytes()).expect("success");
            save_cached_token(&env, &fs, session, &token)
                .await
                .expect("saved");

            let saved = fs.read_to_end(path).await.expect("cache file exists");
            let json: serde_json::Value = serde_json::from_slice(&saved).expect("valid json");
            assert_eq!(
                expected,
                json.as_object()
                    .unwrap()
                    .get("signInRegion")
                    .map(|v| v.as_str().expect("string"))
            );

            let reparsed = parse_cached_token(&saved).expect("success");
            assert_eq!(expected.map(Region::from_static), reparsed.sign_in_region);
        }
    }

    #[test]
    fn parse_missing_fields() {
        // Missing accessToken
        let token = br#"{
            "tokenType": "aws_sigv4",
            "clientId": "client",
            "dpopKey": "key"
        }"#;
        let err = parse_cached_token(token).expect_err("missing accessToken");
        assert!(
            matches!(err, LoginTokenError::MissingField("accessKeyId")),
            "incorrect error: {:?}",
            err
        );

        // Missing clientId
        let token = br#"{
            "accessToken": {
                "accessKeyId": "AKID",
                "secretAccessKey": "SECRET",
                "sessionToken": "TOKEN",
                "accountId": "123456789012",
                "expiresAt": "2021-12-25T21:30:00Z"
            },
            "tokenType": "aws_sigv4",
            "dpopKey": "key"
        }"#;
        let err = parse_cached_token(token).expect_err("missing clientId");
        assert!(
            matches!(err, LoginTokenError::MissingField("clientId")),
            "incorrect error: {:?}",
            err
        );

        // Missing dpopKey
        let token = br#"{
            "accessToken": {
                "accessKeyId": "AKID",
                "secretAccessKey": "SECRET",
                "sessionToken": "TOKEN",
                "accountId": "123456789012",
                "expiresAt": "2021-12-25T21:30:00Z"
            },
            "tokenType": "aws_sigv4",
            "clientId": "client"
        }"#;
        let err = parse_cached_token(token).expect_err("missing dpopKey");
        assert!(
            matches!(err, LoginTokenError::MissingField("dpopKey")),
            "incorrect error: {:?}",
            err
        );
    }

    // A malformed cache file is a JSON error. That covers invalid JSON, a document that is not an
    // object, and an `expiresAt` that is not a timestamp.
    #[test]
    fn parse_malformed_token() {
        let invalid_expiry = br#"{
            "accessToken": {
                "accessKeyId": "AKID",
                "secretAccessKey": "SECRET",
                "sessionToken": "TOKEN",
                "accountId": "123456789012",
                "expiresAt": "not a timestamp"
            },
            "tokenType": "aws_sigv4",
            "clientId": "client",
            "dpopKey": "key"
        }"#;
        for token in [&b"{not json"[..], &b"[]"[..], &invalid_expiry[..]] {
            let err = parse_cached_token(token).expect_err("malformed token");
            assert!(
                matches!(err, LoginTokenError::JsonError(_)),
                "incorrect error: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn load_token_from_cache() {
        use std::collections::HashMap;
        let token_json = r#"{
            "accessToken": {
                "accessKeyId": "AKIAIOSFODNN7EXAMPLE",
                "secretAccessKey": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                "sessionToken": "session-token",
                "accountId": "012345678901",
                "expiresAt": "2021-12-25T21:30:00Z"
            },
            "tokenType": "aws_sigv4",
            "refreshToken": "refresh-token-value",
            "idToken": "identity-token-value",
            "clientId": "arn:aws:signin:::devtools/same-device",
            "dpopKey": "-----BEGIN EC PRIVATE KEY-----\ntest\n-----END EC PRIVATE KEY-----\n"
        }"#;

        let env = Env::from_slice(&[("HOME", "/home/user")]);
        let fs = Fs::from_map(HashMap::from([(
            "/home/user/.aws/login/cache/36db1d138ff460920374e4c3d8e01f53f9f73537e89c88d639f68393df0e2726.json".to_string(),
            token_json.as_bytes().to_vec(),
        )]));

        let token = load_cached_token(&env, &fs, "arn:aws:iam::0123456789012:user/Admin")
            .await
            .expect("success");

        assert_eq!("AKIAIOSFODNN7EXAMPLE", token.access_token.access_key_id());
        assert_eq!(
            "012345678901",
            token.access_token.account_id().unwrap().as_str()
        );
        assert_eq!(
            "arn:aws:signin:::devtools/same-device",
            token.client_id.as_str()
        );
    }

    #[tokio::test]
    async fn error_on_missing_file() {
        let err = load_cached_token(
            &Env::from_slice(&[("HOME", "/home")]),
            &Fs::from_slice(&[]),
            "arn:aws:iam::123456789012:user/test",
        )
        .await
        .expect_err("should fail, file is missing");
        assert!(
            matches!(err, LoginTokenError::IoError { .. }),
            "should be io error, got {:?}",
            err
        );
    }
}
