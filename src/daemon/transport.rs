//! Shared control-socket framing. Physical lines and reassembled responses
//! have separate byte budgets so neither end buffers an unbounded frame.

use super::protocol::{ErrorCode, ResponseEnvelope, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;

/// Bound on publishing one logical frame on a control connection. A peer
/// that stops draining its socket must not pin a connection slot (or a
/// session forwarder) indefinitely.
pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Ceiling for the `EMBER_WRITE_TIMEOUT_MS` override. Without it a large
/// value would silently restore the unbounded write this bound exists to
/// remove.
pub(super) const MAX_WRITE_TIMEOUT: Duration = Duration::from_secs(60);

/// The effective write bound for one whole logical frame. `EMBER_WRITE_TIMEOUT_MS`
/// is an operational knob (the same shape as `EMBER_DAEMON_DRAIN_SECS`); it
/// defaults to [`WRITE_TIMEOUT`] and is clamped to `1 ms ..= MAX_WRITE_TIMEOUT`.
/// It bounds the transfer of a frame, not idle time between frames.
pub(super) fn write_timeout() -> Duration {
    static RESOLVED: OnceLock<Duration> = OnceLock::new();
    *RESOLVED.get_or_init(|| {
        std::env::var("EMBER_WRITE_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .map(|ms| Duration::from_millis(ms).clamp(Duration::from_millis(1), MAX_WRITE_TIMEOUT))
            .unwrap_or(WRITE_TIMEOUT)
    })
}

pub(super) const MAX_RESPONSE_LINE_BYTES: usize = 128 * 1024;
pub(super) const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
// A chunk can double when its already-encoded JSON is escaped again. The
// line still fits with a request ID of up to the 64 KiB request budget.
const CHUNK_BYTES: usize = 24 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LineError {
    Io,
    TooLarge,
    Unterminated,
}

pub(super) async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    limit: usize,
) -> Result<Option<Vec<u8>>, LineError> {
    let mut line = BoundedBytes::new(limit);
    loop {
        let bytes = reader.fill_buf().await.map_err(|_| LineError::Io)?;
        if bytes.is_empty() {
            return if line.bytes.is_empty() {
                Ok(None)
            } else {
                Err(LineError::Unterminated)
            };
        }
        let newline = bytes.iter().position(|byte| *byte == b'\n');
        let len = newline.unwrap_or(bytes.len());
        line.write_all(&bytes[..len])
            .map_err(|_| LineError::TooLarge)?;
        reader.consume(len + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(Some(line.bytes));
        }
    }
}

/// Encodes or collects bytes without reserving beyond the given budget.
struct BoundedBytes {
    bytes: Vec<u8>,
    limit: usize,
}

impl BoundedBytes {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }
}

impl Write for BoundedBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let len = self.bytes.len().saturating_add(bytes.len());
        if len > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "frame too large",
            ));
        }
        if len > self.bytes.capacity() {
            let capacity = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(len)
                .min(self.limit);
            self.bytes.reserve_exact(capacity - self.bytes.len());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ChunkKind {
    Chunk,
}

#[derive(Serialize, Deserialize)]
struct Chunk<'a> {
    v: u32,
    #[serde(borrow)]
    id: Cow<'a, str>,
    kind: ChunkKind,
    offset: usize,
    total: usize,
    #[serde(borrow)]
    data: Cow<'a, str>,
}

/// Write a complete logical response under one connection lock. A rejected
/// oversized response is replaced by a correlated error before any bytes
/// from the original response are sent.
pub(super) async fn write_response<W: AsyncWrite + Unpin>(
    writer: &Mutex<W>,
    frame: &ResponseEnvelope,
) -> io::Result<bool> {
    write_payload(writer, frame.v, &frame.id, frame).await
}

/// Write a complete logical response under one connection lock, unless
/// `stopped` is already set. The check happens while the connection lock
/// is held, so it is totally ordered with every other frame: once a
/// detach has set the flag, no forwarder frame can follow the
/// acknowledgement on the wire. Stopping cooperatively this way is what
/// keeps a logical frame from being cut in half.
pub(super) async fn write_response_unless_stopped<W: AsyncWrite + Unpin>(
    writer: &Mutex<W>,
    frame: &ResponseEnvelope,
    stopped: &AtomicBool,
) -> io::Result<Option<bool>> {
    write_payload_gated(writer, frame.v, &frame.id, frame, stopped).await
}

