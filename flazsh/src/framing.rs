//! ASCII byte-length framing — the wire codec.
//!
//! A frame is:
//!
//! ```text
//! <LEN>\t<REQID>\t<OP>\n<flen1>\t<bytes1><flen2>\t<bytes2>...
//! ```
//!
//! - `LEN` is the total payload byte count (ASCII decimal) — the bytes after the
//!   header newline. zsh parses it natively.
//! - `REQID` is the request id (ASCII decimal).
//! - `OP` is the operation name (an identifier; no tabs or newlines).
//! - The payload is a run of length-delimited fields: `<flen>\t<bytes>` where `flen`
//!   is the field's byte length (ASCII decimal) and `<bytes>` is the raw field
//!   (may contain tabs, newlines, arbitrary path bytes, multiline commands).
//!
//! This preserves multiline commands, tabs, and arbitrary path bytes. The receive
//! side is a streaming parser that handles half-frames and many frames per read,
//! with bounded reassembly.

use memchr::memchr;
use std::fmt;

/// A single parsed frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Request id.
    pub reqid: u64,
    /// Operation name.
    pub op: String,
    /// Length-delimited payload fields, in order.
    pub fields: Vec<Vec<u8>>,
}

impl Frame {
    /// The first field as a UTF-8 string, or `None` if absent / non-UTF-8.
    pub fn field_str(&self, i: usize) -> Option<&str> {
        self.fields.get(i).and_then(|b| std::str::from_utf8(b).ok())
    }
}

/// A framing error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FramingError {
    /// The header or a field is malformed.
    Malformed,
    /// A frame (or the pending buffer) exceeds the size bound.
    Oversized,
}

impl fmt::Display for FramingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FramingError::Malformed => write!(f, "malformed frame"),
            FramingError::Oversized => write!(f, "frame exceeds size bound"),
        }
    }
}

impl std::error::Error for FramingError {}

/// Append the ASCII decimal representation of `n` to `out` (no allocation).
fn push_decimal(out: &mut Vec<u8>, n: u64) {
    if n == 0 {
        out.push(b'0');
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    let mut v = n;
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    out.extend_from_slice(&buf[i..]);
}

/// Parse an ASCII decimal byte slice into a `u64`.
fn parse_decimal(b: &[u8]) -> Option<u64> {
    if b.is_empty() {
        return None;
    }
    let mut v: u64 = 0;
    for &c in b {
        let d = c.checked_sub(b'0')?;
        if d > 9 {
            return None;
        }
        v = v.checked_mul(10)?.checked_add(d as u64)?;
    }
    Some(v)
}

/// Encode a frame, appending to `out`. Returns the number of bytes written.
///
/// `fields` are the raw payload fields (each may contain tabs/newlines/any bytes).
pub fn encode(out: &mut Vec<u8>, reqid: u64, op: &str, fields: &[&[u8]]) -> usize {
    // Total payload bytes = sum over fields of (decimal(flen) + 1 tab + flen).
    let mut payload_len: u64 = 0;
    for f in fields {
        payload_len += digit_len(f.len() as u64) as u64 + 1 + f.len() as u64;
    }

    let start = out.len();
    push_decimal(out, payload_len);
    out.push(b'\t');
    push_decimal(out, reqid);
    out.push(b'\t');
    out.extend_from_slice(op.as_bytes());
    out.push(b'\n');
    for f in fields {
        push_decimal(out, f.len() as u64);
        out.push(b'\t');
        out.extend_from_slice(f);
    }
    out.len() - start
}

/// Number of ASCII decimal digits in `n`.
fn digit_len(n: u64) -> usize {
    if n == 0 {
        return 1;
    }
    let mut c = 0;
    let mut v = n;
    while v > 0 {
        c += 1;
        v /= 10;
    }
    c
}

/// Parse the header bytes (`<LEN>\t<REQID>\t<OP>`, no trailing newline) into
/// `(len, reqid, op)`.
fn parse_header(h: &[u8]) -> Result<(u64, u64, &str), FramingError> {
    if h.len() > 128 {
        return Err(FramingError::Oversized);
    }
    let t1 = memchr(b'\t', h).ok_or(FramingError::Malformed)?;
    let t2 = memchr(b'\t', &h[t1 + 1..])
        .map(|i| t1 + 1 + i)
        .ok_or(FramingError::Malformed)?;
    let len = parse_decimal(&h[..t1]).ok_or(FramingError::Malformed)?;
    let reqid = parse_decimal(&h[t1 + 1..t2]).ok_or(FramingError::Malformed)?;
    let op = std::str::from_utf8(&h[t2 + 1..]).map_err(|_| FramingError::Malformed)?;
    if op.is_empty()
        || op.len() > 48
        || !op
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return Err(FramingError::Malformed);
    }
    Ok((len, reqid, op))
}

