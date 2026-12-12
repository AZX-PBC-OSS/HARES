//! Shared `#[cfg(test)]` fixture builders and invariant helpers for the
//! defaults loaders' tests.

use std::path::{Path, PathBuf};

pub(super) fn create_subdirs(root: &Path, names: &[&str]) {
    for name in names {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    // The generator efficiency curve is mandatory at load (a missing
    // file is a typed error, there is no hardcoded fallback), so every
    // fixture loading a full store ships a minimal valid one.
    if names.contains(&"generator") {
        write_minimal_generator_curve(&root.join("generator"));
    }
}

pub(super) fn write_minimal_generator_curve(gen_dir: &Path) {
    std::fs::write(
        gen_dir.join("efficiency_curve.toml"),
        "[[points]]\ncapacity_ratio = 0.0\nefficiency_ratio = 0.0\n\
             [[points]]\ncapacity_ratio = 1.0\nefficiency_ratio = 1.0\n",
    )
    .unwrap();
}

/// The required sub-table files a loadable minimal tree carries: the
/// multispeed CSV and the water-heating CSV with their header rows
/// only, the envelope LUT's three CSVs the same. A test that needs a
/// row writes its own over these.
pub(super) fn write_minimal_multispeed_csv(dir: &Path) {
    std::fs::write(
            dir.join("HVAC Multispeed Parameters.csv"),
            "HVAC Name,HVAC Efficiency,Number of Speeds,Capacity Ratio 1,Air Flow Ratio 1,COP 1,SHR 1\n",
        )
        .unwrap();
}

pub(super) fn write_minimal_water_heating_csv(dir: &Path) {
    let wh_dir = dir.join("water_heating");
    std::fs::create_dir_all(&wh_dir).unwrap();
    std::fs::write(
        wh_dir.join("default_paramters.csv"),
        "Description,Name,Value,Units\n",
    )
    .unwrap();
}

pub(super) fn write_minimal_envelope_csvs(dir: &Path) {
    let env_dir = dir.join("envelope");
    std::fs::create_dir_all(&env_dir).unwrap();
    std::fs::write(
            env_dir.join("Envelope Boundary Types.csv"),
            "Boundary Name,Boundary Type,Finish Type,Construction Type,Insulation Details,Assembly R Value\n",
        )
        .unwrap();
    std::fs::write(
        env_dir.join("Envelope Materials.csv"),
        "Boundary Name,Boundary Type,Resistance (m^2-K/W),Capacitance (kJ/m^2-K)\n",
    )
    .unwrap();
    std::fs::write(
        env_dir.join("Envelope Boundaries.csv"),
        "Boundary Name,Exterior Zone Label,Interior Zone Label\n",
    )
    .unwrap();
}

/// The required files one loadable minimal tree carries: the zip
/// parameters, the generator curve, the multispeed CSV, the
/// water-heating CSV and the envelope LUT's three CSVs, every
/// sub-table a header-only file a test needing real rows writes over.
pub(super) fn write_minimal_zip(path: &Path) {
    std::fs::write(
        path.join("zip_parameters.toml"),
        r#"
[test_equipment]
zp = 1.0
ip = 0.0
pp = 0.0
zq = 1.0
iq = 0.0
pq = 0.0
pf = 1.0
"#,
    )
    .unwrap();
    // The generator efficiency curve is mandatory at load (a missing
    // file is a typed error, there is no hardcoded fallback), so every
    // fixture loading a full store ships a minimal valid one.
    let gen_dir = path.join("generator");
    std::fs::create_dir_all(&gen_dir).unwrap();
    write_minimal_generator_curve(&gen_dir);
}

/// The required sub-table files a loadable minimal tree carries: the
/// multispeed CSV and the water-heating CSV with their header rows
/// only, the envelope LUT's three CSVs the same. A test that needs a
/// row writes its own over these.
pub(super) fn write_required_tables(path: &Path) {
    write_minimal_multispeed_csv(path);
    write_minimal_water_heating_csv(path);
    write_minimal_envelope_csvs(path);
}

/// The minimal tree that loads: every required file, every sub-table
/// header-only. The base fixture of every test whose load must
/// succeed; a test probing one file's absence removes it.
pub(super) fn write_loadable_tree(path: &Path) {
    write_minimal_zip(path);
    write_required_tables(path);
}

/// Write a minimal single-variant HVAC CSV with the given temperature
/// bound rows. All coefficient rows are identity curves (output 1.0).
pub(super) fn write_minimal_hvac_csv(path: &Path, twb: (f64, f64), tdb: (f64, f64)) {
    let (twb_min, twb_max) = twb;
    let (tdb_min, tdb_max) = tdb;
    std::fs::write(
        path,
        format!(
            "Name,Single_1\n\
a_eir_t,1.0\n\
b_eir_t,0.0\n\
c_eir_t,0.0\n\
d_eir_t,0.0\n\
e_eir_t,0.0\n\
f_eir_t,0.0\n\
a_eir_ff,1.0\n\
b_eir_ff,0.0\n\
c_eir_ff,0.0\n\
a_eir_plr,1.0\n\
b_eir_plr,0.0\n\
c_eir_plr,0.0\n\
a_cap_t,1.0\n\
b_cap_t,0.0\n\
c_cap_t,0.0\n\
d_cap_t,0.0\n\
e_cap_t,0.0\n\
f_cap_t,0.0\n\
a_cap_ff,1.0\n\
b_cap_ff,0.0\n\
c_cap_ff,0.0\n\
min_Twb,{twb_min}\n\
max_Twb,{twb_max}\n\
min_Tdb,{tdb_min}\n\
max_Tdb,{tdb_max}\n",
        ),
    )
    .unwrap();
}

/// Write a complete single-variant HVAC CSV with all critical rows and
/// explicit temperature bounds. Coefficient values are distinct non-zero
/// values so that a zero-fallback is immediately detectable.
pub(super) fn write_complete_hvac_csv(path: &Path) {
    std::fs::write(
        path,
        "Name,Single_1\n\
             a_eir_t,-0.30428\n\
             b_eir_t,0.11805\n\
             c_eir_t,-0.00342\n\
             d_eir_t,-0.00626\n\
             e_eir_t,0.0007\n\
             f_eir_t,-0.00047\n\
             a_eir_ff,1.32299905\n\
             b_eir_ff,-0.477711207\n\
             c_eir_ff,0.154712157\n\
             a_eir_plr,0.93\n\
             b_eir_plr,0.07\n\
             c_eir_plr,0.0\n\
             a_cap_t,1.5509\n\
             b_cap_t,-0.07505\n\
             c_cap_t,0.0031\n\
             d_cap_t,0.0024\n\
             e_cap_t,-0.00005\n\
             f_cap_t,-0.00043\n\
             a_cap_ff,0.718605468\n\
             b_cap_ff,0.41009989\n\
             c_cap_ff,-0.128705457\n\
             min_Twb,13.88\n\
             max_Twb,23.88\n\
             min_Tdb,18.33\n\
             max_Tdb,51.66\n",
    )
    .unwrap();
}

/// Helper: the shipped defaults tree at the repository root.
pub(super) fn shipped_defaults_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("python/hares/defaults")
}

