//! Fleet snapshot wire format (`HARESFS\0`) and atomic multi-home restore.
//!
//! A [`FleetSnapshot`] carries the selected dwellings' checkpoints beside
//! their snapshot-time runtime sidecars, plus the fleet metadata a restore
//! validates against. [`SteppableFleet::snapshot_state`] and
//! [`SteppableFleet::restore_state`] are the byte-level forms the Python
//! binding drives; [`SteppableFleet::snapshot`] and
//! [`SteppableFleet::restore`] are the typed forms.
//!
//! The frame is fail-closed: length, magic and the trailing CRC-32/ISCSI
//! are checked before any payload is decoded, then the header, the
//! directory bounds and the fleet compatibility gate, all without heap
//! allocation, before the Rayon-parallel payload decode. A restore is
//! two-phase and atomic: every fallible prepare runs under panic isolation
//! on the step pool, and a typed error rolls the fleet back unchanged
//! while a panic or a failed rollback latches the fleet's fatal state and
//! fails every later mutating call closed.

use std::panic::{self, AssertUnwindSafe};

use hares_core::{
    CHECKPOINT_VERSION, Dwelling, DwellingCheckpoint, FleetDwellingRuntimeState,
    PreparedDwellingRestore,
};
use hares_input::PhysicsProfile;
use hares_types::HaresError;
use hares_types::panic_hook::{self, PanicHookGuard};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::memory::{MemoryComponent, check_admission};

use super::steppable::SteppableFleet;
use super::{FleetError, Result};

/// The frame's fixed magic.
pub(super) const MAGIC: [u8; 8] = *b"HARESFS\0";
/// The wire envelope version this build writes and accepts.
pub(super) const ENVELOPE_VERSION: u16 = 4;
/// The fixed header length in bytes: magic, envelope, flags, checkpoint
/// version, fleet length, fleet step, total steps, time resolution, and the
/// directory entry count.
pub(super) const HEADER_LEN: usize = 52;
/// One directory entry's length in bytes: dwelling index, building id and
/// payload length.
pub(super) const DIRECTORY_ENTRY_LEN: usize = 24;
/// The integrity trailer's length in bytes.
pub(super) const CRC_LEN: usize = 4;
/// The minimum frame length: a fixed header and the integrity trailer.
const MIN_FRAME_LEN: usize = HEADER_LEN + CRC_LEN;
/// CRC-32/ISCSI over frames, slicing-by-16: the same output bits as the
/// default byte-wise table, an order of magnitude faster over large frames.
static FRAME_CRC: crc::Crc<u32, crc::Table<16>> =
    crc::Crc::<u32, crc::Table<16>>::new(&crc::CRC_32_ISCSI);

/// The per-entry payload's borrowed encoder: a checkpoint beside its
/// runtime sidecar. `postcard` encodes a struct as its fields in order
/// without field names, so this and the owned decoder below are the same
/// wire shape without cloning either side.
#[derive(Serialize)]
struct FleetDwellingPayloadRef<'a> {
    checkpoint: &'a DwellingCheckpoint,
    runtime: &'a FleetDwellingRuntimeState,
}

/// The per-entry payload's owned decoder.
#[derive(Deserialize)]
pub(super) struct FleetDwellingPayload {
    checkpoint: DwellingCheckpoint,
    runtime: FleetDwellingRuntimeState,
}

/// A typed in-memory snapshot of a [`SteppableFleet`]: the selected
/// dwellings' checkpoints beside their runtime sidecars, with the fleet
/// metadata a restore validates.
pub struct FleetSnapshot {
    pub(super) fleet_len: usize,
    pub(super) current_step: u64,
    pub(super) total_steps: u64,
    pub(super) time_res_s: f64,
    pub(super) entries: Vec<SnapshotEntry>,
    /// Budgeted captures encode directly into the output frame, avoiding a
    /// second set of payload buffers that their checkpoint admission does
    /// not charge. Unbudgeted captures retain the existing parallel encoder.
    direct_encode: bool,
}

impl std::fmt::Debug for FleetSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FleetSnapshot")
            .field("fleet_len", &self.fleet_len)
            .field("current_step", &self.current_step)
            .field("total_steps", &self.total_steps)
            .field("time_res_s", &self.time_res_s)
            .field("entries", &self.entries.len())
            .finish()
    }
}

/// One dwelling's decoded snapshot payload.
#[derive(Debug)]
pub(super) struct SnapshotEntry {
    pub(super) dwelling_index: usize,
    pub(super) bldg_id: i64,
    pub(super) checkpoint: DwellingCheckpoint,
    pub(super) runtime: FleetDwellingRuntimeState,
}

impl FleetSnapshot {
    /// The number of dwellings the source fleet held.
    #[must_use]
    pub fn fleet_len(&self) -> usize {
        self.fleet_len
    }

    /// The source fleet's global step at snapshot time.
    #[must_use]
    pub fn current_step(&self) -> u64 {
        self.current_step
    }

    /// The source fleet's configured timestep count.
    #[must_use]
    pub fn total_steps(&self) -> u64 {
        self.total_steps
    }

    /// The source fleet's timestep resolution in seconds.
    #[must_use]
    pub fn time_res_s(&self) -> f64 {
        self.time_res_s
    }

