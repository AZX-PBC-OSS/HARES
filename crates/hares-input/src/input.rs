//! The input records a run's provenance carries: what inputs the parse
//! read, and the SHA-256 of the bytes read. A digest is over the content,
//! never over the path: the same bytes at a different path record the same
//! digest, and a path source keeps the path it was read from beside its
//! digest while content keeps the kind it was supplied as.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::weather::WeatherFormat;

/// Where an input came from. A path source keeps the path the input was
/// read from beside its digest; content keeps the content itself (shared,
/// the parse's own allocation), so a replay export writes it verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputRecordSource {
    /// A file the input was read from, kept as metadata beside the digest.
    Path(PathBuf),
    /// Content supplied as text, carried for the replay export.
    Text(Arc<str>),
    /// Content supplied as bytes, carried for the replay export.
    Bytes(Arc<[u8]>),
}

/// One input's record: where it came from and the SHA-256 of the bytes
/// read, computed once when the input is parsed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputRecord {
    pub source: InputRecordSource,
    pub sha256: [u8; 32],
}

impl InputRecord {
    /// Read the file at `path` and record the bytes' digest, the path kept
    /// as metadata.
    ///
    /// # Errors
    ///
    /// [`std::io::Error`] when the file cannot be read.
    pub fn from_path(path: &Path) -> std::io::Result<Self> {
        let bytes = fs::read(path)?;
        Ok(Self {
            source: InputRecordSource::Path(path.to_path_buf()),
            sha256: Sha256::digest(&bytes).into(),
        })
    }

    /// The digest as the 64 char lowercase hex string.
    #[must_use]
    pub fn hex(&self) -> String {
        hex(&self.sha256)
    }

    /// A conservative estimate of the bytes retained by this record and its
    /// source content. Arithmetic saturates at `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        self.estimated_memory_bytes_impl(true)
    }

    /// The record's own retained bytes, excluding text and byte content
    /// shared with its parsed-input handle. Fleet accounting charges that
    /// content through the handle rather than once per provenance clone.
    #[doc(hidden)]
    #[must_use]
    pub fn estimated_memory_bytes_excluding_shared_source(&self) -> usize {
        self.estimated_memory_bytes_impl(false)
    }

    fn estimated_memory_bytes_impl(&self, include_shared_source: bool) -> usize {
        use crate::memory::{add, path_bytes, shared_string_bytes};
        let source = match &self.source {
            InputRecordSource::Path(path) => path_bytes(path),
            InputRecordSource::Text(text) if include_shared_source => shared_string_bytes(text),
            InputRecordSource::Bytes(bytes) if include_shared_source => bytes.len(),
            InputRecordSource::Text(_) | InputRecordSource::Bytes(_) => 0,
        };
        add(std::mem::size_of::<Self>(), source)
    }
}

/// The parsed file inputs a run read: the HPXML, the schedule when it is a
/// file, the weather with its resolved format, and the defaults files. A
/// schedule generated from the HPXML has no record of its own: its inputs
/// are the config and the profiles CSV, both recorded (the HPXML record,
/// and the profiles file in the defaults digest). The defaults digest runs
/// over every defaults file the load read, in load order. A `ZoneManifest`
/// overlay is not recorded here; runs with a manifest carry
/// `ReplayBlocker::ZoneManifest` and fail closed on replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputRecords {
    pub hpxml: InputRecord,
    /// `None` when the schedule is generated from the HPXML.
    pub schedule: Option<InputRecord>,
    pub weather: InputRecord,
    /// The format the weather was parsed as: the detected one for a path
    /// source, the given one for content, so replayed content keeps its
    /// format.
    pub weather_format: WeatherFormat,
    /// The digest over every defaults file the load read, in load order:
    /// each file contributes its relative path, a 0x00 separator and its
    /// bytes.
    pub defaults_files_sha256: [u8; 32],
    /// One record per defaults file a caller replaced before the load.
    pub defaults_replacements: Vec<(String, InputRecord)>,
}

impl InputRecords {
    /// A conservative estimate of the bytes retained by these records,
    /// including replacement source records. Arithmetic saturates at
    /// `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        self.estimated_memory_bytes_impl(true)
    }

    /// The records' own retained bytes, excluding source content already
    /// charged through the parsed-input handles in fleet accounting.
    #[doc(hidden)]
    #[must_use]
    pub fn estimated_memory_bytes_excluding_shared_sources(&self) -> usize {
        self.estimated_memory_bytes_impl(false)
    }

    fn estimated_memory_bytes_impl(&self, include_shared_sources: bool) -> usize {
        use crate::memory::{add, string_bytes, vec_bytes};
        let estimate_record = |record: &InputRecord| {
            if include_shared_sources {
                record.estimated_memory_bytes()
            } else {
                record.estimated_memory_bytes_excluding_shared_source()
            }
        };
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(bytes, estimate_record(&self.hpxml));
        if let Some(schedule) = &self.schedule {
            bytes = add(bytes, estimate_record(schedule));
        }
        bytes = add(bytes, estimate_record(&self.weather));
        bytes = add(bytes, vec_bytes(&self.defaults_replacements));
        for (relative, record) in &self.defaults_replacements {
            bytes = add(bytes, string_bytes(relative));
            bytes = add(bytes, estimate_record(record));
        }
        bytes
    }
}

