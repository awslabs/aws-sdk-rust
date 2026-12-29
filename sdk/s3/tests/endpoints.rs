/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

#![cfg(feature = "test-util")]

use aws_credential_types::provider::SharedCredentialsProvider;
use aws_sdk_s3::config::Builder;
use aws_sdk_s3::config::{Credentials, Region};
use aws_sdk_s3::error::{DisplayErrorContext, SdkError};
use aws_sdk_s3::presigning::PresigningConfig;
use aws_sdk_s3::{Client, Config};
use aws_smithy_http_client::test_util::{capture_request, CaptureRequestReceiver};
use std::time::Duration;

fn test_client(
    update_builder: impl FnOnce(Builder) -> Builder,
) -> (CaptureRequestReceiver, Client) {
    let (http_client, captured_request) = capture_request(None);
    let config = Config::builder()
        .credentials_provider(SharedCredentialsProvider::new(Credentials::for_tests()))
        .region(Region::new("us-west-4"))
        .http_client(http_client)
        .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
        .with_test_defaults();
    let client = Client::from_conf(update_builder(config).build());
    (captured_request, client)
}

#[tokio::test]
async fn virtual_hosted_buckets() {
    let (captured_request, client) = test_client(|b| b);
    let _ = client.list_objects_v2().bucket("test-bucket").send().await;
    assert_eq!(
        captured_request.expect_request().uri().to_string(),
        "https://test-bucket.s3.us-west-4.amazonaws.com/?list-type=2"
    );
}

#[tokio::test]
async fn force_path_style() {
    let (captured_request, client) = test_client(|b| b.force_path_style(true));
    let _ = client.list_objects_v2().bucket("test-bucket").send().await;
    assert_eq!(
        captured_request.expect_request().uri().to_string(),
        "https://s3.us-west-4.amazonaws.com/test-bucket/?list-type=2"
    );
}

#[tokio::test]
async fn force_path_style_with_a_path_in_the_endpoint_url() {
    for endpoint_url in [
        "https://example.com/storage/v1/s3",
        "https://example.com/storage/v1/s3/",
    ] {
        let (captured_request, client) =
            test_client(|b| b.force_path_style(true).endpoint_url(endpoint_url));
        let _ = client
            .head_object()
            .bucket("test-bucket")
            .key("test-key")
            .send()
            .await;
        assert_eq!(
            captured_request.expect_request().uri().to_string(),
            "https://example.com/storage/v1/s3/test-bucket/test-key",
            "endpoint URL: {endpoint_url}"
        );
    }
}

#[tokio::test]
async fn virtual_hosted_bucket_with_a_path_in_the_endpoint_url() {
    for endpoint_url in [
        "https://example.com/storage/v1/s3",
        "https://example.com/storage/v1/s3/",
    ] {
        let (captured_request, client) = test_client(|b| b.endpoint_url(endpoint_url));
        let _ = client
            .head_object()
            .bucket("test-bucket")
            .key("test-key")
            .send()
            .await;
        assert_eq!(
            captured_request.expect_request().uri().to_string(),
            "https://test-bucket.example.com/storage/v1/s3/test-key",
            "endpoint URL: {endpoint_url}"
        );
    }
}

#[tokio::test]
async fn presigned_force_path_style_with_a_path_in_the_endpoint_url() {
    for endpoint_url in [
        "https://example.com/storage/v1/s3",
        "https://example.com/storage/v1/s3/",
    ] {
        let (_, client) = test_client(|b| b.force_path_style(true).endpoint_url(endpoint_url));
        let presigned = client
            .get_object()
            .bucket("test-bucket")
            .key("test-key")
            .presigned(PresigningConfig::expires_in(Duration::from_secs(30)).unwrap())
            .await
            .expect("valid request");
        assert!(
            presigned
                .uri()
                .starts_with("https://example.com/storage/v1/s3/test-bucket/test-key?"),
            "endpoint URL: {endpoint_url}, presigned URL: {}",
            presigned.uri()
        );
    }
}

#[tokio::test]
async fn ip_address_endpoint_url_with_a_path() {
    for endpoint_url in [
        "http://127.0.0.1:9000/minio",
        "http://127.0.0.1:9000/minio/",
    ] {
        let (captured_request, client) = test_client(|b| b.endpoint_url(endpoint_url));
        let _ = client
            .head_object()
            .bucket("test-bucket")
            .key("test-key")
            .send()
            .await;
        assert_eq!(
            captured_request.expect_request().uri().to_string(),
            "http://127.0.0.1:9000/minio/test-bucket/test-key",
            "endpoint URL: {endpoint_url}"
        );
    }
}

#[tokio::test]
async fn fips() {
    let (captured_request, client) = test_client(|b| b.use_fips(true));
    let _ = client.list_objects_v2().bucket("test-bucket").send().await;
    assert_eq!(
        captured_request.expect_request().uri().to_string(),
        "https://test-bucket.s3-fips.us-west-4.amazonaws.com/?list-type=2"
    );
}