    /// True when the snapshot covers every dwelling of the source fleet.
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.entries.len() == self.fleet_len
    }

    /// The number of dwellings the snapshot covers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when the snapshot covers no dwellings. A decoded snapshot never
    /// is (the frame requires at least one entry); the method completes the
    /// collection surface.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The covered dwelling indices, in ascending order.
    pub fn indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.entries.iter().map(|entry| entry.dwelling_index)
    }

    /// Serializes the snapshot to its `HARESFS\0` frame.
    ///
    /// # Errors
    ///
    /// [`FleetError::MalformedSnapshot`] when a payload cannot be encoded.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        self.to_bytes_on_pool(None)
    }

    /// Serializes unbudgeted payloads in parallel on the supplied pool,
    /// preserving canonical entry and error order. Budgeted captures encode
    /// directly into the output frame so their admission covers the peak.
    fn to_bytes_on_pool(&self, pool: Option<&rayon::ThreadPool>) -> Result<Vec<u8>> {
        if self.direct_encode {
            return self.to_bytes_direct();
        }
        let encode = || {
            if self.entries.len() <= 1 {
                self.entries.iter().map(encode_entry).collect::<Vec<_>>()
            } else {
                self.entries
                    .par_iter()
                    .map(encode_entry)
                    .collect::<Vec<_>>()
            }
        };
        let encoded = match pool {
            Some(pool) => pool.install(encode),
            None => encode(),
        };
        let payloads = encoded.into_iter().collect::<Result<Vec<_>>>()?;

        let directory_len = payloads.len() * DIRECTORY_ENTRY_LEN;
        let payload_len: usize = payloads.iter().map(Vec::len).sum();
        let total_len = HEADER_LEN + directory_len + payload_len + CRC_LEN;
        debug_assert!(self.entries.len() <= u32::MAX as usize);
        let mut frame = Vec::with_capacity(total_len);
        frame.extend_from_slice(&MAGIC);
        frame.extend_from_slice(&ENVELOPE_VERSION.to_le_bytes());
        frame.extend_from_slice(&0u16.to_le_bytes());
        frame.extend_from_slice(&CHECKPOINT_VERSION.to_le_bytes());
        frame.extend_from_slice(&(self.fleet_len as u64).to_le_bytes());
        frame.extend_from_slice(&self.current_step.to_le_bytes());
        frame.extend_from_slice(&self.total_steps.to_le_bytes());
        frame.extend_from_slice(&self.time_res_s.to_bits().to_le_bytes());
        frame.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for (entry, payload) in self.entries.iter().zip(&payloads) {
            frame.extend_from_slice(&(entry.dwelling_index as u64).to_le_bytes());
            frame.extend_from_slice(&entry.bldg_id.to_le_bytes());
            frame.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        }
        for payload in &payloads {
            frame.extend_from_slice(payload);
        }
        let crc = FRAME_CRC.checksum(&frame);
        frame.extend_from_slice(&crc.to_le_bytes());
        debug_assert_eq!(frame.len(), total_len);
        Ok(frame)
    }

    /// Encodes directly into the final frame, so the payload staging and
    /// output frame never coexist. Budgeted snapshot admission covers the
    /// captured entries and this frame; Python's binding separately charges
    /// its owned output copy.
    pub(super) fn to_bytes_direct(&self) -> Result<Vec<u8>> {
        let initial_capacity =
            usize::try_from(estimated_snapshot_frame_bytes(&self.entries)).unwrap_or(usize::MAX);
        let mut frame = Vec::with_capacity(initial_capacity);
        frame.extend_from_slice(&MAGIC);
        frame.extend_from_slice(&ENVELOPE_VERSION.to_le_bytes());
        frame.extend_from_slice(&0u16.to_le_bytes());
        frame.extend_from_slice(&CHECKPOINT_VERSION.to_le_bytes());
        frame.extend_from_slice(&(self.fleet_len as u64).to_le_bytes());
        frame.extend_from_slice(&self.current_step.to_le_bytes());
        frame.extend_from_slice(&self.total_steps.to_le_bytes());
        frame.extend_from_slice(&self.time_res_s.to_bits().to_le_bytes());
        frame.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        debug_assert!(self.entries.len() <= u32::MAX as usize);
        for entry in &self.entries {
            frame.extend_from_slice(&(entry.dwelling_index as u64).to_le_bytes());
            frame.extend_from_slice(&entry.bldg_id.to_le_bytes());
            // Patch the actual payload length after encoding this entry.
            frame.extend_from_slice(&0u64.to_le_bytes());
        }
        for (position, entry) in self.entries.iter().enumerate() {
            let payload_start = frame.len();
            frame = postcard::to_extend(
                &FleetDwellingPayloadRef {
                    checkpoint: &entry.checkpoint,
                    runtime: &entry.runtime,
                },
                frame,
            )
            .map_err(|err| FleetError::MalformedSnapshot {
                message: format!(
                    "dwelling {} payload encode failed: {err}",
                    entry.dwelling_index
                ),
            })?;
            let payload_len = frame.len() - payload_start;
            let length_offset = HEADER_LEN + position * DIRECTORY_ENTRY_LEN + 16;
            frame[length_offset..length_offset + 8]
                .copy_from_slice(&(payload_len as u64).to_le_bytes());
        }
        let crc = FRAME_CRC.checksum(&frame);
        frame.extend_from_slice(&crc.to_le_bytes());
        debug_assert!(frame.len() <= initial_capacity);
        Ok(frame)
    }

    /// Decodes a snapshot from its `HARESFS\0` frame.
    ///
    /// Every context-free wire and payload check runs before the snapshot is
    /// returned. Fleet compatibility and dwelling-specific restore validation
    /// run later, in [`SteppableFleet::restore`], the only context that has the
    /// live fleet and dwelling rosters to compare against.
    ///
    /// # Errors
    ///
    /// [`FleetError::MalformedSnapshot`] when the frame is truncated, its
    /// magic, CRC, header or directory is invalid, a payload fails to decode
    /// or validate, or the directory and payload metadata disagree.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Self::decode_frame(FrameRef::parse(bytes)?, None, None)
    }

    fn decode_frame(
        frame: FrameRef<'_>,
        pool: Option<&rayon::ThreadPool>,
        target_profiles: Option<&[PhysicsProfile]>,
    ) -> Result<Self> {
        let expected_step = frame.current_step;
        let entries: Vec<FrameEntry<'_>> = frame.entries().collect();
        let decode = || {
            entries
                .into_par_iter()
                .map(|entry| decode_entry(entry, expected_step, target_profiles))
                .collect::<Vec<_>>()
        };
        let decoded = match pool {
            Some(pool) => pool.install(decode),
            None => decode(),
        };
        let entries = decoded.into_iter().collect::<Result<Vec<_>>>()?;
        Ok(Self {
            fleet_len: frame.fleet_len as usize,
            current_step: frame.current_step,
            total_steps: frame.total_steps,
            time_res_s: f64::from_bits(frame.time_res_bits),
            entries,
            direct_encode: false,
        })
    }

    /// The fleet compatibility gate for the typed restore path: the
    /// snapshot's metadata and every entry against the live fleet.
    fn check_fleet_compat(&self, fleet: &SteppableFleet) -> Result<()> {
        check_frame_metadata(
            fleet,
            self.fleet_len as u64,
            self.current_step,
            self.total_steps,
            self.time_res_s.to_bits(),
            self.entries.len() as u32,
        )?;
        let subset = self.entries.len() != self.fleet_len;
        for entry in &self.entries {
            check_target(
                fleet,
                entry.dwelling_index,
                entry.bldg_id,
                entry.checkpoint.timestep_index,
                subset,
            )?;
        }
        Ok(())
    }
}

/// A borrowed, validated view of a frame's header and directory.
///
/// Building it decodes no payload and allocates nothing, so the fleet
/// compatibility gate runs before any payload decode buffer is created.
struct FrameRef<'a> {
    directory: &'a [u8],
    payload_region: &'a [u8],
    fleet_len: u64,
    current_step: u64,
    total_steps: u64,
    time_res_bits: u64,
    entry_count: u32,
}

