/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use aws_smithy_eventstream::frame::{
    DecodedFrame, MessageFrameDecoder, UnmarshallMessage, UnmarshalledMessage,
};
use aws_smithy_runtime_api::client::result::{ConnectorError, ResponseError, SdkError};
use aws_smithy_types::body::SdkBody;
use aws_smithy_types::event_stream::{Message, RawMessage};
use bytes::buf::Chain;
use bytes::Buf;
use bytes::{Bytes, BytesMut};
use bytes_utils::SegmentedBuf;
use std::error::Error as StdError;
use std::fmt;
use std::marker::PhantomData;
use std::mem;
use tracing::trace;

/// Data frames shorter than this are copied into one buffer instead of being kept as segments of
/// their own. Each segment costs a fixed amount of memory and keeps alive the buffer the
/// transport read it into, so a peer that sent a message in tiny data frames could otherwise make
/// buffering it cost many times the message's size.
const MIN_SEGMENT_LEN: usize = 8 * 1024;

/// Buffered data: data frames of at least [`MIN_SEGMENT_LEN`] bytes as segments, followed by
/// copies of the shorter data frames received after the last segment.
type Buffered = Chain<SegmentedBuf<Bytes>, BytesMut>;

/// Appends a data frame to `buffered`.
fn push(buffered: &mut Buffered, data: Bytes) {
    if data.len() < MIN_SEGMENT_LEN {
        buffered.last_mut().extend_from_slice(&data);
    } else {
        // Keep the bytes in order: what was copied so far goes before the new segment.
        let copied = buffered.last_mut().split();
        if !copied.is_empty() {
            buffered.first_mut().push(copied.freeze());
        }
        buffered.first_mut().push(data);
    }
}

/// Wrapper around SegmentedBuf that tracks the state of the stream.
#[derive(Debug)]
enum RecvBuf {
    /// Nothing has been buffered yet.
    Empty,
    /// Some data has been buffered.
    /// The SegmentedBuf will automatically purge when it reads off the end of a chunk boundary.
    Partial(Buffered),
    /// The end of the stream has been reached, but there may still be some buffered data.
    EosPartial(Buffered),
    /// An exception terminated this stream.
    Terminated,
}

impl RecvBuf {
    /// Returns true if there's more buffered data.
    fn has_data(&self) -> bool {
        match self {
            RecvBuf::Empty | RecvBuf::Terminated => false,
            RecvBuf::Partial(segments) | RecvBuf::EosPartial(segments) => segments.remaining() > 0,
        }
    }

    /// Returns true if the stream has ended.
    fn is_eos(&self) -> bool {
        matches!(self, RecvBuf::EosPartial(_) | RecvBuf::Terminated)
    }

    /// Returns a mutable reference to the underlying buffered data.
    fn buffered(&mut self) -> &mut Buffered {
        match self {
            RecvBuf::Empty => panic!("buffer must be populated before reading; this is a bug"),
            RecvBuf::Partial(segmented) => segmented,
            RecvBuf::EosPartial(segmented) => segmented,
            RecvBuf::Terminated => panic!("buffer has been terminated; this is a bug"),
        }
    }

    /// Returns a new `RecvBuf` with additional data buffered.
    fn with_partial(self, partial: Bytes) -> Self {
        match self {
            RecvBuf::Empty => {
                let mut segmented = SegmentedBuf::new().chain(BytesMut::new());
                push(&mut segmented, partial);
                RecvBuf::Partial(segmented)
            }
            RecvBuf::Partial(mut segmented) => {
                push(&mut segmented, partial);
                RecvBuf::Partial(segmented)
            }
            RecvBuf::EosPartial(_) | RecvBuf::Terminated => {
                panic!("cannot buffer more data after the stream has ended or been terminated; this is a bug")
            }
        }
    }

    /// Returns a `RecvBuf` that has reached end of stream.
    fn ended(self) -> Self {
        match self {
            RecvBuf::Empty => RecvBuf::EosPartial(SegmentedBuf::new().chain(BytesMut::new())),
            RecvBuf::Partial(segmented) => RecvBuf::EosPartial(segmented),
            RecvBuf::EosPartial(_) => panic!("already end of stream; this is a bug"),
            RecvBuf::Terminated => panic!("stream terminated; this is a bug"),
        }
    }
}

#[derive(Debug)]
enum ReceiverErrorKind {
    /// The stream ended before a complete message frame was received.
    UnexpectedEndOfStream,
}

