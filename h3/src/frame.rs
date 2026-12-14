use std::{
    sync::Arc,
    task::{Context, Poll},
};

use bytes::Buf;

#[cfg(feature = "tracing")]
use tracing::trace;

use crate::error::Code;
use crate::proto::frame::{FrameType, SettingsError};
use crate::proto::push::InvalidPushId;
use crate::quic::{InvalidStreamId, StreamErrorIncoming};
use crate::shared_state::SharedState;
use crate::stream::{BufRecvStream, WriteBuf};
use crate::{
    buf::BufList,
    proto::{
        frame::{self, Frame, PayloadLen},
        stream::StreamId,
    },
    quic::{BidiStream, RecvStream, SendStream},
};

/// Decodes Frames from the underlying QUIC stream
pub struct FrameStream<S, B> {
    pub stream: BufRecvStream<S, B>,
    // Already read data from the stream
    decoder: FrameDecoder,
    // None denotes a payload that runs until the stream ends.
    remaining_data: Option<u64>,
    shared: Arc<SharedState>,
}

impl<S, B> FrameStream<S, B> {
    pub fn new(stream: BufRecvStream<S, B>) -> Self {
        Self::with_shared(stream, Arc::default())
    }

    pub(crate) fn with_shared(stream: BufRecvStream<S, B>, shared: Arc<SharedState>) -> Self {
        Self {
            stream,
            decoder: FrameDecoder::default(),
            remaining_data: Some(0),
            shared,
        }
    }

    pub(crate) fn set_shared(&mut self, shared: Arc<SharedState>) {
        self.shared = shared;
    }

    /// Unwraps the Framed streamer and returns the underlying stream **without** data loss for
    /// partially received/read frames.
    pub fn into_inner(self) -> BufRecvStream<S, B> {
        self.stream
    }
}

impl<S, B> FrameStream<S, B>
where
    S: crate::quic::Is0rtt,
{
    /// Checks if the stream was opened in 0-RTT mode
    pub(crate) fn is_0rtt(&self) -> bool {
        self.stream.is_0rtt()
    }
}