/// One directory entry's metadata and payload slice.
#[derive(Clone, Copy)]
struct FrameEntry<'a> {
    dwelling_index: usize,
    bldg_id: i64,
    payload: &'a [u8],
}

impl<'a> FrameRef<'a> {
    /// Parses and validates a frame's fixed parts without decoding any
    /// payload.
    ///
    /// # Errors
    ///
    /// [`FleetError::MalformedSnapshot`] naming the first check that fails:
    /// length, magic, CRC-32/ISCSI, envelope version, reserved flags,
    /// checkpoint version, header bounds, directory bounds, ascending
    /// indices, or trailing bytes.
    fn parse(bytes: &'a [u8]) -> Result<Self> {
        if bytes.len() < MIN_FRAME_LEN {
            return Err(malformed(format!(
                "frame is {} bytes, shorter than the {MIN_FRAME_LEN}-byte minimum",
                bytes.len()
            )));
        }
        if bytes[..MAGIC.len()] != MAGIC {
            return Err(malformed("frame magic is not HARESFS\\0"));
        }
        let body = &bytes[..bytes.len() - CRC_LEN];
        let stored_crc = u32::from_le_bytes(
            bytes[bytes.len() - CRC_LEN..]
                .try_into()
                .expect("the length check guarantees a 4-byte trailer"),
        );
        let computed_crc = FRAME_CRC.checksum(body);
        if stored_crc != computed_crc {
            return Err(malformed(format!(
                "frame CRC-32/ISCSI mismatch: stored {stored_crc:#010x}, computed {computed_crc:#010x}"
            )));
        }
        let envelope_version = read_u16(body, 8);
        if envelope_version != ENVELOPE_VERSION {
            return Err(malformed(format!(
                "unsupported envelope version {envelope_version}, expected {ENVELOPE_VERSION}"
            )));
        }
        let reserved_flags = read_u16(body, 10);
        if reserved_flags != 0 {
            return Err(malformed(format!(
                "reserved_flags is {reserved_flags}, expected 0"
            )));
        }
        let checkpoint_version = read_u32(body, 12);
        if checkpoint_version != CHECKPOINT_VERSION {
            return Err(malformed(format!(
                "checkpoint version {checkpoint_version}, expected {CHECKPOINT_VERSION}"
            )));
        }
        let fleet_len = read_u64(body, 16);
        let current_step = read_u64(body, 24);
        let total_steps = read_u64(body, 32);
        let time_res_bits = read_u64(body, 40);
        let entry_count = read_u32(body, 48);
        if fleet_len == 0 {
            return Err(malformed("fleet_len is 0"));
        }
        if fleet_len > usize::MAX as u64 {
            return Err(malformed(format!(
                "fleet_len {fleet_len} does not fit this platform's index type"
            )));
        }
        if entry_count == 0 {
            return Err(malformed("entry_count is 0"));
        }
        if u64::from(entry_count) > fleet_len {
            return Err(malformed(format!(
                "entry_count {entry_count} exceeds fleet_len {fleet_len}"
            )));
        }
        if current_step > total_steps {
            return Err(malformed(format!(
                "fleet_current_step {current_step} exceeds total_steps {total_steps}"
            )));
        }
        let directory_len = (entry_count as usize)
            .checked_mul(DIRECTORY_ENTRY_LEN)
            .ok_or_else(|| malformed("directory length overflows"))?;
        let directory_end = HEADER_LEN
            .checked_add(directory_len)
            .ok_or_else(|| malformed("directory end overflows"))?;
        if directory_end > body.len() {
            return Err(malformed(format!(
                "directory needs {directory_end} bytes but the frame body is {} bytes",
                body.len()
            )));
        }
        let directory = &body[HEADER_LEN..directory_end];
        let payload_region = &body[directory_end..];

        let mut cursor = 0usize;
        let mut previous_index: Option<u64> = None;
        for entry in directory.as_chunks::<DIRECTORY_ENTRY_LEN>().0 {
            let dwelling_index = u64::from_le_bytes(
                entry[0..8]
                    .try_into()
                    .expect("a directory entry is exactly 24 bytes"),
            );
            let payload_len = u64::from_le_bytes(
                entry[16..24]
                    .try_into()
                    .expect("a directory entry is exactly 24 bytes"),
            );
            if dwelling_index >= fleet_len {
                return Err(malformed(format!(
                    "directory dwelling_index {dwelling_index} is out of range for fleet_len {fleet_len}"
                )));
            }
            if let Some(previous) = previous_index
                && dwelling_index <= previous
            {
                return Err(malformed(format!(
                    "directory indices are not strictly ascending: {previous} then {dwelling_index}"
                )));
            }
            previous_index = Some(dwelling_index);
            let payload_len = usize::try_from(payload_len)
                .map_err(|_| malformed("payload length does not fit this platform"))?;
            cursor = cursor
                .checked_add(payload_len)
                .ok_or_else(|| malformed("payload lengths overflow"))?;
            if cursor > payload_region.len() {
                return Err(malformed(format!(
                    "payload lengths sum to {cursor} bytes but the payload region is {} bytes",
                    payload_region.len()
                )));
            }
        }
        if cursor != payload_region.len() {
            return Err(malformed(format!(
                "frame has {} trailing payload bytes",
                payload_region.len() - cursor
            )));
        }
        Ok(Self {
            directory,
            payload_region,
            fleet_len,
            current_step,
            total_steps,
            time_res_bits,
            entry_count,
        })
    }

    /// The directory entries with their payload slices, in wire order. The
    /// per-entry payload offset is the running sum of the preceding payload
    /// lengths, which `parse` proved exactly matches the payload region.
    fn entries(&self) -> impl Iterator<Item = FrameEntry<'a>> + '_ {
        let mut payload_offset = 0usize;
        self.directory
            .as_chunks::<DIRECTORY_ENTRY_LEN>()
            .0
            .iter()
            .map(move |entry| {
                let dwelling_index = u64::from_le_bytes(
                    entry[0..8]
                        .try_into()
                        .expect("a directory entry is exactly 24 bytes"),
                ) as usize;
                let bldg_id = i64::from_le_bytes(
                    entry[8..16]
                        .try_into()
                        .expect("a directory entry is exactly 24 bytes"),
                );
                let payload_len = u64::from_le_bytes(
                    entry[16..24]
                        .try_into()
                        .expect("a directory entry is exactly 24 bytes"),
                ) as usize;
                let start = payload_offset;
                let end = start + payload_len;
                payload_offset = end;
                FrameEntry {
                    dwelling_index,
                    bldg_id,
                    payload: &self.payload_region[start..end],
                }
            })
    }

