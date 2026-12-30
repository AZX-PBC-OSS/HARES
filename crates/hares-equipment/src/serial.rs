//! Postcard checkpoint serialization helpers with CRC32 integrity verification.
//!
//! Every blob written through these helpers carries a 4-byte CRC-32/ISCSI
//! suffix appended by `postcard::to_allocvec_crc32`.  On load,
//! `from_bytes_crc32` validates the suffix and returns
//! `Err(PostcardError::CrcMismatch)` on bit-rot corruption.
//!
//! Versioned (`try_save_versioned` / `load_versioned`) helpers additionally
//! prepend a little-endian `u32` version token so that field-type or
//! enum-variant changes in checkpoint structs are caught with a descriptive
//! error rather than a generic postcard failure.

use hares_types::{CoreOutput, EquipmentId, HaresError, OperatingMode, Telemetry};
use serde::{Serialize, de::DeserializeOwned};

/// Stack-only extra non-checkpointed fields captured alongside a built-in
/// equipment's checkpoint blob for lossless in-process rollback.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RollbackExtra {
    None,
    Bool(bool),
    F64(f64),
    OperatingMode(OperatingMode),
    Heater {
        force_ideal_capacity: bool,
        last_backup_er_w: Option<f64>,
    },
    Dehumidifier {
        operating_mode: OperatingMode,
        last_nominal_draw_w: Option<f64>,
        nonpositive_curve_warned: bool,
    },
    Ev(crate::ev::EvRollbackExtra),
}

/// Lossless in-process rollback snapshot for built-in equipment, pairing its
/// persisted checkpoint blob with live step-published [`CoreOutput`],
/// [`Telemetry`], and any non-checkpointed [`RollbackExtra`] fields.
#[derive(Debug)]
pub(crate) struct CoreRollbackSnapshot {
    pub(crate) checkpoint: Vec<u8>,
    pub(crate) core_output: CoreOutput,
    pub(crate) telemetry: Telemetry,
    pub(crate) extra: RollbackExtra,
}

impl CoreRollbackSnapshot {
    fn extra_mismatch(equipment_type: &str, equipment_id: EquipmentId) -> HaresError {
        HaresError::Equipment(format!(
            "{equipment_type} rollback extra kind mismatch for equipment {equipment_id:?}"
        ))
    }

    pub(crate) fn extra_none(
        &self,
        equipment_type: &str,
        equipment_id: EquipmentId,
    ) -> crate::Result<()> {
        match self.extra {
            RollbackExtra::None => Ok(()),
            _ => Err(Self::extra_mismatch(equipment_type, equipment_id)),
        }
    }

    pub(crate) fn extra_bool(
        &self,
        equipment_type: &str,
        equipment_id: EquipmentId,
    ) -> crate::Result<bool> {
        match self.extra {
            RollbackExtra::Bool(v) => Ok(v),
            _ => Err(Self::extra_mismatch(equipment_type, equipment_id)),
        }
    }

    pub(crate) fn extra_f64(
        &self,
        equipment_type: &str,
        equipment_id: EquipmentId,
    ) -> crate::Result<f64> {
        match self.extra {
            RollbackExtra::F64(v) => Ok(v),
            _ => Err(Self::extra_mismatch(equipment_type, equipment_id)),
        }
    }

    pub(crate) fn extra_mode(
        &self,
        equipment_type: &str,
        equipment_id: EquipmentId,
    ) -> crate::Result<OperatingMode> {
        match self.extra {
            RollbackExtra::OperatingMode(mode) => Ok(mode),
            _ => Err(Self::extra_mismatch(equipment_type, equipment_id)),
        }
    }

    pub(crate) fn extra_heater(
        &self,
        equipment_type: &str,
        equipment_id: EquipmentId,
    ) -> crate::Result<(bool, Option<f64>)> {
        match self.extra {
            RollbackExtra::Heater {
                force_ideal_capacity,
                last_backup_er_w,
            } => Ok((force_ideal_capacity, last_backup_er_w)),
            _ => Err(Self::extra_mismatch(equipment_type, equipment_id)),
        }
    }