/// Write a minimal valid water heating defaults CSV.
pub(super) fn write_water_heating_csv(dir: &Path) {
    std::fs::write(
        dir.join("default_paramters.csv"),
        r#"# Water heater default parameters
Description,Name,Value,Units
Tank_Volume_50gal_m3,Vol_50gal_m3,0.189,m3
Tank_Volume_50gal_L,Vol_50gal_L,189.3,L
Tank_Volume_80gal_m3,Vol_80gal_m3,0.303,m3
Tank_Volume_80gal_L,Vol_80gal_L,302.8,L
Tank_Height_50gal,H_50gal,1.22,m
UA_50gal_R12,UA_50gal_R12,1.10,W_per_K
UA_80gal_R12,UA_80gal_R12,1.49,W_per_K
UEF_GasStorage_50gal,UEF_GasStorage_50gal,0.64,dimensionless
UEF_ElectricResistance_50gal,UEF_ElecRes_50gal,0.93,dimensionless
UEF_HPWH_50gal,UEF_HPWH_50gal,3.70,dimensionless
HeatingCapacity_GasStorage_50gal,HC_GasStorage_50gal,11170,W
Setpoint,T_set,51.67,degC
Deadband,T_db,5.56,deltaC
Avg_Draw_Medium_L_per_day,Draw_Medium,208.2,L_per_day
Draw_Flow_Rate_kg_s,Draw_Flow,0.1262,kg_per_s
"#,
    )
    .unwrap();
}

