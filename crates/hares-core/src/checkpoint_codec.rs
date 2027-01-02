//! Checkpoint byte codecs and the framed `HARESDC\0` binary snapshot format.
//!
//! JSON remains the default interchange and legacy format; the framed
//! postcard encoding is an opt-in, integrity-checked binary form with
//! automatic dispatch on decode. The frame is deliberately small and
//! fail-closed: magic, envelope version, reserved flags, checkpoint version,
//! payload length and CRC-32/ISCSI are checked before the payload is decoded,
//! and content validation runs before any caller restores the checkpoint.

use std::io::Write;
use std::path::Path;

use hares_types::HaresError;

use crate::checkpoint::{CHECKPOINT_VERSION, DwellingCheckpoint};
use crate::checksum;

/// The checkpoint encoding selected by a save or snapshot call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointCodec {
    Json,
    Postcard,
}

/// The binary snapshot frame's fixed magic.
pub const SNAPSHOT_MAGIC: [u8; 8] = *b"HARESDC\0";
/// The binary snapshot envelope version this build writes and accepts.
pub const SNAPSHOT_ENVELOPE_VERSION: u16 = 1;
/// The fixed binary header length in bytes: magic, envelope version, reserved
/// flags, checkpoint version and payload length.
pub const SNAPSHOT_HEADER_LEN: usize = 24;
/// The binary frame's trailing CRC-32/ISCSI length in bytes.
pub const SNAPSHOT_TRAILER_LEN: usize = 4;
/// The minimum binary frame length: header plus trailer.
pub const SNAPSHOT_MIN_FRAME_LEN: usize = SNAPSHOT_HEADER_LEN + SNAPSHOT_TRAILER_LEN;

/// CRC-32/ISCSI over binary frames, slicing-by-16: the same output bits as
/// the default byte-wise table, an order of magnitude faster over large
/// frames.
static FRAME_CRC: crc::Crc<u32, crc::Table<16>> =
    crc::Crc::<u32, crc::Table<16>>::new(&crc::CRC_32_ISCSI);

const PAYLOAD_LEN_OFFSET: usize = 16;

impl DwellingCheckpoint {
    /// Serializes the checkpoint with the selected codec.
    ///
    /// `Json` returns the unchanged legacy JSON checkpoint bytes. `Postcard`
    /// validates the checkpoint's finite-value invariants and writes the
    /// framed binary form in one pre-sized allocation.
    pub fn to_bytes_with_codec(&self, codec: CheckpointCodec) -> Result<Vec<u8>, HaresError> {
        match codec {
            CheckpointCodec::Json => self.to_json_bytes(),
            CheckpointCodec::Postcard => encode_binary_frame(self),
        }
    }

    /// The initial capacity of a binary frame for this checkpoint.
    #[must_use]
    pub fn estimated_binary_frame_len(&self) -> usize {
        self.postcard_initial_capacity(0)
            .saturating_add(SNAPSHOT_MIN_FRAME_LEN)
    }

    /// Decodes a checkpoint from either the framed binary form or the legacy
    /// JSON form.
    ///
    /// Binary frames are dispatched only on the exact `HARESDC\0` magic.
    /// Otherwise leading ASCII whitespace is skipped and the payload is read
    /// as JSON only when the first byte is `{`; every other input fails with
    /// [`HaresError::Io`] naming both accepted formats.
    pub fn from_bytes_auto(bytes: &[u8]) -> Result<Self, HaresError> {
        if bytes.starts_with(&SNAPSHOT_MAGIC) {
            return decode_binary_frame(bytes);
        }
        let trimmed = bytes.trim_ascii_start();
        if trimmed.first() == Some(&b'{') {
            return Self::deserialize_gated(bytes);
        }
        if trimmed.is_empty() {
            return Err(HaresError::Io(
                "checkpoint parse failed: input is empty; expected a HARESDC\\0 binary frame \
                 or a JSON checkpoint object beginning with '{'"
                    .to_string(),
            ));
        }
        Err(HaresError::Io(
            "checkpoint parse failed: input is neither a HARESDC\\0 binary frame nor a JSON \
             checkpoint object beginning with '{'"
                .to_string(),
        ))
    }

