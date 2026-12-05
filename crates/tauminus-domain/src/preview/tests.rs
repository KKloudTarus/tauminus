// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

const PORT: u16 = 41_000;

fn policy() -> HeadPolicy {
    HeadPolicy {
        port: PORT,
        read_only: false,
    }
}

fn prod() -> HeadPolicy {
    HeadPolicy {
        port: PORT,
        read_only: true,
    }
}

fn get(host: &str) -> Vec<u8> {
    format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n").into_bytes()
}

fn request(method: &str, extra: &str) -> Vec<u8> {
    format!("{method} /x HTTP/1.1\r\nHost: 127.0.0.1:{PORT}\r\n{extra}\r\n").into_bytes()
}

fn refusal(head: &[u8], policy: HeadPolicy) -> Refusal {
    match judge_head(head, policy) {
        HeadVerdict::Refuse(r) => r,
        HeadVerdict::Pass(info) => panic!("passed as {info:?}"),
    }
}

fn status(head: &[u8]) -> Option<u16> {
    refusal(head, policy()).status
}

fn passes(head: &[u8], policy: HeadPolicy) -> HeadInfo {
    match judge_head(head, policy) {
        HeadVerdict::Pass(info) => info,
        HeadVerdict::Refuse(r) => panic!("refused: {r:?}"),
    }
}

#[test]
fn the_previews_own_host_passes_in_any_case() {
    let own = format!("127.0.0.1:{PORT}");
    let info = passes(&get(&own), policy());
    assert_eq!(
        info,
        HeadInfo {
            body: Body::None,
            upgrade: false
        }
    );
    passes(&get(&format!("  {own}\t")), policy());
    passes(&get(&own.to_uppercase()), policy());
}

#[test]
fn another_host_is_421_and_the_refused_value_is_kept_clean() {
    let r = refusal(&get("internal.example"), policy());
    assert_eq!((r.class, r.status), (RefusalClass::Host, Some(421)));
    assert_eq!(r.host.as_deref(), Some("internal.example"));
    for host in [
        "127.0.0.1",
        "localhost:41000",
        "127.0.0.2:41000",
        "127.0.0.1:41001",
        "[::1]:41000",
        "127.0.0.1:41000.evil.test",
        "127.0.0.1:41000@evil.test",
    ] {
        assert_eq!(status(&get(host)), Some(421), "{host}");
    }
    let long = "a\u{202e}b".repeat(60);
    let r = refusal(&get(&long), policy());
    let kept = r.host.unwrap();
    assert!(kept.len() <= 64 && !kept.contains('\u{202e}'), "{kept}");
}

#[test]
fn a_host_that_only_looks_like_the_previews_is_421() {
    // The match is exact apart from case and optional whitespace. An
    // address that resolves to 127.0.0.1 some other way is another Host.
    for host in [
        "127.0.0.1.:41000",
        "127.0.0.1:041000",
        "127.0.0.1:41000:1",
        "127.0.0.1:41000,evil.test",
        "127.0.0.1:41000 evil.test",
        "127.0.0.1:",
        "127.1:41000",
        "0x7f.0.0.1:41000",
        "0177.0.0.1:41000",
        "2130706433:41000",
        "[::ffff:127.0.0.1]:41000",
        "[::1]:41000",
        "[0:0:0:0:0:0:0:1]:41000",
        "localhost.:41000",
        "LOCALHOST:41000",
        "a@127.0.0.1:41000",
        "127.0.0.1:41000/",
        "",
    ] {
        let r = refusal(&get(host), policy());
        assert_eq!(
            (r.class, r.status),
            (RefusalClass::Host, Some(421)),
            "{host:?}"
        );
    }
    // The header name matches in any case, and a repeat is 400 whatever
    // the second value names.
    let lower = format!("GET / HTTP/1.1\r\nhOsT: 127.0.0.1:{PORT}\r\n\r\n");
    passes(lower.as_bytes(), policy());
    let mixed =
        format!("GET / HTTP/1.1\r\nhost: 127.0.0.1:{PORT}\r\nHOST: 127.0.0.1:{PORT}\r\n\r\n");
    assert_eq!(status(mixed.as_bytes()), Some(400));
    let split = format!("GET / HTTP/1.1\r\nHost: evil.test\r\nHost: 127.0.0.1:{PORT}\r\n\r\n");
    assert_eq!(status(split.as_bytes()), Some(400));
}

/// Every spelling of `folded` with each `-` kept or turned into `_`, in
/// lower, upper and title case.
fn spellings(folded: &str) -> Vec<String> {
    let dashes: Vec<usize> = folded.match_indices('-').map(|(i, _)| i).collect();
    let mut out = Vec::new();
    for mask in 0..(1_u32 << dashes.len()) {
        let mut name: Vec<char> = folded.chars().collect();
        for (bit, at) in dashes.iter().enumerate() {
            if mask >> bit & 1 == 1 {
                name[*at] = '_';
            }
        }
        let lower: String = name.iter().collect();
        let mut titled = String::new();
        for c in lower.chars() {
            if titled.is_empty() || titled.ends_with(['-', '_']) {
                titled.push(c.to_ascii_uppercase());
            } else {
                titled.push(c);
            }
        }
        out.extend([lower.clone(), lower.to_ascii_uppercase(), titled]);
    }
    out
}

#[test]
fn every_spelling_of_an_override_header_is_one_header() {
    for want in OVERRIDE_HEADERS {
        let want = std::str::from_utf8(want).unwrap();
        let all = spellings(want);
        assert!(all.len() >= 3, "{want}");
        for name in &all {
            // A prod host refuses the read that carries it, with writes
            // allowed it passes, and the fold names it an override.
            let head = request("GET", &format!("{name}: DELETE\r\n"));
            let r = refusal(&head, prod());
            assert_eq!(
                (r.class, r.status),
                (RefusalClass::ReadOnly, Some(405)),
                "{name}"
            );
            passes(&head, policy());
            assert_eq!(classify(name.as_bytes()), Some(Known::Override), "{name}");
        }
    }
    // The framing names fold the same way: the hyphen spelling is read, and
    // every underscore spelling is refused.
    for (want, known) in KNOWN {
        let want = std::str::from_utf8(want).unwrap();
        for name in spellings(want) {
            assert_eq!(classify(name.as_bytes()), Some(known), "{name}");
            let head = request("GET", &format!("{name}: 1\r\n"));
            if name.contains('_') {
                let r = refusal(&head, policy());
                assert_eq!(
                    (r.class, r.status),
                    (RefusalClass::Syntax, Some(400)),
                    "{name}"
                );
            }
        }
    }
    assert_eq!(classify(b"x-http-methods"), None);
    assert_eq!(classify(b"X_Request_Id"), None);
}

