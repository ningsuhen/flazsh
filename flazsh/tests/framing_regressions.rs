use flazsh::framing::{encode, FramingError, Parser};

#[test]
fn untrusted_payload_length_cannot_overflow() {
    let mut parser = Parser::new(8192);
    assert!(parser
        .feed(b"18446744073709551615\t1\tHELLO\n", |_| panic!(
            "invalid frame emitted"
        ))
        .is_err());
    assert_eq!(parser.pending(), 0);
}

#[test]
fn untrusted_field_length_cannot_overflow() {
    let mut parser = Parser::new(8192);
    assert!(parser
        .feed(b"22\t1\tHELLO\n18446744073709551615\tX", |_| panic!(
            "invalid frame emitted"
        ))
        .is_err());
    assert_eq!(parser.pending(), 0);
}

#[test]
fn oversized_advertised_length_is_rejected_without_waiting_for_payload() {
    let mut parser = Parser::new(64);
    assert_eq!(
        parser.feed(b"1000\t1\tHELLO\n", |_| {}),
        Err(FramingError::Oversized)
    );
    assert_eq!(parser.pending(), 0);
}

#[test]
fn multiple_valid_frames_may_arrive_in_one_large_read() {
    let mut bytes = Vec::new();
    for reqid in 0..300 {
        encode(&mut bytes, reqid, "PING", &[]);
    }
    let mut parser = Parser::new(64);
    let mut received = Vec::new();
    parser
        .feed(&bytes, |frame| received.push(frame.reqid))
        .unwrap();
    assert_eq!(received, (0..300).collect::<Vec<_>>());
    assert_eq!(parser.pending(), 0);
}

#[test]
fn binary_fields_survive_every_fragment_boundary() {
    let fields: &[&[u8]] = &[b"\0\xff\n\t", "π🦀".as_bytes(), b"", b"one\ntwo\tthree"];
    let mut bytes = Vec::new();
    encode(&mut bytes, u64::MAX, "BEGIN", fields);
    for boundary in 0..=bytes.len() {
        let mut parser = Parser::new(8192);
        let mut received = Vec::new();
        parser
            .feed(&bytes[..boundary], |frame| received.push(frame.clone()))
            .unwrap();
        parser
            .feed(&bytes[boundary..], |frame| received.push(frame.clone()))
            .unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].reqid, u64::MAX);
        assert_eq!(
            received[0].fields,
            fields
                .iter()
                .map(|field| field.to_vec())
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn coalesced_binary_frames_survive_all_read_sizes_at_the_frame_limit() {
    let fields: &[&[u8]] = &[b"\0\xff\n\t", "π🦀".as_bytes(), b""];
    let mut bytes = Vec::new();
    let mut limit = 0;
    for id in 0..40 {
        limit = limit.max(encode(&mut bytes, id, "BEGIN", fields));
    }
    for read_size in 1..=bytes.len() {
        let mut parser = Parser::new(limit);
        let mut received = Vec::new();
        for chunk in bytes.chunks(read_size) {
            parser.feed(chunk, |frame| received.push(frame)).unwrap();
            assert!(parser.pending() < limit);
        }
        assert_eq!(parser.pending(), 0);
        assert_eq!(received.len(), 40);
        for (id, frame) in received.iter().enumerate() {
            assert_eq!(frame.reqid, id as u64);
            assert_eq!(frame.op, "BEGIN");
            assert_eq!(frame.fields, fields);
        }
    }
}
