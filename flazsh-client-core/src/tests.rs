use crate::{
    codec::{self, Status},
    ffi::*,
};
use core::{
    mem::{size_of, MaybeUninit},
    ptr,
};

fn raw(bytes: &[u8]) -> FlazshSlice {
    FlazshSlice {
        data: bytes.as_ptr().cast(),
        len: bytes.len(),
    }
}

#[test]
fn decimal_boundaries_and_legacy_leading_zeros() {
    assert_eq!(codec::decimal(b"18446744073709551615"), Ok(u64::MAX));
    assert_eq!(
        codec::decimal(b"18446744073709551616"),
        Err(Status::Overflow)
    );
    for bytes in [b"".as_slice(), b"-1", b"+1", b"1 ", b"a"] {
        assert_eq!(codec::decimal(bytes), Err(Status::Invalid));
    }
    assert_eq!(codec::decimal(&[b'0'; 128]), Ok(0));
}

#[test]
fn binary_frames_every_fragment_and_coalesced_tail() {
    let fields: [&[u8]; 3] = [b"a\0\xff\n\t", b"", b"tail"];
    let mut output = [0u8; 1024];
    let size = codec::encode(u64::MAX, b"EDIT_RESULT", &fields, &mut output).unwrap();
    for split in 0..size {
        assert!(
            matches!(codec::decode(&output[..split]), Err(Status::NeedMore)),
            "split {split}"
        );
    }
    let frame = codec::decode(&output[..size]).unwrap();
    assert_eq!(frame.request(), u64::MAX);
    assert_eq!(frame.operation(), Some(b"EDIT_RESULT".as_slice()));
    assert_eq!(frame.field_count(), 3);
    for (index, field) in fields.iter().enumerate() {
        assert_eq!(frame.field(index), Some(*field));
    }
    let mut coalesced = output[..size].to_vec();
    coalesced.extend_from_slice(&output[..size]);
    let first = codec::decode(&coalesced).unwrap();
    assert_eq!(first.consumed(), size);
    assert_eq!(
        codec::decode(&coalesced[first.consumed()..])
            .unwrap()
            .consumed(),
        size
    );
}

#[test]
fn exact_wire_limits_and_early_advertised_bounds() {
    let payload = vec![b'x'; 8187];
    let mut output = [0u8; codec::RX_LIMIT];
    let size = codec::encode(1, &[b'A'; codec::OP_LIMIT], &[&payload], &mut output).unwrap();
    assert_eq!(
        codec::decode(&output[..size]).unwrap().field(0),
        Some(payload.as_slice())
    );
    assert!(matches!(
        codec::encode(1, b"A", &[&vec![0; 8188]], &mut output),
        Err(Status::Limit)
    ));
    assert!(codec::encode(1, &[b'A'; 33], &[], &mut output).is_err());
    let empty: [&[u8]; 64] = [b""; 64];
    let size = codec::encode(1, b"A", &empty, &mut output).unwrap();
    assert_eq!(codec::decode(&output[..size]).unwrap().field_count(), 64);
    assert_eq!(
        codec::encode(1, b"A", &[b"".as_slice(); 65], &mut output),
        Err(Status::Limit)
    );
    assert!(matches!(
        codec::decode(
            b"130\t1\tA\n"
                .iter()
                .copied()
                .chain(b"0\t".repeat(65))
                .collect::<Vec<_>>()
                .as_slice()
        ),
        Err(Status::Limit)
    ));
    for bytes in [b"8193\t1\tA\n".as_slice(), b"18446744073709551615\t1\tA\n"] {
        assert!(matches!(codec::decode(bytes), Err(Status::Limit)));
    }
    assert!(matches!(
        codec::decode(b"30\t1\tA\n18446744073709551615\t"),
        Err(Status::NeedMore)
    ));
    assert!(matches!(
        codec::decode(b"21\t1\tA\n18446744073709551615\t"),
        Err(Status::Invalid)
    ));
    let mut header = vec![b'0'; 123];
    header.extend_from_slice(b"\t0\tOK\n");
    assert_eq!(codec::decode(&header).unwrap().consumed(), 129);
    assert!(matches!(codec::decode(&[b'0'; 128]), Err(Status::NeedMore)));
    assert!(matches!(codec::decode(&[b'0'; 129]), Err(Status::Invalid)));
}