pub(super) async fn write_reply<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &Mutex<W>,
    id: &str,
    result: &T,
) -> io::Result<()> {
    #[derive(Serialize)]
    struct Reply<'a, T> {
        v: u32,
        id: &'a str,
        kind: &'static str,
        result: &'a T,
    }
    let reply = Reply {
        v: PROTOCOL_VERSION,
        id,
        kind: "reply",
        result,
    };
    require_sent(write_payload(writer, PROTOCOL_VERSION, id, &reply).await?)
}

pub(super) fn response_too_large(id: &str) -> ResponseEnvelope {
    ResponseEnvelope::error(
        id,
        ErrorCode::PayloadTooLarge,
        "response exceeds the maximum size",
    )
}

async fn write_payload<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &Mutex<W>,
    v: u32,
    id: &str,
    frame: &T,
) -> io::Result<bool> {
    write_payload_inner(writer, v, id, frame, None)
        .await
        .map(|sent| sent.unwrap_or(false))
}

async fn write_payload_gated<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &Mutex<W>,
    v: u32,
    id: &str,
    frame: &T,
    stopped: &AtomicBool,
) -> io::Result<Option<bool>> {
    write_payload_inner(writer, v, id, frame, Some(stopped)).await
}

/// Encode first, then publish the whole frame under the connection lock.
/// `None` means the connection had already been stopped, so not a single
/// byte of this frame went out.
async fn write_payload_inner<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &Mutex<W>,
    v: u32,
    id: &str,
    frame: &T,
    stopped: Option<&AtomicBool>,
) -> io::Result<Option<bool>> {
    write_payload_with(writer, v, id, frame, stopped, write_timeout()).await
}

/// Encode, then publish the whole frame under the connection lock within
/// `timeout`.
///
/// `Ok(None)` means the connection was already stopped, so not one byte of
/// this frame went out. Any error — including [`io::ErrorKind::TimedOut`] —
/// means the frame may be partly on the wire, so the write half is shut down
/// before returning: the peer sees EOF instead of a stream that silently
/// desynchronises, and no later frame can be appended to a partial line.
async fn write_payload_with<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &Mutex<W>,
    v: u32,
    id: &str,
    frame: &T,
    stopped: Option<&AtomicBool>,
    timeout: Duration,
) -> io::Result<Option<bool>> {
    let mut encoded = BoundedBytes::new(MAX_RESPONSE_BYTES);
    let accepted = match serde_json::to_writer(&mut encoded, frame) {
        Ok(()) => true,
        Err(err) if err.io_error_kind() == Some(io::ErrorKind::InvalidData) => {
            encoded.bytes.clear();
            serde_json::to_writer(&mut encoded, &response_too_large(id)).map_err(encode_error)?;
            false
        }
        Err(err) => return Err(encode_error(err)),
    };
    let mut writer = writer.lock().await;
    if stopped.is_some_and(|stop| stop.load(Ordering::SeqCst)) {
        return Ok(None);
    }
    let chunked = encoded.bytes.len() > MAX_RESPONSE_LINE_BYTES;
    if !chunked {
        // Frame and terminator travel as one write, so a partial write can
        // never be a complete line missing only its newline.
        encoded.bytes.push(b'\n');
    }
    let published = tokio::time::timeout(timeout, async {
        let written = if chunked {
            write_chunks(&mut *writer, v, id, &encoded.bytes).await
        } else {
            writer.write_all(&encoded.bytes).await
        };
        match written {
            Ok(()) => writer.flush().await,
            Err(err) => Err(err),
        }
    })
    .await;
    let outcome = match published {
        Ok(Ok(())) => Ok(Some(accepted)),
        Ok(Err(err)) => Err(err),
        Err(_elapsed) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "control write timed out",
        )),
    };
    if outcome.is_err() {
        // Fail closed: this frame may be truncated on the wire. The shutdown
        // flushes first, which is the very write that just timed out, so it
        // must be bounded as well - otherwise this task (and the lock) hangs
        // exactly like the write it is reacting to.
        let _ = tokio::time::timeout(timeout, writer.shutdown()).await;
    }
    outcome
}