    /// Persists the checkpoint atomically with the SHA-256 file checksum
    /// wrapper and the selected codec.
    ///
    /// The file is written to a same-directory temporary file and renamed
    /// into place, so a failure preserves the existing destination and
    /// leaves no temporary file behind.
    pub fn save_with_codec(&self, path: &Path, codec: CheckpointCodec) -> Result<(), HaresError> {
        let result = (|| -> Result<(), HaresError> {
            let payload = self.to_bytes_with_codec(codec)?;
            let wrapped = checksum::write_with_sha256(&payload);
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let mut temp = tempfile::NamedTempFile::new_in(parent)
                .map_err(|err| HaresError::Io(format!("checkpoint temp create failed: {err}")))?;
            temp.write_all(&wrapped)
                .map_err(|err| HaresError::Io(format!("checkpoint temp write failed: {err}")))?;
            temp.flush()
                .map_err(|err| HaresError::Io(format!("checkpoint temp flush failed: {err}")))?;
            temp.persist(path).map_err(|err| {
                HaresError::Io(format!("checkpoint atomic rename failed: {}", err.error))
            })?;
            Ok(())
        })();

        #[cfg(feature = "observe")]
        {
            match &result {
                Ok(()) => tracing::info!(
                    checkpoint_path = %path.display(),
                    "checkpoint saved successfully",
                ),
                Err(e) => tracing::error!(
                    checkpoint_path = %path.display(),
                    error = %e,
                    "checkpoint save failed",
                ),
            }
        }

        result
    }
}

/// Encodes one checkpoint into the framed binary form with a single
/// pre-sized output allocation.
fn encode_binary_frame(checkpoint: &DwellingCheckpoint) -> Result<Vec<u8>, HaresError> {
    checkpoint.validate_for_json()?;
    let mut frame = Vec::with_capacity(checkpoint.estimated_binary_frame_len());
    frame.extend_from_slice(&SNAPSHOT_MAGIC);
    frame.extend_from_slice(&SNAPSHOT_ENVELOPE_VERSION.to_le_bytes());
    frame.extend_from_slice(&0u16.to_le_bytes());
    frame.extend_from_slice(&CHECKPOINT_VERSION.to_le_bytes());
    frame.extend_from_slice(&0u64.to_le_bytes());
    debug_assert_eq!(frame.len(), SNAPSHOT_HEADER_LEN);

    frame = postcard::to_extend(checkpoint, frame)
        .map_err(|err| HaresError::Io(format!("checkpoint postcard encode failed: {err}")))?;
    let payload_len = frame.len() - SNAPSHOT_HEADER_LEN;
    let payload_len_u64 = u64::try_from(payload_len).map_err(|_| {
        HaresError::Io("checkpoint binary frame payload exceeds the u64 length field".to_string())
    })?;
    frame[PAYLOAD_LEN_OFFSET..SNAPSHOT_HEADER_LEN].copy_from_slice(&payload_len_u64.to_le_bytes());
    let crc = FRAME_CRC.checksum(&frame);
    frame.extend_from_slice(&crc.to_le_bytes());
    Ok(frame)
}

