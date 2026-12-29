//! Deterministic proof that the `checkpoint_decode` target reaches the inner
//! decoders behind their integrity frames, and that corrupt or truncated
//! frames fail with a typed `Err` rather than a panic.
//!
//! A raw mutated byte stream is rejected by the SHA-256/CRC32 gate before any
//! deserializer runs; these tests drive the *valid-frame* path (checksum
//! recomputed over the mutated payload) so the inner JSON, postcard, and fleet
//! snapshot payload decoders are the code that rejects the input.

use arbitrary::Arbitrary;
use hares_fuzz::checkpoint::{
    CheckpointFrame, CheckpointProbe, DecodeOutcome, PROBE_VERSION, crc_frame,
    fleet_snapshot_frame, versioned_crc_frame,
};
use hares_types::{EquipmentId, HaresError};

/// Split a committed corpus seed exactly as the `checkpoint_decode` target
/// does: the leading bytes select the [`CheckpointFrame`] variant and the
/// remainder is the payload handed to that variant's decoder.
fn split_seed(seed: &[u8]) -> (CheckpointFrame, &[u8]) {
    let mut input = arbitrary::Unstructured::new(seed);
    let frame = CheckpointFrame::arbitrary(&mut input).expect("a seed selects a frame variant");
    (frame, input.take_rest())
}

/// The bare version probe a committed JSON checkpoint seed carries, derived
/// from the live version so a future checkpoint bump cannot leave a seed
/// stalled at the version gate.
fn current_version_probe_json() -> Vec<u8> {
    format!("{{\"format_version\":{}}}", hares_core::CHECKPOINT_VERSION).into_bytes()
}

/// Asserts the JSON content clears the version gate and fails inside the
/// schema-dependent `DwellingCheckpoint` decoder.
fn assert_reaches_inner_checkpoint_decoder(json_content: &[u8]) {
    let err = hares_core::DwellingCheckpoint::deserialize_gated(json_content)
        .expect_err("an incomplete checkpoint cannot deserialize");
    let HaresError::Io(message) = &err else {
        panic!("expected a checkpoint parse error, got: {err:?}");
    };
    assert!(
        message.contains("checkpoint parse failed"),
        "the JSON seed must clear the version gate and fail in the schema decoder, got: {message}"
    );
    assert!(
        !message.contains("version mismatch"),
        "the JSON seed must not stop at the version gate, got: {message}"
    );
}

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
    let version_probe = current_version_probe_json();
    for payload in [&b""[..], b"{}", version_probe.as_slice(), b"\x00\xff\xfe"] {
        assert!(
            hares_core::DwellingCheckpoint::deserialize_gated(payload).is_err(),
            "arbitrary bytes cannot decode into a checkpoint: {payload:?}"
        );
    }
}

/// The framed fleet input passes every wire gate and reaches the inner
/// postcard decoder: the rejection names the payload decode rather than the
/// magic, checksum, version or directory gate, so the fuzz arm exercises the
/// decoder's accept path instead of stopping at the checksum.
#[test]
fn framed_fleet_snapshot_reaches_the_postcard_decoder() {
    let DecodeOutcome::FleetSnapshot(Err(err)) = hares_fuzz::checkpoint::decode(
        CheckpointFrame::FramedFleetSnapshot,
        b"not a fleet payload",
    ) else {
        panic!("the fleet arm must return its typed decoder error");
    };
    let hares_fleet::FleetError::MalformedSnapshot { message } = err else {
        panic!("expected a malformed-frame error, got: {err:?}");
    };
    assert!(
        message.contains("payload decode failed"),
        "the framed input must reach the payload decoder, got: {message}"
    );
}

/// A stale checksum or a flipped magic is rejected before any payload decode,
/// so the frame builder cannot silently produce an input the decoder accepts
/// for the wrong reason.
#[test]
fn fleet_snapshot_frames_are_rejected_on_bad_crc_and_magic() {
    let framed = fleet_snapshot_frame(b"payload");

    let mut bad_crc = framed.clone();
    let last = bad_crc.len() - 1;
    bad_crc[last] ^= 0xFF;
    assert!(matches!(
        hares_fleet::FleetSnapshot::from_bytes(&bad_crc),
        Err(hares_fleet::FleetError::MalformedSnapshot { .. })
    ));

    let mut bad_magic = framed.clone();
    bad_magic[0] ^= 0xFF;
    assert!(matches!(
        hares_fleet::FleetSnapshot::from_bytes(&bad_magic),
        Err(hares_fleet::FleetError::MalformedSnapshot { .. })
    ));
}

