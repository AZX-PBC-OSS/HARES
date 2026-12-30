//! Shared plumbing for the HARES parser fuzz targets.
//!
//! The production entry points split into two shapes: path-backed parsers
//! (HPXML, weather, schedule CSV) and string-backed parsers (URDB JSON, the
//! TOML config). This module adapts arbitrary fuzz bytes to each shape and
//! holds the checkpoint framing that lets the integrity-gated decoders be
//! reached rather than rejected at their checksums.

use std::io::Write;
use std::path::Path;

/// Write `data` to a temporary file whose `suffix` the parser dispatches on
/// (`.xml`, `.epw`, `.csv`) and hand its path to `parse`. The file is removed
/// when it drops, so a fuzz process leaves no scratch state behind.
fn with_file<R>(suffix: &str, data: &[u8], parse: impl FnOnce(&Path) -> R) -> R {
    let mut file = tempfile::Builder::new()
        .prefix("hares-fuzz-")
        .suffix(suffix)
        .tempfile()
        .expect("create the fuzz input file");
    file.write_all(data).expect("write the fuzz input");
    parse(file.path())
}

/// `hares_input::parse_hpxml` over arbitrary bytes.
pub fn parse_hpxml(data: &[u8]) {
    with_file(".xml", data, |path| {
        let _ = hares_input::parse_hpxml(path);
    });
}

/// `hares_input::parse_weather` across the extension-dispatched formats: EPW
/// via `.epw`, and the sniffed PSM3/TMY3/ResStock CSV formats via `.csv`.
pub fn parse_weather(data: &[u8]) {
    with_file(".epw", data, |path| {
        let _ = hares_input::parse_weather(path);
    });
    with_file(".csv", data, |path| {
        let _ = hares_input::parse_weather(path);
    });
}

/// `hares_input::parse_schedule_csv` in the shape its production callers use.
pub fn parse_schedule_csv(data: &[u8]) {
    with_file(".csv", data, |path| {
        let _ = hares_input::parse_schedule_csv(path, &[], None, None);
    });
}

/// `hares_input::parse_resstock_csv`, the simplified 8-column weather CSV the
/// schedule/ResStock CSV surface also carries.
pub fn parse_resstock_csv(data: &[u8]) {
    with_file(".csv", data, |path| {
        let _ = hares_input::parse_resstock_csv(path, 0.0, 0.0, 0.0, 0.0);
    });
}

/// `hares_tariff::parse_urdb` over arbitrary bytes.
pub fn parse_urdb(data: &[u8]) {
    let json = String::from_utf8_lossy(data);
    let _ = hares_tariff::parse_urdb(&json);
}