pub(super) fn load_draw_schedule_csv(path: &Path) -> Vec<(String, f64)> {
    let mut rdr = csv::Reader::from_path(path).expect("CSV must be readable");
    let headers = rdr.headers().expect("CSV must have headers").clone();
    let water_col_idx = headers
        .iter()
        .position(|h| h == "Water Heating (L/min)" || h == "hot_water_fixtures")
        .expect("draw schedule CSV must have a water heating column");
    let time_col_idx = headers
        .iter()
        .position(|h| h == "Time")
        .expect("draw schedule CSV must have a Time column");
    let mut rows: Vec<(String, f64)> = Vec::new();
    for result in rdr.records() {
        let record = result.expect("CSV row must parse");
        let time = record.get(time_col_idx).unwrap_or("").to_string();
        let value: f64 = record
            .get(water_col_idx)
            .unwrap_or("0")
            .parse()
            .unwrap_or(0.0);
        rows.push((time, value));
    }
    rows
}

pub(super) fn hour_from_timestamp(ts: &str) -> Option<u32> {
    ts.split_whitespace()
        .nth(1)?
        .split(':')
        .next()?
        .parse()
        .ok()
}

pub(super) fn day_from_timestamp(ts: &str) -> Option<usize> {
    ts.split_whitespace()
        .next()?
        .split('/')
        .nth(1)?
        .parse::<usize>()
        .ok()
        .map(|d| d - 1)
}

pub(super) const VEHICLE_MAPPING_HEADER: &str =
    "profile_column,vehicle_type,profile_file,capacity_kwh,charger_power_kw,efficiency";

/// The 50 vehicle-mapping rows (no header) in vehicle order, with
/// Vehicle 25's `capacity_kwh` replaced by `vehicle_25_capacity`.
pub(super) fn vehicle_mapping_rows(vehicle_25_capacity: &str) -> Vec<String> {
    (1..=50)
        .map(|i| {
            if i == 25 {
                return format!(
                    "Vehicle 25,MY2030_BEV_SUV,pdf_Veh1,{vehicle_25_capacity},10.26,0.9"
                );
            }
            let (vtype, cap, chg) = if i >= 36 {
                ("MY2030_PHEV_SUV", "14.8", "7.2")
            } else {
                ("MY2030_BEV_SUV", "117.6", "10.26")
            };
            format!(
                "Vehicle {i},{vtype},pdf_Veh{},{cap},{chg},0.9",
                ((i - 1) % 4) + 1
            )
        })
        .collect()
}

/// Write a minimal 50-entry vehicle mapping CSV.
pub(super) fn vehicle_mapping_csv() -> String {
    let mut rows = vec![VEHICLE_MAPPING_HEADER.to_string()];
    rows.extend(vehicle_mapping_rows("117.6"));
    rows.join("\n") + "\n"
}

pub(super) fn write_vehicle_mapping_csv(dir: &Path) {
    std::fs::write(dir.join("vehicle_mapping.csv"), vehicle_mapping_csv()).unwrap();
}

/// Fixture helper: a defaults tree whose EV mapping is not the subject
/// of the test still needs a complete one, because a missing or
/// malformed vehicle mapping CSV fails the defaults load.
pub(super) fn write_complete_ev_mapping(root: &Path) {
    let ev_dir = root.join("ev");
    std::fs::create_dir_all(&ev_dir).unwrap();
    write_vehicle_mapping_csv(&ev_dir);
}

/// Vehicle 2 immediately follows two consecutive comments and a blank
/// line on physical line 6. This exercises the reader position captured
/// before it skips that comment run.
pub(super) fn vehicle_mapping_rows_after_comments() -> Vec<String> {
    let mut vehicles = vehicle_mapping_rows("117.6").into_iter();
    let mut rows = vec![
        VEHICLE_MAPPING_HEADER.to_string(),
        vehicles.next().expect("Vehicle 1 exists"),
        "# first comment".to_string(),
        "# second comment".to_string(),
        String::new(),
    ];
    rows.extend(vehicles);
    rows
}