impl<S, B> FrameStream<S, B>
where
    S: RecvStream,
{
    /// Polls the stream for the next frame header
    ///
    /// When a frame header is received use `poll_data` to retrieve the frame's data.
    pub fn poll_next(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Frame<PayloadLen>>, FrameStreamError>> {
        self.poll_next_frame(cx, false)
    }

    pub(crate) fn poll_next_frame(
        &mut self,
        cx: &mut Context<'_>,
        require_settings: bool,
    ) -> Poll<Result<Option<Frame<PayloadLen>>, FrameStreamError>> {
        if matches!(self.remaining_data, Some(1..)) && self.is_eos() {
            return Poll::Ready(Err(FrameStreamError::UnexpectedEnd));
        }
        assert!(
            !self.has_data(),
            "There is still data to read, please call poll_data() until it returns None."
        );

        // Yield even when the transport has more buffered data ready to read.
        let mut steps = 64;
        let mut skip_bytes = 256 * 1024;
        while steps > 0 && skip_bytes > 0 {
            match self.decoder.decode(
                self.stream.buf_mut(),
                &self.shared,
                require_settings,
                &mut steps,
                &mut skip_bytes,
            )? {
                Some(Frame::Data(PayloadLen(len))) => {
                    self.remaining_data = Some(len);
                    return Poll::Ready(Ok(Some(Frame::Data(PayloadLen(len)))));
                }
                frame @ Some(Frame::WebTransportStream(_)) => {
                    self.remaining_data = None;
                    return Poll::Ready(Ok(frame));
                }
                Some(frame) => return Poll::Ready(Ok(Some(frame))),
                None if steps == 0 || skip_bytes == 0 => break,
                None => {}
            }

            steps -= 1;
            match self.try_recv(cx)? {
                // Received a chunk but the frame is incomplete, poll until we get `Pending`.
                Poll::Ready(false) => continue,
                Poll::Pending => return Poll::Pending,
                Poll::Ready(true) => {
                    if self.decoder.skip_remaining != 0 || self.stream.buf().has_remaining() {
                        // FIN arrived before the frame header or payload completed.
                        return Poll::Ready(Err(FrameStreamError::UnexpectedEnd));
                    } else {
                        return Poll::Ready(Ok(None));
                    }
                }
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    /// Retrieves the next chunk of the current payload.
    ///
    /// Returns `UnexpectedEnd` if the stream ends before the declared length is received.
    pub fn poll_data(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<impl Buf>, FrameStreamError>> {
        if !self.has_data() {
            return Poll::Ready(Ok(None));
        };

        let end = if self.stream.buf().has_remaining() {
            self.stream.is_eos()
        } else {
            match self.try_recv(cx) {
                Poll::Ready(Ok(end)) => end,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        };
        let data = self.stream.buf_mut().take_chunk(
            self.remaining_data
                .and_then(|len| usize::try_from(len).ok())
                .unwrap_or(usize::MAX),
        );

        match (data, end, self.remaining_data) {
            (None, true, None) => Poll::Ready(Ok(None)),
            //= https://www.rfc-editor.org/rfc/rfc9114#section-7.1
            //# When a stream terminates cleanly, if the last frame on the
            //# stream was truncated, this MUST be treated as a connection
            //# error of type H3_FRAME_ERROR.
            (None, true, Some(_)) => Poll::Ready(Err(FrameStreamError::UnexpectedEnd)),
            (None, false, _) => Poll::Pending,
            (Some(d), true, Some(remaining))
                if (d.remaining() as u64) < remaining && !self.stream.buf_mut().has_remaining() =>
            {
                Poll::Ready(Err(FrameStreamError::UnexpectedEnd))
            }
            (Some(d), _, remaining) => {
                self.remaining_data = remaining.map(|remaining| remaining - d.remaining() as u64);
                Poll::Ready(Ok(Some(d)))
            }
        }
    }

    /// Stops the underlying stream with the provided error code
    pub(crate) fn stop_sending(&mut self, error_code: Code) {
        self.stream.stop_sending(error_code.into());
    }

    pub(crate) fn has_data(&self) -> bool {
        self.remaining_data != Some(0)
    }

    pub(crate) fn is_eos(&self) -> bool {
        self.stream.is_eos()
            && self.decoder.skip_remaining == 0
            && !self.stream.buf().has_remaining()
    }

    fn try_recv(&mut self, cx: &mut Context<'_>) -> Poll<Result<bool, FrameStreamError>> {
        if self.stream.is_eos() {
            return Poll::Ready(Ok(true));
        }
        match self.stream.poll_read(cx) {
            Poll::Ready(Err(e)) => Poll::Ready(Err(FrameStreamError::Quic(e))),
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(eos)) => Poll::Ready(Ok(eos)),
        }
    }

    pub fn id(&self) -> StreamId {
        self.stream.recv_id()
    }
}

impl<T, B> SendStream<B> for FrameStream<T, B>
where
    T: SendStream<B>,
    B: Buf,
{
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        self.stream.poll_ready(cx)
    }

    fn send_data<D: Into<WriteBuf<B>>>(&mut self, data: D) -> Result<(), StreamErrorIncoming> {
        self.stream.send_data(data)
    }

    fn poll_finish(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        self.stream.poll_finish(cx)
    }

    fn reset(&mut self, reset_code: u64) {
        self.stream.reset(reset_code)
    }

    fn poll_stopped(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<u64>, StreamErrorIncoming>> {
        self.stream.poll_stopped(cx)
    }

    fn send_id(&self) -> StreamId {
        self.stream.send_id()
    }
}

impl<S, B> FrameStream<S, B>
where
    S: BidiStream<B>,
    B: Buf,
{
    pub(crate) fn split(self) -> (FrameStream<S::SendStream, B>, FrameStream<S::RecvStream, B>) {
        let (send, recv) = self.stream.split();
        (
            FrameStream {
                stream: send,
                decoder: FrameDecoder::default(),
                remaining_data: Some(0),
                shared: self.shared.clone(),
            },
            FrameStream {
                stream: recv,
                decoder: self.decoder,
                remaining_data: self.remaining_data,
                shared: self.shared,
            },
        )
    }
}

#[derive(Default)]
pub struct FrameDecoder {
    expected: Option<usize>,
    skip_remaining: u64,
}

impl FrameDecoder {
    fn decode<B: Buf>(
        &mut self,
        src: &mut BufList<B>,
        shared: &SharedState,
        require_settings: bool,
        steps: &mut usize,
        skip_bytes: &mut usize,
    ) -> Result<Option<Frame<PayloadLen>>, FrameStreamError> {
        // Decode in a loop since we ignore unknown frames, and there may be
        // other frames already in our BufList.
        while *steps > 0 && *skip_bytes > 0 && src.has_remaining() {
            *steps -= 1;
            if self.skip_remaining != 0 {
                let len = self
                    .skip_remaining
                    .min(*skip_bytes as u64)
                    .min(src.chunk().len() as u64);
                src.advance(len as usize);
                self.skip_remaining -= len;
                *skip_bytes -= len as usize;
                continue;
            }

            if let Some(min) = self.expected {
                if src.remaining() < min {
                    return Ok(None);
                }
            }

            let (pos, decoded) = {
                //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.1
                //# If the first frame of the control stream is any other frame type, this
                //# MUST be treated as a connection error of type H3_MISSING_SETTINGS.
                if require_settings {
                    match FrameType::decode(&mut src.cursor()) {
                        Ok(FrameType::SETTINGS) => {}
                        Ok(_) => {
                            return Err(FrameStreamError::Proto(
                                FrameProtocolError::MissingSettings,
                            ))
                        }
                        Err(_) => return Ok(None),
                    }
                }
                let mut cur = src.cursor();
                let decoded = Frame::decode(&mut cur);
                (cur.position(), decoded)
            };

            match decoded {
                Err(frame::FrameError::UnknownFrame { ty: _ty, len }) => {
                    //= https://www.rfc-editor.org/rfc/rfc9114#section-4.1
                    //# Frames of unknown types (Section 9), including reserved frames
                    //# (Section 7.2.8) MAY be sent on a request or push stream before,
                    //# after, or interleaved with other frames described in this section.
                    //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.8
                    //# Endpoints MUST
                    //# NOT consider these frames to have any meaning upon receipt.
                    //= https://www.rfc-editor.org/rfc/rfc9114#section-10.5
                    //# An endpoint MAY treat activity that is suspicious as a connection
                    //# error of type H3_EXCESSIVE_LOAD, but false positives will result in
                    //# disrupting valid connections and requests.
                    if !shared.allow_ignored_frame(len) {
                        return Err(FrameStreamError::Proto(FrameProtocolError::ExcessiveLoad));
                    }

                    #[cfg(feature = "tracing")]
                    trace!("ignore unknown frame type {:#x}", _ty);

                    src.advance(pos);
                    self.expected = None;
                    self.skip_remaining = len;
                }
                Err(frame::FrameError::ExcessiveLoad) => {
                    return Err(FrameStreamError::Proto(FrameProtocolError::ExcessiveLoad));
                }
                Err(frame::FrameError::Incomplete(min)) => {
                    self.expected = Some(min);
                    return Ok(None);
                }
                Ok(frame) => {
                    src.advance(pos);
                    self.expected = None;
                    return Ok(Some(frame));
                }
                // -------------- Map the error Values --------------
                Err(frame::FrameError::InvalidStreamId(e)) => {
                    return Err(FrameStreamError::Proto(
                        FrameProtocolError::InvalidStreamId(e),
                    ));
                }
                Err(frame::FrameError::InvalidPushId(e)) => {
                    return Err(FrameStreamError::Proto(FrameProtocolError::InvalidPushId(
                        e,
                    )));
                }
                Err(frame::FrameError::Settings(e)) => {
                    return Err(FrameStreamError::Proto(FrameProtocolError::Settings(e)));
                }
                Err(frame::FrameError::UnsupportedFrame(ty)) => {
                    return Err(FrameStreamError::Proto(FrameProtocolError::ForbiddenFrame(
                        ty,
                    )));
                }
                Err(frame::FrameError::InvalidFrameValue) => {
                    return Err(FrameStreamError::Proto(
                        FrameProtocolError::InvalidFrameValue,
                    ));
                }
                Err(frame::FrameError::Malformed) => {
                    return Err(FrameStreamError::Proto(FrameProtocolError::Malformed));
                }
            }
        }
        Ok(None)
    }
}

#[derive(Debug)]
/// Errors that can occur while decoding frames
pub enum FrameStreamError {
    Proto(FrameProtocolError),
    Quic(StreamErrorIncoming),
    UnexpectedEnd,
}

#[derive(Debug, PartialEq)]
/// Protocol specific errors that can occur while decoding frames in a stream
pub enum FrameProtocolError {
    Malformed,
    ExcessiveLoad,
    MissingSettings,
    ForbiddenFrame(u64), // Known (http2) frames that should generate an error
    InvalidFrameValue,
    Settings(SettingsError),
    InvalidStreamId(InvalidStreamId),
    InvalidPushId(InvalidPushId),
}

#[cfg(test)]
mod tests {
    use super::*;

    use assert_matches::assert_matches;
    use bytes::{BufMut, Bytes, BytesMut};
    use futures_util::future::poll_fn;
    use std::{cell::Cell, collections::VecDeque, rc::Rc};

    use crate::proto::{coding::Encode, frame::FrameType, varint::VarInt};

    // Decoder

    fn decode<B: Buf>(
        decoder: &mut FrameDecoder,
        buf: &mut BufList<B>,
    ) -> Result<Option<Frame<PayloadLen>>, FrameStreamError> {
        decoder.decode(
            buf,
            &SharedState::default(),
            false,
            &mut 64,
            &mut (256 * 1024),
        )
    }

    #[test]
    fn one_frame() {
        let mut buf = BytesMut::with_capacity(16);
        Frame::headers(&b"salut"[..]).encode_with_payload(&mut buf);
        let mut buf = BufList::from(buf);

        let mut decoder = FrameDecoder::default();
        assert_matches!(decode(&mut decoder, &mut buf), Ok(Some(Frame::Headers(_))));
    }

    #[test]
    fn incomplete_frame() {
        let frame = Frame::headers(&b"salut"[..]);

        let mut buf = BytesMut::with_capacity(16);
        frame.encode(&mut buf);
        buf.truncate(buf.len() - 1);
        let mut buf = BufList::from(buf);

        let mut decoder = FrameDecoder::default();
        assert_matches!(decode(&mut decoder, &mut buf), Ok(None));
    }

    #[test]
    fn header_spread_multiple_buf() {
        let mut buf = BytesMut::with_capacity(16);
        Frame::headers(&b"salut"[..]).encode_with_payload(&mut buf);
        let mut buf_list = BufList::new();
        // Cut buffer between type and length
        buf_list.push(&buf[..1]);
        buf_list.push(&buf[1..]);

        let mut decoder = FrameDecoder::default();
        assert_matches!(
            decode(&mut decoder, &mut buf_list),
            Ok(Some(Frame::Headers(_)))
        );
    }

    #[test]
    fn varint_spread_multiple_buf() {
        let mut buf = BytesMut::with_capacity(16);
        Frame::headers("salut".repeat(1024)).encode_with_payload(&mut buf);

        let mut buf_list = BufList::new();
        // Cut buffer in the middle of length's varint
        buf_list.push(&buf[..2]);
        buf_list.push(&buf[2..]);

        let mut decoder = FrameDecoder::default();
        assert_matches!(
            decode(&mut decoder, &mut buf_list),
            Ok(Some(Frame::Headers(_)))
        );
    }

    #[test]
    fn two_frames_then_incomplete() {
        let mut buf = BytesMut::with_capacity(64);
        Frame::headers(&b"header"[..]).encode_with_payload(&mut buf);
        Frame::Data(&b"body"[..]).encode_with_payload(&mut buf);
        Frame::headers(&b"trailer"[..]).encode_with_payload(&mut buf);

        buf.truncate(buf.len() - 1);
        let mut buf = BufList::from(buf);

        let mut decoder = FrameDecoder::default();
        assert_matches!(decode(&mut decoder, &mut buf), Ok(Some(Frame::Headers(_))));
        assert_matches!(
            decode(&mut decoder, &mut buf),
            Ok(Some(Frame::Data(PayloadLen(4))))
        );
        assert_matches!(decode(&mut decoder, &mut buf), Ok(None));
    }

    // FrameStream

    macro_rules! assert_poll_matches {
        ($poll_fn:expr, $match:pat) => {
            assert_matches!(
                poll_fn($poll_fn).await,
                $match
            );
        };
        ($poll_fn:expr, $match:pat if $cond:expr ) => {
            assert_matches!(
                poll_fn($poll_fn).await,
                $match if $cond
            );
        }
    }

    #[tokio::test]
    async fn poll_full_request() {
        let mut recv = FakeRecv::default();
        let mut buf = BytesMut::with_capacity(64);

        Frame::headers(&b"header"[..]).encode_with_payload(&mut buf);
        Frame::Data(&b"body"[..]).encode_with_payload(&mut buf);
        Frame::headers(&b"trailer"[..]).encode_with_payload(&mut buf);
        recv.chunk(buf.freeze());

        let mut stream: FrameStream<_, ()> = FrameStream::new(BufRecvStream::new(recv));

        assert_poll_matches!(|cx| stream.poll_next(cx), Ok(Some(Frame::Headers(_))));
        assert_poll_matches!(
            |cx| stream.poll_next(cx),
            Ok(Some(Frame::Data(PayloadLen(4))))
        );
        assert_poll_matches!(
            |cx| to_bytes(stream.poll_data(cx)),
            Ok(Some(b)) if b.remaining() == 4
        );
        assert_poll_matches!(|cx| stream.poll_next(cx), Ok(Some(Frame::Headers(_))));
    }

    #[tokio::test]
    async fn poll_next_applies_backpressure_before_reading_more_chunks() {
        const CHUNK_COUNT: usize = 64;
        const FRAMES_PER_CHUNK: usize = 16;
        const FRAME_PAYLOAD_SIZE: usize = 1024;

        let mut encoded_chunk = BytesMut::new();
        let payload = Bytes::from(vec![0_u8; FRAME_PAYLOAD_SIZE]);
        for _ in 0..FRAMES_PER_CHUNK {
            Frame::headers(payload.clone()).encode_with_payload(&mut encoded_chunk);
        }
        let encoded_chunk = encoded_chunk.freeze();
        let max_buffered = encoded_chunk.len();

        let mut recv = FakeRecv::default();
        for _ in 0..CHUNK_COUNT {
            recv.chunk(encoded_chunk.clone());
        }
        let transport_polls = recv.poll_count.clone();

        let mut stream: FrameStream<_, ()> = FrameStream::new(BufRecvStream::new(recv));

        // Model a consumer that processes one frame per wake while the
        // transport can provide chunks containing many complete frames.
        for _ in 0..CHUNK_COUNT {
            assert_poll_matches!(|cx| stream.poll_next(cx), Ok(Some(Frame::Headers(_))));
        }

        let buffered = stream.stream.buf().remaining();
        assert!(
            buffered <= max_buffered,
            "frame buffering grew past one transport chunk: {buffered} > {max_buffered}"
        );
        assert_eq!(
            transport_polls.get(),
            CHUNK_COUNT.div_ceil(FRAMES_PER_CHUNK),
            "transport was polled while complete frames were still buffered"
        );
    }

    #[tokio::test]
    async fn poll_next_incomplete_frame() {
        let mut recv = FakeRecv::default();
        let mut buf = BytesMut::with_capacity(64);

        Frame::headers(&b"header"[..]).encode_with_payload(&mut buf);
        let mut buf = buf.freeze();
        recv.chunk(buf.split_to(buf.len() - 1));
        let mut stream: FrameStream<_, ()> = FrameStream::new(BufRecvStream::new(recv));

        assert_poll_matches!(
            |cx| stream.poll_next(cx),
            Err(FrameStreamError::UnexpectedEnd)
        );
    }

    #[tokio::test]
    #[should_panic(
        expected = "There is still data to read, please call poll_data() until it returns None"
    )]
    async fn poll_next_reamining_data() {
        let mut recv = FakeRecv::default();
        let mut buf = BytesMut::with_capacity(64);

        FrameType::DATA.encode(&mut buf);
        VarInt::from(4u32).encode(&mut buf);
        recv.chunk(buf.freeze());
        let mut stream: FrameStream<_, ()> = FrameStream::new(BufRecvStream::new(recv));

        assert_poll_matches!(
            |cx| stream.poll_next(cx),
            Ok(Some(Frame::Data(PayloadLen(4))))
        );

        // There is still data to consume, poll_next should panic
        let _ = poll_fn(|cx| stream.poll_next(cx)).await;
    }

    #[tokio::test]
    async fn poll_data_split() {
        let mut recv = FakeRecv::default();
        let poll_count = recv.poll_count.clone();
        let mut buf = BytesMut::with_capacity(64);

        // Body is split into two bufs
        Frame::Data(Bytes::from("body")).encode_with_payload(&mut buf);

        let mut buf = buf.freeze();
        recv.chunk(buf.split_to(buf.len() - 2));
        recv.chunk(buf);
        let mut stream: FrameStream<_, ()> = FrameStream::new(BufRecvStream::new(recv));

        // We get the total size of data about to be received
        assert_poll_matches!(
            |cx| stream.poll_next(cx),
            Ok(Some(Frame::Data(PayloadLen(4))))
        );

        // Then we get parts of body, chunked as they arrived
        assert_poll_matches!(
            |cx| to_bytes(stream.poll_data(cx)),
            Ok(Some(b)) if b.remaining() == 2
        );
        assert_eq!(poll_count.get(), 1);
        assert_poll_matches!(
            |cx| to_bytes(stream.poll_data(cx)),
            Ok(Some(b)) if b.remaining() == 2
        );
        assert_eq!(poll_count.get(), 2);
    }

    #[tokio::test]
    async fn poll_data_unexpected_end() {
        let mut recv = FakeRecv::default();
        let mut buf = BytesMut::with_capacity(64);

        // Truncated body
        FrameType::DATA.encode(&mut buf);
        VarInt::from(4u32).encode(&mut buf);
        buf.put_slice(&b"b"[..]);
        recv.chunk(buf.freeze());
        let mut stream: FrameStream<_, ()> = FrameStream::new(BufRecvStream::new(recv));

        assert_poll_matches!(
            |cx| stream.poll_next(cx),
            Ok(Some(Frame::Data(PayloadLen(4))))
        );
        assert_poll_matches!(
            |cx| to_bytes(stream.poll_data(cx)),
            Ok(Some(b)) if &*b == b"b"
        );
        assert_poll_matches!(
            |cx| to_bytes(stream.poll_data(cx)),
            Err(FrameStreamError::UnexpectedEnd)
        );
    }

    #[tokio::test]
    async fn poll_data_truncated_when_end_arrives_after_the_data() {
        let mut recv = FakeRecv::default();
        let mut buf = BytesMut::new();

        FrameType::DATA.encode(&mut buf);
        VarInt::from(4u32).encode(&mut buf);
        recv.chunk(buf.freeze());
        recv.chunk(Bytes::from_static(b"b"));
        let mut stream: FrameStream<_, ()> = FrameStream::new(BufRecvStream::new(recv));

        assert_poll_matches!(
            |cx| stream.poll_next(cx),
            Ok(Some(Frame::Data(PayloadLen(4))))
        );
        assert_poll_matches!(
            |cx| to_bytes(stream.poll_data(cx)),
            Ok(Some(b)) if b.remaining() == 1
        );
        assert_poll_matches!(
            |cx| to_bytes(stream.poll_data(cx)),
            Err(FrameStreamError::UnexpectedEnd)
        );
        assert_poll_matches!(
            |cx| stream.poll_next(cx),
            Err(FrameStreamError::UnexpectedEnd)
        );
    }

    #[tokio::test]
    async fn poll_webtransport_data_until_end() {
        let mut recv = FakeRecv::default();
        let mut buf = BytesMut::new();

        FrameType::WEBTRANSPORT_BI_STREAM.encode(&mut buf);
        VarInt::from(0u32).encode(&mut buf);
        buf.put_slice(b"b");
        recv.chunk(buf.freeze());
        let mut stream: FrameStream<_, ()> = FrameStream::new(BufRecvStream::new(recv));

        assert_poll_matches!(
            |cx| stream.poll_next(cx),
            Ok(Some(Frame::WebTransportStream(_)))
        );
        assert_poll_matches!(
            |cx| to_bytes(stream.poll_data(cx)),
            Ok(Some(b)) if b.remaining() == 1
        );
        assert_poll_matches!(|cx| to_bytes(stream.poll_data(cx)), Ok(None));
    }

    fn frame_header(ty: FrameType, len: u64) -> Bytes {
        use crate::proto::varint::BufMutExt as _;

        let mut header = BytesMut::new();
        ty.encode(&mut header);
        header.write_var(len);
        header.freeze()
    }

    #[test]
    fn oversized_frames_are_rejected_before_reading_payload() {
        for ty in [
            FrameType::HEADERS,
            FrameType::PUSH_PROMISE,
            FrameType::SETTINGS,
            FrameType::RESERVED,
        ] {
            let mut recv = FakeRecv::default();
            recv.chunk(frame_header(ty, (1 << 62) - 1));
            recv.chunk(Bytes::from_static(b"unread"));
            let reads = recv.poll_count.clone();
            let mut stream: FrameStream<_, ()> = FrameStream::new(BufRecvStream::new(recv));
            let mut cx = Context::from_waker(futures_util::task::noop_waker_ref());

            assert_matches!(
                stream.poll_next(&mut cx),
                Poll::Ready(Err(FrameStreamError::Proto(
                    FrameProtocolError::ExcessiveLoad
                )))
            );
            assert_eq!(reads.get(), 1);
        }
    }

    #[tokio::test]
    async fn incomplete_unknown_frame_is_drained_across_polls() {
        //= https://www.rfc-editor.org/rfc/rfc9114#section-7.1
        //= type=test
        //# When a stream terminates cleanly, if the last frame on the
        //# stream was truncated, this MUST be treated as a connection
        //# error of type H3_FRAME_ERROR.
        let mut recv = FakeRecv::default();
        recv.chunk(frame_header(FrameType::RESERVED, 8 << 20));
        let block = Bytes::from(vec![0; 1 << 20]);
        for _ in 0..4 {
            recv.chunk(block.clone());
        }
        let reads = recv.poll_count.clone();
        let mut stream: FrameStream<_, ()> = FrameStream::new(BufRecvStream::new(recv));

        let mut cx = Context::from_waker(futures_util::task::noop_waker_ref());
        assert_matches!(stream.poll_next(&mut cx), Poll::Pending);
        assert_eq!(reads.get(), 2);
        assert!(stream.stream.buf().remaining() < block.len());
        assert_matches!(
            poll_fn(|cx| stream.poll_next(cx)).await,
            Err(FrameStreamError::UnexpectedEnd)
        );
        assert!(!stream.stream.buf().has_remaining());
    }

    #[tokio::test]
    async fn empty_unknown_frames_yield_and_resume_at_the_next_frame() {
        let mut chunk = BytesMut::new();
        let empty_frame = frame_header(FrameType::RESERVED, 0);
        for _ in 0..128 {
            chunk.extend_from_slice(&empty_frame);
        }
        Frame::headers("headers").encode_with_payload(&mut chunk);
        let mut recv = FakeRecv::default();
        recv.chunk(chunk.freeze());
        let reads = recv.poll_count.clone();
        let mut stream: FrameStream<_, ()> = FrameStream::new(BufRecvStream::new(recv));

        let mut cx = Context::from_waker(futures_util::task::noop_waker_ref());
        assert_matches!(stream.poll_next(&mut cx), Poll::Pending);
        assert_matches!(
            poll_fn(|cx| stream.poll_next(cx)).await,
            Ok(Some(Frame::Headers(_)))
        );
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn unknown_frame_cannot_precede_settings() {
        //= https://www.rfc-editor.org/rfc/rfc9114#section-6.2.1
        //= type=test
        //# If the first frame of the control stream is any other frame type, this
        //# MUST be treated as a connection error of type H3_MISSING_SETTINGS.
        let mut recv = FakeRecv::default();
        recv.chunk(frame_header(FrameType::RESERVED, 6));
        recv.chunk(Bytes::from_static(b"unread"));
        let reads = recv.poll_count.clone();
        let mut stream: FrameStream<_, ()> = FrameStream::new(BufRecvStream::new(recv));
        let mut cx = Context::from_waker(futures_util::task::noop_waker_ref());

        assert_matches!(
            stream.poll_next_frame(&mut cx, true),
            Poll::Ready(Err(FrameStreamError::Proto(
                FrameProtocolError::MissingSettings
            )))
        );
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn unknown_frame_budget_is_shared_across_streams() {
        let shared = Arc::new(SharedState::default());
        let mut cx = Context::from_waker(futures_util::task::noop_waker_ref());
        let mut first = FakeRecv::default();
        first.chunk(frame_header(FrameType::RESERVED, 9 << 20));
        first.chunk(Bytes::from(vec![0; 1 << 20]));
        let mut first: FrameStream<_, ()> =
            FrameStream::with_shared(BufRecvStream::new(first), shared.clone());
        assert_matches!(first.poll_next(&mut cx), Poll::Pending);

        let mut second = FakeRecv::default();
        second.chunk(frame_header(FrameType::RESERVED, 9 << 20));
        let mut second: FrameStream<_, ()> =
            FrameStream::with_shared(BufRecvStream::new(second), shared);
        assert_matches!(
            second.poll_next(&mut cx),
            Poll::Ready(Err(FrameStreamError::Proto(
                FrameProtocolError::ExcessiveLoad
            )))
        );
    }

    #[tokio::test]
    async fn poll_data_ignores_unknown_frames() {
        use crate::proto::varint::BufMutExt as _;

        let mut recv = FakeRecv::default();
        let mut buf = BytesMut::with_capacity(64);

        // grease a lil
        crate::proto::frame::FrameType::grease().encode(&mut buf);
        buf.write_var(0);

        // grease with some data
        crate::proto::frame::FrameType::grease().encode(&mut buf);
        buf.write_var(6);
        buf.put_slice(b"grease");

        // Body
        Frame::Data(Bytes::from("body")).encode_with_payload(&mut buf);

        recv.chunk(buf.freeze());
        let mut stream: FrameStream<_, ()> = FrameStream::new(BufRecvStream::new(recv));

        assert_poll_matches!(
            |cx| stream.poll_next(cx),
            Ok(Some(Frame::Data(PayloadLen(4))))
        );
        assert_poll_matches!(
            |cx| to_bytes(stream.poll_data(cx)),
            Ok(Some(b)) if &*b == b"body"
        );
    }

    #[tokio::test]
    async fn poll_data_eos_but_buffered_data() {
        let mut recv = FakeRecv::default();
        let mut buf = BytesMut::with_capacity(64);

        FrameType::DATA.encode(&mut buf);
        VarInt::from(4u32).encode(&mut buf);
        buf.put_slice(&b"bo"[..]);
        recv.chunk(buf.clone().freeze());

        let mut stream: FrameStream<_, ()> = FrameStream::new(BufRecvStream::new(recv));

        assert_poll_matches!(
            |cx| stream.poll_next(cx),
            Ok(Some(Frame::Data(PayloadLen(4))))
        );

        buf.truncate(0);
        buf.put_slice(&b"dy"[..]);
        stream.stream.buf_mut().push_bytes(&mut buf.freeze());
        assert_poll_matches!(|cx| stream.try_recv(cx), Ok(true));

        assert_poll_matches!(
            |cx| to_bytes(stream.poll_data(cx)),
            Ok(Some(b)) if &*b == b"bo"
        );

        assert_poll_matches!(
            |cx| to_bytes(stream.poll_data(cx)),
            Ok(Some(b)) if &*b == b"dy"
        );
    }

    // Helpers

    #[derive(Default)]
    struct FakeRecv {
        chunks: VecDeque<Bytes>,
        poll_count: Rc<Cell<usize>>,
    }

    impl FakeRecv {
        fn chunk(&mut self, buf: Bytes) -> &mut Self {
            self.chunks.push_back(buf);
            self
        }
    }

    impl RecvStream for FakeRecv {
        type Buf = Bytes;

        fn poll_data(
            &mut self,
            _: &mut Context<'_>,
        ) -> Poll<Result<Option<Self::Buf>, StreamErrorIncoming>> {
            self.poll_count.set(self.poll_count.get() + 1);
            Poll::Ready(Ok(self.chunks.pop_front()))
        }

        fn stop_sending(&mut self, _: u64) {
            unimplemented!()
        }

        fn recv_id(&self) -> StreamId {
            unimplemented!()
        }
    }

    fn to_bytes(
        x: Poll<Result<Option<impl Buf>, FrameStreamError>>,
    ) -> Poll<Result<Option<Bytes>, FrameStreamError>> {
        x.map(|b| b.map(|b| b.map(|mut b| b.copy_to_bytes(b.remaining()))))
    }
}