/// Parse the payload (`<flen>\t<bytes>` run) into fields. The payload is known to
/// be complete (all `len` bytes present). Field lengths are checked against the
/// remaining bytes so an untrusted huge `flen` is rejected, not overflowed.
fn parse_fields(payload: &[u8]) -> Result<Vec<Vec<u8>>, FramingError> {
    let mut fields = Vec::new();
    let mut p = 0;
    while p < payload.len() {
        if fields.len() == 64 {
            return Err(FramingError::Oversized);
        }
        let tab = memchr(b'\t', &payload[p..])
            .map(|i| p + i)
            .ok_or(FramingError::Malformed)?;
        let flen = parse_decimal(&payload[p..tab]).ok_or(FramingError::Malformed)?;
        let start = tab + 1;
        // The field must fit in the remaining payload (checked; no overflow).
        if flen > (payload.len() - start) as u64 {
            return Err(FramingError::Malformed);
        }
        let flen = flen as usize;
        fields.push(payload[start..start + flen].to_vec());
        p = start + flen;
    }
    Ok(fields)
}

enum Step {
    Emitted(Frame, usize),
    NeedMore,
    Err(FramingError),
}

/// Streaming frame parser. Feed bytes with [`Parser::feed`]; it emits each
/// complete frame via the callback and retains the partial tail.
///
/// Reassembly is bounded by `max_frame`: if the pending buffer would exceed it,
/// `feed` returns [`FramingError::Oversized`] and the buffer is cleared.
pub struct Parser {
    /// Incomplete tail only. Empty (and unallocated) between whole-frame reads.
    buf: Vec<u8>,
    max_frame: usize,
}

impl Parser {
    /// Create a parser with the given maximum frame size (bytes, header + payload).
    pub fn new(max_frame: usize) -> Self {
        Parser {
            buf: Vec::new(),
            max_frame,
        }
    }

    /// The number of bytes currently buffered (incomplete tail).
    pub fn pending(&self) -> usize {
        self.buf.len()
    }

    fn buffer_tail(&mut self, data: &[u8]) {
        let needed = self.buf.len() + data.len();
        if needed > self.buf.capacity() {
            // Amortize byte-at-a-time delivery without allocating past the cap.
            let capacity = self
                .buf
                .capacity()
                .saturating_mul(2)
                .max(needed)
                .min(self.max_frame);
            self.buf.reserve_exact(capacity - self.buf.len());
        }
        self.buf.extend_from_slice(data);
    }

    /// Feed more bytes. For each complete frame, calls `emit` with the owned
    /// frame. Returns an error on malformed input or an oversized frame.
    ///
    /// A single read may carry many coalesced frames; they are all processed. The
    /// `max_frame` bound applies per frame (header + payload), not to the read as a
    /// whole, so a large read of valid frames is not rejected. Whole frames are
    /// parsed straight from `data`; only an incomplete tail is copied.
    pub fn feed<R: FnMut(Frame)>(
        &mut self,
        mut data: &[u8],
        mut emit: R,
    ) -> Result<(), FramingError> {
        loop {
            let joined = !self.buf.is_empty();
            if joined {
                // Never copy a coalesced read wholesale behind a partial frame.
                let take = data.len().min(self.max_frame - self.buf.len());
                self.buffer_tail(&data[..take]);
                data = &data[take..];
            }
            let input: &[u8] = if joined { &self.buf } else { data };
            let mut offset = 0;
            loop {
                match parse_one(&input[offset..], self.max_frame) {
                    Step::Emitted(frame, used) => {
                        offset += used;
                        emit(frame);
                    }
                    Step::NeedMore => break,
                    Step::Err(e) => {
                        self.buf = Vec::new();
                        return Err(e);
                    }
                }
            }
            if joined {
                self.buf.drain(..offset);
                if self.buf.is_empty() && self.buf.capacity() > 16 * 1024 {
                    self.buf = Vec::new();
                }
                if !data.is_empty() {
                    continue;
                }
            } else {
                self.buffer_tail(&data[offset..]);
            }
            return Ok(());
        }
    }
}