#[test]
fn an_underscore_spelling_of_a_watched_header_is_refused() {
    // CGI and Rack style parsers read `Content_Length` as `Content-Length`.
    // This check does not, so the head would be framed two ways.
    for name in [
        "Content_Length",
        "content_length",
        "Transfer_Encoding",
        "TRANSFER_ENCODING",
        "Sec_Fetch_Site",
    ] {
        let head = request("POST", &format!("{name}: 4\r\n"));
        let r = refusal(&head, policy());
        assert_eq!(
            (r.class, r.status),
            (RefusalClass::Syntax, Some(400)),
            "{name}"
        );
    }
    let smuggle = format!(
        "POST / HTTP/1.1\r\nHost: 127.0.0.1:{PORT}\r\nContent_Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n"
    );
    assert_eq!(status(smuggle.as_bytes()), Some(400));
    // Other names with an underscore are the page's own business.
    passes(&request("GET", "X_Request_Id: 7\r\n"), policy());
}

#[test]
fn a_missing_or_repeated_host_is_400() {
    assert_eq!(status(b"GET / HTTP/1.1\r\nAccept: */*\r\n\r\n"), Some(400));
    let two = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{PORT}\r\nHost: 127.0.0.1:{PORT}\r\n\r\n");
    assert_eq!(status(two.as_bytes()), Some(400));
}

#[test]
fn a_reply_is_fixed_short_and_names_nothing_of_the_request() {
    for code in [400, 403, 405, 421, 431, 501, 505] {
        let reply = reply_for(code);
        assert!(reply.len() <= 160, "{code}: {}", reply.len());
        let text = String::from_utf8(reply).unwrap();
        assert!(text.starts_with(&format!("HTTP/1.1 {code} ")));
        assert!(text.contains("Connection: close\r\n"));
    }
    assert!(
        String::from_utf8(reply_for(405))
            .unwrap()
            .contains("Allow: GET, HEAD, OPTIONS")
    );
}

#[test]
fn bytes_that_are_not_a_request_get_no_reply() {
    for head in [
        &b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x03\r\n\r\n"[..],
        b"\x05\x01\x00\r\n\r\n",
        b"\r\n\r\n",
    ] {
        let r = refusal(head, policy());
        assert_eq!(
            (r.class, r.status),
            (RefusalClass::NotHttp, None),
            "{head:?}"
        );
        assert_eq!(r.reply(), None);
    }
}

#[test]
fn syntax_that_two_parsers_could_read_differently_is_400() {
    let own = format!("Host: 127.0.0.1:{PORT}");
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "bare LF",
            format!("GET / HTTP/1.1\r\n{own}\nX: y\r\n\r\n").into_bytes(),
        ),
        (
            "NUL",
            format!("GET / HTTP/1.1\r\n{own}\r\nX: a\0b\r\n\r\n").into_bytes(),
        ),
        (
            "control",
            format!("GET / HTTP/1.1\r\n{own}\r\nX: a\u{1}b\r\n\r\n").into_bytes(),
        ),
        (
            "bare CR",
            format!("GET / HTTP/1.1\r\n{own}\r\nX: a\rb\r\n\r\n").into_bytes(),
        ),
        (
            "folding",
            format!("GET / HTTP/1.1\r\n{own}\r\nX: a\r\n b\r\n\r\n").into_bytes(),
        ),
        (
            "space before colon",
            format!("GET / HTTP/1.1\r\n{own}\r\nX : a\r\n\r\n").into_bytes(),
        ),
        (
            "name not a token",
            format!("GET / HTTP/1.1\r\n{own}\r\nX@y: a\r\n\r\n").into_bytes(),
        ),
        (
            "no colon",
            format!("GET / HTTP/1.1\r\n{own}\r\nnonsense\r\n\r\n").into_bytes(),
        ),
        (
            "absolute form",
            format!("GET http://evil.test/ HTTP/1.1\r\n{own}\r\n\r\n").into_bytes(),
        ),
        (
            "authority form",
            format!("GET evil.test:80 HTTP/1.1\r\n{own}\r\n\r\n").into_bytes(),
        ),
        (
            "two spaces",
            format!("GET  / HTTP/1.1\r\n{own}\r\n\r\n").into_bytes(),
        ),
        (
            "not http",
            format!("GET / FTP/1.1\r\n{own}\r\n\r\n").into_bytes(),
        ),
    ];
    for (name, head) in cases {
        let r = refusal(&head, policy());
        assert_eq!(r.status, Some(400), "{name}: {r:?}");
    }
}

#[test]
fn versions_methods_and_cross_site_are_refused_by_their_own_status() {
    let own = format!("Host: 127.0.0.1:{PORT}");
    for version in ["HTTP/1.0", "HTTP/2.0", "HTTP/0.9", "HTTP/3"] {
        let head = format!("GET / {version}\r\n{own}\r\n\r\n");
        assert_eq!(status(head.as_bytes()), Some(505), "{version}");
    }
    // The HTTP/2 preface.
    assert_eq!(status(b"PRI * HTTP/2.0\r\n\r\n"), Some(505));
    for method in ["CONNECT", "TRACE"] {
        let head = format!("{method} / HTTP/1.1\r\n{own}\r\n\r\n");
        assert_eq!(status(head.as_bytes()), Some(405), "{method}");
    }
    assert_eq!(
        status(&request("GET", "Sec-Fetch-Site: cross-site\r\n")),
        Some(403)
    );
    passes(&request("GET", "Sec-Fetch-Site: same-origin\r\n"), policy());
    passes(&request("GET", "Sec-Fetch-Site: none\r\n"), policy());
    passes(&request("GET", ""), policy());
}

#[test]
fn framing_headers_that_disagree_are_refused() {
    let both = request(
        "POST",
        "Content-Length: 4\r\nTransfer-Encoding: chunked\r\n",
    );
    assert_eq!(status(&both), Some(400));
    let twice = request("POST", "Content-Length: 4\r\nContent-Length: 4\r\n");
    assert_eq!(status(&twice), Some(400));
    for value in ["4a", "-1", "", "+4", "4 4", "99999999999999999999999"] {
        let head = request("POST", &format!("Content-Length: {value}\r\n"));
        assert_eq!(status(&head), Some(400), "{value:?}");
    }
    let gzip = request("POST", "Transfer-Encoding: gzip, chunked\r\n");
    assert_eq!(status(&gzip), Some(501));
    let two = request(
        "POST",
        "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
    );
    assert_eq!(status(&two), Some(400));
    assert_eq!(
        passes(&request("POST", "Content-Length: 12\r\n"), policy()).body,
        Body::Length(12)
    );
    assert_eq!(
        passes(&request("POST", "Content-Length: 0\r\n"), policy()).body,
        Body::None
    );
    assert_eq!(
        passes(&request("POST", "Transfer-Encoding: Chunked\r\n"), policy()).body,
        Body::Chunked
    );
}