    pub(crate) fn extra_dehumidifier(
        &self,
        equipment_type: &str,
        equipment_id: EquipmentId,
    ) -> crate::Result<(OperatingMode, Option<f64>, bool)> {
        match self.extra {
            RollbackExtra::Dehumidifier {
                operating_mode,
                last_nominal_draw_w,
                nonpositive_curve_warned,
            } => Ok((
                operating_mode,
                last_nominal_draw_w,
                nonpositive_curve_warned,
            )),
            _ => Err(Self::extra_mismatch(equipment_type, equipment_id)),
        }
    }

    pub(crate) fn extra_ev(
        &self,
        equipment_type: &str,
        equipment_id: EquipmentId,
    ) -> crate::Result<crate::ev::EvRollbackExtra> {
        match self.extra {
            RollbackExtra::Ev(extra) => Ok(extra),
            _ => Err(Self::extra_mismatch(equipment_type, equipment_id)),
        }
    }
}

/// Lossless in-process rollback snapshot for outer cooler wrappers
/// (`GshpCooler`, `WshpCooler`) that fold loop-pump contributions onto an
/// inner [`EquipmentRollback`].
#[derive(Debug)]
pub(crate) struct CoolerWrapperRollback {
    pub(crate) inner: EquipmentRollback,
    pub(crate) core_output: CoreOutput,
    pub(crate) last_nominal_draw_w: Option<f64>,
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "nearly every built-in equipment uses Core; storing it inline avoids an extra heap Box allocation per equipment on every restore"
)]
enum EquipmentRollbackInner {
    Bytes(Vec<u8>),
    Core(CoreRollbackSnapshot),
    CoolerWrapper(Box<CoolerWrapperRollback>),
}

/// Opaque in-process pre-restore backup returned by
/// [`crate::Equipment::save_rollback_state`] and passed to
/// [`crate::Equipment::rollback_state`] when a checkpoint or snapshot restore
/// fails.
///
/// Built-in equipment stores its persisted checkpoint blob alongside in-memory
/// copies of live step-published outputs rather than re-serializing them, so
/// happy-path restores avoid secondary encoding passes and per-channel string
/// allocations. External or host-backed equipment implementations construct a
/// raw-byte backup via [`EquipmentRollback::from_bytes`] and inspect it via
/// [`EquipmentRollback::as_bytes`].
#[derive(Debug)]
pub struct EquipmentRollback {
    inner: EquipmentRollbackInner,
}

impl EquipmentRollback {
    /// Wraps a raw serialized state blob for external or host-backed equipment
    /// implementations.
    #[must_use]
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            inner: EquipmentRollbackInner::Bytes(bytes),
        }
    }

    /// Returns the raw byte slice when this backup was created with
    /// [`Self::from_bytes`], or `None` for structured built-in snapshots.
    #[must_use]
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match &self.inner {
            EquipmentRollbackInner::Bytes(bytes) => Some(bytes.as_slice()),
            EquipmentRollbackInner::Core(_) | EquipmentRollbackInner::CoolerWrapper(_) => None,
        }
    }

    pub(crate) fn from_core(snapshot: CoreRollbackSnapshot) -> Self {
        Self {
            inner: EquipmentRollbackInner::Core(snapshot),
        }
    }

    pub(crate) fn from_cooler_wrapper(
        inner: EquipmentRollback,
        core_output: CoreOutput,
        last_nominal_draw_w: Option<f64>,
    ) -> Self {
        Self {
            inner: EquipmentRollbackInner::CoolerWrapper(Box::new(CoolerWrapperRollback {
                inner,
                core_output,
                last_nominal_draw_w,
            })),
        }
    }

    pub(crate) fn as_core(&self) -> Option<&CoreRollbackSnapshot> {
        match &self.inner {
            EquipmentRollbackInner::Core(snapshot) => Some(snapshot),
            EquipmentRollbackInner::Bytes(_) | EquipmentRollbackInner::CoolerWrapper(_) => None,
        }
    }

    pub(crate) fn as_cooler_wrapper(&self) -> Option<&CoolerWrapperRollback> {
        match &self.inner {
            EquipmentRollbackInner::CoolerWrapper(wrapper) => Some(wrapper),
            EquipmentRollbackInner::Bytes(_) | EquipmentRollbackInner::Core(_) => None,
        }
    }
}