#[test]
fn encoder_preflight_preserves_output_on_every_short_capacity() {
    let fields: [&[u8]; 2] = [b"binary\0\xff", b"other"];
    let mut scratch = [0u8; 256];
    let needed = codec::encode(7, b"BEGIN", &fields, &mut scratch).unwrap();
    for capacity in 0..needed {
        let mut bytes = [0xa5; 256];
        assert_eq!(
            codec::encode(7, b"BEGIN", &fields, &mut bytes[..capacity]),
            Err(Status::NoSpace)
        );
        assert_eq!(bytes, [0xa5; 256]);
    }
    let mut bytes = [0xa5; 256];
    assert_eq!(
        codec::encode(7, b"bad op", &fields, &mut bytes),
        Err(Status::Invalid)
    );
    assert_eq!(bytes, [0xa5; 256]);
}

#[test]
fn netstrings_checked_offsets_binary_data_and_error_atomicity() {
    assert_eq!(codec::netstring_size(usize::MAX), Err(Status::Overflow));
    let mut bytes = [0xa5; 64];
    let first = codec::netstring_encode(b"", &mut bytes, 0).unwrap();
    let end = codec::netstring_encode(b"a\0\xff,:", &mut bytes, first).unwrap();
    let (empty, next) = codec::netstring_take(&bytes[..end], 0).unwrap();
    assert_eq!(empty, b"");
    assert_eq!(next, first);
    let (binary, next) = codec::netstring_take(&bytes[..end], next).unwrap();
    assert_eq!(binary, b"a\0\xff,:");
    assert_eq!(next, end);
    for split in first..end {
        assert!(codec::netstring_take(&bytes[..split], first).is_err());
    }
    assert_eq!(codec::netstring_take(b"000001:a,", 0).unwrap().0, b"a");
    assert_eq!(codec::netstring_take(b"0000001:a,", 0), Err(Status::Limit));
    assert_eq!(codec::netstring_take(b"1:ax", 0), Err(Status::Invalid));
    assert_eq!(
        codec::netstring_take(b"", usize::MAX),
        Err(Status::BadArgument)
    );
    let mut unchanged = [0xa5; 8];
    assert_eq!(
        codec::netstring_encode(b"abc", &mut unchanged, usize::MAX),
        Err(Status::BadArgument)
    );
    assert_eq!(unchanged, [0xa5; 8]);
}

#[test]
fn checked_span_copy_and_buffer_consume_reject_invalid_lengths_without_mutation() {
    let mut bytes = *b"abcdef";
    let original = bytes;
    for (length, consumed) in [(7, 0), (6, 7), (usize::MAX, 0), (6, usize::MAX)] {
        assert_eq!(
            codec::buffer_consume(&mut bytes, length, consumed),
            Err(Status::BadArgument)
        );
        assert_eq!(bytes, original);
    }
    assert_eq!(
        codec::span_copy(b"1234567", &mut bytes, 0),
        Err(Status::NoSpace)
    );
    assert_eq!(bytes, original);
    assert_eq!(
        codec::span_copy(b"", &mut bytes, usize::MAX),
        Err(Status::BadArgument)
    );
    assert_eq!(bytes, original);
    assert_eq!(codec::buffer_consume(&mut bytes, 6, 2), Ok(4));
    assert_eq!(&bytes[..4], b"cdef");
    let mut length = bytes.len();
    // SAFETY: Pointers come from live local buffers; `length` is an initialized usize disjoint from `bytes`; a bad `consumed` is rejected before any write.
    unsafe {
        assert_eq!(
            flazsh_core_buffer_consume(bytes.as_mut_ptr(), bytes.len(), &mut length, usize::MAX),
            Status::BadArgument
        );
    }
    assert_eq!(length, 6);
    assert_eq!(&bytes[..4], b"cdef");
}