/// `SimulationConfig::from_toml` plus the removed-key gates for both TOML
/// scopes, so the removed-key tables are exercised independently of the
/// deserializer's own rejection.
pub fn parse_config_toml(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let _ = hares_input::SimulationConfig::from_toml(&text);
    if let Ok(table) = toml::from_str::<toml::Table>(&text) {
        let _ = hares_input::check_removed_toml_keys(
            &table,
            hares_input::KeyScope::SimulationConfig,
            "the simulation table",
        );
        let _ = hares_input::check_removed_toml_keys(
            &table,
            hares_input::KeyScope::DwellingTable,
            "the dwelling table",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::with_file;
    use hares_input::WeatherFormat;

    #[test]
    fn hpxml_seed_corpus_parses_a_building() {
        with_file(
            ".xml",
            include_bytes!("../corpus/parse_hpxml/minimal.xml"),
            |path| {
                hares_input::parse_hpxml(path).expect("the HPXML seed must parse a building");
            },
        );
    }

    #[test]
    fn schedule_seed_corpus_parses_a_time_series() {
        with_file(
            ".csv",
            include_bytes!("../corpus/parse_schedule_csv/minimal.csv"),
            |path| {
                hares_input::parse_schedule_csv(path, &[], None, None)
                    .expect("the schedule seed must parse a time series");
            },
        );
    }

    #[test]
    fn config_seed_corpus_parses_a_simulation_config() {
        hares_input::SimulationConfig::from_toml(include_str!(
            "../corpus/parse_config_toml/minimal.toml"
        ))
        .expect("the TOML seed must parse and validate a simulation config");
    }

    #[test]
    fn urdb_seed_corpus_parses_a_complete_tariff() {
        let tariff = hares_tariff::parse_urdb(include_str!("../corpus/parse_urdb/minimal.json"))
            .expect("the URDB seed must pass structural validation and parse");
        assert_eq!(tariff.tou_schedule.len(), 1);
    }

    #[test]
    fn weather_seed_corpus_parses_successfully() {
        for (suffix, seed) in [
            (
                ".epw",
                &include_bytes!("../corpus/parse_weather/minimal.epw")[..],
            ),
            (
                ".csv",
                &include_bytes!("../corpus/parse_weather/minimal.csv")[..],
            ),
            (
                ".csv",
                &include_bytes!("../corpus/parse_weather/psm3.csv")[..],
            ),
            (
                ".csv",
                &include_bytes!("../corpus/parse_weather/tmy3.csv")[..],
            ),
        ] {
            with_file(suffix, seed, |path| {
                hares_input::parse_weather(path).expect("weather seed must parse");
            });
        }
    }

    #[test]
    fn weather_seed_corpus_reaches_each_csv_format() {
        let cases: [(&[u8], WeatherFormat); 3] = [
            (
                include_bytes!("../corpus/parse_weather/minimal.csv"),
                WeatherFormat::ResStockCsv,
            ),
            (
                include_bytes!("../corpus/parse_weather/psm3.csv"),
                WeatherFormat::Psm3,
            ),
            (
                include_bytes!("../corpus/parse_weather/tmy3.csv"),
                WeatherFormat::Tmy3,
            ),
        ];
        for (seed, expected) in cases {
            let actual = with_file(".csv", seed, |path| {
                hares_input::detect_weather_format(path).expect("weather seed must be recognised")
            });
            assert_eq!(actual, expected);
        }
    }
}

pub mod checkpoint {
    //! The checkpoint decoders' integrity framings.
    //!
    //! A raw mutated byte stream is rejected by the SHA-256/CRC32 gates before
    //! any deserializer runs, so fuzzing raw bytes alone would never reach the
    //! JSON or postcard decoders. [`decode`] therefore also wraps the payload
    //! in a frame whose checksum is recomputed, which is exactly the shape a
    //! genuine (if corrupt) checkpoint has. The `HARESFS\0` fleet frame's wire
    //! envelope is built the same way, so `FleetSnapshot::from_bytes` reaches
    //! its directory walk and inner postcard decoder.

    /// A representative checkpoint payload for the postcard decoders: a mix of
    /// varint, sequence, float and string decoding so the postcard
    /// deserializer's paths are exercised, not just its CRC gate.
    #[derive(Debug, PartialEq, serde::Deserialize, serde::Serialize)]
    pub struct CheckpointProbe {
        pub id: u32,
        pub ratio: f64,
        pub values: Vec<f64>,
        pub label: String,
    }

    /// The expected postcard checkpoint version for the probe type.
    pub const PROBE_VERSION: u32 = 1;

    /// One decode path per input, selected by `arbitrary` so a single corpus
    /// covers the integrity-gated inner decoders (the SHA-256/JSON path, the
    /// postcard and versioned-postcard paths, and the `HARESFS\0` fleet frame)
    /// and the raw rejection gates.
    ///
    /// The variant order is the `arbitrary` derive's selection index, and
    /// that selection is `(u32 * variant_count) >> 32`: appending a variant
    /// re-maps the committed corpus seeds' selector words, so a new variant
    /// updates those seeds in the same change.
    #[derive(Debug, arbitrary::Arbitrary)]
    pub enum CheckpointFrame {
        /// Raw bytes through the SHA-256 gate (`checksum::verify_sha256`).
        RawSha256,
        /// Raw bytes straight into the version-gated JSON decoder.
        RawJson,
        /// A valid SHA-256 frame around the payload, then the JSON decoder.
        FramedJson,
        /// Raw bytes into the CRC-checked postcard decoder.
        RawPostcard,
        /// A valid CRC32 frame around the payload, then postcard.
        FramedPostcard,
        /// A version-prefixed valid CRC32 frame, then the versioned decoder.
        FramedVersionedPostcard,
        /// Raw bytes into `FleetSnapshot::from_bytes`, the `HARESFS\0`
        /// frame decoder: reaches its length, magic and CRC gates.
        RawFleetSnapshot,
        /// A structurally valid `HARESFS\0` frame around the payload, then
        /// `FleetSnapshot::from_bytes`: reaches the directory walk and the
        /// inner postcard decoder instead of stopping at the CRC gate.
        FramedFleetSnapshot,
        /// A version-prefixed valid CRC32 frame, then the multi-head
        /// mini-split versioned decoder and its checkpoint invariant
        /// validation.
        FramedMultiHeadCheckpoint,
    }

    /// Append the CRC32/ISCSI little-endian suffix `postcard::from_bytes_crc32`
    /// expects, so the payload passes the integrity gate and reaches postcard's
    /// deserializer.
    #[must_use]
    pub fn crc_frame(payload: &[u8]) -> Vec<u8> {
        let crc = crc::Crc::<u32>::new(&crc::CRC_32_ISCSI);
        let mut digest = crc.digest();
        digest.update(payload);
        let mut framed = Vec::with_capacity(payload.len() + 4);
        framed.extend_from_slice(payload);
        framed.extend_from_slice(&digest.finalize().to_le_bytes());
        framed
    }

    /// A version-prefixed CRC32 frame, the `load_versioned` layout.
    #[must_use]
    pub fn versioned_crc_frame(payload: &[u8], version: u32) -> Vec<u8> {
        let mut framed = version.to_le_bytes().to_vec();
        framed.extend_from_slice(&crc_frame(payload));
        framed
    }

    /// The `HARESFS\0` frame's fixed magic and envelope version, repeated
    /// here because the decoder's own constants are private to its crate.
    /// The frame layout this builder writes is the wire contract the decoder
    /// validates; a layout change updates both together.
    const FLEET_MAGIC: [u8; 8] = *b"HARESFS\0";
    const FLEET_ENVELOPE_VERSION: u16 = 4;
    /// The most directory entries a framed fleet input carries: enough for
    /// the walk to see a multi-entry directory while keeping each framed
    /// input small.
    const FLEET_MAX_ENTRIES: usize = 4;

    /// Wrap `payload` in a structurally valid `HARESFS\0` frame so
    /// `FleetSnapshot::from_bytes` reaches the directory walk and the inner
    /// postcard decoder rather than stopping at the checksum gate.
    ///
    /// The first payload byte selects the entry count (1..=`FLEET_MAX_ENTRIES`);
    /// the remaining bytes are split across that many strictly ascending
    /// entries as their payloads. Every other header field is a valid
    /// constant, and the CRC-32/ISCSI trailer is recomputed, so the frame
    /// passes the length, magic, CRC, envelope, version, directory-bound and
    /// trailing-byte checks. The payload bytes themselves are arbitrary, so
    /// the postcard decoder's rejection paths are exercised.
    #[must_use]
    pub fn fleet_snapshot_frame(payload: &[u8]) -> Vec<u8> {
        let entry_count =
            1 + usize::from(payload.first().copied().unwrap_or(0)) % FLEET_MAX_ENTRIES;
        let body = &payload[payload.len().min(1)..];
        let mut frame = Vec::with_capacity(52 + entry_count * 24 + body.len() + 4);
        frame.extend_from_slice(&FLEET_MAGIC);
        frame.extend_from_slice(&FLEET_ENVELOPE_VERSION.to_le_bytes());
        frame.extend_from_slice(&0u16.to_le_bytes());
        frame.extend_from_slice(&hares_core::CHECKPOINT_VERSION.to_le_bytes());
        frame.extend_from_slice(&(entry_count as u64).to_le_bytes());
        frame.extend_from_slice(&0u64.to_le_bytes());
        frame.extend_from_slice(&0u64.to_le_bytes());
        frame.extend_from_slice(&0.0f64.to_bits().to_le_bytes());
        frame.extend_from_slice(&(entry_count as u32).to_le_bytes());
        for index in 0..entry_count {
            let start = index * body.len() / entry_count;
            let end = (index + 1) * body.len() / entry_count;
            frame.extend_from_slice(&(index as u64).to_le_bytes());
            frame.extend_from_slice(&0i64.to_le_bytes());
            frame.extend_from_slice(&((end - start) as u64).to_le_bytes());
        }
        frame.extend_from_slice(body);
        let crc = crc::Crc::<u32>::new(&crc::CRC_32_ISCSI).checksum(&frame);
        frame.extend_from_slice(&crc.to_le_bytes());
        frame
    }

    /// The observable result of the decoder arm [`decode`] ran.
    #[derive(Debug)]
    pub enum DecodeOutcome {
        /// The arm ran a decoder whose heterogeneous error is discarded.
        Ran,
        /// The fleet-snapshot arm returned its typed decoder verdict.
        FleetSnapshot(std::result::Result<(), hares_fleet::FleetError>),
        /// The multi-head arm returned the framed decode and validation
        /// verdict, carrying the decoded checkpoint on success.
        MultiHeadCheckpoint(
            Box<
                std::result::Result<
                    hares_equipment::hvac::multi_head::checkpoint::MultiHeadCheckpointState,
                    hares_types::HaresError,
                >,
            >,
        ),
    }

    /// Frame `payload` and run the multi-head versioned decoder and its
    /// checkpoint validation, returning the validated state.
    fn decode_multi_head_checkpoint(
        payload: &[u8],
    ) -> std::result::Result<
        hares_equipment::hvac::multi_head::checkpoint::MultiHeadCheckpointState,
        hares_types::HaresError,
    > {
        let framed =
            versioned_crc_frame(payload, hares_equipment::MULTI_HEAD_MSHP_CHECKPOINT_VERSION);
        let decoded = hares_equipment::load_versioned::<
            hares_equipment::hvac::multi_head::checkpoint::MultiHeadCheckpointState,
        >(
            &framed,
            hares_equipment::MULTI_HEAD_MSHP_CHECKPOINT_VERSION,
            "Multi Head Mini Split",
            hares_types::EquipmentId(0),
        )?;
        decoded.validate("Multi Head Mini Split", &decoded.topology)?;
        Ok(decoded)
    }

    /// Drive the decode path `frame` names over `payload`. Fleet and
    /// multi-head arms return their decoder outcomes so deterministic tests
    /// can prove which gate rejected the input or that the committed seed
    /// decoded and validated; the other arms keep discarding their decoders'
    /// heterogeneous error types.
    pub fn decode(frame: CheckpointFrame, payload: &[u8]) -> DecodeOutcome {
        match frame {
            CheckpointFrame::RawSha256 => {
                let _ = hares_core::checksum::verify_sha256(payload);
            }
            CheckpointFrame::RawJson => {
                let _ = hares_core::DwellingCheckpoint::deserialize_gated(payload);
            }
            CheckpointFrame::FramedJson => {
                let framed = hares_core::checksum::write_with_sha256(payload);
                if let Ok(content) = hares_core::checksum::verify_sha256(&framed) {
                    let _ = hares_core::DwellingCheckpoint::deserialize_gated(content);
                }
            }
            CheckpointFrame::RawPostcard => {
                let _ = hares_equipment::load_postcard::<CheckpointProbe>(payload);
            }
            CheckpointFrame::FramedPostcard => {
                let _ = hares_equipment::load_postcard::<CheckpointProbe>(&crc_frame(payload));
            }
            CheckpointFrame::FramedVersionedPostcard => {
                let framed = versioned_crc_frame(payload, PROBE_VERSION);
                let _ = hares_equipment::load_versioned::<CheckpointProbe>(
                    &framed,
                    PROBE_VERSION,
                    "CheckpointProbe",
                    hares_types::EquipmentId(0),
                );
            }
            CheckpointFrame::RawFleetSnapshot => {
                return DecodeOutcome::FleetSnapshot(
                    hares_fleet::FleetSnapshot::from_bytes(payload).map(|_| ()),
                );
            }
            CheckpointFrame::FramedFleetSnapshot => {
                let framed = fleet_snapshot_frame(payload);
                return DecodeOutcome::FleetSnapshot(
                    hares_fleet::FleetSnapshot::from_bytes(&framed).map(|_| ()),
                );
            }
            CheckpointFrame::FramedMultiHeadCheckpoint => {
                return DecodeOutcome::MultiHeadCheckpoint(Box::new(decode_multi_head_checkpoint(
                    payload,
                )));
            }
        }
        DecodeOutcome::Ran
    }
}