/// Raw and truncated bytes never panic the fleet frame decoder.
#[test]
fn raw_fleet_snapshot_bytes_never_panic() {
    for (payload, gate) in [
        (&b""[..], "shorter than"),
        (b"short", "shorter than"),
        (b"HARESFS\0", "shorter than"),
        (&[0xFF; 64], "frame magic"),
        (&[0u8; 56], "frame magic"),
    ] {
        let DecodeOutcome::FleetSnapshot(Err(err)) =
            hares_fuzz::checkpoint::decode(CheckpointFrame::RawFleetSnapshot, payload)
        else {
            panic!("the raw fleet arm must return its typed decoder error");
        };
        let hares_fleet::FleetError::MalformedSnapshot { message } = err else {
            panic!("expected a malformed-frame error, got: {err:?}");
        };
        assert!(
            message.contains(gate),
            "the raw arm must reject at its own wire gate, got: {message}"
        );
    }
}

/// The committed `checkpoint_decode` seeds must reach their intended inner
/// decoder rather than being rejected at a checksum gate or selecting the
/// wrong variant. Each seed carries the 4-byte little-endian selector the
/// locked `arbitrary` derive consumes, so the fuzzer starts from a payload
/// that actually exercises the JSON, SHA-256, postcard and fleet-frame paths.
#[test]
fn committed_seeds_select_their_variant_and_reach_the_inner_decoder() {
    // A raw SHA-256 frame: the selector names `RawSha256`, so the payload
    // must verify its own checksum and yield the JSON content.
    let (frame, payload) = split_seed(include_bytes!("../corpus/checkpoint_decode/sha256_json"));
    assert!(matches!(frame, CheckpointFrame::RawSha256), "got {frame:?}");
    let expected_json = current_version_probe_json();
    let content = hares_core::checksum::verify_sha256(payload)
        .expect("the committed SHA-256 seed must pass its own integrity gate");
    assert_eq!(content, expected_json.as_slice());
    assert_reaches_inner_checkpoint_decoder(content);

    // Bare JSON: the selector names `FramedJson`, so the decoder frames it and
    // then reaches the gated deserializer, which rejects the incomplete
    // checkpoint with a deserializer error rather than a checksum error.
    let (frame, payload) = split_seed(include_bytes!("../corpus/checkpoint_decode/raw_json"));
    assert!(
        matches!(frame, CheckpointFrame::FramedJson),
        "got {frame:?}"
    );
    let framed = hares_core::checksum::write_with_sha256(payload);
    let content = hares_core::checksum::verify_sha256(&framed)
        .expect("the decoder's own SHA-256 frame must verify");
    assert_eq!(content, expected_json.as_slice());
    assert_reaches_inner_checkpoint_decoder(content);

    // A bare postcard payload: the selector names `FramedPostcard`, so the
    // decoder wraps it in a CRC frame that the postcard decoder accepts.
    let (frame, payload) = split_seed(include_bytes!("../corpus/checkpoint_decode/postcard"));
    assert!(
        matches!(frame, CheckpointFrame::FramedPostcard),
        "got {frame:?}"
    );
    let decoded: CheckpointProbe = hares_equipment::load_postcard(&crc_frame(payload))
        .expect("the committed postcard seed must pass the CRC gate and decode");
    assert_eq!(decoded.id, 5);
    assert!(decoded.values.is_empty());
    assert!(decoded.label.is_empty());

    // A framed fleet snapshot: the selector names `FramedFleetSnapshot`, so
    // the decoder wraps the payload in a valid `HARESFS\0` envelope whose
    // wire gates all pass and the inner postcard decoder rejects the payload.
    let (frame, payload) = split_seed(include_bytes!("../corpus/checkpoint_decode/fleet_snapshot"));
    assert!(
        matches!(frame, CheckpointFrame::FramedFleetSnapshot),
        "got {frame:?}"
    );
    let DecodeOutcome::FleetSnapshot(Err(err)) = hares_fuzz::checkpoint::decode(frame, payload)
    else {
        panic!("the fleet seed must return a typed decoder error");
    };
    let hares_fleet::FleetError::MalformedSnapshot { message } = err else {
        panic!("expected a malformed-frame error, got: {err:?}");
    };
    assert!(
        message.contains("payload decode failed"),
        "the fleet seed must reach the payload decoder, got: {message}"
    );

    // A multi-head checkpoint: the selector names `FramedMultiHeadCheckpoint`,
    // so the decoder frames the payload and decodes it into a valid
    // `MultiHeadCheckpointState` that passes checkpoint validation.
    let (frame, payload) = split_seed(include_bytes!(
        "../corpus/checkpoint_decode/multi_head_checkpoint"
    ));
    assert!(
        matches!(frame, CheckpointFrame::FramedMultiHeadCheckpoint),
        "got {frame:?}"
    );
    let decoded = match hares_fuzz::checkpoint::decode(frame, payload) {
        DecodeOutcome::MultiHeadCheckpoint(result) => (*result).expect(
            "the committed multi-head seed must decode and validate through the multi-head arm",
        ),
        other => panic!("expected the multi-head arm outcome, got {other:?}"),
    };
    assert_eq!(
        decoded.topology.len(),
        2,
        "the committed seed carries the two-head fixture topology"
    );
}

