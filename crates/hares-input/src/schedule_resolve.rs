//! Resolve index-based schedule CSV columns into per-equipment watt schedules.
//!
//! Mirrors OCHRE's `SCHEDULE_NAMES` mapping and `convert_power_column` logic:
//! normalized schedule fractions are scaled to watts using
//! `max_w = annual_j / SECONDS_PER_YEAR / mean(fraction)`.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use chrono::{Datelike, Timelike};
use hares_equipment::event_load::extract_event_power_triples;
use hares_equipment::{
    ConfigPayload, ElectricResistanceWaterHeaterConfig, GasWaterHeaterConfig,
    HeatPumpWaterHeaterConfig, IndirectTankConfig, TanklessWaterHeaterConfig,
};
use hares_physics::constants::{
    COOLING_DISABLED_SETPOINT_C, HEATING_DISABLED_SETPOINT_C, SECONDS_PER_YEAR,
    SETPOINT_PLAUSIBILITY_MAX_C, SETPOINT_PLAUSIBILITY_MIN_C,
};
use hares_physics::water_density_kg_m3;
use hares_types::{
    BoundaryPolicy, FuelType, HaresError, ScheduleSourceConfig, Warning, WaterHeaterScheduleInfo,
    normalize_ascii, parse_trimmed_f64,
};
use serde_json::{Map, Value};
use tracing::warn;

use crate::EquipmentSpec;
use crate::defaults::DefaultsStore;
use crate::draw_profile::draw_profile_scale;
use crate::hpxml::{MICROWAVE_DEFAULT_ANNUAL_KWH, build_spec};
use crate::schedule::{
    ColumnAggregation, PhysicalLineIndex, ScheduleColumn, ScheduleFormatFamily, ScheduleTimeSeries,
    csv_record_reader, ends_inside_unterminated_quote, next_record_span, resolve_occupancy_column,
    schedule_format_family,
};
use crate::setpoint_source::SetpointSource;

// OS-HPXML's manual-thermostat default setpoints
// (defaults.rb:2827-2848, 6746-6785).
const OS_HPXML_DEFAULT_HEATING_SETPOINT_F: f64 = 68.0;
const OS_HPXML_DEFAULT_COOLING_SETPOINT_F: f64 = 78.0;

/// Maps HPXML/ResStock schedule CSV column names (lowercase, normalized) to
/// OCHRE equipment names.  The category determines how to convert:
/// - `Power`:      fraction → kW via annual electric energy
/// - `EventWindow`: fraction → event window (for wet appliances)
/// - `Setpoint`:   raw value (already in schedule units, typically °F → °C)
/// - `Ignore`:     skip
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScheduleCategory {
    Power,
    EventWindow,
    Setpoint,
    Occupancy,
    /// Read by `inject_water_heater_schedule_columns` (the DHW draw and the
    /// mains temperature), never through `mapping_by_equipment`.
    WaterHeater,
    /// A column no code reads; the reason states why the engine does not
    /// consume it, so a column the mapping table should know about is never
    /// silently ignored.
    NotUsed {
        reason: &'static str,
    },
}

/// Which schedule-file families a column mapping applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MappingFamilies {
    /// The columns the OS-HPXML and BEopt/OCHRE conventions share.
    Both,
    /// The one mapping whose energy accounting differs between the
    /// conventions: OS-HPXML v1.12.0 models no microwave appliance (its
    /// bundled HPXML v3 schema has no `Microwave` element, and `defaults.rb`
    /// `get_residual_mels_values` sizes the residual "other" plug loads from
    /// RECS 2020 with the microwave energy inside), and its schedule files
    /// carry no microwave column. A `microwave` column on an OS-HPXML-derived
    /// building therefore shapes nothing additional: the energy is already in
    /// the residual MELs, and a separate Microwave load would count it twice.
    /// A BEopt/OCHRE-format input (the `Occupancy (Persons)` event files)
    /// models the microwave separately, so the column stays mapped there.
    BeoptOchreOnly,
}

struct ColumnMapping {
    csv_column: &'static str,
    equipment_name: &'static str,
    category: ScheduleCategory,
}

impl ColumnMapping {
    fn families(&self) -> MappingFamilies {
        match self.csv_column {
            "microwave" => MappingFamilies::BeoptOchreOnly,
            _ => MappingFamilies::Both,
        }
    }

    /// Whether the mapping applies to a schedule file of the given family.
    fn applies_to(&self, family: ScheduleFormatFamily) -> bool {
        match self.families() {
            MappingFamilies::Both => true,
            MappingFamilies::BeoptOchreOnly => family == ScheduleFormatFamily::BeoptOchre,
        }
    }
}

const COLUMN_MAPPINGS: &[ColumnMapping] = &[
    // Occupancy
    ColumnMapping {
        csv_column: "occupants",
        equipment_name: "Occupancy",
        category: ScheduleCategory::Occupancy,
    },
    // Event-based (wet appliances)
    ColumnMapping {
        csv_column: "clothes_washer",
        equipment_name: "Clothes Washer",
        category: ScheduleCategory::EventWindow,
    },
    ColumnMapping {
        csv_column: "clothes_dryer",
        equipment_name: "Clothes Dryer",
        category: ScheduleCategory::EventWindow,
    },
    ColumnMapping {
        csv_column: "dishwasher",
        equipment_name: "Dishwasher",
        category: ScheduleCategory::EventWindow,
    },
    // Power (appliances)
    ColumnMapping {
        csv_column: "refrigerator",
        equipment_name: "Refrigerator",
        category: ScheduleCategory::Power,
    },
    ColumnMapping {
        csv_column: "freezer",
        equipment_name: "Freezer",
        category: ScheduleCategory::Power,
    },
    ColumnMapping {
        csv_column: "cooking_range",
        equipment_name: "Cooking Range",
        category: ScheduleCategory::EventWindow,
    },
    ColumnMapping {
        csv_column: "microwave",
        equipment_name: "Microwave",
        category: ScheduleCategory::EventWindow,
    },
    // Power (lighting)
    ColumnMapping {
        csv_column: "lighting_interior",
        equipment_name: "Indoor Lighting",
        category: ScheduleCategory::Power,
    },
    ColumnMapping {
        csv_column: "lighting_exterior",
        equipment_name: "Exterior Lighting",
        category: ScheduleCategory::Power,
    },
    ColumnMapping {
        csv_column: "lighting_basement",
        equipment_name: "Basement Lighting",
        category: ScheduleCategory::Power,
    },
    ColumnMapping {
        csv_column: "lighting_garage",
        equipment_name: "Garage Lighting",
        category: ScheduleCategory::Power,
    },
    // Power (plug loads)
    ColumnMapping {
        csv_column: "plug_loads_other",
        equipment_name: "MELs",
        category: ScheduleCategory::Power,
    },
    ColumnMapping {
        csv_column: "plug_loads_tv",
        equipment_name: "TV",
        category: ScheduleCategory::Power,
    },
    ColumnMapping {
        csv_column: "plug_loads_well_pump",
        equipment_name: "Well Pump",
        category: ScheduleCategory::Power,
    },
    // Power (misc)
    ColumnMapping {
        csv_column: "ceiling_fan",
        equipment_name: "Ceiling Fan",
        category: ScheduleCategory::Power,
    },
    ColumnMapping {
        csv_column: "pool_pump",
        equipment_name: "Pool Pump",
        category: ScheduleCategory::Power,
    },
    ColumnMapping {
        csv_column: "pool_heater",
        equipment_name: "Pool Heater",
        category: ScheduleCategory::Power,
    },
    ColumnMapping {
        csv_column: "permanent_spa_pump",
        equipment_name: "Spa Pump",
        category: ScheduleCategory::Power,
    },
    ColumnMapping {
        csv_column: "permanent_spa_heater",
        equipment_name: "Spa Heater",
        category: ScheduleCategory::Power,
    },
    ColumnMapping {
        csv_column: "fuel_loads_grill",
        equipment_name: "Gas Grill",
        category: ScheduleCategory::Power,
    },
    ColumnMapping {
        csv_column: "fuel_loads_fireplace",
        equipment_name: "Gas Fireplace",
        category: ScheduleCategory::Power,
    },
    ColumnMapping {
        csv_column: "fuel_loads_lighting",
        equipment_name: "Gas Lighting",
        category: ScheduleCategory::Power,
    },
    // Setpoints
    ColumnMapping {
        csv_column: "heating_setpoint",
        equipment_name: "HVAC Heating",
        category: ScheduleCategory::Setpoint,
    },
    ColumnMapping {
        csv_column: "cooling_setpoint",
        equipment_name: "HVAC Cooling",
        category: ScheduleCategory::Setpoint,
    },
    ColumnMapping {
        csv_column: "water_heater_setpoint",
        equipment_name: "Water Heating",
        category: ScheduleCategory::Setpoint,
    },
    // Ignored
    ColumnMapping {
        csv_column: "extra_refrigerator",
        equipment_name: "",
        category: ScheduleCategory::NotUsed {
            reason: "HARES models one refrigerator, the `refrigerator` column; \
                     a second unit's load is not modelled separately",
        },
    },
    ColumnMapping {
        csv_column: "clothes_dryer_exhaust",
        equipment_name: "",
        category: ScheduleCategory::NotUsed {
            reason: "the clothes dryer's exhaust air heat is not modelled",
        },
    },
    ColumnMapping {
        csv_column: "lighting_exterior_holiday",
        equipment_name: "",
        category: ScheduleCategory::NotUsed {
            reason: "holiday lighting is not modelled",
        },
    },
    ColumnMapping {
        csv_column: "plug_loads_vehicle",
        equipment_name: "",
        category: ScheduleCategory::NotUsed {
            reason: "vehicle charging is modelled by the EV equipment, whose \
                     schedule comes from the ev_driver actor's trip model",
        },
    },
    ColumnMapping {
        csv_column: "battery",
        equipment_name: "",
        category: ScheduleCategory::NotUsed {
            reason: "the battery follows its own control strategy, not a schedule",
        },
    },
    ColumnMapping {
        csv_column: "vacancy",
        equipment_name: "",
        category: ScheduleCategory::NotUsed {
            reason: "the HPXML unavailable periods zero the schedule columns \
                     their table rows apply to; the schedule file's own flag \
                     column is not read",
        },
    },
    ColumnMapping {
        csv_column: "water_heater_operating_mode",
        equipment_name: "",
        category: ScheduleCategory::NotUsed {
            reason: "the water heater's operating mode follows its own controller",
        },
    },
    ColumnMapping {
        csv_column: "power_outage",
        equipment_name: "",
        category: ScheduleCategory::NotUsed {
            reason: "the HPXML unavailable periods zero the schedule columns \
                     their table rows apply to; the schedule file's own flag \
                     column is not read",
        },
    },
    ColumnMapping {
        csv_column: "no_space_heating",
        equipment_name: "",
        category: ScheduleCategory::NotUsed {
            reason: "the HPXML unavailable periods zero the schedule columns \
                     their table rows apply to; the schedule file's own flag \
                     column is not read",
        },
    },
    ColumnMapping {
        csv_column: "no_space_cooling",
        equipment_name: "",
        category: ScheduleCategory::NotUsed {
            reason: "the HPXML unavailable periods zero the schedule columns \
                     their table rows apply to; the schedule file's own flag \
                     column is not read",
        },
    },
    // Water heater: read by inject_water_heater_schedule_columns, which no
    // table entry declared before.
    ColumnMapping {
        csv_column: "hot_water_fixtures",
        equipment_name: "Water Heating",
        category: ScheduleCategory::WaterHeater,
    },
    ColumnMapping {
        csv_column: "hot_water_mains_temperature",
        equipment_name: "Water Heating",
        category: ScheduleCategory::WaterHeater,
    },
    // The wet appliances' untempered hot-water draw: read by
    // inject_water_heater_schedule_columns beside `hot_water_fixtures`, each
    // column normalized to the appliance's daily hot-water volume
    // (`daily_hot_water_m3` on the appliance's spec, the OpenStudio-HPXML
    // `calc_clothes_washer_energy_gpd` / `calc_dishwasher_energy_gpd`
    // result) with the peak flow the column's daily equivalent full-load
    // hours give.
    ColumnMapping {
        csv_column: "hot_water_dishwasher",
        equipment_name: "",
        category: ScheduleCategory::WaterHeater,
    },
    ColumnMapping {
        csv_column: "hot_water_clothes_washer",
        equipment_name: "",
        category: ScheduleCategory::WaterHeater,
    },
    // Charging and driving times come from the ev_driver actor's trip model,
    // not an OpenStudio-HPXML schedule.
    ColumnMapping {
        csv_column: "electric_vehicle_charging",
        equipment_name: "",
        category: ScheduleCategory::NotUsed {
            reason: "EV charging times come from the ev_driver actor's trip \
                     model, not an OpenStudio-HPXML schedule",
        },
    },
    ColumnMapping {
        csv_column: "electric_vehicle_discharging",
        equipment_name: "",
        category: ScheduleCategory::NotUsed {
            reason: "EV discharging (driving) times come from the ev_driver \
                     actor's trip model, not an OpenStudio-HPXML schedule",
        },
    },
];

// ---------------------------------------------------------------------------
// Default schedule profiles (weekday/weekend fractions + monthly multipliers)
// ---------------------------------------------------------------------------

/// The file inside the defaults directory that holds the default schedule
/// profiles.
///
/// Provenance: the file's fractions come from ANSI/RESNET/ICC 301-2022
/// Addendum C and the 2010 Building America House Simulation Protocols
/// (BAHSP), cited in the file's own Data Source column where a row cites
/// one (19 of the 87 rows, the all-1.0 monthly multipliers and the holiday
/// and vehicle schedules among them, carry no citation), never
/// from ATUS. The vendored upstream copy is
/// `vendors/OCHRE/ochre/defaults/Default Schedule Parameters.csv`,
/// sha256 beb779009391304122dca1dcb6345acd81c1df506e4db17d845a1eeadf7151c0,
/// pinned by the `vendored_default_schedule_csv_matches_the_pinned_sha256`
/// test in this module; the repo's own defaults directory
/// `python/hares/defaults` carries the engine's copy of the same table,
/// whose derived weekend rows cite their derivations in the same column.
/// The occupancy provenance contract is on the module's
/// `inject_occupancy_schedule`.
pub const DEFAULT_SCHEDULES_CSV: &str = "Default Schedule Parameters.csv";

#[derive(Debug, Clone, PartialEq)]
pub struct DefaultScheduleProfile {
    /// The 24 hourly fractions for weekdays.
    pub weekday_fractions: [f64; 24],
    /// The 24 hourly fractions for weekends.
    pub weekend_fractions: [f64; 24],
    /// The 12 monthly multipliers applied on top of the hourly fractions.
    pub month_multipliers: [f64; 12],
}

/// The default schedule profiles parsed from `Default Schedule Parameters.csv`
/// in the configured defaults directory. The `Default` value is the empty
/// set a config with no defaults directory resolves against: it has no
/// file, and every lookup names the `defaults_path` setting.
#[derive(Debug, Clone, Default)]
pub struct DefaultProfiles {
    profiles: HashMap<String, DefaultScheduleProfile>,
    csv_path: Option<PathBuf>,
}

impl DefaultProfiles {
    /// A conservative estimate of the bytes retained by the profile table
    /// and its source path. Arithmetic saturates at `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        use crate::memory::{add, hash_map_bytes, mul, path_bytes, string_bytes};
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(bytes, hash_map_bytes(&self.profiles));
        for key in self.profiles.keys() {
            bytes = add(bytes, string_bytes(key));
        }
        bytes = add(
            bytes,
            mul(
                self.profiles.len(),
                std::mem::size_of::<DefaultScheduleProfile>(),
            ),
        );
        if let Some(path) = &self.csv_path {
            bytes = add(bytes, path_bytes(path));
        }
        bytes
    }

    /// The profile named `name`, or an error naming the missing profile and
    /// the file it was expected in.
    pub fn get(&self, name: &str) -> Result<&DefaultScheduleProfile, HaresError> {
        self.profiles
            .get(name)
            .ok_or_else(|| HaresError::Io(self.missing_profile(name)))
    }

    /// The profile named `name`, if present: the probe for fallback chains
    /// that have another source to try.
    pub(crate) fn find(&self, name: &str) -> Option<&DefaultScheduleProfile> {
        self.profiles.get(name)
    }

    /// Replace the profile named `name` with `profile` when one is
    /// present: the diversity transform's write, keeping the loaded
    /// file's path for the error messages. A name the loaded file does
    /// not carry is left alone (the generation errors on it, naming it).
    pub(crate) fn replace(&mut self, name: &str, profile: DefaultScheduleProfile) {
        if let Some(slot) = self.profiles.get_mut(name) {
            *slot = profile;
        }
    }

    /// Why no profile named `name` is available, for error messages: the
    /// file it is missing from, or the unset defaults directory.
    pub(crate) fn missing_profile(&self, name: &str) -> String {
        match &self.csv_path {
            Some(path) => format!("no '{name}' profile in '{}'", path.display()),
            None => format!(
                "no '{name}' profile, because no defaults directory is configured to \
                 load '{DEFAULT_SCHEDULES_CSV}' from; set defaults_path"
            ),
        }
    }

    /// Insert (or replace) a profile by name: the tests' builder for a
    /// transform probe that does not want the shipped CSV.
    #[cfg(test)]
    pub(crate) fn insert_for_test(&mut self, name: &str, profile: DefaultScheduleProfile) {
        self.profiles.insert(name.to_string(), profile);
    }
}

/// One parsed row of the default schedule profiles file, for the error a
/// second row of the same profile and element raises.
struct ProfileRow<'a> {
    csv_path: &'a Path,
    profile: &'a str,
    element: &'a str,
    line_no: usize,
}

impl ProfileRow<'_> {
    fn insert_into<const N: usize>(
        &self,
        map: &mut HashMap<String, (usize, [f64; N])>,
        values: [f64; N],
    ) -> Result<(), HaresError> {
        match map.entry(self.profile.to_string()) {
            std::collections::hash_map::Entry::Occupied(first) => Err(HaresError::Io(format!(
                "'{}' line {}: profile '{}' element '{}' repeats the row at line {}",
                self.csv_path.display(),
                self.line_no,
                self.profile,
                self.element,
                first.get().0,
            ))),
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert((self.line_no, values));
                Ok(())
            }
        }
    }
}

/// Load the default schedule profiles from
/// `Default Schedule Parameters.csv` in `defaults_dir`, keyed by "OCHRE Name"
/// (e.g. "Indoor Lighting", "MELs").
///
/// Strict: an unreadable file, a file with no records at all, a row with
/// fewer than five fields, a value that does not parse, a value count other
/// than 24 (fractions) or 12 (monthly multipliers), a second row for the
/// same profile and element, and a profile missing any of its
/// `weekday_fractions` / `weekend_fractions` / `month_multipliers` rows are
/// all errors. Every error names the file; record errors also name the
/// physical 1-based line and, where available, the profile and element.
/// Blank lines between records are skipped; otherwise the file is parsed as
/// RFC 4180 CSV through the same record reader as the schedule files. The
/// single-line header must name `OCHRE Name`, `OCHRE Element`, and `Values`
/// in columns three through five, with `Data Source` optional in column six;
/// additional trailing columns are ignored.
pub fn load_default_profiles(defaults_dir: &Path) -> Result<DefaultProfiles, HaresError> {
    crate::parse_counts::bump_profiles();
    let csv_path = defaults_dir.join(DEFAULT_SCHEDULES_CSV);
    let content = std::fs::read_to_string(&csv_path).map_err(|e| {
        HaresError::Io(format!(
            "default schedule profiles file '{}' could not be read: {e}",
            csv_path.display()
        ))
    })?;
    parse_default_profiles_str(&content, &csv_path)
}

/// The default schedule profiles parsed from the file's content: the
/// content twin of [`load_default_profiles`] for a defaults source whose
/// profiles file is a replacement. The same strictness, the file named the
/// same way.
pub fn parse_default_profiles_str(
    content: &str,
    csv_path: &Path,
) -> Result<DefaultProfiles, HaresError> {
    parse_profiles_csv(content, csv_path)
}

fn parse_profiles_csv(content: &str, csv_path: &Path) -> Result<DefaultProfiles, HaresError> {
    // Intermediate: the values and source line per (ochre_name, element_kind)
    let mut weekday_map: HashMap<String, (usize, [f64; 24])> = HashMap::new();
    let mut weekend_map: HashMap<String, (usize, [f64; 24])> = HashMap::new();
    let mut month_map: HashMap<String, (usize, [f64; 12])> = HashMap::new();

    let (content, mut reader) = csv_record_reader(content);
    let lines = PhysicalLineIndex::new(content.as_bytes());
    let mut record = csv::StringRecord::new();

    // An unterminated quoted field swallows every remaining byte through
    // EOF, so only the record whose span reaches the end of the input can be
    // truncated; `ends_inside_unterminated_quote` owns that check and its
    // rationale. Applied to the header record too: an unterminated header
    // quote swallows the rest of the file.
    let unterminated_quote = |start: usize, end: usize, line_no: usize| {
        ends_inside_unterminated_quote(content, start, end).then(|| {
            HaresError::Io(format!(
                "'{}' line {line_no}: unterminated quoted field at end of CSV",
                csv_path.display()
            ))
        })
    };

    // The first non-blank record is the header.
    let (header_start, header_end) = next_record_span(&mut reader, &mut record, content)
        .map_err(|err| profiles_csv_error(csv_path, err, &lines))?
        .ok_or_else(|| {
            HaresError::Io(format!(
                "'{}': the default schedule profiles CSV is empty",
                csv_path.display()
            ))
        })?;
    let header_line = lines.line_at(header_start as u64) as usize;
    if let Some(err) = unterminated_quote(header_start, header_end, header_line) {
        return Err(err);
    }
    // The EOF guard cannot infer intent when a quote left open in the header
    // is closed by a later record's quoted values. The header is single-line:
    // this rejects that malformed record even when the quote opens in an
    // ignored trailing column. Validate the columns the loader relies on too,
    // so a malformed header cannot silently discard its first data record.
    let valid_header = record.len() >= 5
        && record
            .iter()
            .all(|field| !field.contains('\n') && !field.contains('\r'))
        && ["OCHRE Name", "OCHRE Element", "Values"]
            .iter()
            .enumerate()
            .all(|(index, expected)| {
                record
                    .get(index + 2)
                    .is_some_and(|actual| actual.trim() == *expected)
            })
        && (record.len() == 5
            || record
                .get(5)
                .is_some_and(|actual| actual.trim() == "Data Source"));
    if !valid_header {
        return Err(HaresError::Io(format!(
            "'{}' line {header_line}: malformed CSV header: expected a single-line header \
             with OCHRE Name, OCHRE Element, and Values in columns 3 through 5, with \
             optional Data Source in column 6",
            csv_path.display()
        )));
    }

    while let Some((start, end)) = next_record_span(&mut reader, &mut record, content)
        .map_err(|err| profiles_csv_error(csv_path, err, &lines))?
    {
        let line_no = lines.line_at(start as u64) as usize;
        if let Some(err) = unterminated_quote(start, end, line_no) {
            return Err(err);
        }

        // Parse CSV record handling quoted "Values" field
        let fields: Vec<&str> = record.iter().collect();
        if fields.len() < 5 {
            let raw = content.get(start..end).unwrap_or_default();
            return Err(HaresError::Io(format!(
                "'{}' line {line_no}: row has {} fields, expected at least 5 \
                 (Schedule Name, Element, OCHRE Name, OCHRE Element, Values, Data Source): '{raw}'",
                csv_path.display(),
                fields.len(),
            )));
        }

        let profile_name = fields[2].trim();
        if profile_name.is_empty() || profile_name == "N/A" {
            continue;
        }
        let element = fields[3].trim();
        let values_str = fields[4].trim();

        let mut values: Vec<f64> = Vec::new();
        for token in values_str.split(',') {
            let Some(value) = parse_trimmed_f64(token) else {
                return Err(HaresError::Io(format!(
                    "'{}' line {line_no}: profile '{profile_name}' element '{element}': \
                     value '{token}' does not parse as a finite number",
                    csv_path.display(),
                )));
            };
            values.push(value);
        }

        let value_count = values.len();
        let wrong_count = |expected: usize| {
            HaresError::Io(format!(
                "'{}' line {line_no}: profile '{profile_name}' element '{element}': \
                 {value_count} values, expected {expected}",
                csv_path.display(),
            ))
        };
        let row = ProfileRow {
            csv_path,
            profile: profile_name,
            element,
            line_no,
        };
        match element {
            "weekday_fractions" => {
                let arr: [f64; 24] = values.try_into().map_err(|_| wrong_count(24))?;
                row.insert_into(&mut weekday_map, arr)?;
            }
            "weekend_fractions" => {
                let arr: [f64; 24] = values.try_into().map_err(|_| wrong_count(24))?;
                row.insert_into(&mut weekend_map, arr)?;
            }
            "month_multipliers" => {
                let arr: [f64; 12] = values.try_into().map_err(|_| wrong_count(12))?;
                row.insert_into(&mut month_map, arr)?;
            }
            other => {
                return Err(HaresError::Io(format!(
                    "'{}' line {line_no}: profile '{profile_name}' has unknown \
                     element '{other}': expected weekday_fractions, weekend_fractions \
                     or month_multipliers",
                    csv_path.display(),
                )));
            }
        }
    }

    // Assemble profiles for every name that has any of the three rows; every
    // profile needs all three, and a missing one is an error naming the
    // profile. Sorted for a deterministic error when several are incomplete.
    let mut names: BTreeSet<String> = BTreeSet::new();
    names.extend(weekday_map.keys().cloned());
    names.extend(weekend_map.keys().cloned());
    names.extend(month_map.keys().cloned());
    let mut profiles = HashMap::new();
    for name in &names {
        let missing = |element: &str| {
            HaresError::Io(format!(
                "'{}': profile '{name}' has no {element} row",
                csv_path.display(),
            ))
        };
        let (_, weekday) = weekday_map
            .get(name)
            .ok_or_else(|| missing("weekday_fractions"))?;
        let (_, weekend) = weekend_map
            .get(name)
            .ok_or_else(|| missing("weekend_fractions"))?;
        let (_, months) = month_map
            .get(name)
            .ok_or_else(|| missing("month_multipliers"))?;
        profiles.insert(
            name.clone(),
            DefaultScheduleProfile {
                weekday_fractions: *weekday,
                weekend_fractions: *weekend,
                month_multipliers: *months,
            },
        );
    }

    // Observer capture: log weekday and weekend fractions for each schedule type
    // at simulation startup so users can visually verify distinct patterns.
    #[cfg(feature = "observe")]
    for (name, profile) in &profiles {
        tracing::info!(
            schedule_type = %name,
            weekday_fractions = ?profile.weekday_fractions,
            weekend_fractions = ?profile.weekend_fractions,
            weekday_eq_weekend = profile.weekday_fractions == profile.weekend_fractions,
            "default schedule profile loaded",
        );
    }

    // Invariant: at least the 'Occupancy' schedule must have non-identical
    // weekday and weekend fraction arrays. Identical arrays mean the data
    // was imported verbatim from the ANSI 301 source without weekend
    // derivation; the shipped default schedule CSV is pinned by the unit
    // test `shipped_default_occupancy_has_distinct_weekend`.
    Ok(DefaultProfiles {
        profiles,
        csv_path: Some(csv_path.to_path_buf()),
    })
}

/// Map a `csv::Error` to a profiles parse error naming the file and the
/// 1-based physical line the reader reported.
fn profiles_csv_error(csv_path: &Path, err: csv::Error, lines: &PhysicalLineIndex) -> HaresError {
    let line = err
        .position()
        .map_or("unknown line".to_string(), |position| {
            format!("line {}", lines.line_at(position.byte()))
        });
    HaresError::Io(format!(
        "'{}' {line}: malformed CSV: {err}",
        csv_path.display()
    ))
}

/// Compute the annual mean of a schedule profile analytically.
///
/// This must be used instead of averaging the (potentially short) simulation
/// window, because `max_w = annual_mean_kw / annual_mean_fraction` requires
/// the full-year mean regardless of simulation duration.
///
/// Monthly multipliers are weighted by days-per-month (non-leap year) to
/// correctly account for months of different length.
fn annual_mean_fraction(profile: &DefaultScheduleProfile) -> f64 {
    const DAYS_PER_MONTH: [f64; 12] = [
        31.0, 28.0, 31.0, 30.0, 31.0, 30.0, 31.0, 31.0, 30.0, 31.0, 30.0, 31.0,
    ];
    let weekday_mean: f64 = profile.weekday_fractions.iter().sum::<f64>() / 24.0;
    let weekend_mean: f64 = profile.weekend_fractions.iter().sum::<f64>() / 24.0;
    let hourly_mean = (5.0 * weekday_mean + 2.0 * weekend_mean) / 7.0;
    let total_days: f64 = DAYS_PER_MONTH.iter().sum();
    let month_mean: f64 = profile
        .month_multipliers
        .iter()
        .zip(DAYS_PER_MONTH.iter())
        .map(|(m, d)| m * d)
        .sum::<f64>()
        / total_days;
    hourly_mean * month_mean
}

/// Climate context for schedule injection.
///
/// `ceiling_fan_months` is the twelve-element cooling-month mask derived from
/// the dwelling's full-year weather; `None` when the weather series does not
/// provide all twelve monthly dry-bulb averages. A climate-dependent
/// `"Ceiling Fan"` load fails closed when its tier needs this mask and it is
/// absent.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScheduleInjectionContext {
    /// Twelve monthly cooling factors (`1.0` active, `0.0` inactive), or
    /// `None` when full-year monthly weather averages are unavailable.
    pub ceiling_fan_months: Option<[f64; 12]>,
}

/// The live-roster context a single candidate spec's schedule injection
/// reads: the wet-appliance specs supplying the hot-water draw's daily
/// volumes, the surviving water-heating specs whose existing shared-appliance
/// draw columns must follow prospective hot-water apportionment, and the
/// water-heating population counts the derived column naming and
/// appliance-share apportionment use.
#[derive(Debug, Clone, Copy)]
pub struct LiveScheduleInjectionContext<'a> {
    /// Prospective wet-appliance specs (`Clothes Washer`, `Dishwasher`)
    /// whose daily hot-water volumes the candidate and surviving water
    /// heaters apportion.
    pub wet_appliance_specs: &'a [EquipmentSpec],
    /// Water heating system count in the live roster after the candidate
    /// joins (or after a replacement evicts its target).
    pub water_heater_count: usize,
    /// Water heating system count in the live roster before the change; when
    /// it differs from `water_heater_count`, surviving shared-appliance draw
    /// columns are re-apportioned in place for the prospective population.
    pub previous_water_heater_count: usize,
    /// Whether the prospective roster adds, removes, or replaces a clothes
    /// washer or dishwasher. A wet-appliance change requires survivor
    /// reconciliation even when the water-heating population stays constant.
    pub wet_appliance_changed: bool,
    /// Zero-based roster slot the candidate's derived column names use.
    pub water_heater_slot: usize,
    /// Surviving water-heating schedule metadata (excluding a replaced
    /// target) whose existing `appliance_draw_flow_rate_source` columns are
    /// reconciled when the water-heater population or a wet appliance
    /// changes.
    pub surviving_water_heater_specs: &'a [WaterHeaterScheduleInfo],
}

/// Inject resolved power/event schedule metadata into equipment specs.
///
/// `profiles` are the default schedule profiles, parsed once by the
/// caller's defaults handle: the injection reads the shared handle's
/// table, never the file again. `None` runs with no default profiles (the
/// config's no-defaults-directory rule).
///
/// This convenience wrapper forwards [`ScheduleInjectionContext::default()`]
/// with no weather-derived ceiling-fan cooling-month mask. Callers whose specs
/// include a climate-scaled `"Ceiling Fan"` load must use
/// [`inject_schedule_into_specs_with_pre_period`] and pass the weather mask in
/// [`ScheduleInjectionContext`].
pub fn inject_schedule_into_specs(
    specs: &mut Vec<EquipmentSpec>,
    schedule: &mut ScheduleTimeSeries,
    profiles: Option<&DefaultProfiles>,
    defaults: &DefaultsStore,
    warnings: &mut Vec<Warning>,
) -> Result<(), HaresError> {
    inject_schedule_into_specs_with_pre_period(
        specs,
        schedule,
        None,
        1,
        profiles,
        defaults,
        ScheduleInjectionContext::default(),
        warnings,
    )
}

/// [`inject_schedule_into_specs`] with the schedule's pre-period columns:
/// the columns as loaded, before
/// [`apply_unavailable_periods`](crate::unavailable_periods::apply_unavailable_periods)
/// zeroed the periods' steps (`apply_unavailable_periods` returns them). The draw and
/// power normalizations take their mean from the pre-period column and
/// their shape from the zeroed one, OpenStudio-HPXML's shape: the peak
/// comes from the pre-period schedule (`schedules.rb:1051-1052`) and the
/// zeroing removes the period's volume instead of spreading it over the
/// remaining days. `None` when no period ran.
///
/// `upsample_factor` is the schedule rows' expansion: an upsample resample
/// holds the source-resolution rows, each standing for that many sim steps,
/// so the per-step means and series this injects (the event replay's power
/// series, the normalizations' means) take the rows' values at the
/// expansion's step count -- the same values in the same order the
/// materialised rows carried. 1 when the rows are per-step.
#[allow(clippy::too_many_arguments)]
pub fn inject_schedule_into_specs_with_pre_period(
    specs: &mut Vec<EquipmentSpec>,
    schedule: &mut ScheduleTimeSeries,
    pre_period_columns: Option<&[ScheduleColumn]>,
    upsample_factor: u32,
    profiles: Option<&DefaultProfiles>,
    defaults: &DefaultsStore,
    context: ScheduleInjectionContext,
    warnings: &mut Vec<Warning>,
) -> Result<(), HaresError> {
    let mut csv_col_map: HashMap<String, usize> = schedule
        .column_names
        .iter()
        .enumerate()
        .map(|(i, name)| (name.clone(), i))
        .collect();
    copy_basement_lighting_column(
        schedule,
        &mut csv_col_map,
        specs.iter().any(|s| s.name == "Basement Lighting"),
    )?;

    // Invariant: check for unknown CSV columns before any processing. A
    // column neither the mapping table nor the environment reads is reported
    // once per column as a `Warning`, so a column the mapping table should
    // know about is never silently ignored.
    {
        let unknown = find_unknown_schedule_columns(&csv_col_map);
        for col_name in &unknown {
            warnings.push(Warning::new(
                "schedule",
                format!(
                    "schedule CSV column '{col_name}' has no entry in COLUMN_MAPPINGS \
                     and the environment does not read it; HARES does not read it"
                ),
            ));
        }
    }

    ensure_specs_for_csv_columns(specs, &csv_col_map, defaults, warnings);

    let loaded_profiles;
    let profiles = match profiles {
        Some(shared) => shared,
        None => {
            loaded_profiles = DefaultProfiles::default();
            &loaded_profiles
        }
    };

    let schedule_family = schedule_format_family(&csv_col_map);
    let mapping_by_equipment: HashMap<&str, &ColumnMapping> = COLUMN_MAPPINGS
        .iter()
        .filter(|m| {
            m.applies_to(schedule_family)
                && matches!(
                    m.category,
                    ScheduleCategory::Power
                        | ScheduleCategory::EventWindow
                        | ScheduleCategory::Occupancy
                )
        })
        .map(|m| (m.equipment_name, m))
        .collect();

    // Invariant: if HPXML-derived pool/spa specs have annual energy but the
    // schedule CSV also has pool/spa columns, the CSV fractions will override
    // the HPXML extension fractions (while HPXML annual energy is used for
    // max_kW scaling). This is the documented precedence; no warning.

    for spec in specs.iter_mut() {
        // Ventilation Fan: constant power from equipment properties, not schedule CSV.
        // Mirrors OCHRE: schedule["Ventilation Fan (kW)"] = equipment["Power (W)"] / 1000
        if spec.name == "Ventilation Fan" {
            inject_constant_power_schedule(spec, schedule.len())?;
            continue;
        }

        let Some(mapping) = mapping_by_equipment.get(spec.name.as_str()) else {
            continue;
        };

        match mapping.category {
            ScheduleCategory::Power => {
                inject_power_schedule(
                    spec,
                    mapping,
                    &csv_col_map,
                    schedule,
                    upsample_factor,
                    profiles,
                    pre_period_columns,
                    context.ceiling_fan_months,
                )?;
            }
            ScheduleCategory::EventWindow => {
                inject_event_schedule(spec, mapping, &csv_col_map, schedule, upsample_factor)?;
            }
            ScheduleCategory::Occupancy => {
                inject_occupancy_schedule(spec, schedule, profiles);
            }
            ScheduleCategory::Setpoint | ScheduleCategory::WaterHeater => {}
            ScheduleCategory::NotUsed { .. } => {}
        }
    }

    // Setpoint columns: inject per-timestep arrays from schedule CSV into
    // any heating/cooling HVAC equipment. The CSV column `heating_setpoint`
    // maps to all heating equipment, `cooling_setpoint` to all cooling.
    // When neither a schedule CSV column nor HPXML-derived setpoints are
    // present, the unit takes OS-HPXML's manual-thermostat default
    // (68 °F heating, 78 °F cooling), recorded as a warning naming it.
    inject_setpoint_schedules(
        specs,
        &csv_col_map,
        schedule,
        upsample_factor,
        pre_period_columns,
        warnings,
    )?;
    Ok(())
}

/// OCHRE schedule.py:390-391: copy zone-specific schedules when the schedule
/// file lacks them: Basement Lighting follows the interior lighting column
/// when `lighting_basement` is absent but `lighting_interior` is present.
fn copy_basement_lighting_column(
    schedule: &mut ScheduleTimeSeries,
    csv_col_map: &mut HashMap<String, usize>,
    needed: bool,
) -> Result<(), HaresError> {
    if needed
        && !csv_col_map.contains_key("lighting_basement")
        && let Some(&interior_idx) = csv_col_map.get("lighting_interior")
    {
        // The copy shares the interior column's values by pointer: the two
        // columns stay one allocation until one of them is detached.
        let values = schedule.columns[interior_idx].clone();
        let aggregation = schedule
            .column_aggregations
            .get(interior_idx)
            .copied()
            .unwrap_or(ColumnAggregation::Mean);
        schedule
            .add_column_shared("lighting_basement", values, aggregation)
            .map_err(|error| {
                HaresError::Io(format!(
                    "copying lighting_interior to lighting_basement for Basement Lighting \
                     failed: {error}"
                ))
            })?;
        if let Some(&idx) = schedule.column_index.get("lighting_basement") {
            csv_col_map.insert("lighting_basement".to_string(), idx);
        }
    }
    Ok(())
}

/// Inject the schedule metadata one candidate spec needs when it joins a live
/// dwelling, without re-running the assembly's roster-wide normalization
/// (CSV-column synthesis, unknown-column warnings, or column copies for
/// equipment already present). The injection shares every per-equipment
/// resolver with [`inject_schedule_into_specs_with_pre_period`], and receives
/// the live roster's water-heating context so the candidate's hot-water draw
/// apportions against the existing systems rather than against itself alone.
///
/// # Errors
///
/// The same equipment/schedule resolution errors the assembly-time injection
/// raises (a malformed power source, an implausible setpoint column, a missing
/// wet-appliance column for a positive draw, or a schedule that cannot hold
/// the resolved setpoint source).
#[expect(
    clippy::too_many_arguments,
    reason = "the live schedule entry point threads the candidate spec, staged schedule, pre-period context, profiles, roster slices, and warning sink"
)]
pub fn inject_schedule_into_live_spec(
    spec: &mut EquipmentSpec,
    schedule: &mut ScheduleTimeSeries,
    pre_period_columns: Option<&[ScheduleColumn]>,
    upsample_factor: u32,
    profiles: Option<&DefaultProfiles>,
    context: ScheduleInjectionContext,
    roster: LiveScheduleInjectionContext<'_>,
    warnings: &mut Vec<Warning>,
) -> Result<(), HaresError> {
    let mut csv_col_map: HashMap<String, usize> = schedule
        .column_names
        .iter()
        .enumerate()
        .filter(|(_, name)| !name.is_empty())
        .map(|(i, name)| (name.clone(), i))
        .collect();
    copy_basement_lighting_column(schedule, &mut csv_col_map, spec.name == "Basement Lighting")?;

    let loaded_profiles;
    let profiles = match profiles {
        Some(shared) => shared,
        None => {
            loaded_profiles = DefaultProfiles::default();
            &loaded_profiles
        }
    };

    let schedule_family = schedule_format_family(&csv_col_map);
    let mapping_by_equipment: HashMap<&str, &ColumnMapping> = COLUMN_MAPPINGS
        .iter()
        .filter(|m| {
            m.applies_to(schedule_family)
                && matches!(
                    m.category,
                    ScheduleCategory::Power
                        | ScheduleCategory::EventWindow
                        | ScheduleCategory::Occupancy
                )
        })
        .map(|m| (m.equipment_name, m))
        .collect();

    if spec.name == "Ventilation Fan" {
        inject_constant_power_schedule(spec, schedule.len())?;
    } else if let Some(mapping) = mapping_by_equipment.get(spec.name.as_str()) {
        match mapping.category {
            ScheduleCategory::Power => {
                inject_power_schedule(
                    spec,
                    mapping,
                    &csv_col_map,
                    schedule,
                    upsample_factor,
                    profiles,
                    pre_period_columns,
                    context.ceiling_fan_months,
                )?;
            }
            ScheduleCategory::EventWindow => {
                inject_event_schedule(spec, mapping, &csv_col_map, schedule, upsample_factor)?;
            }
            ScheduleCategory::Occupancy => {
                inject_occupancy_schedule(spec, schedule, profiles);
            }
            ScheduleCategory::Setpoint | ScheduleCategory::WaterHeater => {}
            ScheduleCategory::NotUsed { .. } => {}
        }
    }

    inject_live_setpoint_schedule(
        spec,
        &csv_col_map,
        schedule,
        upsample_factor,
        pre_period_columns,
        roster,
        warnings,
    )?;
    Ok(())
}

/// HVAC equipment names that consume heating setpoints.
pub(crate) const HEATING_EQUIPMENT: &[&str] = &[
    "ASHP Heater",
    "MSHP Heater",
    "GSHP Heater",
    "WSHP Heater",
    "Gas Furnace",
    "Electric Furnace",
    "Oil Furnace",
    "Electric Baseboard",
    "Gas Boiler",
    "Electric Boiler",
    "Oil Boiler",
];

/// HVAC equipment names that consume cooling setpoints.
pub(crate) const COOLING_EQUIPMENT: &[&str] = &[
    "ASHP Cooler",
    "MSHP Cooler",
    "GSHP Cooler",
    "WSHP Cooler",
    "Air Conditioner",
    "Room AC",
];

/// Whether `name` consumes the canonical `heating_setpoint` schedule column:
/// the heating equipment classes plus the both-axis `Ideal HVAC` unit, which
/// `crates/hares-input/src/hpxml/zone_controls.rs` already treats as heating
/// equipment. Kept apart from [`HEATING_EQUIPMENT`] so the OS-HPXML default
/// setpoint injection and `check_hvac_setpoint_invariants` keep their
/// one-sided contract.
fn consumes_heating_setpoint_column(name: &str) -> bool {
    HEATING_EQUIPMENT.contains(&name) || name == "Ideal HVAC"
}

/// Whether `name` consumes the canonical `cooling_setpoint` schedule column:
/// the cooling equipment classes plus the both-axis `Ideal HVAC` unit.
fn consumes_cooling_setpoint_column(name: &str) -> bool {
    COOLING_EQUIPMENT.contains(&name) || name == "Ideal HVAC"
}

fn spec_has_setpoint_source(spec: &EquipmentSpec, prefix: &str) -> bool {
    let key = format!("{prefix}_setpoint_source");
    spec.typed_config
        .as_ref()
        .and_then(|tc| match &tc.payload {
            ConfigPayload::Typed { data, .. } => Some(data),
            _ => None,
        })
        .and_then(|data| find_setpoint_source(data, &key))
        .is_some()
}

/// Read a setpoint key from the typed config's direct `setpoint` block.
fn find_setpoint_source<'a>(data: &'a Value, key: &str) -> Option<&'a Value> {
    let obj = data.as_object()?;
    if let Some(sp) = obj.get("setpoint")
        && let Some(v) = sp.get(key)
    {
        return Some(v);
    }
    None
}

/// Give `spec` OS-HPXML's default `prefix` ("heating" or "cooling")
/// setpoint and record the substitution as a warning naming the unit.
fn inject_default_setpoint(
    spec: &mut EquipmentSpec,
    prefix: &str,
    default_f: f64,
    disabled_setpoint_c: f64,
    warnings: &mut Vec<Warning>,
) -> Result<(), HaresError> {
    let setpoint_c = hares_physics::units::temperature_f_to_c(default_f);
    if setpoint_value_is_implausible(setpoint_c, disabled_setpoint_c) {
        return Err(HaresError::Equipment(format!(
            "the {prefix} setpoint default {default_f} °F resolves to {setpoint_c:.2} °C, \
             outside the plausible range \
             [{SETPOINT_PLAUSIBILITY_MIN_C}, {SETPOINT_PLAUSIBILITY_MAX_C}] °C"
        )));
    }
    // The config enum is internally tagged, so a constant travels as a flat
    // daily profile.
    let source = serde_json::to_value(ScheduleSourceConfig::DailyProfile {
        weekday: [setpoint_c; 24],
        weekend: [setpoint_c; 24],
        month_multipliers: [1.0; 12],
        max_value: 1.0,
    })
    .map_err(|e| HaresError::Equipment(format!("{}: setpoint source: {e}", spec.name)))?;
    let inserted = spec
        .typed_config
        .as_mut()
        .and_then(|typed| match &mut typed.payload {
            ConfigPayload::Typed { data, .. } => data.as_object_mut(),
            ConfigPayload::Raw { .. } => None,
        })
        .is_some_and(|obj| {
            insert_setpoint_into_obj(obj, &format!("{prefix}_setpoint_source"), source)
        });
    if !inserted {
        return Err(HaresError::Equipment(format!(
            "{}: no {prefix} setpoint in the HPXML or the schedule, and the unit's \
             config has no setpoint block to take the default",
            spec.name
        )));
    }
    warnings.push(Warning::new(
        "schedule",
        format!(
            "{}: no {prefix} setpoint in the HPXML or the schedule; defaulted to \
             {default_f} °F ({setpoint_c:.2} °C) as OS-HPXML does",
            spec.name
        ),
    ));
    Ok(())
}

/// Insert `value` under `key` in the config's `setpoint` block; false when
/// the config has no such block.
fn insert_setpoint_into_obj(obj: &mut Map<String, Value>, key: &str, value: Value) -> bool {
    match obj.get_mut("setpoint").and_then(Value::as_object_mut) {
        Some(sp_obj) => {
            sp_obj.insert(key.to_string(), value);
            true
        }
        None => false,
    }
}

/// The resolved setpoint's plausibility band: a value outside
/// [`SETPOINT_PLAUSIBILITY_MIN_C`, `SETPOINT_PLAUSIBILITY_MAX_C`] °C
/// fails the construction naming the source and the value. The band's
/// purpose is the unit-convention mistake (a Celsius file read under the
/// OS-HPXML Fahrenheit convention lands an order of magnitude outside
/// every habitable setpoint) and any corrupt value, not a style opinion:
/// the OS-HPXML defaults sit far inside it. The engine's disabled
/// setpoints are the exception: a schedule hour carrying one declares the
/// side off for that hour (the thermostat's own schedule-override path
/// installs the same values for a disabled side), so they are declared
/// inputs, not misread temperatures. Each side admits only its own
/// off-state: a heating value of the cooling sentinel is a value no
/// setpoint path can produce, so it stays implausible.
pub(crate) fn setpoint_value_is_implausible(value: f64, disabled_setpoint_c: f64) -> bool {
    !(SETPOINT_PLAUSIBILITY_MIN_C..=SETPOINT_PLAUSIBILITY_MAX_C).contains(&value)
        && value != disabled_setpoint_c
}

/// The applied setpoint column's plausibility: the first value outside
/// the plausible band fails the construction naming the column and the
/// value. The column is already in Celsius here (the parser converted
/// the Fahrenheit convention), so the named value is the value the
/// thermostat would see.
fn validate_setpoint_column(
    schedule: &ScheduleTimeSeries,
    col_idx: usize,
    column: &str,
    disabled_setpoint_c: f64,
) -> Result<(), HaresError> {
    let values = schedule.columns.get(col_idx).ok_or_else(|| {
        HaresError::Equipment(format!(
            "schedule CSV column '{column}': the column index {col_idx} is not in the \
                 schedule's columns"
        ))
    })?;
    if let Some(value) = values
        .iter()
        .find(|value| setpoint_value_is_implausible(*value, disabled_setpoint_c))
    {
        return Err(HaresError::Equipment(format!(
            "schedule CSV column '{column}': the resolved setpoint {value:.2} °C is outside \
             the plausible range [{SETPOINT_PLAUSIBILITY_MIN_C}, {SETPOINT_PLAUSIBILITY_MAX_C}] °C; \
             the OS-HPXML detailed-schedule convention carries these columns in degrees \
             Fahrenheit, and a file written in Celsius read under it is the usual cause"
        )));
    }
    Ok(())
}

/// The HPXML setpoint profile's plausibility: the first value outside
/// the plausible band fails the construction naming the side, the
/// elements the profile came from and the value.
pub(crate) fn validate_setpoint_profile(prefix: &str, values: &[f64]) -> Result<(), HaresError> {
    let disabled_setpoint_c = if prefix == "heating" {
        HEATING_DISABLED_SETPOINT_C
    } else {
        COOLING_DISABLED_SETPOINT_C
    };
    if let Some(&value) = values
        .iter()
        .find(|&value| setpoint_value_is_implausible(*value, disabled_setpoint_c))
    {
        return Err(HaresError::Equipment(format!(
            "the HPXML {prefix} setpoints (the HVACControl's SetpointTemp{side}Season element \
             or its Weekday/WeekendSetpointTemps{side}Season arrays): the resolved setpoint \
             {value:.2} °C is outside the plausible range \
             [{SETPOINT_PLAUSIBILITY_MIN_C}, {SETPOINT_PLAUSIBILITY_MAX_C}] °C",
            side = if prefix == "heating" {
                "Heating"
            } else {
                "Cooling"
            },
        )));
    }
    Ok(())
}

/// Resolve each HVAC side's thermostat setpoints by the OpenStudio-HPXML
/// rule and record the active source on the spec.
///
/// The rule (OpenStudio-HPXML `HPXMLtoOpenStudio/resources/hvac.rb`
/// `apply_setpoints`, master `57bd1b88`, lines 1641-1741): per side, a
/// schedule-file column when present ("permit mixing detailed schedules
/// with simple schedules", hvac.rb:1665), else the HPXML setpoints
/// (`get_hvac_setpoints`, hvac.rb:1768-1829: the hourly weekday and
/// weekend extension arrays when both are declared, else the constant
/// `SetpointTemp*Season` element with its setback, hvac.rb:1785-1798),
/// else the default profile: OS-HPXML's manual-thermostat defaults, 68 F
/// heating and 78 F cooling (`defaults.rb:2827-2848`
/// `apply_hvac_control`). When a column and HPXML setpoints are both
/// given, OS-HPXML warns "Both 'heating_setpoint' schedule file and
/// heating setpoint temperature provided; the latter will be ignored."
/// (hvac.rb:1669-1675); HARES warns for every ignored input, so no choice
/// is silent. The schedule-file setpoint columns are degrees Fahrenheit in
/// OS-HPXML's detailed-schedule convention ("Detailed Schedule Inputs",
/// converted in `schedules.rb:1465-1484`): the parser reads them in
/// Fahrenheit and converts every value to Celsius at the parse, the rule
/// and its citations stated in `docs/PHYSICS_DECISIONS.md`'s setpoint
/// section.
///
/// The resolution is recorded per side in the spec's
/// `heating_setpoint_source` / `cooling_setpoint_source`, and the source
/// the engine reads its setpoints from (the config's
/// `{prefix}_setpoint_source`) always carries the same tier the record
/// names.
fn inject_setpoint_schedules(
    specs: &mut [EquipmentSpec],
    csv_col_map: &HashMap<String, usize>,
    schedule: &mut ScheduleTimeSeries,
    upsample_factor: u32,
    pre_period_columns: Option<&[ScheduleColumn]>,
    warnings: &mut Vec<Warning>,
) -> Result<(), HaresError> {
    // The mapping table accepts the column, and no code applies it: a
    // schedule input that is accepted is applied, so the column stops the
    // construction naming it. Applying it would be a new water-heater
    // setpoint schedule, which no decision calls for.
    if csv_col_map.contains_key("water_heater_setpoint") {
        return Err(HaresError::Equipment(
            "schedule CSV column 'water_heater_setpoint': HARES does not apply a \
             water-heater setpoint column (the tank setpoint comes from the HPXML); \
             remove the column from the schedule file"
                .to_string(),
        ));
    }

    // Store only the column index -- the equipment resolves the value each
    // timestep from the environment's schedule domain payload. No materialization.
    let heating_col = csv_col_map.get("heating_setpoint").copied();
    let cooling_col = csv_col_map.get("cooling_setpoint").copied();

    // The applied column's plausibility, checked once per side before any
    // spec consumes it: every value the run could resolve must lie in the
    // plausible band, and the failure names the column and the value. A
    // file written in Celsius and read under the Fahrenheit convention
    // lands an order of magnitude outside the band, which is the check's
    // purpose to catch at construction.
    if let Some(col_idx) = heating_col
        && specs
            .iter()
            .any(|spec| consumes_heating_setpoint_column(&spec.name))
    {
        validate_setpoint_column(
            schedule,
            col_idx,
            "heating_setpoint",
            HEATING_DISABLED_SETPOINT_C,
        )?;
    }
    if let Some(col_idx) = cooling_col
        && specs
            .iter()
            .any(|spec| consumes_cooling_setpoint_column(&spec.name))
    {
        validate_setpoint_column(
            schedule,
            col_idx,
            "cooling_setpoint",
            COOLING_DISABLED_SETPOINT_C,
        )?;
    }

    // One warning per side when the column and the HPXML setpoints are
    // both given: the overlap is an input property, not a per-unit one.
    // OS-HPXML warns the same way for the simple SetpointTemp*Season
    // element (hvac.rb:1669-1675); HARES warns for every ignored HPXML
    // input, so no choice is silent.
    let heating_overlap = heating_col.is_some()
        && specs.iter().any(|spec| {
            consumes_heating_setpoint_column(&spec.name)
                && spec_has_setpoint_source(spec, "heating")
        });
    let cooling_overlap = cooling_col.is_some()
        && specs.iter().any(|spec| {
            consumes_cooling_setpoint_column(&spec.name)
                && spec_has_setpoint_source(spec, "cooling")
        });
    if heating_overlap {
        warnings.push(Warning::new(
            "schedule",
            "both the 'heating_setpoint' schedule column and the HPXML heating setpoints \
             (the HVACControl's SetpointTempHeatingSeason element or its \
             WeekdaySetpointTempsHeatingSeason and WeekendSetpointTempsHeatingSeason \
             arrays) are provided; the HPXML heating setpoints are ignored",
        ));
    }
    if cooling_overlap {
        warnings.push(Warning::new(
            "schedule",
            "both the 'cooling_setpoint' schedule column and the HPXML cooling setpoints \
             (the HVACControl's SetpointTempCoolingSeason element or its \
             WeekdaySetpointTempsCoolingSeason and WeekendSetpointTempsCoolingSeason \
             arrays) are provided; the HPXML cooling setpoints are ignored",
        ));
    }

    let water_heater_roster = WaterHeaterScheduleRoster::from_specs(specs, 0, None);
    inject_water_heater_schedule_columns(
        specs,
        &water_heater_roster,
        csv_col_map,
        schedule,
        upsample_factor,
        pre_period_columns,
    )?;

    for spec in specs.iter_mut() {
        inject_setpoints_for_spec(spec, heating_col, cooling_col, warnings)?;
    }
    Ok(())
}

/// Inject the setpoint metadata one live candidate needs: validates only the
/// side(s) the candidate consumes, records the candidate's HPXML/schedule
/// overlap warning, apportions its water-heater draw against the live roster,
/// and resolves its setpoint sources.
fn inject_live_setpoint_schedule(
    spec: &mut EquipmentSpec,
    csv_col_map: &HashMap<String, usize>,
    schedule: &mut ScheduleTimeSeries,
    upsample_factor: u32,
    pre_period_columns: Option<&[ScheduleColumn]>,
    roster: LiveScheduleInjectionContext<'_>,
    warnings: &mut Vec<Warning>,
) -> Result<(), HaresError> {
    if csv_col_map.contains_key("water_heater_setpoint") {
        return Err(HaresError::Equipment(
            "schedule CSV column 'water_heater_setpoint': HARES does not apply a \
             water-heater setpoint column (the tank setpoint comes from the HPXML); \
             remove the column from the schedule file"
                .to_string(),
        ));
    }

    let heating_col = csv_col_map.get("heating_setpoint").copied();
    let cooling_col = csv_col_map.get("cooling_setpoint").copied();

    if let Some(col_idx) = heating_col
        && consumes_heating_setpoint_column(&spec.name)
    {
        validate_setpoint_column(
            schedule,
            col_idx,
            "heating_setpoint",
            HEATING_DISABLED_SETPOINT_C,
        )?;
        if spec_has_setpoint_source(spec, "heating") {
            warnings.push(Warning::new(
                "schedule",
                "both the 'heating_setpoint' schedule column and the HPXML heating setpoints \
                 (the HVACControl's SetpointTempHeatingSeason element or its \
                 WeekdaySetpointTempsHeatingSeason and WeekendSetpointTempsHeatingSeason \
                 arrays) are provided; the HPXML heating setpoints are ignored",
            ));
        }
    }
    if let Some(col_idx) = cooling_col
        && consumes_cooling_setpoint_column(&spec.name)
    {
        validate_setpoint_column(
            schedule,
            col_idx,
            "cooling_setpoint",
            COOLING_DISABLED_SETPOINT_C,
        )?;
        if spec_has_setpoint_source(spec, "cooling") {
            warnings.push(Warning::new(
                "schedule",
                "both the 'cooling_setpoint' schedule column and the HPXML cooling setpoints \
                 (the HVACControl's SetpointTempCoolingSeason element or its \
                 WeekdaySetpointTempsCoolingSeason and WeekendSetpointTempsCoolingSeason \
                 arrays) are provided; the HPXML cooling setpoints are ignored",
            ));
        }
    }

    let water_heater_roster = WaterHeaterScheduleRoster::from_specs(
        roster.wet_appliance_specs,
        roster.water_heater_slot,
        Some(roster.water_heater_count),
    );
    inject_water_heater_schedule_columns(
        std::slice::from_mut(spec),
        &water_heater_roster,
        csv_col_map,
        schedule,
        upsample_factor,
        pre_period_columns,
    )?;
    if roster.previous_water_heater_count != roster.water_heater_count
        || roster.wet_appliance_changed
    {
        reconcile_live_water_heater_appliance_draws(
            roster.surviving_water_heater_specs,
            roster.wet_appliance_specs,
            roster.water_heater_count,
            csv_col_map,
            schedule,
            upsample_factor,
            pre_period_columns,
        )?;
    }

    inject_setpoints_for_spec(spec, heating_col, cooling_col, warnings)
}

/// Rewrite every schedule-column reference in `spec` according to `remaps`,
/// matching the parameter bag's `*_schedule_col` keys, the typed overrides,
/// and nested typed-config `ColumnRef` objects. This keeps a retained
/// equipment spec aligned with the slot relocation that restored its derived
/// columns into new schedule indices.
pub fn remap_schedule_column_indices(
    spec: &mut EquipmentSpec,
    remaps: &[hares_types::ScheduleColumnRemap],
) {
    if remaps.is_empty() {
        return;
    }
    remap_schedule_columns_in_map(&mut spec.parameters, remaps);
    remap_schedule_columns_in_map(&mut spec.typed_overrides, remaps);
    if let Some(typed) = &mut spec.typed_config
        && let ConfigPayload::Typed { data, .. } = &mut typed.payload
    {
        remap_schedule_columns_in_value(data, remaps);
    }
}

fn remap_schedule_column_index(
    raw: u64,
    remaps: &[hares_types::ScheduleColumnRemap],
) -> Option<u64> {
    let index = usize::try_from(raw).ok()?;
    let remap = remaps.iter().find(|remap| remap.from == index)?;
    u64::try_from(remap.to).ok()
}

fn remap_schedule_columns_in_map(
    map: &mut Map<String, Value>,
    remaps: &[hares_types::ScheduleColumnRemap],
) {
    for (key, value) in map.iter_mut() {
        if key.ends_with("_schedule_col")
            && let Some(raw) = value.as_u64()
            && let Some(mapped) = remap_schedule_column_index(raw, remaps)
        {
            *value = Value::from(mapped);
        }
        remap_schedule_columns_in_value(value, remaps);
    }
}

fn remap_schedule_columns_in_value(value: &mut Value, remaps: &[hares_types::ScheduleColumnRemap]) {
    match value {
        Value::Object(map) => {
            if map.get("kind").and_then(Value::as_str) == Some("column_ref")
                && let Some(mapped) = map
                    .get("col_idx")
                    .and_then(Value::as_u64)
                    .and_then(|raw| remap_schedule_column_index(raw, remaps))
            {
                map.insert("col_idx".to_string(), Value::from(mapped));
            }
            for nested in map.values_mut() {
                remap_schedule_columns_in_value(nested, remaps);
            }
        }
        Value::Array(items) => {
            for item in items {
                remap_schedule_columns_in_value(item, remaps);
            }
        }
        _ => {}
    }
}

/// Every schedule column index referenced by `spec`, from both the parameter
/// bag and the typed config's `ColumnRef` sources.
///
/// The live roster uses this to decide which schedule-managed derived columns
/// an evicted equipment exclusively owned. Base columns and columns still
/// referenced by a surviving spec are never retired; callers filter through
/// [`ScheduleTimeSeries::is_managed_derived_column`](crate::ScheduleTimeSeries::is_managed_derived_column).
#[must_use]
pub fn referenced_schedule_column_indices(spec: &EquipmentSpec) -> Vec<usize> {
    let mut indices = BTreeSet::new();
    collect_schedule_columns_from_map(&spec.parameters, &mut indices);
    collect_schedule_columns_from_map(&spec.typed_overrides, &mut indices);
    if let Some(typed) = &spec.typed_config
        && let ConfigPayload::Typed { data, .. } = &typed.payload
    {
        collect_schedule_columns_from_value(data, &mut indices);
    }
    indices.into_iter().collect()
}

fn collect_schedule_columns_from_map(map: &Map<String, Value>, out: &mut BTreeSet<usize>) {
    for (key, value) in map {
        if key.ends_with("_schedule_col")
            && let Some(index) = value.as_u64().and_then(|raw| usize::try_from(raw).ok())
        {
            out.insert(index);
        }
        collect_schedule_columns_from_value(value, out);
    }
}

fn collect_schedule_columns_from_value(value: &Value, out: &mut BTreeSet<usize>) {
    match value {
        Value::Object(map) => {
            if map.get("kind").and_then(Value::as_str) == Some("column_ref")
                && let Some(index) = map
                    .get("col_idx")
                    .and_then(Value::as_u64)
                    .and_then(|raw| usize::try_from(raw).ok())
            {
                out.insert(index);
            }
            collect_schedule_columns_from_map(map, out);
        }
        Value::Array(items) => {
            for item in items {
                collect_schedule_columns_from_value(item, out);
            }
        }
        _ => {}
    }
}

/// The typed schedule column index stamped on `spec` for `field`, when that
/// source is a `ColumnRef`.
fn typed_schedule_column_index(spec: &EquipmentSpec, field: &str) -> Option<usize> {
    let typed = spec.typed_config.as_ref()?;
    let ConfigPayload::Typed {
        data: Value::Object(data),
        ..
    } = &typed.payload
    else {
        return None;
    };
    let source: ScheduleSourceConfig = serde_json::from_value(data.get(field)?.clone()).ok()?;
    if let ScheduleSourceConfig::ColumnRef { col_idx, .. } = source {
        Some(col_idx)
    } else {
        None
    }
}

/// The water-heater schedule metadata carried by a spec: class, hot supply
/// temperature, DHW load share, HPXML source identity, and any existing
/// appliance-draw column reference.
pub fn water_heater_schedule_info(spec: &EquipmentSpec) -> WaterHeaterScheduleInfo {
    WaterHeaterScheduleInfo {
        class: spec.name.clone(),
        instance_name: spec.effective_instance_name().to_string(),
        hot_supply_temp_c: water_heater_hot_supply_temp_c(spec),
        fraction_dhw_load_served: spec
            .parameters
            .get("fraction_dhw_load_served")
            .and_then(Value::as_f64)
            .unwrap_or(1.0),
        system_id: spec.system_id.clone(),
        appliance_draw_column_index: typed_schedule_column_index(
            spec,
            "appliance_draw_flow_rate_source",
        ),
    }
}

/// Recompute every listed water heater's existing appliance-draw column for
/// the current wet-appliance roster and water-heater population. Used when a
/// returned equipment box rejoins through the trait-object roster API and
/// changes the hot-water population without a new spec injection.
pub fn reconcile_live_water_heater_schedules(
    water_heater_specs: &[EquipmentSpec],
    wet_appliance_specs: &[EquipmentSpec],
    wh_count: usize,
    schedule: &mut ScheduleTimeSeries,
    upsample_factor: u32,
    pre_period_columns: Option<&[ScheduleColumn]>,
) -> Result<(), HaresError> {
    let water_heaters: Vec<WaterHeaterScheduleInfo> = water_heater_specs
        .iter()
        .map(water_heater_schedule_info)
        .collect();
    reconcile_live_water_heater_schedule_infos(
        &water_heaters,
        wet_appliance_specs,
        wh_count,
        schedule,
        upsample_factor,
        pre_period_columns,
    )
}

/// Recompute every listed water heater's existing appliance-draw column from
/// equipment-owned schedule metadata, for rosters carrying specless
/// trait-object heaters as well as spec-backed ones.
pub fn reconcile_live_water_heater_schedule_infos(
    water_heaters: &[WaterHeaterScheduleInfo],
    wet_appliance_specs: &[EquipmentSpec],
    wh_count: usize,
    schedule: &mut ScheduleTimeSeries,
    upsample_factor: u32,
    pre_period_columns: Option<&[ScheduleColumn]>,
) -> Result<(), HaresError> {
    let csv_col_map: HashMap<String, usize> = schedule
        .column_names
        .iter()
        .enumerate()
        .filter(|(_, name)| !name.is_empty())
        .map(|(index, name)| (name.clone(), index))
        .collect();
    reconcile_live_water_heater_appliance_draws(
        water_heaters,
        wet_appliance_specs,
        wh_count,
        &csv_col_map,
        schedule,
        upsample_factor,
        pre_period_columns,
    )
}

/// Re-apportions surviving water heaters' existing combined wet-appliance
/// draw series at the prospective population `wh_count`, rewriting each
/// existing derived column in place so the `ColumnRef` index live equipment
/// already holds stays valid. Each heater's series is recomputed from the
/// base washer/dishwasher columns with that heater's own shares, so mixed
/// shared-distribution and in-unit components move independently and in-unit
/// shares never scale with the population. A surviving heater whose new
/// shares contribute nothing zeroes its column rather than leaving stale draw.
fn reconcile_live_water_heater_appliance_draws(
    surviving_heaters: &[WaterHeaterScheduleInfo],
    wet_appliance_specs: &[EquipmentSpec],
    wh_count: usize,
    csv_col_map: &HashMap<String, usize>,
    schedule: &mut ScheduleTimeSeries,
    upsample_factor: u32,
    pre_period_columns: Option<&[ScheduleColumn]>,
) -> Result<(), HaresError> {
    if surviving_heaters.is_empty() {
        return Ok(());
    }
    let washers = WetApplianceDraw::all(wet_appliance_specs, "Clothes Washer");
    let dishwashers = WetApplianceDraw::all(wet_appliance_specs, "Dishwasher");
    let washer_col = if washers.iter().any(|draw| draw.daily_l > 0.0) {
        Some(
            csv_col_map
                .get("hot_water_clothes_washer")
                .copied()
                .ok_or_else(|| {
                    missing_schedule_column_error("Clothes Washer", "hot_water_clothes_washer")
                })?,
        )
    } else {
        None
    };
    let dishwasher_col = if dishwashers.iter().any(|draw| draw.daily_l > 0.0) {
        Some(
            csv_col_map
                .get("hot_water_dishwasher")
                .copied()
                .ok_or_else(|| {
                    missing_schedule_column_error("Dishwasher", "hot_water_dishwasher")
                })?,
        )
    } else {
        None
    };
    for heater in surviving_heaters {
        if !WATER_HEATER_EQUIPMENT.contains(&heater.class.as_str()) {
            continue;
        }
        let washer_daily_l = total_daily_l_for_for_heater(&washers, heater, wh_count);
        let dishwasher_daily_l = total_daily_l_for_for_heater(&dishwashers, heater, wh_count);
        let Some(col_idx) = heater.appliance_draw_column_index else {
            if washer_daily_l.is_some() || dishwasher_daily_l.is_some() {
                return Err(HaresError::Equipment(format!(
                    "water heater '{}' has no appliance_draw_flow_rate_source column to \
                     reconcile at the prospective wet-appliance roster; the live change cannot \
                     install a new source on an already-initialized heater",
                    heater.instance_name,
                )));
            }
            continue;
        };
        let rho_kg_per_l = water_density_kg_m3(heater.hot_supply_temp_c) / 1000.0;
        let washer_draw = if let (Some(col_idx), Some(daily_l)) = (washer_col, washer_daily_l) {
            let source = schedule.columns[col_idx].clone();
            let mean = column_mean(pre_period_columns, col_idx, &source, upsample_factor);
            Some((source, draw_profile_scale(mean, daily_l, rho_kg_per_l)))
        } else {
            None
        };
        let dishwasher_draw =
            if let (Some(col_idx), Some(daily_l)) = (dishwasher_col, dishwasher_daily_l) {
                let source = schedule.columns[col_idx].clone();
                let mean = column_mean(pre_period_columns, col_idx, &source, upsample_factor);
                Some((source, draw_profile_scale(mean, daily_l, rho_kg_per_l)))
            } else {
                None
            };
        let values = match combine_appliance_draws(washer_draw, dishwasher_draw) {
            Some(series) => series.materialize(),
            None => vec![0.0; schedule.len()],
        };
        let schedule_len = schedule.columns.len();
        let column = schedule.column_mut(col_idx).ok_or_else(|| {
            HaresError::Equipment(format!(
                "water heater '{}': appliance_draw_flow_rate_source points at column {col_idx}, \
                 but the schedule has only {schedule_len} columns",
                heater.instance_name,
            ))
        })?;
        if column.len() != values.len() {
            return Err(HaresError::Equipment(format!(
                "water heater '{}': appliance draw column {col_idx} has {} rows, expected {}",
                heater.instance_name,
                column.len(),
                values.len()
            )));
        }
        column.copy_from_slice(&values);
    }
    Ok(())
}

/// Resolve one spec's heating and cooling setpoint sources from the schedule
/// columns, the spec's HPXML profile, or the OS-HPXML default.
fn inject_setpoints_for_spec(
    spec: &mut EquipmentSpec,
    heating_col: Option<usize>,
    cooling_col: Option<usize>,
    warnings: &mut Vec<Warning>,
) -> Result<(), HaresError> {
    if consumes_heating_setpoint_column(&spec.name)
        && !matches!(
            spec.heating_setpoint_source,
            Some(SetpointSource::OverrideConstant { .. })
        )
    {
        match heating_col {
            // Schedule CSV provides a per-timestep heating column.
            Some(col_idx) => {
                set_typed_setpoint_source(spec, "heating", col_idx)?;
                let source = SetpointSource::ScheduleColumn {
                    column: "heating_setpoint".to_string(),
                };
                tracing::debug!(
                    equipment = %spec.name,
                    side = "heating",
                    source = %source.label(),
                    "setpoint source chosen",
                );
                spec.heating_setpoint_source = Some(source);
            }
            // The non-column tiers stay with the standard heating classes:
            // `Ideal HVAC` takes only the explicit schedule column here, so a
            // one-sided `Ideal HVAC` fixture emits no default-profile warning.
            None if HEATING_EQUIPMENT.contains(&spec.name.as_str()) => {
                match hpxml_setpoint_profile(spec, "heating") {
                    Some((weekday_c, weekend_c)) => {
                        validate_setpoint_profile("heating", &weekday_c)?;
                        validate_setpoint_profile("heating", &weekend_c)?;
                        let source = SetpointSource::Hpxml {
                            weekday_c,
                            weekend_c,
                        };
                        tracing::debug!(
                            equipment = %spec.name,
                            side = "heating",
                            source = %source.label(),
                            "setpoint source chosen",
                        );
                        spec.heating_setpoint_source = Some(source);
                    }
                    None => {
                        inject_default_setpoint(
                            spec,
                            "heating",
                            OS_HPXML_DEFAULT_HEATING_SETPOINT_F,
                            HEATING_DISABLED_SETPOINT_C,
                            warnings,
                        )?;
                        let source = SetpointSource::DefaultProfile {
                            profile: SetpointSource::MANUAL_THERMOSTAT.to_string(),
                        };
                        tracing::debug!(
                            equipment = %spec.name,
                            side = "heating",
                            source = %source.label(),
                            "setpoint source chosen",
                        );
                        spec.heating_setpoint_source = Some(source);
                    }
                }
            }
            None => {}
        }
    }
    if consumes_cooling_setpoint_column(&spec.name)
        && !matches!(
            spec.cooling_setpoint_source,
            Some(SetpointSource::OverrideConstant { .. })
        )
    {
        match cooling_col {
            // Schedule CSV provides a per-timestep cooling column.
            Some(col_idx) => {
                set_typed_setpoint_source(spec, "cooling", col_idx)?;
                let source = SetpointSource::ScheduleColumn {
                    column: "cooling_setpoint".to_string(),
                };
                tracing::debug!(
                    equipment = %spec.name,
                    side = "cooling",
                    source = %source.label(),
                    "setpoint source chosen",
                );
                spec.cooling_setpoint_source = Some(source);
            }
            // The non-column tiers stay with the standard cooling classes.
            None if COOLING_EQUIPMENT.contains(&spec.name.as_str()) => {
                match hpxml_setpoint_profile(spec, "cooling") {
                    Some((weekday_c, weekend_c)) => {
                        validate_setpoint_profile("cooling", &weekday_c)?;
                        validate_setpoint_profile("cooling", &weekend_c)?;
                        let source = SetpointSource::Hpxml {
                            weekday_c,
                            weekend_c,
                        };
                        tracing::debug!(
                            equipment = %spec.name,
                            side = "cooling",
                            source = %source.label(),
                            "setpoint source chosen",
                        );
                        spec.cooling_setpoint_source = Some(source);
                    }
                    None => {
                        inject_default_setpoint(
                            spec,
                            "cooling",
                            OS_HPXML_DEFAULT_COOLING_SETPOINT_F,
                            COOLING_DISABLED_SETPOINT_C,
                            warnings,
                        )?;
                        let source = SetpointSource::DefaultProfile {
                            profile: SetpointSource::MANUAL_THERMOSTAT.to_string(),
                        };
                        tracing::debug!(
                            equipment = %spec.name,
                            side = "cooling",
                            source = %source.label(),
                            "setpoint source chosen",
                        );
                        spec.cooling_setpoint_source = Some(source);
                    }
                }
            }
            None => {}
        }
    }
    Ok(())
}

/// The HPXML setpoints the spec's typed config carries for one side: the
/// DailyProfile's 24 weekday and weekend hourly values in Celsius, the
/// values the engine reads when no schedule column overrides them.
fn hpxml_setpoint_profile(spec: &EquipmentSpec, prefix: &str) -> Option<(Vec<f64>, Vec<f64>)> {
    let key = format!("{prefix}_setpoint_source");
    let typed = spec.typed_config.as_ref()?;
    let ConfigPayload::Typed { data, .. } = &typed.payload else {
        return None;
    };
    let value = find_setpoint_source(data, &key)?;
    let ScheduleSourceConfig::DailyProfile {
        weekday, weekend, ..
    } = serde_json::from_value(value.clone()).ok()?
    else {
        return None;
    };
    Some((weekday.to_vec(), weekend.to_vec()))
}

/// Set the config's `{prefix}_setpoint_source` to the schedule column.
///
/// Every spec the resolution reaches must be able to carry the source the
/// column resolves to: a spec whose config cannot hold it (no typed
/// config, a raw payload, a non-object payload, no `setpoint` block, a
/// source that does not serialize) would run the column in silence while
/// nothing recorded it as the active tier, so each case is an error naming
/// the equipment and the case.
fn set_typed_setpoint_source(
    spec: &mut EquipmentSpec,
    prefix: &str,
    col_idx: usize,
) -> Result<(), HaresError> {
    let cannot_apply = |detail: String| {
        HaresError::Equipment(format!(
            "equipment '{}': the schedule's '{prefix}_setpoint' column cannot apply: {detail}",
            spec.name,
            prefix = prefix,
        ))
    };
    let Some(typed) = spec.typed_config.as_mut() else {
        return Err(cannot_apply(format!(
            "the spec carries no typed config to hold the '{prefix}_setpoint_source' \
             the column resolves to",
            prefix = prefix,
        )));
    };
    let ConfigPayload::Typed { data, .. } = &mut typed.payload else {
        return Err(cannot_apply(format!(
            "the spec's config payload is not a typed config and cannot hold the \
             '{prefix}_setpoint_source' the column resolves to",
            prefix = prefix,
        )));
    };
    let Some(obj) = data.as_object_mut() else {
        return Err(cannot_apply(format!(
            "the spec's typed payload is not a JSON object and cannot hold the \
             '{prefix}_setpoint_source' the column resolves to",
            prefix = prefix,
        )));
    };

    let source = ScheduleSourceConfig::ColumnRef {
        col_idx,
        boundary: BoundaryPolicy::Clamp,
    };
    let json = serde_json::to_value(source)
        .map_err(|err| cannot_apply(format!("the column source does not serialize: {err}")))?;
    let key = format!("{prefix}_setpoint_source");
    let Some(sp_obj) = obj.get_mut("setpoint").and_then(Value::as_object_mut) else {
        return Err(cannot_apply(format!(
            "the spec's typed config has no 'setpoint' block to hold the '{key}'",
        )));
    };
    // A resolver-seeded daily profile carries the side's hour-0 constant
    // beside it, and the consuming init discounts that constant as a named
    // deadband axis only while the source is still a DailyProfile. Replacing
    // the profile with the column clears the companion so it cannot read as a
    // user constant.
    let replaces_daily_profile = sp_obj
        .get(&key)
        .and_then(|existing| serde_json::from_value::<ScheduleSourceConfig>(existing.clone()).ok())
        .is_some_and(|existing| matches!(existing, ScheduleSourceConfig::DailyProfile { .. }));
    if replaces_daily_profile {
        sp_obj.remove(&format!("{prefix}_setpoint_c"));
    }
    sp_obj.insert(key, json);
    Ok(())
}

fn set_typed_schedule_source(spec: &mut EquipmentSpec, field: &str, col_idx: usize) {
    let Some(typed) = spec.typed_config.as_mut() else {
        return;
    };
    let ConfigPayload::Typed { data, .. } = &mut typed.payload else {
        return;
    };
    let Some(obj) = data.as_object_mut() else {
        return;
    };

    let source = ScheduleSourceConfig::ColumnRef {
        col_idx,
        boundary: BoundaryPolicy::Clamp,
    };
    if let Ok(json) = serde_json::to_value(source) {
        obj.insert(field.to_string(), json);
    }
}

/// Water heater equipment names that consume draw and mains schedule sources.
const WATER_HEATER_EQUIPMENT: &[&str] = &[
    "Electric Resistance Water Heater",
    "Gas Water Heater",
    "Heat Pump Water Heater",
    "Tankless Water Heater",
    "Gas Tankless Water Heater",
    "Indirect Tank",
];

/// Whether `class` is one of the water-heating equipment classes whose
/// schedule draw and mains-temperature sources the water-heater resolver
/// injects.
#[must_use]
pub fn is_water_heater_equipment(class: &str) -> bool {
    WATER_HEATER_EQUIPMENT.contains(&class)
}

/// The roster-side water-heater schedule context shared by the assembly-time
/// injection (every spec in the slice) and the live candidate injection (one
/// candidate against the live roster's population).
struct WaterHeaterScheduleRoster {
    washers: Vec<WetApplianceDraw>,
    dishwashers: Vec<WetApplianceDraw>,
    wh_count: usize,
    index_offset: usize,
}

impl WaterHeaterScheduleRoster {
    fn from_specs(
        specs: &[EquipmentSpec],
        index_offset: usize,
        water_heater_count: Option<usize>,
    ) -> Self {
        Self {
            washers: WetApplianceDraw::all(specs, "Clothes Washer"),
            dishwashers: WetApplianceDraw::all(specs, "Dishwasher"),
            wh_count: water_heater_count.unwrap_or_else(|| {
                specs
                    .iter()
                    .filter(|s| WATER_HEATER_EQUIPMENT.contains(&s.name.as_str()))
                    .count()
            }),
            index_offset,
        }
    }
}

fn inject_water_heater_schedule_columns(
    specs: &mut [EquipmentSpec],
    roster: &WaterHeaterScheduleRoster,
    csv_col_map: &HashMap<String, usize>,
    schedule: &mut ScheduleTimeSeries,
    upsample_factor: u32,
    pre_period_columns: Option<&[ScheduleColumn]>,
) -> Result<(), HaresError> {
    let draw_col = first_present_column(csv_col_map, &["hot_water_fixtures"]);
    let mains_col = first_present_column(csv_col_map, &["hot_water_mains_temperature"]);
    let appliance_col = first_present_column(
        csv_col_map,
        &["hot_water_clothes_washer", "hot_water_dishwasher"],
    );

    // The wet appliances' daily hot-water volumes and their columns. An
    // appliance with a positive daily volume needs its column: the volume is
    // drawn through the column's shape, so a file without it has no way to
    // express the draw.
    let washers = &roster.washers;
    let dishwashers = &roster.dishwashers;
    let washer_col = if washers.iter().any(|draw| draw.daily_l > 0.0) {
        Some(
            csv_col_map
                .get("hot_water_clothes_washer")
                .copied()
                .ok_or_else(|| {
                    missing_schedule_column_error("Clothes Washer", "hot_water_clothes_washer")
                })?,
        )
    } else {
        None
    };
    let dishwasher_col = if dishwashers.iter().any(|draw| draw.daily_l > 0.0) {
        Some(
            csv_col_map
                .get("hot_water_dishwasher")
                .copied()
                .ok_or_else(|| {
                    missing_schedule_column_error("Dishwasher", "hot_water_dishwasher")
                })?,
        )
    } else {
        None
    };

    if draw_col.is_none() && mains_col.is_none() && appliance_col.is_none() {
        return Ok(());
    }

    let wh_count = roster.wh_count;

    for (offset, spec) in specs.iter_mut().enumerate() {
        let i = roster.index_offset + offset;
        if !WATER_HEATER_EQUIPMENT.contains(&spec.name.as_str()) {
            continue;
        }
        // The system's share of the home's hot-water load
        // (hotwater_appliances.rb:383): its fixture draw scales by
        // FractionDHWLoadServed, and a system serving none of the load
        // draws nothing.
        let fixture_share = spec
            .parameters
            .get("fraction_dhw_load_served")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(1.0);
        let draws_dhw = fixture_share > 0.0;
        // One density convention for every L to kg conversion on the draw
        // paths: the drawn water's temperature, the water heater's hot
        // supply temperature.
        let rho_kg_per_l = water_density_kg_m3(water_heater_hot_supply_temp_c(spec)) / 1000.0;
        if let (Some(col_idx), true) = (draw_col, draws_dhw) {
            let raw_values = schedule.columns[col_idx].clone();
            let avg_daily_l = water_heater_avg_daily_draw_l(spec)? * fixture_share;
            // The normalization's mean comes from the pre-period column
            // (the peak OpenStudio-HPXML computes), the shape from the
            // zeroed one: the period removes volume.
            let mean = column_mean(pre_period_columns, col_idx, &raw_values, upsample_factor);
            let kg_s_column = normalized_draw_column(
                &raw_values,
                draw_profile_scale(mean, avg_daily_l, rho_kg_per_l),
            );

            let col_name = format!(
                "hot_water_draw_kg_s_{}_{}",
                normalize_schedule_col_name(&spec.name),
                i
            );
            let derived_col_idx = schedule
                .append_derived_column_lazy(&col_name, kg_s_column, ColumnAggregation::Mean)
                .map_err(|err| {
                    let msg = format!(
                        "failed to append normalized draw column for {}: {err}",
                        spec.name
                    );
                    tracing::error!(equipment = %spec.name, error = %err, "{msg}");
                    HaresError::Io(msg)
                })?;
            set_typed_schedule_source(spec, "draw_flow_rate_source", derived_col_idx);
        }
        // The wet appliances' untempered draw beside the tempered fixture
        // draw: each appliance's column normalized to this system's share
        // of the appliance's daily volume (hotwater_appliances.rb:474-487),
        // in mass at the drawn water's density (the water heater's hot
        // supply temperature), the same conversion the fixture draw runs.
        let fraction_dhw_load_served = spec
            .parameters
            .get("fraction_dhw_load_served")
            .and_then(Value::as_f64)
            .unwrap_or(1.0);
        let washer_daily_l = total_daily_l_for(
            washers,
            fraction_dhw_load_served,
            spec.system_id.as_deref(),
            wh_count,
        );
        let dishwasher_daily_l = total_daily_l_for(
            dishwashers,
            fraction_dhw_load_served,
            spec.system_id.as_deref(),
            wh_count,
        );
        if washer_daily_l.is_some() || dishwasher_daily_l.is_some() {
            let washer_draw = if let (Some(col_idx), Some(daily_l)) = (washer_col, washer_daily_l) {
                let source = schedule.columns[col_idx].clone();
                let mean = column_mean(pre_period_columns, col_idx, &source, upsample_factor);
                Some((source, draw_profile_scale(mean, daily_l, rho_kg_per_l)))
            } else {
                None
            };
            let dishwasher_draw =
                if let (Some(col_idx), Some(daily_l)) = (dishwasher_col, dishwasher_daily_l) {
                    let source = schedule.columns[col_idx].clone();
                    let mean = column_mean(pre_period_columns, col_idx, &source, upsample_factor);
                    Some((source, draw_profile_scale(mean, daily_l, rho_kg_per_l)))
                } else {
                    None
                };
            if let Some(series) = combine_appliance_draws(washer_draw, dishwasher_draw) {
                let col_name = format!(
                    "appliance_hot_water_draw_kg_s_{}_{}",
                    normalize_schedule_col_name(&spec.name),
                    i
                );
                let appliance_col_idx = schedule
                    .append_derived_column_lazy(&col_name, series, ColumnAggregation::Mean)
                    .map_err(|err| {
                        let msg = format!(
                            "failed to append the appliance draw column for {}: {err}",
                            spec.name
                        );
                        tracing::error!(equipment = %spec.name, error = %err, "{msg}");
                        HaresError::Io(msg)
                    })?;
                set_typed_schedule_source(
                    spec,
                    "appliance_draw_flow_rate_source",
                    appliance_col_idx,
                );
            }
        }
        if let Some(col_idx) = mains_col {
            set_typed_schedule_source(spec, "mains_temp_c_source", col_idx);
        }
    }
    Ok(())
}

/// A wet appliance's daily volume with the attachment inputs its
/// apportionment across the water heating systems reads
/// (`resolve_loads::insert_wet_appliance_apportionment` stored them on the
/// spec).
struct WetApplianceDraw {
    daily_l: f64,
    is_shared: bool,
    attached_water_heating_system_id: Option<String>,
    attached_hot_water_distribution: bool,
}

impl WetApplianceDraw {
    /// Every spec of wet-appliance class `name` in the roster, preserving
    /// roster order.
    fn all(specs: &[EquipmentSpec], name: &str) -> Vec<Self> {
        specs
            .iter()
            .filter(|spec| spec.name == name)
            .map(Self::from_spec)
            .collect()
    }

    fn from_spec(spec: &EquipmentSpec) -> Self {
        let param = |key: &str| {
            spec.parameters
                .get(key)
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        };
        Self {
            daily_l: spec
                .parameters
                .get("daily_hot_water_m3")
                .and_then(serde_json::Value::as_f64)
                .map(hares_physics::units::volume_m3_to_l)
                .unwrap_or(0.0),
            is_shared: param("is_shared_appliance"),
            attached_water_heating_system_id: spec
                .parameters
                .get("attached_water_heating_system_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            attached_hot_water_distribution: param("attached_hot_water_distribution"),
        }
    }

    /// This water heating system's share of the appliance's daily volume
    /// (OpenStudio-HPXML hotwater_appliances.rb:474-487): a shared appliance
    /// with its own hot-water distribution splits evenly across the
    /// building's water heating systems; a shared appliance without one
    /// rides its attached system alone (`None` for the others); an in-unit
    /// appliance follows the system's FractionDHWLoadServed. `None`: this
    /// system draws none of the appliance's volume.
    fn share_for(
        &self,
        fraction_dhw_load_served: f64,
        system_id: Option<&str>,
        wh_count: usize,
    ) -> Option<f64> {
        if self.daily_l <= 0.0 {
            return None;
        }
        if self.is_shared {
            if self.attached_hot_water_distribution {
                return Some(1.0 / wh_count as f64);
            }
            let attached = self.attached_water_heating_system_id.as_deref();
            if attached.zip(system_id).is_some_and(|(a, b)| a == b) {
                return Some(1.0);
            }
            return None;
        }
        (fraction_dhw_load_served > 0.0).then_some(fraction_dhw_load_served)
    }
}

/// This water heating system's total daily wet-appliance volume [L/day]
/// across every draw of one class. A single contributor returns
/// `draw.daily_l * share` directly, preserving the exact value the
/// single-appliance path produced.
fn total_daily_l_for(
    draws: &[WetApplianceDraw],
    fraction_dhw_load_served: f64,
    system_id: Option<&str>,
    wh_count: usize,
) -> Option<f64> {
    let mut total: Option<f64> = None;
    for draw in draws {
        let Some(share) = draw.share_for(fraction_dhw_load_served, system_id, wh_count) else {
            continue;
        };
        let contribution = draw.daily_l * share;
        total = Some(match total {
            Some(existing) => existing + contribution,
            None => contribution,
        });
    }
    total
}

/// The same aggregation over a heater's equipment-owned schedule metadata.
fn total_daily_l_for_for_heater(
    draws: &[WetApplianceDraw],
    heater: &WaterHeaterScheduleInfo,
    wh_count: usize,
) -> Option<f64> {
    total_daily_l_for(
        draws,
        heater.fraction_dhw_load_served,
        heater.system_id.as_deref(),
        wh_count,
    )
}

/// The construction error for a schedule file without a column an appliance's
/// draw or cycles need: names the equipment and the column.
fn missing_schedule_column_error(equipment: &str, column: &str) -> HaresError {
    let msg = format!(
        "equipment '{equipment}' has a daily hot-water volume but the schedule \
         file has no '{column}' column: the volume is drawn through the \
         column's shape, and the constant-window fallback that used to paper \
         over a missing column is gone"
    );
    tracing::error!(equipment, column, "{msg}");
    HaresError::Equipment(msg)
}

/// The water heater's untempered hot supply temperature [°C], the temperature
/// the drawn water leaves at: the config's hot draw temperature when set,
/// else its setpoint, else OS-HPXML's water heater default setpoint of
/// 125 F.
fn water_heater_hot_supply_temp_c(spec: &EquipmentSpec) -> f64 {
    use hares_equipment::{
        ElectricResistanceWaterHeaterConfig, HeatPumpWaterHeaterConfig, TanklessWaterHeaterConfig,
    };

    let typed = spec.typed_config.as_ref();
    let supply = |hot_draw: Option<Option<f64>>, setpoint: Option<Option<f64>>| {
        hot_draw
            .flatten()
            .or_else(|| setpoint.flatten())
            .unwrap_or(DEFAULT_SUPPLY_TEMP_C)
    };
    match spec.name.as_str() {
        "Electric Resistance Water Heater" => typed
            .and_then(|t| t.typed::<ElectricResistanceWaterHeaterConfig>().ok())
            .map(|c| supply(Some(c.hot_draw_temp_c), Some(c.setpoint_c)))
            .unwrap_or(DEFAULT_SUPPLY_TEMP_C),
        "Gas Water Heater" => typed
            .and_then(|t| t.typed::<GasWaterHeaterConfig>().ok())
            .map(|c| supply(Some(c.hot_draw_temp_c), Some(c.setpoint_c)))
            .unwrap_or(DEFAULT_SUPPLY_TEMP_C),
        "Indirect Tank" => typed
            .and_then(|t| t.typed::<IndirectTankConfig>().ok())
            .map(|c| supply(Some(c.hot_draw_temp_c), Some(c.setpoint_c)))
            .unwrap_or(DEFAULT_SUPPLY_TEMP_C),
        "Tankless Water Heater" | "Gas Tankless Water Heater" => typed
            .and_then(|t| t.typed::<TanklessWaterHeaterConfig>().ok())
            .map(|c| supply(None, Some(c.setpoint_c)))
            .unwrap_or(DEFAULT_SUPPLY_TEMP_C),
        "Heat Pump Water Heater" => typed
            .and_then(|t| t.typed::<HeatPumpWaterHeaterConfig>().ok())
            .map(|c| supply(None, Some(c.tempering_valve_setpoint_c.or(c.setpoint_c))))
            .unwrap_or(DEFAULT_SUPPLY_TEMP_C),
        _ => DEFAULT_SUPPLY_TEMP_C,
    }
}

/// OS-HPXML's water heater default setpoint: 125 F in °C (the same default
/// the water heater's `DEFAULT_SETPOINT_C` carries).
const DEFAULT_SUPPLY_TEMP_C: f64 = 51.666_666_7;

fn tankless_avg_daily_draw_l(spec: &EquipmentSpec) -> Result<f64, HaresError> {
    let typed = spec.typed_config.as_ref().ok_or_else(|| {
        let msg = format!(
            "tankless water heater '{}' requires typed config",
            spec.name
        );
        tracing::error!(equipment = %spec.name, "{msg}");
        HaresError::Equipment(msg)
    })?;
    let tankless = typed.typed::<TanklessWaterHeaterConfig>().map_err(|err| {
        let msg = format!(
            "tankless water heater '{}' typed config failed to decode: {err}",
            spec.name
        );
        tracing::error!(equipment = %spec.name, error = %err, "{msg}");
        HaresError::Equipment(msg)
    })?;
    tankless.avg_water_draw_l_per_day.ok_or_else(|| {
        let msg = format!(
            "tankless water heater '{}' requires typed avg_water_draw_l_per_day to normalize draw schedule fractions",
            spec.name
        );
        tracing::error!(equipment = %spec.name, "{msg}");
        HaresError::Equipment(msg)
    })
}

fn water_heater_avg_daily_draw_l(spec: &EquipmentSpec) -> Result<f64, HaresError> {
    match spec.name.as_str() {
        "Tankless Water Heater" | "Gas Tankless Water Heater" => tankless_avg_daily_draw_l(spec),
        "Electric Resistance Water Heater" => {
            let typed = spec.typed_config.as_ref().ok_or_else(|| {
                let msg = format!(
                    "electric resistance water heater '{}' requires typed config",
                    spec.name
                );
                tracing::error!(equipment = %spec.name, "{msg}");
                HaresError::Equipment(msg)
            })?;
            let cfg = typed
                .typed::<ElectricResistanceWaterHeaterConfig>()
                .map_err(|err| {
                    let msg = format!(
                        "electric resistance water heater '{}' typed config failed to decode: {err}",
                        spec.name
                    );
                    tracing::error!(equipment = %spec.name, error = %err, "{msg}");
                    HaresError::Equipment(msg)
                })?;
            cfg.avg_water_draw_l_per_day.ok_or_else(|| {
                let msg = format!(
                    "electric resistance water heater '{}' requires typed avg_water_draw_l_per_day",
                    spec.name
                );
                tracing::error!(equipment = %spec.name, "{msg}");
                HaresError::Equipment(msg)
            })
        }
        "Gas Water Heater" => {
            let typed = spec.typed_config.as_ref().ok_or_else(|| {
                let msg = format!("gas water heater '{}' requires typed config", spec.name);
                tracing::error!(equipment = %spec.name, "{msg}");
                HaresError::Equipment(msg)
            })?;
            let cfg = typed.typed::<GasWaterHeaterConfig>().map_err(|err| {
                let msg = format!(
                    "gas water heater '{}' typed config failed to decode: {err}",
                    spec.name
                );
                tracing::error!(equipment = %spec.name, error = %err, "{msg}");
                HaresError::Equipment(msg)
            })?;
            cfg.avg_water_draw_l_per_day.ok_or_else(|| {
                let msg = format!(
                    "gas water heater '{}' requires typed avg_water_draw_l_per_day",
                    spec.name
                );
                tracing::error!(equipment = %spec.name, "{msg}");
                HaresError::Equipment(msg)
            })
        }
        "Heat Pump Water Heater" => {
            let typed = spec.typed_config.as_ref().ok_or_else(|| {
                let msg = format!(
                    "heat pump water heater '{}' requires typed config",
                    spec.name
                );
                tracing::error!(equipment = %spec.name, "{msg}");
                HaresError::Equipment(msg)
            })?;
            let cfg = typed.typed::<HeatPumpWaterHeaterConfig>().map_err(|err| {
                let msg = format!(
                    "heat pump water heater '{}' typed config failed to decode: {err}",
                    spec.name
                );
                tracing::error!(equipment = %spec.name, error = %err, "{msg}");
                HaresError::Equipment(msg)
            })?;
            cfg.avg_water_draw_l_per_day.ok_or_else(|| {
                let msg = format!(
                    "heat pump water heater '{}' requires typed avg_water_draw_l_per_day",
                    spec.name
                );
                tracing::error!(equipment = %spec.name, "{msg}");
                HaresError::Equipment(msg)
            })
        }
        "Indirect Tank" => {
            let typed = spec.typed_config.as_ref().ok_or_else(|| {
                let msg = format!("indirect tank '{}' requires typed config", spec.name);
                tracing::error!(equipment = %spec.name, "{msg}");
                HaresError::Equipment(msg)
            })?;
            let cfg = typed.typed::<IndirectTankConfig>().map_err(|err| {
                let msg = format!(
                    "indirect tank '{}' typed config failed to decode: {err}",
                    spec.name
                );
                tracing::error!(equipment = %spec.name, error = %err, "{msg}");
                HaresError::Equipment(msg)
            })?;
            cfg.avg_water_draw_l_per_day.ok_or_else(|| {
                let msg = format!(
                    "indirect tank '{}' requires typed avg_water_draw_l_per_day",
                    spec.name
                );
                tracing::error!(equipment = %spec.name, "{msg}");
                HaresError::Equipment(msg)
            })
        }
        other => Err({
            let msg = format!("unsupported water heater type for draw normalization: {other}");
            tracing::error!(equipment = %other, "{msg}");
            HaresError::Equipment(msg)
        }),
    }
}

fn first_present_column(csv_col_map: &HashMap<String, usize>, names: &[&str]) -> Option<usize> {
    names
        .iter()
        .find_map(|name| csv_col_map.get(*name).copied())
}

/// The mean a normalization scales against: the pre-period column's mean
/// when the snapshot covers the column (the peak OpenStudio-HPXML
/// computes), else the live column's own mean (no period ran, or the
/// column was never zeroed and the two agree).
fn column_mean(
    pre_period_columns: Option<&[ScheduleColumn]>,
    col_idx: usize,
    live_column: &ScheduleColumn,
    upsample_factor: u32,
) -> f64 {
    debug_assert!(upsample_factor >= 1, "the rows' expansion is at least 1");
    let column: &ScheduleColumn = pre_period_columns
        .and_then(|pre| pre.get(col_idx))
        .unwrap_or(live_column);
    if column.is_empty() {
        return 0.0;
    }
    // The rows' expansion: a held row stands for that many sim steps, so
    // the mean runs over the per-step sequence -- each row's value repeated
    // in order, the sum and count the materialised rows produced.
    let factor = upsample_factor as usize;
    column
        .iter()
        .flat_map(|v| std::iter::repeat_n(v, factor))
        .sum::<f64>()
        / (column.len() * factor) as f64
}

/// A normalized draw column: the raw fraction column scaled to mass flow
/// (`(source[row] * scale) / 60.0`), or an all-zero `Constant` when the
/// profile normalizes to zeros (a non-positive volume or mean).
fn normalized_draw_column(source: &ScheduleColumn, scale: Option<f64>) -> ScheduleColumn {
    match scale {
        Some(scale) => ScheduleColumn::scaled_div(source, scale, 60.0),
        None => ScheduleColumn::constant(0.0, source.len()),
    }
}

/// Combine the washer's and dishwasher's normalized draws into one column.
///
/// The exact evaluation matches summing the two materialized series: a
/// profile that normalized to zeros contributes an exact `+0.0` (so a `-0.0`
/// row in the other appliance stays `+0.0`), and a single present appliance
/// is its own scaled column.
fn combine_appliance_draws(
    washer: Option<(ScheduleColumn, Option<f64>)>,
    dishwasher: Option<(ScheduleColumn, Option<f64>)>,
) -> Option<ScheduleColumn> {
    match (washer, dishwasher) {
        (Some((left, left_scale)), Some((right, right_scale))) => {
            let len = left.len();
            let zero = || ScheduleColumn::constant(0.0, len);
            Some(match (left_scale, right_scale) {
                (Some(left_scale), Some(right_scale)) => {
                    ScheduleColumn::scaled_sum_div(&left, left_scale, &right, right_scale, 60.0)
                }
                (Some(left_scale), None) => {
                    ScheduleColumn::scaled_sum_div(&left, left_scale, &zero(), 0.0, 60.0)
                }
                (None, Some(right_scale)) => {
                    ScheduleColumn::scaled_sum_div(&zero(), 0.0, &right, right_scale, 60.0)
                }
                (None, None) => zero(),
            })
        }
        (Some((source, scale)), None) | (None, Some((source, scale))) => {
            Some(normalized_draw_column(&source, scale))
        }
        (None, None) => None,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the injection threads the schedule, pre-period and climate context beside the tier inputs"
)]
fn inject_power_schedule(
    spec: &mut EquipmentSpec,
    mapping: &ColumnMapping,
    csv_col_map: &HashMap<String, usize>,
    schedule: &mut ScheduleTimeSeries,
    upsample_factor: u32,
    profiles: &DefaultProfiles,
    pre_period_columns: Option<&[ScheduleColumn]>,
    ceiling_fan_months: Option<[f64; 12]>,
) -> Result<(), HaresError> {
    // Skip if equipment already has any electric or gas schedule source key.
    if spec_has_power_or_gas_schedule_source(spec) {
        return Ok(());
    }

    let Some(resolved) = resolve_power_schedule_tier(
        spec,
        mapping,
        csv_col_map,
        schedule,
        upsample_factor,
        profiles,
        pre_period_columns,
        ceiling_fan_months,
    )?
    else {
        return Ok(());
    };

    // The climate cooling-month duty factor scales the fan's annual energy
    // once, before the peak power is derived from it. The explicit rated
    // power remains authoritative (its tier resolution leaves the duty None).
    if let Some(duty_factor) = resolved.ceiling_fan_duty_factor
        && let Some(annual_j) = spec
            .parameters
            .get("annual_electric_j")
            .and_then(Value::as_f64)
    {
        spec.parameters.insert(
            "annual_electric_j".to_string(),
            Value::from(annual_j * duty_factor),
        );
    }

    let has_electric = spec_declares_electric_power_field(spec);
    let has_gas = spec.parameters.contains_key("annual_gas_j");
    let mean_fraction = resolved.mean_fraction;

    // The electric carrier: an electric-only (or power-less) load keeps the
    // existing single-carrier behavior, fail-closed error included. A
    // gas-only load draws no electric power, and a dual-fuel load with no
    // positive electric peak falls back to the same explicit zero: a
    // constant-zero electric source is the one shape `ScheduledLoad::init`
    // reads as "no electric draw", which classifies the load as `Gas`.
    let electric_max_w = match (has_electric, has_gas) {
        (true, false) | (false, false) => {
            Some(resolve_max_w(spec, mean_fraction, &resolved.source)?)
        }
        (false, true) => None,
        (true, true) => determine_electric_max_w(spec, mean_fraction).filter(|max_w| *max_w > 0.0),
    };
    match electric_max_w {
        Some(max_w) => {
            resolved
                .tier
                .inject_carrier(spec, PowerCarrier::Electric, max_w, schedule)?
        }
        None => inject_compact_constant_power(spec, 0.0),
    }

    if has_gas {
        // A declared gas load (a declared zero included) bills through the
        // fuel port: its peak is the annual gas energy over the schedule's
        // mean fraction, an explicit zero when the schedule never runs it.
        let gas_max_w = determine_gas_max_w(spec, mean_fraction).unwrap_or(0.0);
        resolved
            .tier
            .inject_carrier(spec, PowerCarrier::Gas, gas_max_w, schedule)?;
    }

    Ok(())
}

/// Whether the spec already carries any electric or gas schedule source key:
/// the resolver leaves a spec another stage (or an override) already wired
/// alone.
fn spec_has_power_or_gas_schedule_source(spec: &EquipmentSpec) -> bool {
    spec.parameters.keys().any(|k| {
        k.starts_with("power_schedule_")
            || k.starts_with("power_profile_")
            || k == "power_constant_w"
            || k.starts_with("gas_schedule_")
            || k.starts_with("gas_profile_")
            || k == "gas_constant_w"
    })
}

/// Whether the spec declares an electric power field (even at zero):
/// `max_electric_power_w` or `annual_electric_j`.
fn spec_declares_electric_power_field(spec: &EquipmentSpec) -> bool {
    spec.parameters.contains_key("max_electric_power_w")
        || spec.parameters.contains_key("annual_electric_j")
}

/// A power-category scheduled load's carrier, whose schedule source keys the
/// resolver records under that carrier's names.
#[derive(Clone, Copy)]
enum PowerCarrier {
    Electric,
    Gas,
}

impl PowerCarrier {
    /// The carrier's raw-key prefix and derived-column diagnostic label.
    fn key_prefix(self) -> &'static str {
        match self {
            Self::Electric => "power",
            Self::Gas => "gas",
        }
    }

    /// The derived CSV column's name for this carrier and spec.
    fn derived_column_name(self, spec_name: &str) -> String {
        format!(
            "{}_schedule_w_{}",
            self.key_prefix(),
            normalize_schedule_col_name(spec_name)
        )
    }

    /// Record the compact column-source keys for this carrier.
    fn set_column_source(self, spec: &mut EquipmentSpec, col_idx: usize) {
        let prefix = self.key_prefix();
        spec.parameters
            .insert(format!("{prefix}_schedule_source"), Value::from("column"));
        spec.parameters.insert(
            format!("{prefix}_schedule_col"),
            Value::from(col_idx as u64),
        );
    }

    /// Record the compact daily-profile source keys for this carrier.
    fn set_profile_source(
        self,
        spec: &mut EquipmentSpec,
        profile: &DefaultScheduleProfile,
        max_w: f64,
    ) {
        let prefix = self.key_prefix();
        spec.parameters.insert(
            format!("{prefix}_schedule_source"),
            Value::from("daily_profile"),
        );
        // The derived max is W (SI) already.
        spec.parameters
            .insert(format!("{prefix}_profile_max_w"), Value::from(max_w));
        for (suffix, values) in [
            ("profile_weekday", &profile.weekday_fractions[..]),
            ("profile_weekend", &profile.weekend_fractions[..]),
            ("profile_month", &profile.month_multipliers[..]),
        ] {
            spec.parameters.insert(
                format!("{prefix}_{suffix}"),
                Value::Array(values.iter().map(|v| Value::from(*v)).collect()),
            );
        }
    }
}

/// A power-category load's schedule source, resolved once and shared by every
/// carrier the load declares.
enum PowerScheduleTier {
    /// The schedule's own CSV fraction column: the per-step fractions each
    /// derived carrier column is built from.
    Column(ScheduleColumn),
    /// A daily profile, from the spec's HPXML fractions or the defaults store.
    /// Boxed: a profile is far larger than the column variant.
    Profile(Box<DefaultScheduleProfile>),
}

impl PowerScheduleTier {
    /// Inject one carrier from this tier at the given peak power: a derived
    /// per-step column for the CSV tier, a daily profile for the profile tier.
    fn inject_carrier(
        &self,
        spec: &mut EquipmentSpec,
        carrier: PowerCarrier,
        max_w: f64,
        schedule: &mut ScheduleTimeSeries,
    ) -> Result<(), HaresError> {
        match self {
            Self::Column(fraction_series) => {
                let column_name = carrier.derived_column_name(&spec.name);
                let w_column = ScheduleColumn::scaled(fraction_series, max_w);
                let derived_col_idx = schedule
                    .append_derived_column_lazy(&column_name, w_column, ColumnAggregation::Mean)
                    .map_err(|err| {
                        let msg = format!(
                            "failed to append derived {} column for {}: {err}",
                            carrier.key_prefix(),
                            spec.name
                        );
                        tracing::error!(equipment = %spec.name, error = %err, "{msg}");
                        HaresError::Io(msg)
                    })?;
                carrier.set_column_source(spec, derived_col_idx);
            }
            Self::Profile(profile) => carrier.set_profile_source(spec, profile, max_w),
        }
        Ok(())
    }
}

/// A power-category load's resolved schedule source: the tier, its annual mean
/// fraction, and a description for the fail-closed power error.
struct ResolvedPowerSchedule {
    tier: PowerScheduleTier,
    mean_fraction: f64,
    source: String,
    /// For a climate-scaled Ceiling Fan, the unweighted cooling-month duty
    /// factor (`sum(months) / 12.0`) applied once to `annual_electric_j`.
    ceiling_fan_duty_factor: Option<f64>,
}

fn unweighted_duty_factor(months: &[f64; 12]) -> f64 {
    months.iter().sum::<f64>() / 12.0
}

fn twelve_month_multipliers(spec: &EquipmentSpec) -> Option<[f64; 12]> {
    let values = spec
        .parameters
        .get("month_multipliers")
        .and_then(Value::as_array)?;
    if values.len() != 12 {
        return None;
    }
    let mut months = [0.0; 12];
    for (slot, value) in months.iter_mut().zip(values) {
        *slot = value.as_f64()?;
    }
    Some(months)
}

fn validate_ceiling_fan_months(months: &[f64; 12]) -> Result<(), HaresError> {
    if months.iter().all(|m| m.is_finite() && *m >= 0.0) {
        return Ok(());
    }
    Err(HaresError::Equipment(
        "equipment 'Ceiling Fan' month_multipliers must be finite and non-negative".to_string(),
    ))
}

fn missing_ceiling_fan_climate_error() -> HaresError {
    let msg = "equipment 'Ceiling Fan' requires full-year weather monthly averages to derive \
               its cooling-month duty factor, but the weather series does not provide all \
               twelve monthly dry-bulb averages";
    tracing::error!("{msg}");
    HaresError::Equipment(msg.to_string())
}

/// Resolve a power-category load's schedule source through the three-tier
/// chain: the schedule's own CSV fraction column, then the spec's HPXML
/// extension fractions, then the defaults store's profile. `Ok(None)` when the
/// schedule is empty (nothing to wire); `Err` when the schedule runs but no
/// tier supplies a source.
#[expect(
    clippy::too_many_arguments,
    reason = "the tier resolver receives the schedule, pre-period and climate context beside the spec and mapping"
)]
fn resolve_power_schedule_tier(
    spec: &EquipmentSpec,
    mapping: &ColumnMapping,
    csv_col_map: &HashMap<String, usize>,
    schedule: &ScheduleTimeSeries,
    upsample_factor: u32,
    profiles: &DefaultProfiles,
    pre_period_columns: Option<&[ScheduleColumn]>,
    ceiling_fan_months: Option<[f64; 12]>,
) -> Result<Option<ResolvedPowerSchedule>, HaresError> {
    let col_name = normalize_schedule_col_name(mapping.csv_column);
    // The climate duty rule belongs to the Ceiling Fan alone, and an explicit
    // rated power is authoritative over any annual-energy scaling.
    let climate_scaled_fan =
        spec.name == "Ceiling Fan" && !spec.parameters.contains_key("max_electric_power_w");

    if let Some(&col_idx) = csv_col_map.get(col_name.as_str()) {
        // CSV column exists -- use it directly and add a derived W column.
        let fraction_series = schedule.columns[col_idx].clone();
        if fraction_series.is_empty() {
            return Ok(None);
        }

        let ceiling_fan_duty_factor = if climate_scaled_fan {
            let months = ceiling_fan_months.ok_or_else(missing_ceiling_fan_climate_error)?;
            validate_ceiling_fan_months(&months)?;
            Some(unweighted_duty_factor(&months))
        } else {
            None
        };

        // The design level's mean comes from the pre-period column
        // (OpenStudio-HPXML's calc_design_level_from_daily_kwh reads the
        // pre-period schedules), the column's shape from the zeroed one.
        let mean_fraction: f64 = column_mean(
            pre_period_columns,
            col_idx,
            &fraction_series,
            upsample_factor,
        );
        return Ok(Some(ResolvedPowerSchedule {
            tier: PowerScheduleTier::Column(fraction_series),
            mean_fraction,
            source: format!("the schedule column '{col_name}'"),
            ceiling_fan_duty_factor,
        }));
    }

    if schedule.is_empty() {
        return Ok(None);
    }

    if let Some(mut profile) = resolve_hpxml_profile(spec) {
        // Routine 3-tier resolution: ResStock and BEopt schedules
        // intentionally run on HPXML profile fractions, so this is a
        // debug-level provenance note, not a warning.
        tracing::debug!(
            "schedule_resolve: no CSV column '{}' for '{}'; using HPXML profile fractions",
            col_name,
            mapping.equipment_name
        );
        let ceiling_fan_duty_factor = if climate_scaled_fan {
            if let Some(months) = twelve_month_multipliers(spec) {
                validate_ceiling_fan_months(&months)?;
                Some(unweighted_duty_factor(&months))
            } else {
                let months = ceiling_fan_months.ok_or_else(missing_ceiling_fan_climate_error)?;
                validate_ceiling_fan_months(&months)?;
                profile.month_multipliers = months;
                Some(unweighted_duty_factor(&months))
            }
        } else {
            None
        };
        let mean_fraction = annual_mean_fraction(&profile);
        return Ok(Some(ResolvedPowerSchedule {
            tier: PowerScheduleTier::Profile(Box::new(profile)),
            mean_fraction,
            source: "the HPXML schedule fractions on the spec".to_string(),
            ceiling_fan_duty_factor,
        }));
    }

    if let Some(profile) = profiles.find(mapping.equipment_name) {
        // Routine 3-tier resolution: ResStock and BEopt schedules
        // intentionally run on the default profiles, so this is a
        // debug-level provenance note, not a warning.
        tracing::debug!(
            "schedule_resolve: no CSV column '{}' for '{}'; using default profile",
            col_name,
            mapping.equipment_name
        );
        let mut profile = profile.clone();
        // Rated fan power bypasses climate scaling, not an explicit HPXML month shape.
        if spec.name == "Ceiling Fan"
            && !climate_scaled_fan
            && let Some(months) = twelve_month_multipliers(spec)
        {
            validate_ceiling_fan_months(&months)?;
            profile.month_multipliers = months;
        }
        let ceiling_fan_duty_factor = if climate_scaled_fan {
            let months = ceiling_fan_months.ok_or_else(missing_ceiling_fan_climate_error)?;
            validate_ceiling_fan_months(&months)?;
            profile.month_multipliers = months;
            Some(unweighted_duty_factor(&months))
        } else {
            None
        };
        let mean_fraction = annual_mean_fraction(&profile);
        return Ok(Some(ResolvedPowerSchedule {
            tier: PowerScheduleTier::Profile(Box::new(profile)),
            mean_fraction,
            source: format!(
                "the default schedule profile for '{}'",
                mapping.equipment_name
            ),
            ceiling_fan_duty_factor,
        }));
    }

    Err(HaresError::Io(format!(
        "equipment '{}' has no schedule source: no '{}' column in the \
         schedule file, no HPXML schedule fractions on the spec, and {}",
        spec.name,
        col_name,
        profiles.missing_profile(mapping.equipment_name),
    )))
}

/// Inject occupancy schedule data into the schedule timeseries using a three-tier
/// fallback chain that mirrors OCHRE's `import_occupancy_schedule` in
/// `vendors/OCHRE/ochre/utils/schedule.py:428-436`:
///
/// 1. CSV "occupants" column already present in schedule — nothing to generate.
/// 2. HPXML extension-derived `weekday_schedule_fractions` / `weekend_schedule_fractions` /
///    `month_multipliers` on the Occupancy spec — generate 8760-hour timeseries.
/// 3. Default "Occupancy" schedule profile from `Default Schedule Parameters.csv` —
///    generate 8760-hour timeseries.
///
/// The generated column uses the same "occupants" name so the dwelling picks it up
/// via `occupancy_column_idx()` without any special-casing.
///
/// # Occupancy provenance contract
///
/// The ATUS-derived Markov chain does not run in this tree, and no
/// in-tree text may claim it does. The engine consumes the chain's
/// OUTPUT through schedule CSVs (tier 1: a user-supplied file, or a
/// ResStock `in.schedules.csv` download through
/// `python/hares/data/resstock.py`, which supports releases 2024.1,
/// 2024.2 and 2025.1) and falls back to the HPXML simple-schedule
/// fractions (tier 2: whatever weekday/weekend/month fractions the
/// input's extension carries; in the ResStock and OS-HPXML workflows
/// those fractions are the ANSI/RESNET/ICC 301-2022 Addendum C defaults,
/// an attribution the engine does not enforce), then tier 3's
/// `Occupancy` profile from [`DEFAULT_SCHEDULES_CSV`]).
///
/// The upstream sources this contract pins:
///
/// - The vendored OCHRE submodule at NREL/OCHRE commit
///   58f39d8746520786c26c02ce4c08618d3053c422 (publicly resolvable at
///   github.com/NREL/OCHRE): its `ochre/utils/schedule.py`
///   `import_occupancy_schedule` is the three-tier structure mirrored
///   above, and its `ochre/defaults/Default Schedule Parameters.csv` is
///   the tier-3 data file (sha256 and sources on
///   [`DEFAULT_SCHEDULES_CSV`]).
/// - The four OS-HPXML v1.12.0 reference sources, cited by upstream URL and
///   sha256 as documentation only (not vendored in tree; the upstream files
///   live under
///   https://raw.githubusercontent.com/NREL/OpenStudio-HPXML/v1.12.0/HPXMLtoOpenStudio/resources/):
///   `hotwater_appliances.rb` (sha256
///   6e1eff6f0e58cd02818e00b29b88dd99a4900ed86bc3933905bd1ca0caa0cfc5),
///   `hvac.rb` (sha256
///   2365b4181cfd88561f4647ee20e18557c7aaf72251ef925b2535123757f93e5b),
///   `misc_loads.rb` (sha256
///   65da7711923555d973248daafa5cadcc37818682d7354452b0419d428184e777),
///   `model.rb` (sha256
///   3f3e46fe81e924969fd4b9a0246b5ef45c630093f42203f8cfd956151f343bd7).
/// - The OS-HPXML `BuildResidentialScheduleFile` Markov data at the
///   v1.12.0 tag, hash-pinned as DOCUMENTATION ONLY (not vendored; the
///   raw files live under
///   https://raw.githubusercontent.com/NREL/OpenStudio-HPXML/v1.12.0/BuildResidentialScheduleFile/resources/):
///   weekday `mkv_chain_initial_prob.csv` (sha256
///   72b1e43ceba4c816f67c79dbd2234fced507a2201efb0109ee949c93041c2302),
///   weekday `mkv_chain_transition_prob.csv` (sha256
///   36ae5c2f9595cf9c4f70e98b85c4edb7893f9cf194f57a8dfec0474efda873b6),
///   weekend `mkv_chain_initial_prob.csv` (sha256
///   6ef4bf7dd1b84616fdf28d5185054c47f561dcf1e5510115d74f25eb28457bb9),
///   weekend `mkv_chain_transition_prob.csv` (sha256
///   81df0d27b0df102254f4068e41dba9d682a073c3d54870a8cc88c74af3a8dbe4),
///   weekday `state_and_monthly_schedule_shift.csv` (sha256
///   223fe6718b986bb3e32a0aa4493105afab9d41d8787538ff4ab33fcfbbc4389c),
///   weekend `state_and_monthly_schedule_shift.csv` (sha256
///   31af18b38ab9bb97a88ff5358ac9c0522c997a761d3bedc0854fda8959816545).
///
/// Citations: Richardson, Thomson, Infield and Clifford (2010),
/// "Domestic electricity use: a high-resolution energy demand model",
/// Energy and Buildings 42(10), 1878-1887, DOI
/// 10.1016/j.enbuild.2010.05.023 (the two-state active-occupancy Markov
/// method ancestor); Malekpour Koupaei, Cetin and Passe (2022),
/// "Stochastic residential occupancy schedules based on the American
/// Time-Use Survey", Science and Technology for the Built Environment
/// 28(6), 776-790, DOI 10.1080/23744731.2022.2087536 (the three-state
/// ATUS re-estimation); Chen, Adhikari, Wilson, Robertson, Fontanini,
/// Polly and Olawale (2022), "Stochastic simulation of occupant-driven
/// energy use in a bottom-up residential building stock model", Applied
/// Energy 325, 119890, DOI 10.1016/j.apenergy.2022.119890 (the deployed
/// generator's own methodology, per the OS-HPXML v1.12.0 documentation);
/// and the ResStock Technical Reference Guide 2025.1 for the deployed
/// data vintage (ATUS 2013-2017, the seven-activity Markov chain, the
/// preset occupant types clustered from the ATUS data).
fn inject_occupancy_schedule(
    spec: &mut EquipmentSpec,
    schedule: &mut ScheduleTimeSeries,
    profiles: &DefaultProfiles,
) {
    // If an "occupants" column already exists in the schedule — from any source
    // (CSV, previously generated by another spec, or HPXML schedule generation) —
    // the dwelling will read it. Nothing more to do beyond recording the source.
    if schedule.column_index.contains_key("occupants") {
        spec.parameters.insert(
            "occupancy_schedule_source".to_string(),
            Value::from("csv_column"),
        );
        #[cfg(feature = "observe")]
        {
            let col_idx = schedule.column_index["occupants"];
            tracing::info!(
                equipment = %spec.name,
                col_idx,
                "occupancy schedule resolved from existing column 'occupants'"
            );
        }
        return;
    }

    // Tier 2: HPXML extension fractions (weekday/weekend/month) from Occupancy spec.
    if let Some(profile) = resolve_hpxml_profile(spec) {
        let values = generate_occupancy_timeseries(schedule, &profile);
        match schedule.add_column(
            "occupants",
            values,
            crate::schedule::ColumnAggregation::Mean,
        ) {
            Ok(_) => {
                spec.parameters.insert(
                    "occupancy_schedule_source".to_string(),
                    Value::from("hpxml_extension"),
                );
                #[cfg(feature = "observe")]
                tracing::info!(
                    equipment = %spec.name,
                    "occupancy schedule generated from HPXML extension fractions"
                );
            }
            Err(e) => {
                warn!(
                    equipment = %spec.name,
                    error = %e,
                    "failed to add HPXML-generated occupancy column to schedule"
                );
            }
        }
        return;
    }

    // Tier 3: Default "Occupancy" schedule profile.
    if let Some(profile) = profiles.find("Occupancy") {
        let values = generate_occupancy_timeseries(schedule, profile);
        match schedule.add_column(
            "occupants",
            values,
            crate::schedule::ColumnAggregation::Mean,
        ) {
            Ok(_) => {
                spec.parameters.insert(
                    "occupancy_schedule_source".to_string(),
                    Value::from("default_profile"),
                );
                #[cfg(feature = "observe")]
                tracing::info!(
                    equipment = %spec.name,
                    "occupancy schedule generated from default 'Occupancy' profile"
                );
            }
            Err(e) => {
                warn!(
                    equipment = %spec.name,
                    error = %e,
                    "failed to add default-profile occupancy column to schedule"
                );
            }
        }
        return;
    }

    // No source available — the dwelling constructor's invariant check will
    // hard-error because occupancy_column_idx() returns None.
    warn!(
        equipment = %spec.name,
        "no occupancy schedule source available; dwelling construction will error"
    );
}

/// Generate an occupancy fraction timeseries from a schedule profile.
///
/// For each timestep in the schedule, computes:
///   value = hourly_fraction(weekday or weekend) × month_multiplier
///
/// This mirrors OCHRE's `create_simple_schedule` which produces
/// `w_fracs × m_fracs` indexed by (month, hour, weekday) in
/// `vendors/OCHRE/ochre/utils/schedule.py:283-305`.
fn generate_occupancy_timeseries(
    schedule: &ScheduleTimeSeries,
    profile: &DefaultScheduleProfile,
) -> Vec<f64> {
    let n_steps = schedule.len();
    let mut values = Vec::with_capacity(n_steps);
    for ts in schedule.timestamps.iter() {
        let hour = ts.hour() as usize;
        let month = ts.month0() as usize;
        let is_weekend = ts.weekday().num_days_from_monday() >= 5;
        let frac = if is_weekend {
            profile.weekend_fractions[hour]
        } else {
            profile.weekday_fractions[hour]
        };
        values.push(frac * profile.month_multipliers[month]);
    }
    values
}

/// Build a `DefaultScheduleProfile` from HPXML-parsed schedule fractions.
///
/// Returns `None` if no HPXML fractions are present in the equipment parameters.
fn resolve_hpxml_profile(spec: &EquipmentSpec) -> Option<DefaultScheduleProfile> {
    let hpxml_weekday = spec
        .parameters
        .get("weekday_schedule_fractions")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_f64()).collect::<Vec<_>>());

    if let Some(ref wd) = hpxml_weekday
        && !wd.is_empty()
    {
        let we = spec
            .parameters
            .get("weekend_schedule_fractions")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_f64()).collect::<Vec<_>>());

        let month = spec
            .parameters
            .get("month_multipliers")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_f64()).collect::<Vec<_>>());

        let mut profile = DefaultScheduleProfile {
            weekday_fractions: [0.0; 24],
            weekend_fractions: [0.0; 24],
            month_multipliers: [1.0; 12],
        };

        let n = wd.len().min(24);
        profile.weekday_fractions[..n].copy_from_slice(&wd[..n]);

        if let Some(ref we_vals) = we {
            let n = we_vals.len().min(24);
            profile.weekend_fractions[..n].copy_from_slice(&we_vals[..n]);
        } else {
            profile.weekend_fractions = profile.weekday_fractions;
        }

        if let Some(ref m_vals) = month {
            let n = m_vals.len().min(12);
            profile.month_multipliers[..n].copy_from_slice(&m_vals[..n]);
        }

        return Some(profile);
    }

    None
}

/// Derive peak power from annual energy. For gas appliances, the total includes
/// both electric parasitic and gas combustion energy (EA-004 F1 fix).
fn determine_max_w(spec: &EquipmentSpec, mean_fraction: f64) -> Option<f64> {
    if let Some(max_w) = spec
        .parameters
        .get("max_electric_power_w")
        .and_then(|v| v.as_f64())
    {
        return Some(max_w);
    }

    // The raw keys are J (and J for the gas path, the HARES therm's own
    // conversion); the derived mean power is W: the annual energy over the
    // year's seconds, divided once.
    let annual_electric_j = spec
        .parameters
        .get("annual_electric_j")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);

    // Gas appliances (dryers, cooking ranges) have combustion energy in addition
    // to electric parasitic.
    let annual_gas_j = spec
        .parameters
        .get("annual_gas_j")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);

    let annual_j = annual_electric_j + annual_gas_j;
    if annual_j <= 0.0 || mean_fraction <= 0.0 {
        return None;
    }

    Some((annual_j / SECONDS_PER_YEAR) / mean_fraction)
}

/// Derive the electric peak power [W] from the spec's electric fields alone:
/// the declared `max_electric_power_w`, else the annual electric energy over
/// the schedule's mean fraction. `None` when neither is present or the
/// declared annual energy is not positive.
fn determine_electric_max_w(spec: &EquipmentSpec, mean_fraction: f64) -> Option<f64> {
    if let Some(max_w) = spec
        .parameters
        .get("max_electric_power_w")
        .and_then(|v| v.as_f64())
    {
        return Some(max_w);
    }
    let annual_electric_j = spec
        .parameters
        .get("annual_electric_j")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    if annual_electric_j <= 0.0 || mean_fraction <= 0.0 {
        return None;
    }
    Some((annual_electric_j / SECONDS_PER_YEAR) / mean_fraction)
}

/// Derive the gas peak power [W] from the spec's declared `annual_gas_j` over
/// the schedule's mean fraction. `None` when the field is absent or not
/// positive.
fn determine_gas_max_w(spec: &EquipmentSpec, mean_fraction: f64) -> Option<f64> {
    let annual_gas_j = spec
        .parameters
        .get("annual_gas_j")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    if annual_gas_j <= 0.0 || mean_fraction <= 0.0 {
        return None;
    }
    Some((annual_gas_j / SECONDS_PER_YEAR) / mean_fraction)
}

/// Determine an equipment's peak power from its schedule source, or fail
/// when the power is undeterminable.
///
/// Two zeros are determined, not undeterminable: an all-zero fraction
/// series (the schedule never runs the equipment, so the spec's annual
/// energy is never drawn), and a spec that declares its annual energy as
/// zero (there is no energy to scale). An equipment whose schedule does
/// run it and which declares neither a rated power (`max_electric_power_w`)
/// nor annual energy (`annual_electric_j`, `annual_gas_j`) has no
/// determinable power: the returned error names the equipment and the
/// missing field.
fn resolve_max_w(
    spec: &EquipmentSpec,
    mean_fraction: f64,
    source: &str,
) -> Result<f64, HaresError> {
    match determine_max_w(spec, mean_fraction) {
        Some(max_w) => Ok(max_w),
        None if mean_fraction <= 0.0 || spec_declares_a_power_field(spec) => Ok(0.0),
        None => Err(undeterminable_schedule_power_error(spec, source)),
    }
}

/// Whether the spec declares any power field at all (even at zero): a
/// declared zero is a determined power, an absent one is not.
fn spec_declares_a_power_field(spec: &EquipmentSpec) -> bool {
    spec.parameters.contains_key("max_electric_power_w")
        || spec.parameters.contains_key("annual_electric_j")
        || spec.parameters.contains_key("annual_gas_j")
}

/// Build the resolve error for an equipment whose schedule power cannot be
/// determined: the spec carries neither a rated power (`max_electric_power_w`)
/// nor annual energy (`annual_electric_j`, `annual_gas_j`). Names the
/// equipment and the missing field.
fn undeterminable_schedule_power_error(spec: &EquipmentSpec, source: &str) -> HaresError {
    let msg = format!(
        "equipment '{}' has a schedule source ({source}) but no \
         determinable power: the spec carries no 'max_electric_power_w', \
         no 'annual_electric_j' and no 'annual_gas_j'",
        spec.name
    );
    tracing::error!(equipment = %spec.name, "{msg}");
    HaresError::Equipment(msg)
}

fn inject_event_schedule(
    spec: &mut EquipmentSpec,
    mapping: &ColumnMapping,
    csv_col_map: &HashMap<String, usize>,
    schedule: &ScheduleTimeSeries,
    upsample_factor: u32,
) -> Result<(), HaresError> {
    // Skip if equipment already has event source keys.
    if spec.parameters.keys().any(|k| {
        k == "event_window_schedule_col"
            || k == "event_window_source"
            || k == "event_power_w_series"
            || k == "event_power_events"
            || k == "event_schedule_len"
    }) {
        return Ok(());
    }

    let col_name = normalize_schedule_col_name(mapping.csv_column);
    let schedule_len = schedule.len();

    if let Some(&col_idx) = csv_col_map.get(col_name.as_str()) {
        let fraction_series = &schedule.columns[col_idx];
        if fraction_series.is_empty() {
            return Ok(());
        }

        // The event replay addresses its rows by the environment's per-step
        // schedule row, and a held row stands for `upsample_factor` steps:
        // the series expands, each row's value repeated in order -- the
        // sequence the materialised rows carried, bitwise.
        debug_assert!(upsample_factor >= 1, "the rows' expansion is at least 1");
        let factor = upsample_factor as usize;
        let expanded_len = fraction_series.len().checked_mul(factor).ok_or_else(|| {
            HaresError::Equipment(format!(
                "equipment '{}' has a {}-row '{}' event schedule at {factor} steps per \
                 row, whose expanded step count overflows",
                spec.name,
                fraction_series.len(),
                mapping.csv_column
            ))
        })?;

        // Always inject the column index for the stochastic path.
        spec.parameters.insert(
            "event_window_schedule_col".to_string(),
            Value::from(col_idx as u64),
        );

        // Compute the column's mean fraction for the peak power: the same
        // repeated-in-order sum the materialised rows carried, bitwise.
        let mean_fraction: f64 = fraction_series
            .iter()
            .flat_map(|f| std::iter::repeat_n(f, factor))
            .sum::<f64>()
            / expanded_len as f64;
        // An explicit active-power declaration selects the stochastic event
        // cycle at that power. Annual energy still supplies the deterministic
        // replay only when no such override exists; otherwise the replay would
        // take precedence and the declared power would never reach a draw.
        if spec.parameters.contains_key("active_power_w") {
            return Ok(());
        }
        if let Some(max_w) = determine_max_w(spec, mean_fraction) {
            // The compact triples carry the event extraction directly: the
            // step resolution `factor` never materializes as a per-step
            // series. The values are fractions x the W maximum: W (SI).
            let triples = extract_event_power_triples(fraction_series.iter(), max_w, factor)
                .expect("the expanded step count was checked not to overflow above");
            spec.parameters.insert(
                "event_power_events".to_string(),
                Value::Array(triples.into_iter().map(Value::from).collect()),
            );
            spec.parameters.insert(
                "event_schedule_len".to_string(),
                Value::from(expanded_len as u64),
            );
        }
        Ok(())
    } else if schedule_len > 0 {
        // A schedule file without the appliance's power column is a
        // construction error naming the column: the constant-window fallback
        // that used to fill in here ran the cycles back to back, a silent
        // default no input named.
        Err(HaresError::Equipment(format!(
            "equipment '{}' runs on the '{}' schedule column, which the \
             schedule has no column for; the constant-window fallback is \
             gone: a schedule file must carry the power column every event \
             equipment runs on",
            spec.name, mapping.csv_column
        )))
    } else {
        Ok(())
    }
}

/// Inject a constant power schedule for equipment that runs at rated power
/// (e.g., Ventilation Fan).
///
/// The power is the spec's declared `power_w`; a Ventilation Fan's rated
/// power is its declared fan power (`fan_power_w`, or the supply/exhaust
/// pair); a spec that declares neither resolves through [`resolve_max_w`],
/// so a spec with no determinable power is a resolve error naming the
/// equipment and the missing field, never a silent 0 kW constant.
fn inject_constant_power_schedule(
    spec: &mut EquipmentSpec,
    schedule_len: usize,
) -> Result<(), HaresError> {
    if schedule_len == 0 {
        return Ok(());
    }
    if spec.parameters.keys().any(|k| {
        k.starts_with("power_schedule_")
            || k.starts_with("power_profile_")
            || k == "power_constant_w"
    }) {
        return Ok(());
    }

    let power_w = spec
        .parameters
        .get("power_w")
        .and_then(|v| v.as_f64())
        .or_else(|| fan_rated_power_w(spec));
    let power_w = match power_w {
        Some(power_w) => power_w,
        None => resolve_max_w(spec, 1.0, "the constant-power schedule source")?,
    };

    inject_compact_constant_power(spec, power_w);
    Ok(())
}

/// A Ventilation Fan spec's total rated fan power [W]: the declared
/// `fan_power_w`, else the supply/exhaust pair's sum.
fn fan_rated_power_w(spec: &EquipmentSpec) -> Option<f64> {
    let total = |a: Option<f64>, b: Option<f64>| match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, b) => a.or(b),
    };
    let supply = spec
        .parameters
        .get("supply_fan_power_w")
        .and_then(|v| v.as_f64());
    let exhaust = spec
        .parameters
        .get("exhaust_fan_power_w")
        .and_then(|v| v.as_f64());
    total(supply, exhaust).or_else(|| spec.parameters.get("fan_power_w").and_then(|v| v.as_f64()))
}

fn inject_compact_constant_power(spec: &mut EquipmentSpec, constant_w: f64) {
    spec.parameters
        .insert("power_schedule_source".to_string(), Value::from("constant"));
    // The raw key is W (SI).
    spec.parameters
        .insert("power_constant_w".to_string(), Value::from(constant_w));
}

fn normalize_schedule_col_name(name: &str) -> String {
    normalize_ascii(name).replace([' ', '-'], "_")
}

/// Create an EquipmentSpec for a CSV column whose equipment the HPXML does
/// not describe, when that equipment has a default annual energy to scale
/// the column by (a microwave, which no HPXML element carries, in a
/// BEopt/OCHRE-format schedule). A column for
/// any other equipment the HPXML leaves out (garage or basement lighting in
/// a building without that space, an appliance the home does not have)
/// creates nothing: the column is a profile, and with no equipment energy
/// it would drive a zero-power load. Such a column is reported as a
/// construction warning, so a declared schedule input does not vanish
/// from the run unrecorded. On an OS-HPXML-derived schedule the microwave
/// column creates nothing for the same reason and its energy stays in the
/// residual plug loads (OS-HPXML v1.12.0 `defaults.rb`
/// `get_residual_mels_values`, from RECS 2020), so the column is reported
/// unread instead of a second Microwave load.
///
/// Specs are constructed through `build_spec`, the path every HPXML-derived
/// spec takes, so default gain fractions, fuel-type labels and ZIP
/// parameters are injected consistently.
fn ensure_specs_for_csv_columns(
    specs: &mut Vec<EquipmentSpec>,
    csv_col_map: &HashMap<String, usize>,
    defaults: &DefaultsStore,
    warnings: &mut Vec<Warning>,
) {
    let family = schedule_format_family(csv_col_map);
    for mapping in COLUMN_MAPPINGS {
        if !mapping.applies_to(family)
            || matches!(
                mapping.category,
                ScheduleCategory::NotUsed { .. }
                    | ScheduleCategory::Occupancy
                    | ScheduleCategory::Setpoint
                    | ScheduleCategory::WaterHeater
            )
        {
            continue;
        }
        let col_name = normalize_schedule_col_name(mapping.csv_column);
        if !csv_col_map.contains_key(&col_name)
            || specs.iter().any(|s| s.name == mapping.equipment_name)
        {
            continue;
        }
        let Some(annual_kwh) = default_annual_kwh_for_equipment(mapping.equipment_name) else {
            let message = format!(
                "schedule CSV column '{col_name}' is not read: the building declares no {0} \
                 and there is no default annual energy to create one with, so no {0} is created",
                mapping.equipment_name
            );
            warn!(equipment = %mapping.equipment_name, "{message}");
            warnings.push(Warning::new("schedule", message));
            continue;
        };
        let mut params = Map::new();
        params.insert(
            "annual_electric_j".to_string(),
            Value::from(annual_kwh * 3.6e6),
        );
        specs.push(build_spec(
            mapping.equipment_name.to_string(),
            FuelType::Electric,
            params,
            defaults,
        ));
    }
}

fn default_annual_kwh_for_equipment(equipment_name: &str) -> Option<f64> {
    match equipment_name {
        // ANSI/RESNET 301-2014 §4.2.2.5.2: microwave oven default.
        "Microwave" => Some(MICROWAVE_DEFAULT_ANNUAL_KWH),
        _ => None,
    }
}

/// Return the set of CSV column names that are neither in `COLUMN_MAPPINGS`
/// (any category, so `NotUsed` entries keep their columns known, within the
/// mapping's schedule families) nor the occupancy column the environment
/// resolves.
///
/// The caller reports one `Warning` per returned column.
pub(crate) fn find_unknown_schedule_columns(csv_col_map: &HashMap<String, usize>) -> Vec<String> {
    let occupancy_column = resolve_occupancy_column(csv_col_map).map(|(name, _)| name);
    let family = schedule_format_family(csv_col_map);
    let mut unknown: Vec<String> = csv_col_map
        .keys()
        .filter(|col_name| {
            let normalized = normalize_schedule_col_name(col_name);
            let is_mapped = COLUMN_MAPPINGS.iter().any(|m| {
                m.applies_to(family) && normalize_schedule_col_name(m.csv_column) == normalized
            });
            !is_mapped && occupancy_column.as_deref() != Some(col_name.as_str())
        })
        .cloned()
        .collect();
    unknown.sort();
    unknown
}

/// Gated invariant: every HVAC equipment spec must have a setpoint source.
///
/// If heating/cooling equipment is present and no setpoint schedule is
/// configured (schedule CSV column, HPXML-derived, or default profile),
/// the diagnostic names the missing schedule and the affected equipment,
/// both as a `tracing::warn!` line and as a structured [`Warning`] the
/// caller pushes into the dwelling's warning log. Runs in every build
/// profile as a warning diagnostic.
#[must_use = "the structured warnings must reach the dwelling's warning log; \
              dropping them leaves a thermostat with no control tracing-only"]
pub fn check_hvac_setpoint_invariants(specs: &[EquipmentSpec]) -> Vec<Warning> {
    let mut warnings = Vec::new();
    for spec in specs {
        for (side, side_title, equipment) in [
            ("heating", "Heating", HEATING_EQUIPMENT),
            ("cooling", "Cooling", COOLING_EQUIPMENT),
        ] {
            if !equipment.contains(&spec.name.as_str()) || spec_has_setpoint_source(spec, side) {
                continue;
            }
            let message = format!(
                "HVAC {side} equipment '{}' has no '{side}_setpoint_source': \
                     schedule CSV has no '{side}_setpoint' column, \
                     HPXML provides no {side} setpoints, and \
                     defaults file has no profile for 'HVAC {side_title}'. \
                     The thermostat will have no {side} control.",
                spec.name
            );
            warnings.push(Warning::new("schedule", message.clone()));
            tracing::warn!(equipment = %spec.name, side, "{message}");
        }
    }
    warnings
}

/// Whether a schedule column's values are degrees Fahrenheit, converted to
/// Celsius at the parse, once per value: the two thermostat setpoint
/// columns. OpenStudio-HPXML's detailed-schedule convention states them in
/// Fahrenheit and converts them ("Detailed Schedule Inputs",
/// `HPXMLtoOpenStudio/resources/schedules.rb:1465-1484` `convert_setpoints`);
/// OCHRE converts the same columns from Fahrenheit at its own schedule load
/// (`vendors/OCHRE/ochre/utils/schedule.py:408-427`). The
/// `water_heater_setpoint` column is a construction error when present, so
/// no unit ever applies to it.
pub(crate) fn column_read_in_fahrenheit(name: &str) -> bool {
    matches!(name, "heating_setpoint" | "cooling_setpoint")
}

/// The schedule columns the engine reads and the columns it accepts
/// without reading, derived from the mapping table (the input schema's
/// `schedule_columns` and `unused_schedule_columns`). The setpoint columns
/// carry the unit the parser reads them in (degrees Fahrenheit, converted
/// to Celsius at the parse), and the `water_heater_setpoint` column is in
/// neither list: the mapping table's entry is the construction error's,
/// because a column the engine accepts is a column it applies, and HARES
/// does not apply it.
pub(crate) fn schedule_column_schemas() -> (
    Vec<crate::input_schema::ScheduleColumnSchema>,
    Vec<crate::input_schema::UnusedScheduleColumnSchema>,
) {
    use crate::input_schema::{ScheduleColumnSchema, UnusedScheduleColumnSchema};

    let mut used = Vec::new();
    let mut unused = Vec::new();
    for mapping in COLUMN_MAPPINGS {
        match mapping.category {
            ScheduleCategory::Power
            | ScheduleCategory::EventWindow
            | ScheduleCategory::Occupancy
            | ScheduleCategory::WaterHeater => used.push(ScheduleColumnSchema {
                name: mapping.csv_column.to_string(),
                unit: None,
                description: format!("mapped to the '{}' equipment", mapping.equipment_name),
            }),
            ScheduleCategory::Setpoint => {
                if mapping.csv_column == "water_heater_setpoint" {
                    // Not listed: a schedule carrying it is a construction
                    // error (the mapping entry is the error's), so the
                    // engine accepts nothing for it.
                    continue;
                }
                used.push(ScheduleColumnSchema {
                    name: mapping.csv_column.to_string(),
                    unit: Some("F".to_string()),
                    description: "the thermostat setpoint column, read in degrees Fahrenheit \
                                  and converted to degrees Celsius at the parse"
                        .to_string(),
                });
            }
            ScheduleCategory::NotUsed { reason } => unused.push(UnusedScheduleColumnSchema {
                name: mapping.csv_column.to_string(),
                reason: reason.to_string(),
            }),
        }
    }
    (used, unused)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::{
        DefaultProfiles, DefaultScheduleProfile, ScheduleInjectionContext, determine_max_w,
        inject_schedule_into_specs, inject_schedule_into_specs_with_pre_period,
    };
    use crate::defaults::DefaultsStore;
    use crate::{EquipmentSpec, ScheduleColumn, ScheduleTimeSeries, ScheduleTimestampOrigin};
    use chrono::{DateTime, Duration};
    use hares_equipment::{
        ConfigPayload, ElectricResistanceWaterHeaterConfig, EquipmentConfig, GasWaterHeaterConfig,
        HeatPumpWaterHeaterConfig, HvacSetpointConfig, TanklessWaterHeaterConfig,
    };
    use hares_types::{BoundaryPolicy, FuelType, ScheduleSourceConfig, Warning};
    use serde_json::{Map, Value};
    use tempfile::tempdir;

    use super::find_unknown_schedule_columns;

    /// Each side's disabled setpoint passes its own plausibility check (the
    /// off-state is a declared input, the value the thermostat's own
    /// override path installs for that side); the other side's sentinel and
    /// every other out-of-band value, the Fahrenheit misread the band
    /// exists to catch and NaN included, still fail. A heating profile
    /// carrying the cooling sentinel drives heating at all hours, not off,
    /// so admitting it would be the wrong side of the off-state.
    #[test]
    fn setpoint_plausibility_admits_only_the_sides_own_disabled_sentinel() {
        use super::setpoint_value_is_implausible;
        use hares_physics::constants::{COOLING_DISABLED_SETPOINT_C, HEATING_DISABLED_SETPOINT_C};

        assert!(!setpoint_value_is_implausible(
            HEATING_DISABLED_SETPOINT_C,
            HEATING_DISABLED_SETPOINT_C
        ));
        assert!(!setpoint_value_is_implausible(
            COOLING_DISABLED_SETPOINT_C,
            COOLING_DISABLED_SETPOINT_C
        ));
        assert!(!setpoint_value_is_implausible(
            20.0,
            HEATING_DISABLED_SETPOINT_C
        ));
        assert!(
            setpoint_value_is_implausible(COOLING_DISABLED_SETPOINT_C, HEATING_DISABLED_SETPOINT_C),
            "the cooling sentinel is not the heating side's off-state"
        );
        assert!(
            setpoint_value_is_implausible(HEATING_DISABLED_SETPOINT_C, COOLING_DISABLED_SETPOINT_C),
            "the heating sentinel is not the cooling side's off-state"
        );
        for bad in [50.0, -10.0, 0.0, f64::NAN] {
            assert!(
                setpoint_value_is_implausible(bad, HEATING_DISABLED_SETPOINT_C),
                "{bad} must stay implausible"
            );
        }
    }

    fn find_setpoint_in_json<'a>(
        data: &'a serde_json::Map<String, Value>,
        key: &str,
    ) -> Option<&'a Value> {
        if let Some(common) = data.get("common")
            && let Some(sp) = common.get("setpoint")
            && let Some(v) = sp.get(key)
        {
            return Some(v);
        }
        if let Some(sp) = data.get("setpoint")
            && let Some(v) = sp.get(key)
        {
            return Some(v);
        }
        data.get(key)
    }

    fn make_schedule(hours: usize) -> ScheduleTimeSeries {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid datetime");
        let timestamps = (0..hours)
            .map(|i| start + Duration::hours(i as i64))
            .collect::<Vec<_>>();

        ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: Vec::new(),
            columns: Vec::new(),
            column_index: HashMap::new(),
            source_step_secs: 3600,
            column_aggregations: Vec::new(),
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        }
    }

    fn make_schedule_with_lighting_column(values: &[f64]) -> ScheduleTimeSeries {
        make_schedule_with_column("lighting_interior", values)
    }

    fn make_schedule_with_water_heater_columns(
        draw_col_name: &str,
        draw_values: &[f64],
        mains_values: &[f64],
    ) -> ScheduleTimeSeries {
        assert_eq!(
            draw_values.len(),
            mains_values.len(),
            "draw and mains test vectors must have equal lengths"
        );

        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid datetime");
        let timestamps = (0..draw_values.len())
            .map(|i| start + Duration::hours(i as i64))
            .collect::<Vec<_>>();

        let mut column_index = HashMap::new();
        column_index.insert(draw_col_name.to_string(), 0);
        column_index.insert("hot_water_mains_temperature".to_string(), 1);
        ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: vec![
                draw_col_name.to_string(),
                "hot_water_mains_temperature".to_string(),
            ],
            columns: vec![
                ScheduleColumn::from_values(draw_values.to_vec()),
                ScheduleColumn::from_values(mains_values.to_vec()),
            ],
            column_index,
            source_step_secs: 3600,
            column_aggregations: vec![
                crate::ColumnAggregation::Mean,
                crate::ColumnAggregation::Mean,
            ],
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        }
    }

    fn make_schedule_with_event_column(values: &[f64]) -> ScheduleTimeSeries {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid datetime");
        let timestamps = (0..values.len())
            .map(|i| start + Duration::hours(i as i64))
            .collect::<Vec<_>>();

        let mut column_index = HashMap::new();
        column_index.insert("dishwasher".to_string(), 0);
        ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: vec!["dishwasher".to_string()],
            columns: vec![ScheduleColumn::from_values(values.to_vec())],
            column_index,
            source_step_secs: 3600,
            column_aggregations: vec![crate::ColumnAggregation::Mean],
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        }
    }

    fn make_schedule_with_setpoint_columns(
        heating_values: &[f64],
        cooling_values: &[f64],
    ) -> ScheduleTimeSeries {
        assert_eq!(
            heating_values.len(),
            cooling_values.len(),
            "heating and cooling setpoint vectors must match"
        );

        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid datetime");
        let timestamps = (0..heating_values.len())
            .map(|i| start + Duration::hours(i as i64))
            .collect::<Vec<_>>();

        let mut column_index = HashMap::new();
        column_index.insert("heating_setpoint".to_string(), 0);
        column_index.insert("cooling_setpoint".to_string(), 1);
        ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: vec![
                "heating_setpoint".to_string(),
                "cooling_setpoint".to_string(),
            ],
            columns: vec![
                ScheduleColumn::from_values(heating_values.to_vec()),
                ScheduleColumn::from_values(cooling_values.to_vec()),
            ],
            column_index,
            source_step_secs: 3600,
            column_aggregations: vec![
                crate::ColumnAggregation::Mean,
                crate::ColumnAggregation::Mean,
            ],
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        }
    }

    fn make_spec(name: &str, annual_kwh: f64) -> EquipmentSpec {
        let mut parameters = Map::new();
        parameters.insert(
            "annual_electric_j".to_string(),
            Value::from(annual_kwh * 3.6e6),
        );
        EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: name.to_string(),
            fuel_type: FuelType::Electric,
            parameters,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    fn make_spec_with_power(
        name: &str,
        annual_kwh: Option<f64>,
        max_power_w: Option<f64>,
    ) -> EquipmentSpec {
        let mut parameters = Map::new();
        if let Some(kwh) = annual_kwh {
            parameters.insert("annual_electric_j".to_string(), Value::from(kwh * 3.6e6));
        }
        if let Some(max_w) = max_power_w {
            parameters.insert("max_electric_power_w".to_string(), Value::from(max_w));
        }
        EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: name.to_string(),
            fuel_type: FuelType::Electric,
            parameters,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    /// A fuel spec with the declared annual energy fields (J) and the gas
    /// carrier the HPXML resolver builds.
    fn make_fuel_spec(
        name: &str,
        annual_electric_j: Option<f64>,
        annual_gas_j: Option<f64>,
    ) -> EquipmentSpec {
        let mut parameters = Map::new();
        if let Some(j) = annual_electric_j {
            parameters.insert("annual_electric_j".to_string(), Value::from(j));
        }
        if let Some(j) = annual_gas_j {
            parameters.insert("annual_gas_j".to_string(), Value::from(j));
        }
        EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: name.to_string(),
            fuel_type: FuelType::Gas,
            parameters,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    fn extract_compact_column_schedule(
        spec: &EquipmentSpec,
        schedule: &ScheduleTimeSeries,
    ) -> Vec<f64> {
        let col_idx = spec
            .parameters
            .get("power_schedule_col")
            .and_then(Value::as_u64)
            .expect("power_schedule_col must be present") as usize;
        schedule.columns[col_idx].materialize()
    }

    fn flat_fan_hpxml_spec(months: Option<[f64; 12]>) -> EquipmentSpec {
        let mut spec = make_spec("Ceiling Fan", 163.316_761_363_636_35);
        spec.parameters.insert(
            "weekday_schedule_fractions".to_string(),
            Value::Array(vec![Value::from(1.0); 24]),
        );
        spec.parameters.insert(
            "weekend_schedule_fractions".to_string(),
            Value::Array(vec![Value::from(1.0); 24]),
        );
        if let Some(months) = months {
            spec.parameters.insert(
                "month_multipliers".to_string(),
                Value::Array(months.iter().map(|v| Value::from(*v)).collect()),
            );
        }
        spec
    }

    fn cooling_mask() -> [f64; 12] {
        [0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0]
    }

    fn month_weighted_mean(months: &[f64; 12]) -> f64 {
        let days = [
            31.0, 28.0, 31.0, 30.0, 31.0, 30.0, 31.0, 31.0, 30.0, 31.0, 30.0, 31.0,
        ];
        months.iter().zip(days).map(|(m, d)| m * d).sum::<f64>() / 365.0
    }

    fn fan_profile_max_w(spec: &EquipmentSpec) -> f64 {
        spec.parameters
            .get("power_profile_max_w")
            .and_then(Value::as_f64)
            .expect("power_profile_max_w")
    }

    fn fan_month_multipliers(spec: &EquipmentSpec) -> Vec<f64> {
        spec.parameters
            .get("power_profile_month")
            .and_then(Value::as_array)
            .expect("profile_month array")
            .iter()
            .map(|v| v.as_f64().expect("numeric month multiplier"))
            .collect()
    }

    #[test]
    fn ceiling_fan_tier1_reproduces_the_cooling_month_design_levels() {
        let base_kwh = 3000.0 / 70.4 * 10.5 * 365.0 / 1000.0;
        for active_months in [2usize, 5, 9, 0] {
            let mut mask = [0.0; 12];
            for slot in mask.iter_mut().take(active_months) {
                *slot = 1.0;
            }
            let duty = active_months as f64 / 12.0;
            let expected_kwh = base_kwh * duty;
            let expected_w = expected_kwh * 3.6e6 / hares_physics::constants::SECONDS_PER_YEAR;

            let mut schedule = make_schedule_with_column("ceiling_fan", &[1.0, 1.0]);
            let mut specs = vec![make_spec("Ceiling Fan", base_kwh)];
            inject_schedule_into_specs_with_pre_period(
                &mut specs,
                &mut schedule,
                None,
                1,
                None,
                &DefaultsStore::empty(),
                ScheduleInjectionContext {
                    ceiling_fan_months: Some(mask),
                },
                &mut Vec::new(),
            )
            .expect("tier 1 fan injection succeeds");

            let spec = &specs[0];
            let annual_kwh = spec
                .parameters
                .get("annual_electric_j")
                .and_then(Value::as_f64)
                .expect("annual_electric_j")
                / 3.6e6;
            assert!(
                (annual_kwh - expected_kwh).abs() <= 1e-9,
                "{active_months}/12: effective annual energy {annual_kwh} kWh, wanted {expected_kwh}"
            );
            let column = extract_compact_column_schedule(spec, &schedule);
            for value in &column {
                assert!(
                    (value - expected_w).abs() <= 1e-9,
                    "{active_months}/12: design level {value} W, wanted {expected_w}"
                );
            }
        }
    }

    #[test]
    fn ceiling_fan_tier2_uses_explicit_months_then_the_climate_mask() {
        let mask = cooling_mask();
        let duty = 5.0 / 12.0;
        let base_j = 163.316_761_363_636_35 * 3.6e6;
        let expected_w = (base_j * duty / hares_physics::constants::SECONDS_PER_YEAR)
            / month_weighted_mean(&mask);

        // Explicit twelve HPXML multipliers need no weather mask.
        let explicit_spec = flat_fan_hpxml_spec(Some(mask));
        let mut schedule = make_schedule_with_column("occupants", &[1.0]);
        let mut specs = vec![explicit_spec];
        inject_schedule_into_specs_with_pre_period(
            &mut specs,
            &mut schedule,
            None,
            1,
            None,
            &DefaultsStore::empty(),
            ScheduleInjectionContext::default(),
            &mut Vec::new(),
        )
        .expect("explicit months resolve without weather");
        assert_eq!(
            fan_month_multipliers(&specs[0]),
            mask.to_vec(),
            "the explicit month multipliers shape the profile"
        );
        assert!(
            (fan_profile_max_w(&specs[0]) - expected_w).abs() <= 1e-8,
            "explicit profile design level {} W, wanted {expected_w}",
            fan_profile_max_w(&specs[0])
        );
        let explicit_annual_kwh = specs[0]
            .parameters
            .get("annual_electric_j")
            .and_then(Value::as_f64)
            .expect("annual energy")
            / 3.6e6;
        assert!((explicit_annual_kwh - 163.316_761_363_636_35 * duty).abs() <= 1e-9);

        // Missing weather months fail closed for the profile fallback.
        let fail_spec = flat_fan_hpxml_spec(None);
        let mut fail_schedule = make_schedule_with_column("occupants", &[1.0]);
        let mut fail_specs = vec![fail_spec];
        let err = inject_schedule_into_specs_with_pre_period(
            &mut fail_specs,
            &mut fail_schedule,
            None,
            1,
            None,
            &DefaultsStore::empty(),
            ScheduleInjectionContext::default(),
            &mut Vec::new(),
        )
        .expect_err("missing weather months must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("Ceiling Fan")
                && message.contains("full-year weather monthly averages"),
            "the error names the fan and the missing weather averages: {message}"
        );

        // With the weather mask supplied, the fallback fills the profile.
        let mut fallback_spec = flat_fan_hpxml_spec(None);
        fallback_spec.parameters.remove("month_multipliers");
        let mut fallback_schedule = make_schedule_with_column("occupants", &[1.0]);
        let mut fallback_specs = vec![fallback_spec];
        inject_schedule_into_specs_with_pre_period(
            &mut fallback_specs,
            &mut fallback_schedule,
            None,
            1,
            None,
            &DefaultsStore::empty(),
            ScheduleInjectionContext {
                ceiling_fan_months: Some(mask),
            },
            &mut Vec::new(),
        )
        .expect("the climate mask fills the missing profile months");
        assert_eq!(fan_month_multipliers(&fallback_specs[0]), mask.to_vec());
        assert!(
            (fan_profile_max_w(&fallback_specs[0]) - expected_w).abs() <= 1e-8,
            "climate-fallback design level {} W, wanted {expected_w}",
            fan_profile_max_w(&fallback_specs[0])
        );
    }

    #[test]
    fn ceiling_fan_tier2_rejects_negative_month_multipliers_without_mutating_annual_energy() {
        let base_spec = flat_fan_hpxml_spec(Some([-1.0; 12]));
        let original_annual_j = base_spec
            .parameters
            .get("annual_electric_j")
            .and_then(Value::as_f64)
            .expect("annual energy");
        let mut schedule = make_schedule_with_column("occupants", &[1.0]);
        let mut specs = vec![base_spec];
        let err = inject_schedule_into_specs_with_pre_period(
            &mut specs,
            &mut schedule,
            None,
            1,
            None,
            &DefaultsStore::empty(),
            ScheduleInjectionContext::default(),
            &mut Vec::new(),
        )
        .expect_err("negative ceiling fan month multipliers must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("Ceiling Fan") && message.contains("non-negative"),
            "error must name Ceiling Fan and the non-negative constraint: {message}"
        );
        assert_eq!(
            specs[0]
                .parameters
                .get("annual_electric_j")
                .and_then(Value::as_f64),
            Some(original_annual_j),
            "annual_electric_j must not be mutated before rejection"
        );
    }

    #[test]
    fn ceiling_fan_tier3_default_profile_takes_the_climate_mask_without_mutating_it() {
        let mask = cooling_mask();
        let duty = 5.0 / 12.0;
        let base_j = 163.316_761_363_636_35 * 3.6e6;
        let expected_w = (base_j * duty / hares_physics::constants::SECONDS_PER_YEAR)
            / month_weighted_mean(&mask);
        let default_profile = DefaultScheduleProfile {
            weekday_fractions: [1.0; 24],
            weekend_fractions: [1.0; 24],
            month_multipliers: [1.0; 12],
        };
        let mut profiles = DefaultProfiles::default();
        profiles.insert_for_test("Ceiling Fan", default_profile);

        let mut schedule = make_schedule_with_column("occupants", &[1.0]);
        let mut specs = vec![make_spec("Ceiling Fan", 163.316_761_363_636_35)];
        let err = inject_schedule_into_specs_with_pre_period(
            &mut specs,
            &mut schedule,
            None,
            1,
            Some(&profiles),
            &DefaultsStore::empty(),
            ScheduleInjectionContext::default(),
            &mut Vec::new(),
        )
        .expect_err("the default-tier fan needs the weather mask");
        assert!(err.to_string().contains("Ceiling Fan"));

        let mut schedule = make_schedule_with_column("occupants", &[1.0]);
        let mut specs = vec![make_spec("Ceiling Fan", 163.316_761_363_636_35)];
        inject_schedule_into_specs_with_pre_period(
            &mut specs,
            &mut schedule,
            None,
            1,
            Some(&profiles),
            &DefaultsStore::empty(),
            ScheduleInjectionContext {
                ceiling_fan_months: Some(mask),
            },
            &mut Vec::new(),
        )
        .expect("the default profile takes the climate mask");
        assert_eq!(fan_month_multipliers(&specs[0]), mask.to_vec());
        assert!(
            (fan_profile_max_w(&specs[0]) - expected_w).abs() <= 1e-8,
            "default-profile design level {} W, wanted {expected_w}",
            fan_profile_max_w(&specs[0])
        );
        assert_eq!(
            profiles
                .get("Ceiling Fan")
                .expect("the shared profile")
                .month_multipliers,
            [1.0; 12],
            "the shared defaults profile must not be mutated"
        );
    }

    #[test]
    fn ceiling_fan_zero_cooling_months_produce_zero_power_on_profile_tiers() {
        let default_profile = DefaultScheduleProfile {
            weekday_fractions: [1.0; 24],
            weekend_fractions: [1.0; 24],
            month_multipliers: [1.0; 12],
        };
        let mut default_profiles = DefaultProfiles::default();
        default_profiles.insert_for_test("Ceiling Fan", default_profile);
        let inject = |spec, profiles: Option<&DefaultProfiles>| {
            let mut schedule = make_schedule_with_column("occupants", &[1.0]);
            let mut specs = vec![spec];
            inject_schedule_into_specs_with_pre_period(
                &mut specs,
                &mut schedule,
                None,
                1,
                profiles,
                &DefaultsStore::empty(),
                ScheduleInjectionContext {
                    ceiling_fan_months: Some([0.0; 12]),
                },
                &mut Vec::new(),
            )
            .expect("a climate with no cooling months resolves to zero fan power");
            specs.remove(0)
        };

        for spec in [
            inject(flat_fan_hpxml_spec(None), None),
            inject(
                make_spec("Ceiling Fan", 163.316_761_363_636_35),
                Some(&default_profiles),
            ),
        ] {
            assert_eq!(fan_month_multipliers(&spec), vec![0.0; 12]);
            assert_eq!(fan_profile_max_w(&spec), 0.0);
            assert_eq!(
                spec.parameters
                    .get("annual_electric_j")
                    .and_then(Value::as_f64),
                Some(0.0)
            );
        }
    }

    #[test]
    fn ceiling_fan_tier3_requires_climate_for_energy_but_keeps_rated_profile_months() {
        let explicit = [0.5; 12];
        let mask = cooling_mask();
        let duty = 5.0 / 12.0;
        let base_j = 163.316_761_363_636_35 * 3.6e6;
        let expected_w = (base_j * duty / hares_physics::constants::SECONDS_PER_YEAR)
            / month_weighted_mean(&mask);
        let default_profile = DefaultScheduleProfile {
            weekday_fractions: [1.0; 24],
            weekend_fractions: [1.0; 24],
            month_multipliers: [1.0; 12],
        };
        let mut profiles = DefaultProfiles::default();
        profiles.insert_for_test("Ceiling Fan", default_profile);

        let mut spec = flat_fan_hpxml_spec(Some(explicit));
        spec.parameters.remove("weekday_schedule_fractions");
        spec.parameters.remove("weekend_schedule_fractions");

        let mut schedule = make_schedule_with_column("occupants", &[1.0]);
        let mut specs = vec![spec.clone()];
        let err = inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&profiles),
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect_err("the default tier must consult the climate mask despite explicit months");
        let message = err.to_string();
        assert!(
            message.contains("Ceiling Fan")
                && message.contains("full-year weather monthly averages"),
            "the error names the fan and the missing weather averages: {message}"
        );

        let mut schedule = make_schedule_with_column("occupants", &[1.0]);
        let mut specs = vec![spec];
        inject_schedule_into_specs_with_pre_period(
            &mut specs,
            &mut schedule,
            None,
            1,
            Some(&profiles),
            &DefaultsStore::empty(),
            ScheduleInjectionContext {
                ceiling_fan_months: Some(mask),
            },
            &mut Vec::new(),
        )
        .expect("the default profile takes the climate mask");
        assert_eq!(fan_month_multipliers(&specs[0]), mask.to_vec());
        assert!(
            (fan_profile_max_w(&specs[0]) - expected_w).abs() <= 1e-8,
            "default-profile design level {} W, wanted {expected_w}",
            fan_profile_max_w(&specs[0])
        );

        let mut rated_spec = flat_fan_hpxml_spec(Some(explicit));
        rated_spec.parameters.remove("weekday_schedule_fractions");
        rated_spec.parameters.remove("weekend_schedule_fractions");
        rated_spec
            .parameters
            .insert("max_electric_power_w".to_string(), Value::from(50.0));
        let mut schedule = make_schedule_with_column("occupants", &[1.0]);
        let mut specs = vec![rated_spec];
        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&profiles),
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("explicit rated power needs no weather");
        assert_eq!(
            fan_profile_max_w(&specs[0]),
            50.0,
            "explicit rated power stays authoritative over annual-energy scaling"
        );
        assert_eq!(
            fan_month_multipliers(&specs[0]),
            explicit.to_vec(),
            "rated power bypasses climate scaling, not the explicit HPXML month shape"
        );
    }

    #[test]
    fn ceiling_fan_explicit_power_override_stays_authoritative_without_weather() {
        let mut schedule = make_schedule_with_column("ceiling_fan", &[1.0, 1.0]);
        let mut specs = vec![make_spec_with_power("Ceiling Fan", Some(163.3), Some(50.0))];
        inject_schedule_into_specs_with_pre_period(
            &mut specs,
            &mut schedule,
            None,
            1,
            None,
            &DefaultsStore::empty(),
            ScheduleInjectionContext::default(),
            &mut Vec::new(),
        )
        .expect("explicit max power needs no weather");
        let column = extract_compact_column_schedule(&specs[0], &schedule);
        for value in column {
            assert!((value - 50.0).abs() <= 1e-12);
        }
        assert_eq!(
            specs[0]
                .parameters
                .get("annual_electric_j")
                .and_then(Value::as_f64),
            Some(163.3 * 3.6e6)
        );
    }

    #[test]
    fn ceiling_fan_missing_weather_fails_closed_on_the_column_tier() {
        let mut schedule = make_schedule_with_column("ceiling_fan", &[1.0]);
        let mut specs = vec![make_spec("Ceiling Fan", 163.3)];
        let err = inject_schedule_into_specs_with_pre_period(
            &mut specs,
            &mut schedule,
            None,
            1,
            None,
            &DefaultsStore::empty(),
            ScheduleInjectionContext::default(),
            &mut Vec::new(),
        )
        .expect_err("the column tier needs the weather mask");
        let message = err.to_string();
        assert!(
            message.contains("Ceiling Fan")
                && message.contains("full-year weather monthly averages"),
            "the error names the fan and the missing weather averages: {message}"
        );
    }

    #[test]
    fn non_fan_loads_ignore_the_ceiling_fan_climate_context() {
        let inject = |context: ScheduleInjectionContext| {
            let mut schedule = make_schedule_with_column("lighting_interior", &[1.0, 0.5]);
            let mut specs = vec![make_spec("Indoor Lighting", 876.0)];
            inject_schedule_into_specs_with_pre_period(
                &mut specs,
                &mut schedule,
                None,
                1,
                None,
                &DefaultsStore::empty(),
                context,
                &mut Vec::new(),
            )
            .expect("lighting injection succeeds");
            let annual_j = specs[0]
                .parameters
                .get("annual_electric_j")
                .and_then(Value::as_f64)
                .expect("annual energy");
            let column = extract_compact_column_schedule(&specs[0], &schedule);
            (annual_j, column)
        };
        let baseline = inject(ScheduleInjectionContext::default());
        let with_mask = inject(ScheduleInjectionContext {
            ceiling_fan_months: Some(cooling_mask()),
        });
        assert_eq!(baseline, with_mask);
    }

    fn write_default_profile_csv(path: &std::path::Path) {
        let mut csv = String::from("Category,Name,OCHRE Name,OCHRE Element,Values\n");
        csv.push_str(
            "Schedules,Lighting,Indoor Lighting,weekday_fractions,\"0.2,0.2,0.2,0.2,0.2,0.2,0.3,0.5,0.8,1.0,1.0,0.9,0.8,0.7,0.7,0.8,0.9,1.0,0.9,0.8,0.7,0.5,0.3,0.2\"\n",
        );
        csv.push_str(
            "Schedules,Lighting,Indoor Lighting,weekend_fractions,\"0.3,0.3,0.3,0.3,0.3,0.3,0.4,0.6,0.9,1.1,1.1,1.0,0.9,0.8,0.8,0.9,1.0,1.1,1.0,0.9,0.8,0.6,0.4,0.3\"\n",
        );
        csv.push_str(
            "Schedules,Lighting,Indoor Lighting,month_multipliers,\"0.8,0.8,0.9,1.0,1.0,1.0,1.1,1.1,1.0,0.9,0.8,0.8\"\n",
        );
        std::fs::write(path.join("Default Schedule Parameters.csv"), csv)
            .expect("write default profile csv");
    }

    /// The routine tier-2 and tier-3 power fallbacks log at debug: ResStock
    /// and BEopt schedules intentionally run without the mapped CSV column,
    /// so the provenance note is a debug line, never a warning.
    #[test]
    fn routine_power_profile_fallbacks_log_at_debug_not_warn() {
        use crate::hpxml::test_support::{captured_debug, captured_warnings};

        let dir = tempdir().expect("create temp dir");
        write_default_profile_csv(dir.path());
        let defaults = super::load_default_profiles(dir.path()).expect("the profiles load");

        // Each capture injects its own specs: an injected spec carries its
        // power-schedule keys, and a second injection short-circuits on them.
        let inject = |mut specs: Vec<EquipmentSpec>| {
            let mut schedule = make_schedule(24);
            inject_schedule_into_specs(
                &mut specs,
                &mut schedule,
                Some(&defaults),
                &DefaultsStore::empty(),
                &mut Vec::new(),
            )
            .expect("the fallback injects");
        };

        // Tier 2: the spec's own HPXML schedule fractions.
        let hpxml_fractions = || {
            let mut spec = make_spec("Indoor Lighting", 876.0);
            spec.parameters.insert(
                "weekday_schedule_fractions".to_string(),
                Value::Array((0..24).map(|_hour| Value::from(0.5)).collect()),
            );
            vec![spec]
        };
        let warn_log = captured_warnings(|| inject(hpxml_fractions()));
        assert!(
            !warn_log.contains("using HPXML profile fractions"),
            "the routine HPXML-fraction fallback must not warn: {warn_log}"
        );
        let debug_log = captured_debug(|| inject(hpxml_fractions()));
        assert!(
            debug_log.contains("using HPXML profile fractions"),
            "the HPXML-fraction fallback logs its provenance at debug: {debug_log}"
        );

        // Tier 3: no CSV column and no HPXML fractions, so the default profile.
        let default_specs = || vec![make_spec("Indoor Lighting", 876.0)];
        let warn_log = captured_warnings(|| inject(default_specs()));
        assert!(
            !warn_log.contains("using default profile"),
            "the routine default-profile fallback must not warn: {warn_log}"
        );
        let debug_log = captured_debug(|| inject(default_specs()));
        assert!(
            debug_log.contains("using default profile"),
            "the default-profile fallback logs its provenance at debug: {debug_log}"
        );
    }

    #[test]
    fn missing_csv_column_uses_default_profile() {
        let dir = tempdir().expect("create temp dir");
        write_default_profile_csv(dir.path());

        let mut schedule = make_schedule(24);
        let mut specs = vec![make_spec("Indoor Lighting", 876.0)];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&super::load_default_profiles(dir.path()).expect("the profiles load")),
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        assert_eq!(
            specs[0]
                .parameters
                .get("power_schedule_source")
                .and_then(Value::as_str),
            Some("daily_profile")
        );
    }

    #[test]
    fn missing_csv_and_missing_default_profile_is_an_error() {
        // A defaults CSV that loads (Occupancy only) but has no
        // Indoor Lighting profile.
        let dir = tempdir().expect("create temp dir");
        let mut csv = String::from("Category,Name,OCHRE Name,OCHRE Element,Values\n");
        csv.push_str(
            "Schedules,Occupants,Occupancy,weekday_fractions,\"0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1\"\n",
        );
        csv.push_str(
            "Schedules,Occupants,Occupancy,weekend_fractions,\"0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2\"\n",
        );
        csv.push_str(
            "Schedules,Occupants,Occupancy,month_multipliers,\"1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0\"\n",
        );
        std::fs::write(dir.path().join("Default Schedule Parameters.csv"), csv)
            .expect("write the occupancy-only defaults CSV");

        let mut schedule = make_schedule(24);
        let mut specs = vec![make_spec("Indoor Lighting", 876.0)];
        let err = inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&super::load_default_profiles(dir.path()).expect("the profiles load")),
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect_err("an equipment with no schedule source must fail the injection");

        let message = err.to_string();
        assert!(
            message.contains("Indoor Lighting"),
            "the error must name the equipment, got: {message}"
        );
        assert!(
            message.contains("lighting_interior"),
            "the error must name the schedule column looked for, got: {message}"
        );
        assert!(
            message.contains("Default Schedule Parameters.csv"),
            "the error must name the defaults file the profile was looked for \
             in, got: {message}"
        );
    }

    #[test]
    fn default_profile_scaling_varies_and_scales_with_annual_kwh() {
        let dir = tempdir().expect("create temp dir");
        write_default_profile_csv(dir.path());

        let mut schedule = make_schedule(24);
        let mut specs = vec![
            make_spec("Indoor Lighting", 876.0),
            make_spec("Indoor Lighting", 1752.0),
        ];
        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&super::load_default_profiles(dir.path()).expect("the profiles load")),
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        let max_a = specs[0]
            .parameters
            .get("power_profile_max_w")
            .and_then(Value::as_f64)
            .expect("power_profile_max_w should be set");
        let max_b = specs[1]
            .parameters
            .get("power_profile_max_w")
            .and_then(Value::as_f64)
            .expect("power_profile_max_w should be set");
        assert!((max_b - 2.0 * max_a).abs() < 1e-12);
    }

    #[test]
    fn max_electric_power_w_without_annual_kwh_sets_csv_peak() {
        let mut schedule = make_schedule_with_lighting_column(&[0.2, 1.0, 0.4]);
        let mut specs = vec![make_spec_with_power("Indoor Lighting", None, Some(500.0))];
        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        let kw = extract_compact_column_schedule(&specs[0], &schedule);
        let peak = kw.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        assert!(
            (peak - 500.0).abs() < 1e-9,
            "expected peak 500 W, got {peak}"
        );

        assert_eq!(
            specs[0]
                .parameters
                .get("power_schedule_source")
                .and_then(Value::as_str),
            Some("column")
        );
        let derived_col = specs[0]
            .parameters
            .get("power_schedule_col")
            .and_then(Value::as_u64)
            .expect("power_schedule_col should be present") as usize;
        assert!(
            derived_col < schedule.columns.len(),
            "derived column index should be in-range"
        );
    }

    #[test]
    fn max_electric_power_w_takes_precedence_over_annual_kwh_csv_branch() {
        let mut schedule = make_schedule_with_lighting_column(&[0.2, 1.0, 0.4]);
        let mut specs = vec![make_spec_with_power(
            "Indoor Lighting",
            Some(1200.0),
            Some(500.0),
        )];
        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        let kw = extract_compact_column_schedule(&specs[0], &schedule);
        let peak = kw.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        assert!(
            (peak - 500.0).abs() < 1e-9,
            "max power should win precedence"
        );
    }

    /// A Ventilation Fan spec with no power input fails the resolve with the
    /// resolve error naming the equipment and the missing fields. The pre-fix
    /// code injected a constant-power schedule at 0 kW instead.
    #[test]
    fn constant_power_schedule_without_a_power_is_a_resolve_error() {
        let mut schedule = make_schedule(24);
        let mut spec = make_spec("Ventilation Fan", 0.0);
        spec.parameters.remove("annual_electric_j");
        let mut specs = vec![spec];
        let err = inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect_err("a constant-power schedule without a power must fail the resolve");
        let message = err.to_string();
        assert!(
            message.contains("Ventilation Fan"),
            "the error must name the equipment: {message}"
        );
        assert!(
            message.contains("max_electric_power_w"),
            "the error must name the missing field: {message}"
        );
    }

    /// A Ventilation Fan spec's rated fan power is a determinable constant
    /// power: `fan_power_w` (or the supply/exhaust pair) sets
    /// `power_constant_w` without `power_w` being present.
    #[test]
    fn constant_power_schedule_reads_the_fan_rated_power() {
        let mut schedule = make_schedule(24);
        let mut spec = make_spec("Ventilation Fan", 0.0);
        spec.parameters
            .insert("fan_power_w".to_string(), Value::from(876.0));
        let mut specs = vec![spec];
        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("the fan's rated fan power is a determinable power");
        let w = specs[0]
            .parameters
            .get("power_constant_w")
            .and_then(Value::as_f64)
            .expect("power_constant_w injected");
        assert!((w - 876.0).abs() < 1e-9, "expected 876 W, got {w}");
    }

    #[test]
    fn annual_kwh_only_behavior_unchanged_csv_branch() {
        let mut schedule = make_schedule_with_lighting_column(&[0.2, 1.0, 0.4]);
        let mut specs = vec![make_spec_with_power("Indoor Lighting", Some(1200.0), None)];
        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");
        let kw = extract_compact_column_schedule(&specs[0], &schedule);

        let mean_fraction = (0.2 + 1.0 + 0.4) / 3.0;
        let expected_peak = (1200.0 / 8760.0) / mean_fraction * 1000.0;
        let peak = kw.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        assert!(
            (peak - expected_peak).abs() < 1e-9,
            "expected peak from annual_kwh scaling; expected {expected_peak}, got {peak}"
        );
    }

    #[test]
    fn max_electric_power_w_without_annual_kwh_default_profile_branch_is_non_zero() {
        let dir = tempdir().expect("create temp dir");
        write_default_profile_csv(dir.path());

        let mut schedule = make_schedule(24);
        let mut specs = vec![make_spec_with_power("Indoor Lighting", None, Some(500.0))];
        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&super::load_default_profiles(dir.path()).expect("the profiles load")),
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        let peak = specs[0]
            .parameters
            .get("power_profile_max_w")
            .and_then(Value::as_f64)
            .expect("power_profile_max_w should be present");
        assert!(
            peak > 0.0,
            "default-profile branch should not produce dead schedule"
        );
        assert_eq!(
            specs[0]
                .parameters
                .get("power_schedule_source")
                .and_then(Value::as_str),
            Some("daily_profile")
        );
        assert!(
            specs[0].parameters.contains_key("power_profile_max_w"),
            "profile max should be injected"
        );
        assert_eq!(
            specs[0]
                .parameters
                .get("power_profile_weekday")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(24)
        );
    }

    #[test]
    fn schedule_resolve_equipment_with_no_determinable_power_is_an_error() {
        // A spec with no rated power and no annual energy routed through
        // each of the three schedule-source branches must fail the resolve
        // naming the equipment and the missing field, never silently run at
        // 0 kW.

        // Branch 1: the schedule CSV carries the equipment's fraction
        // column, so the column is the source and the max kW determination
        // fails.
        let mut schedule = make_schedule_with_lighting_column(&[0.2, 1.0, 0.4]);
        let mut specs = vec![make_spec_with_power("Indoor Lighting", None, None)];
        let err = inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect_err("a CSV-column source with no determinable power must fail");
        let message = err.to_string();
        assert!(
            message.contains("Indoor Lighting"),
            "the error must name the equipment, got: {message}"
        );
        assert!(
            message.contains("max_electric_power_w") && message.contains("annual_electric_j"),
            "the error must name the missing fields, got: {message}"
        );
        assert!(
            message.contains("lighting_interior"),
            "the error must name the schedule source, got: {message}"
        );

        // Branch 2: no CSV column, but the spec carries HPXML schedule
        // fractions, so the fractions are the source.
        let mut hpxml_spec = make_spec_with_power("Indoor Lighting", None, None);
        hpxml_spec.parameters.insert(
            "weekday_schedule_fractions".to_string(),
            Value::Array(
                (0..24)
                    .map(|h| Value::from(0.5 + f64::from(h % 12) * 0.01))
                    .collect(),
            ),
        );
        hpxml_spec.parameters.insert(
            "weekend_schedule_fractions".to_string(),
            Value::Array((0..24).map(|_| Value::from(0.4)).collect()),
        );
        let mut schedule = make_schedule(24);
        let mut specs = vec![hpxml_spec];
        let err = inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect_err("an HPXML-fraction source with no determinable power must fail");
        let message = err.to_string();
        assert!(
            message.contains("Indoor Lighting"),
            "the error must name the equipment, got: {message}"
        );
        assert!(
            message.contains("max_electric_power_w") && message.contains("annual_electric_j"),
            "the error must name the missing fields, got: {message}"
        );
        assert!(
            message.contains("HPXML schedule fractions"),
            "the error must name the schedule source, got: {message}"
        );

        // Branch 3: no CSV column and no HPXML fractions, but a default
        // profile exists for the equipment.
        let dir = tempdir().expect("create temp dir");
        write_default_profile_csv(dir.path());
        let mut schedule = make_schedule(24);
        let mut specs = vec![make_spec_with_power("Indoor Lighting", None, None)];
        let err = inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&super::load_default_profiles(dir.path()).expect("the profiles load")),
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect_err("a default-profile source with no determinable power must fail");
        let message = err.to_string();
        assert!(
            message.contains("Indoor Lighting"),
            "the error must name the equipment, got: {message}"
        );
        assert!(
            message.contains("max_electric_power_w") && message.contains("annual_electric_j"),
            "the error must name the missing fields, got: {message}"
        );
        assert!(
            message.contains("default schedule profile"),
            "the error must name the schedule source, got: {message}"
        );
    }

    #[test]
    fn all_zero_schedule_fractions_are_a_determined_zero_not_an_error() {
        // A spec WITH annual energy whose schedule fractions are all zero
        // runs never: its determined power is exactly 0 kW, the schedule's
        // own claim, not the silent zero-fill of an undeterminable one.
        let mut schedule = make_schedule_with_lighting_column(&[0.0, 0.0, 0.0]);
        let mut specs = vec![make_spec("Indoor Lighting", 876.0)];
        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("an all-zero fraction column resolves to a determined 0 kW");

        let derived_idx = specs[0]
            .parameters
            .get("power_schedule_col")
            .and_then(Value::as_u64)
            .expect("power_schedule_col must be present") as usize;
        assert!(
            schedule.columns[derived_idx].iter().all(|kw| kw == 0.0),
            "the derived kW column must be all zero"
        );

        // Same through the HPXML-fraction branch: no CSV column, zero
        // fractions on the spec, annual energy present.
        let mut spec = make_spec_with_power("Indoor Lighting", Some(876.0), None);
        spec.parameters.insert(
            "weekday_schedule_fractions".to_string(),
            Value::Array((0..24).map(|_| Value::from(0.0)).collect()),
        );
        let mut schedule = make_schedule(24);
        let mut specs = vec![spec];
        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("an all-zero HPXML profile resolves to a determined 0 kW");
        let max_w = specs[0]
            .parameters
            .get("power_profile_max_w")
            .and_then(Value::as_f64)
            .expect("power_profile_max_w must be present");
        assert_eq!(max_w, 0.0);
    }

    #[test]
    fn declared_zero_annual_energy_is_a_determined_zero_not_an_error() {
        // A spec whose annual energy is DECLARED as zero has a determined
        // power: exactly 0 kW. Only a spec that declares no power field at
        // all is undeterminable.
        let mut schedule = make_schedule_with_lighting_column(&[0.2, 1.0, 0.4]);
        let mut spec = make_spec_with_power("Indoor Lighting", None, None);
        spec.parameters
            .insert("annual_electric_j".to_string(), Value::from(0.0));
        let mut specs = vec![spec];
        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("a declared zero annual energy resolves to a determined 0 kW");

        let derived_idx = specs[0]
            .parameters
            .get("power_schedule_col")
            .and_then(Value::as_u64)
            .expect("power_schedule_col must be present") as usize;
        assert!(
            schedule.columns[derived_idx].iter().all(|kw| kw == 0.0),
            "the derived kW column must be all zero"
        );
    }

    #[test]
    fn event_csv_injects_schedule_column_reference() {
        let mut schedule = make_schedule_with_event_column(&[0.0, 1.0, 0.0]);
        let mut specs = vec![make_spec("Dishwasher", 0.0)];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        assert_eq!(
            specs[0]
                .parameters
                .get("event_window_schedule_col")
                .and_then(Value::as_u64),
            Some(0)
        );
        assert!(!specs[0].parameters.contains_key("event_window_0"));
    }

    #[test]
    fn event_missing_csv_column_is_an_error() {
        let mut schedule = make_schedule(4);
        let mut specs = vec![make_spec("Dishwasher", 0.0)];

        let err = inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect_err("a schedule without the dishwasher column must fail");

        let message = err.to_string();
        assert!(
            message.contains("Dishwasher"),
            "the error must name the equipment, got: {message}"
        );
        assert!(
            message.contains("dishwasher"),
            "the error must name the missing column, got: {message}"
        );
        assert!(!specs[0].parameters.contains_key("event_window_source"));
    }

    fn make_typed_spec<T: hares_equipment::EquipmentTypedConfig>(
        name: &str,
        ochre_class: &str,
        config: T,
    ) -> EquipmentSpec {
        EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: name.to_string(),
            fuel_type: FuelType::Electric,
            parameters: Map::new(),
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(
                hares_equipment::EquipmentConfig::from_typed(
                    name.to_string(),
                    ochre_class.to_string(),
                    config,
                )
                .unwrap(),
            ),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    #[test]
    fn typed_hvac_specs_receive_column_ref_setpoint_sources() {
        use hares_equipment::hvac::heat_pump_config::{
            HeatPumpCommonConfig, HeatPumpCoolerConfig, HeatPumpHeaterConfig,
        };

        let mut schedule = make_schedule_with_setpoint_columns(&[20.0, 19.5], &[26.0, 25.5]);
        let mut specs = vec![
            make_typed_spec(
                "ASHP Heater",
                "ASHP Heater",
                HeatPumpHeaterConfig {
                    common: HeatPumpCommonConfig {
                        design_airflow_m3_s: None,
                        plf_cd: None,
                        speed_control_mode: None,
                        zone_id: Some(1),
                        ..HeatPumpCommonConfig::default()
                    },
                    ..HeatPumpHeaterConfig::default()
                },
            ),
            make_typed_spec(
                "ASHP Cooler",
                "ASHP Cooler",
                HeatPumpCoolerConfig {
                    reject_unknown_keys: hares_equipment::RejectUnknownKeys,
                    common: HeatPumpCommonConfig {
                        design_airflow_m3_s: None,
                        plf_cd: None,
                        speed_control_mode: None,
                        equipment_id: None,
                        zone_id: Some(1),
                        heating_capacity_w: None,
                        heating_eir: None,
                        stage_heating_capacities_w: None,
                        stage_heating_eirs: None,
                        backup_fuel: None,
                        backup_capacity_w: None,
                        backup_eir: None,
                        fraction_heating_load_served: None,
                        cooling_capacity_w: None,
                        cooling_eir: None,
                        stage_cooling_capacities_w: None,
                        stage_cooling_eirs: None,
                        fraction_cooling_load_served: None,
                        number_of_speeds: 1,
                        is_mini_split: false,
                        shr: None,
                        fan_power_w: None,
                        fan_power_w_per_cfm: None,
                        airflow_m3_s_per_w: None,
                        setpoint: HvacSetpointConfig::default(),
                        hysteresis_c: None,
                        duct: hares_equipment::DuctConfig::default(),
                        biquadratic_x1_min: None,
                        biquadratic_x1_max: None,
                        biquadratic_x2_min: None,
                        biquadratic_x2_max: None,
                        ff_min: None,
                        ff_max: None,
                        plf_min: None,
                        plf_max: None,
                        min_compressor_fraction: None,
                        eir_part_load_benefit: None,
                        er_stages: 1,
                        charge_defect_ratio: None,
                        ..Default::default()
                    },
                    stage_shrs: None,
                    crankcase_heater_w: None,
                    crankcase_heater_threshold_c: None,
                    min_oat_cooling_c: 10.0,
                    crankcase_capacity_curve_coeffs: None,
                },
            ),
        ];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        let heater_typed = specs[0]
            .typed_config
            .as_ref()
            .expect("heater typed config must remain present");
        let heater_data = match &heater_typed.payload {
            ConfigPayload::Typed { data, .. } => data.as_object().expect("data must be an object"),
            other => panic!("expected typed payload, got {other:?}"),
        };
        let heater_source: hares_types::ScheduleSourceConfig = serde_json::from_value(
            find_setpoint_in_json(heater_data, "heating_setpoint_source")
                .cloned()
                .expect("heater heating_setpoint_source must be injected"),
        )
        .expect("heater source must deserialize");
        assert_eq!(
            heater_source,
            hares_types::ScheduleSourceConfig::ColumnRef {
                col_idx: 0,
                boundary: BoundaryPolicy::Clamp
            }
        );

        let cooler_typed = specs[1]
            .typed_config
            .as_ref()
            .expect("cooler typed config must remain present");
        let cooler_data = match &cooler_typed.payload {
            ConfigPayload::Typed { data, .. } => data.as_object().expect("data must be an object"),
            other => panic!("expected typed payload, got {other:?}"),
        };
        let cooler_source: hares_types::ScheduleSourceConfig = serde_json::from_value(
            find_setpoint_in_json(cooler_data, "cooling_setpoint_source")
                .cloned()
                .expect("cooler cooling_setpoint_source must be injected"),
        )
        .expect("cooler source must deserialize");
        assert_eq!(
            cooler_source,
            hares_types::ScheduleSourceConfig::ColumnRef {
                col_idx: 1,
                boundary: BoundaryPolicy::Clamp
            }
        );
    }

    fn make_ideal_hvac_spec(setpoint: HvacSetpointConfig) -> EquipmentSpec {
        make_typed_spec(
            "Ideal HVAC",
            "Ideal HVAC",
            hares_equipment::IdealHvacConfig {
                setpoint,
                ..Default::default()
            },
        )
    }

    /// The both-axis `Ideal HVAC` unit consumes the canonical
    /// `heating_setpoint` schedule column like a heater and drops the
    /// resolver-seeded daily profile's hour-0 companion constant, so the
    /// column is the active source and the constant cannot read as a
    /// user-named deadband axis at init.
    #[test]
    fn ideal_hvac_consumes_the_heating_setpoint_column_and_clears_the_seeded_constant() {
        use crate::SetpointSource;

        let mut schedule = make_schedule_with_column("heating_setpoint", &[20.0, 19.5]);
        let mut specs = vec![make_ideal_hvac_spec(HvacSetpointConfig {
            heating_setpoint_c: Some(20.0),
            heating_setpoint_source: Some(flat_profile_setpoint_source(20.0)),
            ..HvacSetpointConfig::default()
        })];
        let mut warnings = Vec::new();

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut warnings,
        )
        .expect("Ideal HVAC consumes the heating setpoint column");

        assert_eq!(
            specs[0].heating_setpoint_source,
            Some(SetpointSource::ScheduleColumn {
                column: "heating_setpoint".to_string()
            }),
            "the resolution must record the schedule column as Ideal HVAC's heating source"
        );
        let data = typed_data_of_spec(&specs[0]);
        let source: hares_types::ScheduleSourceConfig = serde_json::from_value(
            find_setpoint_in_json(data, "heating_setpoint_source")
                .cloned()
                .expect("Ideal HVAC heating_setpoint_source must be injected"),
        )
        .expect("source must deserialize");
        assert_eq!(
            source,
            hares_types::ScheduleSourceConfig::ColumnRef {
                col_idx: 0,
                boundary: BoundaryPolicy::Clamp,
            }
        );
        assert!(
            find_setpoint_in_json(data, "heating_setpoint_c").is_none(),
            "the stale daily-profile companion constant must be cleared"
        );
        assert!(
            warnings.iter().any(|w| w
                .message
                .contains("both the 'heating_setpoint' schedule column")),
            "a supplied profile beside the column is an overlap the caller must see: {warnings:?}"
        );
    }

    /// The both-axis `Ideal HVAC` unit consumes the canonical
    /// `cooling_setpoint` schedule column like a cooler and drops the
    /// resolver-seeded daily profile's hour-0 companion constant, so the
    /// column is the active source and the constant cannot read as a
    /// user-named deadband axis at init.
    #[test]
    fn ideal_hvac_consumes_the_cooling_setpoint_column_and_clears_the_seeded_constant() {
        use crate::SetpointSource;

        let mut schedule = make_schedule_with_column("cooling_setpoint", &[24.0, 23.5]);
        let mut specs = vec![make_ideal_hvac_spec(HvacSetpointConfig {
            cooling_setpoint_c: Some(24.0),
            cooling_setpoint_source: Some(flat_profile_setpoint_source(24.0)),
            ..HvacSetpointConfig::default()
        })];
        let mut warnings = Vec::new();

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut warnings,
        )
        .expect("Ideal HVAC consumes the cooling setpoint column");

        assert_eq!(
            specs[0].cooling_setpoint_source,
            Some(SetpointSource::ScheduleColumn {
                column: "cooling_setpoint".to_string()
            }),
            "the resolution must record the schedule column as Ideal HVAC's cooling source"
        );
        let data = typed_data_of_spec(&specs[0]);
        let source: hares_types::ScheduleSourceConfig = serde_json::from_value(
            find_setpoint_in_json(data, "cooling_setpoint_source")
                .cloned()
                .expect("Ideal HVAC cooling_setpoint_source must be injected"),
        )
        .expect("source must deserialize");
        assert_eq!(
            source,
            hares_types::ScheduleSourceConfig::ColumnRef {
                col_idx: 0,
                boundary: BoundaryPolicy::Clamp,
            }
        );
        assert!(
            find_setpoint_in_json(data, "cooling_setpoint_c").is_none(),
            "the stale daily-profile companion constant must be cleared"
        );
        assert!(
            warnings.iter().any(|w| w
                .message
                .contains("both the 'cooling_setpoint' schedule column")),
            "a supplied profile beside the column is an overlap the caller must see: {warnings:?}"
        );
    }

    /// A one-sided `Ideal HVAC` with no schedule column stays untouched and
    /// is never implicated by the missing-setpoint invariant: the class only
    /// takes the explicit column in this resolver, not the standard classes'
    /// HPXML/default tiers.
    #[test]
    fn one_sided_ideal_hvac_without_a_column_keeps_its_sources_and_emits_no_warning() {
        let mut schedule = make_schedule(24);
        let mut specs = vec![make_ideal_hvac_spec(HvacSetpointConfig {
            heating_setpoint_c: Some(20.0),
            heating_setpoint_source: Some(flat_profile_setpoint_source(20.0)),
            ..HvacSetpointConfig::default()
        })];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("injection succeeds without a column for a one-sided Ideal HVAC");

        let data = typed_data_of_spec(&specs[0]);
        assert!(
            matches!(
                find_setpoint_in_json(data, "heating_setpoint_source").and_then(|v| {
                    serde_json::from_value::<hares_types::ScheduleSourceConfig>(v.clone()).ok()
                }),
                Some(hares_types::ScheduleSourceConfig::DailyProfile { .. })
            ),
            "Ideal HVAC's existing heating profile stays when no column exists"
        );
        assert!(
            find_setpoint_in_json(data, "cooling_setpoint_source").is_none(),
            "no cooling tier is injected for a one-sided Ideal HVAC"
        );
        assert!(
            super::check_hvac_setpoint_invariants(&specs).is_empty(),
            "a one-sided Ideal HVAC must emit no missing-source invariant warning"
        );
    }

    /// The `Ideal HVAC` column passes the same plausibility gate as the
    /// standard heating classes: a Celsius-written value outside the band
    /// fails the construction naming the column.
    #[test]
    fn ideal_hvac_rejects_an_implausible_heating_setpoint_column() {
        let mut schedule = make_schedule_with_column("heating_setpoint", &[500.0, 500.0]);
        let mut specs = vec![make_ideal_hvac_spec(HvacSetpointConfig::default())];
        let err = inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect_err("an implausible heating setpoint column must fail");
        assert!(
            err.to_string().contains("heating_setpoint"),
            "the error names the column: {err}"
        );
    }

    /// Replacing a standard heater's resolver-seeded daily profile with a
    /// CSV column clears the profile's hour-0 companion constant, matching
    /// the Ideal HVAC path through the same `set_typed_setpoint_source`.
    #[test]
    fn heater_column_replacing_a_daily_profile_clears_the_companion_constant() {
        use hares_equipment::hvac::heat_pump_config::{HeatPumpCommonConfig, HeatPumpHeaterConfig};

        let mut schedule = make_schedule_with_column("heating_setpoint", &[20.0, 19.5]);
        let mut specs = vec![make_typed_spec(
            "ASHP Heater",
            "ASHP Heater",
            HeatPumpHeaterConfig {
                common: HeatPumpCommonConfig {
                    zone_id: Some(1),
                    setpoint: HvacSetpointConfig {
                        heating_setpoint_c: Some(20.0),
                        heating_setpoint_source: Some(flat_profile_setpoint_source(20.0)),
                        ..HvacSetpointConfig::default()
                    },
                    ..HeatPumpCommonConfig::default()
                },
                ..HeatPumpHeaterConfig::default()
            },
        )];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("the heater consumes the heating setpoint column");

        let data = typed_data_of_spec(&specs[0]);
        assert!(
            find_setpoint_in_json(data, "heating_setpoint_c").is_none(),
            "the daily profile's companion constant must be cleared when the column replaces it"
        );
        let source: hares_types::ScheduleSourceConfig = serde_json::from_value(
            find_setpoint_in_json(data, "heating_setpoint_source")
                .cloned()
                .expect("heating_setpoint_source must be injected"),
        )
        .expect("source must deserialize");
        assert_eq!(
            source,
            hares_types::ScheduleSourceConfig::ColumnRef {
                col_idx: 0,
                boundary: BoundaryPolicy::Clamp,
            }
        );
    }

    #[test]
    fn setpoint_column_without_typed_config_is_an_error() {
        let mut spec = make_spec("Gas Furnace", 100.0);
        let err = super::set_typed_setpoint_source(&mut spec, "heating", 0)
            .expect_err("a spec with no typed config cannot hold the source");
        assert!(
            err.to_string().contains("Gas Furnace") && err.to_string().contains("no typed config"),
            "the error names the equipment and the case: {err}"
        );
    }

    #[test]
    fn setpoint_column_with_raw_payload_is_an_error() {
        let mut spec = make_spec("Gas Furnace", 100.0);
        spec.typed_config = Some(hares_equipment::EquipmentConfig::with_payload(
            "Gas Furnace".to_string(),
            "Gas Furnace".to_string(),
            hares_equipment::ConfigPayload::Raw {
                data: std::collections::HashMap::new(),
            },
        ));
        let err = super::set_typed_setpoint_source(&mut spec, "heating", 0)
            .expect_err("a raw payload cannot hold the source");
        assert!(
            err.to_string().contains("Gas Furnace")
                && err.to_string().contains("not a typed config"),
            "the error names the equipment and the case: {err}"
        );
    }

    #[test]
    fn setpoint_column_with_non_object_payload_data_is_an_error() {
        let mut spec = make_spec("Gas Furnace", 100.0);
        let mut typed = hares_equipment::EquipmentConfig::with_payload(
            "Gas Furnace".to_string(),
            "Gas Furnace".to_string(),
            hares_equipment::ConfigPayload::Raw {
                data: std::collections::HashMap::new(),
            },
        );
        typed.payload = hares_equipment::ConfigPayload::Typed {
            type_name: "Gas Furnace".to_string(),
            version: 1,
            data: serde_json::Value::Bool(false),
        };
        spec.typed_config = Some(typed);
        let err = super::set_typed_setpoint_source(&mut spec, "heating", 0)
            .expect_err("a non-object payload cannot hold the source");
        assert!(
            err.to_string().contains("Gas Furnace")
                && err.to_string().contains("not a JSON object"),
            "the error names the equipment and the case: {err}"
        );
    }

    fn make_water_heater_spec(name: &str, avg_water_draw_l_per_day: f64) -> EquipmentSpec {
        let typed_config = match name {
            "Electric Resistance Water Heater" => EquipmentConfig::from_typed(
                "electric".to_string(),
                "Electric Resistance Water Heater".to_string(),
                ElectricResistanceWaterHeaterConfig {
                    equipment_id: None,
                    zone_id: None,
                    loop_id: None,
                    tank_volume_m3: Some(0.19),
                    tank_height_m: Some(1.4),
                    energy_factor: Some(0.92),
                    uniform_energy_factor: Some(0.94),
                    heating_capacity_w: Some(4_500.0),
                    ua_w_per_k: Some(3.0),
                    setpoint_c: Some(51.67),
                    deadband_c: None,
                    max_tank_temp_c: None,
                    initial_tank_temp_c: None,
                    tank_nodes: None,
                    avg_water_draw_l_per_day: Some(avg_water_draw_l_per_day),
                    draw_flow_rate_kg_s: None,
                    draw_flow_rate_source: None,
                    mains_temp_c_source: None,
                    appliance_draw_flow_rate_source: None,
                    performance_adjustment: Some(0.95),
                    zone_type: Some("conditioned".to_string()),
                    first_hour_rating_m3: Some(0.20),
                    element_power_w: Some(4_500.0),
                    element_priority_mode: None,
                    max_setpoint_ramp_rate_c_per_min: None,
                    max_combined_power_w: None,
                    jacket_r_value_m2_k_w: None,
                    fixture_delivery_temp_c: None,
                    hot_draw_temp_c: None,
                    branch_circuit: None,
                },
            ),
            "Gas Water Heater" => EquipmentConfig::from_typed(
                "gas".to_string(),
                "Gas Water Heater".to_string(),
                GasWaterHeaterConfig {
                    fan_power_w: None,
                    equipment_id: None,
                    zone_id: None,
                    loop_id: None,
                    fuel_type: FuelType::Gas,
                    tank_volume_m3: Some(0.19),
                    tank_height_m: Some(1.4),
                    energy_factor: Some(0.82),
                    uniform_energy_factor: Some(0.84),
                    heating_capacity_w: Some(11_000.0),
                    ua_w_per_k: Some(3.0),
                    setpoint_c: Some(51.67),
                    deadband_c: None,
                    max_tank_temp_c: None,
                    initial_tank_temp_c: None,
                    tank_nodes: None,
                    avg_water_draw_l_per_day: Some(avg_water_draw_l_per_day),
                    draw_flow_rate_kg_s: None,
                    draw_flow_rate_source: None,
                    mains_temp_c_source: None,
                    appliance_draw_flow_rate_source: None,
                    pilot_power_w: Some(5.0),
                    flue_loss_fraction: Some(0.12),
                    skin_loss_fraction: None,
                    ignition_type: None,
                    performance_adjustment: Some(0.92),
                    zone_type: Some("conditioned".to_string()),
                    first_hour_rating_m3: Some(0.20),
                    jacket_r_value_m2_k_w: None,
                    conversion_efficiency: None,
                    fixture_delivery_temp_c: None,
                    hot_draw_temp_c: None,
                    pilot_fraction_to_tank: None,
                },
            ),
            "Heat Pump Water Heater" => EquipmentConfig::from_typed(
                "hpwh".to_string(),
                "Heat Pump Water Heater".to_string(),
                HeatPumpWaterHeaterConfig {
                    draw_flow_rate_source: None,
                    mains_temp_c_source: None,
                    equipment_id: None,
                    zone_id: None,
                    loop_id: None,
                    tank_volume_m3: Some(0.24),
                    tank_height_m: Some(1.5),
                    cop: Some(3.5),
                    backup_element_power_w: Some(4_500.0),
                    ua_w_per_k: Some(2.5),
                    setpoint_c: Some(51.67),
                    deadband_c: None,
                    max_tank_temp_c: None,
                    initial_tank_temp_c: None,
                    tank_nodes: None,
                    tempering_valve_setpoint_c: Some(51.67),
                    avg_water_draw_l_per_day: Some(avg_water_draw_l_per_day),
                    draw_flow_rate_kg_s: None,
                    appliance_draw_flow_rate_source: None,
                    compressor_power_w: None,
                    backup_enable_offset_c: None,
                    min_ambient_temp_c: None,
                    max_ambient_temp_c: None,
                    min_on_time_s: None,
                    min_off_time_s: None,
                    hp_only_mode: None,
                    element_hp_control_mode: None,
                    fan_power_w: None,
                    parasitic_power_w: None,
                    backup_efficiency: None,
                    shr: None,
                    lost_heat_fraction: None,
                    wall_heat_fraction: None,
                    capacity_biquadratic_coeffs: None,
                    cop_biquadratic_coeffs: None,
                    cop_curve_is_normalized: None,
                    performance_adjustment: Some(0.92),
                    zone_type: Some("conditioned".to_string()),
                    first_hour_rating_m3: Some(0.20),
                    jacket_r_value_m2_k_w: None,
                    fixture_delivery_temp_c: None,
                    low_power_hpwh: None,
                    uniform_energy_factor: None,
                },
            ),
            other => panic!("unsupported water heater type for schedule test: {other}"),
        }
        .unwrap();
        EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: name.to_string(),
            fuel_type: if name == "Gas Water Heater" {
                FuelType::Gas
            } else {
                FuelType::Electric
            },
            parameters: Map::new(),
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(typed_config),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    fn make_typed_tankless_spec(avg_water_draw_l_per_day: Option<f64>) -> EquipmentSpec {
        let typed_config = EquipmentConfig::from_typed(
            "tankless".to_string(),
            "Tankless Water Heater".to_string(),
            TanklessWaterHeaterConfig {
                equipment_id: None,
                zone_id: None,
                loop_id: None,
                fuel_type: FuelType::Electric,
                energy_factor: Some(1.0),
                uniform_energy_factor: None,
                heating_capacity_w: Some(20_000.0),
                setpoint_c: Some(60.0),
                parasitic_power_w: Some(0.0),
                performance_adjustment: Some(1.0),
                inlet_temp_c: Some(25.0),
                draw_flow_rate_kg_s: Some(0.10),
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                avg_water_draw_l_per_day,
                zone_type: None,
                min_flow_kg_s: None,
                min_flow_gpm: None,
                fixture_delivery_temp_c: None,
            },
        )
        .unwrap();
        EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "Tankless Water Heater".to_string(),
            fuel_type: FuelType::Electric,
            parameters: Map::new(),
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(typed_config),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    #[test]
    fn live_wet_appliance_reconciliation_aggregates_shared_and_in_unit_washers() {
        let mut schedule = make_schedule_with_column("hot_water_clothes_washer", &[0.0, 1.0]);
        let source = schedule.columns[0].clone();
        let derived_idx = schedule
            .append_derived_column_lazy(
                "appliance_draw_existing",
                ScheduleColumn::constant(0.0, source.len()),
                crate::ColumnAggregation::Mean,
            )
            .expect("derived column appends");
        let mut survivor = make_water_heater_spec("Electric Resistance Water Heater", 200.0);
        survivor
            .parameters
            .insert("fraction_dhw_load_served".to_string(), Value::from(0.25));
        super::set_typed_schedule_source(
            &mut survivor,
            "appliance_draw_flow_rate_source",
            derived_idx,
        );
        let csv_col_map = schedule
            .column_names
            .iter()
            .enumerate()
            .map(|(index, name)| (name.clone(), index))
            .collect();

        let mut shared_washer = make_spec("Clothes Washer", 0.0);
        shared_washer.parameters.extend([
            ("daily_hot_water_m3".to_string(), Value::from(0.04)),
            ("is_shared_appliance".to_string(), Value::from(true)),
            (
                "attached_hot_water_distribution".to_string(),
                Value::from(true),
            ),
        ]);
        let mut in_unit_washer = make_spec("Clothes Washer", 0.0);
        in_unit_washer.parameters.extend([
            ("instance_name".to_string(), Value::from("Second Washer")),
            ("daily_hot_water_m3".to_string(), Value::from(0.10)),
            ("is_shared_appliance".to_string(), Value::from(false)),
        ]);
        let washers = [shared_washer, in_unit_washer];

        let survivor_info = super::water_heater_schedule_info(&survivor);
        super::reconcile_live_water_heater_appliance_draws(
            std::slice::from_ref(&survivor_info),
            &washers,
            2,
            &csv_col_map,
            &mut schedule,
            1,
            None,
        )
        .expect("both washers reconcile into the surviving water heater");

        // Shared washer: 40 L / 2 systems = 20 L; in-unit washer: 100 L * 0.25
        // = 25 L; the surviving heater draws 45 L/day of washer volume.
        let rho_kg_per_l = hares_physics::water_density_kg_m3(51.67) / 1000.0;
        let scale = super::draw_profile_scale(0.5, 45.0, rho_kg_per_l)
            .expect("positive washer volume scales the shape");
        let expected_row1 = scale / 60.0;
        let actual_row1 = schedule.columns[derived_idx].get(1);
        assert!(
            (actual_row1 - expected_row1).abs() <= expected_row1.abs().max(1.0) * 1e-12,
            "mixed shared and in-unit washers must aggregate: expected={expected_row1}, actual={actual_row1}"
        );
    }

    #[test]
    fn assembly_wet_appliance_injection_aggregates_same_class_washers() {
        let mut schedule = make_schedule_with_column("hot_water_clothes_washer", &[0.0, 1.0]);
        schedule
            .add_column_shared(
                "clothes_washer",
                ScheduleColumn::constant(0.0, schedule.len()),
                crate::ColumnAggregation::Mean,
            )
            .expect("the washer power column is present");
        let shared_washer = |name: &str, daily_m3: f64| {
            let mut washer = make_spec("Clothes Washer", 0.0);
            washer.instance_name = Some(name.to_string());
            washer.parameters.extend([
                ("daily_hot_water_m3".to_string(), Value::from(daily_m3)),
                ("is_shared_appliance".to_string(), Value::from(true)),
                (
                    "attached_hot_water_distribution".to_string(),
                    Value::from(true),
                ),
            ]);
            washer
        };
        let mut specs = vec![
            make_water_heater_spec("Electric Resistance Water Heater", 200.0),
            shared_washer("First Washer", 0.04),
            shared_washer("Second Washer", 0.08),
        ];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("assembly injection aggregates both washers");

        let derived_idx =
            super::typed_schedule_column_index(&specs[0], "appliance_draw_flow_rate_source")
                .expect("the water heater receives an appliance draw column");
        // One shared system receives both volumes: 40 L + 80 L = 120 L/day.
        let rho_kg_per_l = hares_physics::water_density_kg_m3(51.67) / 1000.0;
        let scale = super::draw_profile_scale(0.5, 120.0, rho_kg_per_l)
            .expect("positive washer volume scales the shape");
        let expected_row1 = scale / 60.0;
        let actual_row1 = schedule.columns[derived_idx].get(1);
        assert!(
            (actual_row1 - expected_row1).abs() <= expected_row1.abs().max(1.0) * 1e-12,
            "assembly must aggregate both washers: expected={expected_row1}, actual={actual_row1}"
        );
    }

    #[test]
    fn live_wet_appliance_reconciliation_rejects_a_missing_survivor_source() {
        let mut schedule = make_schedule_with_column("hot_water_clothes_washer", &[0.0, 1.0]);
        let survivor = make_water_heater_spec("Electric Resistance Water Heater", 200.0);
        let mut washer = make_spec("Clothes Washer", 0.0);
        washer.parameters.extend([
            ("daily_hot_water_m3".to_string(), Value::from(0.04)),
            ("is_shared_appliance".to_string(), Value::from(true)),
            (
                "attached_hot_water_distribution".to_string(),
                Value::from(true),
            ),
        ]);
        let csv_col_map = schedule
            .column_names
            .iter()
            .enumerate()
            .map(|(index, name)| (name.clone(), index))
            .collect();

        let survivor_info = super::water_heater_schedule_info(&survivor);
        let err = super::reconcile_live_water_heater_appliance_draws(
            std::slice::from_ref(&survivor_info),
            std::slice::from_ref(&washer),
            1,
            &csv_col_map,
            &mut schedule,
            1,
            None,
        )
        .expect_err("a missing survivor source must not silently drop the added draw");
        assert!(
            err.to_string()
                .contains("no appliance_draw_flow_rate_source column"),
            "the refusal names the missing source: {err}"
        );
    }

    #[test]
    fn water_heaters_receive_draw_and_mains_schedule_columns() {
        let mut schedule = make_schedule_with_water_heater_columns(
            "hot_water_fixtures",
            &[0.2, 0.0],
            &[11.0, 12.0],
        );
        let mut specs = vec![
            make_water_heater_spec("Electric Resistance Water Heater", 200.0),
            make_water_heater_spec("Gas Water Heater", 200.0),
            make_water_heater_spec("Heat Pump Water Heater", 200.0),
            make_typed_tankless_spec(Some(200.0)),
        ];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        for spec in specs.iter().take(3) {
            let typed = spec
                .typed_config
                .as_ref()
                .expect("storage water heater should retain typed config");
            if spec.name == "Heat Pump Water Heater" {
                let cfg = typed
                    .typed::<HeatPumpWaterHeaterConfig>()
                    .expect("typed HPWH config should decode");
                assert!(
                    matches!(
                        cfg.draw_flow_rate_source,
                        Some(ScheduleSourceConfig::ColumnRef { col_idx, .. }) if col_idx >= 2
                    ),
                    "the heat pump water heater receives the fixture draw column like \
                     the storage water heaters"
                );
                assert!(
                    matches!(
                        cfg.mains_temp_c_source,
                        Some(ScheduleSourceConfig::ColumnRef { col_idx: 1, .. })
                    ),
                    "the heat pump water heater receives the mains temperature column like \
                     the storage water heaters"
                );
                assert_eq!(cfg.avg_water_draw_l_per_day, Some(200.0));
            } else if spec.name == "Electric Resistance Water Heater" {
                let cfg = typed
                    .typed::<ElectricResistanceWaterHeaterConfig>()
                    .expect("typed resistance config should decode");
                assert!(matches!(
                    cfg.draw_flow_rate_source,
                    Some(ScheduleSourceConfig::ColumnRef { col_idx, .. }) if col_idx >= 2
                ));
                assert!(matches!(
                    cfg.mains_temp_c_source,
                    Some(ScheduleSourceConfig::ColumnRef { col_idx: 1, .. })
                ));
            } else {
                let cfg = typed
                    .typed::<GasWaterHeaterConfig>()
                    .expect("typed gas water heater config should decode");
                assert!(matches!(
                    cfg.draw_flow_rate_source,
                    Some(ScheduleSourceConfig::ColumnRef { col_idx, .. }) if col_idx >= 2
                ));
                assert!(matches!(
                    cfg.mains_temp_c_source,
                    Some(ScheduleSourceConfig::ColumnRef { col_idx: 1, .. })
                ));
            }
        }

        let tankless = specs[3]
            .typed_config
            .as_ref()
            .expect("tankless should retain typed config");
        let tankless = tankless
            .typed::<TanklessWaterHeaterConfig>()
            .expect("typed tankless config should decode");
        assert!(
            matches!(
                tankless.draw_flow_rate_source,
                Some(ScheduleSourceConfig::ColumnRef { col_idx, .. }) if col_idx >= 2
            ),
            "tankless draw_flow_rate_source should point at derived schedule column"
        );
        assert!(
            matches!(
                tankless.mains_temp_c_source,
                Some(ScheduleSourceConfig::ColumnRef { col_idx: 1, .. })
            ),
            "tankless mains_temp_c_source should point at the mains schedule column"
        );
    }

    #[test]
    fn water_heater_draw_fractions_normalized_to_kg_s() {
        // Known fractions and avg_water_draw_l_per_day = 200, converted to
        // mass at the drawn water's density (the hot supply temperature,
        // the helper spec's 51.67 C setpoint with no hot draw temperature).
        // normalize_draw_profile formula returns kg/s:
        //   mean_fraction = mean(fractions)
        //   scale = (avg_daily_l * rho / 1440) / mean_fraction
        //   result_kg_s = fraction * scale / 60
        use hares_physics::water_density_kg_m3;

        let fractions = vec![0.04, 0.08, 0.02, 0.06];
        let avg_daily_l = 200.0;
        let mean_frac: f64 = fractions.iter().sum::<f64>() / fractions.len() as f64; // 0.05
        let rho_kg_per_l = water_density_kg_m3(51.67) / 1000.0;
        let scale = (avg_daily_l * rho_kg_per_l / 1440.0) / mean_frac;

        let mains = vec![12.0; 4];
        let mut schedule =
            make_schedule_with_water_heater_columns("hot_water_fixtures", &fractions, &mains);
        let mut specs = vec![make_water_heater_spec(
            "Electric Resistance Water Heater",
            avg_daily_l,
        )];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        let draw_col_idx = specs[0]
            .typed_config
            .as_ref()
            .and_then(|typed| typed.typed::<ElectricResistanceWaterHeaterConfig>().ok())
            .and_then(|cfg| cfg.draw_flow_rate_source)
            .and_then(|source| match source {
                ScheduleSourceConfig::ColumnRef { col_idx, .. } => Some(col_idx),
                _ => None,
            })
            .expect("typed draw_flow_rate_source must be present");

        let resolved = &schedule.columns[draw_col_idx];
        assert_eq!(resolved.len(), fractions.len());

        for (i, &frac) in fractions.iter().enumerate() {
            let expected_kg_s = frac * scale / 60.0;
            assert!(
                (resolved.get(i) - expected_kg_s).abs() < 1e-10,
                "timestep {i}: expected {expected_kg_s:.8e} kg/s, got {:.8e}",
                resolved.get(i)
            );
        }

        // Sanity: the 0.04 fraction should produce a small but non-zero SI mass flow.
        let expected_for_004 = 0.04 * scale / 60.0;
        assert!(
            expected_for_004 > 0.0,
            "expected meaningful SI mass flow, got {expected_for_004:.6e} kg/s"
        );
    }

    #[test]
    fn fixture_draw_converts_to_mass_at_the_hot_supply_temperature() {
        // One density convention for every L to kg conversion on the draw
        // paths: the drawn water's temperature, the water heater's hot
        // supply (its hot draw temperature here, 60 C), the same density
        // the wet-appliance columns convert at. 200 L/day at 60 C is
        // 200 x rho(60 C) kg/day, not 200 kg.
        use hares_physics::water_density_kg_m3;

        let fractions = vec![0.04, 0.08, 0.02, 0.06];
        let avg_daily_l = 200.0;
        let mains = vec![12.0; 4];
        let mut schedule =
            make_schedule_with_water_heater_columns("hot_water_fixtures", &fractions, &mains);
        let mut specs = vec![make_water_heater_spec(
            "Electric Resistance Water Heater",
            avg_daily_l,
        )];
        {
            let cfg = specs[0]
                .typed_config
                .as_ref()
                .expect("typed config")
                .typed::<ElectricResistanceWaterHeaterConfig>()
                .expect("resistance config decodes");
            let mut typed = cfg.clone();
            typed.hot_draw_temp_c = Some(60.0);
            specs[0].typed_config = Some(
                EquipmentConfig::from_typed(
                    "electric".to_string(),
                    "Electric Resistance Water Heater".to_string(),
                    typed,
                )
                .expect("typed config builds"),
            );
        }

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("injection succeeds");

        let draw_col_idx = specs[0]
            .typed_config
            .as_ref()
            .and_then(|typed| typed.typed::<ElectricResistanceWaterHeaterConfig>().ok())
            .and_then(|cfg| cfg.draw_flow_rate_source)
            .and_then(|source| match source {
                ScheduleSourceConfig::ColumnRef { col_idx, .. } => Some(col_idx),
                _ => None,
            })
            .expect("typed draw_flow_rate_source must be present");

        let mean_frac: f64 = fractions.iter().sum::<f64>() / fractions.len() as f64;
        let rho_kg_per_l = water_density_kg_m3(60.0) / 1000.0;
        let scale = (avg_daily_l * rho_kg_per_l / 1440.0) / mean_frac;
        let resolved = &schedule.columns[draw_col_idx];
        for (i, &frac) in fractions.iter().enumerate() {
            let expected_kg_s = frac * scale / 60.0;
            assert!(
                (resolved.get(i) - expected_kg_s).abs() < 1e-10,
                "timestep {i}: expected {expected_kg_s:.8e} kg/s at the hot supply density, got {:.8e}",
                resolved.get(i)
            );
        }
    }

    #[test]
    fn hot_supply_temperature_honors_the_gas_water_heater_config() {
        // The gas water heater's typed config carries the hot draw
        // temperature and the setpoint like the electric resistance one:
        // the drawn water's temperature is the hot draw temperature when
        // set, else the setpoint, else the reference default setpoint.
        let gas_config_at = |hot_draw_temp_c: Option<f64>, setpoint_c: Option<f64>| {
            let spec = make_water_heater_spec("Gas Water Heater", 200.0);
            let cfg = spec
                .typed_config
                .as_ref()
                .expect("typed config")
                .typed::<GasWaterHeaterConfig>()
                .expect("gas config decodes")
                .clone();
            let mut typed = cfg;
            typed.hot_draw_temp_c = hot_draw_temp_c;
            typed.setpoint_c = setpoint_c;
            let spec = EquipmentSpec {
                distribution_system_idref: None,
                typed_config: Some(
                    EquipmentConfig::from_typed(
                        "gas".to_string(),
                        "Gas Water Heater".to_string(),
                        typed,
                    )
                    .expect("typed config builds"),
                ),
                ..spec
            };
            super::water_heater_hot_supply_temp_c(&spec)
        };
        assert_eq!(gas_config_at(Some(60.0), Some(49.0)), 60.0);
        assert_eq!(gas_config_at(None, Some(49.0)), 49.0);
        assert_eq!(gas_config_at(None, None), super::DEFAULT_SUPPLY_TEMP_C);
    }

    #[test]
    fn tankless_without_avg_water_draw_returns_err() {
        let mut schedule = make_schedule_with_water_heater_columns(
            "hot_water_fixtures",
            &[0.2, 0.0],
            &[11.0, 12.0],
        );
        let mut specs = vec![make_typed_tankless_spec(None)];

        let result = inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        );
        assert!(result.is_err(), "expected Err, got Ok");
        let err = result.unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("requires typed avg_water_draw_l_per_day"),
            "expected error message about missing avg_water_draw_l_per_day, got: {err_msg}"
        );
    }

    // =======================================================================
    // Water heater draw normalization error propagation
    // =======================================================================

    #[test]
    fn storage_water_heater_without_draw_field_returns_err() {
        // Electric resistance water heater without avg_water_draw_l_per_day.
        let config = ElectricResistanceWaterHeaterConfig {
            equipment_id: None,
            zone_id: None,
            loop_id: None,
            tank_volume_m3: Some(0.19),
            tank_height_m: Some(1.4),
            energy_factor: None,
            uniform_energy_factor: None,
            heating_capacity_w: Some(4_500.0),
            ua_w_per_k: None,
            setpoint_c: Some(51.67),
            deadband_c: None,
            max_tank_temp_c: None,
            initial_tank_temp_c: None,
            tank_nodes: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: None,
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            element_power_w: None,
            max_setpoint_ramp_rate_c_per_min: None,
            element_priority_mode: None,
            jacket_r_value_m2_k_w: None,
            max_combined_power_w: None,
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            branch_circuit: None,
        };
        let typed_config = EquipmentConfig::from_typed(
            "electric".to_string(),
            "Electric Resistance Water Heater".to_string(),
            config,
        )
        .unwrap();
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "Electric Resistance Water Heater".to_string(),
            fuel_type: FuelType::Electric,
            parameters: Map::new(),
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(typed_config),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        };

        let mut schedule = make_schedule_with_water_heater_columns(
            "hot_water_fixtures",
            &[0.2, 0.0],
            &[11.0, 12.0],
        );
        let mut specs = vec![spec];

        let result = inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        );
        assert!(result.is_err(), "expected Err, got Ok");
        let err = result.unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("requires typed avg_water_draw_l_per_day"),
            "expected error message about missing avg_water_draw_l_per_day, got: {err_msg}"
        );
    }

    #[test]
    fn unsupported_water_heater_type_returns_err() {
        // An equipment spec whose name is in WATER_HEATER_EQUIPMENT but is
        // not handled by water_heater_avg_daily_draw_l triggers the 'other' arm.
        // Since all current entries are handled, test the defensive arm directly.
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "Fusion Water Heater".to_string(),
            fuel_type: FuelType::Electric,
            parameters: Map::new(),
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        };

        let result = super::water_heater_avg_daily_draw_l(&spec);
        assert!(result.is_err(), "expected Err for unsupported type, got Ok");
        let err = result.unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("unsupported water heater type"),
            "expected error message about unsupported water heater type, got: {err_msg}"
        );
    }

    #[test]
    fn valid_water_heater_with_draw_produces_correct_schedule_columns() {
        let mut schedule = make_schedule_with_water_heater_columns(
            "hot_water_fixtures",
            &[0.2, 0.0],
            &[11.0, 12.0],
        );
        let mut specs = vec![make_water_heater_spec(
            "Electric Resistance Water Heater",
            200.0,
        )];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        let typed = specs[0]
            .typed_config
            .as_ref()
            .expect("spec should retain typed config");
        let cfg = typed
            .typed::<ElectricResistanceWaterHeaterConfig>()
            .expect("typed config should decode");
        assert!(
            matches!(
                cfg.draw_flow_rate_source,
                Some(ScheduleSourceConfig::ColumnRef { .. })
            ),
            "valid water heater should receive draw_flow_rate_source ColumnRef"
        );
        assert!(
            matches!(
                cfg.mains_temp_c_source,
                Some(ScheduleSourceConfig::ColumnRef { .. })
            ),
            "valid water heater should receive mains_temp_c_source ColumnRef"
        );
    }

    // =======================================================================
    // Quantitative: determine_max_w with both electric and gas annual energy
    // =======================================================================

    #[test]
    fn determine_max_w_electric_plus_gas_therms() {
        let annual_electric_kwh = 44.0;
        let annual_gas_therms = 153.0;
        let fractions = [0.2, 1.0, 0.4];
        let mean_fraction: f64 = fractions.iter().sum::<f64>() / fractions.len() as f64;

        let mut parameters = Map::new();
        parameters.insert(
            "annual_electric_j".to_string(),
            Value::from(annual_electric_kwh * 3.6e6),
        );
        parameters.insert(
            "annual_gas_j".to_string(),
            Value::from(
                uom::si::f64::Energy::new::<hares_types::si_units::energy::therm>(
                    annual_gas_therms,
                )
                .get::<uom::si::energy::joule>(),
            ),
        );
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "Gas Dryer".to_string(),
            fuel_type: FuelType::Gas,
            parameters,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        };

        let result = determine_max_w(&spec, mean_fraction);
        assert!(result.is_some(), "determine_max_w must return Some");

        let annual_gas_j = annual_gas_therms
            * uom::si::f64::Energy::new::<hares_types::si_units::energy::therm>(1.0)
                .get::<uom::si::energy::joule>();
        let expected_w = (annual_electric_kwh * 3.6e6 + annual_gas_j)
            / hares_physics::constants::SECONDS_PER_YEAR
            / mean_fraction;
        let actual = result.unwrap();

        assert!(
            (actual - expected_w).abs() < 1e-6,
            "expected {expected_w:.6}, got {actual:.6}"
        );
    }

    // ── HPXML fuel scheduled-load gas_schedule_source routing ──

    /// The declared gas peak [W] for a gas carrier at the given mean fraction.
    fn expected_gas_max_w(annual_gas_j: f64, mean_fraction: f64) -> f64 {
        (annual_gas_j / hares_physics::constants::SECONDS_PER_YEAR) / mean_fraction
    }

    fn assert_series_approx(got: &ScheduleColumn, want: &[f64], context: &str) {
        assert_eq!(got.len(), want.len(), "{context}: length mismatch");
        for (i, (g, w)) in got.iter().zip(want.iter()).enumerate() {
            let tol = 1e-9 * w.abs().max(1.0);
            assert!(
                (g - w).abs() <= tol,
                "{context}: index {i}: got {g}, want {w}"
            );
        }
    }

    #[test]
    fn gas_only_load_routes_onto_gas_schedule_source_on_the_column_tier() {
        let annual_gas_j = 100.0 * 3.6e6;
        let fractions = [0.2, 1.0, 0.4];
        let mean_fraction: f64 = fractions.iter().sum::<f64>() / fractions.len() as f64;
        let mut schedule = make_schedule_with_column("fuel_loads_grill", &fractions);
        let mut specs = vec![make_fuel_spec("Gas Grill", None, Some(annual_gas_j))];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("a gas-only load on a CSV column must inject");

        let spec = &specs[0];
        assert_eq!(
            spec.parameters
                .get("power_schedule_source")
                .and_then(Value::as_str),
            Some("constant"),
            "a gas-only load draws no electric power"
        );
        assert_eq!(
            spec.parameters
                .get("power_constant_w")
                .and_then(Value::as_f64),
            Some(0.0)
        );
        assert!(
            !spec.parameters.contains_key("power_schedule_col"),
            "a gas-only load must not wire an electric column"
        );
        assert_eq!(
            spec.parameters
                .get("gas_schedule_source")
                .and_then(Value::as_str),
            Some("column")
        );
        let gas_col = spec
            .parameters
            .get("gas_schedule_col")
            .and_then(Value::as_u64)
            .expect("gas_schedule_col") as usize;
        assert_eq!(schedule.column_names[gas_col], "gas_schedule_w_gas_grill");
        let gas_max_w = expected_gas_max_w(annual_gas_j, mean_fraction);
        let want: Vec<f64> = fractions.iter().map(|f| f * gas_max_w).collect();
        assert_series_approx(&schedule.columns[gas_col], &want, "derived gas column");
    }

    #[test]
    fn gas_only_load_routes_onto_gas_schedule_source_on_the_profile_tier() {
        let annual_gas_j = 100.0 * 3.6e6;
        let mut spec = make_fuel_spec("Gas Fireplace", None, Some(annual_gas_j));
        for key in ["weekday_schedule_fractions", "weekend_schedule_fractions"] {
            spec.parameters.insert(
                key.to_string(),
                Value::Array((0..24).map(|_| Value::from(1.0)).collect()),
            );
        }
        let mut schedule = make_schedule(24);
        let mut specs = vec![spec];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("a gas-only load on the HPXML profile tier must inject");

        let spec = &specs[0];
        assert_eq!(
            spec.parameters
                .get("power_schedule_source")
                .and_then(Value::as_str),
            Some("constant")
        );
        assert_eq!(
            spec.parameters
                .get("power_constant_w")
                .and_then(Value::as_f64),
            Some(0.0)
        );
        assert_eq!(
            spec.parameters
                .get("gas_schedule_source")
                .and_then(Value::as_str),
            Some("daily_profile")
        );
        let gas_max_w = spec
            .parameters
            .get("gas_profile_max_w")
            .and_then(Value::as_f64)
            .expect("gas_profile_max_w");
        let want = annual_gas_j / hares_physics::constants::SECONDS_PER_YEAR;
        assert!(
            (gas_max_w - want).abs() <= 1e-9 * want.abs(),
            "flat fractions give gas_profile_max_w = annual_gas_j / year, got {gas_max_w}"
        );
        assert_eq!(
            spec.parameters
                .get("gas_profile_weekday")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(24)
        );
    }

    #[test]
    fn declared_zero_gas_load_still_routes_onto_gas_schedule_source() {
        let mut schedule = make_schedule_with_column("fuel_loads_lighting", &[0.2, 1.0, 0.4]);
        let mut specs = vec![make_fuel_spec("Gas Lighting", None, Some(0.0))];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("a declared zero gas load must still inject its gas source");

        let spec = &specs[0];
        assert_eq!(
            spec.parameters
                .get("power_schedule_source")
                .and_then(Value::as_str),
            Some("constant")
        );
        assert_eq!(
            spec.parameters
                .get("power_constant_w")
                .and_then(Value::as_f64),
            Some(0.0)
        );
        assert_eq!(
            spec.parameters
                .get("gas_schedule_source")
                .and_then(Value::as_str),
            Some("column")
        );
        let gas_col = spec
            .parameters
            .get("gas_schedule_col")
            .and_then(Value::as_u64)
            .expect("gas_schedule_col") as usize;
        assert!(
            schedule.columns[gas_col].iter().all(|v| v == 0.0),
            "a declared zero gas load derives an all-zero gas column"
        );
    }

    #[test]
    fn dual_fuel_load_injects_both_carriers() {
        let annual_electric_j = 44.0 * 3.6e6;
        let annual_gas_j = 153.0 * 3.6e6;
        let fractions = [0.2, 1.0, 0.4];
        let mean_fraction: f64 = fractions.iter().sum::<f64>() / fractions.len() as f64;
        let mut schedule = make_schedule_with_column("pool_heater", &fractions);
        let mut specs = vec![make_fuel_spec(
            "Pool Heater",
            Some(annual_electric_j),
            Some(annual_gas_j),
        )];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("a dual-fuel load must inject both carriers");

        let spec = &specs[0];
        assert_eq!(
            spec.parameters
                .get("power_schedule_source")
                .and_then(Value::as_str),
            Some("column")
        );
        assert_eq!(
            spec.parameters
                .get("gas_schedule_source")
                .and_then(Value::as_str),
            Some("column")
        );
        let power_col = spec
            .parameters
            .get("power_schedule_col")
            .and_then(Value::as_u64)
            .expect("power_schedule_col") as usize;
        let power_max_w =
            annual_electric_j / hares_physics::constants::SECONDS_PER_YEAR / mean_fraction;
        let want_power: Vec<f64> = fractions.iter().map(|f| f * power_max_w).collect();
        assert_series_approx(
            &schedule.columns[power_col],
            &want_power,
            "derived power column",
        );
        let gas_col = spec
            .parameters
            .get("gas_schedule_col")
            .and_then(Value::as_u64)
            .expect("gas_schedule_col") as usize;
        let gas_max_w = expected_gas_max_w(annual_gas_j, mean_fraction);
        let want_gas: Vec<f64> = fractions.iter().map(|f| f * gas_max_w).collect();
        assert_series_approx(&schedule.columns[gas_col], &want_gas, "derived gas column");
    }

    #[test]
    fn dual_fuel_load_injects_both_carriers_on_the_profile_tier() {
        let annual_electric_j = 44.0 * 3.6e6;
        let annual_gas_j = 153.0 * 3.6e6;
        let mut spec = make_fuel_spec("Pool Heater", Some(annual_electric_j), Some(annual_gas_j));
        for key in ["weekday_schedule_fractions", "weekend_schedule_fractions"] {
            spec.parameters.insert(
                key.to_string(),
                Value::Array((0..24).map(|_| Value::from(1.0)).collect()),
            );
        }
        let mut schedule = make_schedule(24);
        let mut specs = vec![spec];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("a dual-fuel load on the profile tier must inject both carriers");

        let spec = &specs[0];
        assert_eq!(
            spec.parameters
                .get("power_schedule_source")
                .and_then(Value::as_str),
            Some("daily_profile")
        );
        assert_eq!(
            spec.parameters
                .get("gas_schedule_source")
                .and_then(Value::as_str),
            Some("daily_profile")
        );
        let seconds_per_year = hares_physics::constants::SECONDS_PER_YEAR;
        let power_max_w = spec
            .parameters
            .get("power_profile_max_w")
            .and_then(Value::as_f64)
            .expect("power_profile_max_w");
        let gas_max_w = spec
            .parameters
            .get("gas_profile_max_w")
            .and_then(Value::as_f64)
            .expect("gas_profile_max_w");
        assert!(
            (power_max_w - annual_electric_j / seconds_per_year).abs() <= 1e-9 * power_max_w.abs(),
            "flat fractions give power_profile_max_w = annual_electric_j / year"
        );
        assert!(
            (gas_max_w - annual_gas_j / seconds_per_year).abs() <= 1e-9 * gas_max_w.abs(),
            "flat fractions give gas_profile_max_w = annual_gas_j / year"
        );
    }

    #[test]
    fn dual_fuel_with_zero_electric_falls_back_to_constant_power() {
        let mut schedule = make_schedule_with_column("pool_heater", &[0.2, 1.0, 0.4]);
        let mut specs = vec![make_fuel_spec(
            "Pool Heater",
            Some(0.0),
            Some(100.0 * 3.6e6),
        )];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("a dual-fuel load with no electric peak must still inject");

        let spec = &specs[0];
        assert_eq!(
            spec.parameters
                .get("power_schedule_source")
                .and_then(Value::as_str),
            Some("constant"),
            "a zero electric peak falls back to a constant-zero electric source"
        );
        assert_eq!(
            spec.parameters
                .get("power_constant_w")
                .and_then(Value::as_f64),
            Some(0.0)
        );
        assert_eq!(
            spec.parameters
                .get("gas_schedule_source")
                .and_then(Value::as_str),
            Some("column")
        );
    }

    #[test]
    fn electric_only_load_does_not_route_onto_gas_schedule_source() {
        let mut schedule = make_schedule_with_column("lighting_interior", &[0.2, 1.0, 0.4]);
        let mut specs = vec![make_spec("Indoor Lighting", 100.0)];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("an electric-only load injects its electric source");

        let spec = &specs[0];
        assert_eq!(
            spec.parameters
                .get("power_schedule_source")
                .and_then(Value::as_str),
            Some("column")
        );
        let power_col = spec
            .parameters
            .get("power_schedule_col")
            .and_then(Value::as_u64)
            .expect("power_schedule_col") as usize;
        assert_eq!(
            schedule.column_names[power_col],
            "power_schedule_w_indoor_lighting"
        );
        assert!(
            !spec.parameters.contains_key("gas_schedule_source"),
            "an electric-only load must not wire a gas source"
        );
        assert!(!spec.parameters.contains_key("gas_profile_max_w"));
    }

    #[test]
    fn power_schedule_short_circuits_when_any_carrier_source_key_is_present() {
        for (key, value) in [
            ("power_schedule_source", Value::from("constant")),
            ("power_profile_max_w", Value::from(0.0)),
            ("power_constant_w", Value::from(0.0)),
            ("gas_schedule_source", Value::from("constant")),
            ("gas_profile_max_w", Value::from(0.0)),
            ("gas_constant_w", Value::from(0.0)),
        ] {
            let mut spec = make_fuel_spec("Gas Grill", None, Some(100.0 * 3.6e6));
            spec.parameters.insert(key.to_string(), value);
            let original_parameters = spec.parameters.clone();
            let mut schedule = make_schedule_with_column("fuel_loads_grill", &[0.2, 1.0, 0.4]);
            let original_columns = schedule.columns.len();
            let mut specs = vec![spec];

            inject_schedule_into_specs(
                &mut specs,
                &mut schedule,
                None,
                &DefaultsStore::empty(),
                &mut Vec::new(),
            )
            .expect("a pre-wired carrier source must be left alone");

            assert_eq!(
                specs[0].parameters, original_parameters,
                "{key}: injection changed the pre-wired spec"
            );
            assert_eq!(
                schedule.columns.len(),
                original_columns,
                "{key}: injection appended a derived column"
            );
        }
    }

    // ── Helper: produce a defaults CSV that includes setpoint profiles ──

    fn write_defaults_csv_with_setpoints(path: &std::path::Path) {
        let mut csv = String::from("Category,Name,OCHRE Name,OCHRE Element,Values\n");
        // Power profile (so existing tests can also use this)
        csv.push_str(
            "Schedules,Lighting,Indoor Lighting,weekday_fractions,\"0.2,0.2,0.2,0.2,0.2,0.2,0.3,0.5,0.8,1.0,1.0,0.9,0.8,0.7,0.7,0.8,0.9,1.0,0.9,0.8,0.7,0.5,0.3,0.2\"\n",
        );
        csv.push_str(
            "Schedules,Lighting,Indoor Lighting,weekend_fractions,\"0.3,0.3,0.3,0.3,0.3,0.3,0.4,0.6,0.9,1.1,1.1,1.0,0.9,0.8,0.8,0.9,1.0,1.1,1.0,0.9,0.8,0.6,0.4,0.3\"\n",
        );
        csv.push_str(
            "Schedules,Lighting,Indoor Lighting,month_multipliers,\"0.8,0.8,0.9,1.0,1.0,1.0,1.1,1.1,1.0,0.9,0.8,0.8\"\n",
        );
        // Setpoint profiles: 1.0 fractions × month multipliers (the
        // temperature value is carried as max_value in the Rust code).
        for (col0, ochre_name) in [
            ("heating_setpoint", "HVAC Heating"),
            ("cooling_setpoint", "HVAC Cooling"),
        ] {
            csv.push_str(&format!(
                "{col0},WeekdayScheduleFractions,{ochre_name},weekday_fractions,\"1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0\"\n",
            ));
            csv.push_str(&format!(
                "{col0},WeekendScheduleFractions,{ochre_name},weekend_fractions,\"1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0\"\n",
            ));
            csv.push_str(&format!(
                "{col0},MonthlyScheduleMultipliers,{ochre_name},month_multipliers,\"1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0\"\n",
            ));
        }
        std::fs::write(path.join("Default Schedule Parameters.csv"), csv)
            .expect("write defaults csv with setpoints");
    }

    /// A second row for the same profile and element is an error naming
    /// both lines, never a silent override by the later row, for both LF and
    /// CRLF files.
    #[test]
    fn load_default_profiles_rejects_a_duplicate_profile_row() {
        let dir = tempdir().expect("create temp dir");
        write_defaults_csv_with_setpoints(dir.path());
        let path = dir.path().join("Default Schedule Parameters.csv");
        let base = std::fs::read_to_string(&path).expect("read the written csv");
        let content = format!(
            "{base}Schedules,Lighting,Indoor Lighting,month_multipliers,\"1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0\"\n"
        );

        for terminator in ["\n", "\r\n"] {
            std::fs::write(&path, content.replace('\n', terminator)).expect("rewrite the csv");
            let err = super::load_default_profiles(dir.path())
                .expect_err("a duplicate profile row must not override the first");
            let msg = err.to_string();
            assert!(
                msg.contains("Indoor Lighting")
                    && msg.contains("month_multipliers")
                    && msg.contains("line 4")
                    && msg.contains("line 11"),
                "terminator {terminator:?}: the error names the profile, the element and both \
                 lines, got: {msg}"
            );
        }
    }

    // ── Default-profile CSV record handling (RFC 4180 constructs) ──

    /// A profiles CSV header plus one complete Indoor Lighting profile.
    fn minimal_profiles_csv() -> String {
        let weekday = ["0.5"; 24].join(",");
        let weekend = ["0.25"; 24].join(",");
        let months = ["1.0"; 12].join(",");
        format!(
            "Category,Name,OCHRE Name,OCHRE Element,Values,Data Source\n\
             Schedules,Lighting,Indoor Lighting,weekday_fractions,\"{weekday}\"\n\
             Schedules,Lighting,Indoor Lighting,weekend_fractions,\"{weekend}\"\n\
             Schedules,Lighting,Indoor Lighting,month_multipliers,\"{months}\"\n"
        )
    }

    fn parsed_lighting_profile(content: &str) -> super::DefaultScheduleProfile {
        super::parse_default_profiles_str(content, std::path::Path::new("profiles.csv"))
            .expect("the profiles CSV must parse")
            .get("Indoor Lighting")
            .expect("the Indoor Lighting profile must be loaded")
            .clone()
    }

    /// A leading UTF-8 BOM is stripped before parsing, so a BOM-prefixed
    /// profiles file parses like the same bytes without it (`str::trim`
    /// does not remove U+FEFF).
    #[test]
    fn profiles_csv_accepts_a_leading_utf8_bom() {
        let plain = minimal_profiles_csv();
        let bommed = format!("\u{FEFF}{plain}");
        assert_eq!(
            parsed_lighting_profile(&bommed),
            parsed_lighting_profile(&plain),
            "a BOM-prefixed profiles file must parse to the same profiles"
        );
    }

    /// CRLF line endings parse like LF: a Windows-authored profiles file
    /// must not leave a trailing carriage return on its last field.
    #[test]
    fn profiles_csv_accepts_crlf_line_endings() {
        let content = minimal_profiles_csv().replace('\n', "\r\n");
        let profile = parsed_lighting_profile(&content);
        assert_eq!(profile.weekday_fractions, [0.5; 24]);
        assert_eq!(profile.month_multipliers, [1.0; 12]);
    }

    /// Blank (and whitespace-only) lines between records are skipped, not
    /// read as one-field rows.
    #[test]
    fn profiles_csv_accepts_blank_lines_between_records() {
        let content = format!(
            "\n{}\n   \n",
            minimal_profiles_csv()
                .trim_end_matches('\n')
                .replace("\n", "\n\n")
        );
        let profile = parsed_lighting_profile(&content);
        assert_eq!(profile.weekend_fractions, [0.25; 24]);
    }

    /// Additional trailing metadata columns are ignored just as they are on
    /// data rows; validating the known header prefix must not narrow that
    /// existing replacement-file behaviour.
    #[test]
    fn profiles_csv_accepts_additional_trailing_columns() {
        let content = minimal_profiles_csv().replace('\n', ",extra\n");
        let profile = parsed_lighting_profile(&content);
        assert_eq!(profile.weekday_fractions, [0.5; 24]);
        assert_eq!(profile.month_multipliers, [1.0; 12]);
    }

    /// A doubled quote inside a quoted profile name parses as one literal
    /// quote (RFC 4180 escaping), never as a field terminator or two quotes
    /// in the name used to retrieve the profile.
    #[test]
    fn profiles_csv_accepts_doubled_quotes_in_a_field() {
        let content =
            minimal_profiles_csv().replace("Indoor Lighting", "\"Indoor \"\"Lighting\"\"\"");
        let profiles =
            super::parse_default_profiles_str(&content, std::path::Path::new("profiles.csv"))
                .expect("a profile name containing escaped quotes must parse");
        let profile = profiles
            .get("Indoor \"Lighting\"")
            .expect("the escaped quotes decode to one literal quote each");
        assert_eq!(profile.month_multipliers, [1.0; 12]);
        assert_eq!(profile.weekday_fractions, [0.5; 24]);
    }

    /// A quoted Data Source field spanning physical lines is one record,
    /// and the records after it still parse with their values intact: the
    /// multiline field must not swallow or shift the following rows.
    #[test]
    fn profiles_csv_accepts_a_multiline_quoted_data_source_field() {
        let weekday_field = format!("\"{}\"", ["0.5"; 24].join(","));
        let content = minimal_profiles_csv().replace(
            &weekday_field,
            &format!("{weekday_field},\"Table C.3(5),\ncited in the\n2010 protocol\""),
        );
        let profile = parsed_lighting_profile(&content);
        assert_eq!(profile.weekday_fractions, [0.5; 24]);
        assert_eq!(profile.weekend_fractions, [0.25; 24]);
        assert_eq!(profile.month_multipliers, [1.0; 12]);
    }

    /// A file with no records at all (empty or whitespace-only) fails
    /// closed naming the file, instead of parsing to an empty profile set
    /// that only surfaces later as per-name lookup errors.
    #[test]
    fn profiles_csv_rejects_a_file_with_no_records() {
        for content in ["", "\n   \n"] {
            let err =
                super::parse_default_profiles_str(content, std::path::Path::new("profiles.csv"))
                    .expect_err("a profiles file with no records must fail closed");
            let msg = err.to_string();
            assert!(
                msg.contains("profiles.csv") && msg.contains("empty"),
                "the error must name the file and the missing records, got: {msg}"
            );
        }
    }

    /// An unterminated quoted field in the header record fails closed,
    /// naming the file and the 1-based line, instead of silently closing
    /// the quote at end of input.
    #[test]
    fn profiles_csv_rejects_an_unterminated_quoted_field_in_the_header() {
        // The header's third field opens a quoted field that end of input
        // truncates: an unterminated header quote would swallow the rest of
        // the file, so there is no data row to lean on, the parse itself
        // must fail naming the header line.
        let content = "Category,Name,\"OCHRE Name,OCHRE Element,Values,Data Source";
        let err = super::parse_default_profiles_str(content, std::path::Path::new("profiles.csv"))
            .expect_err("an unterminated quoted field in the header must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains("profiles.csv")
                && msg.contains("unterminated quoted field")
                && msg.contains("line 1"),
            "the error must name the file and the header line, got: {msg}"
        );
    }

    /// A missing closing quote in the header must still fail when later
    /// records contain quoted values. Their quotes must not make the
    /// truncated header look like a valid multiline record and return the
    /// remaining profiles as though the input were valid.
    #[test]
    fn profiles_csv_rejects_an_unterminated_header_quote_before_data_rows() {
        for header_column in [
            "Category",
            "Name",
            "OCHRE Name",
            "OCHRE Element",
            "Values",
            "Data Source",
        ] {
            let mut content =
                minimal_profiles_csv().replacen(header_column, &format!("\"{header_column}"), 1);
            let first_data_row = content
                .find('\n')
                .map(|index| index + 1)
                .expect("the fixture has a header line");
            content.insert_str(
                first_data_row,
                "Schedules,Constant,N/A,ConstantScheduleCoefficients,\"0.1\"\n",
            );
            let err =
                super::parse_default_profiles_str(&content, std::path::Path::new("profiles.csv"))
                    .expect_err("an unterminated header quote before data rows must fail closed");
            let msg = err.to_string();
            assert!(
                msg.contains("profiles.csv")
                    && msg.contains("malformed CSV header")
                    && msg.contains("line 1"),
                "{header_column}: the error must name the file and header line, got: {msg}"
            );
        }
    }

    /// Additional header metadata is ignored, but an open quote there must
    /// not swallow a skipped row and launder the malformed header into a
    /// successful parse.
    #[test]
    fn profiles_csv_rejects_an_unterminated_quote_in_an_additional_header_column() {
        let content = minimal_profiles_csv().replacen(
            "Data Source\n",
            "Data Source,\"Metadata\n\
             Schedules,Constant,N/A,ConstantScheduleCoefficients,\"0.1\"\n",
            1,
        );
        let err = super::parse_default_profiles_str(&content, std::path::Path::new("profiles.csv"))
            .expect_err("an unterminated quote in any header column must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains("profiles.csv")
                && msg.contains("malformed CSV header")
                && msg.contains("line 1"),
            "the error must name the file and header line, got: {msg}"
        );
    }

    /// An unterminated quoted field in a data row fails closed, naming the
    /// file and the record's first 1-based line, instead of swallowing the
    /// remaining rows into the open quote.
    #[test]
    fn profiles_csv_rejects_an_unterminated_quoted_field_in_a_data_row() {
        // Truncate the last record's quoted values field mid-way: the
        // closing quote is gone and the record reaches end of input.
        let content = minimal_profiles_csv()
            .strip_suffix("\"\n")
            .expect("the fixture ends with a quoted values field")
            .to_string();
        let last_record_line = content.lines().count();
        let err = super::parse_default_profiles_str(&content, std::path::Path::new("profiles.csv"))
            .expect_err("an unterminated quoted field in a data row must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains("profiles.csv")
                && msg.contains("unterminated quoted field")
                && msg.contains(&format!("line {last_record_line}")),
            "the error must name the file and the truncated record's first line, got: {msg}"
        );
    }

    /// The migration preserves the row-boundary validations and their
    /// physical, 1-based source lines through the public content parser,
    /// for both LF and CRLF terminators. The final case puts the same defect
    /// behind a blank line, where the terminator remainder and the blank
    /// line are consumed by the next record's read, so a naive
    /// position-based line drifts wider than one.
    #[test]
    fn profiles_csv_row_validation_errors_keep_file_and_line_context() {
        let complete_profiles = minimal_profiles_csv();
        let mut short_row_lines: Vec<&str> = complete_profiles.lines().collect();
        short_row_lines[1] = "Schedules,Lighting,Indoor Lighting,weekday_fractions";
        let short_row = short_row_lines.join("\n");
        let non_numeric = minimal_profiles_csv().replacen("\"0.5,0.5", "\"0.5,nope", 1);
        let weekday_field = format!("\"{}\"", ["0.5"; 24].join(","));
        let wrong_count = minimal_profiles_csv().replacen(&weekday_field, "\"0.5\"", 1);
        let unknown_element =
            minimal_profiles_csv().replacen("weekday_fractions", "daily_fractions", 1);
        let non_numeric_after_blank = {
            let mut lines: Vec<&str> = non_numeric.lines().collect();
            lines.insert(1, "");
            lines.join("\n")
        };

        for terminator in ["\n", "\r\n"] {
            for (content, expected_line, expected) in [
                (&short_row, 2usize, "row has 4 fields"),
                (
                    &non_numeric,
                    2,
                    "value 'nope' does not parse as a finite number",
                ),
                (&wrong_count, 2, "1 values, expected 24"),
                (&unknown_element, 2, "unknown element 'daily_fractions'"),
                (
                    &non_numeric_after_blank,
                    3,
                    "value 'nope' does not parse as a finite number",
                ),
            ] {
                let content = content.replace('\n', terminator);
                let err = super::parse_default_profiles_str(
                    &content,
                    std::path::Path::new("profiles.csv"),
                )
                .expect_err("an invalid profile row must be rejected");
                assert!(
                    matches!(err, hares_types::HaresError::Io(_)),
                    "profile row errors remain I/O errors: {err}"
                );
                let msg = err.to_string();
                assert!(
                    msg.contains("profiles.csv")
                        && msg.contains(&format!("line {expected_line}"))
                        && msg.contains(expected),
                    "terminator {terminator:?}: the error must retain its file, line, and \
                     validation detail, got: {msg}"
                );
            }
        }
    }

    /// A profile with only some of its three required rows is rejected as
    /// incomplete rather than returned with zero-filled defaults.
    #[test]
    fn profiles_csv_rejects_a_profile_with_a_missing_element() {
        let content = minimal_profiles_csv()
            .lines()
            .enumerate()
            .filter_map(|(index, line)| (index != 1).then_some(line))
            .collect::<Vec<_>>()
            .join("\n");
        let err = super::parse_default_profiles_str(&content, std::path::Path::new("profiles.csv"))
            .expect_err("a profile without weekday fractions must be rejected");
        assert!(matches!(err, hares_types::HaresError::Io(_)));
        let msg = err.to_string();
        assert!(
            msg.contains("profiles.csv")
                && msg.contains("Indoor Lighting")
                && msg.contains("has no weekday_fractions row"),
            "the error must name the file, profile, and missing element, got: {msg}"
        );
    }

    // ── Setpoint default profile tests ──

    #[test]
    fn load_default_profiles_parses_hvac_heating_and_cooling_from_csv() {
        let dir = tempdir().expect("create temp dir");
        write_defaults_csv_with_setpoints(dir.path());

        let profiles =
            super::load_default_profiles(dir.path()).expect("the setpoints defaults CSV must load");

        let heat = profiles
            .get("HVAC Heating")
            .expect("HVAC Heating profile must be loaded");
        assert_eq!(heat.weekday_fractions, [1.0; 24]);
        assert_eq!(heat.weekend_fractions, [1.0; 24]);
        assert_eq!(heat.month_multipliers, [1.0; 12]);

        let cool = profiles
            .get("HVAC Cooling")
            .expect("HVAC Cooling profile must be loaded");
        assert_eq!(cool.weekday_fractions, [1.0; 24]);
        assert_eq!(cool.weekend_fractions, [1.0; 24]);
        assert_eq!(cool.month_multipliers, [1.0; 12]);
    }

    /// A unit whose HPXML and schedule carry no setpoint takes OS-HPXML's
    /// manual-thermostat default (68 °F heating, 78 °F cooling), recorded
    /// as a warning naming the unit.
    #[test]
    fn hvac_spec_without_setpoints_takes_the_os_hpxml_default_with_a_warning() {
        use hares_equipment::hvac::heat_pump_config::{
            HeatPumpCommonConfig, HeatPumpCoolerConfig, HeatPumpHeaterConfig,
        };

        let dir = tempdir().expect("create temp dir");
        write_defaults_csv_with_setpoints(dir.path());

        let mut schedule = make_schedule(24);
        let mut warnings = Vec::new();
        let mut specs = vec![
            make_typed_spec(
                "ASHP Heater",
                "ASHP Heater",
                HeatPumpHeaterConfig {
                    common: HeatPumpCommonConfig {
                        design_airflow_m3_s: None,
                        plf_cd: None,
                        speed_control_mode: None,
                        zone_id: Some(1),
                        setpoint: HvacSetpointConfig::default(),
                        ..HeatPumpCommonConfig::default()
                    },
                    ..HeatPumpHeaterConfig::default()
                },
            ),
            make_typed_spec(
                "ASHP Cooler",
                "ASHP Cooler",
                HeatPumpCoolerConfig {
                    reject_unknown_keys: hares_equipment::RejectUnknownKeys,
                    common: HeatPumpCommonConfig {
                        design_airflow_m3_s: None,
                        plf_cd: None,
                        speed_control_mode: None,
                        equipment_id: None,
                        zone_id: Some(1),
                        heating_capacity_w: None,
                        heating_eir: None,
                        stage_heating_capacities_w: None,
                        stage_heating_eirs: None,
                        backup_fuel: None,
                        backup_capacity_w: None,
                        backup_eir: None,
                        fraction_heating_load_served: None,
                        cooling_capacity_w: None,
                        cooling_eir: None,
                        stage_cooling_capacities_w: None,
                        stage_cooling_eirs: None,
                        fraction_cooling_load_served: None,
                        number_of_speeds: 1,
                        is_mini_split: false,
                        shr: None,
                        fan_power_w: None,
                        fan_power_w_per_cfm: None,
                        airflow_m3_s_per_w: None,
                        setpoint: HvacSetpointConfig::default(),
                        hysteresis_c: None,
                        duct: hares_equipment::DuctConfig::default(),
                        biquadratic_x1_min: None,
                        biquadratic_x1_max: None,
                        biquadratic_x2_min: None,
                        biquadratic_x2_max: None,
                        ff_min: None,
                        ff_max: None,
                        plf_min: None,
                        plf_max: None,
                        min_compressor_fraction: None,
                        eir_part_load_benefit: None,
                        er_stages: 1,
                        charge_defect_ratio: None,
                        ..Default::default()
                    },
                    stage_shrs: None,
                    crankcase_heater_w: None,
                    crankcase_heater_threshold_c: None,
                    min_oat_cooling_c: 10.0,
                    crankcase_capacity_curve_coeffs: None,
                },
            ),
        ];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&super::load_default_profiles(dir.path()).expect("the profiles load")),
            &DefaultsStore::empty(),
            &mut warnings,
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        // 68 °F and 78 °F, as constants: a flat DailyProfile.
        for (spec, key, expected_c) in [
            (&specs[0], "heating_setpoint_source", 20.0),
            (
                &specs[1],
                "cooling_setpoint_source",
                (78.0 - 32.0) * 5.0 / 9.0,
            ),
        ] {
            let source: hares_types::ScheduleSourceConfig = serde_json::from_value(
                find_setpoint_in_json(typed_data_of_spec(spec), key)
                    .cloned()
                    .unwrap_or_else(|| panic!("{}: {key} must be injected", spec.name)),
            )
            .expect("source must deserialize");
            assert!(
                matches!(&source, hares_types::ScheduleSourceConfig::DailyProfile {
                    weekday, weekend, month_multipliers, max_value }
                    if weekday.iter().chain(weekend).all(|c| (c - expected_c).abs() < 1e-9)
                        && month_multipliers.iter().all(|m| *m == 1.0)
                        && *max_value == 1.0),
                "{}: expected a constant {expected_c} °C, got {source:?}",
                spec.name
            );
            assert!(
                warnings
                    .iter()
                    .any(|w| w.message.contains(spec.name.as_str())
                        && w.message.contains("OS-HPXML")),
                "{}: the default must be a warning naming the unit, got {warnings:?}",
                spec.name
            );
        }

        // Heater should NOT get a cooling source, and cooler should NOT get a
        // heating source.
        assert!(
            find_setpoint_in_json(typed_data_of_spec(&specs[0]), "cooling_setpoint_source")
                .is_none(),
            "heater should not have a cooling setpoint source"
        );
        assert!(
            find_setpoint_in_json(typed_data_of_spec(&specs[1]), "heating_setpoint_source")
                .is_none(),
            "cooler should not have a heating setpoint source"
        );
    }

    /// Extract the typed data JSON object from a spec.
    fn typed_data_of_spec(spec: &EquipmentSpec) -> &serde_json::Map<String, Value> {
        let typed = spec
            .typed_config
            .as_ref()
            .expect("typed config must be present");
        match &typed.payload {
            ConfigPayload::Typed { data, .. } => data.as_object().expect("data must be an object"),
            other => panic!("expected Typed payload, got {other:?}"),
        }
    }

    #[test]
    fn setpoint_defaults_are_not_injected_when_hpxml_source_already_present() {
        use hares_equipment::hvac::heat_pump_config::{
            HeatPumpCommonConfig, HeatPumpCoolerConfig, HeatPumpHeaterConfig,
        };

        let dir = tempdir().expect("create temp dir");
        write_defaults_csv_with_setpoints(dir.path());

        let mut schedule = make_schedule(24);

        let hpxml_heating_source = hares_types::ScheduleSourceConfig::DailyProfile {
            weekday: [22.0; 24],
            weekend: [22.0; 24],
            month_multipliers: [1.0; 12],
            max_value: 22.0,
        };
        let hpxml_cooling_source = hares_types::ScheduleSourceConfig::DailyProfile {
            weekday: [26.0; 24],
            weekend: [26.0; 24],
            month_multipliers: [1.0; 12],
            max_value: 26.0,
        };

        let mut specs = vec![
            make_typed_spec(
                "ASHP Heater",
                "ASHP Heater",
                HeatPumpHeaterConfig {
                    common: HeatPumpCommonConfig {
                        design_airflow_m3_s: None,
                        plf_cd: None,
                        speed_control_mode: None,
                        zone_id: Some(1),
                        setpoint: HvacSetpointConfig {
                            heating_setpoint_c: Some(22.0),
                            heating_setpoint_source: Some(hpxml_heating_source.clone()),
                            ..Default::default()
                        },
                        ..HeatPumpCommonConfig::default()
                    },
                    ..HeatPumpHeaterConfig::default()
                },
            ),
            make_typed_spec(
                "ASHP Cooler",
                "ASHP Cooler",
                HeatPumpCoolerConfig {
                    reject_unknown_keys: hares_equipment::RejectUnknownKeys,
                    common: HeatPumpCommonConfig {
                        design_airflow_m3_s: None,
                        plf_cd: None,
                        speed_control_mode: None,
                        equipment_id: None,
                        zone_id: Some(1),
                        heating_capacity_w: None,
                        heating_eir: None,
                        stage_heating_capacities_w: None,
                        stage_heating_eirs: None,
                        backup_fuel: None,
                        backup_capacity_w: None,
                        backup_eir: None,
                        fraction_heating_load_served: None,
                        cooling_capacity_w: None,
                        cooling_eir: None,
                        stage_cooling_capacities_w: None,
                        stage_cooling_eirs: None,
                        fraction_cooling_load_served: None,
                        number_of_speeds: 1,
                        is_mini_split: false,
                        shr: None,
                        fan_power_w: None,
                        fan_power_w_per_cfm: None,
                        airflow_m3_s_per_w: None,
                        setpoint: HvacSetpointConfig {
                            cooling_setpoint_c: Some(26.0),
                            cooling_setpoint_source: Some(hpxml_cooling_source.clone()),
                            ..Default::default()
                        },
                        hysteresis_c: None,
                        duct: hares_equipment::DuctConfig::default(),
                        biquadratic_x1_min: None,
                        biquadratic_x1_max: None,
                        biquadratic_x2_min: None,
                        biquadratic_x2_max: None,
                        ff_min: None,
                        ff_max: None,
                        plf_min: None,
                        plf_max: None,
                        min_compressor_fraction: None,
                        eir_part_load_benefit: None,
                        er_stages: 1,
                        charge_defect_ratio: None,
                        ..Default::default()
                    },
                    stage_shrs: None,
                    crankcase_heater_w: None,
                    crankcase_heater_threshold_c: None,
                    min_oat_cooling_c: 10.0,
                    crankcase_capacity_curve_coeffs: None,
                },
            ),
        ];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&super::load_default_profiles(dir.path()).expect("the profiles load")),
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        let heater_data = typed_data_of_spec(&specs[0]);
        let heater_source: hares_types::ScheduleSourceConfig = serde_json::from_value(
            find_setpoint_in_json(heater_data, "heating_setpoint_source")
                .cloned()
                .expect("heating_setpoint_source must remain"),
        )
        .expect("source must deserialize");
        assert_eq!(
            heater_source, hpxml_heating_source,
            "HPXML heating setpoint source must NOT be overridden by defaults"
        );

        let cooler_data = typed_data_of_spec(&specs[1]);
        let cooler_source: hares_types::ScheduleSourceConfig = serde_json::from_value(
            find_setpoint_in_json(cooler_data, "cooling_setpoint_source")
                .cloned()
                .expect("cooling_setpoint_source must remain"),
        )
        .expect("source must deserialize");
        assert_eq!(
            cooler_source, hpxml_cooling_source,
            "HPXML cooling setpoint source must NOT be overridden by defaults"
        );
    }

    /// A setpoint source the config can serialize: a flat daily profile,
    /// the shape a constant thermostat setting travels in (the config enum
    /// is internally tagged, so a bare constant does not serialize).
    fn flat_profile_setpoint_source(c: f64) -> ScheduleSourceConfig {
        ScheduleSourceConfig::DailyProfile {
            weekday: [c; 24],
            weekend: [c; 24],
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        }
    }

    /// A heating spec whose setpoint block carries no source (no schedule
    /// CSV column, no HPXML setpoints, no default) emits one structured
    /// `schedule` warning and its matching WARN trace, both naming the
    /// equipment and the missing side.
    #[test]
    fn a_missing_heating_setpoint_source_is_a_structured_schedule_warning() {
        use crate::hpxml::test_support::captured_warnings;
        use hares_equipment::hvac::heat_pump_config::{HeatPumpCommonConfig, HeatPumpHeaterConfig};

        let specs = vec![make_typed_spec(
            "ASHP Heater",
            "ASHP Heater",
            HeatPumpHeaterConfig {
                common: HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    setpoint: HvacSetpointConfig::default(),
                    ..HeatPumpCommonConfig::default()
                },
                ..HeatPumpHeaterConfig::default()
            },
        )];

        let mut warnings = Vec::new();
        let trace = captured_warnings(|| {
            warnings = super::check_hvac_setpoint_invariants(&specs);
        });
        assert_eq!(warnings.len(), 1, "one warning: {warnings:?}");
        assert_eq!(warnings[0].source.as_ref(), "schedule");
        assert_eq!(warnings[0].step_index, None);
        let message = &warnings[0].message;
        assert!(
            message.contains("ASHP Heater") && message.contains("heating_setpoint_source"),
            "the warning names the equipment and the missing source: {message}"
        );
        assert!(
            trace.contains("WARN") && trace.contains(message),
            "the same diagnostic must also reach the WARN trace: {trace}"
        );
    }

    /// Same for the cooling side: a cooler with no cooling setpoint source
    /// is one structured warning, and a heater is never implicated by a
    /// missing cooling source.
    #[test]
    fn a_missing_cooling_setpoint_source_is_a_structured_schedule_warning() {
        use hares_equipment::hvac::heat_pump_config::{
            HeatPumpCommonConfig, HeatPumpCoolerConfig, HeatPumpHeaterConfig,
        };

        let specs = vec![
            make_typed_spec(
                "ASHP Heater",
                "ASHP Heater",
                HeatPumpHeaterConfig {
                    common: HeatPumpCommonConfig {
                        design_airflow_m3_s: None,
                        plf_cd: None,
                        speed_control_mode: None,
                        zone_id: Some(1),
                        setpoint: HvacSetpointConfig {
                            heating_setpoint_source: Some(flat_profile_setpoint_source(20.0)),
                            ..HvacSetpointConfig::default()
                        },
                        ..HeatPumpCommonConfig::default()
                    },
                    ..HeatPumpHeaterConfig::default()
                },
            ),
            make_typed_spec(
                "ASHP Cooler",
                "ASHP Cooler",
                HeatPumpCoolerConfig {
                    common: HeatPumpCommonConfig {
                        design_airflow_m3_s: None,
                        plf_cd: None,
                        speed_control_mode: None,
                        zone_id: Some(1),
                        setpoint: HvacSetpointConfig::default(),
                        ..HeatPumpCommonConfig::default()
                    },
                    ..HeatPumpCoolerConfig::default()
                },
            ),
        ];

        let warnings = super::check_hvac_setpoint_invariants(&specs);
        assert_eq!(warnings.len(), 1, "one warning: {warnings:?}");
        assert_eq!(warnings[0].source.as_ref(), "schedule");
        let message = &warnings[0].message;
        assert!(
            message.contains("ASHP Cooler") && message.contains("cooling_setpoint_source"),
            "the warning names the cooler and the missing cooling source: {message}"
        );
    }

    /// Specs whose setpoint blocks carry sources on both sides are clean:
    /// the invariant emits nothing, so valid dwellings never see it.
    #[test]
    fn present_setpoint_sources_emit_no_invariant_warning() {
        use hares_equipment::hvac::heat_pump_config::{
            HeatPumpCommonConfig, HeatPumpCoolerConfig, HeatPumpHeaterConfig,
        };

        let specs = vec![
            make_typed_spec(
                "ASHP Heater",
                "ASHP Heater",
                HeatPumpHeaterConfig {
                    common: HeatPumpCommonConfig {
                        design_airflow_m3_s: None,
                        plf_cd: None,
                        speed_control_mode: None,
                        zone_id: Some(1),
                        setpoint: HvacSetpointConfig {
                            heating_setpoint_source: Some(flat_profile_setpoint_source(20.0)),
                            ..HvacSetpointConfig::default()
                        },
                        ..HeatPumpCommonConfig::default()
                    },
                    ..HeatPumpHeaterConfig::default()
                },
            ),
            make_typed_spec(
                "ASHP Cooler",
                "ASHP Cooler",
                HeatPumpCoolerConfig {
                    common: HeatPumpCommonConfig {
                        design_airflow_m3_s: None,
                        plf_cd: None,
                        speed_control_mode: None,
                        zone_id: Some(1),
                        setpoint: HvacSetpointConfig {
                            cooling_setpoint_source: Some(flat_profile_setpoint_source(26.0)),
                            ..HvacSetpointConfig::default()
                        },
                        ..HeatPumpCommonConfig::default()
                    },
                    ..HeatPumpCoolerConfig::default()
                },
            ),
        ];

        assert!(
            super::check_hvac_setpoint_invariants(&specs).is_empty(),
            "a spec with a setpoint source on each side carries no invariant warning"
        );
    }

    /// The three-tier resolution leaves no spec for the invariant to catch:
    /// a schedule without setpoint columns and specs without HPXML setpoints
    /// fall through to the tier-3 default, whose source the invariant reads,
    /// so the backstop fires only if injection is bypassed.
    #[test]
    fn tier_three_defaulting_keeps_the_setpoint_invariant_silent() {
        use hares_equipment::hvac::heat_pump_config::{HeatPumpCommonConfig, HeatPumpHeaterConfig};
        use std::path::Path;

        let mut specs = vec![make_typed_spec(
            "ASHP Heater",
            "ASHP Heater",
            HeatPumpHeaterConfig {
                common: HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    zone_id: Some(1),
                    setpoint: HvacSetpointConfig::default(),
                    ..HeatPumpCommonConfig::default()
                },
                ..HeatPumpHeaterConfig::default()
            },
        )];
        let mut schedule = make_schedule(24);

        let defaults_dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults");
        let mut warnings = Vec::new();
        super::inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&super::load_default_profiles(&defaults_dir).expect("the profiles load")),
            &DefaultsStore::empty(),
            &mut warnings,
        )
        .expect("inject_schedule_into_specs should succeed with valid config");
        assert!(
            super::check_hvac_setpoint_invariants(&specs).is_empty(),
            "the tier-3 default is a setpoint source; the invariant stays silent"
        );
    }

    #[test]
    fn load_default_profiles_occupants_has_distinct_weekend_fractions() {
        use std::path::Path;
        let defaults_dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults");
        let profiles = super::load_default_profiles(&defaults_dir)
            .expect("the shipped defaults CSV must load");

        let occ = profiles
            .get("Occupancy")
            .expect("Occupancy profile must exist in defaults");
        assert!(
            occ.weekday_fractions != occ.weekend_fractions,
            "Occupancy weekday and weekend fractions must differ; \
             ASHRAE 90.2/HERS Reference Home requires distinct weekend occupancy patterns"
        );
    }

    #[test]
    fn load_default_profiles_all_priority_schedules_have_distinct_weekend_fractions() {
        use std::path::Path;
        let defaults_dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults");
        let profiles = super::load_default_profiles(&defaults_dir)
            .expect("the shipped defaults CSV must load");

        let priority_schedules = [
            "Occupancy",
            "Indoor Lighting",
            "Exterior Lighting",
            "Garage Lighting",
            "Water Heating",
            "Cooking Range",
            "Dishwasher",
            "Clothes Washer",
            "Clothes Dryer",
            "MELs",
            "TV",
            "Ceiling Fan",
        ];

        for name in &priority_schedules {
            let profile = profiles
                .get(name)
                .unwrap_or_else(|err| panic!("schedule '{name}' must exist in defaults: {err}"));
            assert!(
                profile.weekday_fractions != profile.weekend_fractions,
                "schedule '{name}' must have distinct weekday and weekend fraction arrays"
            );
        }
    }

    #[test]
    fn fixed_operation_schedules_keep_identical_fractions() {
        use std::path::Path;
        let defaults_dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults");
        let profiles = super::load_default_profiles(&defaults_dir)
            .expect("the shipped defaults CSV must load");

        let fixed_schedules = [
            "Refrigerator",
            "Pool Pump",
            "Spa Pump",
            "Spa Heater",
            "Pool Heater",
            "Well Pump",
            "Gas Fireplace",
            "Gas Lighting",
            "HVAC Heating",
            "HVAC Cooling",
        ];

        for name in &fixed_schedules {
            if let Some(profile) = profiles.find(name) {
                assert_eq!(
                    profile.weekday_fractions, profile.weekend_fractions,
                    "fixed-operation schedule '{name}' should keep identical fractions"
                );
            }
        }
    }

    #[test]
    fn spa_heater_month_multipliers_match_spa_pump() {
        use std::path::Path;
        let defaults_dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults");
        let profiles = super::load_default_profiles(&defaults_dir)
            .expect("the shipped defaults CSV must load");

        let spa_pump = profiles
            .get("Spa Pump")
            .expect("Spa Pump profile must exist in defaults");
        let spa_heater = profiles
            .get("Spa Heater")
            .expect("Spa Heater profile must exist in defaults");

        assert_eq!(
            spa_pump.month_multipliers, spa_heater.month_multipliers,
            "spa heater month multipliers must match spa pump — both equipment share the \
             same seasonal usage pattern"
        );
    }

    // ── Occupancy schedule injection tests ───────────────────────────────────

    fn make_occupancy_spec(
        weekday_fractions: &[f64],
        weekend_fractions: &[f64],
        month_multipliers: &[f64],
        n_occupants: f64,
    ) -> EquipmentSpec {
        let mut parameters = Map::new();
        parameters.insert(
            "weekday_schedule_fractions".to_string(),
            Value::Array(weekday_fractions.iter().map(|&v| Value::from(v)).collect()),
        );
        parameters.insert(
            "weekend_schedule_fractions".to_string(),
            Value::Array(weekend_fractions.iter().map(|&v| Value::from(v)).collect()),
        );
        parameters.insert(
            "month_multipliers".to_string(),
            Value::Array(month_multipliers.iter().map(|&v| Value::from(v)).collect()),
        );
        parameters.insert("number_of_occupants".to_string(), Value::from(n_occupants));
        EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "Occupancy".to_string(),
            fuel_type: FuelType::Electric,
            parameters,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    fn write_occupancy_default_csv(path: &std::path::Path) {
        let mut csv =
            String::from("Schedule Name,Element,OCHRE Name,OCHRE Element,Values,Data Source\n");
        csv.push_str(
            "occupants,WeekdayScheduleFractions,Occupancy,weekday_fractions,\"0.1,0.1,0.1,0.1,0.1,0.2,0.3,0.5,0.8,0.9,0.9,0.8,0.7,0.6,0.5,0.6,0.7,0.8,0.9,0.9,0.8,0.5,0.3,0.1\"\n",
        );
        csv.push_str(
            "occupants,WeekendScheduleFractions,Occupancy,weekend_fractions,\"0.05,0.05,0.05,0.05,0.05,0.1,0.2,0.4,0.7,0.9,0.9,0.8,0.7,0.6,0.5,0.6,0.7,0.8,0.9,0.9,0.8,0.5,0.3,0.1\"\n",
        );
        csv.push_str(
            "occupants,MonthlyScheduleMultipliers,Occupancy,month_multipliers,\"1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0,1.0\"\n",
        );
        std::fs::write(path.join("Default Schedule Parameters.csv"), csv)
            .expect("write occupancy default csv");
    }

    #[test]
    fn inject_occupancy_schedule_uses_hpxml_fractions_when_no_csv_column() {
        let dir = tempdir().expect("create temp dir");
        write_occupancy_default_csv(dir.path());

        let mut schedule = make_schedule(48); // 2 days of hourly data
        // Jan 1 (Wed) and Jan 2 (Thu) — both weekdays
        let mut specs = vec![make_occupancy_spec(
            &[0.5; 24], // weekday: 0.5 every hour
            &[0.2; 24], // weekend: 0.2 every hour
            &[1.0; 12], // no monthly variation
            3.0,
        )];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&super::load_default_profiles(dir.path()).expect("the profiles load")),
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        // Verify the occupancy column was added
        let col_idx = schedule
            .column_index
            .get("occupants")
            .expect("schedule must have occupants column after injection");
        let col = &schedule.columns[*col_idx];

        assert_eq!(col.len(), 48);
        // All timesteps are weekdays (Wed & Thu), so fraction = weekday_fraction * month_multiplier = 0.5 * 1.0
        for (i, val) in col.iter().enumerate() {
            assert!(
                (val - 0.5).abs() < 1e-10,
                "hour {i}: expected 0.5, got {val}"
            );
        }

        // Verify source is recorded
        assert_eq!(
            specs[0]
                .parameters
                .get("occupancy_schedule_source")
                .and_then(Value::as_str),
            Some("hpxml_extension")
        );
    }

    #[test]
    fn inject_occupancy_schedule_applies_weekend_fractions_correctly() {
        let dir = tempdir().expect("create temp dir");
        write_occupancy_default_csv(dir.path());

        // Use 7 days starting Jan 1 2025 (Wednesday) — includes Sat & Sun
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid datetime");
        let timestamps: Vec<_> = (0..168)
            .map(|i| start + Duration::hours(i as i64))
            .collect();
        let mut schedule = ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: Vec::new(),
            columns: Vec::new(),
            column_index: HashMap::new(),
            source_step_secs: 3600,
            column_aggregations: Vec::new(),
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        };

        let mut specs = vec![make_occupancy_spec(
            &[0.8; 24], // weekday: 0.8
            &[0.3; 24], // weekend: 0.3
            &[1.0; 12], // no monthly variation
            2.0,
        )];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&super::load_default_profiles(dir.path()).expect("the profiles load")),
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        let col_idx = schedule.column_index["occupants"];
        let col = &schedule.columns[col_idx];

        assert_eq!(col.len(), 168);
        // Day 1 (Wed): weekday → 0.8
        for (h, v) in col.iter().enumerate().take(24) {
            assert!((v - 0.8).abs() < 1e-10, "Wed hour {h}: expected 0.8");
        }
        // Day 5 (Sun): weekend → 0.3
        for (h, v) in col.iter().enumerate().skip(96).take(24) {
            assert!((v - 0.3).abs() < 1e-10, "Sun hour {}: expected 0.3", h - 96);
        }
        // Day 6 (Mon): weekday → 0.8
        for (h, v) in col.iter().enumerate().skip(144).take(24) {
            assert!(
                (v - 0.8).abs() < 1e-10,
                "Mon hour {}: expected 0.8",
                h - 144
            );
        }
    }

    #[test]
    fn inject_occupancy_schedule_applies_month_multipliers() {
        let dir = tempdir().expect("create temp dir");
        write_occupancy_default_csv(dir.path());

        // June 1 2025 is a Sunday, June 2 is Monday
        let start =
            DateTime::parse_from_rfc3339("2025-06-01T00:00:00+00:00").expect("valid datetime");
        let timestamps: Vec<_> = (0..48).map(|i| start + Duration::hours(i as i64)).collect();
        let mut schedule = ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: Vec::new(),
            columns: Vec::new(),
            column_index: HashMap::new(),
            source_step_secs: 3600,
            column_aggregations: Vec::new(),
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        };

        let mut month_mult = [1.0; 12];
        month_mult[5] = 2.0; // June (month index 5) has multiplier 2.0

        let mut specs = vec![make_occupancy_spec(
            &[0.5; 24],
            &[0.5; 24],
            &month_mult,
            1.0,
        )];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&super::load_default_profiles(dir.path()).expect("the profiles load")),
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        let col_idx = schedule.column_index["occupants"];
        let col = &schedule.columns[col_idx];

        assert_eq!(col.len(), 48);
        // Every hour in June: 0.5 * 2.0 = 1.0
        for (i, val) in col.iter().enumerate() {
            assert!(
                (val - 1.0).abs() < 1e-10,
                "June hour {i}: expected 1.0, got {val}"
            );
        }
    }

    #[test]
    fn inject_occupancy_schedule_uses_default_profile_when_no_hpxml_fractions() {
        let dir = tempdir().expect("create temp dir");
        write_occupancy_default_csv(dir.path());

        let mut schedule = make_schedule(24);
        // Occupancy spec with number_of_occupants but NO schedule fractions
        let mut parameters = Map::new();
        parameters.insert("number_of_occupants".to_string(), Value::from(2.0));
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "Occupancy".to_string(),
            fuel_type: FuelType::Electric,
            parameters,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        };
        let mut specs = vec![spec];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&super::load_default_profiles(dir.path()).expect("the profiles load")),
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        // Verify the occupancy column was generated from default profile
        assert!(
            schedule.column_index.contains_key("occupants"),
            "schedule must have occupants column from default profile"
        );
        assert_eq!(
            specs[0]
                .parameters
                .get("occupancy_schedule_source")
                .and_then(Value::as_str),
            Some("default_profile")
        );
    }

    #[test]
    fn inject_occupancy_schedule_preserves_existing_csv_column() {
        let dir = tempdir().expect("create temp dir");
        write_occupancy_default_csv(dir.path());

        // Create a schedule that already has an "occupants" column from CSV
        let existing_values: Vec<f64> = (0..24).map(|i| i as f64 / 24.0).collect();
        let mut schedule = make_schedule_with_occupancy_column(&existing_values);

        let mut specs = vec![make_occupancy_spec(&[0.5; 24], &[0.2; 24], &[1.0; 12], 3.0)];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&super::load_default_profiles(dir.path()).expect("the profiles load")),
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        // Verify existing column is preserved (not overwritten)
        let col_idx = schedule.column_index["occupants"];
        let col = &schedule.columns[col_idx];
        for (i, val) in col.iter().enumerate() {
            assert!(
                (val - existing_values[i]).abs() < 1e-10,
                "hour {i}: expected existing value {}, got {val}",
                existing_values[i]
            );
        }

        // Source should indicate CSV column
        assert_eq!(
            specs[0]
                .parameters
                .get("occupancy_schedule_source")
                .and_then(Value::as_str),
            Some("csv_column")
        );
    }

    #[test]
    fn inject_occupancy_schedule_no_number_of_occupants_still_generates_column() {
        // Verify that absent NumberofResidents (number_of_occupants key) still
        // produces a valid occupancy schedule column. The dwelling constructor
        // may separately error on missing number_of_occupants — that interaction
        // is tracked in T-0191.
        let dir = tempdir().expect("create temp dir");
        write_occupancy_default_csv(dir.path());

        let mut schedule = make_schedule(24);
        let mut parameters = Map::new();
        parameters.insert(
            "weekday_schedule_fractions".to_string(),
            Value::Array((0..24).map(|_| Value::from(0.5)).collect()),
        );
        // No number_of_occupants key

        let spec = EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "Occupancy".to_string(),
            fuel_type: FuelType::Electric,
            parameters,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        };
        let mut specs = vec![spec];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            Some(&super::load_default_profiles(dir.path()).expect("the profiles load")),
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        assert!(
            schedule.column_index.contains_key("occupants"),
            "schedule must have occupants column even when number_of_occupants is absent"
        );
        assert_eq!(
            specs[0]
                .parameters
                .get("occupancy_schedule_source")
                .and_then(Value::as_str),
            Some("hpxml_extension")
        );
    }

    fn make_schedule_with_occupancy_column(values: &[f64]) -> ScheduleTimeSeries {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid datetime");
        let timestamps = (0..values.len())
            .map(|i| start + Duration::hours(i as i64))
            .collect::<Vec<_>>();

        let mut column_index = HashMap::new();
        column_index.insert("occupants".to_string(), 0);
        ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: vec!["occupants".to_string()],
            columns: vec![ScheduleColumn::from_values(values.to_vec())],
            column_index,
            source_step_secs: 3600,
            column_aggregations: vec![crate::schedule::ColumnAggregation::Mean],
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        }
    }

    // ── Microwave column mapping tests ──

    /// A BEopt/OCHRE-format schedule (`Occupancy (Persons)`, the event-file
    /// family) carrying a `microwave` column.
    fn make_beopt_schedule_with_microwave_column(values: &[f64]) -> ScheduleTimeSeries {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid datetime");
        let timestamps = (0..values.len())
            .map(|i| start + Duration::hours(i as i64))
            .collect::<Vec<_>>();

        let mut column_index = HashMap::new();
        column_index.insert("Occupancy (Persons)".to_string(), 1);
        column_index.insert("microwave".to_string(), 0);
        ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: vec!["microwave".to_string(), "Occupancy (Persons)".to_string()],
            columns: vec![
                ScheduleColumn::from_values(values.to_vec()),
                ScheduleColumn::from_values(vec![1.0; values.len()]),
            ],
            column_index,
            source_step_secs: 3600,
            column_aggregations: vec![crate::ColumnAggregation::Mean; 2],
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        }
    }

    /// An OS-HPXML-derived schedule (`occupants`, the residual
    /// `plug_loads_other` column) carrying a `microwave` column.
    fn make_os_hpxml_schedule_with_microwave_column(values: &[f64]) -> ScheduleTimeSeries {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid datetime");
        let timestamps = (0..values.len())
            .map(|i| start + Duration::hours(i as i64))
            .collect::<Vec<_>>();

        let mut column_index = HashMap::new();
        column_index.insert("occupants".to_string(), 2);
        column_index.insert("plug_loads_other".to_string(), 1);
        column_index.insert("microwave".to_string(), 0);
        ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: vec![
                "microwave".to_string(),
                "plug_loads_other".to_string(),
                "occupants".to_string(),
            ],
            columns: vec![
                ScheduleColumn::from_values(values.to_vec()),
                ScheduleColumn::from_values(vec![0.04; values.len()]),
                ScheduleColumn::from_values(vec![1.0; values.len()]),
            ],
            column_index,
            source_step_secs: 3600,
            column_aggregations: vec![crate::ColumnAggregation::Mean; 3],
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        }
    }

    /// The residual MELs spec an OS-HPXML building resolves from its
    /// declared "other" plug load, with the annual energy the ResStock
    /// fixtures carry.
    fn melts_spec_with_residual_energy(annual_kwh: f64) -> EquipmentSpec {
        let mut params = Map::new();
        params.insert(
            "annual_electric_j".to_string(),
            Value::from(annual_kwh * 3.6e6),
        );
        params.insert("sensible_gain_fraction".to_string(), Value::from(0.855));
        params.insert("latent_gain_fraction".to_string(), Value::from(0.045));
        EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "MELs".to_string(),
            fuel_type: FuelType::Electric,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    #[test]
    fn microwave_csv_column_creates_spec_with_event_schedule_and_nonzero_energy() {
        let mut schedule = make_beopt_schedule_with_microwave_column(&[0.0, 1.0, 0.5, 0.0]);
        let mut specs: Vec<EquipmentSpec> = Vec::new();

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed with valid config");

        assert_eq!(
            specs.len(),
            1,
            "auto-creation should produce one Microwave spec"
        );
        assert_eq!(specs[0].name, "Microwave");
        assert_eq!(specs[0].fuel_type, FuelType::Electric);

        let annual_j = specs[0]
            .parameters
            .get("annual_electric_j")
            .and_then(Value::as_f64)
            .expect("annual_electric_j must be set");
        assert!(
            (annual_j - 100.0 * 3.6e6).abs() < 1e-6,
            "default annual energy should be 100 kWh in joules"
        );

        let schedule_col = specs[0]
            .parameters
            .get("event_window_schedule_col")
            .and_then(Value::as_u64)
            .expect("event_window_schedule_col must be set");
        assert_eq!(schedule_col, 0);

        assert!(
            specs[0].parameters.contains_key("event_power_events"),
            "non-zero annual energy should produce event_power_events"
        );
        assert!(
            !specs[0].parameters.contains_key("event_power_w_series"),
            "the compact extraction replaces the expanded event_power_w_series"
        );
        let triples: Vec<f64> = specs[0]
            .parameters
            .get("event_power_events")
            .and_then(Value::as_array)
            .expect("event_power_events must be an array")
            .iter()
            .map(|value| value.as_f64().expect("event power is numeric"))
            .collect();
        let mean_fraction = (0.0 + 1.0 + 0.5 + 0.0) / 4.0;
        let max_w = (100.0 * 3.6e6 / hares_physics::constants::SECONDS_PER_YEAR) / mean_fraction;
        // The one positive run is source rows 1..3: steps [1, 3) at power
        // (max_w + 0.5 * max_w) / 2.
        assert_eq!(
            triples,
            vec![1.0, 3.0, (max_w + 0.5 * max_w) / 2.0],
            "the compact triples carry the run's step bounds and averaged power"
        );
        let schedule_len = specs[0]
            .parameters
            .get("event_schedule_len")
            .and_then(Value::as_f64)
            .expect("event_schedule_len must be set");
        assert_eq!(
            schedule_len, 4.0,
            "the compact schedule length is the source rows times the expansion"
        );

        let sensible = specs[0]
            .parameters
            .get("sensible_gain_fraction")
            .and_then(Value::as_f64)
            .expect("sensible_gain_fraction must be injected by build_spec");
        assert!(
            (sensible - 0.72).abs() < 1e-12,
            "microwave sensible gain fraction should match default_gain_fractions"
        );

        let latent = specs[0]
            .parameters
            .get("latent_gain_fraction")
            .and_then(Value::as_f64)
            .expect("latent_gain_fraction must be injected by build_spec");
        assert!(
            (latent - 0.08).abs() < 1e-12,
            "microwave latent gain fraction should match default_gain_fractions"
        );

        // OS-HPXML v1.12.0 misc_loads.rb:89: the plug-load radiant split,
        // 0.6 of the sensible heat radiant.
        let radiant = specs[0]
            .parameters
            .get("radiant_share_of_sensible")
            .and_then(Value::as_f64)
            .expect("radiant_share_of_sensible must be injected by build_spec");
        assert!(
            (radiant - 0.6).abs() < 1e-12,
            "a declared microwave takes OS-HPXML's plug-load radiant split"
        );
    }

    #[test]
    fn event_injection_expands_compact_step_bounds_at_the_source_resolution() {
        let fractions = [0.0, 1.0, 0.5, 0.0];
        let factor = 3usize;
        let mut schedule = make_beopt_schedule_with_microwave_column(&fractions);
        let mut specs = vec![make_spec("Microwave", 100.0)];

        inject_schedule_into_specs_with_pre_period(
            &mut specs,
            &mut schedule,
            None,
            factor as u32,
            None,
            &DefaultsStore::empty(),
            super::ScheduleInjectionContext::default(),
            &mut Vec::new(),
        )
        .expect("event injection succeeds at three steps per source row");

        let mean_fraction = fractions
            .iter()
            .flat_map(|value| std::iter::repeat_n(*value, factor))
            .sum::<f64>()
            / (fractions.len() * factor) as f64;
        let max_w = (100.0 * 3.6e6 / hares_physics::constants::SECONDS_PER_YEAR) / mean_fraction;
        let mut event_sum = 0.0;
        for value in [1.0, 0.5] {
            let scaled = value * max_w;
            for _ in 0..factor {
                event_sum += scaled;
            }
        }
        let triples: Vec<f64> = specs[0]
            .parameters
            .get("event_power_events")
            .and_then(Value::as_array)
            .expect("event_power_events must be an array")
            .iter()
            .map(|value| value.as_f64().expect("event power is numeric"))
            .collect();
        assert_eq!(triples.len(), 3);
        assert_eq!(triples[0], 3.0);
        assert_eq!(triples[1], 9.0);
        assert_eq!(
            triples[2].to_bits(),
            (event_sum / 6.0).to_bits(),
            "the event power accumulates each scaled source row three times in order"
        );
        assert_eq!(
            specs[0]
                .parameters
                .get("event_schedule_len")
                .and_then(Value::as_f64),
            Some(12.0),
            "the compact schedule length counts expanded steps"
        );
    }

    #[test]
    fn event_schedule_injection_skips_a_spec_that_already_carries_compact_keys() {
        for (key, value) in [
            ("event_power_events", Value::from(vec![1.0, 2.0, 5.0])),
            ("event_schedule_len", Value::from(4.0)),
        ] {
            let mut schedule = make_beopt_schedule_with_microwave_column(&[0.0, 1.0, 0.5, 0.0]);
            let mut spec = make_spec("Microwave", 100.0);
            spec.parameters.insert(key.to_string(), value);
            let original = spec.parameters.clone();
            let mut specs = vec![spec];

            inject_schedule_into_specs(
                &mut specs,
                &mut schedule,
                None,
                &DefaultsStore::empty(),
                &mut Vec::new(),
            )
            .expect("inject_schedule_into_specs should succeed");

            assert_eq!(
                specs[0].parameters, original,
                "{key}: the spec's own compact key must be preserved without injection"
            );
        }
    }

    /// The acceptance rule, OS-HPXML half: a `microwave` column on an
    /// OS-HPXML-derived schedule shapes nothing additional. OS-HPXML
    /// v1.12.0 models no microwave appliance and its residual "other" plug
    /// loads already carry the microwave energy (`defaults.rb`
    /// `get_residual_mels_values`, from RECS 2020), so the total
    /// plug-load plus microwave energy stays the residual MELs alone, and
    /// the column is reported unread.
    #[test]
    fn an_os_hpxml_schedules_microwave_column_counts_only_the_residual_mels() {
        let mut schedule = make_os_hpxml_schedule_with_microwave_column(&[0.0, 1.0, 0.5, 0.0]);
        let mut specs: Vec<EquipmentSpec> = vec![melts_spec_with_residual_energy(1119.0 * 2.42)];
        let mut warnings = Vec::new();

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut warnings,
        )
        .expect("inject_schedule_into_specs should succeed");

        assert!(
            !specs.iter().any(|s| s.name == "Microwave"),
            "no Microwave load may ride on top of the residual plug loads, got {:?}",
            specs.iter().map(|s| s.name.clone()).collect::<Vec<_>>()
        );
        let mels = specs
            .iter()
            .find(|s| s.name == "MELs")
            .expect("the residual MELs spec stays");
        let annual_j = mels
            .parameters
            .get("annual_electric_j")
            .and_then(Value::as_f64)
            .expect("annual_electric_j must be set");
        assert!(
            (annual_j - 1119.0 * 2.42 * 3.6e6).abs() < 1e-3,
            "the residual's declared energy is untouched: {annual_j}"
        );
        assert!(
            warnings.iter().any(|w| w.source.as_ref() == "schedule"
                && w.message
                    .contains("'microwave' has no entry in COLUMN_MAPPINGS")),
            "the column is reported unread, got {warnings:?}"
        );
    }

    /// The unknown-column check reports a `microwave` column on an
    /// OS-HPXML-derived schedule (the mapping applies only to the
    /// BEopt/OCHRE event family) and keeps it mapped on a BEopt/OCHRE
    /// schedule.
    #[test]
    fn the_microwave_column_is_unknown_only_outside_the_beopt_family() {
        let os_hpxml = HashMap::from([("occupants".to_string(), 0), ("microwave".to_string(), 1)]);
        let unknown = super::find_unknown_schedule_columns(&os_hpxml);
        assert!(
            unknown.contains(&"microwave".to_string()),
            "an OS-HPXML schedule's microwave column is unread: {unknown:?}"
        );

        let beopt = HashMap::from([
            ("Occupancy (Persons)".to_string(), 0),
            ("microwave".to_string(), 1),
        ]);
        let unknown = super::find_unknown_schedule_columns(&beopt);
        assert!(
            !unknown.contains(&"microwave".to_string()),
            "a BEopt/OCHRE schedule's microwave column is mapped: {unknown:?}"
        );
    }

    /// Regression: an auto-created Microwave spec (from a schedule CSV column
    /// with no HPXML `<Microwave>` element) must survive the full equipment
    /// construction path — `build_spec` → `EquipmentConfig` →
    /// `EventBasedLoad::init()`.  Before the fix, `ensure_specs_for_csv_columns`
    /// hand-rolled the `EquipmentSpec` without gain fractions, so `init()`
    /// returned `Err("sensible_gain_fraction missing for 'Microwave'")`.
    #[test]
    fn auto_created_microwave_spec_survives_event_load_init() {
        use chrono::TimeZone;
        use hares_equipment::Equipment;
        use hares_equipment::config::ConfigValue;
        use hares_equipment::event_load::EventBasedLoad;
        use hares_types::{GridState, WeatherState, ZoneId, ZoneState};

        let mut schedule = make_beopt_schedule_with_microwave_column(&[0.0, 1.0, 0.5, 0.0]);
        let mut specs: Vec<EquipmentSpec> = Vec::new();

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject should succeed");

        let spec = &specs[0];
        assert_eq!(spec.name, "Microwave");

        let raw_config: HashMap<String, ConfigValue> = spec
            .parameters
            .iter()
            .filter_map(|(k, v)| {
                let cv = match v {
                    Value::Number(n) => n.as_f64().map(ConfigValue::Float),
                    Value::String(s) => Some(ConfigValue::Text(s.clone())),
                    Value::Bool(b) => Some(ConfigValue::Bool(*b)),
                    Value::Array(arr) => {
                        let floats: Vec<f64> = arr.iter().filter_map(Value::as_f64).collect();
                        if floats.len() == arr.len() {
                            Some(ConfigValue::FloatArray(floats))
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                cv.map(|c| (k.clone(), c))
            })
            .collect();

        let stream = hares_types::rng::RngStream::event_load(
            hares_types::rng::dwelling_seed(0, 0),
            &spec.name,
        );
        let mut cfg = EquipmentConfig::raw(spec.name.clone(), spec.name.clone(), raw_config)
            .with_rng_stream(stream);
        let mut zone_map = hares_types::ZoneMap::new();
        zone_map
            .insert(hares_types::ZoneRecord::new(
                ZoneId(1),
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique zone");
        cfg.zone_map = Some(zone_map);

        let mut env = hares_types::EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 21.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState::default(),
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: HashMap::new(),
            equipment_core: HashMap::new(),
            dst_offset_secs: 0,
            current_time: chrono::FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid timestamp"),
            time_res: chrono::Duration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        };
        env.domains.schedule.set_from(&hares_types::DomainUpdate {
            domain_id: hares_types::SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: Vec::new(),
            custom_payload: Some(vec![0.0, 0.0]),
            interzone_exchanges: Vec::new(),
        });

        let mut eq = EventBasedLoad::new(cfg.clone());
        eq.init(&cfg, &env).expect(
            "auto-created Microwave spec must survive EventBasedLoad::init — \
                     before the fix this failed with 'sensible_gain_fraction missing'",
        );
    }

    #[test]
    fn find_unmapped_csv_columns_detects_unknown_column() {
        let mut column_index = HashMap::new();
        column_index.insert("unknown_column".to_string(), 0);
        column_index.insert("microwave".to_string(), 1);
        column_index.insert("Occupancy (Persons)".to_string(), 2);

        let unmapped = super::find_unknown_schedule_columns(&column_index);
        assert!(
            unmapped.contains(&"unknown_column".to_string()),
            "unknown_column should be flagged as unmapped; got {unmapped:?}"
        );
        assert!(
            !unmapped.contains(&"microwave".to_string()),
            "microwave should NOT be in unmapped list; it has a mapping"
        );
    }

    #[test]
    fn find_unmapped_csv_columns_returns_empty_when_all_mapped() {
        let mut column_index = HashMap::new();
        column_index.insert("cooking_range".to_string(), 0);
        column_index.insert("refrigerator".to_string(), 1);

        let unmapped = super::find_unknown_schedule_columns(&column_index);
        assert!(unmapped.is_empty(), "all columns mapped; got {unmapped:?}");
    }

    #[test]
    fn microwave_and_cooking_range_are_distinct_independent_schedules() {
        // Regression: microwave addition must not affect Cooking Range.
        use crate::schedule::ColumnAggregation;

        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid datetime");
        let timestamps = (0..4)
            .map(|i| start + Duration::hours(i as i64))
            .collect::<Vec<_>>();

        let mut column_index = HashMap::new();
        column_index.insert("cooking_range".to_string(), 0);
        column_index.insert("microwave".to_string(), 1);
        column_index.insert("Occupancy (Persons)".to_string(), 2);

        let mut schedule = ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: vec![
                "cooking_range".to_string(),
                "microwave".to_string(),
                "Occupancy (Persons)".to_string(),
            ],
            columns: vec![
                ScheduleColumn::from_values(vec![0.1, 0.5, 0.3, 0.1]),
                ScheduleColumn::from_values(vec![0.0, 1.0, 0.5, 0.0]),
                ScheduleColumn::from_values(vec![1.0, 1.0, 1.0, 1.0]),
            ],
            column_index,
            source_step_secs: 3600,
            column_aggregations: vec![ColumnAggregation::Mean; 3],
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        };

        let mut params = Map::new();
        params.insert("annual_electric_kwh".to_string(), Value::from(600.0));
        let mut specs: Vec<EquipmentSpec> = vec![EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "Cooking Range".to_string(),
            fuel_type: FuelType::Electric,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed");

        // Cooking Range must have its own schedule column
        let cooking = specs
            .iter()
            .find(|s| s.name == "Cooking Range")
            .expect("Cooking Range spec must exist");
        assert!(
            cooking.parameters.contains_key("event_window_schedule_col"),
            "Cooking Range must have event_window_schedule_col"
        );

        // Microwave auto-created spec must also be independent
        let microwave = specs
            .iter()
            .find(|s| s.name == "Microwave")
            .expect("Microwave spec must be auto-created");
        assert!(
            microwave
                .parameters
                .contains_key("event_window_schedule_col"),
            "Microwave must have event_window_schedule_col"
        );

        // Columns must be distinct
        let cooking_col = cooking
            .parameters
            .get("event_window_schedule_col")
            .and_then(Value::as_u64);
        let microwave_col = microwave
            .parameters
            .get("event_window_schedule_col")
            .and_then(Value::as_u64);
        assert!(
            cooking_col != microwave_col,
            "Cooking Range and Microwave must have different schedule column indices"
        );
    }

    fn make_schedule_with_basement_lighting_column(values: &[f64]) -> ScheduleTimeSeries {
        make_schedule_with_column("lighting_basement", values)
    }

    fn make_schedule_with_column(name: &str, values: &[f64]) -> ScheduleTimeSeries {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid datetime");
        let timestamps = (0..values.len())
            .map(|i| start + Duration::hours(i as i64))
            .collect::<Vec<_>>();

        let mut column_index = HashMap::new();
        column_index.insert(name.to_string(), 0);
        ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: vec![name.to_string()],
            columns: vec![ScheduleColumn::from_values(values.to_vec())],
            column_index,
            source_step_secs: 3600,
            column_aggregations: vec![crate::ColumnAggregation::Mean],
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        }
    }

    /// A schedule column for equipment the HPXML leaves out creates no
    /// equipment unless that equipment has a default energy: basement and
    /// garage lighting columns in a building without those lights, and a
    /// clothes dryer column in a home without a dryer, would otherwise
    /// become zero-power loads, the garage lights with no zone for their
    /// heat and the dryer with no gain split.
    #[test]
    fn columns_for_equipment_without_energy_create_no_equipment() {
        for column in ["lighting_basement", "lighting_garage", "clothes_dryer"] {
            let mut schedule = make_schedule_with_basement_lighting_column(&[0.02, 0.01, 0.005]);
            schedule.column_names[0] = column.to_string();
            schedule.column_index = HashMap::from([(column.to_string(), 0)]);
            let mut specs: Vec<EquipmentSpec> = Vec::new();
            let mut warnings = Vec::new();
            inject_schedule_into_specs(
                &mut specs,
                &mut schedule,
                None,
                &DefaultsStore::empty(),
                &mut warnings,
            )
            .expect("inject_schedule_into_specs should succeed");
            assert!(specs.is_empty(), "{column} created {specs:?}");
            let reported: Vec<&Warning> = warnings
                .iter()
                .filter(|w| w.message.contains(&format!("'{column}' is not read")))
                .collect();
            assert_eq!(reported.len(), 1, "{column}: {warnings:?}");
            assert_eq!(&*reported[0].source, "schedule");
        }
    }

    /// OCHRE schedule.py:390-391: when Basement Lighting equipment exists and
    /// the schedule file has `lighting_interior` but not `lighting_basement`,
    /// the interior column is copied so basement lighting follows the
    /// interior profile.
    #[test]
    fn basement_lighting_uses_interior_csv_column_when_basement_column_absent() {
        let mut schedule = make_schedule_with_lighting_column(&[0.02, 0.01, 0.005]);
        // Powered specs: the subject here is the column copy, not the
        // power determination, and an auto-created Indoor Lighting spec
        // would carry no annual energy and fail the resolve.
        let mut specs = vec![
            make_spec("Indoor Lighting", 100.0),
            make_spec("Basement Lighting", 100.0),
        ];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed");

        let basement_idx = schedule
            .column_index
            .get("lighting_basement")
            .expect("lighting_basement column must be copied from lighting_interior");
        let interior_idx = schedule.column_index["lighting_interior"];
        assert_eq!(
            schedule.columns[*basement_idx], schedule.columns[interior_idx],
            "copied lighting_basement column must match lighting_interior values"
        );
        assert!(
            schedule.columns[*basement_idx].shares_storage_with(&schedule.columns[interior_idx]),
            "the basement copy shares the interior column's allocation"
        );
        let basement = specs
            .iter()
            .find(|s| s.name == "Basement Lighting")
            .expect("Basement Lighting spec");
        assert_eq!(
            basement
                .parameters
                .get("power_schedule_source")
                .and_then(Value::as_str),
            Some("column"),
            "Basement Lighting must resolve its power schedule from the copied column"
        );
    }

    /// The copy is scoped to Basement Lighting equipment: no basement spec,
    /// no `lighting_basement` column.
    #[test]
    fn interior_lighting_column_not_copied_without_basement_spec() {
        let mut schedule = make_schedule_with_lighting_column(&[0.02, 0.01, 0.005]);
        let mut specs = vec![make_spec("Indoor Lighting", 100.0)];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed");

        assert!(
            !schedule.column_index.contains_key("lighting_basement"),
            "lighting_interior must not be copied without a Basement Lighting spec"
        );
    }

    /// An explicit `lighting_basement` column is never overwritten by the
    /// interior column.
    #[test]
    fn basement_lighting_column_not_overwritten_by_interior_copy() {
        let start =
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("valid datetime");
        let timestamps = (0..3)
            .map(|i| start + Duration::hours(i as i64))
            .collect::<Vec<_>>();
        let mut column_index = HashMap::new();
        column_index.insert("lighting_interior".to_string(), 0);
        column_index.insert("lighting_basement".to_string(), 1);
        let mut schedule = ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: vec![
                "lighting_interior".to_string(),
                "lighting_basement".to_string(),
            ],
            columns: vec![
                ScheduleColumn::from_values(vec![0.02, 0.01, 0.005]),
                ScheduleColumn::from_values(vec![0.9, 0.8, 0.7]),
            ],
            column_index,
            source_step_secs: 3600,
            column_aggregations: vec![
                crate::ColumnAggregation::Mean,
                crate::ColumnAggregation::Mean,
            ],
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        };
        let basement_original = schedule.columns[1].clone();
        // Powered specs: the subject here is column preservation, not the
        // power determination.
        let mut specs = vec![
            make_spec("Indoor Lighting", 100.0),
            make_spec("Basement Lighting", 100.0),
        ];

        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
        )
        .expect("inject_schedule_into_specs should succeed");

        assert_eq!(
            schedule.columns[1], basement_original,
            "explicit lighting_basement column must be preserved"
        );
        assert_eq!(
            schedule
                .column_names
                .iter()
                .filter(|name| name.as_str() == "lighting_basement")
                .count(),
            1,
            "lighting_basement must not be duplicated by the interior copy"
        );
    }

    /// Builds the CSV column map from a schedule file's header line.
    fn header_map(path: &std::path::Path) -> HashMap<String, usize> {
        let header = std::fs::read_to_string(path)
            .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
        let line = header
            .lines()
            .next()
            .unwrap_or_else(|| panic!("{} has a header line", path.display()));
        line.split(',')
            .enumerate()
            .map(|(i, name)| (name.trim().trim_matches('"').to_string(), i))
            .collect()
    }

    /// Every schedule column in the fixture tree (ResStock, parity and the
    /// BEopt example) is read by the engine or stated as not used: the
    /// unknown-column check returns nothing for all of them.
    #[test]
    fn fixture_schedule_columns_are_all_known() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");

        let mut schedule_files: Vec<std::path::PathBuf> = Vec::new();
        let resstock = root.join("tests/fixtures/resstock");
        if resstock.is_dir() {
            for year in std::fs::read_dir(&resstock).expect("resstock years") {
                let year = year.expect("year entry").path();
                if !year.is_dir() {
                    continue;
                }
                for bldg in std::fs::read_dir(&year).expect("resstock buildings") {
                    let bldg = bldg.expect("bldg entry").path();
                    let schedules = bldg.join("in.schedules.csv");
                    if schedules.is_file() {
                        schedule_files.push(schedules);
                    }
                }
            }
        }
        let parity = root.join("tests/fixtures/parity");
        if parity.is_dir() {
            for case in std::fs::read_dir(&parity).expect("parity cases") {
                let case = case.expect("case entry").path();
                let schedule = case.join("schedule.csv");
                if schedule.is_file() {
                    schedule_files.push(schedule);
                }
            }
        }
        let beopt = root.join("data/examples/BEopt_example_schedule.csv");
        if beopt.is_file() {
            schedule_files.push(beopt);
        }
        assert!(
            schedule_files.len() >= 40,
            "the fixture census must find the schedule files, found {}",
            schedule_files.len()
        );

        for file in &schedule_files {
            let map = header_map(file);
            let unknown = find_unknown_schedule_columns(&map);
            assert!(
                unknown.is_empty(),
                "{} carries unknown schedule columns {unknown:?}",
                file.display()
            );
        }
    }

    /// An unknown column warns through the collector, naming the column, and
    /// does not fail the injection.
    #[test]
    fn unknown_schedule_column_warns_naming_it() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let fixture = root.join("tests/fixtures/parity/cz4a_ashp_hpwh/schedule.csv");
        let csv = std::fs::read_to_string(&fixture).expect("read the parity schedule");
        let rows: Vec<String> = csv
            .lines()
            .enumerate()
            .map(|(i, line)| {
                if i == 0 {
                    format!("{line},lighting_interor")
                } else {
                    format!("{line},0.0")
                }
            })
            .collect();
        let dir = tempdir().expect("temp dir");
        let path = dir.path().join("schedule.csv");
        std::fs::write(&path, rows.join("\n")).expect("write modified schedule");

        let mut schedule = crate::parse_schedule_csv(&path, &[], None, None)
            .expect("the modified parity schedule parses");
        let mut specs: Vec<EquipmentSpec> = Vec::new();
        let mut warnings: Vec<Warning> = Vec::new();
        inject_schedule_into_specs(
            &mut specs,
            &mut schedule,
            None,
            &DefaultsStore::empty(),
            &mut warnings,
        )
        .expect("an unknown column is a warning, not an error");

        let schedule_warnings: Vec<&Warning> = warnings
            .iter()
            .filter(|w| {
                w.source.as_ref() == "schedule" && w.message.contains("no entry in COLUMN_MAPPINGS")
            })
            .collect();
        assert_eq!(
            schedule_warnings.len(),
            1,
            "one unknown-column warning for the one unknown column, got {warnings:?}"
        );
        assert!(
            schedule_warnings[0].message.contains("lighting_interor"),
            "the warning names the column: {}",
            schedule_warnings[0].message
        );
    }

    /// Census over every checked-in HPXML: the equipment specs whose power
    /// schedule has no source (no schedule CSV column, no HPXML fractions, no
    /// default profile) are exactly the pinned list. Each entry ran at a
    /// constant power under a "THIS MAY BE INCORRECT" log line before that
    /// fallback became the three-source error; the list is the record of
    /// which specs the error can surface when the run's schedule file lacks
    /// their column. Files that do not parse as HPXML have no specs and are
    /// counted, not silently skipped.
    #[test]
    fn census_specs_without_any_schedule_source_across_checked_in_hpxmls() {
        use std::path::{Path, PathBuf};

        fn collect_xmls(dir: &Path, out: &mut Vec<PathBuf>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .expect("read fixture directory")
                .map(|entry| entry.expect("fixture directory entry").path())
                .collect();
            entries.sort();
            for entry in entries {
                if entry.is_dir() {
                    collect_xmls(&entry, out);
                } else if entry.extension().is_some_and(|ext| ext == "xml") {
                    out.push(entry);
                }
            }
        }

        let fixtures_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
        let mut xml_paths = Vec::new();
        collect_xmls(&fixtures_root, &mut xml_paths);
        assert!(
            xml_paths.len() > 40,
            "the census must walk the checked-in HPXML corpus, found {}",
            xml_paths.len()
        );

        let defaults_dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults");
        let profiles = super::load_default_profiles(&defaults_dir)
            .expect("the shipped defaults CSV must load");
        let defaults = DefaultsStore::load(&defaults_dir).expect("the shipped defaults load");

        let mut unreachable: Vec<String> = Vec::new();
        let mut unparsed: Vec<String> = Vec::new();
        let mut unresolved: Vec<String> = Vec::new();
        let mut power_specs_considered = 0usize;
        for path in &xml_paths {
            let Ok(building) = crate::parse_hpxml(path) else {
                unparsed.push(
                    path.strip_prefix(&fixtures_root)
                        .expect("the walked paths live under the fixtures root")
                        .display()
                        .to_string(),
                );
                continue;
            };
            let mut warnings: Vec<Warning> = Vec::new();
            // A fixture whose equipment cannot resolve standalone (it needs
            // the weather site or patches its own test supplies) has no
            // census here: it is counted in `unresolved`, pinned below, so a
            // resolve failure is never silently eaten.
            let specs = match crate::resolve_equipment(
                &building,
                building.climate_zone_iecc.as_deref(),
                None,
                &defaults,
                None,
                &mut warnings,
            ) {
                Ok(specs) => specs,
                Err(_) => {
                    unresolved.push(
                        path.strip_prefix(&fixtures_root)
                            .expect("the walked paths live under the fixtures root")
                            .display()
                            .to_string(),
                    );
                    continue;
                }
            };
            for spec in &specs {
                let Some(mapping) = super::COLUMN_MAPPINGS.iter().find(|m| {
                    matches!(m.category, super::ScheduleCategory::Power)
                        && m.equipment_name == spec.name
                }) else {
                    continue;
                };
                power_specs_considered += 1;
                if super::resolve_hpxml_profile(spec).is_none()
                    && profiles.find(mapping.equipment_name).is_none()
                {
                    let relative = path
                        .strip_prefix(&fixtures_root)
                        .expect("the walked paths live under the fixtures root")
                        .display()
                        .to_string();
                    unreachable.push(format!("{relative}: {}", spec.name));
                }
            }
        }
        unreachable.sort();
        unreachable.dedup();
        assert!(
            power_specs_considered > 100,
            "the census must examine the corpus's power specs, saw {power_specs_considered}"
        );
        println!(
            "census: {power_specs_considered} power specs across {} checked-in \
             HPXMLs, {} with no schedule source of any kind",
            xml_paths.len() - unparsed.len() - unresolved.len(),
            unreachable.len()
        );

        let pinned: Vec<String> = Vec::new();
        assert_eq!(
            unreachable, pinned,
            "the no-source census moved: every new entry is a spec the \
             three-source error can now fail construction on"
        );
        // The full dwelling entrance (schema and domain validation) rejects
        // this fixture; it is exercised only through the raw string parser
        // in the defaults regressions, so it has no census here.
        assert_eq!(
            unparsed,
            vec!["hpxml/ochre_samples/base-enclosure-windows-physical-properties.xml".to_string()],
            "the set of fixture XMLs the dwelling entrance cannot parse moved"
        );
        // These ResStock homes resolve only with the data patches their
        // runs supply (site location and equipment metadata), never
        // standalone; their census is their own run's business.
        assert_eq!(
            unresolved,
            [
                "resstock/2024.2/bldg0000002/home.xml",
                "resstock/2024.2/bldg0000004/home.xml",
                "resstock/2024.2/bldg0000005/home.xml",
                "resstock/2024.2/bldg0000006/home.xml",
                "resstock/2024.2/bldg0000007/home.xml",
                "resstock/2024.2/bldg0000008/home.xml",
                "resstock/2024.2/bldg0000010/home.xml",
                "resstock/2024.2/bldg0174177/home.xml",
                "resstock/2024.2/bldg0449186/home.xml",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<String>>(),
            "the set of fixture HPXMLs that cannot resolve without their \
             run's data patches moved"
        );
    }

    /// The occupancy provenance contract pins the vendored OCHRE defaults
    /// CSV's bytes (see [`DEFAULT_SCHEDULES_CSV`]): a submodule bump or a
    /// hand edit that moves the file fails here, so the hash the contract
    /// documents and the tree stay the same. The file lives in the OCHRE
    /// submodule; the test needs it checked out
    /// (`git submodule update --init vendors/OCHRE`).
    #[test]
    fn vendored_default_schedule_csv_matches_the_pinned_sha256() {
        use sha2::{Digest, Sha256};

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../vendors/OCHRE/ochre/defaults/Default Schedule Parameters.csv");
        let bytes = std::fs::read(&path).unwrap_or_else(|err| {
            panic!(
                "the vendored OCHRE defaults CSV at {} is unreadable (is the \
                 submodule checked out?): {err}",
                path.display()
            )
        });
        let digest = Sha256::digest(&bytes);
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "beb779009391304122dca1dcb6345acd81c1df506e4db17d845a1eeadf7151c0"
        );
    }

    /// The vendored OCHRE defaults directory the pin tests read: the same
    /// file the sha256 tripwire above pins, through the submodule checkout.
    fn vendored_defaults_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendors/OCHRE/ochre/defaults")
    }

    fn vendored_default_schedules_csv_path() -> std::path::PathBuf {
        vendored_defaults_dir().join(super::DEFAULT_SCHEDULES_CSV)
    }

    /// One raw row of the vendored CSV: (schedule name, element, values,
    /// data source). The profile parser skips the rows whose OCHRE Name is
    /// "N/A" or empty, so the citation census and the Table C.3(2)
    /// coefficient pins, which must cover every row including those, read
    /// the file's raw records through the engine's own record-span reader.
    fn vendored_default_schedules_rows() -> Vec<(String, String, String, String)> {
        let content = std::fs::read_to_string(vendored_default_schedules_csv_path())
            .expect("the vendored OCHRE defaults CSV is readable (is the submodule checked out?)");
        let (content, mut reader) = super::csv_record_reader(&content);
        let mut record = csv::StringRecord::new();
        super::next_record_span(&mut reader, &mut record, content)
            .expect("the vendored OCHRE defaults CSV parses");
        let mut rows = Vec::new();
        while super::next_record_span(&mut reader, &mut record, content)
            .expect("the vendored OCHRE defaults CSV parses")
            .is_some()
        {
            let fields: Vec<&str> = record.iter().collect();
            assert!(
                fields.len() >= 5,
                "a vendored CSV row has fewer than five fields: {fields:?}"
            );
            rows.push((
                fields[0].trim().to_string(),
                fields[1].trim().to_string(),
                fields[4].trim().to_string(),
                fields
                    .get(5)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default(),
            ));
        }
        rows
    }

    fn row_values(raw: &[(String, String, String, String)], name: &str, element: &str) -> Vec<f64> {
        let (_, _, values, _) = raw
            .iter()
            .find(|(s, e, _, _)| s == name && e == element)
            .unwrap_or_else(|| panic!("the vendored CSV has no row {name}/{element}"));
        values
            .split(',')
            .map(|token| {
                super::parse_trimmed_f64(token).unwrap_or_else(|| {
                    panic!("the row {name}/{element} has a value that does not parse: {token}")
                })
            })
            .collect()
    }

    /// The tier-3 "Occupancy" profile's hourly fractions are the published
    /// values: Table C.3(5) of ANSI/RESNET/ICC 301-2022 Addendum C. The
    /// public witness is the OS-HPXML v1.12.0 documentation's Default
    /// Schedules table
    /// (https://openstudio-hpxml.readthedocs.io/en/v1.12.0/workflow_inputs.html),
    /// whose occupants weekday and weekend rows quote these 24 fractions in
    /// full (verified against the fetched v1.12.0 page). In the vendored
    /// CSV's Data Source column 12 rows cite Table C.3(5) (the occupancy,
    /// general water use, ceiling fan, hot-water fixtures and
    /// demand-controlled recirculation rows; the census test pins the
    /// count); the profile's monthly multipliers row is an all-1.0 row and
    /// carries no citation, one of the 19 uncited rows its own test names.
    /// The pins read the raw rows because the strict profile loader
    /// rejects the upstream file itself: the vendored ceiling_fan profile
    /// has no monthly row, which the engine's shipped copy
    /// (`python/hares/defaults`) completes (and derives its own weekend
    /// fractions from), so the parsed route is exercised there, not here.
    /// The Addendum C standard text itself is UNVERIFIABLE-WEB (the
    /// operator supplies it from library access); the docs page is the
    /// witness. A changed fraction fails here before it can move a
    /// generated schedule.
    #[test]
    fn occupancy_profile_fractions_pin_the_c35_table_values() {
        let raw = vendored_default_schedules_rows();
        let expected = [
            0.035, 0.035, 0.035, 0.035, 0.035, 0.059, 0.082, 0.055, 0.027, 0.014, 0.014, 0.014,
            0.014, 0.014, 0.019, 0.027, 0.041, 0.055, 0.068, 0.082, 0.082, 0.070, 0.053, 0.035,
        ];
        assert_eq!(
            row_values(&raw, "occupants", "WeekdayScheduleFractions").as_slice(),
            &expected[..],
            "the Occupancy weekday fractions moved off the published Table C.3(5) row"
        );
        assert_eq!(
            row_values(&raw, "occupants", "WeekendScheduleFractions").as_slice(),
            &expected[..],
            "the Occupancy weekend fractions moved off the published Table C.3(5) row"
        );
        assert_eq!(
            row_values(&raw, "occupants", "MonthlyScheduleMultipliers").as_slice(),
            &[1.0; 12][..],
            "the Occupancy monthly multipliers moved off the all-1.0 row"
        );
    }

    /// The lighting profiles' published values: the hourly fractions are
    /// Table C.3(3) of ANSI/RESNET/ICC 301-2022 Addendum C (6 rows in the
    /// vendored CSV: the indoor, exterior and garage profiles' weekday and
    /// weekend rows) and the monthly multipliers are Table C.3(4) (3 rows,
    /// one per lighting profile, shared values). The OS-HPXML v1.12.0
    /// documentation's Default Schedules table quotes every one of these
    /// rows in full (verified against the fetched v1.12.0 page). The pins
    /// read the raw rows (see the occupancy pin for why). The engine's
    /// shipped copy of the table (`python/hares/defaults`) derives its own
    /// weekend fractions from these and cites the derivations there; this
    /// pin is the vendored upstream file's published rows.
    #[test]
    fn lighting_profiles_pin_the_c33_fractions_and_c34_multipliers() {
        let raw = vendored_default_schedules_rows();

        let indoor_fractions = [
            0.012, 0.010, 0.010, 0.010, 0.011, 0.018, 0.030, 0.038, 0.041, 0.041, 0.039, 0.037,
            0.036, 0.035, 0.037, 0.041, 0.050, 0.065, 0.086, 0.106, 0.110, 0.079, 0.040, 0.018,
        ];
        let exterior_fractions = [
            0.040, 0.037, 0.037, 0.035, 0.035, 0.039, 0.044, 0.041, 0.031, 0.025, 0.024, 0.024,
            0.025, 0.028, 0.030, 0.035, 0.044, 0.056, 0.064, 0.068, 0.070, 0.065, 0.056, 0.047,
        ];
        let garage_fractions = [
            0.023, 0.019, 0.015, 0.017, 0.021, 0.031, 0.042, 0.041, 0.034, 0.029, 0.027, 0.025,
            0.021, 0.021, 0.021, 0.026, 0.031, 0.044, 0.084, 0.117, 0.113, 0.096, 0.063, 0.039,
        ];
        let multipliers = [
            1.19, 1.11, 1.02, 0.93, 0.84, 0.80, 0.82, 0.88, 0.98, 1.07, 1.16, 1.20,
        ];

        assert_eq!(
            row_values(
                &raw,
                "lighting_interior",
                "InteriorWeekdayScheduleFractions"
            )
            .as_slice(),
            &indoor_fractions[..],
            "the Indoor Lighting weekday fractions moved off the published Table C.3(3) row"
        );
        assert_eq!(
            row_values(
                &raw,
                "lighting_interior",
                "InteriorWeekendScheduleFractions"
            )
            .as_slice(),
            &indoor_fractions[..],
            "the Indoor Lighting weekend fractions moved off the published Table C.3(3) row"
        );
        assert_eq!(
            row_values(
                &raw,
                "lighting_exterior",
                "ExteriorWeekdayScheduleFractions"
            )
            .as_slice(),
            &exterior_fractions[..],
            "the Exterior Lighting weekday fractions moved off the published Table C.3(3) row"
        );
        assert_eq!(
            row_values(
                &raw,
                "lighting_exterior",
                "ExteriorWeekendScheduleFractions"
            )
            .as_slice(),
            &exterior_fractions[..],
            "the Exterior Lighting weekend fractions moved off the published Table C.3(3) row"
        );
        assert_eq!(
            row_values(&raw, "lighting_garage", "GarageWeekdayScheduleFractions").as_slice(),
            &garage_fractions[..],
            "the Garage Lighting weekday fractions moved off the published Table C.3(3) row"
        );
        assert_eq!(
            row_values(&raw, "lighting_garage", "GarageWeekendScheduleFractions").as_slice(),
            &garage_fractions[..],
            "the Garage Lighting weekend fractions moved off the published Table C.3(3) row"
        );
        for (name, element) in [
            ("lighting_interior", "InteriorMonthlyScheduleMultipliers"),
            ("lighting_exterior", "ExteriorMonthlyScheduleMultipliers"),
            ("lighting_garage", "GarageMonthlyScheduleMultipliers"),
        ] {
            assert_eq!(
                row_values(&raw, name, element).as_slice(),
                &multipliers[..],
                "the {name} monthly multipliers moved off the published Table C.3(4) row"
            );
        }
    }

    /// The refrigerator coefficient rows are Table C.3(2) of
    /// ANSI/RESNET/ICC 301-2022 Addendum C (4 rows in the vendored CSV: the
    /// refrigerator and extra_refrigerator constant and temperature
    /// coefficients), published on the OS-HPXML v1.12.0 documentation's
    /// Default Schedules table (verified against the fetched v1.12.0
    /// page). Their OCHRE Name is "N/A", so the profile parser skips them
    /// and the pins read the raw rows; the two constant rows differ in
    /// exactly one sign (hour 19: +0.077 for the refrigerator,
    /// -0.077 for the extra refrigerator). The standard text itself is
    /// UNVERIFIABLE-WEB; the docs page is the witness.
    #[test]
    fn refrigerator_coefficient_rows_pin_the_c32_values() {
        let raw = vendored_default_schedules_rows();

        let refrigerator_constant = [
            -0.487, -0.340, -0.370, -0.361, -0.515, -0.684, -0.471, -0.159, -0.079, -0.417, -0.411,
            -0.386, -0.240, -0.314, -0.160, -0.121, -0.469, -0.412, -0.091, 0.077, -0.118, -0.247,
            -0.445, -0.544,
        ];
        let extra_refrigerator_constant = [
            -0.487, -0.340, -0.370, -0.361, -0.515, -0.684, -0.471, -0.159, -0.079, -0.417, -0.411,
            -0.386, -0.240, -0.314, -0.160, -0.121, -0.469, -0.412, -0.091, -0.077, -0.118, -0.247,
            -0.445, -0.544,
        ];
        let temperature = [
            0.019, 0.016, 0.017, 0.016, 0.018, 0.021, 0.019, 0.015, 0.015, 0.019, 0.018, 0.018,
            0.016, 0.017, 0.015, 0.015, 0.020, 0.020, 0.017, 0.014, 0.016, 0.017, 0.019, 0.020,
        ];

        assert_eq!(
            row_values(&raw, "refrigerator", "ConstantScheduleCoefficients").as_slice(),
            &refrigerator_constant[..],
            "the refrigerator constant coefficients moved off the published Table C.3(2) row"
        );
        assert_eq!(
            row_values(&raw, "extra_refrigerator", "ConstantScheduleCoefficients").as_slice(),
            &extra_refrigerator_constant[..],
            "the extra_refrigerator constant coefficients moved off the published Table C.3(2) row"
        );
        assert_eq!(
            row_values(&raw, "refrigerator", "TemperatureScheduleCoefficients").as_slice(),
            &temperature[..],
            "the refrigerator temperature coefficients moved off the published Table C.3(2) row"
        );
        assert_eq!(
            row_values(
                &raw,
                "extra_refrigerator",
                "TemperatureScheduleCoefficients"
            )
            .as_slice(),
            &temperature[..],
            "the extra_refrigerator temperature coefficients moved off the published Table C.3(2) row"
        );
    }

    /// Pins the vendored default-profiles CSV's 87-row `Data Source` breakdown
    /// (88 lines: one header plus 87 data rows): 12 rows citing ANSI/RESNET 301
    /// Addendum C Table C.3(5), 12 Table C.3(1), 6 Table C.3(3), 4 Table C.3(2),
    /// 3 Table C.3(4), 2 Equation 4.2-43a, 29 rows citing Figures 16, 23, or 24
    /// of the 2010 Building America House Simulation Protocols (BAHSP), and 19
    /// uncited rows. No row cites ATUS: the file carries the 301 Addendum C and
    /// BAHSP fraction profiles, not Markov chain data. Any re-sourcing, new
    /// citation form, or added uncited row fails this census.
    #[test]
    fn citation_census_pins_vendored_data_source_counts() {
        let rows = vendored_default_schedules_rows();
        assert_eq!(
            rows.len(),
            87,
            "the vendored CSV's data-row count moved (88 lines: one header plus 87 rows)"
        );

        let mut counts = [0usize; 8]; // C.3(5), C.3(1), C.3(3), C.3(2), C.3(4), the equation, BAHSP, uncited
        for (name, element, _, source) in &rows {
            if source.contains("Table C.3(5)") {
                counts[0] += 1;
            } else if source.contains("Table C.3(1)") {
                counts[1] += 1;
            } else if source.contains("Table C.3(3)") {
                counts[2] += 1;
            } else if source.contains("Table C.3(2)") {
                counts[3] += 1;
            } else if source.contains("Table C.3(4)") {
                counts[4] += 1;
            } else if source.contains("Equation 4.2-43a") {
                counts[5] += 1;
            } else if source.contains("BAHSP") {
                counts[6] += 1;
            } else if source.is_empty() {
                counts[7] += 1;
            } else {
                panic!(
                    "the row {name}/{element} carries a Data Source the census does not know: {source}"
                );
            }
        }

        let [c35, c31, c33, c32, c34, equation, bahsp, uncited] = counts;
        assert_eq!(c35, 12, "the Table C.3(5) row count moved");
        assert_eq!(c31, 12, "the Table C.3(1) row count moved");
        assert_eq!(c33, 6, "the Table C.3(3) row count moved");
        assert_eq!(c32, 4, "the Table C.3(2) row count moved");
        assert_eq!(c34, 3, "the Table C.3(4) row count moved");
        assert_eq!(equation, 2, "the Equation 4.2-43a row count moved");
        assert_eq!(
            bahsp, 29,
            "the 2010 BAHSP figure row count moved (Figures 16, 23 and 24)"
        );
        assert_eq!(uncited, 19, "the uncited row count moved");
        assert_eq!(
            c35 + c31 + c33 + c32 + c34 + equation + bahsp + uncited,
            87,
            "the census must cover every data row"
        );
    }

    /// The 19 uncited rows, enumerated by name (row 57's landed wording:
    /// "19 of 87 rows carry none, counted and named"). They are the
    /// all-1.0 monthly multiplier rows, the holiday lighting fractions and
    /// the vehicle schedules among them. A new row without a citation, or
    /// a re-citation of one of these, fails here.
    #[test]
    fn uncited_rows_of_the_vendored_csv_are_enumerated_and_named() {
        let rows = vendored_default_schedules_rows();
        let mut uncited: Vec<(String, String)> = rows
            .iter()
            .filter(|(_, _, _, source)| source.is_empty())
            .map(|(name, element, _, _)| (name.clone(), element.clone()))
            .collect();
        uncited.sort();

        let expected: Vec<(String, String)> = [
            ("clothes_dryer", "MonthlyScheduleMultipliers"),
            ("clothes_washer", "MonthlyScheduleMultipliers"),
            ("cooking_range", "MonthlyScheduleMultipliers"),
            ("dishwasher", "MonthlyScheduleMultipliers"),
            ("fuel_loads_fireplace", "MonthlyScheduleMultipliers"),
            ("fuel_loads_grill", "MonthlyScheduleMultipliers"),
            ("fuel_loads_lighting", "MonthlyScheduleMultipliers"),
            (
                "general_water_use",
                "GeneralWaterUseMonthlyScheduleMultipliers",
            ),
            (
                "hot_water_fixtures",
                "WaterFixturesMonthlyScheduleMultipliers",
            ),
            (
                "hot_water_recirculation_pump",
                "RecirculationPumpMonthlyScheduleMultipliers",
            ),
            ("lighting_exterior_holiday", "WeekdayScheduleFractions"),
            ("lighting_exterior_holiday", "WeekendScheduleFractions"),
            ("occupants", "MonthlyScheduleMultipliers"),
            ("plug_loads_other", "MonthlyScheduleMultipliers"),
            ("plug_loads_tv", "MonthlyScheduleMultipliers"),
            ("plug_loads_vehicle", "MonthlyScheduleMultipliers"),
            ("plug_loads_vehicle", "WeekdayScheduleFractions"),
            ("plug_loads_vehicle", "WeekendScheduleFractions"),
            ("plug_loads_well_pump", "MonthlyScheduleMultipliers"),
        ]
        .iter()
        .map(|(name, element)| (name.to_string(), element.to_string()))
        .collect();

        assert_eq!(
            uncited, expected,
            "the uncited rows moved: every row without a citation is named here"
        );
    }

    /// Combining a normalized-to-zero appliance with a positive one keeps the
    /// exact `+0.0` the materialized sum produced: a `-0.0` row in the
    /// positive appliance stays `+0.0` after the zero contribution is added.
    #[test]
    fn combining_a_zero_appliance_draw_preserves_signed_zero_parity() {
        let source = ScheduleColumn::from_values(vec![-0.0, 0.5]);
        let positive = ScheduleColumn::scaled_div(&source, 2.0, 60.0);
        let zero = ScheduleColumn::constant(0.0, 2);

        // A zero-normalized washer beside a positive dishwasher.
        let column = super::combine_appliance_draws(
            Some((zero.clone(), None)),
            Some((source.clone(), Some(2.0))),
        )
        .expect("one present appliance combines");
        for row in 0..2 {
            let expected = 0.0 + positive.get(row);
            assert_eq!(
                column.get(row).to_bits(),
                expected.to_bits(),
                "row {row}: the zero contribution must add an exact +0.0"
            );
        }

        // Both zero-normalized: an all-zero constant, every row a positive
        // zero.
        let both_zero =
            super::combine_appliance_draws(Some((zero.clone(), None)), Some((zero, None)))
                .expect("both present appliances combine");
        assert!(
            both_zero.iter().all(|v| v == 0.0 && v.is_sign_positive()),
            "both zero-normalized profiles yield an all positive-zero column"
        );
    }
}