#[test]
fn only_a_websocket_upgrade_without_a_body_passes() {
    let ws = request("GET", "Connection: Upgrade\r\nUpgrade: WebSocket\r\n");
    assert!(passes(&ws, policy()).upgrade);
    let h2c = request("GET", "Connection: Upgrade\r\nUpgrade: h2c\r\n");
    assert_eq!(status(&h2c), Some(501));
    let with_body = request("POST", "Upgrade: websocket\r\nContent-Length: 3\r\n");
    assert_eq!(status(&with_body), Some(501));
    let chunked = request(
        "POST",
        "Upgrade: websocket\r\nTransfer-Encoding: chunked\r\n",
    );
    assert_eq!(status(&chunked), Some(501));
}

#[test]
fn a_prod_host_without_writes_passes_reads_only_and_no_upgrade() {
    for method in ["GET", "HEAD", "OPTIONS"] {
        passes(&request(method, ""), prod());
    }
    for method in ["POST", "PUT", "PATCH", "DELETE"] {
        let r = refusal(&request(method, "Content-Length: 1\r\n"), prod());
        assert_eq!(
            (r.class, r.status),
            (RefusalClass::ReadOnly, Some(405)),
            "{method}"
        );
    }
    let ws = request("GET", "Connection: Upgrade\r\nUpgrade: websocket\r\n");
    assert_eq!(refusal(&ws, prod()).status, Some(405));
    assert!(passes(&ws, policy()).upgrade, "with Allow writes it passes");
}

#[test]
fn a_head_of_exactly_the_limit_passes_and_one_more_does_not() {
    let own = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{PORT}\r\nX: ");
    let pad = |total: usize| {
        let mut head = own.clone().into_bytes();
        head.resize(total - 4, b'a');
        head.extend_from_slice(b"\r\n\r\n");
        head
    };
    let at_limit = pad(MAX_HEAD);
    assert_eq!(at_limit.len(), 16_384);
    passes(&at_limit, policy());
    let over = pad(MAX_HEAD + 1);
    assert_eq!(over.len(), 16_385);
    assert_eq!(status(&over), Some(431));

    // Through the gate, fed in pieces, with no terminator in 16 384 bytes.
    let mut gate = HeadGate::new(policy());
    let mut long = own.into_bytes();
    long.resize(MAX_HEAD + 1, b'a');
    let mut stop = None;
    for piece in long.chunks(1000) {
        let fed = gate.feed(piece);
        assert!(fed.send.is_empty(), "nothing of an unfinished head goes on");
        stop = fed.stop;
        if stop.is_some() {
            break;
        }
    }
    let stop = stop.expect("a head that never ends is refused");
    assert_eq!(stop.class, Some(RefusalClass::TooLarge));
    assert_eq!(stop.reply, Some(reply_for(431)));
}

/// Collects what a fed input sends on, as bytes.
fn sent(input: &[u8], feed: &Feed) -> Vec<u8> {
    let mut bytes = Vec::new();
    for piece in &feed.send {
        match piece {
            Piece::Held(held) => bytes.extend_from_slice(held),
            Piece::Input(range) => bytes.extend_from_slice(&input[range.clone()]),
        }
    }
    bytes
}

#[test]
fn the_gate_sends_a_head_only_after_it_passed_and_keeps_the_rest_for_the_next() {
    let mut gate = HeadGate::new(policy());
    let first = get(&format!("127.0.0.1:{PORT}"));
    let (a, b) = first.split_at(10);
    let fed = gate.feed(a);
    assert!(
        fed.send.is_empty() && fed.stop.is_none(),
        "held until it ends"
    );
    let fed = gate.feed(b);
    assert_eq!(sent(b, &fed), first);
    assert!(fed.stop.is_none());
    assert!(gate.between_requests());
    assert_eq!(gate.requests(), 1);
}

#[test]
fn a_pipelined_second_request_with_a_bad_host_goes_without_a_reply() {
    let mut input = get(&format!("127.0.0.1:{PORT}"));
    let first_len = input.len();
    input.extend(get("internal.example"));
    let mut gate = HeadGate::new(policy());
    let fed = gate.feed(&input);
    assert_eq!(
        sent(&input, &fed),
        input[..first_len],
        "only the first reaches the host"
    );
    let stop = fed.stop.expect("the second is refused");
    assert_eq!(stop.class, Some(RefusalClass::Host));
    assert_eq!(
        stop.reply, None,
        "an inserted reply would corrupt the first answer"
    );
    assert_eq!(stop.host.as_deref(), Some("internal.example"));
}

#[test]
fn a_refused_first_request_gets_its_reply() {
    let input = get("internal.example");
    let mut gate = HeadGate::new(policy());
    let fed = gate.feed(&input);
    assert!(fed.send.is_empty(), "nothing reaches the host");
    assert_eq!(fed.stop.unwrap().reply, Some(reply_for(421)));
    // Nothing passes after a stop.
    assert_eq!(gate.feed(&input).send, vec![]);
}

#[test]
fn a_tls_hello_and_a_socks_greeting_close_with_no_reply() {
    for bytes in [
        &b"\x16\x03\x01\x00\xa5\x01\x00\x00\xa1\x03\x03"[..],
        b"\x05\x02\x00\x01",
    ] {
        let mut gate = HeadGate::new(policy());
        let fed = gate.feed(bytes);
        assert_eq!(fed.send, vec![]);
        let stop = fed.stop.expect("closed");
        assert_eq!(
            (stop.class, stop.reply),
            (Some(RefusalClass::NotHttp), None)
        );
    }
}

#[test]
fn a_body_by_length_is_counted_not_buffered_and_the_next_head_is_judged() {
    let mut gate = HeadGate::new(policy());
    let mut input = request("POST", "Content-Length: 10\r\n");
    let head_len = input.len();
    input.extend_from_slice(b"0123456789");
    input.extend(get("evil.test"));
    let fed = gate.feed(&input);
    assert_eq!(sent(&input, &fed).len(), head_len + 10);
    assert_eq!(fed.stop.unwrap().class, Some(RefusalClass::Host));
}

#[test]
fn a_chunked_body_is_followed_to_its_end_in_any_split() {
    let body = b"POST /x HTTP/1.1\r\nHost: 127.0.0.1:41000\r\nTransfer-Encoding: chunked\r\n\r\n\
5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\nTrailer: v\r\n\r\n";
    let next = get(&format!("127.0.0.1:{PORT}"));
    let mut all = body.to_vec();
    all.extend(&next);
    for step in [1, 2, 3, 7, 64, all.len()] {
        let mut gate = HeadGate::new(policy());
        let mut out = Vec::new();
        for piece in all.chunks(step) {
            let fed = gate.feed(piece);
            assert!(fed.stop.is_none(), "step {step}: {:?}", fed.stop);
            out.extend(sent(piece, &fed));
        }
        assert_eq!(out, all, "step {step}");
        assert_eq!(gate.requests(), 2, "step {step}");
        assert!(gate.between_requests(), "step {step}");
    }
}

