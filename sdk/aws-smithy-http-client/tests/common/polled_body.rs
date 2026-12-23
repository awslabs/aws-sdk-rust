/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! A request body that records how the client polls it, for the `request_body_polling`
//! contracts in the HTTP/1.1 and HTTP/2 behavior tests.

use aws_smithy_runtime_api::client::orchestrator::HttpRequest;
use aws_smithy_types::body::SdkBody;
use bytes::Bytes;
use http_body_1x::{Body, Frame, SizeHint};
use std::collections::VecDeque;
use std::convert::Infallible;
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::oneshot;

/// How often the contracts poll a response future. The upload stall check polls it every
/// 100 ms; polling faster gives a client more chances to poll the body from the response future.
pub(crate) const RESPONSE_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// How long a contract observes a body that should not be polled.
pub(crate) const OBSERVE: Duration = Duration::from_millis(300);

/// What a [`PolledBody`] has seen of the client's polls.
#[derive(Clone, Debug, Default)]
pub(crate) struct BodyPolls(Arc<PollState>);

#[derive(Debug, Default)]
struct PollState {
    polls: AtomicUsize,
    bytes: AtomicU64,
    last_poll_pending: AtomicBool,
}

impl BodyPolls {
    /// Number of times the client has polled the body.
    pub(crate) fn count(&self) -> usize {
        self.0.polls.load(Ordering::SeqCst)
    }

    /// Bytes the body has handed to the client.
    pub(crate) fn bytes(&self) -> u64 {
        self.0.bytes.load(Ordering::SeqCst)
    }

    /// The body's most recent poll returned `Poll::Pending`.
    pub(crate) fn last_poll_pending(&self) -> bool {
        self.0.last_poll_pending.load(Ordering::SeqCst)
    }
}

/// A request body of fixed length that records each poll.
///
/// It yields its chunks in order. A held body returns `Poll::Pending` before its last chunk
/// until the test releases it, and only the release wakes it. A yielding body returns
/// `Poll::Pending` before each chunk and wakes itself at once.
pub(crate) struct PolledBody {
    chunks: VecDeque<Bytes>,
    remaining: u64,
    hold: Option<oneshot::Receiver<()>>,
    yielding: bool,
    yielded: bool,
    polls: BodyPolls,
}

impl PolledBody {
    /// A body that yields `first`, then waits for the returned sender before yielding `rest`.
    pub(crate) fn held(
        first: &'static [u8],
        rest: &'static [u8],
    ) -> (SdkBody, BodyPolls, oneshot::Sender<()>) {
        let (release, hold) = oneshot::channel();
        let (body, polls) = Self::build(
            [Bytes::from_static(first), Bytes::from_static(rest)].into(),
            Some(hold),
            false,
        );
        (body, polls, release)
    }

    /// A body that yields `count` copies of `chunk`, each ready as soon as it is polled.
    pub(crate) fn ready(chunk: Bytes, count: usize) -> (SdkBody, BodyPolls) {
        Self::build(std::iter::repeat_n(chunk, count).collect(), None, false)
    }

    /// A body that yields `count` copies of `chunk`, returning `Poll::Pending` before each one and
    /// waking itself at once, like a body whose producer is briefly busy.
    pub(crate) fn yielding(chunk: Bytes, count: usize) -> (SdkBody, BodyPolls) {
        Self::build(std::iter::repeat_n(chunk, count).collect(), None, true)
    }

    fn build(
        chunks: VecDeque<Bytes>,
        hold: Option<oneshot::Receiver<()>>,
        yielding: bool,
    ) -> (SdkBody, BodyPolls) {
        let polls = BodyPolls::default();
        let remaining = chunks.iter().map(|chunk| chunk.len() as u64).sum();
        let body = PolledBody {
            chunks,
            remaining,
            hold,
            yielding,
            yielded: false,
            polls: polls.clone(),
        };
        (SdkBody::from_body_1_x(body), polls)
    }
}

