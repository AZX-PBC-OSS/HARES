//! Host-implemented equipment's declared telemetry output pipeline, end to
//! end through the real dwelling assembly and stepping.
//!
//! A host equipment opts into publishing its declared `TelemetryField`s with
//! `publishes_declared_telemetry_columns`; the catalogue then emits one
//! `equipment:{instance}:{field}` column per declared field at verbosity 0.
//! These tests drive the real `Dwelling` (assembly, schema freeze, per-step
//! `record_step`) and read the recorded Arrow batches back, so the column's
//! producer and consumer are both exercised: a flow value is recorded with
//! its declared reporting unit applied, and a withdrawn nullable key reads
//! as an Arrow null.

use std::borrow::Cow;
use std::time::Duration;

use arrow::array::{Array, Float64Array};
use arrow::record_batch::RecordBatch;
use hares_core::Dwelling;
use hares_equipment::Equipment;
use hares_types::{
    ControlCapabilities, CoreCapabilities, CoreOutput, EndUse, EnvironmentState,
    EquipmentDescriptor, EquipmentId, ExecutionStage, FuelType, HaresError, OperatingMode,
    PortDeclaration, PortSlots, Telemetry, TelemetryField,
};

mod common;

/// The SI electric power this equipment reports every step (W).
const HOST_POWER_W: f64 = 1_000.0;

/// A minimal host equipment that publishes its declared telemetry fields as
/// output columns: one non-nullable flow (`heat_power`, kW) and one nullable
/// state (`soc`). The first step publishes both fields; later steps withdraw
/// `soc`, proving that a previously present state does not leak forward.
struct HostEquipmentFixture {
    descriptor: EquipmentDescriptor,
    telemetry: Telemetry,
    core_output: CoreOutput,
    steps: usize,
}

impl HostEquipmentFixture {
    fn new(name: &str) -> Self {
        let telemetry_fields = vec![
            TelemetryField::power_kw("heat_power", "host electric power").not_nullable(),
            TelemetryField::ratio("soc", "host state of charge"),
        ];
        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(0),
                name: name.to_string(),
                end_use: EndUse::OTHER,
                equipment_type: Cow::Borrowed("HostEquipmentFixture"),
                zone: None,
                fuel: FuelType::Electric,
                stage: ExecutionStage::Independent,
                control_capabilities: ControlCapabilities::empty(),
                core_capabilities: CoreCapabilities::empty(),
                telemetry_fields: telemetry_fields.clone(),
                zone_type: None,
            },
            telemetry: Telemetry::from_fields(&telemetry_fields),
            core_output: CoreOutput::default(),
            steps: 0,
        }
    }
}

impl Equipment for HostEquipmentFixture {
    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        Vec::new()
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> Result<(), HaresError> {
        hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }

    fn ports(&self) -> &[PortDeclaration] {
        &[]
    }

    fn init(
        &mut self,
        _: &hares_equipment::EquipmentConfig,
        _: &EnvironmentState,
    ) -> Result<(), HaresError> {
        Ok(())
    }

    fn update_control(&mut self, _: &EnvironmentState) -> OperatingMode {
        OperatingMode::Off
    }

    fn step(
        &mut self,
        _: &EnvironmentState,
        _: Duration,
        _: &mut PortSlots,
    ) -> Result<(), HaresError> {
        self.telemetry.set("heat_power", HOST_POWER_W);
        if self.steps == 0 {
            self.telemetry.set("soc", 0.5);
        } else {
            self.telemetry.remove("soc");
        }
        self.steps += 1;
        Ok(())
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn save_state(&self) -> Result<Vec<u8>, HaresError> {
        Ok(Vec::new())
    }

    fn load_state(&mut self, _: &[u8]) -> Result<(), HaresError> {
        Ok(())
    }

    fn apply_signal(&mut self, _: &hares_types::ControlSignal) -> Result<(), HaresError> {
        Ok(())
    }

    fn publishes_declared_telemetry_columns(&self) -> bool {
        true
    }
}

/// Every value column of the retained batches as `(name, values)` rows, a
/// null cell read as `NaN`.
fn recorded_columns(batches: &[RecordBatch]) -> Vec<(String, Vec<f64>)> {
    assert!(!batches.is_empty(), "the memory report retains batches");
    let schema = batches[0].schema();
    let mut columns: Vec<(String, Vec<f64>)> = schema
        .fields()
        .iter()
        .filter(|f| f.name() != "Time")
        .map(|f| (f.name().clone(), Vec::new()))
        .collect();
    for batch in batches {
        for (name, values) in &mut columns {
            let array = batch
                .column_by_name(name)
                .and_then(|a| a.as_any().downcast_ref::<Float64Array>())
                .unwrap_or_else(|| panic!("column '{name}' is a Float64 array"));
            for row in 0..batch.num_rows() {
                values.push(if array.is_null(row) {
                    f64::NAN
                } else {
                    array.value(row)
                });
            }
        }
    }
    columns
}

fn column<'a>(columns: &'a [(String, Vec<f64>)], name: &str) -> &'a [f64] {
    columns
        .iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("the recorded schema carries '{name}'"))
        .1
        .as_slice()
}

fn host_dwelling() -> Dwelling {
    let tmp = tempfile::tempdir().expect("temp dir");
    let toml_path = tmp.path().join("host_dwelling.toml");
    common::write_synthetic_dwelling_toml(&toml_path, 3301, 600, Some(0));
    let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("dwelling builds");
    dwelling
        .add_equipment(Box::new(HostEquipmentFixture::new("HostEquipment")))
        .expect("the host equipment joins before recording");
    dwelling
}

/// The generic public roster entrances refuse a publishing host once the
/// frozen output schema has recorded a row.
#[test]
fn publishing_host_mutation_after_recording_fails_closed() {
    let mut dwelling = host_dwelling();
    dwelling.step().expect("the first step records a row");

    let err = dwelling
        .add_equipment(Box::new(HostEquipmentFixture::new("LateHost")))
        .expect_err("a publishing host cannot join a frozen output schema");
    assert!(
        err.to_string().contains("after recording has started"),
        "the rejection names the frozen schema: {err}"
    );

    let err = match dwelling.replace_equipment(
        "HostEquipment",
        Box::new(HostEquipmentFixture::new("HostEquipment")),
    ) {
        Ok(_) => panic!("a publishing host cannot replace into a frozen output schema"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("after recording has started"),
        "the rejection names the frozen schema: {err}"
    );
}

/// A host equipment added before the first recorded row joins the catalogue,
/// so its declared columns are present in the verbosity-0 schema and recorded
/// every step: the flow carries the declared kW conversion of the SI value,
/// and a state withdrawn after the first step reads as an Arrow null.
#[test]
fn host_declared_columns_record_at_verbosity_zero() {
    let mut dwelling = host_dwelling();
    dwelling.simulate().expect("the run completes");

    let columns = recorded_columns(dwelling.flushed_batches());
    let heat = column(&columns, "equipment:HostEquipment:heat_power");
    assert!(
        !heat.is_empty(),
        "the run recorded the host flow column at verbosity 0"
    );
    assert!(
        heat.iter().all(|v| (v - 1.0).abs() < 1e-12),
        "the SI {HOST_POWER_W} W value records as 1.0 kW: {heat:?}"
    );
    let soc = column(&columns, "equipment:HostEquipment:soc");
    assert_eq!(soc.first().copied(), Some(0.5));
    assert!(
        soc.len() > 1 && soc.iter().skip(1).all(|v| v.is_nan()),
        "a withdrawn nullable key records an Arrow null after its first value: {soc:?}"
    );
}