/// Parse one frame from the front of `buf`, returning it and the bytes consumed.
fn parse_one(buf: &[u8], max_frame: usize) -> Step {
    let nl = match memchr(b'\n', buf) {
        Some(i) => i,
        None => {
            if buf.len() > 128 {
                return Step::Err(FramingError::Oversized);
            }
            // No header terminator yet. A valid header is a prefix of a frame of
            // <= max_frame bytes, so it fits in < max_frame bytes. If we hold
            // max_frame bytes with no newline, the header is too long.
            if buf.len() >= max_frame {
                return Step::Err(FramingError::Malformed);
            }
            return Step::NeedMore;
        }
    };
    let (len, reqid, op) = match parse_header(&buf[..nl]) {
        Ok(v) => v,
        Err(e) => return Step::Err(e),
    };
    // Early advertised-length bound: the whole frame is nl+1+len bytes. Use
    // checked arithmetic: an untrusted LEN (e.g. u64::MAX) must not overflow;
    // an overflow means the frame is far beyond the cap. Reject before waiting
    // for (or allocating) the payload.
    let total = match (nl as u64).checked_add(1).and_then(|v| v.checked_add(len)) {
        Some(t) => t,
        None => return Step::Err(FramingError::Oversized),
    };
    if total > max_frame as u64 {
        return Step::Err(FramingError::Oversized);
    }
    let need = total as usize; // safe: total <= max_frame
    if buf.len() < need {
        return Step::NeedMore;
    }
    let fields = match parse_fields(&buf[nl + 1..need]) {
        Ok(f) => f,
        Err(e) => return Step::Err(e),
    };
    Step::Emitted(
        Frame {
            reqid,
            op: op.to_string(),
            fields,
        },
        need,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_batch_retains_at_most_one_frame_of_storage() {
        let mut bytes = Vec::new();
        for id in 0..3000 {
            encode(&mut bytes, id, "PING", &[]);
        }
        bytes.extend_from_slice(b"0\t3000\tPI");
        let mut parser = Parser::new(64);
        let mut ids = Vec::new();
        parser.feed(&bytes[..1], |f| ids.push(f.reqid)).unwrap();
        parser.feed(&bytes[1..], |f| ids.push(f.reqid)).unwrap();
        assert_eq!(ids, (0..3000).collect::<Vec<_>>());
        assert_eq!(parser.pending(), 9);
        assert!(
            parser.buf.capacity() <= 64,
            "retained {} bytes",
            parser.buf.capacity()
        );
        parser.feed(b"NG\n", |f| ids.push(f.reqid)).unwrap();
        assert_eq!(ids.last(), Some(&3000));
        assert_eq!(parser.pending(), 0);
    }

    #[test]
    fn overlong_unterminated_header_is_rejected_immediately() {
        let mut parser = Parser::new(8192);
        parser
            .feed(&[b'0'; 128], |_| panic!("unexpected frame"))
            .unwrap();
        assert_eq!(parser.feed(b"0", |_| {}), Err(FramingError::Oversized));
        assert_eq!(parser.pending(), 0);
        let mut received = 0;
        parser.feed(b"0\t1\tPING\n", |_| received += 1).unwrap();
        assert_eq!(received, 1);
    }

    /// Property test: random and mutated frames, delivered in random chunks, never panic and
    /// never hold more than one frame of storage, whatever the bytes claim. After an error the
    /// parser holds nothing and parses the next valid frame.
    #[test]
    fn random_frames_in_random_chunks_stay_bounded() {
        const CAP: usize = 8192 + 128;
        let mut seed = 0x9e3779b97f4a7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut errors = 0;
        for case in 0..4000usize {
            let mut bytes = Vec::new();
            for _ in 0..(next() % 4) {
                match next() % 4 {
                    0 => bytes.extend((0..next() % 300).map(|_| next() as u8)),
                    1 => bytes
                        .extend_from_slice(format!("{}\t{}\tOP\n", next(), next() % 9).as_bytes()),
                    2 => {
                        let field = vec![b'x'; (next() % 9000) as usize];
                        encode(&mut bytes, next(), "FUZZ", &[&field, b"a\tb\n"]);
                    }
                    _ => {
                        encode(&mut bytes, 1, "PING", &[b"f"]);
                        let at = (next() as usize) % bytes.len();
                        bytes[at] ^= next() as u8;
                    }
                }
            }
            let mut parser = Parser::new(CAP);
            let mut at = 0;
            while at < bytes.len() {
                let end = (at + 1 + (next() as usize) % 700).min(bytes.len());
                let result = parser.feed(&bytes[at..end], |frame| {
                    assert!(frame.fields.len() <= 64, "case {case}");
                });
                assert!(parser.pending() <= CAP, "case {case}: {}", parser.pending());
                assert!(parser.buf.capacity() <= CAP, "case {case}");
                if result.is_err() {
                    errors += 1;
                    assert_eq!(parser.pending(), 0, "case {case}");
                    break;
                }
                at = end;
            }
            if parser.pending() == 0 {
                let mut good = 0;
                parser.feed(b"0\t1\tPING\n", |_| good += 1).unwrap();
                assert_eq!(good, 1, "case {case}: no recovery");
            }
        }
        assert!(
            errors > 100,
            "the mutations must reach the error paths: {errors}"
        );
    }

    #[test]
    fn roundtrip_single_field() {
        let mut out = Vec::new();
        let n = encode(&mut out, 7, "HELLO", &[b"abc".as_ref()]);
        assert!(n > 0);

        let mut p = Parser::new(8192);
        let mut got = Vec::new();
        p.feed(&out, |f| got.push(f)).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].reqid, 7);
        assert_eq!(got[0].op, "HELLO");
        assert_eq!(got[0].fields, vec![b"abc".to_vec()]);
    }

    #[test]
    fn roundtrip_multiple_fields_with_tabs_and_newlines() {
        let f1 = b"line1\nline2\ttabbed";
        let f2 = b"/a/b/c";
        let f3 = b""; // empty field
        let mut out = Vec::new();
        encode(&mut out, 42, "BEGIN", &[f1, f2, f3]);

        let mut p = Parser::new(8192);
        let mut got = Vec::new();
        p.feed(&out, |f| got.push(f)).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].op, "BEGIN");
        assert_eq!(got[0].fields, vec![f1.to_vec(), f2.to_vec(), Vec::new()]);
    }

    #[test]
    fn many_frames_one_read() {
        let mut out = Vec::new();
        encode(&mut out, 1, "PING", &[]);
        encode(&mut out, 2, "PING", &[]);
        encode(&mut out, 3, "PING", &[]);

        let mut p = Parser::new(8192);
        let mut reqids = Vec::new();
        p.feed(&out, |f| reqids.push(f.reqid)).unwrap();
        assert_eq!(reqids, vec![1, 2, 3]);
    }

    #[test]
    fn half_frame_then_rest() {
        let mut out = Vec::new();
        encode(
            &mut out,
            9,
            "PROMPT_CONTEXT",
            &[b"payload-payload".as_ref()],
        );
        let total = out.len();
        // Feed in two arbitrary chunks.
        let split = total / 2;
        let mut p = Parser::new(8192);
        let mut got = Vec::new();
        p.feed(&out[..split], |f| got.push(f)).unwrap();
        assert_eq!(got.len(), 0);
        assert_eq!(p.pending(), split);
        p.feed(&out[split..], |f| got.push(f)).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].reqid, 9);
        assert_eq!(got[0].fields[0], b"payload-payload");
    }

    #[test]
    fn byte_at_a_time() {
        let mut out = Vec::new();
        encode(&mut out, 5, "OP", &[b"xyz".as_ref()]);
        let mut p = Parser::new(8192);
        let mut got = Vec::new();
        for b in out.iter() {
            p.feed(&[*b], |f| got.push(f)).unwrap();
        }
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].op, "OP");
    }

    #[test]
    fn oversized_rejected() {
        let mut p = Parser::new(16);
        let big = vec![b'x'; 20];
        let mut out = Vec::new();
        encode(&mut out, 1, "BIG", &[&big]);
        let err = p.feed(&out, |_| {}).unwrap_err();
        assert_eq!(err, FramingError::Oversized);
    }

    #[test]
    fn malformed_header() {
        let mut p = Parser::new(8192);
        // No tabs in header.
        let err = p.feed(b"hello\n", |_| {}).unwrap_err();
        assert_eq!(err, FramingError::Malformed);
    }

    #[test]
    fn zero_len_field_counted() {
        // A field of length 0 is `<0>\t` (2 bytes) in the payload.
        let mut out = Vec::new();
        encode(&mut out, 1, "OP", &[b"".as_ref()]);
        // payload = "0\t" = 2 bytes; header LEN should be 2.
        let header = &out[..out.iter().position(|&b| b == b'\n').unwrap()];
        let tab = header.iter().position(|&b| b == b'\t').unwrap();
        let len = &header[..tab];
        assert_eq!(std::str::from_utf8(len).unwrap(), "2");
    }

    #[test]
    fn whole_frames_are_not_buffered_and_tails_are_kept() {
        let mut out = Vec::new();
        for id in 1..=3 {
            encode(&mut out, id, "EDIT", &[b"abc".as_ref(), b"d\te".as_ref()]);
        }
        let mut p = Parser::new(8192);
        let mut got = Vec::new();
        p.feed(&out, |f| got.push(f)).unwrap();
        assert_eq!((got.len(), p.pending(), p.buf.capacity()), (3, 0, 0));
        // Two frames plus a torn third, then the rest plus another frame.
        let one = out.len() / 3;
        let mut input = out.clone();
        encode(&mut input, 4, "EDIT", &[b"x".as_ref()]);
        got.clear();
        p.feed(&input[..2 * one + 5], |f| got.push(f)).unwrap();
        assert_eq!((got.len(), p.pending()), (2, 5));
        p.feed(&input[2 * one + 5..], |f| got.push(f)).unwrap();
        let ids: Vec<u64> = got.iter().map(|f| f.reqid).collect();
        assert_eq!((ids, p.pending()), (vec![1, 2, 3, 4], 0));
    }

    /// Deterministic xorshift: reproducible failures, no new dependency.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// A frame-shaped input: valid frames mutated, plus hostile headers and field lengths.
    fn hostile_input(rng: &mut Rng) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..1 + rng.below(6) {
            match rng.below(5) {
                0 => {
                    let n = rng.below(300);
                    out.extend((0..n).map(|_| rng.next() as u8));
                }
                1 => out.extend_from_slice(b"18446744073709551615\t1\tPING\n"),
                2 => out.extend_from_slice(b"5\t1\tEDIT\n18446744073709551615\tx"),
                3 => {
                    let fields: Vec<Vec<u8>> = (0..rng.below(70))
                        .map(|_| (0..rng.below(40)).map(|_| rng.next() as u8).collect())
                        .collect();
                    let refs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
                    encode(&mut out, rng.next(), "FUZZ", &refs);
                }
                _ => {
                    let at = out.len();
                    encode(&mut out, 1, "PING", &[b"abc".as_ref()]);
                    if out.len() > at {
                        let i = at + rng.below(out.len() - at);
                        out[i] ^= 1 << rng.below(8);
                    }
                }
            }
        }
        out
    }

    /// The daemon decoder never panics on random or hostile bytes, however they are split, and
    /// never holds more than one frame's worth (`max_frame`) of pending input.
    #[test]
    fn random_frames_never_panic_and_memory_stays_bounded() {
        const MAX: usize = 8192 + 128;
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..4000 {
            let input = hostile_input(&mut rng);
            let mut parser = Parser::new(MAX);
            let mut rest = input.as_slice();
            while !rest.is_empty() {
                let take = 1 + rng.below(rest.len().min(512));
                let (chunk, tail) = rest.split_at(take);
                rest = tail;
                let result = parser.feed(chunk, |frame| {
                    assert!(frame.fields.len() <= 64);
                });
                assert!(parser.pending() <= MAX, "pending {}", parser.pending());
                assert!(
                    parser.buf.capacity() <= MAX,
                    "capacity {}",
                    parser.buf.capacity()
                );
                if result.is_err() {
                    assert_eq!(parser.pending(), 0, "an error clears the buffer");
                    break;
                }
            }
        }
    }

    /// Valid frames decode the same whether delivered whole or in random fragments.
    #[test]
    fn fragmentation_does_not_change_what_decodes() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        for _ in 0..500 {
            let mut bytes = Vec::new();
            let mut want = Vec::new();
            for id in 0..1 + rng.below(8) as u64 {
                let fields: Vec<Vec<u8>> = (0..rng.below(5))
                    .map(|_| (0..rng.below(60)).map(|_| rng.next() as u8).collect())
                    .collect();
                let refs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
                encode(&mut bytes, id, "OK", &refs);
                want.push((id, fields));
            }
            let mut parser = Parser::new(8192 + 128);
            let mut got = Vec::new();
            let mut rest = bytes.as_slice();
            while !rest.is_empty() {
                let (chunk, tail) = rest.split_at(1 + rng.below(rest.len().min(40)));
                rest = tail;
                parser
                    .feed(chunk, |f| got.push((f.reqid, f.fields)))
                    .unwrap();
            }
            assert_eq!(got, want);
            assert_eq!(parser.pending(), 0);
        }
    }
}
