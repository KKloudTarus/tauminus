// Copyright 2026 Tauminus contributors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Read custom-protocol bodies before Wry allocates a request. A host opting
//! into bounded IPC also supplies the JavaScript transport and wake receiver.

use std::{
  io::{self, Read},
  sync::OnceLock,
};

pub type BodyReader =
  fn(&http::request::Builder, &mut dyn Read, Option<usize>) -> io::Result<Vec<u8>>;
pub type Wake = fn(&str, &http::Uri);
static POLICY: OnceLock<(BodyReader, Wake)> = OnceLock::new();

/// Install once before constructing any webviews. All windows in the process
/// share the same limits, including child webviews with no application grants.
pub fn set_reader(reader: BodyReader, wake: Wake) {
  let _ = POLICY.set((reader, wake));
}

pub(crate) fn bounded_ipc() -> bool {
  POLICY.get().is_some()
}

// http::Uri accepts at most this many UTF-8 bytes. Enforce the same ceiling
// on platform storage before its contents become a Rust allocation.
pub(crate) const MAX_URI_BYTES: usize = (u16::MAX - 1) as usize;

#[cfg(target_os = "windows")]
// The Windows workaround replaces each `protocol://` with
// `https://protocol.`. Even a one-letter protocol grows from 4 to 10 bytes.
pub(crate) const MAX_MAPPED_URI_BYTES: usize = MAX_URI_BYTES * 3;

/// The caller supplies a readable, NUL-terminated native string. Read one
/// unit at a time so even a short allocation is never borrowed past its end.
#[cfg(any(gtk, target_os = "windows", test))]
unsafe fn terminated_len<T: Copy + Default + PartialEq>(
  ptr: *const T,
  limit: usize,
) -> Option<usize> {
  (0..=limit).find(|&i| unsafe { *ptr.add(i) == T::default() })
}

#[cfg(gtk)]
pub(crate) unsafe fn gtk_uri(ptr: *const std::ffi::c_char) -> Option<http::Uri> {
  if ptr.is_null() {
    return None;
  }
  let bytes = if bounded_ipc() {
    let len = unsafe { terminated_len(ptr, MAX_URI_BYTES) }?;
    unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) }
  } else {
    unsafe { std::ffi::CStr::from_ptr(ptr) }.to_bytes()
  };
  http::Uri::try_from(bytes).ok()
}

#[cfg(target_os = "windows")]
pub(crate) fn windows_uri(
  native: webview2_com::CoTaskMemPWSTR<'_>,
  limit: usize,
) -> Option<String> {
  if !bounded_ipc() {
    return Some(native.to_string());
  }
  let ptr = native.as_ref().as_pcwstr().as_ptr();
  if ptr.is_null() {
    return Some(String::new());
  }
  // WebView2 transfers a NUL-terminated UTF-16 allocation. The owner frees
  // it on every return path, including a refusal before conversion.
  unsafe { bounded_utf16_uri(ptr, limit) }
}

#[cfg(any(target_os = "windows", test))]
unsafe fn bounded_utf16_uri(ptr: *const u16, limit: usize) -> Option<String> {
  let len = unsafe { terminated_len(ptr, limit) }?;
  let units = unsafe { std::slice::from_raw_parts(ptr, len) };
  let utf8_len = char::decode_utf16(units.iter().copied())
    .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER).len_utf8())
    .sum::<usize>();
  (utf8_len <= limit).then(|| String::from_utf16_lossy(units))
}

#[cfg(target_vendor = "apple")]
pub(crate) fn apple_uri(native: &objc2_foundation::NSString) -> Option<String> {
  // length() counts UTF-16 units without converting. Only measure UTF-8
  // after bounding that work, and ask for the owned string last.
  if bounded_ipc() && (native.length() > MAX_URI_BYTES || native.len() > MAX_URI_BYTES) {
    return None;
  }
  Some(native.to_string())
}

pub(crate) fn wake(label: &str, uri: &http::Uri) {
  if let Some((_, wake)) = POLICY.get() {
    wake(label, uri);
  }
}

pub(crate) fn refused() -> http::Response<std::borrow::Cow<'static, [u8]>> {
  http::Response::builder()
    .status(http::StatusCode::PAYLOAD_TOO_LARGE)
    .header("Access-Control-Allow-Origin", "*")
    .header("Access-Control-Expose-Headers", "Tauri-Response")
    .header("Tauri-Response", "error")
    .header("Content-Type", "application/json")
    .body(std::borrow::Cow::Borrowed(
      br#"{"code":"invalid_argument","message":"Invalid or oversized IPC request"}"#.as_slice(),
    ))
    .unwrap()
}

// Check platform-owned header spans before converting them to Rust strings.
// Width is actual bytes on GTK and UTF-16 units on Windows and WKWebView.
#[derive(Default)]
pub(crate) struct Metadata {
  count: usize,
  units: usize,
}

