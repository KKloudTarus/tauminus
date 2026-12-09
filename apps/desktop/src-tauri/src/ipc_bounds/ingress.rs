// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Limit the native stream before Wry collects it or Tauri constructs a JSON tree.
//! The decoded validator remains authoritative for escapes, types and field sizes.

use std::io::{self, Read};

use tauri::http::{header::CONTENT_TYPE, request::Builder};

use super::{
    MAX_ARRAY_ITEMS, MAX_JSON_DEPTH, max_raw_bytes, max_string_bytes, max_total_string_bytes,
};

const CHUNK: usize = 8192;

fn refused() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "IPC request exceeds its bound or is malformed",
    )
}

/// Count string bytes as they arrive, including escapes that straddle native
/// reads. Each UTF-16 surrogate pair represents four UTF-8 bytes.
#[derive(Clone, Copy, Default)]
struct Frame {
    array: bool,
    next_item: bool,
}

struct JsonScan {
    string: bool,
    escaped: bool,
    hex_left: u8,
    scalar: u16,
    string_bytes: usize,
    total_string_bytes: usize,
    depth: usize,
    frames: [Frame; MAX_JSON_DEPTH],
    items: usize,
    separators: usize,
}

impl Default for JsonScan {
    fn default() -> Self {
        Self {
            string: false,
            escaped: false,
            hex_left: 0,
            scalar: 0,
            string_bytes: 0,
            total_string_bytes: 0,
            depth: 0,
            frames: [Frame::default(); MAX_JSON_DEPTH],
            items: 0,
            separators: 0,
        }
    }
}