impl Body for PolledBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let polls = self.polls.clone();
        polls.0.polls.fetch_add(1, Ordering::SeqCst);
        if self.chunks.len() == 1 {
            if let Some(hold) = self.hold.as_mut() {
                if Pin::new(hold).poll(cx).is_pending() {
                    polls.0.last_poll_pending.store(true, Ordering::SeqCst);
                    return Poll::Pending;
                }
                self.hold = None;
            }
        }
        if self.yielding && !self.yielded && !self.chunks.is_empty() {
            self.yielded = true;
            polls.0.last_poll_pending.store(true, Ordering::SeqCst);
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        self.yielded = false;
        polls.0.last_poll_pending.store(false, Ordering::SeqCst);
        match self.chunks.pop_front() {
            Some(chunk) => {
                self.remaining -= chunk.len() as u64;
                polls
                    .0
                    .bytes
                    .fetch_add(chunk.len() as u64, Ordering::SeqCst);
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
            None => Poll::Ready(None),
        }
    }

    fn is_end_stream(&self) -> bool {
        self.chunks.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

/// A POST request to `url` with `body`, whose exact length is sent as `content-length`.
pub(crate) fn upload_request(url: &str, body: SdkBody) -> HttpRequest {
    let content_length = body
        .content_length()
        .expect("the test body has an exact length");
    let mut request = HttpRequest::new(body);
    request.set_method("POST").expect("valid HTTP method");
    request.set_uri(url).expect("valid HTTP URI");
    request
        .headers_mut()
        .insert("content-length", content_length.to_string());
    request
}

/// Polls `future` once without blocking.
pub(crate) async fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    let mut future = Some(future);
    poll_fn(|cx| Poll::Ready(future.take().expect("polled once").poll(cx))).await
}

/// Polls `response` every [`RESPONSE_POLL_INTERVAL`] until `done` holds, failing if the
/// response completes first or `done` does not hold within `timeout`.
pub(crate) async fn poll_response_until<F: Future>(
    mut response: Pin<&mut F>,
    timeout: Duration,
    what: &str,
    done: impl Fn() -> bool,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    while !done() {
        assert!(
            poll_once(response.as_mut()).await.is_pending(),
            "the response completed before {what}"
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting until {what}"
        );
        tokio::time::sleep(RESPONSE_POLL_INTERVAL).await;
    }
}

/// Polls `response` every [`RESPONSE_POLL_INTERVAL`] for [`OBSERVE`], as the upload stall check
/// polls the response future while it measures throughput, and asserts it stays pending.
pub(crate) async fn poll_response_while_observing<F: Future>(mut response: Pin<&mut F>) {
    let deadline = tokio::time::Instant::now() + OBSERVE;
    while tokio::time::Instant::now() < deadline {
        assert!(
            poll_once(response.as_mut()).await.is_pending(),
            "the response completed while the request body was incomplete"
        );
        tokio::time::sleep(RESPONSE_POLL_INTERVAL).await;
    }
}

/// Waits until the client has taken some of the body and then not polled the body for
/// [`OBSERVE`], and returns how many bytes it took. While it waits it polls `response` every
/// [`RESPONSE_POLL_INTERVAL`], failing if the response completes.
pub(crate) async fn wait_until_body_polling_stops<F: Future>(
    mut response: Pin<&mut F>,
    polls: &BodyPolls,
    timeout: Duration,
) -> u64 {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut sent = polls.bytes();
    let mut unchanged_since = tokio::time::Instant::now();
    loop {
        assert!(
            poll_once(response.as_mut()).await.is_pending(),
            "the response completed while the request body was incomplete"
        );
        tokio::time::sleep(RESPONSE_POLL_INTERVAL).await;
        let now_sent = polls.bytes();
        if now_sent != sent {
            sent = now_sent;
            unchanged_since = tokio::time::Instant::now();
        } else if sent > 0 && unchanged_since.elapsed() >= OBSERVE {
            return sent;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the client kept polling the body, or never started"
        );
    }
}