#[test]
fn a_bad_head_after_a_chunked_body_is_still_judged() {
    let mut all = request("POST", "Transfer-Encoding: chunked\r\n");
    all.extend_from_slice(b"0\r\n\r\n");
    all.extend(get("evil.test"));
    let mut gate = HeadGate::new(policy());
    let fed = gate.feed(&all);
    assert_eq!(fed.stop.unwrap().class, Some(RefusalClass::Host));
}

#[test]
fn a_malformed_chunk_closes_the_connection() {
    let head = request("POST", "Transfer-Encoding: chunked\r\n");
    for tail in [
        &b"zz\r\n"[..],
        b"\r\n",
        b"5\nhello\r\n",
        b"5\r\nhelloXX",
        b"1;\x01\r\nx\r\n0\r\n\r\n",
        b"11111111111111111\r\n",
    ] {
        let mut all = head.clone();
        all.extend_from_slice(tail);
        let mut gate = HeadGate::new(policy());
        let fed = gate.feed(&all);
        let stop = fed
            .stop
            .unwrap_or_else(|| panic!("{tail:?} was not refused"));
        assert_eq!((stop.class, stop.reply), (None, None), "{tail:?}");
    }
    // A size line over 128 bytes.
    let mut all = head.clone();
    all.extend_from_slice(b"1;");
    all.extend(std::iter::repeat_n(b'a', 200));
    let mut gate = HeadGate::new(policy());
    assert!(gate.feed(&all).stop.is_some());
}

#[test]
fn a_gigabyte_upload_holds_no_more_than_the_head_buffer() {
    let mut gate = HeadGate::new(policy());
    let mut head = request("POST", "Transfer-Encoding: chunked\r\n");
    let piece = vec![b'x'; 64 * 1024];
    let mut chunk = format!("{:x}\r\n", piece.len()).into_bytes();
    chunk.extend_from_slice(&piece);
    chunk.extend_from_slice(b"\r\n");
    let fed = gate.feed(&head);
    assert!(fed.stop.is_none());
    head.clear();
    let chunks = (1usize << 30) / piece.len();
    for _ in 0..chunks {
        let fed = gate.feed(&chunk);
        assert!(fed.stop.is_none());
        assert_eq!(sent(&chunk, &fed).len(), chunk.len());
    }
    let fed = gate.feed(b"0\r\n\r\n");
    assert!(fed.stop.is_none());
    assert!(gate.between_requests());
    assert!(
        gate.held.capacity() <= 2 * MAX_HEAD,
        "held {} bytes of buffer",
        gate.held.capacity()
    );
}

#[test]
fn a_length_body_of_a_gigabyte_passes_as_ranges() {
    let mut gate = HeadGate::new(policy());
    let head = request("PUT", "Content-Length: 1073741824\r\n");
    assert!(gate.feed(&head).stop.is_none());
    let block = vec![0u8; 1 << 20];
    for _ in 0..1024 {
        let fed = gate.feed(&block);
        assert_eq!(fed.send, vec![Piece::Input(0..block.len())]);
    }
    assert!(gate.between_requests());
}

#[test]
fn an_upgrade_followed_by_a_pipelined_request_closes() {
    let mut all = request("GET", "Connection: Upgrade\r\nUpgrade: websocket\r\n");
    let upgrade_len = all.len();
    all.extend(get(&format!("127.0.0.1:{PORT}")));
    let mut gate = HeadGate::new(policy());
    let fed = gate.feed(&all);
    assert_eq!(sent(&all, &fed), all[..upgrade_len]);
    let stop = fed.stop.expect("closed");
    assert_eq!((stop.class, stop.reply), (None, None));
}

#[test]
fn client_bytes_before_the_first_reply_to_an_upgrade_close() {
    let head = request("GET", "Upgrade: websocket\r\n");
    let mut gate = HeadGate::new(policy());
    assert!(gate.feed(&head).stop.is_none());
    assert!(gate.feed(b"\x81\x00").stop.is_some());
}

#[test]
fn a_granted_upgrade_relays_both_ways_even_when_the_reply_arrives_in_pieces() {
    let head = request("GET", "Upgrade: websocket\r\n");
    let mut gate = HeadGate::new(policy());
    assert!(gate.feed(&head).stop.is_none());
    assert_eq!(gate.upstream(b"HTTP/1.1"), Reply::Pass);
    assert!(!gate.upgraded());
    assert_eq!(gate.upstream(b" 101 Switching\r\n\r\n"), Reply::Pass);
    assert!(gate.upgraded());
    let frames = [1u8, 2, 3, 4];
    let fed = gate.feed(&frames);
    assert_eq!(fed.send, vec![Piece::Input(0..4)]);
    assert!(fed.stop.is_none());
}

#[test]
fn an_upgrade_the_host_did_not_grant_accepts_no_client_bytes() {
    let head = request("GET", "Upgrade: websocket\r\n");
    let mut gate = HeadGate::new(policy());
    assert!(gate.feed(&head).stop.is_none());
    assert_eq!(
        gate.upstream(b"HTTP/1.1 400 Bad Request\r\n\r\n"),
        Reply::Pass
    );
    assert!(!gate.upgraded());
    assert!(gate.feed(b"\x81\x00").stop.is_some());
}

#[test]
fn a_tls_record_answering_a_plain_request_is_named_and_dropped() {
    for first in [
        &b"\x15\x03\x01\x00\x02\x02\x28"[..],
        b"\x16\x03\x03\x00\x30",
        b"\x15",
    ] {
        let mut gate = HeadGate::new(policy());
        assert!(gate.feed(&get(&format!("127.0.0.1:{PORT}"))).stop.is_none());
        assert_eq!(gate.upstream(first), Reply::Tls);
        assert!(gate.feed(b"x").stop.is_some(), "nothing more passes");
    }
    let mut gate = HeadGate::new(policy());
    assert_eq!(gate.upstream(b"HTTP/1.1 200 OK\r\n"), Reply::Pass);
    // Only the first bytes of a connection are judged.
    assert_eq!(gate.upstream(b"\x16\x03\x03"), Reply::Pass);
}