/// The digest over a defaults load's files, in load order: relative path,
/// a 0x00 separator, bytes, concatenated across the files.
#[must_use]
pub fn defaults_files_digest(log: &[(String, Vec<u8>)]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for (relative_path, bytes) in log {
        hasher.update(relative_path.as_bytes());
        hasher.update([0x00]);
        hasher.update(bytes);
    }
    hasher.finalize().into()
}

/// The bytes as the 64 char lowercase hex string.
#[must_use]
pub fn hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The inverse of [`hex`]: a 64 char lowercase hex string decoded to its
/// 32 bytes. The error names the length or the offending byte; the
/// caller adds its own context.
///
/// # Errors
///
/// The description when `hex` is not 64 lowercase hex characters.
pub fn unhex(hex: &str) -> Result<[u8; 32], String> {
    fn value(c: u8) -> Result<u8, String> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            other => Err(format!("is not lowercase hex at '{}'", other as char)),
        }
    }
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return Err(format!("is {} characters, expected 64", bytes.len()));
    }
    let mut digest = [0u8; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = (value(bytes[index * 2])? << 4) | value(bytes[index * 2 + 1])?;
    }
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_record_hex_is_lowercase_sha256_hex() {
        let record = InputRecord {
            source: InputRecordSource::Bytes(b"abc".as_slice().into()),
            sha256: Sha256::digest(b"abc").into(),
        };
        assert_eq!(
            record.hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn unhex_is_the_inverse_of_hex_and_names_a_malformed_digest() {
        let bytes = Sha256::digest(b"abc").into();
        assert_eq!(unhex(&hex(&bytes)), Ok(bytes));
        assert!(unhex("not-a-digest").unwrap_err().contains("characters"));
        assert!(
            unhex(&"z".repeat(64))
                .unwrap_err()
                .contains("not lowercase hex")
        );
    }

    #[test]
    fn defaults_files_digest_follows_the_load_order_rule() {
        let empty = defaults_files_digest(&[]);
        assert_eq!(
            hex(&empty),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "no files read digests the empty input"
        );

        let mut hasher = Sha256::new();
        hasher.update(b"battery/a.toml");
        hasher.update([0x00]);
        hasher.update(b"alpha = 1\n");
        hasher.update(b"battery/b.toml");
        hasher.update([0x00]);
        hasher.update(b"beta = 2\n");
        let expected: [u8; 32] = hasher.finalize().into();

        let log = vec![
            ("battery/a.toml".to_string(), b"alpha = 1\n".to_vec()),
            ("battery/b.toml".to_string(), b"beta = 2\n".to_vec()),
        ];
        assert_eq!(
            defaults_files_digest(&log),
            expected,
            "each file contributes relative path, 0x00, bytes, in order"
        );

        let reversed = log.iter().rev().cloned().collect::<Vec<_>>();
        assert_ne!(
            defaults_files_digest(&reversed),
            expected,
            "the load order is part of the digest"
        );
    }

    #[test]
    fn input_record_estimator_counts_path_buffer_capacity() {
        let mut record = InputRecord {
            source: InputRecordSource::Path(PathBuf::from("x")),
            sha256: [0u8; 32],
        };
        let before = record.estimated_memory_bytes();
        let InputRecordSource::Path(path) = &mut record.source else {
            unreachable!("the record carries a path source");
        };
        let capacity_before = path.capacity();
        path.reserve(before + 4096);
        let added_capacity = path.capacity() - capacity_before;

        assert!(
            record.estimated_memory_bytes() >= before + added_capacity,
            "reserving owned path storage must grow the conservative estimate"
        );
    }

    #[test]
    fn input_records_estimator_counts_replacement_vector_capacity() {
        let record = InputRecord {
            source: InputRecordSource::Bytes(b"abc".as_slice().into()),
            sha256: Sha256::digest(b"abc").into(),
        };
        let mut records = InputRecords {
            hpxml: record.clone(),
            schedule: None,
            weather: record.clone(),
            weather_format: WeatherFormat::Epw,
            defaults_files_sha256: [0u8; 32],
            defaults_replacements: Vec::new(),
        };
        let before = records.estimated_memory_bytes();
        records.defaults_replacements.reserve(64);
        let added_capacity =
            records.defaults_replacements.capacity() * std::mem::size_of::<(String, InputRecord)>();

        assert!(
            records.estimated_memory_bytes() >= before + added_capacity,
            "reserving replacement record storage must grow the conservative estimate"
        );
    }

    #[test]
    fn input_record_from_path_hashes_the_file_bytes() {
        let dir = tempfile::tempdir().expect("temp directory");
        let path = dir.path().join("input.txt");
        std::fs::write(&path, b"content bytes").expect("write");
        let record = InputRecord::from_path(&path).expect("readable");
        assert_eq!(record.source, InputRecordSource::Path(path.clone()));
        assert_eq!(
            record.sha256[..],
            Sha256::digest(b"content bytes")[..],
            "the digest is over the file's bytes"
        );
    }
}