/// Decodes and validates one framed binary checkpoint.
///
/// The checks run in a fixed order before any payload decoding: minimum
/// length and magic, envelope/version/flags/length, CRC-32/ISCSI, postcard
/// payload with its inner version, then content validation.
fn decode_binary_frame(bytes: &[u8]) -> Result<DwellingCheckpoint, HaresError> {
    if bytes.len() < SNAPSHOT_MIN_FRAME_LEN {
        return Err(HaresError::Io(format!(
            "checkpoint binary frame is {} bytes, shorter than the {SNAPSHOT_MIN_FRAME_LEN}-byte minimum",
            bytes.len()
        )));
    }
    if bytes[..SNAPSHOT_MAGIC.len()] != SNAPSHOT_MAGIC {
        return Err(HaresError::Io(
            "checkpoint binary frame magic is not HARESDC\\0".to_string(),
        ));
    }
    let envelope_version = u16::from_le_bytes(
        bytes[8..10]
            .try_into()
            .expect("the minimum length guarantees the fixed header"),
    );
    if envelope_version != SNAPSHOT_ENVELOPE_VERSION {
        return Err(HaresError::Io(format!(
            "unsupported checkpoint binary envelope version {envelope_version}, expected \
             {SNAPSHOT_ENVELOPE_VERSION}"
        )));
    }
    let reserved_flags = u16::from_le_bytes(
        bytes[10..12]
            .try_into()
            .expect("the minimum length guarantees the fixed header"),
    );
    if reserved_flags != 0 {
        return Err(HaresError::Io(format!(
            "checkpoint binary frame reserved flags are {reserved_flags:#06x}, expected 0"
        )));
    }
    let header_version = u32::from_le_bytes(
        bytes[12..16]
            .try_into()
            .expect("the minimum length guarantees the fixed header"),
    );
    if header_version != CHECKPOINT_VERSION {
        return Err(HaresError::Io(format!(
            "checkpoint version mismatch: header={header_version}, expected={CHECKPOINT_VERSION}"
        )));
    }
    let payload_len_u64 = u64::from_le_bytes(
        bytes[PAYLOAD_LEN_OFFSET..SNAPSHOT_HEADER_LEN]
            .try_into()
            .expect("the minimum length guarantees the fixed header"),
    );
    let payload_len = usize::try_from(payload_len_u64).map_err(|_| {
        HaresError::Io(format!(
            "checkpoint binary frame payload length {payload_len_u64} does not fit this platform"
        ))
    })?;
    let expected_len = SNAPSHOT_HEADER_LEN
        .checked_add(payload_len)
        .and_then(|len| len.checked_add(SNAPSHOT_TRAILER_LEN))
        .ok_or_else(|| {
            HaresError::Io(format!(
                "checkpoint binary frame payload length {payload_len_u64} overflows the frame length"
            ))
        })?;
    if bytes.len() != expected_len {
        return Err(HaresError::Io(format!(
            "checkpoint binary frame length {} does not match header payload length {payload_len_u64}: \
             expected {expected_len} bytes",
            bytes.len()
        )));
    }

    let body = &bytes[..bytes.len() - SNAPSHOT_TRAILER_LEN];
    let stored_crc = u32::from_le_bytes(
        bytes[bytes.len() - SNAPSHOT_TRAILER_LEN..]
            .try_into()
            .expect("the length check guarantees a 4-byte trailer"),
    );
    let computed_crc = FRAME_CRC.checksum(body);
    if stored_crc != computed_crc {
        return Err(HaresError::Io(format!(
            "checkpoint binary frame CRC-32/ISCSI mismatch: stored {stored_crc:#010x}, \
             computed {computed_crc:#010x}"
        )));
    }

    let payload = &bytes[SNAPSHOT_HEADER_LEN..SNAPSHOT_HEADER_LEN + payload_len];
    let (checkpoint, remaining) = postcard::take_from_bytes::<DwellingCheckpoint>(payload)
        .map_err(|err| {
            HaresError::Io(format!(
                "checkpoint binary frame postcard decode failed: {err}"
            ))
        })?;
    if !remaining.is_empty() {
        return Err(HaresError::Io(format!(
            "checkpoint binary frame postcard decode left {} trailing payload bytes",
            remaining.len()
        )));
    }
    if checkpoint.format_version != header_version {
        return Err(HaresError::Io(format!(
            "checkpoint version mismatch: header={header_version}, payload={}",
            checkpoint.format_version
        )));
    }
    checkpoint.validate_for_json()?;
    Ok(checkpoint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoint::DwellingCheckpoint;
    use crate::health::RunHealth;
    use hares_envelope::{THERMAL_SNAPSHOT_SCHEMA_VERSION, ThermalSnapshot};
    use hares_input::PhysicsProfile;
    use hares_types::{ElectricalSummary, ZoneId};

    fn empty_thermal() -> ThermalSnapshot {
        ThermalSnapshot {
            schema_version: THERMAL_SNAPSHOT_SCHEMA_VERSION,
            x: vec![],
            last_u: vec![],
            floor_buoyancy_pre_u: vec![],
            lwr_t_prev_c: vec![],
            interior_surface_temps: vec![],
            interior_surface_prev_temps: vec![],
            last_coupling: vec![],
            last_diag_coupling: None,
            active_flow_model: None,
            ventilation_balanced: false,
            ventilation_direction:
                hares_physics::duct_model::MechanicalVentilationDirection::Unknown,
            sensible_recovery_efficiency: 0.0,
            latent_recovery_efficiency: 0.0,
            ventilation_flow_m3_s: 0.0,
            zone_ventilation_flow_m3_s: vec![],
            ideal_capacity_failure_counts: vec![],
            last_good_capacity_w: vec![],
            non_hvac_zone_input_w: vec![],
            non_port_zone_input_w: vec![],
            non_hvac_port_input_w: vec![],
            late_non_hvac_port_input_delta: vec![],
            input_phase: hares_envelope::ThermalInputPhase::Unprepared,
            natural_ventilation_open_fraction_override: None,
            ground_domains: vec![],
            last_mixing: vec![],
        }
    }

    fn checkpoint() -> DwellingCheckpoint {
        DwellingCheckpoint {
            format_version: CHECKPOINT_VERSION,
            bldg_id: 7,
            physics_profile: PhysicsProfile::Fast,
            timestep_index: 4,
            env_equipment_telemetry: std::collections::HashMap::new(),
            env_equipment_core: std::collections::HashMap::new(),
            equipment_states: vec![],
            rng_state: [9; 32],
            thermal: ThermalSnapshot {
                x: vec![-0.0, 0.0, 14.829_037_328_432_975],
                ..empty_thermal()
            },
            humidity_states: vec![(ZoneId(1), 0.007)],
            fluid_states: vec![],
            rng_stream: 1,
            rng_word_pos: 2,
            actor_states: vec![],
            prior_electrical_summary: ElectricalSummary::default(),
            next_ev_driver_stream: 0,
            tariff_state: None,
            billing_summaries: Vec::new(),
            metrics: None,
            reports: Vec::new(),
            health: RunHealth::default(),
            electrical: crate::checkpoint::ElectricalCheckpoint {
                net_active_w: 0.0,
                net_reactive_var: 0.0,
                island_unserved_w: 0.0,
                island_excess_w: 0.0,
                switchover_unserved_energy_j: 0.0,
                buses: Vec::new(),
                island_components: Vec::new(),
                grid: GridStateCheckpoint::default(),
                service: ElectricalServiceCheckpoint::from(hares_types::ElectricalService {
                    main_breaker_a: Some(100),
                    busbar_rating_a: Some(125),
                    ..hares_types::ElectricalService::iec_three_phase_400v()
                }),
            },
            warnings: crate::dwelling::WarningLogSnapshot::default(),
            occupancy_multiplier: 1.0,
            last_external_weather: None,
            weather_tick_override: false,
        }
    }

    use crate::checkpoint::{ElectricalServiceCheckpoint, GridStateCheckpoint};

    fn frame_with_payload(
        header_version: u32,
        payload: &[u8],
        envelope_version: u16,
        flags: u16,
    ) -> Vec<u8> {
        let mut frame = Vec::with_capacity(SNAPSHOT_MIN_FRAME_LEN + payload.len());
        frame.extend_from_slice(&SNAPSHOT_MAGIC);
        frame.extend_from_slice(&envelope_version.to_le_bytes());
        frame.extend_from_slice(&flags.to_le_bytes());
        frame.extend_from_slice(&header_version.to_le_bytes());
        frame.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        frame.extend_from_slice(payload);
        let crc = FRAME_CRC.checksum(&frame);
        frame.extend_from_slice(&crc.to_le_bytes());
        frame
    }

    fn valid_frame(cp: &DwellingCheckpoint) -> Vec<u8> {
        cp.to_bytes_with_codec(CheckpointCodec::Postcard)
            .expect("encode")
    }

    #[test]
    fn json_codec_matches_to_json_bytes() {
        let cp = checkpoint();
        assert_eq!(
            cp.to_bytes_with_codec(CheckpointCodec::Json)
                .expect("json encode"),
            cp.to_json_bytes().expect("to_json_bytes")
        );
    }

    #[test]
    fn binary_frame_has_the_contracted_header_and_round_trips() {
        let cp = checkpoint();
        let frame = valid_frame(&cp);
        assert_eq!(&frame[..8], &SNAPSHOT_MAGIC);
        assert_eq!(u16::from_le_bytes(frame[8..10].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(frame[10..12].try_into().unwrap()), 0);
        assert_eq!(
            u32::from_le_bytes(frame[12..16].try_into().unwrap()),
            CHECKPOINT_VERSION
        );
        let payload_len = u64::from_le_bytes(frame[16..24].try_into().unwrap()) as usize;
        assert_eq!(
            frame.len(),
            SNAPSHOT_HEADER_LEN + payload_len + SNAPSHOT_TRAILER_LEN
        );
        let stored_crc = u32::from_le_bytes(frame[frame.len() - 4..].try_into().unwrap());
        assert_eq!(stored_crc, FRAME_CRC.checksum(&frame[..frame.len() - 4]));
        assert_eq!(
            frame.capacity(),
            cp.estimated_binary_frame_len(),
            "the frame reserves its estimate once"
        );
        assert_eq!(
            cp.estimated_binary_frame_len(),
            cp.postcard_initial_capacity(0) + SNAPSHOT_MIN_FRAME_LEN
        );

        let decoded = DwellingCheckpoint::from_bytes_auto(&frame).expect("decode");
        assert_eq!(decoded, cp);
        assert_eq!(
            decoded.thermal.x[0].to_bits(),
            (-0.0_f64).to_bits(),
            "signed zero keeps its sign bit in the binary frame"
        );
    }

    #[test]
    fn auto_detects_legacy_json_with_leading_whitespace() {
        let cp = checkpoint();
        let json = cp.to_bytes_with_codec(CheckpointCodec::Json).expect("json");
        let mut padded = b"\n \t\r".to_vec();
        padded.extend(json);
        assert_eq!(
            DwellingCheckpoint::from_bytes_auto(&padded).expect("json decode"),
            cp
        );
    }

    #[test]
    fn unknown_and_empty_inputs_name_both_formats() {
        for input in [
            b"".as_slice(),
            b"   \n\t".as_slice(),
            b"not a checkpoint".as_slice(),
        ] {
            let err = DwellingCheckpoint::from_bytes_auto(input)
                .expect_err("unknown input must be refused");
            assert!(matches!(err, HaresError::Io(_)), "{err:?}");
            let msg = err.to_string();
            assert!(msg.contains("HARESDC"), "{msg}");
            assert!(msg.contains("JSON"), "{msg}");
            assert!(msg.contains("checkpoint parse failed"), "{msg}");
        }
    }

    #[test]
    fn tampered_binary_frames_fail_closed_with_the_expected_error_class() {
        let cp = checkpoint();
        let valid = valid_frame(&cp);

        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        let mut truncated = valid.clone();
        truncated.truncate(SNAPSHOT_MIN_FRAME_LEN - 1);
        let mut bad_envelope = valid.clone();
        bad_envelope[8..10].copy_from_slice(&2u16.to_le_bytes());
        let mut nonzero_flags = valid.clone();
        nonzero_flags[10..12].copy_from_slice(&1u16.to_le_bytes());
        let mut bad_header_version = valid.clone();
        bad_header_version[12..16].copy_from_slice(&(CHECKPOINT_VERSION - 1).to_le_bytes());
        let mut length_mismatch = valid.clone();
        length_mismatch[16..24].copy_from_slice(&0u64.to_le_bytes());
        let mut overflow_len = valid.clone();
        overflow_len[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
        let mut bad_crc = valid.clone();
        let last = bad_crc.len() - 5;
        bad_crc[last] ^= 0x01;
        let mut trailing = valid.clone();
        trailing.push(0);

        for (label, input) in [
            ("bad magic", bad_magic),
            ("truncated", truncated),
            ("envelope version", bad_envelope),
            ("nonzero flags", nonzero_flags),
            ("header version", bad_header_version),
            ("payload length mismatch", length_mismatch),
            ("payload length overflow", overflow_len),
            ("crc corruption", bad_crc),
            ("trailing byte", trailing),
        ] {
            let err = DwellingCheckpoint::from_bytes_auto(&input)
                .expect_err("tampered frame must not decode");
            assert!(matches!(err, HaresError::Io(_)), "{label}: {err:?}");
            let msg = err.to_string();
            assert!(!msg.is_empty(), "{label}: error must carry its cause");
        }
    }

    #[test]
    fn rejects_trailing_payload_bytes_inside_a_well_formed_frame() {
        let cp = checkpoint();
        let mut payload = postcard::to_allocvec(&cp).expect("postcard payload");
        payload.push(0);
        let frame = frame_with_payload(CHECKPOINT_VERSION, &payload, SNAPSHOT_ENVELOPE_VERSION, 0);
        let err = DwellingCheckpoint::from_bytes_auto(&frame)
            .expect_err("trailing payload bytes must refuse");
        assert!(matches!(err, HaresError::Io(_)), "{err:?}");
        assert!(err.to_string().contains("trailing"), "{err}");
    }

    #[test]
    fn rejects_header_and_inner_version_mismatch_naming_both() {
        let mut stale = checkpoint();
        stale.format_version = CHECKPOINT_VERSION - 1;
        let payload = postcard::to_allocvec(&stale).expect("stale postcard payload");
        let frame = frame_with_payload(CHECKPOINT_VERSION, &payload, SNAPSHOT_ENVELOPE_VERSION, 0);
        let err = DwellingCheckpoint::from_bytes_auto(&frame)
            .expect_err("inner version mismatch must refuse");
        let msg = err.to_string();
        assert!(matches!(err, HaresError::Io(_)), "{err:?}");
        assert!(
            msg.contains(&format!("header={CHECKPOINT_VERSION}")),
            "{msg}"
        );
        assert!(
            msg.contains(&format!("payload={}", CHECKPOINT_VERSION - 1)),
            "{msg}"
        );
    }

    #[test]
    fn content_validation_failure_is_invalid_state_not_io() {
        let mut cp = checkpoint();
        cp.occupancy_multiplier = -1.0;
        let payload = postcard::to_allocvec(&cp).expect("unvalidated payload");
        let frame = frame_with_payload(CHECKPOINT_VERSION, &payload, SNAPSHOT_ENVELOPE_VERSION, 0);
        let err =
            DwellingCheckpoint::from_bytes_auto(&frame).expect_err("invalid content must refuse");
        assert!(matches!(err, HaresError::InvalidState(_)), "{err:?}");
        assert!(err.to_string().contains("occupancy_multiplier"), "{err}");
    }

    #[test]
    fn missing_physics_profile_is_a_parse_failure() {
        let cp = checkpoint();
        let mut body: serde_json::Value =
            serde_json::to_value(&cp).expect("serialize checkpoint JSON");
        body.as_object_mut()
            .expect("object")
            .remove("physics_profile")
            .expect("physics_profile present");
        let json = serde_json::to_vec(&body).expect("serialize");
        let err = DwellingCheckpoint::from_bytes_auto(&json)
            .expect_err("missing physics profile must fail the parse");
        assert!(matches!(err, HaresError::Io(_)), "{err:?}");
        assert!(err.to_string().contains("checkpoint parse failed"), "{err}");
    }

    #[test]
    fn malformed_postcard_payload_is_io_error() {
        let cp = checkpoint();
        let mut payload = postcard::to_allocvec(&cp).expect("postcard payload");
        payload.truncate(payload.len() / 2);
        let frame = frame_with_payload(CHECKPOINT_VERSION, &payload, SNAPSHOT_ENVELOPE_VERSION, 0);
        let err = DwellingCheckpoint::from_bytes_auto(&frame)
            .expect_err("truncated postcard payload must refuse");
        assert!(matches!(err, HaresError::Io(_)), "{err:?}");
    }
}