    /// The pre-decode fleet compatibility gate: the frame's metadata and
    /// directory against the live fleet, with no payload decoded.
    fn check_fleet_compat(&self, fleet: &SteppableFleet) -> Result<()> {
        check_frame_metadata(
            fleet,
            self.fleet_len,
            self.current_step,
            self.total_steps,
            self.time_res_bits,
            self.entry_count,
        )?;
        let subset = u64::from(self.entry_count) != self.fleet_len;
        for entry in self.entries() {
            check_target(
                fleet,
                entry.dwelling_index,
                entry.bldg_id,
                self.current_step,
                subset,
            )?;
        }
        Ok(())
    }
}

/// The metadata half of the fleet compatibility gate, shared by the
/// byte-level (pre-decode) and typed (post-decode) paths.
fn check_frame_metadata(
    fleet: &SteppableFleet,
    fleet_len: u64,
    current_step: u64,
    total_steps: u64,
    time_res_bits: u64,
    entry_count: u32,
) -> Result<()> {
    if let Some(message) = &fleet.fatal_restore_error {
        return Err(FleetError::CorruptedFleet {
            message: message.clone(),
        });
    }
    if fleet_len != fleet.dwellings.len() as u64 {
        return Err(FleetError::SnapshotMismatch {
            message: format!(
                "snapshot holds {fleet_len} dwellings but the fleet has {}",
                fleet.dwellings.len()
            ),
        });
    }
    if total_steps != fleet.total_steps {
        return Err(FleetError::SnapshotMismatch {
            message: format!(
                "snapshot total_steps {total_steps} does not match the fleet's {}",
                fleet.total_steps
            ),
        });
    }
    if time_res_bits != fleet.time_res_s.to_bits() {
        return Err(FleetError::SnapshotMismatch {
            message: format!(
                "snapshot time_res_s {} does not match the fleet's {}",
                f64::from_bits(time_res_bits),
                fleet.time_res_s
            ),
        });
    }
    if current_step > total_steps {
        return Err(FleetError::SnapshotMismatch {
            message: format!(
                "snapshot fleet_current_step {current_step} exceeds its total_steps {total_steps}"
            ),
        });
    }
    if u64::from(entry_count) != fleet_len && current_step != fleet.current_step {
        return Err(FleetError::SnapshotMismatch {
            message: format!(
                "a subset snapshot restores only at its own step: snapshot step {current_step}, \
                 fleet step {}",
                fleet.current_step
            ),
        });
    }
    Ok(())
}

/// One targeted dwelling's half of the fleet compatibility gate. The
/// checkpoint step is the frame's step on the byte-level path and the
/// decoded checkpoint's step on the typed path; both must agree with the
/// live clock for a subset restore.
fn check_target(
    fleet: &SteppableFleet,
    dwelling_index: usize,
    bldg_id: i64,
    checkpoint_step: u64,
    subset: bool,
) -> Result<()> {
    let Some(dwelling) = fleet.dwellings.get(dwelling_index) else {
        return Err(FleetError::NoSuchHome {
            index: dwelling_index,
            len: fleet.dwellings.len(),
        });
    };
    if dwelling.bldg_id != bldg_id {
        return Err(FleetError::SnapshotMismatch {
            message: format!(
                "snapshot dwelling {dwelling_index} has bldg_id {bldg_id} but the fleet's is {}",
                dwelling.bldg_id
            ),
        });
    }
    if dwelling.failed {
        return Err(FleetError::SnapshotFailedDwelling {
            index: dwelling_index,
            bldg_id,
        });
    }
    if subset && dwelling.clock.current_step() != checkpoint_step {
        return Err(FleetError::SnapshotMismatch {
            message: format!(
                "subset snapshot dwelling {dwelling_index} is at step {checkpoint_step} but the \
                 fleet's dwelling is at step {}",
                dwelling.clock.current_step()
            ),
        });
    }
    Ok(())
}

/// Encodes one entry's checkpoint and runtime sidecar, presizing the payload
/// buffer from the checkpoint's payload-proportional capacity tier plus the
/// runtime sidecar's own estimate.
fn encode_entry(entry: &SnapshotEntry) -> Result<Vec<u8>> {
    let initial_capacity = entry
        .checkpoint
        .postcard_initial_capacity(entry.runtime.postcard_payload_estimate());
    postcard::to_extend(
        &FleetDwellingPayloadRef {
            checkpoint: &entry.checkpoint,
            runtime: &entry.runtime,
        },
        Vec::with_capacity(initial_capacity),
    )
    .map_err(|err| FleetError::MalformedSnapshot {
        message: format!(
            "dwelling {} payload encode failed: {err}",
            entry.dwelling_index
        ),
    })
}

/// Captures one selected dwelling under panic isolation: capture is
/// read-only, so a component panic maps to [`FleetError::SnapshotCapture`]
/// with the dwelling's identity and leaves the fleet unpoisoned and usable.
fn capture_entry_isolated(
    dwelling: &Dwelling,
    dwelling_index: usize,
    fleet_step: u64,
) -> Result<SnapshotEntry> {
    let bldg_id = dwelling.bldg_id;
    match panic::catch_unwind(AssertUnwindSafe(|| {
        capture_entry(dwelling, dwelling_index, fleet_step)
    })) {
        Ok(result) => result,
        Err(payload) => Err(FleetError::SnapshotCapture {
            index: dwelling_index,
            bldg_id,
            message: format!(
                "snapshot panicked during capture: {}",
                panic_hook::panic_payload_to_string(payload)
            ),
        }),
    }
}

/// Captures one selected dwelling.
fn capture_entry(
    dwelling: &Dwelling,
    dwelling_index: usize,
    fleet_step: u64,
) -> Result<SnapshotEntry> {
    if dwelling.failed {
        return Err(FleetError::SnapshotFailedDwelling {
            index: dwelling_index,
            bldg_id: dwelling.bldg_id,
        });
    }
    let runtime = dwelling.save_runtime_state();
    runtime
        .validate()
        .map_err(|err| FleetError::SnapshotCapture {
            index: dwelling_index,
            bldg_id: dwelling.bldg_id,
            message: format!("runtime state validation failed: {err}"),
        })?;
    let checkpoint = dwelling
        .save_checkpoint()
        .map_err(|err| FleetError::SnapshotCapture {
            index: dwelling_index,
            bldg_id: dwelling.bldg_id,
            message: err.to_string(),
        })?;
    if checkpoint.timestep_index != fleet_step {
        return Err(FleetError::SnapshotCapture {
            index: dwelling_index,
            bldg_id: dwelling.bldg_id,
            message: format!(
                "dwelling clock step {} disagrees with the fleet's step {fleet_step}",
                checkpoint.timestep_index
            ),
        });
    }
    Ok(SnapshotEntry {
        dwelling_index,
        bldg_id: dwelling.bldg_id,
        checkpoint,
        runtime,
    })
}