impl Metadata {
  pub(crate) fn header(&mut self, key: usize, value: usize) -> io::Result<()> {
    if bounded_ipc() {
      self.count += 1;
      self.units = self.units.saturating_add(key).saturating_add(value);
      if self.count > 64 || self.units > 48 * 1024 {
        return Err(io::Error::new(
          io::ErrorKind::InvalidData,
          "request metadata exceeds its bound",
        ));
      }
    }
    Ok(())
  }
}

/// Adapt GInputStream, NSInputStream and IStream to the same fallible reader.
pub(crate) fn read(
  request: &http::request::Builder,
  known_size: Option<usize>,
  next: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> io::Result<Vec<u8>> {
  struct Stream<F>(F);
  impl<F: FnMut(&mut [u8]) -> io::Result<usize>> Read for Stream<F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
      (self.0)(buf)
    }
  }

  let mut stream = Stream(next);
  if let Some((reader, _)) = POLICY.get() {
    return reader(request, &mut stream, known_size);
  }
  let mut body = Vec::new();
  stream.read_to_end(&mut body)?;
  Ok(body)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[cfg(any(gtk, target_vendor = "apple", target_os = "windows"))]
  #[test]
  fn native_uri_adapter_preserves_the_last_accepted_url_and_refuses_one_more_byte() {
    set_reader(|_, _, _| Err(io::ErrorKind::Unsupported.into()), |_, _| {});
    #[cfg(gtk)]
    let read = |url: &str| {
      let native = std::ffi::CString::new(url).unwrap();
      unsafe { gtk_uri(native.as_ptr()) }.map(|uri| uri.to_string())
    };
    #[cfg(target_vendor = "apple")]
    let read = |url: &str| apple_uri(&objc2_foundation::NSString::from_str(url));
    #[cfg(target_os = "windows")]
    let read = |url: &str| windows_uri(webview2_com::CoTaskMemPWSTR::from(url), MAX_URI_BYTES);

    let mut url = String::from("ipc://localhost/");
    url.push_str(&"a".repeat(MAX_URI_BYTES - url.len()));
    assert_eq!(read(&url).as_deref(), Some(url.as_str()));
    url.push('b');
    assert!(read(&url).is_none());
  }

  #[test]
  fn native_uri_limit_matches_http_and_stops_at_the_terminator() {
    let mut uri = b"ipc://localhost/".to_vec();
    uri.resize(MAX_URI_BYTES, b'a');
    assert!(http::Uri::try_from(&uri[..]).is_ok());
    uri.push(0);
    assert_eq!(
      unsafe { terminated_len(uri.as_ptr(), MAX_URI_BYTES) },
      Some(MAX_URI_BYTES)
    );
    assert_eq!(
      unsafe { terminated_len(uri.as_ptr(), MAX_URI_BYTES - 1) },
      None
    );
    uri[MAX_URI_BYTES] = b'b';
    assert!(http::Uri::try_from(&uri[..]).is_err());
    assert_eq!(
      unsafe { terminated_len([0u8].as_ptr(), MAX_URI_BYTES) },
      Some(0)
    );
  }

  #[test]
  fn native_utf16_uri_checks_utf8_size_before_conversion() {
    let uri = "https://example.test/🦀";
    let native: Vec<u16> = uri.encode_utf16().chain([0]).collect();
    assert_eq!(
      unsafe { bounded_utf16_uri(native.as_ptr(), uri.len()) }.as_deref(),
      Some(uri)
    );
    assert_eq!(
      unsafe { bounded_utf16_uri(native.as_ptr(), uri.len() - 1) },
      None
    );
    assert_eq!(unsafe { bounded_utf16_uri(native.as_ptr(), 4) }, None);
  }

  #[cfg(target_os = "windows")]
  #[test]
  fn mapped_uri_limit_preserves_maximum_valid_canonical_paths() {
    let mut uri = String::from("a://localhost/");
    while uri.len() + "a://".len() <= MAX_URI_BYTES {
      uri.push_str("a://");
    }
    uri.push_str(&"x".repeat(MAX_URI_BYTES - uri.len()));
    assert!(uri.parse::<http::Uri>().is_ok());
    let mapped = crate::custom_protocol_workaround::apply_uri_work_around(&uri, "https", "a");
    let native: Vec<u16> = mapped.encode_utf16().chain([0]).collect();
    assert_eq!(
      unsafe { bounded_utf16_uri(native.as_ptr(), MAX_MAPPED_URI_BYTES) }.as_deref(),
      Some(mapped.as_str())
    );
    assert_eq!(
      crate::custom_protocol_workaround::revert_uri_work_around(&mapped, "https", "a"),
      uri
    );
  }
}