/// Captures a lossless in-process pre-restore backup without secondary
/// serialization or per-channel string allocations.
#[must_use]
pub(crate) fn save_core_rollback(
    checkpoint: Vec<u8>,
    core_output: &CoreOutput,
    telemetry: &Telemetry,
    extra: RollbackExtra,
) -> EquipmentRollback {
    EquipmentRollback::from_core(CoreRollbackSnapshot {
        checkpoint,
        core_output: core_output.clone(),
        telemetry: telemetry.clone(),
        extra,
    })
}

/// Unpacks an in-process [`CoreRollbackSnapshot`] and runs `apply` to reload
/// the checkpoint and restore live `core_output`, telemetry, and extra fields.
pub(crate) fn rollback_core_snapshot<F>(
    state: &EquipmentRollback,
    equipment_type: &str,
    equipment_id: EquipmentId,
    apply: F,
) -> crate::ComponentRollback
where
    F: FnOnce(&CoreRollbackSnapshot) -> crate::Result<()>,
{
    let Some(snapshot) = state.as_core() else {
        return crate::ComponentRollback::Corrupted(HaresError::Equipment(format!(
            "{equipment_type} rollback snapshot kind mismatch for equipment {equipment_id:?}"
        )));
    };
    match apply(snapshot) {
        Ok(()) => crate::ComponentRollback::Restored,
        Err(err) => crate::ComponentRollback::Corrupted(err),
    }
}

/// Non-panicking variant for callers that need graceful error handling
/// (e.g., checkpoint paths where a serialization failure should not
/// terminate a long-running simulation).
#[must_use = "serialization errors should be handled, not silently discarded"]
pub fn try_save_postcard<T: Serialize>(state: &T) -> crate::Result<Vec<u8>> {
    let crc = crc::Crc::<u32>::new(&crc::CRC_32_ISCSI);
    postcard::to_allocvec_crc32(state, crc.digest())
        .map_err(|e| HaresError::Equipment(format!("state serialization failed: {e}")))
}

/// Deserialize checkpoint state via postcard with CRC32 integrity verification.
///
/// On CRC mismatch, `postcard::from_bytes_crc32` returns
/// `Err(PostcardError::CrcMismatch)`.  Callers further up the stack (e.g.
/// `load_versioned`) wrap this with equipment-type and `EquipmentId` context
/// so the error identifies which blob was corrupted.
pub fn load_postcard<T: DeserializeOwned>(bytes: &[u8]) -> crate::Result<T> {
    let crc = crc::Crc::<u32>::new(&crc::CRC_32_ISCSI);
    postcard::from_bytes_crc32(bytes, crc.digest())
        .map_err(|e| HaresError::Equipment(format!("equipment state deserialization failed: {e}")))
}

// ---------------------------------------------------------------------------
// Versioned postcard checkpoint helpers
// ---------------------------------------------------------------------------

/// Format: `[version: u32 LE][postcard payload]`
const VERSION_PREAMBLE_LEN: usize = std::mem::size_of::<u32>();

/// Serialize state with a per-equipment version token prepended.
///
/// The version is written as a little-endian u32 before the postcard payload.
/// On load, `load_versioned` validates the version before attempting
/// deserialization so that a field-type or enum-variant change in the
/// checkpoint struct is caught with a descriptive error rather than silent
/// corruption or a generic postcard failure. A serialization failure is
/// returned, not panicked, so a checkpoint cannot terminate a long-running
/// simulation.
///
/// Format: `[version: u32 LE][postcard payload with CRC32 suffix]`
#[must_use = "serialization errors should be handled, not silently discarded"]
pub fn try_save_versioned<T: Serialize>(
    state: &T,
    version: u32,
    equipment_type: &str,
) -> crate::Result<Vec<u8>> {
    #[cfg(feature = "observe")]
    tracing::debug!(
        equipment_type = %equipment_type,
        checkpoint_version = version,
        "saving versioned checkpoint blob",
    );
    #[cfg(not(feature = "observe"))]
    let _ = equipment_type;
    let mut blob = version.to_le_bytes().to_vec();
    blob.extend_from_slice(&try_save_postcard(state)?);
    Ok(blob)
}