/// Decodes one entry's payload. Context-free and matching-profile payloads
/// validate here; a foreign profile reaches dwelling prepare for its typed refusal.
fn decode_entry(
    entry: FrameEntry<'_>,
    expected_step: u64,
    target_profiles: Option<&[PhysicsProfile]>,
) -> Result<SnapshotEntry> {
    let (payload, remaining) = postcard::take_from_bytes::<FleetDwellingPayload>(entry.payload)
        .map_err(|err| FleetError::MalformedSnapshot {
            message: format!(
                "snapshot dwelling {} payload decode failed: {err}",
                entry.dwelling_index
            ),
        })?;
    if !remaining.is_empty() {
        return Err(FleetError::MalformedSnapshot {
            message: format!(
                "snapshot dwelling {} payload left {} trailing bytes",
                entry.dwelling_index,
                remaining.len()
            ),
        });
    }
    if payload.checkpoint.format_version != CHECKPOINT_VERSION {
        return Err(FleetError::MalformedSnapshot {
            message: format!(
                "snapshot dwelling {} checkpoint version {} does not match {CHECKPOINT_VERSION}",
                entry.dwelling_index, payload.checkpoint.format_version
            ),
        });
    }
    if payload.checkpoint.bldg_id != entry.bldg_id {
        return Err(FleetError::MalformedSnapshot {
            message: format!(
                "snapshot dwelling {} directory bldg_id {} disagrees with the payload's {}",
                entry.dwelling_index, entry.bldg_id, payload.checkpoint.bldg_id
            ),
        });
    }
    if payload.checkpoint.timestep_index != expected_step {
        return Err(FleetError::MalformedSnapshot {
            message: format!(
                "snapshot dwelling {} checkpoint step {} disagrees with the frame's step \
                 {expected_step}",
                entry.dwelling_index, payload.checkpoint.timestep_index
            ),
        });
    }
    let matches_target_profile = target_profiles.is_none_or(|profiles| {
        profiles.get(entry.dwelling_index) == Some(&payload.checkpoint.physics_profile)
    });
    if matches_target_profile {
        payload
            .checkpoint
            .validate_for_json()
            .map_err(|err| FleetError::MalformedSnapshot {
                message: format!(
                    "snapshot dwelling {} checkpoint validation failed: {err}",
                    entry.dwelling_index
                ),
            })?;
        payload
            .runtime
            .validate()
            .map_err(|err| FleetError::MalformedSnapshot {
                message: format!(
                    "snapshot dwelling {} runtime state validation failed: {err}",
                    entry.dwelling_index
                ),
            })?;
    }
    Ok(SnapshotEntry {
        dwelling_index: entry.dwelling_index,
        bldg_id: entry.bldg_id,
        checkpoint: payload.checkpoint,
        runtime: payload.runtime,
    })
}

/// Conservative transient estimate for a snapshot frame: the fixed header
/// and trailing CRC, one directory entry per selected dwelling, and each
/// entry's payload capacity (the checkpoint's conservative postcard capacity
/// beside its runtime sidecar estimate, matching the same capacity `encode_entry`
/// presizes).
pub(super) fn estimated_snapshot_frame_bytes(entries: &[SnapshotEntry]) -> u64 {
    let mut total = (HEADER_LEN + CRC_LEN) as u64;
    total = total.saturating_add((entries.len() as u64).saturating_mul(DIRECTORY_ENTRY_LEN as u64));
    for entry in entries {
        let capacity = entry
            .checkpoint
            .postcard_initial_capacity(entry.runtime.postcard_payload_estimate());
        total = total.saturating_add(u64::try_from(capacity).unwrap_or(u64::MAX));
    }
    total
}

/// Captured checkpoint entries and the directly encoded frame they coexist
/// with when a budgeted snapshot is serialized.
pub(super) fn estimated_snapshot_capture_and_frame_bytes(entries: &[SnapshotEntry]) -> u64 {
    let captured_entries = estimated_snapshot_frame_bytes(entries);
    let encoded_frame = captured_entries;
    captured_entries.saturating_add(encoded_frame)
}

/// Conservative restore staging estimate for a decoded/encoded snapshot
/// entry set: the frame's geometry and payload capacity plus one
/// payload-capacity-sized restore staging allowance for the decoded entries
/// and prepared per-dwelling restore buffers.
pub(super) fn estimated_snapshot_restore_bytes(entries: &[SnapshotEntry]) -> u64 {
    let frame = estimated_snapshot_frame_bytes(entries);
    let mut payload = 0u64;
    for entry in entries {
        let capacity = entry
            .checkpoint
            .postcard_initial_capacity(entry.runtime.postcard_payload_estimate());
        payload = payload.saturating_add(u64::try_from(capacity).unwrap_or(u64::MAX));
    }
    frame.saturating_add(payload)
}

/// The known encoded frame's restore staging estimate from its parsed
/// directory: the 52-byte header, 24-byte directory entries, payload region
/// (checkpoint + runtime sidecars), trailing CRC, plus one payload-region
/// staging allowance for decoded entries and prepared restore buffers.
fn estimated_frame_restore_bytes(frame: &FrameRef<'_>) -> u64 {
    let payload_bytes = u64::try_from(frame.payload_region.len()).unwrap_or(u64::MAX);
    let frame_bytes = ((HEADER_LEN + CRC_LEN) as u64)
        .saturating_add((u64::from(frame.entry_count)).saturating_mul(DIRECTORY_ENTRY_LEN as u64))
        .saturating_add(payload_bytes);
    frame_bytes.saturating_add(payload_bytes)
}

/// A failed Phase-1 prepare: a typed error from the dwelling, or the panic
/// message a caught unwind produced.
enum PrepareFailure {
    Typed(HaresError),
    Panic(String),
}

impl PrepareFailure {
    /// The message when this failure leaves the dwelling's state
    /// untrustworthy: a panic, or a restore whose own rollback failed
    /// ([`HaresError::DwellingCorrupted`]). Every other typed failure left
    /// the dwelling exactly as it was.
    fn fatal_message(&self) -> Option<String> {
        match self {
            PrepareFailure::Panic(message) => {
                Some(format!("restore panicked during prepare: {message}"))
            }
            PrepareFailure::Typed(HaresError::DwellingCorrupted(message)) => Some(message.clone()),
            PrepareFailure::Typed(_) => None,
        }
    }
}