/// An error that occurs within an event stream receiver.
#[derive(Debug)]
pub struct ReceiverError {
    kind: ReceiverErrorKind,
}

impl fmt::Display for ReceiverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            ReceiverErrorKind::UnexpectedEndOfStream => write!(f, "unexpected end of stream"),
        }
    }
}

impl StdError for ReceiverError {}

/// Receives Smithy-modeled messages out of an Event Stream.
#[derive(Debug)]
pub struct Receiver<T, E> {
    unmarshaller: Box<dyn UnmarshallMessage<Output = T, Error = E> + Send + Sync>,
    decoder: MessageFrameDecoder,
    buffer: RecvBuf,
    body: SdkBody,
    /// Event Stream has optional initial response frames an with `:message-type` of
    /// `initial-response`. If `try_recv_initial()` is called and the next message isn't an
    /// initial response, then the message will be stored in `buffered_message` so that it can
    /// be returned with the next call of `recv()`.
    buffered_message: Option<Message>,
    _phantom: PhantomData<E>,
}

// Used by `Receiver::try_recv_initial`, hence this enum is also doc hidden
#[doc(hidden)]
#[non_exhaustive]
pub enum InitialMessageType {
    Request,
    Response,
}

impl InitialMessageType {
    fn as_str(&self) -> &'static str {
        match self {
            InitialMessageType::Request => "initial-request",
            InitialMessageType::Response => "initial-response",
        }
    }
}

impl<T, E> Receiver<T, E> {
    /// Creates a new `Receiver` with the given message unmarshaller and SDK body.
    pub fn new(
        unmarshaller: impl UnmarshallMessage<Output = T, Error = E> + Send + Sync + 'static,
        body: SdkBody,
    ) -> Self {
        Receiver {
            unmarshaller: Box::new(unmarshaller),
            decoder: MessageFrameDecoder::new(),
            buffer: RecvBuf::Empty,
            body,
            buffered_message: None,
            _phantom: Default::default(),
        }
    }

    /// Creates a new `Receiver` that also rejects, without buffering it, a message that declares
    /// more than 128 KiB of headers or 24 MiB of payload.
    ///
    /// The event stream specification requires services to enforce these limits, and clients not
    /// to, so only servers use this.
    pub fn new_with_size_limits(
        unmarshaller: impl UnmarshallMessage<Output = T, Error = E> + Send + Sync + 'static,
        body: SdkBody,
    ) -> Self {
        Receiver {
            decoder: MessageFrameDecoder::new_with_size_limits(),
            ..Self::new(unmarshaller, body)
        }
    }

    fn unmarshall(&self, message: Message) -> Result<Option<T>, SdkError<E, RawMessage>> {
        match self.unmarshaller.unmarshall(&message) {
            Ok(unmarshalled) => match unmarshalled {
                UnmarshalledMessage::Event(event) => Ok(Some(event)),
                UnmarshalledMessage::Error(err) => {
                    Err(SdkError::service_error(err, RawMessage::Decoded(message)))
                }
            },
            Err(err) => Err(SdkError::response_error(err, RawMessage::Decoded(message))),
        }
    }

    async fn buffer_next_chunk(&mut self) -> Result<(), SdkError<E, RawMessage>> {
        use http_body_util::BodyExt;

        if !self.buffer.is_eos() {
            let next_chunk = self
                .body
                .frame()
                .await
                .transpose()
                .map_err(|err| SdkError::dispatch_failure(ConnectorError::io(err)))?;
            let buffer = mem::replace(&mut self.buffer, RecvBuf::Empty);
            if let Some(chunk) = next_chunk {
                // Ignoring the possibility of trailers here since event_streams don't have them
                if let Ok(data) = chunk.into_data() {
                    self.buffer = buffer.with_partial(data);
                }
            } else {
                self.buffer = buffer.ended();
            }
        }
        Ok(())
    }