#[test]
fn a_lookup_failure_is_dns_and_every_other_cause_is_the_service() {
    for text in [
        "failed to lookup address information: Name or service not known",
        "Temporary failure in name resolution",
        "nodename nor servname provided, or not known",
        "No such host is known. (os error 11001)",
    ] {
        assert_eq!(
            PreviewFailure::from_connect(text),
            PreviewFailure::DnsError,
            "{text}"
        );
    }
    for text in [
        "Connection refused (os error 111)",
        "timed out",
        "connect failed",
        "",
    ] {
        assert!(
            matches!(
                PreviewFailure::from_connect(text),
                PreviewFailure::ServiceNotResponding(_)
            ),
            "{text}"
        );
    }
}

#[test]
fn only_the_previews_own_origin_is_navigable() {
    let ok = [
        "about:blank",
        "http://127.0.0.1:41000",
        "http://127.0.0.1:41000/",
        "http://127.0.0.1:41000/a/b?c=d#e",
        "http://127.0.0.1:41000?x",
    ];
    for url in ok {
        assert!(allow_navigation(PORT, url), "{url}");
    }
    let blocked = [
        "http://127.0.0.1:41001/",
        "http://127.0.0.1:410001/",
        "http://127.0.0.1/",
        "http://127.0.0.1.evil.test:41000/",
        "http://127.0.0.1:41000@evil.test/",
        "http://user:pw@127.0.0.1:41000/",
        "http://localhost:41000/",
        "http://[::1]:41000/",
        "http://0.0.0.0:41000/",
        "http://internal.example/",
        "https://127.0.0.1:41000/",
        "HTTP://127.0.0.1:41000/",
        "http://127.0.0.1:41000\\@evil.test/",
        "file:///etc/passwd",
        "data:text/html,x",
        "blob:http://127.0.0.1:41000/x",
        "javascript:alert(1)",
        "ipc://localhost/session_open",
        "asset://localhost/x",
        "tauri://localhost/",
        "http://tauri.localhost/",
        "http://localhost:1420/",
        "",
    ];
    for url in blocked {
        assert!(!allow_navigation(PORT, url), "{url}");
    }
}

#[test]
fn a_typed_address_becomes_a_path_or_is_outside() {
    let to = |text: &str| address_path(PORT, "svc.internal", 3000, text);
    assert_eq!(to("/app?x=1").as_deref(), Ok("/app?x=1"));
    assert_eq!(to("http://127.0.0.1:41000/a#b").as_deref(), Ok("/a#b"));
    assert_eq!(to("http://127.0.0.1:41000").as_deref(), Ok("/"));
    assert_eq!(to("http://svc.internal:3000/docs").as_deref(), Ok("/docs"));
    assert_eq!(to("http://svc.internal:3000?q=1").as_deref(), Ok("/?q=1"));
    for text in [
        "http://internal.example/",
        "https://svc.internal:3000/",
        "http://svc.internal:30001/",
        "http://127.0.0.1:41000@evil.test/",
        "http://localhost:41000/",
        "file:///etc/passwd",
        "evil.test",
        "",
    ] {
        assert_eq!(to(text), Err(NavigationError::Outside), "{text:?}");
    }
    for text in ["//evil.test/x", "/a b", "/a\nb", "/a\\b"] {
        assert!(to(text).is_err(), "{text:?}");
    }
    let long = format!("/{}", "a".repeat(MAX_PATH));
    assert_eq!(to(&long), Err(NavigationError::BadPath));
}

#[test]
fn a_reported_url_is_clean_and_short() {
    let long = format!("http://x/\u{202e}{}\u{0}", "é".repeat(300));
    let shown = report_url(&long);
    assert!(shown.len() <= 200);
    assert!(!shown.contains('\u{202e}') && !shown.contains('\0'));
}

#[test]
fn a_reported_url_keeps_scheme_host_port_and_path_only() {
    for (url, shown) in [
        (
            "http://localhost:3000/a/b?token=s3cret#frag",
            "http://localhost:3000/a/b",
        ),
        ("http://x/?a=1", "http://x/"),
        ("http://x#frag", "http://x"),
        ("http://user:pw@host:80/p", "http://host:80/p"),
        ("http://user@host/p?q", "http://host/p"),
        ("https://a@b@host/p", "https://host/p"),
        // An `@` after the authority is part of the path.
        ("http://host/p@q", "http://host/p@q"),
        ("tauri://localhost/", "tauri://localhost/"),
        ("file:///etc/passwd", "file:///etc/passwd"),
        ("about:blank", "about:blank"),
        ("", ""),
    ] {
        assert_eq!(report_url(url), shown, "{url}");
    }
}

#[test]
fn a_huge_url_is_bounded_in_what_it_is_scanned_and_what_it_is_copied() {
    let started = std::time::Instant::now();
    // 1 MiB with no terminator: the authority end is not found within the
    // scan cap, so no prefix of it is shown.
    let blob = "a".repeat(1 << 20);
    assert_eq!(report_url(&format!("http://{blob}")), "[omitted]");
    assert_eq!(report_url(&format!("data:{blob}")), "[omitted]");
    assert_eq!(report_url(&blob), "[omitted]");
    assert_eq!(report_url(&format!("//{blob}")), "[omitted]");
    // 8 MiB of multibyte text after a path: cut at a char boundary.
    let data = format!(
        "data:text/html,{}{}",
        "x".repeat(184),
        "é".repeat(4_000_000)
    );
    let shown = report_url(&data);
    assert!(shown.len() <= MAX_REPORTED && shown.starts_with("data:text/html,xxx"));
    // A query that starts after the cut is never looked at.
    let late = format!("http://x/{}?secret=1", "p".repeat(300));
    assert_eq!(report_url(&late), format!("http://x/{}", "p".repeat(191)));
    // Generous: it is O(8 KiB), the bound only catches a scan of the whole.
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}

#[test]
fn userinfo_is_dropped_whatever_its_length_and_whatever_the_display_limit() {
    // Userinfo of 1 to 9000 bytes, around the limit and past the scan cap.
    for len in [
        1, 150, 198, 199, 200, 201, 202, 250, 1000, 8000, 8189, 8190, 9000,
    ] {
        let secret = "Q9".repeat(len).chars().take(len).collect::<String>();
        let url = format!("http://{secret}@host.test:8080/p/a-t-h?x=1#f");
        let shown = report_url(&url);
        assert!(shown.len() <= MAX_REPORTED, "{len}");
        assert!(!shown.contains("Q9Q9"), "{len}: {shown}");
        if len + "http://@host.test:8080/p/a-t-h".len() < MAX_SCAN {
            assert_eq!(shown, "http://host.test:8080/p/a-t-h", "{len}");
        } else {
            // Not found within the cap: nothing of the authority is shown.
            assert_eq!(shown, "[omitted]", "{len}");
        }
    }
}