impl SteppableFleet {
    /// Captures a snapshot of the selected dwellings, or of the whole fleet
    /// when `indices` is `None`. Disjoint homes checkpoint in parallel on the
    /// fleet's step pool; exclusive access keeps their non-`Sync` recorder
    /// state isolated even though capture does not change observable state.
    ///
    /// A selection must be non-empty, in range and free of duplicates; the
    /// selected indices are canonicalized into ascending wire order.
    ///
    /// # Errors
    ///
    /// [`FleetError::CorruptedFleet`] when a prior restore poisoned the
    /// fleet, [`FleetError::EmptySnapshotSelection`] or
    /// [`FleetError::DuplicateSnapshotSelection`] for a bad selection,
    /// [`FleetError::NoSuchHome`] for an out-of-range index,
    /// [`FleetError::SnapshotFailedDwelling`] or
    /// [`FleetError::SnapshotCapture`] when a selected dwelling cannot be
    /// snapshotted, and [`FleetError::MemoryBudgetExceeded`] with
    /// [`MemoryComponent::Checkpoint`] when a configured memory budget cannot
    /// fit the snapshot transient.
    pub fn snapshot(&mut self, indices: Option<&[usize]>) -> Result<FleetSnapshot> {
        let snapshot = self.capture_snapshot(indices)?;
        if self.memory_budget.is_some() {
            let checkpoint = estimated_snapshot_capture_and_frame_bytes(&snapshot.entries);
            self.admit_checkpoint_bytes(
                checkpoint,
                format!(
                    "snapshot capture and later direct encoding of {} selected dwelling(s) need \
                     {checkpoint} B of checkpoint transient memory",
                    snapshot.entries.len()
                ),
            )?;
        }
        Ok(snapshot)
    }

    /// Captures a snapshot and serializes it to its `HARESFS\0` frame.
    ///
    /// A configured memory budget admits the captured entries and snapshot
    /// frame estimate before any payload is encoded; an over-budget snapshot
    /// refuses with
    /// [`MemoryComponent::Checkpoint`] and changes nothing.
    ///
    /// # Errors
    ///
    /// As [`Self::snapshot`] and [`FleetSnapshot::to_bytes`], plus
    /// [`FleetError::MemoryBudgetExceeded`] for an over-budget checkpoint
    /// transient.
    pub fn snapshot_state(&mut self, indices: Option<&[usize]>) -> Result<Vec<u8>> {
        let snapshot = self.capture_snapshot(indices)?;
        if self.memory_budget.is_some() {
            let checkpoint = estimated_snapshot_capture_and_frame_bytes(&snapshot.entries);
            self.admit_checkpoint_bytes(
                checkpoint,
                format!(
                    "captured entries plus snapshot frame for {} selected dwelling(s) need \
                     {checkpoint} B of checkpoint transient memory",
                    snapshot.entries.len()
                ),
            )?;
        }
        snapshot.to_bytes_on_pool(self.step_pool.as_ref())
    }

    /// [`Self::snapshot_state`] for a binding that copies the encoded frame
    /// into its own bytes object (Python's `PyBytes`): admission covers the
    /// captured entries and frame plus one additional owned copy before
    /// encoding, while a
    /// Rust caller that keeps the returned `Vec<u8>` uses `snapshot_state`
    /// and pays no copy.
    ///
    /// # Errors
    ///
    /// As [`Self::snapshot_state`].
    pub fn snapshot_state_with_owned_copy(&mut self, indices: Option<&[usize]>) -> Result<Vec<u8>> {
        let snapshot = self.capture_snapshot(indices)?;
        if self.memory_budget.is_some() {
            let capture_and_frame = estimated_snapshot_capture_and_frame_bytes(&snapshot.entries);
            // The binding copies the encoded frame into its own bytes object;
            // the actual frame length never exceeds this conservative estimate.
            let output_copy = estimated_snapshot_frame_bytes(&snapshot.entries);
            let checkpoint = capture_and_frame.saturating_add(output_copy);
            self.admit_checkpoint_bytes(
                checkpoint,
                format!(
                    "captured entries, snapshot frame and owned output copy for {} selected \
                     dwelling(s) need {checkpoint} B of checkpoint transient memory",
                    snapshot.entries.len()
                ),
            )?;
        }
        snapshot.to_bytes_on_pool(self.step_pool.as_ref())
    }

    /// Captures the selected dwellings' entries without budget admission;
    /// every public snapshot entry point checks its own transient estimate
    /// before returning or encoding.
    fn capture_snapshot(&mut self, indices: Option<&[usize]>) -> Result<FleetSnapshot> {
        self.check_not_poisoned()?;
        let selected = self.canonical_selection(indices)?;
        // `selected` is strictly ascending and Rayon's indexed `collect`
        // preserves its order, so collecting into `Result<Vec<_>>` reports
        // the lowest failing or panicking dwelling index deterministically.
        let captured = {
            let targets = peel_selected(&mut self.dwellings, &selected);
            let _guard = PanicHookGuard::new();
            let capture = || {
                if targets.len() <= 1 {
                    targets
                        .into_iter()
                        .zip(selected.iter())
                        .map(|(dwelling, &index)| {
                            capture_entry_isolated(dwelling, index, self.current_step)
                        })
                        .collect::<Vec<_>>()
                } else {
                    targets
                        .into_par_iter()
                        .zip(selected.par_iter())
                        .map(|(dwelling, &index)| {
                            capture_entry_isolated(dwelling, index, self.current_step)
                        })
                        .collect::<Vec<_>>()
                }
            };
            match &self.step_pool {
                Some(pool) => pool.install(capture),
                None => capture(),
            }
        };
        let entries = captured.into_iter().collect::<Result<Vec<_>>>()?;
        Ok(FleetSnapshot {
            fleet_len: self.dwellings.len(),
            current_step: self.current_step,
            total_steps: self.total_steps,
            time_res_s: self.time_res_s,
            entries,
            direct_encode: self.memory_budget.is_some(),
        })
    }

    /// Admits a checkpoint transient against a configured memory budget
    /// without reading process memory; `None` budgets skip all accounting.
    fn admit_checkpoint_bytes(&self, checkpoint_bytes: u64, detail: String) -> Result<()> {
        let Some(budget) = self.memory_budget else {
            return Ok(());
        };
        let base = self.resident_memory_account(0);
        let accounted = base.accounted_bytes();
        let attempted = accounted.saturating_add(checkpoint_bytes);
        let (component, unestimable, detail) = if base.has_unestimated_shared {
            (
                MemoryComponent::SharedInputs,
                true,
                "shared input memory cannot be estimated; budgeted checkpoint admission \
                 refuses unestimated shared inputs"
                    .to_string(),
            )
        } else {
            (MemoryComponent::Checkpoint, false, detail)
        };
        check_admission(
            budget,
            component,
            accounted,
            attempted,
            unestimable,
            None,
            None,
            self.dwellings.len(),
            detail,
        )
    }

