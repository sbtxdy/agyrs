//! Bounded NDJSON and Content-Length framing for the bidirectional MCP JSON-RPC 2.0 peer.

use super::RpcError;
use std::io;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireFormat {
    Ndjson,
    ContentLength,
}

impl WireFormat {
    pub fn encode(self, mut json: String) -> String {
        match self {
            Self::Ndjson => {
                json.push('\n');
                json
            }
            Self::ContentLength => {
                use std::fmt::Write;
                let mut out = String::with_capacity(32 + json.len());
                let _ = write!(out, "Content-Length: {}\r\n\r\n{}", json.len(), json);
                out
            }
        }
    }
}

pub enum ReadFrame {
    Eof,
    Message(WireFormat),
    Invalid(WireFormat, RpcError),
}

fn too_large(format: WireFormat) -> ReadFrame {
    ReadFrame::Invalid(
        format,
        RpcError::invalid_request("JSON-RPC message exceeds maximum frame size (16 MiB)."),
    )
}

pub async fn read_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
) -> io::Result<ReadFrame> {
    match read_bounded_line(reader, buf, max).await? {
        BoundedLine::Eof => return Ok(ReadFrame::Eof),
        BoundedLine::TooLarge => return Ok(too_large(WireFormat::Ndjson)),
        BoundedLine::Line => {}
    }
    let header = buf.split(|b| *b == b':').next().unwrap_or_default();
    if ![b"Content-Length".as_slice(), b"Content-Type"]
        .iter()
        .any(|name| header.eq_ignore_ascii_case(name))
    {
        return Ok(ReadFrame::Message(WireFormat::Ndjson));
    }

    let format = WireFormat::ContentLength;
    let mut length = None;
    let mut valid = true;
    let mut header_bytes = 0usize;
    loop {
        header_bytes = header_bytes.saturating_add(buf.len());
        if header_bytes > 8192 || !buf.is_ascii() {
            valid = false;
        }
        let line = std::str::from_utf8(buf).unwrap_or("").trim();
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("Content-Length") {
                let value = value.trim();
                let parsed = value.parse::<u64>().ok();
                let usable = parsed.is_some() && value.bytes().all(|b| b.is_ascii_digit());
                valid &= length.is_none() && usable;
                // Duplicates invalidate the frame. Only a usable length may replace
                // the previous drain boundary, even if the duplicate overflows u64.
                if usable || length.is_none() {
                    length = parsed;
                }
            }
        } else if !line.is_empty() {
            valid = false;
        }
        buf.clear();
        match read_bounded_line(reader, buf, 8192).await? {
            BoundedLine::TooLarge => valid = false,
            BoundedLine::Eof => return Ok(ReadFrame::Eof),
            BoundedLine::Line if buf == b"\r\n" || buf == b"\n" => break,
            BoundedLine::Line => {}
        }
    }

    let Some(length) = length else {
        return Ok(ReadFrame::Invalid(
            format,
            RpcError::parse_error("Invalid Content-Length header."),
        ));
    };
    buf.clear();
    if !valid || length > max as u64 {
        // A partially drained body has no trustworthy next frame boundary. Close the
        // stream on timeout or short read instead of treating its tail as a request.
        let drained = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tokio::io::copy(&mut reader.take(length), &mut tokio::io::sink()),
        )
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "Invalid Content-Length body drain timed out",
            )
        })??;
        if drained != length {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("Truncated Content-Length body: received {drained} of {length} bytes"),
            ));
        }
        return Ok(if valid {
            too_large(format)
        } else {
            ReadFrame::Invalid(
                format,
                RpcError::parse_error("Invalid Content-Length header."),
            )
        });
    }
    buf.resize(length as usize, 0);
    reader.read_exact(buf).await?;
    Ok(ReadFrame::Message(format))
}

pub enum BoundedLine {
    Eof,
    Line,
    TooLarge,
}

pub enum ContentLengthFrame {
    Eof,
    Message(Vec<u8>),
    UnexpectedEof,
    InvalidHeader(String),
    TooLarge(usize),
}