#[tokio::test]
async fn dual_stack() {
    let (captured_request, client) = test_client(|b| b.use_dual_stack(true));
    let _ = client.list_objects_v2().bucket("test-bucket").send().await;
    assert_eq!(
        captured_request.expect_request().uri().to_string(),
        "https://test-bucket.s3.dualstack.us-west-4.amazonaws.com/?list-type=2"
    );
}

#[tokio::test]
async fn multi_region_access_points() {
    let (captured_request, client) = test_client(|b| b);
    let _ = client
        .get_object()
        .bucket("arn:aws:s3::123456789012:accesspoint/mfzwi23gnjvgw.mrap")
        .key("blah")
        .send()
        .await;
    let captured_request = captured_request.expect_request();
    assert_eq!(
        captured_request.uri().to_string(),
        "https://mfzwi23gnjvgw.mrap.accesspoint.s3-global.amazonaws.com/blah?x-id=GetObject"
    );
    let auth_header = captured_request.headers().get("AUTHORIZATION").unwrap();
    // Verifies that the sigv4a signing algorithm was used, that the signing scope doesn't include a region, and that the x-amz-region-set header was signed.
    let expected_start =
        "AWS4-ECDSA-P256-SHA256 Credential=ANOTREAL/20090213/s3/aws4_request, SignedHeaders=host;x-amz-checksum-mode;x-amz-content-sha256;x-amz-date;x-amz-region-set;x-amz-user-agent, Signature=";

    assert!(
        auth_header.starts_with(expected_start),
        "expected auth header to start with {} but it was {}",
        expected_start,
        auth_header
    );
}

#[tokio::test]
async fn s3_object_lambda() {
    let (captured_request, client) = test_client(|b| b);
    let _ = client
        .get_object()
        .bucket("arn:aws:s3-object-lambda:us-east-100:123412341234:accesspoint/myolap")
        .key("s3.txt")
        .send()
        .await
        .unwrap();
    let captured_request = captured_request.expect_request();
    assert_eq!(captured_request.uri().to_string(), "https://myolap-123412341234.s3-object-lambda.us-east-100.amazonaws.com/s3.txt?x-id=GetObject");
    let auth_header = captured_request.headers().get("AUTHORIZATION").unwrap();
    // verifies that both the signing scope (s3-object-lambda) has been set as well as the ARN region
    // us-east-100
    let expected_start =
        "AWS4-HMAC-SHA256 Credential=ANOTREAL/20090213/us-east-100/s3-object-lambda/aws4_request";

    assert!(
        auth_header.starts_with(expected_start),
        "expected auth header to start with {} but it was {}",
        expected_start,
        auth_header
    );
}

#[tokio::test]
async fn s3_object_lambda_no_cross_region() {
    let (_, client) = test_client(|b| b.use_arn_region(false));
    let err = client
        .get_object()
        .bucket("arn:aws:s3-object-lambda:us-east-1:123412341234:accesspoint/myolap")
        .key("s3.txt")
        .send()
        .await
        .expect_err("should fail—cross region invalid arn");
    assert!(
        format!("{:?}", err).contains(
            "Invalid configuration: region from ARN `us-east-1` \
    does not match client region `us-west-4` and UseArnRegion is `false`"
        ),
        "{}",
        err
    );
}

#[tokio::test]
async fn write_get_object_response() {
    let (req, client) = test_client(|b| b);
    let _write = dbg!(
        client
            .write_get_object_response()
            .request_route("req-route")
            .request_token("token")
            .status_code(200)
            .body(vec![1, 2, 3].into())
            .send()
            .await
    );

    let captured_request = req.expect_request();
    let uri_no_query = captured_request
        .uri()
        .splitn(2, '?')
        .into_iter()
        .next()
        .unwrap()
        .to_string();

    assert_eq!(
        uri_no_query,
        "https://req-route.s3-object-lambda.us-west-4.amazonaws.com/WriteGetObjectResponse"
    );
}

#[tokio::test]
async fn write_get_object_response_rejects_invalid_host_label() {
    let (req, client) = test_client(|b| b);
    let err = client
        .write_get_object_response()
        .request_route("attacker.example:1")
        .request_token("token")
        .send()
        .await
        .expect_err("`:` is not valid in a host label");
    let err = DisplayErrorContext(&err).to_string();
    assert!(
        err.contains("forms part of the endpoint host"),
        "unexpected error: {err}"
    );
    // The request must fail before it is signed or dispatched.
    req.expect_no_request();
}

const INVALID_REGION_ERROR: &str = "invalid value for field: `region` - must be a valid host label";

#[tokio::test]
async fn region_that_is_not_a_host_label_is_rejected_for_virtual_hosted_requests() {
    let (req, client) = test_client(|b| b.region(Region::new(" us-east-1")));
    let err = client
        .list_objects_v2()
        .bucket("test-bucket")
        .send()
        .await
        .expect_err("a space is not valid in a host label");
    assert!(
        matches!(err, SdkError::ConstructionFailure(_)),
        "unexpected error: {err:?}"
    );
    let err = DisplayErrorContext(&err).to_string();
    assert!(
        err.contains(INVALID_REGION_ERROR),
        "unexpected error: {err}"
    );
    req.expect_no_request();
}