/// Test-only copy of the battery-only parameter list so the invariant
/// function can be unit-tested without duplicating the production constant.
pub(super) const BATTERY_ONLY_FOR_TEST: &[&str] = &[
    "capacity_kwh",
    "soc_init",
    "soc_max",
    "soc_min",
    "efficiency_charge",
    "efficiency_discharge",
    "efficiency_inverter",
    "discharge_pct",
    "initial_voltage",
    "v_cell",
    "ah_cell",
    "r_cell",
    "charge_start_hour",
    "discharge_start_hour",
    "charge_power",
    "discharge_power",
    "charge_from_solar",
    "import_limit",
    "export_limit",
    "thermal_r",
    "thermal_c",
];

/// Check equipment defaults directories for CSV files whose parameter names
/// belong to a different equipment type — for example, a battery configuration
/// file placed in the generator directory.
///
/// Unrecognised CSV files are not consumed by the loader (which only reads
/// `.toml` from equipment directories via [`load_toml_dir`]), but they create
/// confusion and can mislead users. Returns one finding per misplaced
/// parameter detected.
///
/// The check inspects CSV files in the generator directory and flags any file
/// whose "Name" column contains battery-specific parameter names.
pub(super) fn check_csv_header_invariants(defaults_dir: &Path) -> Vec<String> {
    // Battery-specific parameters that should never appear in non-battery
    // equipment parameter files. Derived from the battery defaults the
    // loader reads (the defaults/battery/*.toml tree via load_toml_dir).
    const BATTERY_ONLY_PARAMS: &[&str] = &[
        "capacity_kwh",
        "soc_init",
        "soc_max",
        "soc_min",
        "efficiency_charge",
        "efficiency_discharge",
        "efficiency_inverter",
        "discharge_pct",
        "initial_voltage",
        "v_cell",
        "ah_cell",
        "r_cell",
        "charge_start_hour",
        "discharge_start_hour",
        "charge_power",
        "discharge_power",
        "charge_from_solar",
        "import_limit",
        "export_limit",
        "thermal_r",
        "thermal_c",
    ];

    check_dir_for_foreign_csv_params(&defaults_dir.join("generator"), BATTERY_ONLY_PARAMS)
}

/// Scan an equipment defaults directory for CSV files whose "Name" column
/// values include parameter names that belong to a different equipment type.
///
/// Returns human-readable strings describing each violation found.
/// Callers convert these to warnings, errors, or test assertions.
pub(super) fn check_dir_for_foreign_csv_params(dir: &Path, foreign_params: &[&str]) -> Vec<String> {
    let mut findings = Vec::new();
    if !dir.exists() {
        return findings;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return findings;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("csv"))
        {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut reader = csv::Reader::from_reader(content.as_bytes());
        let headers = match reader.headers() {
            Ok(h) => h.clone(),
            Err(_) => continue,
        };

        // Find the index of the "Name" column (case-insensitive).
        // OCHRE-format CSV files use the "Name" column for parameter names.
        // For wide-format CSVs where headers are the parameter names, check
        // the headers directly.
        let name_idx = headers.iter().position(|h| h.eq_ignore_ascii_case("Name"));

        let mut foreign_names: Vec<String> = Vec::new();

        if let Some(name_idx) = name_idx {
            for result in reader.records() {
                let Ok(record) = result else {
                    continue;
                };
                if let Some(name) = record.get(name_idx) {
                    let name_lower = name.trim().to_ascii_lowercase();
                    if foreign_params.contains(&name_lower.as_str()) {
                        let clean = name.trim().to_string();
                        if !foreign_names.contains(&clean) {
                            foreign_names.push(clean);
                        }
                    }
                }
            }
        } else {
            // No "Name" column — check header columns directly against
            // foreign parameter names.
            for h in headers.iter() {
                let h_lower = h.trim().to_ascii_lowercase();
                if foreign_params.contains(&h_lower.as_str()) {
                    let clean = h.trim().to_string();
                    if !foreign_names.contains(&clean) {
                        foreign_names.push(clean);
                    }
                }
            }
        }

        if !foreign_names.is_empty() {
            findings.push(format!(
                "file '{}' contains battery-specific parameters {foreign_names:?} — \
                 this file does not belong in {}",
                path.file_name().unwrap_or_default().to_string_lossy(),
                dir.display()
            ));
        }
    }
    findings
}