#[repr(align(16))]
struct FrameBytes([u8; size_of::<FlazshFrame>()]);
#[test]
fn ffi_rejects_null_alignment_address_overflow_and_input_output_overlap() {
    let mut frame = FrameBytes([0xa5; size_of::<FlazshFrame>()]);
    let pointer = frame.0.as_mut_ptr().cast::<FlazshFrame>();
    // SAFETY: `pointer` addresses a live 16-aligned `FrameBytes`; null, misaligned and overlapping arguments are rejected by the FFI checks before any dereference.
    unsafe {
        assert_eq!(
            flazsh_core_frame_decode(ptr::null(), 1, pointer),
            Status::BadArgument
        );
        assert_eq!(
            flazsh_core_frame_decode(ptr::null(), 0, pointer),
            Status::NeedMore
        );
        assert_eq!(
            flazsh_core_frame_decode(b"0\t1\tOK\n".as_ptr(), 7, ptr::null_mut()),
            Status::BadArgument
        );
        assert_eq!(
            flazsh_core_frame_decode((usize::MAX - 1) as *const u8, 8, pointer),
            Status::BadArgument
        );
        assert_eq!(
            flazsh_core_frame_decode(
                b"0\t1\tOK\n".as_ptr(),
                7,
                frame.0.as_mut_ptr().add(1).cast()
            ),
            Status::BadArgument
        );
        assert_eq!(
            flazsh_core_frame_decode(frame.0.as_ptr(), 7, pointer),
            Status::BadArgument
        );
    }
    assert_eq!(frame.0, [0xa5; size_of::<FlazshFrame>()]);
    let mut bytes = [b'x'; 128];
    let before = bytes;
    let fields = [raw(&bytes[..3])];
    let mut written = 777usize;
    // SAFETY: Descriptors and buffers are live locals; the overlap cases are rejected by `disjoint` before any access, so no invalid read or write happens.
    unsafe {
        assert_eq!(
            flazsh_core_frame_encode(
                1,
                raw(b"OP"),
                fields.as_ptr(),
                1,
                bytes.as_mut_ptr(),
                bytes.len(),
                &mut written
            ),
            Status::BadArgument
        );
    }
    assert_eq!(bytes, before);
    assert_eq!(written, 777);
    let mut decimal = 99u64;
    // SAFETY: Null, misaligned or overlapping arguments are rejected by the FFI checks before any dereference; valid ones address live locals.
    unsafe {
        assert_eq!(
            flazsh_core_decimal(ptr::null(), 1, &mut decimal),
            Status::BadArgument
        );
    }
    assert_eq!(decimal, 99);
}

#[test]
fn ffi_success_has_borrowed_fields_and_error_offsets_are_unchanged() {
    let fields = [raw(b"a\0\xff"), raw(b"")];
    let mut bytes = [0u8; 128];
    let mut written = 0;
    let mut frame = MaybeUninit::<FlazshFrame>::uninit();
    // SAFETY: All pointers address live, aligned locals (`bytes`, `written`, uninitialized `frame`) that are disjoint; the FFI only writes `frame` and `written`.
    unsafe {
        assert_eq!(
            flazsh_core_frame_encode(
                42,
                raw(b"OP"),
                fields.as_ptr(),
                2,
                bytes.as_mut_ptr(),
                bytes.len(),
                &mut written
            ),
            Status::Ok
        );
        assert_eq!(
            flazsh_core_frame_decode(bytes.as_ptr(), written, frame.as_mut_ptr()),
            Status::Ok
        );
        let frame = frame.assume_init();
        assert_eq!(frame.request, 42);
        assert_eq!(frame.field_count, 2);
        assert_eq!(frame.consumed, written);
        assert_eq!(
            core::slice::from_raw_parts(frame.fields[0].data.cast::<u8>(), frame.fields[0].len),
            b"a\0\xff"
        );
        assert!((frame.fields[0].data as usize) >= bytes.as_ptr() as usize);
        let mut offset = 0;
        let mut field = FlazshSlice {
            data: ptr::null(),
            len: 999,
        };
        assert_eq!(
            flazsh_core_netstring_take(raw(b"2:x"), &mut offset, &mut field),
            Status::NeedMore
        );
        assert_eq!(offset, 0);
        assert_eq!(field.len, 999);
        let mut out = [0xa5; 8];
        let copy = out;
        assert_eq!(
            flazsh_core_netstring_encode(
                raw(b"too long"),
                out.as_mut_ptr(),
                out.len(),
                &mut offset
            ),
            Status::NoSpace
        );
        assert_eq!(offset, 0);
        assert_eq!(out, copy);
        assert_eq!(
            flazsh_core_netstring_encode(raw(&out[..1]), out.as_mut_ptr(), out.len(), &mut offset),
            Status::BadArgument
        );
        assert_eq!(out, copy);
    }
}