pub async fn read_content_length_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
    max_header_bytes: usize,
) -> io::Result<ContentLengthFrame> {
    let mut content_length: Option<usize> = None;
    let mut header_buf = Vec::new();
    let mut saw_any_header = false;
    let mut total_header_bytes = 0usize;

    loop {
        header_buf.clear();
        match read_bounded_line(reader, &mut header_buf, max_header_bytes).await? {
            BoundedLine::Eof => {
                return Ok(if saw_any_header {
                    ContentLengthFrame::UnexpectedEof
                } else {
                    ContentLengthFrame::Eof
                });
            }
            BoundedLine::TooLarge => {
                return Ok(ContentLengthFrame::InvalidHeader(
                    "Header line exceeds maximum length".to_string(),
                ));
            }
            BoundedLine::Line => {}
        }
        saw_any_header = true;
        total_header_bytes = total_header_bytes.saturating_add(header_buf.len());
        if total_header_bytes > max_header_bytes {
            return Ok(ContentLengthFrame::InvalidHeader(
                "Total header block exceeds maximum length".to_string(),
            ));
        }
        let Ok(line) = std::str::from_utf8(&header_buf) else {
            return Ok(ContentLengthFrame::InvalidHeader(
                "Non-UTF-8 header line".to_string(),
            ));
        };
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((key, val)) = trimmed.split_once(':')
            && key.trim().eq_ignore_ascii_case("Content-Length")
        {
            if content_length.is_some() {
                return Ok(ContentLengthFrame::InvalidHeader(
                    "Duplicate Content-Length header".to_string(),
                ));
            }
            let Ok(len) = val.trim().parse::<usize>() else {
                return Ok(ContentLengthFrame::InvalidHeader(format!(
                    "Invalid Content-Length header: {val}"
                )));
            };
            content_length = Some(len);
        }
    }

    let Some(len) = content_length else {
        return Ok(ContentLengthFrame::InvalidHeader(
            "Missing Content-Length header".to_string(),
        ));
    };
    if len > max_bytes {
        return Ok(ContentLengthFrame::TooLarge(len));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    Ok(ContentLengthFrame::Message(body))
}

pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<BoundedLine> {
    let mut overflow = false;
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            return Ok(if overflow {
                BoundedLine::TooLarge
            } else if buf.is_empty() {
                BoundedLine::Eof
            } else {
                BoundedLine::Line
            });
        }
        let (take, found_nl) = match avail.iter().position(|&b| b == b'\n') {
            Some(idx) => (idx + 1, true),
            None => (avail.len(), false),
        };
        if !overflow {
            if buf.len().saturating_add(take) > max_bytes {
                overflow = true;
                buf.clear();
            } else {
                buf.extend_from_slice(&avail[..take]);
            }
        }
        reader.consume(take);
        if found_nl {
            return Ok(if overflow {
                BoundedLine::TooLarge
            } else {
                BoundedLine::Line
            });
        }
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, BufReader, ReadBuf};

    struct ChunkedCursor<'a> {
        data: &'a [u8],
        pos: usize,
        chunk_size: usize,
    }

    impl AsyncRead for ChunkedCursor<'_> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let rem = self.data.len().saturating_sub(self.pos);
            let n = rem.min(self.chunk_size.max(1)).min(buf.remaining());
            buf.put_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn framing_proptests_roundtrip_duplicate_and_oversized() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("build current-thread runtime");
        let mut runner = proptest::test_runner::TestRunner::default();

        // 1. Both NDJSON and Content-Length frames round-trip under arbitrary chunk splits.
        let payload_strategy = "[a-zA-Z0-9_ :,{}\\[\\]\"./-]{1,128}".prop_filter(
            "NDJSON payload must not spoof HTTP framing headers",
            |s| {
                let lower = s.trim_start().to_ascii_lowercase();
                !lower.starts_with("content-length:") && !lower.starts_with("content-type:")
            },
        );
        runner
            .run(
                &(payload_strategy, 1usize..=24usize, any::<bool>()),
                |(payload, chunk_size, use_cl)| {
                    let format = if use_cl {
                        WireFormat::ContentLength
                    } else {
                        WireFormat::Ndjson
                    };
                    let encoded = format.encode(payload.clone());
                    rt.block_on(async {
                        let mut reader = BufReader::new(ChunkedCursor {
                            data: encoded.as_bytes(),
                            pos: 0,
                            chunk_size,
                        });
                        let mut buf = Vec::new();
                        let got = read_frame(&mut reader, &mut buf, 1024).await.unwrap();
                        match got {
                            ReadFrame::Message(got_fmt) => {
                                prop_assert_eq!(got_fmt, format);
                                let actual = std::str::from_utf8(&buf).unwrap();
                                prop_assert_eq!(
                                    actual.trim_end_matches(['\r', '\n']),
                                    payload.as_str()
                                );
                            }
                            _ => prop_assert!(false, "expected valid frame"),
                        }
                        if use_cl {
                            let mut cl_reader = BufReader::new(ChunkedCursor {
                                data: encoded.as_bytes(),
                                pos: 0,
                                chunk_size,
                            });
                            let cl = read_content_length_frame(&mut cl_reader, 1024, 4096)
                                .await
                                .unwrap();
                            match cl {
                                ContentLengthFrame::Message(body) => {
                                    prop_assert_eq!(body, payload.as_bytes());
                                }
                                _ => prop_assert!(false, "expected valid Content-Length frame"),
                            }
                        }
                        Ok(())
                    })
                },
            )
            .expect("roundtrip framing proptest");

        // 2. Duplicate Content-Length headers are always rejected by both readers.
        runner
            .run(&(1usize..=64usize, 1usize..=64usize), |(len1, len2)| {
                let body = "x".repeat(len2);
                let wire =
                    format!("Content-Length: {len1}\r\nContent-Length: {len2}\r\n\r\n{body}");
                rt.block_on(async {
                    let mut r1 = BufReader::new(wire.as_bytes());
                    let mut buf = Vec::new();
                    let f1 = read_frame(&mut r1, &mut buf, 1024).await.unwrap();
                    prop_assert!(matches!(
                        f1,
                        ReadFrame::Invalid(WireFormat::ContentLength, _)
                    ));

                    let mut r2 = BufReader::new(wire.as_bytes());
                    let f2 = read_content_length_frame(&mut r2, 1024, 4096)
                        .await
                        .unwrap();
                    prop_assert!(matches!(f2, ContentLengthFrame::InvalidHeader(_)));
                    Ok(())
                })
            })
            .expect("duplicate Content-Length proptest");

        // 3. Oversized declared Content-Length is always rejected without OOM allocation.
        runner
            .run(&(1025usize..=10_000_000usize), |declared| {
                let wire = format!("Content-Length: {declared}\r\n\r\n");
                rt.block_on(async {
                    let mut r = BufReader::new(wire.as_bytes());
                    let got = read_content_length_frame(&mut r, 1024, 4096).await.unwrap();
                    match got {
                        ContentLengthFrame::TooLarge(n) => prop_assert_eq!(n, declared),
                        _ => prop_assert!(false, "expected TooLarge({declared})"),
                    }
                    Ok(())
                })
            })
            .expect("oversized Content-Length proptest");
    }
}