#[test]
fn an_at_sign_is_userinfo_only_inside_the_authority() {
    for (url, shown) in [
        // In the path, the query or the fragment: not userinfo.
        ("http://host/p@q", "http://host/p@q"),
        ("http://host/a@b@c", "http://host/a@b@c"),
        ("http://host?u=a@b", "http://host"),
        ("http://host#a@b", "http://host"),
        // Several in the authority: through the last one.
        ("http://a@b@c@host/p", "http://host/p"),
        ("http://u:p@w@host:1/p", "http://host:1/p"),
        // Encoded: not a delimiter, shown as is.
        ("http://a%40b/p", "http://a%40b/p"),
        ("http://a%40b@host/p", "http://host/p"),
        // A backslash ends the authority, as the engine reads it: the `@`
        // after it is path.
        ("http://good\\@evil/p", "http://good\\@evil/p"),
        ("http://u@good\\p@q", "http://good\\p@q"),
        // IPv6 literal hosts, with and without userinfo.
        ("http://[::1]:3000/x", "http://[::1]:3000/x"),
        (
            "http://u:p@[2001:db8::1]:80/x?q",
            "http://[2001:db8::1]:80/x",
        ),
        // Empty userinfo and an empty host.
        ("http://@host/p", "http://host/p"),
        ("http://u@/p", "http:///p"),
        // No authority: data, javascript, about, no scheme, scheme-relative.
        ("data:text/html,<a>x@y</a>", "data:text/html,<a>x@y</a>"),
        ("javascript:alert(1)//@x", "javascript:alert(1)//@x"),
        ("about:blank", "about:blank"),
        ("/just/a/path?q=1", "/just/a/path"),
        ("host:3000/x", "host:3000/x"),
        ("user:pw@host/x", "host/x"),
        ("//u:pw@host/x", "//host/x"),
        ("mailto:a@b.test", "b.test"),
    ] {
        assert_eq!(report_url(url), shown, "{url}");
    }
}

#[test]
fn a_multibyte_char_at_the_cut_is_cut_whole() {
    // The 200 byte mark falls inside a 2 byte, a 3 byte and a 4 byte char.
    for ch in ["é", "€", "😀"] {
        for pad in 0..4 {
            let path = format!("{}{}", "p".repeat(190 + pad), ch.repeat(40));
            let shown = report_url(&format!("http://h/{path}"));
            assert!(shown.len() <= MAX_REPORTED, "{ch} {pad}");
            assert!(shown.is_char_boundary(shown.len()));
            assert!(shown.starts_with("http://h/ppp"));
        }
    }
    // The same inside the host, after userinfo.
    let shown = report_url(&format!("http://u@{}/x", "€".repeat(200)));
    assert!(shown.len() <= MAX_REPORTED && shown.starts_with("http://€"));
}

/// xorshift64 for the generated inputs, so a failure replays from its seed.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(n).unwrap()).unwrap()
    }
}

#[test]
fn no_four_character_piece_of_a_userinfo_ever_reaches_the_report() {
    // The userinfo is drawn from an alphabet the rest of the URL never
    // uses, so a hit is the secret and not an accident. It sits at every
    // kind of place: after a scheme, after `//`, at the start, with
    // padding before it, with a long host, a long path and a long query.
    const SECRET: &[u8] = b"QXZ0189WKJV";
    let mut dice = Dice(0x9e37_79b9_7f4a_7c15);
    for case in 0..4000 {
        let len = [1, 4, 5, 50, 195, 199, 200, 201, 260, 3000, 8200][dice.below(11)];
        let secret: String = (0..len)
            .map(|_| char::from(SECRET[dice.below(SECRET.len())]))
            .collect();
        let before = ["http://", "https://", "//", "", "x-app+v1://", "ws://"][dice.below(6)];
        // A host and a path that may be long, and a tail with a query.
        let host = "h".repeat([1, 20, 190, 400][dice.below(4)]);
        let path = "/".to_owned() + &"p".repeat([0, 10, 190, 400][dice.below(4)]);
        let tail = ["", "?q=1", "#f", "?q=1#f"][dice.below(4)];
        let url = format!("{before}{secret}@{host}:80{path}{tail}");
        let shown = report_url(&url);
        assert!(shown.len() <= MAX_REPORTED, "case {case}");
        for at in 0..secret.len().saturating_sub(3) {
            assert!(
                !shown.contains(&secret[at..at + 4]),
                "case {case}: {} bytes of userinfo, {} shown: {shown}",
                secret.len(),
                shown.len()
            );
        }
        // The same with a `user:pw` that has a colon in it.
        let colon = format!(
            "{before}{}:{}@{host}/x",
            &secret[..len / 2],
            &secret[len / 2..]
        );
        let shown = report_url(&colon);
        for at in 0..secret.len().saturating_sub(3) {
            assert!(
                !shown.contains(&secret[at..at + 4]),
                "case {case} colon: {shown}"
            );
        }
    }
}

/// `text` with a tab, newline or carriage return put in front of some of its
/// characters: the whitespace the engine's parser removes.
fn sprinkle(text: &str, dice: &mut Dice) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if dice.below(7) == 0 {
            out.push(['\t', '\n', '\r'][dice.below(3)]);
        }
        out.push(ch);
    }
    out
}

#[test]
fn a_url_is_normalized_as_the_engine_does_and_redacted_or_omitted() {
    for (url, shown) in [
        ("  https://u:p@h/", "https://h/"),
        ("\u{9}https://u:p@h/", "https://h/"),
        ("\u{a}https://u:p@h/", "https://h/"),
        ("\u{0}https://u:p@h/", "https://h/"),
        ("\u{1}\u{1f} https://u:p@h/", "https://h/"),
        ("\u{d}\u{a}\u{9} https://u:p@h/", "https://h/"),
        ("https://u:p@h/  \u{a}", "https://h/"),
        ("https://u:p@h/\u{9}", "https://h/"),
        ("ht\u{9}tps://u:p@h/", "https://h/"),
        ("https://us\u{a}er:pw@h/", "https://h/"),
        ("https://u:p\u{d}@h/", "https://h/"),
        ("https://u:p@h\u{9}/x?t=1#f", "https://h/x"),
        (" http://h:80/p?q", "http://h:80/p"),
        ("ht\u{0}tps://u:p@h/", "[omitted]"),
        ("ht tps://u:p@h/", "[omitted]"),
        ("(https://u:p@h/", "[omitted]"),
        ("1http://u:p@h/", "[omitted]"),
        ("foo@bar", "[omitted]"),
        ("/a@b", "[omitted]"),
        ("user:pw@host/x", "host/x"),
        (" user:pw@host/x", "host/x"),
        ("https:u:p@h/x", "h/x"),
        ("https:/u:p@h/x", "https:/h/x"),
        ("https:\\\\u:p@h/x", "https:\\\\h/x"),
        ("https:////u:p@h/x", "https:////h/x"),
        ("https:/ /u:p@h", "[omitted]"),
        ("\\\\u:p@h/x", "\\\\h/x"),
        ("/\\u:p@h/x", "/\\h/x"),
        ("//u:p@h/x", "//h/x"),
        ("just/a/path?q=1", "just/a/path"),
        ("host.test:80/x", "host.test:80/x"),
        ("   ", ""),
        ("", ""),
    ] {
        assert_eq!(report_url(url), shown, "{url:?}");
    }
}

