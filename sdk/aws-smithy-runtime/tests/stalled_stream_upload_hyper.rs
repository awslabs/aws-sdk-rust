/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Upload stalled stream protection with the hyper 1.x client over HTTP/1.1.
//!
//! These tests run in real time against a scripted local server, so each scenario is short and
//! uses a one-second grace period. `stalled_stream_upload.rs` covers the same behavior with a fake
//! connector and simulated time.

#![cfg(all(feature = "client", feature = "wire-mock"))]

#[macro_use]
// Not every shared helper is used here.
#[allow(dead_code)]
mod stalled_stream_common;

use aws_smithy_async::rt::sleep::TokioSleep;
use aws_smithy_async::time::SystemTimeSource;
use aws_smithy_http_client::test_util::wire::connection::{
    ConnectionTestHarness, Http1Response, Http1Script, ManualGate, SocketScript,
};
use aws_smithy_http_client::Builder;
use stalled_stream_common::*;
use std::net::{IpAddr, Ipv4Addr};

const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const GRACE_PERIOD: Duration = Duration::from_secs(1);
/// Longer than the one-second throughput window plus the grace period.
const LONGER_THAN_GRACE: Duration = Duration::from_secs(3);
/// Upper bound on any one scenario, so a regression fails instead of hanging.
const SCENARIO_TIMEOUT: Duration = Duration::from_secs(30);

const OK_RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";

/// An upload request. With a `content_length`, the request has a `content-length` header, which
/// `Http1Script` requires. Without one, hyper sets `content-length` itself for a body of known
/// size, and sends a body of unknown size with chunked encoding.
#[derive(Debug)]
struct Upload {
    body: SdkBody,
    content_length: Option<u64>,
}

fn operation(url: String) -> Operation<Upload, StatusCode, Infallible> {
    Operation::builder()
        .service_name("test")
        .operation_name("test")
        .http_client(Builder::new().build_http())
        .endpoint_url(&url)
        .no_auth()
        .no_retry()
        .timeout_config(TimeoutConfig::disabled())
        .serializer(|upload: Upload| {
            let mut request = HttpRequest::new(upload.body);
            request.set_method("POST").expect("valid method");
            if let Some(content_length) = upload.content_length {
                request
                    .headers_mut()
                    .insert("content-length", content_length.to_string());
            }
            Ok(request)
        })
        .deserializer::<_, Infallible>(|response| Ok(response.status()))
        .stalled_stream_protection(
            StalledStreamProtectionConfig::enabled()
                .grace_period(GRACE_PERIOD)
                .build(),
        )
        .interceptor(StalledStreamProtectionInterceptor::default())
        .sleep_impl(TokioSleep::new())
        .time_source(SystemTimeSource::new())
        .build()
}

async fn invoke(
    url: String,
    upload: Upload,
) -> Result<StatusCode, SdkError<Infallible, Response<SdkBody>>> {
    tokio::time::timeout(SCENARIO_TIMEOUT, operation(url).invoke(upload))
        .await
        .expect("the upload should finish or fail within the scenario timeout")
}

fn expect_timeout(result: Result<StatusCode, SdkError<Infallible, Response<SdkBody>>>) {
    let err = result.expect_err("should have timed out");
    assert_str_contains!(
        DisplayErrorContext(&err).to_string(),
        "minimum throughput was specified at 1 B/s, but throughput of 0 B/s was observed"
    );
}

/// Scenario: The request body waits on its producer for longer than the grace period while the
///           server keeps reading. hyper polls a waiting body again only when the body wakes.
/// Expected: MUST NOT timeout.
#[tokio::test]
async fn body_waiting_on_its_producer_does_not_time_out() {
    let _logs = show_test_logs();
    let harness = ConnectionTestHarness::builder()
        .endpoint(LOCALHOST, Http1Script::serve(Http1Response::ok()))
        .build()
        .await
        .expect("harness should start");

    let (body, body_sender) = channel_body();
    let _streamer = tokio::spawn(async move {
        body_sender.send(NEAT_DATA).await.unwrap();
        // The producer takes longer than the grace period to produce the rest of the body.
        tokio::time::sleep(LONGER_THAN_GRACE).await;
        body_sender.send(NEAT_DATA).await.unwrap();
    });
    let upload = Upload {
        body,
        content_length: Some(2 * NEAT_DATA.len() as u64),
    };

    let status = invoke(harness.endpoint_url(), upload)
        .await
        .expect("success");
    assert_eq!(200, status.as_u16());
    harness.shutdown().await.expect("clean harness shutdown");
}

