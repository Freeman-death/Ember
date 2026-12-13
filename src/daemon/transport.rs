//! Shared control-socket framing. Physical lines and reassembled responses
//! have separate byte budgets so neither end buffers an unbounded frame.

use super::protocol::{ErrorCode, ResponseEnvelope, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::io::{self, Write};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;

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
    if encoded.bytes.len() <= MAX_RESPONSE_LINE_BYTES {
        write_line(&mut *writer, &encoded.bytes).await?;
    } else {
        write_chunks(&mut *writer, v, id, &encoded.bytes).await?;
    }
    writer.flush().await?;
    Ok(accepted)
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
}