#[test]
fn a_scheme_of_any_length_is_read_and_a_budget_overrun_omits_everything() {
    // 33, 64 and 200 characters, with credentials, plain and after blanks.
    for len in [1, 32, 33, 64, 200, 4000] {
        let scheme = "a".repeat(len);
        for lead in ["", " ", "\t\n"] {
            let shown = report_url(&format!("{lead}{scheme}://u:p@h/x?t=1"));
            assert_eq!(
                shown,
                cut(&format!("{scheme}://h/x"), MAX_REPORTED),
                "{len}"
            );
        }
    }
    // The authority end past the 8 KiB budget, after blanks or not.
    for lead in ["", " ", "\t\n\r"] {
        let host = "h".repeat(9000);
        for url in [
            format!("{lead}https://u:p@{host}/x"),
            format!("{lead}https:u:p@{host}/x"),
            format!("{lead}//u:p@{host}/x"),
            format!("{lead}{host}"),
            format!("{lead}{}https://u:p@{host}", "	".repeat(4000)),
        ] {
            assert_eq!(report_url(&url), "[omitted]", "{} bytes", url.len());
        }
    }
    // An input that is all blanks to the budget has no authority end in it.
    assert_eq!(report_url(&" ".repeat(1 << 20)), "[omitted]");
}

#[test]
fn the_reported_url_never_holds_a_piece_of_a_userinfo_whatever_surrounds_it() {
    // The secret is drawn from an alphabet that nothing else in the URL
    // uses. Blanks and controls come before it, tabs, newlines and
    // carriage returns come inside the scheme and inside the secret, and
    // the URL takes every form the engine reads an authority from.
    const SECRET: &[u8] = b"QXZ0189WKJV";
    const LEADS: [&str; 9] = [
        "",
        " ",
        "\t",
        "\n",
        "\r\n",
        "\u{0}",
        "\u{1}\u{1f} ",
        "  \t\n ",
        "\u{b}\u{c}",
    ];
    let mut dice = Dice(0x2545_f491_4f6c_dd1d);
    for case in 0..4000 {
        let len = [1, 4, 5, 50, 195, 199, 200, 201, 300][dice.below(9)];
        let secret: String = (0..len)
            .map(|_| char::from(SECRET[dice.below(SECRET.len())]))
            .collect();
        let scheme = "abcdefghijklmnop"
            .chars()
            .cycle()
            .skip(dice.below(16))
            .take([1, 5, 32, 33, 64, 200][dice.below(6)])
            .collect::<String>();
        let (scheme, secret_in) = (sprinkle(&scheme, &mut dice), sprinkle(&secret, &mut dice));
        let lead = LEADS[dice.below(LEADS.len())];
        let trail = ["", " ", "\n", "\t \r"][dice.below(4)];
        let host = "h".repeat([1, 20, 190][dice.below(3)]);
        let form = match dice.below(8) {
            0 => format!("{scheme}://{secret_in}@{host}/x?q=1#f"),
            1 => format!("{scheme}:{secret_in}@{host}/x"),
            2 => format!("{scheme}:/\\{secret_in}@{host}"),
            3 => format!("//{secret_in}@{host}/x"),
            4 => format!("\\\\{secret_in}@{host}/x"),
            5 => format!("{scheme}:////{secret_in}:{secret_in}@{host}/x"),
            6 => format!("{secret_in}@{host}/x"),
            _ => format!("{scheme}://{secret_in}:{secret_in}@{host}"),
        };
        let shown = report_url(&format!("{lead}{form}{trail}"));
        assert!(shown.len() <= MAX_REPORTED, "case {case}");
        for at in 0..secret.len().saturating_sub(3) {
            assert!(
                !shown.contains(&secret[at..at + 4]),
                "case {case}: {lead:?}{form:?} gave {shown:?}"
            );
        }
    }
}

#[test]
fn only_this_origins_own_requests_and_address_bar_loads_pass() {
    for site in ["same-site", "cross-site", "Same-Site"] {
        let head = request("GET", &format!("Sec-Fetch-Site: {site}\r\n"));
        assert_eq!(status(&head), Some(403), "{site}");
    }
    let own = format!("Origin: http://127.0.0.1:{PORT}\r\n");
    passes(
        &request("POST", &format!("{own}Content-Length: 1\r\n")),
        policy(),
    );
    passes(
        &request("GET", &format!("{own}Sec-Fetch-Site: same-origin\r\n")),
        policy(),
    );
    for origin in [
        "null",
        "http://127.0.0.1:41001",
        "http://localhost:41000",
        "https://127.0.0.1:41000",
        "http://internal.example",
        "",
    ] {
        let head = request("GET", &format!("Origin: {origin}\r\n"));
        assert_eq!(status(&head), Some(403), "{origin:?}");
    }
    let two = request("GET", &format!("{own}{own}"));
    assert_eq!(status(&two), Some(403));
    // A WebSocket handshake from another preview's page.
    let ws = request(
        "GET",
        "Upgrade: websocket\r\nOrigin: http://127.0.0.1:41001\r\nSec-Fetch-Site: same-site\r\n",
    );
    assert_eq!(status(&ws), Some(403));
    let own_ws = request("GET", &format!("Upgrade: websocket\r\n{own}"));
    assert!(passes(&own_ws, policy()).upgrade);
}

#[test]
fn a_prod_host_refuses_a_read_that_carries_a_write() {
    let refused = |head: Vec<u8>| {
        let r = refusal(&head, prod());
        assert_eq!((r.class, r.status), (RefusalClass::ReadOnly, Some(405)));
    };
    refused(request("GET", "Content-Length: 3\r\n"));
    refused(request("OPTIONS", "Transfer-Encoding: chunked\r\n"));
    for name in [
        "X-HTTP-Method-Override",
        "x-method-override",
        "X-Http-Method",
        "X_HTTP_Method_Override",
        "x_method_override",
    ] {
        refused(request("GET", &format!("{name}: DELETE\r\n")));
    }
    for query in ["/x?_method=DELETE", "/x?a=1&_METHOD=put", "/x?_method"] {
        let head = format!("GET {query} HTTP/1.1\r\nHost: 127.0.0.1:{PORT}\r\n\r\n");
        refused(head.into_bytes());
    }
    // Plain reads and similar names still pass.
    passes(&request("GET", "Content-Length: 0\r\n"), prod());
    let head = format!("GET /x?a=_method&b=1 HTTP/1.1\r\nHost: 127.0.0.1:{PORT}\r\n\r\n");
    passes(head.as_bytes(), prod());
    // With writes allowed, none of it is refused.
    passes(
        &request("GET", "X-HTTP-Method-Override: DELETE\r\n"),
        policy(),
    );
}