/// Scenario: The body waits on its producer twice, each time for longer than the grace period,
///           and the stall check's log lines are counted. The check runs ten times a second for
///           as long as the body waits.
/// Expected: the check logs each excused wait once, not on every check.
#[tokio::test]
async fn body_waiting_on_its_producer_is_logged_once_per_wait() {
    let (_logs, logs_rx) = aws_smithy_runtime::test_util::capture_test_logs::capture_test_logs();
    let harness = ConnectionTestHarness::builder()
        .endpoint(LOCALHOST, Http1Script::serve(Http1Response::ok()))
        .build()
        .await
        .expect("harness should start");

    let (body, body_sender) = channel_body();
    let _streamer = tokio::spawn(async move {
        body_sender.send(NEAT_DATA).await.unwrap();
        tokio::time::sleep(LONGER_THAN_GRACE).await;
        body_sender.send(NEAT_DATA).await.unwrap();
        tokio::time::sleep(LONGER_THAN_GRACE).await;
        body_sender.send(NEAT_DATA).await.unwrap();
    });
    let upload = Upload {
        body,
        content_length: Some(3 * NEAT_DATA.len() as u64),
    };

    let status = invoke(harness.endpoint_url(), upload)
        .await
        .expect("success");
    assert_eq!(200, status.as_u16());
    let logged = logs_rx.contents().matches("the user has stalled").count();
    assert_eq!(2, logged, "should log each of the two excused waits once");
    harness.shutdown().await.expect("clean harness shutdown");
}

/// Scenario: The server reads the start of the body and then stops reading, so the socket fills
///           and hyper stops polling a body that has data ready.
/// Expected: MUST timeout.
#[tokio::test]
async fn server_that_stops_reading_times_out() {
    let _logs = show_test_logs();
    let never = ManualGate::new();
    let harness = ConnectionTestHarness::builder()
        .endpoint(
            LOCALHOST,
            SocketScript::new()
                .read_until(b"\r\n\r\n", 16 * 1024)
                .read_exact(1024)
                .wait(never.waiter()),
        )
        .build()
        .await
        .expect("harness should start");

    const CHUNK: usize = 16 * 1024;
    // Far more than the loopback socket buffers hold, so the body cannot finish.
    let content_length = Some(1024 * 1024 * 1024);
    let (body, body_sender) = channel_body();
    let _streamer = tokio::spawn(async move {
        let chunk = Bytes::from(vec![b'x'; CHUNK]);
        // Stops once the request, and with it the body's receiver, is dropped.
        while body_sender.send(chunk.clone()).await.is_ok() {}
    });
    let upload = Upload {
        body,
        content_length,
    };

    expect_timeout(invoke(harness.endpoint_url(), upload).await);
    harness.shutdown().await.expect("clean harness shutdown");
}

/// Scenario: The server reads the start of the body and then stops reading while the body waits
///           on its producer for longer than the grace period. The body then has data ready
///           faster than the socket can take it, so the socket fills and hyper stops polling a
///           body that has data ready.
/// Expected: MUST timeout, and MUST NOT time out during the wait.
#[tokio::test]
async fn server_that_stops_reading_while_the_body_waits_times_out() {
    let _logs = show_test_logs();
    let never = ManualGate::new();
    let harness = ConnectionTestHarness::builder()
        .endpoint(
            LOCALHOST,
            SocketScript::new()
                .read_until(b"\r\n\r\n", 16 * 1024)
                .read_exact(1024)
                .wait(never.waiter()),
        )
        .build()
        .await
        .expect("harness should start");

    const CHUNK: usize = 16 * 1024;
    // Far more than the loopback socket buffers hold, so the body cannot finish.
    let content_length = Some(1024 * 1024 * 1024);
    let (body, body_sender) = channel_body();
    let _streamer = tokio::spawn(async move {
        let chunk = Bytes::from(vec![b'x'; CHUNK]);
        body_sender.send(chunk.clone()).await.unwrap();
        // The server has stopped reading; the wait on the producer is excused.
        tokio::time::sleep(LONGER_THAN_GRACE).await;
        // Stops once the request, and with it the body's receiver, is dropped.
        while body_sender.send(chunk.clone()).await.is_ok() {}
    });
    let upload = Upload {
        body,
        content_length,
    };

    let started = tokio::time::Instant::now();
    expect_timeout(invoke(harness.endpoint_url(), upload).await);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= LONGER_THAN_GRACE,
        "should time out only after the body's wait, but timed out after {elapsed:?}"
    );
    harness.shutdown().await.expect("clean harness shutdown");
}