/// On a command or attach path, close after publishing the typed error so
/// the connection cannot advance as if the original response was sent.
pub(super) async fn write_required_response<W: AsyncWrite + Unpin>(
    writer: &Mutex<W>,
    frame: &ResponseEnvelope,
) -> io::Result<()> {
    require_sent(write_response(writer, frame).await?)
}

fn require_sent(sent: bool) -> io::Result<()> {
    if sent {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "response too large",
        ))
    }
}

fn encode_error(_: serde_json::Error) -> io::Error {
    io::Error::other("encode response")
}

async fn write_line<W: AsyncWrite + Unpin>(writer: &mut W, bytes: &[u8]) -> io::Result<()> {
    writer.write_all(bytes).await?;
    writer.write_all(b"\n").await
}

async fn write_chunks<W: AsyncWrite + Unpin>(
    writer: &mut W,
    v: u32,
    id: &str,
    encoded: &[u8],
) -> io::Result<()> {
    let total = encoded.len();
    let mut remaining = std::str::from_utf8(encoded).map_err(io::Error::other)?;
    while !remaining.is_empty() {
        let mut end = remaining.len().min(CHUNK_BYTES);
        while !remaining.is_char_boundary(end) {
            end -= 1;
        }
        let chunk = Chunk {
            v,
            id: id.into(),
            kind: ChunkKind::Chunk,
            offset: total - remaining.len(),
            total,
            data: remaining[..end].into(),
        };
        let mut line = BoundedBytes::new(MAX_RESPONSE_LINE_BYTES);
        serde_json::to_writer(&mut line, &chunk).map_err(encode_error)?;
        write_line(writer, &line.bytes).await?;
        remaining = &remaining[end..];
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReadError {
    Transport,
    Protocol,
    Incompatible(u32),
}

pub(super) async fn read_response<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<ResponseEnvelope, ReadError> {
    let first = read_response_line(reader)
        .await?
        .ok_or(ReadError::Transport)?;
    if let Ok(frame) = serde_json::from_slice::<ResponseEnvelope>(&first) {
        return check_version(frame.v).map(|()| frame);
    }
    read_chunks(reader, &first).await
}

async fn read_response_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Vec<u8>>, ReadError> {
    read_line(reader, MAX_RESPONSE_LINE_BYTES)
        .await
        .map_err(|err| match err {
            LineError::Io => ReadError::Transport,
            LineError::TooLarge | LineError::Unterminated => ReadError::Protocol,
        })
}

fn check_version(v: u32) -> Result<(), ReadError> {
    if v == PROTOCOL_VERSION {
        Ok(())
    } else {
        Err(ReadError::Incompatible(v))
    }
}

async fn read_chunks<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    first: &[u8],
) -> Result<ResponseEnvelope, ReadError> {
    let first: Chunk<'_> = serde_json::from_slice(first).map_err(|_| ReadError::Protocol)?;
    check_version(first.v)?;
    if !(MAX_RESPONSE_LINE_BYTES + 1..=MAX_RESPONSE_BYTES).contains(&first.total) {
        return Err(ReadError::Protocol);
    }
    let mut full = BoundedBytes::new(first.total);
    append_chunk(&mut full, &first, &first)?;
    while full.bytes.len() < first.total {
        let line = read_response_line(reader)
            .await?
            .ok_or(ReadError::Protocol)?;
        let chunk: Chunk<'_> = serde_json::from_slice(&line).map_err(|_| ReadError::Protocol)?;
        append_chunk(&mut full, &first, &chunk)?;
    }
    let frame: ResponseEnvelope =
        serde_json::from_slice(&full.bytes).map_err(|_| ReadError::Protocol)?;
    if frame.id != first.id.as_ref() || frame.v != first.v {
        return Err(ReadError::Protocol);
    }
    Ok(frame)
}

fn append_chunk(
    full: &mut BoundedBytes,
    first: &Chunk<'_>,
    chunk: &Chunk<'_>,
) -> Result<(), ReadError> {
    if chunk.v != first.v
        || chunk.id != first.id
        || chunk.total != first.total
        || chunk.offset != full.bytes.len()
        || chunk.data.is_empty()
        || chunk.data.len() > CHUNK_BYTES
    {
        return Err(ReadError::Protocol);
    }
    full.write_all(chunk.data.as_bytes())
        .map_err(|_| ReadError::Protocol)
}

#[cfg(test)]
mod tests {
    use super::super::protocol::{Response, MAX_REQUEST_BYTES};
    use super::*;
    use tokio::io::BufReader;
    use tokio::sync::{oneshot, Notify};

    #[tokio::test]
    async fn line_limit_checks_terminator_before_accepting_or_growing() {
        for limit in [MAX_REQUEST_BYTES, MAX_RESPONSE_LINE_BYTES] {
            // Deliberately give fill_buf the whole input at once so the
            // first newline and overflow can arrive in the same buffer.
            let mut contents = vec![b'x'; limit];
            contents.push(b'\n');
            let mut exact: &[u8] = &contents;
            assert_eq!(
                read_line(&mut exact, limit).await.unwrap().unwrap().len(),
                limit
            );

            let mut unterminated = &contents[..limit];
            assert_eq!(
                read_line(&mut unterminated, limit).await,
                Err(LineError::Unterminated)
            );

            contents.insert(0, b'x');
            let mut too_long: &[u8] = &contents;
            assert_eq!(
                read_line(&mut too_long, limit).await,
                Err(LineError::TooLarge)
            );
            assert_eq!(too_long.len(), contents.len(), "overflow was not consumed");
        }
    }

    #[tokio::test]
    async fn chunked_reply_preserves_escaped_id_and_unicode_even_next_to_plain_reply() {
        let writer = Mutex::new(Vec::new());
        let reply = ResponseEnvelope::reply(
            "opaque \" ID ☃",
            serde_json::json!({"value": "\"\\☃\n".repeat(MAX_RESPONSE_LINE_BYTES / 4)}),
        );
        let small = ResponseEnvelope::reply("small", serde_json::json!({"ok": true}));
        assert!(write_response(&writer, &reply).await.unwrap());
        assert!(write_response(&writer, &small).await.unwrap());
        let bytes = writer.into_inner();
        assert!(bytes
            .split(|byte| *byte == b'\n')
            .all(|line| line.len() <= MAX_RESPONSE_LINE_BYTES));
        let mut reader = BufReader::new(bytes.as_slice());
        assert_eq!(read_response(&mut reader).await.unwrap(), reply);
        assert_eq!(read_response(&mut reader).await.unwrap(), small);
    }

    #[tokio::test]
    async fn incomplete_or_mismatched_chunk_sequence_cannot_supply_a_reply() {
        let writer = Mutex::new(Vec::new());
        let frame = ResponseEnvelope::reply(
            "large",
            serde_json::json!({"data": "x".repeat(MAX_RESPONSE_LINE_BYTES + 1)}),
        );
        assert!(write_response(&writer, &frame).await.unwrap());
        let bytes = writer.into_inner();
        let mut lines = bytes.split_inclusive(|byte| *byte == b'\n');
        let first = lines.next().unwrap();
        let mut prefix = first;
        assert_eq!(read_response(&mut prefix).await, Err(ReadError::Protocol));

        let mut second: Chunk<'_> = serde_json::from_slice(lines.next().unwrap()).unwrap();
        second.id = "another response".into();
        let mut altered = first.to_vec();
        serde_json::to_writer(&mut altered, &second).unwrap();
        altered.push(b'\n');
        assert_eq!(
            read_response(&mut altered.as_slice()).await,
            Err(ReadError::Protocol)
        );
    }

    #[tokio::test]
    async fn over_budget_response_yields_typed_error_without_partial_chunks() {
        let writer = Mutex::new(Vec::new());
        let frame = ResponseEnvelope::reply(
            "too-big",
            serde_json::json!({"data": "x".repeat(MAX_RESPONSE_BYTES)}),
        );
        assert!(!write_response(&writer, &frame).await.unwrap());
        let bytes = writer.into_inner();
        let mut reader = bytes.as_slice();
        let response = read_response(&mut reader).await.unwrap();
        assert_eq!(response.id, frame.id);
        assert!(matches!(
            response.body,
            Response::Error {
                code: ErrorCode::PayloadTooLarge,
                ..
            }
        ));
        assert!(reader.is_empty());
    }

    /// A detach stops the forwarder before it acknowledges. Two properties
    /// matter, and both are exercised here against a writer that suspends
    /// mid-frame:
    /// * the frame already in flight finishes whole, never cut in half
    ///   (which is what aborting the forwarder used to do);
    /// * a frame still queued when the stop arrived publishes nothing at
    ///   all, because the flag is re-checked under the connection lock.
    #[tokio::test]
    async fn stop_while_a_frame_is_on_the_wire_truncates_nothing() {
        use std::future::Future as _;
        use std::pin::Pin;
        use std::sync::{Arc as StdArc, Mutex as StdMutex};
        use std::task::{Context, Poll};

        /// Accepts a few bytes per poll and holds the first frame until the
        /// gate opens, so the test can act while it is genuinely in flight.
        struct Gated {
            written: StdArc<StdMutex<Vec<u8>>>,
            gate: Option<Pin<Box<oneshot::Receiver<()>>>>,
            started: StdArc<Notify>,
        }
        impl AsyncWrite for Gated {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                if let Some(gate) = self.gate.as_mut() {
                    match gate.as_mut().poll(cx) {
                        Poll::Ready(_) => self.gate = None,
                        Poll::Pending => {
                            self.started.notify_one();
                            return Poll::Pending;
                        }
                    }
                }
                // Short writes on purpose: the frame spans several polls.
                let n = buf.len().min(100);
                self.written.lock().unwrap().extend_from_slice(&buf[..n]);
                Poll::Ready(Ok(n))
            }
            fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        let written = StdArc::new(StdMutex::new(Vec::new()));
        let (open_gate, gate) = oneshot::channel();
        let started = StdArc::new(Notify::new());
        let writer = StdArc::new(Mutex::new(Gated {
            written: StdArc::clone(&written),
            gate: Some(Box::pin(gate)),
            started: StdArc::clone(&started),
        }));
        let stop = StdArc::new(AtomicBool::new(false));
        let in_flight =
            ResponseEnvelope::reply("event", serde_json::json!({"data": "x".repeat(2_000)}));
        let queued =
            ResponseEnvelope::reply("event", serde_json::json!({"data": "y".repeat(2_000)}));

        let first = {
            let writer = StdArc::clone(&writer);
            let stop = StdArc::clone(&stop);
            let frame = in_flight.clone();
            tokio::spawn(async move { write_response_unless_stopped(&writer, &frame, &stop).await })
        };
        started.notified().await; // mid-frame, connection lock held
        let second = {
            let writer = StdArc::clone(&writer);
            let stop = StdArc::clone(&stop);
            tokio::spawn(
                async move { write_response_unless_stopped(&writer, &queued, &stop).await },
            )
        };
        // The detach lands while the first frame is on the wire.
        stop.store(true, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let _ = open_gate.send(());

        assert_eq!(
            first.await.expect("join").expect("in-flight write"),
            Some(true),
            "the frame that was already on the wire must finish"
        );
        assert_eq!(
            second.await.expect("join").expect("queued write"),
            None,
            "a frame queued behind the stop must publish nothing"
        );
        let bytes = written.lock().unwrap().clone();
        assert_eq!(
            bytes.last(),
            Some(&b'\n'),
            "the frame was left unterminated"
        );
        let mut reader = BufReader::new(bytes.as_slice());
        assert_eq!(read_response(&mut reader).await.unwrap(), in_flight);
        assert!(
            reader.buffer().is_empty(),
            "a frame written after the stop reached the wire"
        );
    }

    /// A writer that accepts `budget` bytes and then never drains again.
    struct Stalled {
        written: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        shut_down: std::sync::Arc<std::sync::Mutex<bool>>,
        budget: usize,
        /// When set, the fail-closed shutdown's flush stalls too.
        stall_shutdown: bool,
    }
    impl Stalled {
        fn new(budget: usize) -> std::sync::Arc<Mutex<Self>> {
            Self::with_shutdown(budget, false)
        }
        fn with_shutdown(budget: usize, stall_shutdown: bool) -> std::sync::Arc<Mutex<Self>> {
            std::sync::Arc::new(Mutex::new(Stalled {
                written: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                shut_down: std::sync::Arc::new(std::sync::Mutex::new(false)),
                budget,
                stall_shutdown,
            }))
        }
    }
    impl AsyncWrite for Stalled {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            let me = self.get_mut();
            let n = buf.len().min(me.budget);
            if n == 0 {
                // The peer stopped draining: no wake-up will ever come.
                return std::task::Poll::Pending;
            }
            me.written.lock().unwrap().extend_from_slice(&buf[..n]);
            me.budget -= n;
            std::task::Poll::Ready(Ok(n))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            if self.stall_shutdown {
                // The flush inside shutdown() is the write that just timed out.
                return std::task::Poll::Pending;
            }
            *self.shut_down.lock().unwrap() = true;
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// A peer that never drains must not pin the connection: the write is
    /// bounded, reports a distinguishable `TimedOut`, and the write half is
    /// shut down so the peer sees EOF instead of a stream that later
    /// resynchronises onto a truncated line.
    #[tokio::test]
    async fn stalled_peer_times_out_and_closes_the_write_half() {
        let writer = Stalled::new(0);
        let frame = ResponseEnvelope::reply("event", serde_json::json!({"data": "x".repeat(500)}));
        let err = write_payload_with(
            &writer,
            PROTOCOL_VERSION,
            "event",
            &frame,
            None,
            Duration::from_millis(50),
        )
        .await
        .expect_err("a stalled peer must not be able to block a write forever");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(err.to_string(), "control write timed out");
        let guard = writer.lock().await;
        assert!(
            *guard.shut_down.lock().unwrap(),
            "a failed write must close the write half"
        );
        assert!(
            guard.written.lock().unwrap().is_empty(),
            "bytes reached the peer"
        );
    }

    /// A write that has already accepted part of the frame must not be
    /// allowed to continue onto the next frame: it times out, the partial
    /// prefix has no terminator, and the write half is closed.
    #[tokio::test]
    async fn partial_write_times_out_without_a_terminator() {
        let writer = Stalled::new(50);
        let frame =
            ResponseEnvelope::reply("event", serde_json::json!({"data": "x".repeat(4_000)}));
        let err = write_payload_with(
            &writer,
            PROTOCOL_VERSION,
            "event",
            &frame,
            None,
            Duration::from_millis(50),
        )
        .await
        .expect_err("a partial write must not be reported as success");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let guard = writer.lock().await;
        let written = guard.written.lock().unwrap().clone();
        assert_eq!(written.len(), 50, "unexpected prefix length");
        assert!(
            !written.contains(&b'\n'),
            "a truncated prefix must not carry a terminator"
        );
        assert!(
            *guard.shut_down.lock().unwrap(),
            "a partial write must close the write half"
        );
    }

    /// The fail-closed shutdown flushes what the timed-out write left behind,
    /// so with a peer that stalls that flush too it can never complete. It must
    /// still return: an unbounded shutdown would hold the writer lock and the
    /// task forever, which is exactly the hang the timeout exists to remove.
    #[tokio::test]
    async fn fail_closed_shutdown_is_bounded_when_the_flush_stalls() {
        let writer = Stalled::with_shutdown(0, true);
        let frame = ResponseEnvelope::reply("event", serde_json::json!({"data": "x".repeat(500)}));
        let started = std::time::Instant::now();
        let err = write_payload_with(
            &writer,
            PROTOCOL_VERSION,
            "event",
            &frame,
            None,
            Duration::from_millis(50),
        )
        .await
        .expect_err("a stalled peer must report a timeout");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the fail-closed shutdown was not bounded: {:?}",
            started.elapsed()
        );
    }
}