fn load_multi_head_checkpoint(
    framed: &[u8],
) -> Result<hares_equipment::hvac::multi_head::checkpoint::MultiHeadCheckpointState, HaresError> {
    hares_equipment::load_versioned(
        framed,
        hares_equipment::MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
        "Multi Head Mini Split",
        EquipmentId(0),
    )
}

#[test]
fn multi_head_checkpoint_frame_round_trips_and_rejects_malformed_payloads() {
    let (frame, payload) = split_seed(include_bytes!(
        "../corpus/checkpoint_decode/multi_head_checkpoint"
    ));
    assert!(
        matches!(frame, CheckpointFrame::FramedMultiHeadCheckpoint),
        "got {frame:?}"
    );
    let decoded = match hares_fuzz::checkpoint::decode(frame, payload) {
        DecodeOutcome::MultiHeadCheckpoint(result) => {
            (*result).expect("the valid seed must decode and validate through the multi-head arm")
        }
        other => panic!("expected the multi-head arm outcome, got {other:?}"),
    };
    let framed = versioned_crc_frame(payload, hares_equipment::MULTI_HEAD_MSHP_CHECKPOINT_VERSION);
    let reencoded = hares_equipment::try_save_versioned(
        &decoded,
        hares_equipment::MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
        "Multi Head Mini Split",
    )
    .expect("re-encode the decoded state");
    assert_eq!(
        reencoded, framed,
        "checkpoint round-trip must be byte-identical"
    );

    // A valid CRC/version frame around an unterminated varint reaches the
    // postcard decoder and fails there rather than at the integrity gate.
    let malformed = versioned_crc_frame(
        &[0xFF; 8],
        hares_equipment::MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
    );
    let err =
        load_multi_head_checkpoint(&malformed).expect_err("an unterminated varint cannot decode");
    assert!(matches!(err, HaresError::Equipment(_)), "got: {err:?}");
    assert!(
        matches!(
            hares_fuzz::checkpoint::decode(CheckpointFrame::FramedMultiHeadCheckpoint, &[0xFF; 8]),
            DecodeOutcome::MultiHeadCheckpoint(result) if (*result).is_err()
        ),
        "the multi-head arm reports its framed decoder error"
    );

    // A flipped CRC byte is rejected at the integrity gate before decoding.
    let mut bad_crc = framed.clone();
    let last = bad_crc.len() - 1;
    bad_crc[last] ^= 0xFF;
    assert!(load_multi_head_checkpoint(&bad_crc).is_err());
}