/// Scenario: The whole body is sent, and the server responds later than the grace period. The
///           body reports its end (`is_end_stream`) with its last chunk, which is how the check
///           learns the upload is complete when hyper stops polling at `content-length`.
/// Expected: MUST NOT timeout.
#[tokio::test]
async fn response_after_complete_body_does_not_time_out() {
    let _logs = show_test_logs();
    let harness = ConnectionTestHarness::builder()
        .endpoint(
            LOCALHOST,
            SocketScript::new()
                .read_http1_request()
                .delay(LONGER_THAN_GRACE)
                .write_all(OK_RESPONSE),
        )
        .build()
        .await
        .expect("harness should start");

    let upload = Upload {
        body: SdkBody::from(NEAT_DATA),
        content_length: Some(NEAT_DATA.len() as u64),
    };

    let status = invoke(harness.endpoint_url(), upload)
        .await
        .expect("success");
    assert_eq!(200, status.as_u16());
    harness.shutdown().await.expect("clean harness shutdown");
}

/// Scenario: A body of unknown length ends with a trailers frame, and the server responds later
///           than the grace period. hyper polls the trailers frame and then does not poll the body
///           again, so the trailers frame is how the check learns the upload is complete.
/// Expected: MUST NOT timeout.
#[tokio::test]
async fn body_ending_with_trailers_and_a_delayed_response_does_not_time_out() {
    let _logs = show_test_logs();
    let harness = ConnectionTestHarness::builder()
        .endpoint(
            LOCALHOST,
            SocketScript::new()
                // The request head.
                .read_until(b"\r\n\r\n", 16 * 1024)
                // The chunked body, through its last chunk. hyper writes no trailer section
                // because the request has no `trailer` header, but it still polls the trailers
                // frame.
                .read_until(b"\r\n\r\n", 16 * 1024)
                .delay(LONGER_THAN_GRACE)
                .write_all(OK_RESPONSE),
        )
        .build()
        .await
        .expect("harness should start");

    let mut trailers = http_1x::HeaderMap::new();
    trailers.insert("x-checksum", http_1x::HeaderValue::from_static("abc"));
    let frames: Vec<Result<http_body_1x::Frame<Bytes>, Infallible>> = vec![
        Ok(http_body_1x::Frame::data(NEAT_DATA)),
        Ok(http_body_1x::Frame::trailers(trailers)),
    ];
    let upload = Upload {
        body: SdkBody::from_body_1_x(http_body_util::StreamBody::new(futures_util::stream::iter(
            frames,
        ))),
        content_length: None,
    };

    let status = invoke(harness.endpoint_url(), upload)
        .await
        .expect("success");
    assert_eq!(200, status.as_u16());
    harness.shutdown().await.expect("clean harness shutdown");
}

/// Scenario: The request has no body, and the server responds later than the grace period. The
///           interceptor does not wrap an empty body, so this covers that path rather than the
///           throughput check.
/// Expected: MUST NOT timeout.
#[tokio::test]
async fn empty_body_with_delayed_response_does_not_time_out() {
    let _logs = show_test_logs();
    let harness = ConnectionTestHarness::builder()
        .endpoint(
            LOCALHOST,
            SocketScript::new()
                .read_http1_request()
                .delay(LONGER_THAN_GRACE)
                .write_all(OK_RESPONSE),
        )
        .build()
        .await
        .expect("harness should start");

    let upload = Upload {
        body: SdkBody::empty(),
        content_length: Some(0),
    };

    let status = invoke(harness.endpoint_url(), upload)
        .await
        .expect("success");
    assert_eq!(200, status.as_u16());
    harness.shutdown().await.expect("clean harness shutdown");
}

/// Scenario: The body arrives in small pieces with short gaps, above the minimum throughput.
/// Expected: MUST NOT timeout.
#[tokio::test]
async fn slow_body_above_minimum_throughput_does_not_time_out() {
    let _logs = show_test_logs();
    let harness = ConnectionTestHarness::builder()
        .endpoint(LOCALHOST, Http1Script::serve(Http1Response::ok()))
        .build()
        .await
        .expect("harness should start");

    const PIECES: u64 = 12;
    let (body, body_sender) = channel_body();
    let _streamer = tokio::spawn(async move {
        for _ in 0..PIECES {
            body_sender.send(NEAT_DATA).await.unwrap();
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    });
    let upload = Upload {
        body,
        content_length: Some(PIECES * NEAT_DATA.len() as u64),
    };

    let status = invoke(harness.endpoint_url(), upload)
        .await
        .expect("success");
    assert_eq!(200, status.as_u16());
    harness.shutdown().await.expect("clean harness shutdown");
}