impl JsonScan {
    fn accept(&mut self, bytes: &[u8], string_limit: usize, total_limit: usize) -> io::Result<()> {
        for &byte in bytes {
            if self.string {
                let added = if self.hex_left != 0 {
                    let digit = char::from(byte).to_digit(16).ok_or_else(refused)?;
                    self.scalar =
                        (self.scalar << 4) | u16::try_from(digit).map_err(|_| refused())?;
                    self.hex_left -= 1;
                    if self.hex_left != 0 {
                        0
                    } else if (0xd800..=0xdfff).contains(&self.scalar) {
                        2
                    } else {
                        char::from_u32(u32::from(self.scalar))
                            .ok_or_else(refused)?
                            .len_utf8()
                    }
                } else if self.escaped {
                    self.escaped = false;
                    if byte == b'u' {
                        self.hex_left = 4;
                        self.scalar = 0;
                        0
                    } else {
                        1
                    }
                } else {
                    match byte {
                        b'"' => {
                            self.string = false;
                            0
                        }
                        b'\\' => {
                            self.escaped = true;
                            0
                        }
                        _ => 1,
                    }
                };
                self.string_bytes += added;
                self.total_string_bytes += added;
                if self.string_bytes > string_limit || self.total_string_bytes > total_limit {
                    return Err(refused());
                }
            } else {
                if let Some(frame) = self.depth.checked_sub(1).map(|i| &mut self.frames[i])
                    && frame.array
                    && frame.next_item
                    && !byte.is_ascii_whitespace()
                    && byte != b']'
                {
                    self.items += 1;
                    if self.items > MAX_ARRAY_ITEMS {
                        return Err(refused());
                    }
                    frame.next_item = false;
                }
                match byte {
                    b'"' => {
                        self.string = true;
                        self.string_bytes = 0;
                    }
                    b'{' | b'[' => {
                        let frame = self.frames.get_mut(self.depth).ok_or_else(refused)?;
                        *frame = Frame {
                            array: byte == b'[',
                            next_item: true,
                        };
                        self.depth += 1;
                    }
                    b'}' | b']' => self.depth = self.depth.checked_sub(1).ok_or_else(refused)?,
                    // Bound object members and numeric/empty collection elements before serde
                    // allocates each Value. Commas in strings have already been handled above.
                    b',' | b':' => {
                        if byte == b',' && self.depth != 0 {
                            self.frames[self.depth - 1].next_item = true;
                        }
                        self.separators += 1;
                        if self.separators > MAX_ARRAY_ITEMS * 4 {
                            return Err(refused());
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

pub(super) struct Body {
    raw: Vec<u8>,
    segments: Vec<Vec<u8>>,
    pub(super) len: usize,
    pub(super) limit: usize,
    json: bool,
    string_limit: usize,
    total_limit: usize,
    scan: JsonScan,
}

impl Body {
    pub(super) fn new(request: &Builder, known_size: Option<usize>) -> io::Result<Self> {
        let headers = request.headers_ref().ok_or_else(refused)?;
        if headers.len() > 64
            || headers
                .iter()
                .map(|(k, v)| k.as_str().len() + v.as_bytes().len())
                .sum::<usize>()
                > 48 * 1024
        {
            return Err(refused());
        }
        let uri = request.uri_ref().ok_or_else(refused)?;
        let content_type = request
            .headers_ref()
            .and_then(|headers| headers.get(CONTENT_TYPE))
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream");
        // Only the exact packaged IPC path can select a larger command budget.
        let command = if uri.scheme_str() == Some("ipc") {
            uri.path().strip_prefix('/').unwrap_or_default()
        } else {
            ""
        };
        let json = content_type == "application/json";
        let (string_limit, total_limit) =
            (max_string_bytes(command), max_total_string_bytes(command));
        // JSON.stringify can expand a decoded control byte to six wire bytes.
        // Leave separate room for bounded numeric arrays, delimiters and metadata.
        let limit = if uri.scheme_str() != Some("ipc") {
            0
        } else if json {
            total_limit * 6 + MAX_ARRAY_ITEMS * 32
        } else if content_type == "application/octet-stream" {
            max_raw_bytes(command)
        } else {
            0
        };
        if known_size.is_some_and(|n| n > limit) {
            return Err(refused());
        }
        Ok(Self {
            raw: Vec::new(),
            segments: Vec::new(),
            len: 0,
            limit,
            json,
            string_limit,
            total_limit,
            scan: JsonScan::default(),
        })
    }

    pub(super) fn push(&mut self, chunk: &[u8]) -> io::Result<()> {
        let size = self
            .len
            .checked_add(chunk.len())
            .filter(|&n| n <= self.limit)
            .ok_or_else(refused)?;
        if self.json {
            self.scan
                .accept(chunk, self.string_limit, self.total_limit)?;
            // Delay the one contiguous wire allocation until every JSON token
            // has been scanned. Even a mostly valid, oversized final string
            // can only allocate fixed-size segments while being read.
            let mut remaining = chunk;
            while !remaining.is_empty() {
                if self.segments.last().is_none_or(|part| part.len() == CHUNK) {
                    self.segments.push(Vec::with_capacity(CHUNK));
                }
                let part = self.segments.last_mut().ok_or_else(refused)?;
                let (next, rest) = remaining.split_at(remaining.len().min(CHUNK - part.len()));
                part.extend_from_slice(next);
                remaining = rest;
            }
        } else {
            if size > self.raw.capacity() {
                let capacity = self
                    .raw
                    .capacity()
                    .saturating_mul(2)
                    .max(size)
                    .min(self.limit);
                self.raw
                    .try_reserve_exact(capacity - self.len)
                    .map_err(io::Error::other)?;
            }
            self.raw.extend_from_slice(chunk);
        }
        self.len = size;
        Ok(())
    }

    pub(super) fn finish(mut self) -> io::Result<Vec<u8>> {
        if self.json {
            if self.scan.depth != 0 || self.scan.string {
                return Err(refused());
            }
            self.raw
                .try_reserve_exact(self.len)
                .map_err(io::Error::other)?;
            for piece in self.segments {
                self.raw.extend_from_slice(&piece);
            }
        }
        Ok(self.raw)
    }
}

/// Wry calls this before taking ownership of the native stream or `NSData`.
pub(crate) fn read_body(
    request: &Builder,
    reader: &mut dyn Read,
    known_size: Option<usize>,
) -> io::Result<Vec<u8>> {
    let mut body = Body::new(request, known_size)?;
    let mut buf = [0; CHUNK];
    loop {
        let want = (body.limit - body.len + 1).min(CHUNK);
        match reader.read(&mut buf[..want]) {
            Ok(0) => return body.finish(),
            Ok(n) if n <= want => body.push(&buf[..n])?,
            Ok(_) => return Err(refused()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};

    use tauri::http::Request;

    use super::*;
    use crate::ipc_bounds::{MAX_CLIPBOARD_STRING_BYTES, MAX_STRING_BYTES};

    struct Count<'a> {
        inner: &'a mut dyn Read,
        bytes: usize,
    }
    impl Read for Count<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.bytes += n;
            Ok(n)
        }
    }

    fn request(cmd: &str, mime: &str) -> Builder {
        Request::builder()
            .uri(format!("ipc://localhost/{cmd}"))
            .header(CONTENT_TYPE, mime)
    }

    #[test]
    fn reads_at_most_one_extra_byte_at_the_raw_boundary_and_propagates_errors() {
        let mut sample = Cursor::new(b"sample");
        assert!(
            read_body(
                &request("hosts_list", "application/octet-stream"),
                &mut sample,
                None
            )
            .is_err()
        );
        assert_eq!(sample.position(), 1);
        let mut empty = io::empty();
        assert!(
            read_body(
                &request("recording_save_checkpoints", "application/octet-stream"),
                &mut empty,
                Some(crate::recordings::MAX_CHECKPOINTS + 1)
            )
            .is_err()
        );
        struct Fail;
        impl Read for Fail {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }
        assert_eq!(
            read_body(
                &request("inspector_write", "application/octet-stream"),
                &mut Fail,
                None
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn wire_budget_counts_escaped_clipboard_text_and_raw_checkpoints() {
        let mut body =
            Body::new(&request("clipboard_write_text", "application/json"), None).unwrap();
        body.push(br#"{"text":""#).unwrap();
        // A number of escaped control characters legitimately exceed the decoded limit on wire.
        let escaped = br"\u0000".repeat(MAX_CLIPBOARD_STRING_BYTES / 6 + 1);
        for part in escaped.chunks(8129) {
            body.push(part).unwrap();
        }
        body.push(br#""}"#).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body.finish().unwrap()).unwrap();
        assert_eq!(parsed["text"].as_str().unwrap().len(), escaped.len() / 6);
        let mut raw = Body::new(
            &request("recording_save_checkpoints", "application/octet-stream"),
            Some(crate::recordings::MAX_CHECKPOINTS),
        )
        .unwrap();
        let piece = [b'r'; CHUNK];
        for _ in 0..crate::recordings::MAX_CHECKPOINTS / CHUNK {
            raw.push(&piece).unwrap();
        }
        assert_eq!(raw.len, crate::recordings::MAX_CHECKPOINTS);
        assert!(raw.raw.capacity() <= raw.limit);
        assert!(raw.push(b"x").is_err());
    }

    #[test]
    fn every_binding_stops_reading_a_ten_mib_literal_at_its_command_limit() {
        // Reuse the parsed bindings used by the invoke-handler suite, with a lazy
        // reader so the receiver never gets a preallocated ten-MiB test string.
        let commands = crate::ipc_tests::oversized_inputs::bound_commands();
        for (cmd, keys) in commands {
            let key = keys.first().map_or("unused", String::as_str);
            let header = format!(r#"{{"{key}":""#);
            let prefix = header.as_bytes();
            let mut input = Cursor::new(prefix)
                .chain(io::repeat(b'x').take(10 * 1024 * 1024))
                .chain(Cursor::new(br#""}"#));
            let request = request(&cmd, "application/json");
            let mut counted = Count {
                inner: &mut input,
                bytes: 0,
            };
            assert!(read_body(&request, &mut counted, None).is_err(), "{cmd}");
            assert!(
                counted.bytes <= prefix.len() + max_string_bytes(&cmd) + CHUNK,
                "{cmd}"
            );
        }
    }
    #[test]
    fn json_never_allocates_a_contiguous_body_for_an_oversized_string() {
        let mut body = Body::new(&request("hosts_list", "application/json"), None).unwrap();
        body.push(br#"{"sample":""#).unwrap();
        let bytes = [b'x'; CHUNK];
        for _ in 0..MAX_STRING_BYTES / CHUNK {
            body.push(&bytes).unwrap();
        }
        assert!(body.push(b"x").is_err());
        assert_eq!(body.raw.capacity(), 0);
        assert!(body.segments.iter().all(|part| part.capacity() <= CHUNK));
    }
}