    /// Restores a decoded snapshot over the selected dwellings.
    ///
    /// A full snapshot rewinds the fleet clock to the snapshot's step; a
    /// subset snapshot restores in place only at the step at which it was
    /// captured (mismatching the fleet's current step returns
    /// [`FleetError::SnapshotMismatch`]). The
    /// restore is atomic: on a typed error the fleet is rolled back
    /// unchanged and the lowest-index failure is returned; a panic in any
    /// phase, a dwelling left inconsistent by a failed internal rollback,
    /// or a failed rollback latches the fatal state and fails closed.
    ///
    /// # Errors
    ///
    /// [`FleetError::CorruptedFleet`] when the fleet is poisoned or the
    /// restore poisoned it, [`FleetError::SnapshotMismatch`] or
    /// [`FleetError::SnapshotFailedDwelling`] when the snapshot does not
    /// match the fleet, and [`FleetError::RestoreFailed`] naming the
    /// lowest-index dwelling whose restore failed.
    pub fn restore(&mut self, snapshot: FleetSnapshot, seed: Option<u64>) -> Result<()> {
        self.check_not_poisoned()?;
        snapshot.check_fleet_compat(self)?;
        if self.memory_budget.is_some() {
            let checkpoint = estimated_snapshot_restore_bytes(&snapshot.entries);
            self.admit_checkpoint_bytes(
                checkpoint,
                format!(
                    "snapshot restore staging for {} dwelling(s) needs {checkpoint} B of \
                     checkpoint transient memory",
                    snapshot.entries.len()
                ),
            )?;
        }
        let current_step = snapshot.current_step;
        self.apply_restore(snapshot.entries, current_step, seed)
    }

    /// Restores a `HARESFS\0` frame over the selected dwellings.
    ///
    /// The frame's wire checks and the fleet compatibility gate both run
    /// before any payload is decoded, so a frame that does not belong to
    /// this fleet is rejected without allocating a decode buffer.
    ///
    /// # Errors
    ///
    /// As [`Self::restore`], plus [`FleetError::MalformedSnapshot`] for a
    /// malformed frame.
    pub fn restore_state(&mut self, bytes: &[u8], seed: Option<u64>) -> Result<()> {
        self.check_not_poisoned()?;
        let frame = FrameRef::parse(bytes)?;
        frame.check_fleet_compat(self)?;
        if self.memory_budget.is_some() {
            let checkpoint = estimated_frame_restore_bytes(&frame);
            self.admit_checkpoint_bytes(
                checkpoint,
                format!(
                    "snapshot frame restore staging ({} bytes, {} dwelling(s)) needs \
                     {checkpoint} B of checkpoint transient memory",
                    bytes.len(),
                    frame.entry_count
                ),
            )?;
        }
        // A foreign profile is refused by dwelling prepare before nested
        // checkpoint or runtime validation. Matching payloads still fail here
        // as malformed frames; standalone decoding above validates every payload.
        let target_profiles: Vec<PhysicsProfile> = self
            .dwellings
            .iter()
            .map(|dwelling| dwelling.sim_config().physics_profile)
            .collect();
        let snapshot =
            FleetSnapshot::decode_frame(frame, self.step_pool.as_ref(), Some(&target_profiles))?;
        let current_step = snapshot.current_step;
        self.apply_restore(snapshot.entries, current_step, seed)
    }

    /// Canonicalizes a selection into strictly ascending, in-range,
    /// duplicate-free dwelling indices.
    fn canonical_selection(&self, indices: Option<&[usize]>) -> Result<Vec<usize>> {
        let len = self.dwellings.len();
        let Some(indices) = indices else {
            return Ok((0..len).collect());
        };
        if indices.is_empty() {
            return Err(FleetError::EmptySnapshotSelection);
        }
        let mut selected = Vec::with_capacity(indices.len());
        for &index in indices {
            if index >= len {
                return Err(FleetError::NoSuchHome { index, len });
            }
            selected.push(index);
        }
        selected.sort_unstable();
        if let Some(pair) = selected.windows(2).find(|pair| pair[0] == pair[1]) {
            return Err(FleetError::DuplicateSnapshotSelection { index: pair[0] });
        }
        Ok(selected)
    }

