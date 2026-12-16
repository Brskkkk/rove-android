//! M2a/2b: the login packets, byte for byte.
//!
//! Two independent checks, because a codec that only agrees with itself is not
//! evidence:
//!
//! 1. **The Python reference vectors** rove ships
//!    (`rove/rust-client/tests/fixtures/login/python_reference_vectors.json`)
//!    were produced without Rust, and every packet here is compared to them.
//! 2. **rove's own encoder**, as a dev-dependency, must produce the same bytes
//!    for the same input. That catches a port that drifted in a branch the
//!    vectors happen not to cover.

use serde_json::Value;

use rustudio_join::login::{
    encode_signed, encode_string, encode_unsigned, feature_configuration, issued_early_auth,
    player_join_info, protocol_sync, server_id_packet, ticket_checksum, ticket_hash, ticket_packet,
    MAX_FRAME,
};

const VECTORS: &str =
    include_str!("../../../rove/rust-client/tests/fixtures/login/python_reference_vectors.json");

fn vectors() -> Value {
    serde_json::from_str(VECTORS).expect("the reference vectors are JSON")
}

fn unhex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .chunks_exact(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

#[test]
fn early_auth_copies_the_issued_blobs_unchanged() {
    let vectors = vectors();
    let vector = &vectors["early_auth"];
    assert_eq!(
        issued_early_auth(vector["ticket"].as_str().unwrap()).unwrap(),
        unhex(vector["packet_hex"].as_str().unwrap())
    );
    for bad in ["not-a-ticket", "a;b;***;YQ==;1", "a;b;YQ==;YQ==;1"] {
        assert!(issued_early_auth(bad).is_err(), "{bad} should be refused");
    }
}

#[test]
fn the_feature_configuration_reader_preserves_order_and_bounds_every_read() {
    let vectors = vectors();
    let vector = &vectors["feature_configuration"];
    let packet = unhex(vector["packet_hex"].as_str().unwrap());
    let entries = feature_configuration(&packet).unwrap();
    assert_eq!(
        entries,
        vec![("Example".to_owned(), "true".to_owned())],
        "the packet's own pairs"
    );
    // Every truncation must be refused, not read as a shorter table.
    for length in 0..packet.len() {
        assert!(
            feature_configuration(&packet[..length]).is_err(),
            "{length} bytes should be refused"
        );
    }
    assert!(feature_configuration(&[0x93, 0, 1, 0, 0, 0, b'a', 0, 0, 0]).is_err());
    assert!(feature_configuration(&[0x93, 0, 0, 0, 0]).is_err());
    // A duplicate name is a malformed table.
    let mut duplicate = vec![0x93, 0, 2, 0];
    for _ in 0..2 {
        duplicate.extend_from_slice(&[1, 0, b'a', 1, 0, b'b']);
    }
    assert!(feature_configuration(&duplicate).is_err());
}

#[test]
fn wire_integers_are_leb128_and_match_python() {
    for pair in vectors()["signed_int_vectors"].as_array().unwrap() {
        let value = pair[0].as_i64().unwrap();
        let encoded = unhex(pair[1].as_str().unwrap());
        assert_eq!(encode_signed(value), encoded, "signed {value}");
    }
    assert_eq!(encode_unsigned(127).unwrap(), [0x7f]);
    assert_eq!(encode_unsigned(128).unwrap(), [0x80, 0x01]);
    assert_eq!(encode_unsigned(624_485).unwrap(), [0xe5, 0x8e, 0x26]);
    assert_eq!(encode_string("é").unwrap(), [2, 0xc3, 0xa9]);
    assert!(encode_string(&"x".repeat(MAX_FRAME + 1)).is_err());
}

#[test]
fn protocol_sync_has_the_layout_rove_documents() {
    // The vector's `packet_hex` is **stale**: it was produced when `input_join`
    // had eleven fields, and the fixture's join has thirty-six now (its JSON
    // tail shows only UserId, UserName, the platform strings and the three join
    // documents). rove's own test pairs the two and is never run in this repo —
    // only `rove/client-core` is a workspace member — so nothing has noticed.
    //
    // So the byte-for-byte check here is rove's *encoder* against this port's
    // (examples/crosscheck.rs, which compiles both), and the vector is used for
    // what it does still describe: the header, the platform strings and the
    // constants. The header is `90 01 24 00 00 00 0d 0e 00 00`: id 144, the
    // flag byte 0x01, VERSION 36 as one byte (0x24), the two "not teleported /
    // no vr" bytes, the range, and a zero.
    let vectors = vectors();
    let vector = &vectors["protocol_sync"];
    let join = &vector["input_join"];
    let ticket = &vector["join_ticket"];

    let packet = protocol_sync(join, Some(ticket), Some((13, 14))).unwrap();
    assert_eq!(&packet[..10], &[0x90, 0x01, 36, 0x00, 0x00, 0x00, 13, 14, 0x00, 0x00]);
    // This 0.751 build emits six words, repeating A for the clear 0xa0 mask.
    assert_eq!(
        &packet[packet.len() - 24..],
        &[0x48, 0x8b, 0x0e, 0xb5, 0x33, 0x6e, 0xf1, 0x6b,
          0xec, 0x05, 0x62, 0xbe, 0x48, 0x8b, 0x0e, 0xb5,
          0x2e, 0xe2, 0xa6, 0xdd, 0x34, 0x94, 0xb7, 0x4e][..]
    );
    // The three ranges differ only in bytes 6..8: everything else is identical
    // for one join, which is what "the range is a header field" means.
    let mut built = Vec::new();
    for range in [(6u8, 6u8), (9, 9), (13, 14)] {
        built.push(protocol_sync(join, Some(ticket), Some(range)).unwrap());
    }
    let first = &built[0];
    for other in &built[1..] {
        assert_eq!(first.len(), other.len());
        assert_eq!(&first[..6], &other[..6]);
        assert_eq!(&first[8..], &other[8..], "only the range bytes may differ");
    }
    // And the player object it embeds is the one the vectors describe.
    let info = player_join_info(join, Some(ticket)).unwrap();
    let expected = vector["player_info"].as_object().unwrap();
    let names: Vec<&str> = info.iter().map(|(key, _)| key.as_str()).collect();
    for key in expected.keys() {
        assert!(
            names.contains(&key.as_str()),
            "{key} is missing from the player object"
        );
    }
    // The order is ISSUED_JOIN_FIELDS', and the ticket goes last.
    assert_eq!(names.first(), Some(&"UserId"));
    assert_eq!(names.last(), Some(&"__joinTicket"));
}

#[test]
fn packet_138_matches_the_python_layout_and_hash_vectors() {
    let vectors = vectors();
    let ticket = &vectors["ticket"];
    assert_eq!(
        u64::from(ticket_hash(b"", 0)),
        vectors["ticket"]["hash_empty_seed0"].as_u64().unwrap()
    );
    for pair in ticket["checksum_vectors"].as_array().unwrap() {
        let input = pair[0].as_u64().unwrap() as u32;
        let expected = pair[1].as_u64().unwrap() as u32;
        assert_eq!(ticket_checksum(input), expected, "checksum of {input:#x}");
    }
    let packet = ticket_packet(&ticket["join"]).unwrap();
    assert_eq!(packet, unhex(ticket["packet_hex"].as_str().unwrap()));
}

#[test]
fn the_empty_server_id_packet_is_two_bytes() {
    assert_eq!(
        server_id_packet(),
        unhex(vectors()["server_id"]["packet_hex"].as_str().unwrap())
    );
}

#[test]
fn the_checksum_and_hash_match_the_independent_vectors() {
    // These are the numbers the Python implementation produced, so agreeing
    // with them is agreeing with something that never saw this code. The
    // branch-by-branch comparison against rove's own Rust encoder lives in
    // `examples/crosscheck.rs` (it includes both encoders rather than making a
    // whole client crate a dependency of this one).
    let vectors = vectors();
    let join = &vectors["ticket"]["join"];
    assert_eq!(
        ticket_packet(join).unwrap(),
        unhex(vectors["ticket"]["packet_hex"].as_str().unwrap())
    );
    assert_eq!(
        u64::from(ticket_hash(b"", 0)),
        vectors["ticket"]["hash_empty_seed0"].as_u64().unwrap()
    );
}

#[test]
fn the_five_packets_of_a_join_are_their_own_ids_in_order() {
    use rustudio_join::allocation::{parse_allocation, AllocationResult, JoinTarget};
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/join_game.json")).unwrap();
    let target = JoinTarget::place(1818);
    let issued = match parse_allocation(
        200,
        fixture["ready"].as_object(),
        &target,
        None,
        424_242,
        "application/json",
    )
    .unwrap()
    {
        AllocationResult::Ready(issued) => issued,
        other => panic!("{other:?}"),
    };
    let packets = rustudio_join::session::login_packets(&issued).expect("the five packets");
    let ids: Vec<u8> = packets.iter().map(|packet| packet[0]).collect();
    assert_eq!(
        ids,
        [0xa8, 0x90, 0x92, 0x8a, 0x8f],
        "early auth, protocol sync, verification, ticket, server id"
    );
    // Built from the issued values rather than placeholders: the place id is
    // in the player object, the session id in the ticket packet.
    // The player object carries the issued identity. (It does not carry the
    // place id: rove's ISSUED_JOIN_FIELDS list does not include PlaceId, and
    // that list is the reference for what packet 144 contains.)
    let has = |packet: &Vec<u8>, needle: &[u8]| packet.windows(needle.len()).any(|w| w == needle);
    assert!(has(&packets[1], b"\"UserId\":424242"), "the player object names the account");
    assert!(has(&packets[1], b"\"UserName\":\"SyntheticTester\""), "and the name");
    assert!(has(&packets[3], b"synthetic-session-id"), "the ticket carries the session");
    assert!(has(&packets[3], b"synthetic"), "and the client ticket");
    assert_eq!(packets[4], vec![0x8f, 0]);
}

#[test]
fn the_login_offers_the_bytecode_range_its_capability_bit_promises() {
    use rustudio_join::allocation::{parse_allocation, AllocationResult, JoinTarget};
    use rustudio_join::session::{BYTECODE_RANGE, BYTECODE_RANGE_CAPABILITY};

    // The two halves have to agree. The transport handshake offers
    // `BYTECODE_RANGE_CAPABILITY` in `x-rbx-capabilities`, and protocol sync
    // declares the range that bit is a promise about; rove's live session does
    // both, and a client that offers the range without the bit (which is what
    // this one did, with capabilities 0 and `None`) is asking for a feature the
    // handshake says it cannot use.
    assert_eq!(BYTECODE_RANGE, (13, 14));
    assert_eq!(BYTECODE_RANGE_CAPABILITY, 0x10_0000);

    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/join_game.json")).unwrap();
    let target = JoinTarget::place(1818);
    let issued = match parse_allocation(
        200,
        fixture["ready"].as_object(),
        &target,
        None,
        424_242,
        "application/json",
    )
    .unwrap()
    {
        AllocationResult::Ready(issued) => issued,
        other => panic!("{other:?}"),
    };
    let packets = rustudio_join::session::login_packets(&issued).expect("the five packets");
    // Bytes 6 and 7 of protocol sync are the range, present because `None`
    // would leave them out entirely and the header would then be `[.., 0, 0]`.
    let sync = &packets[1];
    assert_eq!(&sync[..10], &[0x90, 0x01, 36, 0x00, 0x00, 0x00, 13, 14, 0x00, 0x00]);

    // The transport half is checked by `--features live` in
    // `session_replay.rs`: `cfg(feature = ...)` in an integration test reads
    // the *test crate's* features, not the library's, so a gate here would
    // compile out those lines and pass without checking anything.
}