    async fn next_message(&mut self) -> Result<Option<Message>, SdkError<E, RawMessage>> {
        while !self.buffer.is_eos() {
            if self.buffer.has_data() {
                match self.decoder.decode_frame(self.buffer.buffered()) {
                    Ok(DecodedFrame::Complete(message)) => {
                        trace!(message = ?message, "received complete event stream message");
                        return Ok(Some(message));
                    }
                    Ok(DecodedFrame::Incomplete) => {}
                    Err(err) => {
                        // The specification requires the stream to end after a checksum failure,
                        // and after an invalid prelude there is no message boundary to resume from.
                        self.buffer = RecvBuf::Terminated;
                        return Err(SdkError::response_error(
                            err,
                            // the buffer has been consumed
                            RawMessage::Invalid(None),
                        ));
                    }
                }
            }

            self.buffer_next_chunk().await?;
        }
        if self.buffer.has_data() {
            trace!(remaining_data = ?self.buffer, "data left over in the event stream response stream");
            let buf = self.buffer.buffered();
            return Err(SdkError::response_error(
                ReceiverError {
                    kind: ReceiverErrorKind::UnexpectedEndOfStream,
                },
                RawMessage::invalid(Some(buf.copy_to_bytes(buf.remaining()))),
            ));
        }
        Ok(None)
    }

    /// Tries to receive the initial response message that has `:event-type` of a given `message_type`.
    /// If a different event type is received, then it is buffered and `Ok(None)` is returned.
    #[doc(hidden)]
    pub async fn try_recv_initial(
        &mut self,
        message_type: InitialMessageType,
    ) -> Result<Option<Message>, SdkError<E, RawMessage>> {
        self.try_recv_initial_with_preprocessor(message_type, |msg| Ok((msg, ())))
            .await
            .map(|opt| opt.map(|(msg, _)| msg))
    }

    /// Tries to receive the initial response message with preprocessing support.
    ///
    /// The preprocessor function can transform the raw message (e.g., unwrap envelopes)
    /// and return metadata alongside the transformed message. If the transformed message
    /// matches the expected `message_type`, both the message and metadata are returned.
    /// Otherwise, the transformed message is buffered and `Ok(None)` is returned.
    #[doc(hidden)]
    pub async fn try_recv_initial_with_preprocessor<F, M>(
        &mut self,
        message_type: InitialMessageType,
        preprocessor: F,
    ) -> Result<Option<(Message, M)>, SdkError<E, RawMessage>>
    where
        F: FnOnce(Message) -> Result<(Message, M), ResponseError<RawMessage>>,
    {
        if let Some(message) = self.next_message().await? {
            let (processed_message, metadata) =
                preprocessor(message.clone()).map_err(|err| SdkError::ResponseError(err))?;

            if let Some(event_type) = processed_message
                .headers()
                .iter()
                .find(|h| h.name().as_str() == ":event-type")
            {
                if event_type
                    .value()
                    .as_string()
                    .map(|s| s.as_str() == message_type.as_str())
                    .unwrap_or(false)
                {
                    return Ok(Some((processed_message, metadata)));
                }
            }
            // Buffer the processed message so that it can be returned by the next call to `recv()`
            self.buffered_message = Some(message);
        }
        Ok(None)
    }

