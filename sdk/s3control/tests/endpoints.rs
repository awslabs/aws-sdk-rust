/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

#![cfg(feature = "test-util")]

use aws_credential_types::provider::SharedCredentialsProvider;
use aws_sdk_s3control::config::Builder;
use aws_sdk_s3control::config::{Credentials, Region};
use aws_sdk_s3control::error::{DisplayErrorContext, SdkError};
use aws_sdk_s3control::{Client, Config};
use aws_smithy_http_client::test_util::{capture_request, CaptureRequestReceiver};

fn test_client(
    update_builder: impl FnOnce(Builder) -> Builder,
) -> (CaptureRequestReceiver, Client) {
    let (http_client, captured_request) = capture_request(None);
    let config = Config::builder()
        .credentials_provider(SharedCredentialsProvider::new(Credentials::for_tests()))
        .region(Region::new("us-west-2"))
        .http_client(http_client)
        .with_test_defaults();
    let client = Client::from_conf(update_builder(config).build());
    (captured_request, client)
}

const INVALID_REGION_ERROR: &str = "invalid value for field: `region` - must be a valid host label";

#[tokio::test]
async fn region_that_is_not_a_host_label_is_rejected_for_s3_express_control_requests() {
    let (req, client) = test_client(|b| b.region(Region::new("us-west-2/")));
    let err = client
        .get_access_point_scope()
        .account_id("123456789012")
        .name("test-ap--usw2-az1--xa-s3")
        .send()
        .await
        .expect_err("`/` is not valid in a host label");
    assert!(
        matches!(err, SdkError::ConstructionFailure(_)),
        "unexpected error: {err:?}"
    );
    let err = DisplayErrorContext(&err).to_string();
    assert!(
        err.contains(INVALID_REGION_ERROR),
        "unexpected error: {err}"
    );
    // The request must fail before it is signed or dispatched.
    req.expect_no_request();
}

#[tokio::test]
async fn region_that_is_not_a_host_label_is_rejected_with_endpoint_url() {
    for region in ["", "us-west-2/", "us-west-2\n"] {
        let (req, client) = test_client(|b| {
            b.region(Region::new(region))
                .endpoint_url("http://localhost:9000")
        });
        let err = client
            .get_access_point()
            .account_id("123456789012")
            .name("test-ap")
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
        .get_bucket()
        .account_id("123456789012")
        .bucket("arn:aws:s3-outposts:us-west-2:123456789012:outpost:op-01234567890123456:bucket:test-bucket")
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
async fn valid_region_resolves_s3_express_control_endpoint() {
    let (req, client) = test_client(|b| b.region(Region::new("us-west-2")));
    let _ = client
        .get_access_point_scope()
        .account_id("123456789012")
        .name("test-ap--usw2-az1--xa-s3")
        .send()
        .await;
    assert_eq!(
        req.expect_request().uri().to_string(),
        "https://s3express-control.us-west-2.amazonaws.com/v20180820/accesspoint/test-ap--usw2-az1--xa-s3/scope"
    );
}

#[tokio::test]
async fn valid_region_with_endpoint_url_uses_endpoint_url() {
    let (req, client) = test_client(|b| {
        b.region(Region::new("us-west-2"))
            .endpoint_url("http://localhost:9000")
    });
    let _ = client
        .get_access_point()
        .account_id("123456789012")
        .name("test-ap")
        .send()
        .await;
    assert_eq!(
        req.expect_request().uri().to_string(),
        "http://123456789012.localhost:9000/v20180820/accesspoint/test-ap"
    );
}