/// Load versioned state, validating the version token before deserialization
/// and verifying the CRC32 integrity suffix on the postcard payload.
///
/// Returns an `Err` with equipment type name, expected version, and found
/// version when the blob's version does not match.  On CRC32 mismatch the
/// error includes the equipment type and `EquipmentId` so the failing blob
/// is identifiable.
pub fn load_versioned<T: DeserializeOwned>(
    bytes: &[u8],
    expected_version: u32,
    equipment_type: &str,
    equipment_id: EquipmentId,
) -> crate::Result<T> {
    if bytes.len() < VERSION_PREAMBLE_LEN {
        #[cfg(feature = "observe")]
        tracing::debug!(
            equipment_type = %equipment_type,
            equipment_id = %equipment_id,
            success = false,
            "checkpoint load failed: blob too short for versioned deserialization",
        );
        return Err(HaresError::Equipment(format!(
            "{} checkpoint blob too short for equipment {:?}: {} bytes",
            equipment_type,
            equipment_id,
            bytes.len()
        )));
    }
    // Safety: length checked above — bytes[..4] is guaranteed to have exactly 4 bytes.
    let blob_version = u32::from_le_bytes(bytes[..VERSION_PREAMBLE_LEN].try_into().unwrap());
    if blob_version != expected_version {
        #[cfg(feature = "observe")]
        tracing::debug!(
            equipment_type = %equipment_type,
            equipment_id = %equipment_id,
            blob_version = blob_version,
            expected_version = expected_version,
            success = false,
            "checkpoint load failed: version mismatch",
        );
        return Err(HaresError::Equipment(format!(
            "{} checkpoint version mismatch for equipment {:?}: blob={} expected={}",
            equipment_type, equipment_id, blob_version, expected_version
        )));
    }
    let crc = crc::Crc::<u32>::new(&crc::CRC_32_ISCSI);
    let result =
        match postcard::take_from_bytes_crc32::<T>(&bytes[VERSION_PREAMBLE_LEN..], crc.digest()) {
            Ok((decoded, [])) => Ok(decoded),
            Ok((_decoded, remainder)) => Err(HaresError::Equipment(format!(
                "{} checkpoint deserialization failed for equipment {:?}: trailing {} bytes",
                equipment_type,
                equipment_id,
                remainder.len()
            ))),
            Err(err) => Err(HaresError::Equipment(format!(
                "{} checkpoint deserialization failed for equipment {:?}: {err}",
                equipment_type, equipment_id
            ))),
        };
    #[cfg(feature = "observe")]
    tracing::debug!(
        equipment_type = %equipment_type,
        equipment_id = %equipment_id,
        blob_version = blob_version,
        success = result.is_ok(),
        "checkpoint load complete",
    );
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use hares_types::{FluidType, LoopId, ProtocolId};
    use serde::{Deserialize, Serialize};

    #[test]
    fn postcard_helpers_round_trip() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct S {
            a: u32,
            b: f64,
            c: ProtocolId,
            d: LoopId,
            e: FluidType,
        }
        let s = S {
            a: 3,
            b: 4.2,
            c: ProtocolId(7),
            d: LoopId(9),
            e: FluidType::Water,
        };
        let bytes = try_save_postcard(&s).unwrap();
        let decoded: S = load_postcard(&bytes).unwrap();
        assert_eq!(decoded, s);
    }

    #[test]
    fn crc32_corruption_detected() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct S {
            x: u32,
            y: f64,
        }
        let s = S {
            x: 42,
            y: std::f64::consts::PI,
        };
        let mut blob = try_save_postcard(&s).unwrap();
        // Corrupt one byte of the postcard blob (skip CRC suffix by
        // corrupting a middle byte — the CRC32 check will catch it)
        blob[10] ^= 0x01;
        let result = load_postcard::<S>(&blob);
        assert!(
            result.is_err(),
            "CRC32 corruption should be detected, but load succeeded"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("CrcMismatch") || err_msg.contains("CRC"),
            "error should mention CRC mismatch; got: {err_msg}"
        );
    }

    #[test]
    fn save_load_versioned_round_trip() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct S {
            a: u32,
            b: f64,
        }
        let s = S { a: 3, b: 4.2 };
        let bytes = try_save_versioned(&s, 1, "S").expect("serialization should not fail in test");
        let decoded: S = load_versioned(&bytes, 1, "S", EquipmentId(0)).unwrap();
        assert_eq!(decoded, s);
    }

    #[test]
    fn version_mismatch_is_rejected_with_descriptive_error() {
        #[derive(Serialize, Deserialize, Debug)]
        struct S {
            a: u32,
        }
        let s = S { a: 42 };
        let mut bytes =
            try_save_versioned(&s, 1, "S").expect("serialization should not fail in test");
        bytes[0] = 99;
        let result = load_versioned::<S>(&bytes, 1, "S", EquipmentId(7));
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("S") && err_msg.contains("99") && err_msg.contains("1"),
            "error should mention type name, blob version 99, and expected version 1; got: {err_msg}"
        );
    }

    #[test]
    fn versioned_blob_too_short_is_rejected() {
        let result = load_versioned::<u32>(&[1, 2, 3], 1, "T", EquipmentId(0));
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("too short"),
            "error should mention short blob; got: {err_msg}"
        );
    }

    #[test]
    fn versioned_blob_rejects_trailing_bytes() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct S {
            a: u32,
        }
        let s = S { a: 7 };
        let mut bytes =
            try_save_versioned(&s, 1, "S").expect("serialization should not fail in test");
        bytes.push(0xAA);
        let err = load_versioned::<S>(&bytes, 1, "S", EquipmentId(0))
            .expect_err("trailing bytes must fail closed");
        assert!(
            err.to_string().contains("trailing"),
            "error should mention trailing bytes; got: {err}"
        );
    }

    #[test]
    fn save_load_versioned_preserves_postcard_payload() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct P {
            x: u32,
        }
        let p = P { x: 0xDEADBEEF };
        let version: u32 = 1;

        let raw_postcard = try_save_postcard(&p).unwrap();
        let versioned =
            try_save_versioned(&p, version, "P").expect("serialization should not fail in test");

        assert_eq!(&versioned[..4], &version.to_le_bytes());
        assert_eq!(&versioned[4..], &raw_postcard);

        let decoded: P = load_versioned(&versioned, version, "P", EquipmentId(0)).unwrap();
        assert_eq!(decoded, p);
    }

    #[test]
    fn crc32_in_versioned_blob_detected() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct P {
            x: u32,
        }
        let p = P { x: 0xCAFE };
        let mut blob =
            try_save_versioned(&p, 1, "P").expect("serialization should not fail in test");
        // Corrupt a byte in the postcard payload portion (past version prefix)
        if blob.len() > 6 {
            blob[6] ^= 0x01;
        }
        let result = load_versioned::<P>(&blob, 1, "P", EquipmentId(99));
        assert!(
            result.is_err(),
            "CRC32 corruption in versioned blob should be detected"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("P") && err_msg.contains("EquipmentId(99)"),
            "error should name equipment type P and id 99; got: {err_msg}"
        );
    }

    #[test]
    fn try_save_postcard_propagates_error_on_custom_serialize_failure() {
        use serde::ser::{self, SerializeStruct};

        struct AlwaysFails;

        impl Serialize for AlwaysFails {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut s = serializer.serialize_struct("AlwaysFails", 1)?;
                s.serialize_field("bad", &FailingField)?;
                s.end()
            }
        }

        struct FailingField;
        impl Serialize for FailingField {
            fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
                Err(ser::Error::custom(
                    "deliberate serialization failure for testing",
                ))
            }
        }

        let bad = AlwaysFails;
        let result = try_save_postcard(&bad);
        assert!(
            result.is_err(),
            "try_save_postcard should return Err for types whose Serialize impl fails"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("state serialization failed"),
            "error should mention serialization failure; got: {err_msg}"
        );
    }

    #[test]
    fn try_save_postcard_error_does_not_panic() {
        use serde::ser::Error;

        struct AlwaysFails;
        impl Serialize for AlwaysFails {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(<S as serde::Serializer>::Error::custom("fail"))
            }
        }

        let bad = AlwaysFails;
        // This must not panic -- the whole point of try_save_postcard
        let result = try_save_postcard(&bad);
        assert!(result.is_err());
    }

    #[test]
    fn equipment_rollback_bytes_round_trip_and_structured_as_bytes_is_none() {
        let raw = EquipmentRollback::from_bytes(vec![1, 2, 3, 4]);
        assert_eq!(raw.as_bytes(), Some(&[1, 2, 3, 4][..]));
        assert!(raw.as_core().is_none());
        assert!(raw.as_cooler_wrapper().is_none());

        let core = save_core_rollback(
            vec![9, 8],
            &CoreOutput::default(),
            &Telemetry::new(),
            RollbackExtra::None,
        );
        assert_eq!(core.as_bytes(), None);
        assert!(core.as_core().is_some());
        assert!(core.as_cooler_wrapper().is_none());

        let wrapped =
            EquipmentRollback::from_cooler_wrapper(core, CoreOutput::default(), Some(42.0));
        assert_eq!(wrapped.as_bytes(), None);
        assert!(wrapped.as_core().is_none());
        let inner = wrapped.as_cooler_wrapper().expect("cooler wrapper present");
        assert_eq!(inner.last_nominal_draw_w, Some(42.0));
        assert_eq!(
            inner.inner.as_core().expect("inner core").checkpoint,
            &[9, 8]
        );
    }

    #[test]
    fn default_rollback_state_rejects_structured_snapshots_even_when_empty_bytes_succeed() {
        use std::borrow::Cow;
        use std::time::Duration;

        use hares_types::{
            ControlCapabilities, ControlSignal, CoreCapabilities, EndUse, EnvironmentState,
            EquipmentDescriptor, ExecutionStage, FuelType, PortDeclaration, PortSlots,
        };

        use crate::{ComponentRollback, Equipment, EquipmentConfig};

        struct EmptyStateEquipment {
            descriptor: EquipmentDescriptor,
            telemetry: Telemetry,
            core_output: CoreOutput,
        }

        impl Equipment for EmptyStateEquipment {
            fn descriptor(&self) -> &EquipmentDescriptor {
                &self.descriptor
            }

            fn ports(&self) -> &[PortDeclaration] {
                &[]
            }

            fn init(
                &mut self,
                _config: &EquipmentConfig,
                _env: &EnvironmentState,
            ) -> crate::Result<()> {
                Ok(())
            }

            fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
                OperatingMode::Off
            }

            fn step(
                &mut self,
                _env: &EnvironmentState,
                _dt: Duration,
                _ports: &mut PortSlots,
            ) -> Result<(), HaresError> {
                Ok(())
            }

            fn telemetry(&self) -> &Telemetry {
                &self.telemetry
            }

            fn core_output(&self) -> &CoreOutput {
                &self.core_output
            }

            fn save_state(&self) -> crate::Result<Vec<u8>> {
                Ok(Vec::new())
            }

            fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
                if state.is_empty() {
                    Ok(())
                } else {
                    Err(HaresError::Equipment("expected empty state".to_string()))
                }
            }

            fn rename(&mut self, name: String) {
                self.descriptor.name = name;
            }

            fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
                self.descriptor.id = id;
                Ok(())
            }

            fn apply_signal(&mut self, _signal: &ControlSignal) -> crate::Result<()> {
                Ok(())
            }

            fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
                Vec::new()
            }
        }

        let mut eq = EmptyStateEquipment {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(7),
                name: "EmptyState".to_string(),
                end_use: EndUse::OTHER,
                equipment_type: Cow::Borrowed("EmptyState"),
                zone: None,
                fuel: FuelType::Electric,
                stage: ExecutionStage::Electrical,
                control_capabilities: ControlCapabilities::empty(),
                core_capabilities: CoreCapabilities::empty(),
                telemetry_fields: Vec::new(),
                zone_type: None,
            },
            telemetry: Telemetry::new(),
            core_output: CoreOutput::default(),
        };

        let raw_empty = EquipmentRollback::from_bytes(Vec::new());
        assert!(matches!(
            eq.rollback_state(&raw_empty),
            ComponentRollback::Restored
        ));

        let core_snapshot = save_core_rollback(
            Vec::new(),
            &CoreOutput::default(),
            &Telemetry::new(),
            RollbackExtra::None,
        );
        match eq.rollback_state(&core_snapshot) {
            ComponentRollback::Corrupted(err) => {
                assert!(
                    err.to_string().contains("snapshot kind mismatch"),
                    "expected kind-mismatch error for Core snapshot, got: {err}"
                );
            }
            other => panic!("expected Corrupted for Core snapshot, got: {other:?}"),
        }

        let wrapped_snapshot =
            EquipmentRollback::from_cooler_wrapper(core_snapshot, CoreOutput::default(), None);
        match eq.rollback_state(&wrapped_snapshot) {
            ComponentRollback::Corrupted(err) => {
                assert!(
                    err.to_string().contains("snapshot kind mismatch"),
                    "expected kind-mismatch error for CoolerWrapper snapshot, got: {err}"
                );
            }
            other => panic!("expected Corrupted for CoolerWrapper snapshot, got: {other:?}"),
        }
    }

    #[test]
    fn rollback_core_snapshot_rejects_kind_and_extra_mismatches() {
        let raw = EquipmentRollback::from_bytes(vec![1, 2, 3]);
        let outcome = rollback_core_snapshot(&raw, "TestEq", EquipmentId(5), |_| Ok(()));
        assert!(matches!(outcome, crate::ComponentRollback::Corrupted(_)));

        let core_bool = save_core_rollback(
            vec![],
            &CoreOutput::default(),
            &Telemetry::new(),
            RollbackExtra::Bool(true),
        );
        let outcome = rollback_core_snapshot(&core_bool, "TestEq", EquipmentId(5), |snap| {
            let _ = snap.extra_f64("TestEq", EquipmentId(5))?;
            Ok(())
        });
        assert!(matches!(outcome, crate::ComponentRollback::Corrupted(_)));
    }

    #[test]
    fn core_rollback_preserves_withdrawn_telemetry_slots_via_clone_from() {
        let mut telemetry = Telemetry::new();
        telemetry.insert("active_power_kw", 1.5);
        telemetry.insert("optional_kw", 0.5);
        telemetry.remove("optional_kw");

        let backup = save_core_rollback(
            vec![],
            &CoreOutput::default(),
            &telemetry,
            RollbackExtra::None,
        );

        // Mutate telemetry as a failed load_state might.
        telemetry.set("active_power_kw", 0.0);
        telemetry.set("optional_kw", 9.0);

        let outcome = rollback_core_snapshot(&backup, "TestEq", EquipmentId(1), |snap| {
            snap.extra_none("TestEq", EquipmentId(1))?;
            telemetry.clone_from(&snap.telemetry);
            Ok(())
        });
        assert!(matches!(outcome, crate::ComponentRollback::Restored));
        assert_eq!(telemetry.get("active_power_kw"), Some(1.5));
        assert_eq!(telemetry.get("optional_kw"), None);
        assert!(telemetry.contains_key("optional_kw"));
    }
}