    /// Asynchronously tries to receive a message from the stream. If the stream has ended,
    /// it returns an `Ok(None)`. If there is a transport layer error, it will return
    /// `Err(SdkError::DispatchFailure)`. Service-modeled errors will be a part of the returned
    /// messages.
    ///
    /// After any error other than `Err(SdkError::DispatchFailure)`, the stream has ended and
    /// later calls return `Ok(None)`.
    pub async fn recv(&mut self) -> Result<Option<T>, SdkError<E, RawMessage>> {
        if let Some(buffered) = self.buffered_message.take() {
            return match self.unmarshall(buffered) {
                Ok(message) => Ok(message),
                Err(error) => {
                    self.buffer = RecvBuf::Terminated;
                    Err(error)
                }
            };
        }
        if let Some(message) = self.next_message().await? {
            match self.unmarshall(message) {
                Ok(message) => Ok(message),
                Err(error) => {
                    self.buffer = RecvBuf::Terminated;
                    Err(error)
                }
            }
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{InitialMessageType, Receiver, UnmarshallMessage};
    use aws_smithy_eventstream::error::Error as EventStreamError;
    use aws_smithy_eventstream::frame::{write_message_to, UnmarshalledMessage};
    use aws_smithy_runtime_api::client::result::SdkError;
    use aws_smithy_types::body::SdkBody;
    use aws_smithy_types::event_stream::{Header, HeaderValue, Message};
    use bytes::Bytes;
    use http_body_1x::Frame;
    use std::error::Error as StdError;
    use std::io::{Error as IOError, ErrorKind};

    fn encode_initial_response() -> Bytes {
        let mut buffer = Vec::new();
        let message = Message::new(Bytes::new())
            .add_header(Header::new(
                ":message-type",
                HeaderValue::String("event".into()),
            ))
            .add_header(Header::new(
                ":event-type",
                HeaderValue::String("initial-response".into()),
            ));
        write_message_to(&message, &mut buffer).unwrap();
        buffer.into()
    }

    fn encode_message(message: &str) -> Bytes {
        let mut buffer = Vec::new();
        let message = Message::new(Bytes::copy_from_slice(message.as_bytes()));
        write_message_to(&message, &mut buffer).unwrap();
        buffer.into()
    }

    fn map_to_frame(stream: Vec<Result<Bytes, IOError>>) -> Vec<Result<Frame<Bytes>, IOError>> {
        stream
            .into_iter()
            .map(|chunk| chunk.map(Frame::data))
            .collect()
    }

    #[derive(Debug)]
    struct FakeError;
    impl std::fmt::Display for FakeError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "FakeError")
        }
    }
    impl StdError for FakeError {}

    #[derive(Debug, Eq, PartialEq)]
    struct TestMessage(String);

    #[derive(Debug)]
    struct Unmarshaller;
    impl UnmarshallMessage for Unmarshaller {
        type Output = TestMessage;
        type Error = EventStreamError;

        fn unmarshall(
            &self,
            message: &Message,
        ) -> Result<UnmarshalledMessage<Self::Output, Self::Error>, EventStreamError> {
            Ok(UnmarshalledMessage::Event(TestMessage(
                std::str::from_utf8(&message.payload()[..]).unwrap().into(),
            )))
        }
    }

    #[tokio::test]
    async fn receive_success() {
        let chunks: Vec<Result<_, IOError>> =
            map_to_frame(vec![Ok(encode_message("one")), Ok(encode_message("two"))]);
        let chunk_stream = futures_util::stream::iter(chunks);
        let stream_body = http_body_util::StreamBody::new(chunk_stream);
        let body = SdkBody::from_body_1_x(stream_body);

        let mut receiver = Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body);

        assert_eq!(
            TestMessage("one".into()),
            receiver.recv().await.unwrap().unwrap()
        );
        assert_eq!(
            TestMessage("two".into()),
            receiver.recv().await.unwrap().unwrap()
        );
        assert_eq!(None, receiver.recv().await.unwrap());
    }

    #[tokio::test]
    async fn receive_last_chunk_empty() {
        let chunks: Vec<Result<_, IOError>> = map_to_frame(vec![
            Ok(encode_message("one")),
            Ok(encode_message("two")),
            Ok(Bytes::from_static(&[])),
        ]);
        let chunk_stream = futures_util::stream::iter(chunks);
        let stream_body = http_body_util::StreamBody::new(chunk_stream);
        let body = SdkBody::from_body_1_x(stream_body);
        let mut receiver = Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body);
        assert_eq!(
            TestMessage("one".into()),
            receiver.recv().await.unwrap().unwrap()
        );
        assert_eq!(
            TestMessage("two".into()),
            receiver.recv().await.unwrap().unwrap()
        );
        assert_eq!(None, receiver.recv().await.unwrap());
    }

    #[tokio::test]
    async fn receive_last_chunk_not_full_message() {
        let chunks: Vec<Result<_, IOError>> = map_to_frame(vec![
            Ok(encode_message("one")),
            Ok(encode_message("two")),
            Ok(encode_message("three").split_to(10)),
        ]);
        let chunk_stream = futures_util::stream::iter(chunks);
        let stream_body = http_body_util::StreamBody::new(chunk_stream);
        let body = SdkBody::from_body_1_x(stream_body);
        let mut receiver = Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body);
        assert_eq!(
            TestMessage("one".into()),
            receiver.recv().await.unwrap().unwrap()
        );
        assert_eq!(
            TestMessage("two".into()),
            receiver.recv().await.unwrap().unwrap()
        );
        assert!(matches!(
            receiver.recv().await,
            Err(SdkError::ResponseError { .. }),
        ));
    }

    #[tokio::test]
    async fn receive_last_chunk_has_multiple_messages() {
        let chunks: Vec<Result<_, IOError>> = map_to_frame(vec![
            Ok(encode_message("one")),
            Ok(encode_message("two")),
            Ok(Bytes::from(
                [encode_message("three"), encode_message("four")].concat(),
            )),
        ]);
        let chunk_stream = futures_util::stream::iter(chunks);
        let stream_body = http_body_util::StreamBody::new(chunk_stream);
        let body = SdkBody::from_body_1_x(stream_body);
        let mut receiver = Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body);
        assert_eq!(
            TestMessage("one".into()),
            receiver.recv().await.unwrap().unwrap()
        );
        assert_eq!(
            TestMessage("two".into()),
            receiver.recv().await.unwrap().unwrap()
        );
        assert_eq!(
            TestMessage("three".into()),
            receiver.recv().await.unwrap().unwrap()
        );
        assert_eq!(
            TestMessage("four".into()),
            receiver.recv().await.unwrap().unwrap()
        );
        assert_eq!(None, receiver.recv().await.unwrap());
    }

    proptest::proptest! {
        #[test]
        fn receive_multiple_messages_split_unevenly_across_chunks(b1: usize, b2: usize) {
            let combined = Bytes::from([
                encode_message("one"),
                encode_message("two"),
                encode_message("three"),
                encode_message("four"),
                encode_message("five"),
                encode_message("six"),
                encode_message("seven"),
                encode_message("eight"),
            ].concat());

            let midpoint = combined.len() / 2;
            let (start, boundary1, boundary2, end) = (
                0,
                b1 % midpoint,
                midpoint + b2 % midpoint,
                combined.len()
            );
            println!("[{start}, {boundary1}], [{boundary1}, {boundary2}], [{boundary2}, {end}]");

            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async move {
                let chunks: Vec<Result<_, IOError>> = map_to_frame(vec![
                    Ok(Bytes::copy_from_slice(&combined[start..boundary1])),
                    Ok(Bytes::copy_from_slice(&combined[boundary1..boundary2])),
                    Ok(Bytes::copy_from_slice(&combined[boundary2..end])),
                ]);

                let chunk_stream = futures_util::stream::iter(chunks);
                let stream_body = http_body_util::StreamBody::new(chunk_stream);
                let body = SdkBody::from_body_1_x(stream_body);
                let mut receiver = Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body);
                for payload in &["one", "two", "three", "four", "five", "six", "seven", "eight"] {
                    assert_eq!(
                        TestMessage((*payload).into()),
                        receiver.recv().await.unwrap().unwrap()
                    );
                }
                assert_eq!(None, receiver.recv().await.unwrap());
            });
        }
    }

    #[tokio::test]
    async fn receive_network_failure() {
        let chunks: Vec<Result<_, IOError>> = map_to_frame(vec![
            Ok(encode_message("one")),
            Err(IOError::new(ErrorKind::ConnectionReset, FakeError)),
        ]);
        let chunk_stream = futures_util::stream::iter(chunks);
        let stream_body = http_body_util::StreamBody::new(chunk_stream);
        let body = SdkBody::from_body_1_x(stream_body);
        let mut receiver = Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body);
        assert_eq!(
            TestMessage("one".into()),
            receiver.recv().await.unwrap().unwrap()
        );
        assert!(matches!(
            receiver.recv().await,
            Err(SdkError::DispatchFailure(_))
        ));
    }

    #[tokio::test]
    async fn receive_message_parse_failure() {
        let chunks: Vec<Result<_, IOError>> = map_to_frame(vec![
            Ok(encode_message("one")),
            // A zero length message will be invalid. We need to provide a minimum of 12 bytes
            // for the MessageFrameDecoder to actually start parsing it.
            Ok(Bytes::from_static(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])),
        ]);
        let chunk_stream = futures_util::stream::iter(chunks);
        let stream_body = http_body_util::StreamBody::new(chunk_stream);
        let body = SdkBody::from_body_1_x(stream_body);
        let mut receiver = Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body);
        assert_eq!(
            TestMessage("one".into()),
            receiver.recv().await.unwrap().unwrap()
        );
        assert!(matches!(
            receiver.recv().await,
            Err(SdkError::ResponseError { .. })
        ));
    }

    #[tokio::test]
    async fn receive_frame_over_the_size_limit_fails_without_reading_the_rest() {
        use aws_smithy_types::error::display::DisplayErrorContext;
        use futures_util::{FutureExt, StreamExt};

        // A prelude with a valid checksum that declares a message of nearly 4 GiB, after which
        // the body stays open without sending the rest of the frame.
        let body = || {
            let prelude = Bytes::from_static(&[
                0xff, 0xff, 0xff, 0xf0, 0x00, 0x00, 0x00, 0x00, 0x7d, 0xaf, 0x68, 0x2e,
            ]);
            let chunk_stream = futures_util::stream::iter(map_to_frame(vec![Ok(prelude)]))
                .chain(futures_util::stream::pending());
            SdkBody::from_body_1_x(http_body_util::StreamBody::new(chunk_stream))
        };
        let mut receiver =
            Receiver::<TestMessage, EventStreamError>::new_with_size_limits(Unmarshaller, body());

        let err = receiver
            .recv()
            .now_or_never()
            .expect("the receiver must not wait for the rest of the frame")
            .expect_err("a frame over the size limit must be rejected");
        assert!(matches!(err, SdkError::ResponseError { .. }));
        let message = DisplayErrorContext(&err).to_string();
        assert!(message.contains("exceeds the limit"), "{message}");

        // Without the size limits, as on a client, the receiver waits for the rest of the frame.
        let mut receiver = Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body());
        assert!(receiver.recv().now_or_never().is_none());
    }

    #[tokio::test]
    async fn receive_ends_the_stream_after_a_frame_that_cannot_be_decoded() {
        use futures_util::{FutureExt, StreamExt};

        // Preludes that the decoder rejects, each followed by one more byte. Only a receiver with
        // the size limits rejects the first one.
        let too_long = [
            0xff, 0xff, 0xff, 0xf0, 0x00, 0x00, 0x00, 0x00, 0x7d, 0xaf, 0x68, 0x2e, 0x00,
        ];
        let mut checksum_mismatch = too_long;
        checksum_mismatch[11] ^= 0xff;
        let too_short = [
            0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x90, 0xa2, 0x79, 0xa9, 0x00,
        ];
        for (chunk, size_limits) in [
            (too_long, true),
            (checksum_mismatch, false),
            (too_short, false),
        ] {
            // The body stays open, so reading it again would never complete.
            let chunks = map_to_frame(vec![Ok(Bytes::copy_from_slice(&chunk))]);
            let chunk_stream =
                futures_util::stream::iter(chunks).chain(futures_util::stream::pending());
            let body = SdkBody::from_body_1_x(http_body_util::StreamBody::new(chunk_stream));
            let mut receiver = if size_limits {
                Receiver::<TestMessage, EventStreamError>::new_with_size_limits(Unmarshaller, body)
            } else {
                Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body)
            };

            let first = receiver.recv().now_or_never().expect("must not wait");
            assert!(
                matches!(first, Err(SdkError::ResponseError { .. })),
                "{first:?}"
            );
            let second = receiver.recv().now_or_never().expect("must not wait");
            assert!(matches!(second, Ok(None)), "{second:?}");
        }
    }

    #[tokio::test]
    async fn receive_resumes_after_a_body_error() {
        // A body error, such as an event stream read timeout, leaves the stream open.
        let message = encode_message("one");
        let chunks: Vec<Result<_, IOError>> = map_to_frame(vec![
            Ok(message.slice(..5)),
            Err(IOError::new(ErrorKind::TimedOut, FakeError)),
            Ok(message.slice(5..)),
        ]);
        let chunk_stream = futures_util::stream::iter(chunks);
        let body = SdkBody::from_body_1_x(http_body_util::StreamBody::new(chunk_stream));
        let mut receiver = Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body);
        assert!(matches!(
            receiver.recv().await,
            Err(SdkError::DispatchFailure(_))
        ));
        assert_eq!(
            TestMessage("one".into()),
            receiver.recv().await.unwrap().unwrap()
        );
        assert_eq!(None, receiver.recv().await.unwrap());
    }

    #[tokio::test]
    async fn receive_message_sent_in_tiny_chunks_without_keeping_them() {
        use futures_util::{FutureExt, StreamExt};

        // Transports hand out data frames that point into their read buffer, so keeping a frame
        // keeps that whole buffer alive. Here every one-byte frame points into `message`.
        let payload = "x".repeat(4096);
        let message = encode_message(&payload);
        let one_byte_chunks =
            |len: usize| map_to_frame((0..len).map(|i| Ok(message.slice(i..i + 1))).collect());

        // All but the last byte arrive, and the body stays open.
        let chunk_stream = futures_util::stream::iter(one_byte_chunks(message.len() - 1))
            .chain(futures_util::stream::pending());
        let body = SdkBody::from_body_1_x(http_body_util::StreamBody::new(chunk_stream));
        let mut receiver = Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body);
        assert!(receiver.recv().now_or_never().is_none());
        assert!(
            message.is_unique(),
            "the receiver must copy short data frames instead of keeping them"
        );

        let chunk_stream = futures_util::stream::iter(one_byte_chunks(message.len()));
        let body = SdkBody::from_body_1_x(http_body_util::StreamBody::new(chunk_stream));
        let mut receiver = Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body);
        assert_eq!(
            TestMessage(payload),
            receiver.recv().await.unwrap().unwrap()
        );
        assert_eq!(None, receiver.recv().await.unwrap());
    }

    #[tokio::test]
    async fn receive_copies_data_frames_shorter_than_min_segment_len() {
        use super::MIN_SEGMENT_LEN;
        use futures_util::{FutureExt, StreamExt};

        // The first data frame leaves the message incomplete, so the receiver still holds it.
        let message = encode_message(&"x".repeat(2 * MIN_SEGMENT_LEN));
        for (len, kept) in [(MIN_SEGMENT_LEN - 1, false), (MIN_SEGMENT_LEN, true)] {
            let chunk_stream =
                futures_util::stream::iter(map_to_frame(vec![Ok(message.slice(..len))]))
                    .chain(futures_util::stream::pending());
            let body = SdkBody::from_body_1_x(http_body_util::StreamBody::new(chunk_stream));
            let mut receiver = Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body);
            assert!(receiver.recv().now_or_never().is_none());
            assert_eq!(kept, !message.is_unique(), "data frame of {len} bytes");
        }
    }

    #[tokio::test]
    async fn receive_messages_split_into_short_and_long_chunks() {
        use super::MIN_SEGMENT_LEN;

        let payloads = ["a".repeat(10_000), "b".repeat(20), "c".repeat(30_000)];
        let combined = Bytes::from(
            payloads
                .iter()
                .map(|payload| encode_message(payload))
                .collect::<Vec<_>>()
                .concat(),
        );
        // Chunk lengths on both sides of the length from which chunks are kept rather than copied.
        let mut chunks = Vec::new();
        let mut start = 0;
        for len in [1, MIN_SEGMENT_LEN - 1, MIN_SEGMENT_LEN, 3, 12_000, 5] {
            chunks.push(Ok(combined.slice(start..start + len)));
            start += len;
        }
        chunks.push(Ok(combined.slice(start..)));

        let chunk_stream = futures_util::stream::iter(map_to_frame(chunks));
        let body = SdkBody::from_body_1_x(http_body_util::StreamBody::new(chunk_stream));
        let mut receiver = Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body);
        for payload in payloads {
            assert_eq!(
                TestMessage(payload),
                receiver.recv().await.unwrap().unwrap()
            );
        }
        assert_eq!(None, receiver.recv().await.unwrap());
    }

    #[tokio::test]
    async fn receive_initial_response() {
        let chunks: Vec<Result<_, IOError>> = map_to_frame(vec![
            Ok(encode_initial_response()),
            Ok(encode_message("one")),
        ]);
        let chunk_stream = futures_util::stream::iter(chunks);
        let stream_body = http_body_util::StreamBody::new(chunk_stream);
        let body = SdkBody::from_body_1_x(stream_body);
        let mut receiver = Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body);
        assert!(receiver
            .try_recv_initial(InitialMessageType::Response)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            TestMessage("one".into()),
            receiver.recv().await.unwrap().unwrap()
        );
    }

    #[tokio::test]
    async fn receive_no_initial_response() {
        let chunks: Vec<Result<_, IOError>> =
            map_to_frame(vec![Ok(encode_message("one")), Ok(encode_message("two"))]);
        let chunk_stream = futures_util::stream::iter(chunks);
        let stream_body = http_body_util::StreamBody::new(chunk_stream);

        let body = SdkBody::from_body_1_x(stream_body);
        let mut receiver = Receiver::<TestMessage, EventStreamError>::new(Unmarshaller, body);
        assert!(receiver
            .try_recv_initial(InitialMessageType::Response)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            TestMessage("one".into()),
            receiver.recv().await.unwrap().unwrap()
        );
        assert_eq!(
            TestMessage("two".into()),
            receiver.recv().await.unwrap().unwrap()
        );
    }

    fn assert_send_and_sync<T: Send + Sync>() {}

    #[tokio::test]
    async fn receiver_is_send_and_sync() {
        assert_send_and_sync::<Receiver<(), ()>>();
    }
}