#[test]
fn a_prod_host_reads_query_keys_as_a_framework_would_and_fails_closed() {
    let read = |query: &str| {
        format!("GET /x?{query} HTTP/1.1\r\nHost: 127.0.0.1:{PORT}\r\n\r\n").into_bytes()
    };
    // Every spelling of `_method` is an override.
    for query in [
        "_method=DELETE",
        "_METHOD=DELETE",
        "_Method=put",
        "%5Fmethod=DELETE",
        "%5fMETHOD=DELETE",
        "_%6Dethod=DELETE",
        "%5F%6d%65%74%68%6F%64=DELETE",
        "a=1&%5Fmethod",
        "a=1&_m%65thod=x#frag",
        // Decoded twice by a framework.
        "%255Fmethod=DELETE",
        "%25255Fmethod=DELETE",
    ] {
        let r = refusal(&read(query), prod());
        assert_eq!(r.class, RefusalClass::ReadOnly, "{query}");
    }
    // Keys that cannot be decoded safely are refused, not guessed.
    for query in [
        "%=1", "%4=1", "%zz=1", "a%=1", "%ff%fe=1", "%C3=1", "%255=1",
    ] {
        let r = refusal(&read(query), prod());
        assert_eq!(r.class, RefusalClass::ReadOnly, "{query}");
    }
    // Normal keys pass, including ones that look close.
    for query in [
        "a=1",
        "q=%5Fmethod",
        "method=1",
        "my_method=1",
        "_methods=1",
        "x+y=1&z=%20",
        "name=caf%C3%A9",
        "%C3%A9=1",
        "",
    ] {
        passes(&read(query), prod());
    }
    // With writes allowed none of it is refused.
    passes(&read("%5Fmethod=DELETE"), policy());
}

/// A chunked request with `trailers` after the last chunk, then a second
/// request that must still be judged.
fn with_trailers(trailers: &[u8]) -> Vec<u8> {
    let mut all = request("POST", "Transfer-Encoding: chunked\r\n");
    all.extend_from_slice(b"3\r\nabc\r\n0\r\n");
    all.extend_from_slice(trailers);
    all.extend(get(&format!("127.0.0.1:{PORT}")));
    all
}

/// Whether a gate is still open after some input, or why it closed.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    Open,
    Closed(Option<RefusalClass>),
}

/// What a gate did with `pieces`: the bytes it sent and whether it closed.
fn outcome(pieces: &[&[u8]]) -> (Vec<u8>, Ended) {
    let mut gate = HeadGate::new(policy());
    let mut out = Vec::new();
    for piece in pieces {
        let fed = gate.feed(piece);
        out.extend(sent(piece, &fed));
        if let Some(stop) = fed.stop {
            return (out, Ended::Closed(stop.class));
        }
    }
    (out, Ended::Open)
}

#[test]
fn trailers_split_at_every_byte_give_the_outcome_of_one_feed() {
    let streams: Vec<Vec<u8>> = vec![
        with_trailers(b"\r\n"),
        with_trailers(b"X-Sum: abc\r\n\r\n"),
        with_trailers(b"X-A: 1\r\nX-B: 2\r\n\r\n"),
        // Refused ones: a bare LF, a control byte, a lone CR, a framing name.
        with_trailers(b"X-A: 1\nX-B: 2\r\n\r\n"),
        with_trailers(b"X-A: a\x01b\r\n\r\n"),
        with_trailers(b"X-A: a\rb\r\n\r\n"),
        with_trailers(b"Host: evil.test\r\n\r\n"),
        with_trailers(b"X-A: 1\r\nContent_Length: 5\r\n\r\n"),
    ];
    for stream in &streams {
        let whole = outcome(&[stream]);
        for at in 0..=stream.len() {
            let (a, b) = stream.split_at(at);
            assert_eq!(outcome(&[a, b]), whole, "split at {at}");
        }
        let bytes: Vec<&[u8]> = stream.chunks(1).collect();
        assert_eq!(outcome(&bytes), whole, "one byte at a time");
    }
    // The good ones go through whole and the refused ones stop.
    assert_eq!(outcome(&[&streams[1]]).1, Ended::Open);
    assert_eq!(outcome(&[&streams[3]]).1, Ended::Closed(None));
}

#[test]
fn a_trailer_that_frames_or_routes_a_request_closes_the_connection() {
    for name in [
        "Host",
        "host",
        "Content-Length",
        "content_length",
        "Transfer-Encoding",
        "TRANSFER_ENCODING",
        "Upgrade",
        "UPGRADE",
        "Host ",
    ] {
        let trailers = format!("X-Ok: 1\r\n{name}: 1\r\n\r\n");
        let stream = with_trailers(trailers.as_bytes());
        let (out, stop) = outcome(&[&stream]);
        assert_eq!(stop, Ended::Closed(None), "{name}");
        // The head and the chunks went on. The trailer lines did not.
        assert!(!String::from_utf8_lossy(&out).contains("X-Ok"), "{name}");
    }
    // A trailer that only looks like one of them is the page's own.
    let stream = with_trailers(b"X-Host: a\r\nContent-Type: x\r\nHosts: b\r\n\r\n");
    assert_eq!(outcome(&[&stream]).1, Ended::Open);
}

#[test]
fn the_trailer_scan_reads_each_byte_once() {
    // A trailer that never ends, fed one byte at a time up to the cap.
    let mut gate = HeadGate::new(policy());
    let head = request("POST", "Transfer-Encoding: chunked\r\n");
    assert!(gate.feed(&head).stop.is_none());
    assert!(gate.feed(b"0\r\n").stop.is_none());
    SCANNED.with(|n| n.set(0));
    let mut fed = 0_usize;
    let line: Vec<u8> = b"X-A: "
        .iter()
        .copied()
        .chain(std::iter::repeat_n(b'a', MAX_HEAD))
        .collect();
    for byte in line.chunks(1) {
        let step = gate.feed(byte);
        fed += 1;
        if step.stop.is_some() {
            break;
        }
    }
    assert!(
        fed > MAX_HEAD - 10,
        "the cap ended it, not an early refusal: {fed}"
    );
    let scanned = SCANNED.with(std::cell::Cell::get);
    // Each call looks at its new byte and the one before it.
    assert!(scanned <= 2 * fed, "{scanned} bytes scanned for {fed} fed");
}