#[tokio::test]
async fn region_that_is_not_a_host_label_is_rejected_for_path_style_requests() {
    let (req, client) = test_client(|b| b.region(Region::new("us-west-4/")).force_path_style(true));
    let err = client
        .list_objects_v2()
        .bucket("test-bucket")
        .send()
        .await
        .expect_err("`/` is not valid in a host label");
    let err = DisplayErrorContext(&err).to_string();
    assert!(
        err.contains(INVALID_REGION_ERROR),
        "unexpected error: {err}"
    );
    // The request must fail before it is signed or dispatched.
    req.expect_no_request();
}

#[tokio::test]
async fn region_that_is_not_a_host_label_is_rejected_for_s3_express_control_requests() {
    let (req, client) = test_client(|b| b.region(Region::new("us-west-4/")));
    let err = client
        .delete_bucket()
        .bucket("test-bucket--usw2-az1--x-s3")
        .send()
        .await
        .expect_err("`/` is not valid in a host label");
    let err = DisplayErrorContext(&err).to_string();
    assert!(
        err.contains(INVALID_REGION_ERROR),
        "unexpected error: {err}"
    );
    req.expect_no_request();
}

#[tokio::test]
async fn region_that_is_not_a_host_label_is_rejected_with_endpoint_url() {
    for region in ["", "us-west-4/", "us-west-4\n"] {
        let (req, client) = test_client(|b| {
            b.region(Region::new(region))
                .endpoint_url("http://localhost:9000")
                .force_path_style(true)
        });
        let err = client
            .list_objects_v2()
            .bucket("test-bucket")
            .send()
            .await
            .expect_err("not a valid host label");
        let err = DisplayErrorContext(&err).to_string();
        assert!(
            err.contains(INVALID_REGION_ERROR),
            "unexpected error for {region:?}: {err}"
        );
        req.expect_no_request();
    }
}

#[tokio::test]
async fn region_that_is_not_a_host_label_is_rejected_for_arn_buckets() {
    let (req, client) = test_client(|b| b.region(Region::new("")).use_arn_region(true));
    let err = client
        .list_objects_v2()
        .bucket("arn:aws:s3:us-west-2:123456789012:accesspoint/myendpoint")
        .send()
        .await
        .expect_err("an empty Region is not a valid host label");
    let err = DisplayErrorContext(&err).to_string();
    assert!(
        err.contains(INVALID_REGION_ERROR),
        "unexpected error: {err}"
    );
    req.expect_no_request();
}

#[tokio::test]
async fn region_that_is_not_a_host_label_is_rejected_for_presigned_requests() {
    let (_, client) = test_client(|b| b.region(Region::new("us-west-4/")).force_path_style(true));
    let err = client
        .get_object()
        .bucket("test-bucket")
        .key("test-key")
        .presigned(PresigningConfig::expires_in(Duration::from_secs(30)).unwrap())
        .await
        .expect_err("`/` is not valid in a host label");
    let err = DisplayErrorContext(&err).to_string();
    assert!(
        err.contains(INVALID_REGION_ERROR),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn valid_regions_resolve_regional_endpoints() {
    for region in [
        "us-east-1",
        "us-gov-west-1",
        "cn-north-1",
        "us-iso-east-1",
        "us-isob-east-1",
        "eu-isoe-west-1",
        "us-isof-south-1",
        "eusc-de-east-1",
    ] {
        let (req, client) = test_client(|b| b.region(Region::new(region)));
        let _ = client.list_objects_v2().bucket("test-bucket").send().await;
        let uri = req.expect_request().uri().to_string();
        assert!(
            uri.starts_with(&format!("https://test-bucket.s3.{region}.")),
            "unexpected virtual-hosted URI for {region}: {uri}"
        );

        let (req, client) = test_client(|b| b.region(Region::new(region)).force_path_style(true));
        let _ = client.list_objects_v2().bucket("test-bucket").send().await;
        let uri = req.expect_request().uri().to_string();
        assert!(
            uri.starts_with(&format!("https://s3.{region}.")),
            "unexpected path-style URI for {region}: {uri}"
        );
    }
}

#[tokio::test]
async fn valid_region_resolves_s3_express_control_endpoint_for_local_zone_bucket() {
    let (req, client) = test_client(|b| b.region(Region::new("us-west-2")));
    let _ = client
        .delete_bucket()
        .bucket("test-bucket--usw2-lax1-az1--x-s3")
        .send()
        .await;
    assert_eq!(
        req.expect_request().uri().to_string(),
        "https://s3express-control.us-west-2.amazonaws.com/test-bucket--usw2-lax1-az1--x-s3/"
    );
}

#[tokio::test]
async fn valid_region_with_endpoint_url_uses_endpoint_url() {
    let (req, client) = test_client(|b| {
        b.region(Region::new("us-east-1"))
            .endpoint_url("http://localhost:9000")
            .force_path_style(true)
    });
    let _ = client.list_objects_v2().bucket("test-bucket").send().await;
    assert_eq!(
        req.expect_request().uri().to_string(),
        "http://localhost:9000/test-bucket/?list-type=2"
    );
}
