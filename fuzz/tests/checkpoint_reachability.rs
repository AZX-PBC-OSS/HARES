//! Deterministic proof that the `checkpoint_decode` target reaches both inner
//! decoders behind their integrity frames, and that corrupt or truncated
//! frames fail with a typed `Err` rather than a panic.
//!
//! A raw mutated byte stream is rejected by the SHA-256/CRC32 gate before any
//! deserializer runs; these tests drive the *valid-frame* path (checksum
//! recomputed over the mutated payload) so the inner JSON and postcard
//! decoders are the code that rejects the input.

use hares_fuzz::checkpoint::{CheckpointProbe, PROBE_VERSION, crc_frame, versioned_crc_frame};
use hares_types::{EquipmentId, HaresError};

fn probe() -> CheckpointProbe {
    CheckpointProbe {
        id: 7,
        ratio: 1.5,
        values: vec![1.0, 2.0],
        label: "probe".into(),
    }
}

/// The probe's postcard payload without the 4-byte CRC suffix the production
/// writer appends, so the harness frame constructors are exercised over the
/// same bytes the writer produces.
fn postcard_payload(probe: &CheckpointProbe) -> Vec<u8> {
    let mut framed = hares_equipment::try_save_postcard(probe).expect("serialize the probe");
    framed.truncate(framed.len() - 4);
    framed
}

#[test]
fn harness_crc_frame_round_trips_through_the_decoder() {
    // The harness's own CRC framing must produce a frame the decoder accepts;
    // otherwise the fuzzer would only ever exercise the gate.
    let framed = crc_frame(&postcard_payload(&probe()));
    let decoded: CheckpointProbe =
        hares_equipment::load_postcard(&framed).expect("the harness frame passes the CRC gate");
    assert_eq!(decoded, probe());
}

#[test]
fn valid_crc_frame_reaches_the_postcard_decoder() {
    // 0xFF begins a varint whose continuation bits never terminate within a
    // u32, so the decoder rejects it -- after the CRC gate has passed.
    let err = hares_equipment::load_postcard::<CheckpointProbe>(&crc_frame(&[0xFF; 8]))
        .expect_err("an unterminated varint cannot decode");
    assert!(matches!(err, HaresError::Equipment(_)), "got: {err:?}");
}

#[test]
fn raw_and_corrupt_crc_frames_are_rejected() {
    assert!(hares_equipment::load_postcard::<CheckpointProbe>(b"not a crc frame").is_err());

    let mut framed = hares_equipment::try_save_postcard(&probe()).expect("serialize the probe");
    let last = framed.len() - 1;
    framed[last] ^= 0xFF;
    assert!(hares_equipment::load_postcard::<CheckpointProbe>(&framed).is_err());

    let truncated = &framed[..framed.len() - 4];
    assert!(hares_equipment::load_postcard::<CheckpointProbe>(truncated).is_err());
}

#[test]
fn harness_versioned_frame_round_trips_through_the_decoder() {
    let framed = versioned_crc_frame(&postcard_payload(&probe()), PROBE_VERSION);
    let decoded: CheckpointProbe =
        hares_equipment::load_versioned(&framed, PROBE_VERSION, "CheckpointProbe", EquipmentId(0))
            .expect("the harness frame passes the version and CRC gates");
    assert_eq!(decoded, probe());
}

#[test]
fn valid_versioned_frame_reaches_the_postcard_decoder() {
    let framed = versioned_crc_frame(&[0xFF; 8], PROBE_VERSION);
    let err = hares_equipment::load_versioned::<CheckpointProbe>(
        &framed,
        PROBE_VERSION,
        "CheckpointProbe",
        EquipmentId(0),
    )
    .expect_err("an unterminated varint cannot decode");
    assert!(matches!(err, HaresError::Equipment(_)), "got: {err:?}");
}

#[test]
fn versioned_frames_are_rejected_on_bad_version_and_truncation() {
    let wrong = versioned_crc_frame(b"payload", PROBE_VERSION + 1);
    assert!(
        hares_equipment::load_versioned::<CheckpointProbe>(
            &wrong,
            PROBE_VERSION,
            "CheckpointProbe",
            EquipmentId(0),
        )
        .is_err()
    );

    assert!(
        hares_equipment::load_versioned::<CheckpointProbe>(
            &[1, 2, 3],
            PROBE_VERSION,
            "CheckpointProbe",
            EquipmentId(0),
        )
        .is_err()
    );
}

#[test]
fn valid_sha256_frame_reaches_the_json_decoder() {
    let framed = hares_core::checksum::write_with_sha256(b"{ not json");
    let content =
        hares_core::checksum::verify_sha256(&framed).expect("the frame's own checksum verifies");
    assert_eq!(content, b"{ not json");

    let err = hares_core::DwellingCheckpoint::deserialize_gated(content)
        .expect_err("arbitrary JSON cannot be a checkpoint");
    assert!(matches!(err, HaresError::Io(_)), "got: {err:?}");
}

#[test]
fn corrupt_and_truncated_sha256_frames_are_rejected() {
    assert!(hares_core::checksum::verify_sha256(b"no checksum line here").is_err());

    let mut framed = hares_core::checksum::write_with_sha256(b"payload bytes");
    let newline = framed
        .iter()
        .position(|&b| b == b'\n')
        .expect("a checksum line is present");
    framed[newline + 1] ^= 0xFF;
    assert!(hares_core::checksum::verify_sha256(&framed).is_err());

    let truncated = &framed[..newline + 2];
    assert!(hares_core::checksum::verify_sha256(truncated).is_err());
}

#[test]
fn raw_json_bytes_never_panic_the_gated_decoder() {
    for payload in [&b""[..], b"{}", b"{\"format_version\":27}", b"\x00\xff\xfe"] {
        assert!(
            hares_core::DwellingCheckpoint::deserialize_gated(payload).is_err(),
            "arbitrary bytes cannot decode into a checkpoint: {payload:?}"
        );
    }
}