    /// The atomic restore: Phase 1 in parallel under panic isolation, then
    /// commit, or a canonical-order rollback that leaves the fleet
    /// unchanged, or a fatal latch.
    fn apply_restore(
        &mut self,
        entries: Vec<SnapshotEntry>,
        snapshot_step: u64,
        seed: Option<u64>,
    ) -> Result<()> {
        let full = entries.len() == self.dwellings.len();
        let indices: Vec<usize> = entries.iter().map(|entry| entry.dwelling_index).collect();

        // Phase 1: prepare every target on the step pool (serial for a
        // single target), each prepare isolated from a panic.
        let results: Vec<(
            usize,
            std::result::Result<PreparedDwellingRestore, PrepareFailure>,
        )> = {
            let targets = peel_selected(&mut self.dwellings, &indices);
            let _guard = PanicHookGuard::new();
            let work = || {
                if targets.len() <= 1 {
                    targets
                        .into_iter()
                        .zip(entries.iter())
                        .enumerate()
                        .map(|(position, (dwelling, entry))| {
                            prepare_target(position, dwelling, entry, seed)
                        })
                        .collect()
                } else {
                    targets
                        .into_par_iter()
                        .zip(entries.par_iter())
                        .enumerate()
                        .map(|(position, (dwelling, entry))| {
                            prepare_target(position, dwelling, entry, seed)
                        })
                        .collect()
                }
            };
            match &self.step_pool {
                Some(pool) => pool.install(work),
                None => work(),
            }
        };

        let mut prepared: Vec<(usize, PreparedDwellingRestore)> = Vec::new();
        let mut failures: Vec<(usize, PrepareFailure)> = Vec::new();
        for (position, result) in results {
            match result {
                Ok(prepared_restore) => {
                    prepared.push((entries[position].dwelling_index, prepared_restore));
                }
                Err(failure) => failures.push((position, failure)),
            }
        }

        // A panic or an inconsistent dwelling (a restore whose own rollback
        // failed) latches the fleet fatal: the dwelling's state is unknown,
        // so no later call may trust it.
        if let Some((position, message)) = failures.iter().find_map(|(position, failure)| {
            failure.fatal_message().map(|message| (*position, message))
        }) {
            let cause = match self.rollback_prepared(prepared) {
                Ok(()) => format!("dwelling {}: {message}", entries[position].dwelling_index),
                Err(rollback_message) => format!(
                    "dwelling {}: {message}; {rollback_message}",
                    entries[position].dwelling_index
                ),
            };
            return Err(self.latch_fatal(cause));
        }

        // A typed error with no panic rolls every prepared target back, in
        // canonical order, so the fleet is exactly as it was.
        if !failures.is_empty() {
            let (position, failure) = failures
                .into_iter()
                .next()
                .expect("the failures list is non-empty");
            let PrepareFailure::Typed(source) = failure else {
                unreachable!("fatal failures were handled above");
            };
            let entry = &entries[position];
            if let Err(rollback_message) = self.rollback_prepared(prepared) {
                return Err(self.latch_fatal(format!(
                    "restoring dwelling {} at index {} failed: {source}; {rollback_message}",
                    entry.bldg_id, entry.dwelling_index
                )));
            }
            return Err(FleetError::RestoreFailed {
                index: entry.dwelling_index,
                bldg_id: entry.bldg_id,
                source,
            });
        }

        // Phase 2: every target prepared, so commit in parallel. Core field
        // swaps are infallible, but host/custom equipment callbacks during
        // service propagation can still panic; any commit panic latches the
        // fleet fatal rather than exposing a half-committed fleet.
        let commit_targets: Vec<usize> = prepared.iter().map(|(index, _)| *index).collect();
        let prepared: Vec<PreparedDwellingRestore> =
            prepared.into_iter().map(|(_, prepared)| prepared).collect();
        let commit_panic: Option<(usize, String)> = {
            let targets = peel_selected(&mut self.dwellings, &commit_targets);
            let _guard = PanicHookGuard::new();
            let work = || {
                targets
                    .into_par_iter()
                    .zip(prepared.into_par_iter())
                    .enumerate()
                    .filter_map(|(position, (dwelling, prepared))| {
                        match panic::catch_unwind(AssertUnwindSafe(|| {
                            dwelling.commit_prepared_restore(prepared)
                        })) {
                            Ok(()) => None,
                            Err(payload) => {
                                Some((position, panic_hook::panic_payload_to_string(payload)))
                            }
                        }
                    })
                    .collect::<Vec<_>>()
            };
            let failures = match &self.step_pool {
                Some(pool) => pool.install(work),
                None => work(),
            };
            failures
                .into_iter()
                .min_by_key(|(position, _)| commit_targets[*position])
        };
        if let Some((position, message)) = commit_panic {
            let cause = format!(
                "dwelling {} commit panicked: {message}",
                commit_targets[position]
            );
            return Err(self.latch_fatal(cause));
        }
        if full {
            self.current_step = snapshot_step;
        }
        Ok(())
    }

    /// Latches the fatal-restore state: logs the cause, stores it, and
    /// returns the fail-closed error every later mutating call reproduces.
    fn latch_fatal(&mut self, cause: String) -> FleetError {
        tracing::error!(
            cause = %cause,
            "fleet restore failed fatally: every later mutation fails closed"
        );
        self.fatal_restore_error = Some(cause.clone());
        FleetError::CorruptedFleet { message: cause }
    }

    /// Rolls back every prepared target in canonical index order, returning
    /// the first failure or panic's message. The caller latches the fleet
    /// fatal on `Err`.
    fn rollback_prepared(
        &mut self,
        mut prepared: Vec<(usize, PreparedDwellingRestore)>,
    ) -> std::result::Result<(), String> {
        let _guard = PanicHookGuard::new();
        prepared.sort_by_key(|(index, _)| *index);
        let mut first_failure: Option<String> = None;
        for (index, prepared) in prepared {
            let result = panic::catch_unwind(AssertUnwindSafe(|| {
                self.dwellings[index].rollback_prepared_restore(prepared)
            }));
            let failure = match result {
                Ok(Ok(())) => None,
                Ok(Err(err)) => Some(format!("rollback of dwelling {index} failed: {err}")),
                Err(payload) => Some(format!(
                    "rollback of dwelling {index} panicked: {}",
                    panic_hook::panic_payload_to_string(payload)
                )),
            };
            if let Some(failure) = failure {
                first_failure.get_or_insert(failure);
            }
        }
        match first_failure {
            Some(failure) => Err(failure),
            None => Ok(()),
        }
    }
}

/// Peels the selected dwellings from a mutable slice without `unsafe`.
///
/// `indices` must be strictly ascending and in range; each step skips the
/// gap before the next selected index with `split_at_mut`, takes the
/// element with `split_first_mut`, and continues from the remainder, so
/// every returned reference is disjoint.
fn peel_selected<'a>(dwellings: &'a mut [Dwelling], indices: &[usize]) -> Vec<&'a mut Dwelling> {
    debug_assert!(
        indices.windows(2).all(|pair| pair[0] < pair[1]),
        "selected indices must be strictly ascending"
    );
    let mut selected = Vec::with_capacity(indices.len());
    let mut remaining = dwellings;
    let mut consumed = 0usize;
    for &index in indices {
        debug_assert!(
            index >= consumed && index - consumed < remaining.len(),
            "selected index must be in range"
        );
        let local = index - consumed;
        let (_, rest) = remaining.split_at_mut(local);
        let (head, tail) = rest
            .split_first_mut()
            .expect("a selected index lies within the remaining slice");
        selected.push(head);
        remaining = tail;
        consumed = index + 1;
    }
    selected
}

/// Phase 1 of one target: prepares the dwelling, isolating a panic. The
/// position is the target's index in the restore's entry list.
fn prepare_target(
    position: usize,
    dwelling: &mut Dwelling,
    entry: &SnapshotEntry,
    seed: Option<u64>,
) -> (
    usize,
    std::result::Result<PreparedDwellingRestore, PrepareFailure>,
) {
    let result = match panic::catch_unwind(AssertUnwindSafe(|| {
        dwelling.prepare_checkpoint_restore(&entry.checkpoint, &entry.runtime, seed)
    })) {
        Ok(Ok(prepared)) => Ok(prepared),
        Ok(Err(err)) => Err(PrepareFailure::Typed(err)),
        Err(payload) => Err(PrepareFailure::Panic(panic_hook::panic_payload_to_string(
            payload,
        ))),
    };
    (position, result)
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(
        bytes[offset..offset + 2]
            .try_into()
            .expect("the frame header length was checked"),
    )
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(
        bytes[offset..offset + 4]
            .try_into()
            .expect("the frame header length was checked"),
    )
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(
        bytes[offset..offset + 8]
            .try_into()
            .expect("the frame header length was checked"),
    )
}

fn malformed(message: impl Into<String>) -> FleetError {
    FleetError::MalformedSnapshot {
        message: message.into(),
    }
}