#[test]
fn deterministic_adversarial_bytes_never_panic_and_failed_ffi_never_mutates_outputs() {
    let mut seed = 0x73a119e1u64;
    for case in 0..10000usize {
        let mut bytes = vec![0u8; case % 512];
        for byte in &mut bytes {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            *byte = seed as u8;
        }
        if case % 3 == 0 {
            let mut valid = [0u8; 128];
            let size = codec::encode(seed, b"TEST", &[b"a\0\xff", b"second"], &mut valid).unwrap();
            bytes = valid[..size].to_vec();
            if let Some(byte) = bytes.get_mut(case % size) {
                *byte ^= (seed >> 8) as u8;
            }
        }
        let mut frame = FrameBytes([0xa5; size_of::<FlazshFrame>()]);
        // SAFETY: `bytes` is a live buffer and `frame` a live 16-aligned buffer sized for `FlazshFrame`, disjoint from each other; decode only writes `frame` on success.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            flazsh_core_frame_decode(bytes.as_ptr(), bytes.len(), frame.0.as_mut_ptr().cast())
        }));
        let status = result.expect("untrusted wire caused a panic");
        if status != Status::Ok {
            assert_eq!(frame.0, [0xa5; size_of::<FlazshFrame>()]);
        }
        if let Ok(view) = codec::decode(&bytes) {
            assert!(view.consumed() <= bytes.len());
            assert!(view.field_count() <= codec::FIELD_LIMIT);
            for index in 0..view.field_count() {
                assert!(view.field(index).is_some());
            }
        }
        let _ = codec::netstring_take(&bytes, case % 520);
    }
}

/// The client decoder never panics on random or frame-shaped hostile input, and every success
/// stays inside the input and the documented limits.
#[test]
fn random_bytes_never_panic_and_stay_in_bounds() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let seeds: [&[u8]; 4] = [
        b"18446744073709551615\t1\tPING\n",
        b"4\t1\tEDIT\n99999999999999999999\tx",
        b"9\t1\tOK\n3\tabc3\tdef",
        b"0\t1\tPING\n",
    ];
    for round in 0..20_000 {
        let mut input: Vec<u8> = if round % 2 == 0 {
            (0..(next() % 400) as usize).map(|_| next() as u8).collect()
        } else {
            seeds[(next() % 4) as usize].to_vec()
        };
        for _ in 0..next() % 4 {
            if !input.is_empty() {
                let at = (next() % input.len() as u64) as usize;
                input[at] = next() as u8;
            }
        }
        if let Ok(frame) = codec::decode(&input) {
            assert!(frame.consumed() <= input.len());
            assert!(frame.field_count() <= codec::FIELD_LIMIT);
            for index in 0..frame.field_count() {
                assert!(frame.field(index).is_some());
            }
            assert!(frame
                .operation()
                .is_some_and(|op| op.len() <= codec::OP_LIMIT));
        }
    }
}
