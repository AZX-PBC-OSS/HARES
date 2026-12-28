//! Shared physical constants with authoritative citations.
//!
//! All values cite their primary source. Downstream crates should import
//! from here rather than defining their own copies.
//!
//! ## Moisture mass balance convention
//!
//! All moisture mass balance computations use the 0°C ASHRAE reference
//! (2,501 kJ/kg). The 20°C reference constant (`LATENT_HEAT_VAPORISATION_J_KG`)
//! is retained for informational comparison only and must NOT be used in any
//! moisture mass balance computation.

use hares_types::FluidType;

// --- Gravity and Airflow ---

/// Standard gravitational acceleration [m/s^2].
///
/// International System of Units standard gravity, exact by definition
/// (CGPM 1901): 9.80665 m/s^2. Used by buoyancy-driven airflow models,
/// including the Brown and Solvason doorway exchange and the natural
/// ventilation AirflowNetwork aperture integration.
pub const GRAVITY_STANDARD_M_S2: f64 = 9.80665;

/// Default sharp-edged doorway discharge coefficient [-].
///
/// Brown and Solvason (1962), NRC Paper No. 170 / International Journal of
/// Heat and Mass Transfer 5(9):859-868, p. 861: the discharge coefficient
/// "ranges from about 0.6 for sharp-edged orifices to 0.8 for short tubes,
/// and up to 0.98 for trumpet shapes". A residential doorway is a
/// sharp-edged orifice, so the default is 0.60; callers may configure a
/// different value in (0.0, 1.0].
pub const DEFAULT_DOORWAY_DISCHARGE_COEFF: f64 = 0.60;

// --- Dry Air ---

/// Specific gas constant for dry air [J/(kg·K)].
/// ASHRAE HOF 2021 Ch.1. The ASHRAE value (287.058 J/(kg·K)) uses an
/// effective molar mass of 28.96546 g/mol that differs slightly from NIST
/// CODATA (R/M_air = 287.055, M = 28.9645 g/mol). HARES uses the ASHRAE
/// value for consistency with psychrometric literature.
pub const DRY_AIR_GAS_CONSTANT_J_KG_K: f64 = 287.058;

/// Specific heat of dry air at constant pressure [J/(kg·K)].
/// ASHRAE HOF 2021 Ch.1, Table 2 footnote, valid 0–60°C range.
pub const CP_DRY_AIR_J_KG_K: f64 = 1_006.0;

/// Specific heat of dry air at constant pressure [kJ/(kg·K)].
/// Same source as CP_DRY_AIR_J_KG_K, in kJ for psychrometric formulas.
pub const CP_DRY_AIR_KJ_KG_K: f64 = 1.006;

// --- Water Vapour ---

/// Ratio of molecular masses: M_water / M_dry_air = 18.015268 / 28.96546.
/// ASHRAE HOF 2021 Ch.1, Eq. 20. Often denoted ε in psychrometric literature.
/// The 2021 edition uses the updated dry-air molar mass 28.96546 g/mol
/// (previously 28.9645 g/mol in the 2017 edition).
pub const MOLECULAR_WEIGHT_RATIO_WATER_AIR: f64 = 0.621_945;

/// Inverse ratio: M_dry_air / M_water = 1/ε. Used in moist air density correction
/// per ASHRAE HOF 2021 Ch.1 Eq.28, which publishes the rounded coefficient
/// 1.607858. Compiler-computed as the exact reciprocal of
/// `MOLECULAR_WEIGHT_RATIO_WATER_AIR` (≈ 1.607859) — within 0.00008% of the
/// Eq.28 published round value and within numerical noise for all simulation paths.
pub const HUMIDITY_DENSITY_CORRECTION: f64 = 1.0 / MOLECULAR_WEIGHT_RATIO_WATER_AIR;

/// Latent heat of vaporisation at 0°C [kJ/kg].
///
/// ASHRAE HOF 2021 Ch.1, Table 2 at 0°C. Used in psychrometric enthalpy
/// (Eq.30) where h = cp_da×T + W×(h_fg + cp_v×T). The 0°C reference is
/// standard for moist-air enthalpy calculations across the full operating
/// range (−20 to 60°C).
///
/// OCHRE also uses 2501 kJ/kg (via psychrolib) for enthalpy. No deviation.
pub const LATENT_HEAT_VAPORISATION_0C_KJ_KG: f64 = 2_501.0;
/// Latent heat of vaporisation at 0°C [J/kg] -- matches OCHRE/psychrolib. Use
/// this when computing moisture fluxes that must be consistent with the humidity
/// solver (which also uses the 0°C reference).
pub const LATENT_HEAT_VAPORISATION_0C_J_KG: f64 = 2_501_000.0;

/// Latent heat of vaporisation at ~20°C [J/kg].
///
/// ASHRAE HOF 2021 Ch.1, Table 2 (interpolated at 20°C: 2454 kJ/kg, rounded
/// to 2450 for the conventional zone-balance approximation). Used in moisture
/// balance calculations where indoor conditions cluster near 20°C, giving a
/// more accurate latent load estimate than the 0°C reference value.
///
/// Deviation from OCHRE: OCHRE uses 2454 kJ/kg (psychrolib constant at 20°C)
/// in some paths. The ~0.2% difference is within measurement uncertainty.
pub const LATENT_HEAT_VAPORISATION_J_KG: f64 = 2_450_000.0;

/// Latent heat of sublimation at 0°C [kJ/kg].
/// ASHRAE HOF 2021 Ch.1, Table 2, ice surface.
pub const LATENT_HEAT_SUBLIMATION_KJ_KG: f64 = 2_830.0;

/// Specific heat of water vapour [kJ/(kg·K)].
/// ASHRAE HOF 2021 Ch.1, used in Eq. 30 (enthalpy).
pub const CP_WATER_VAPOUR_KJ_KG_K: f64 = 1.86;

// --- Liquid Water ---

/// Specific heat of liquid water [J/(kg·K)] at ~20–25°C.
///
/// EnergyPlus Engineering Reference uses 4180 J/(kg·K) as the fixed
/// specific heat for all water heating calculations (Psychrometrics.hh,
/// `CPHW` / `CPCW` functions, author Russell D. Taylor, April 1992).
/// This matches the ASHRAE HoF 2021 round value and is adopted here
/// for consistency with EnergyPlus.
///
/// Note: temperature-dependent cp ranges from 4182 J/(kg·K) at 20°C
/// to 4186 J/(kg·K) at 15°C per NIST; the 4180 approximation is
/// standard in building energy simulation.
pub const CP_LIQUID_WATER_J_KG_K: f64 = 4_180.0;

// --- Glycol / Refrigerant ---

/// Specific heat of 50% propylene glycol at 60°C [J/(kg·K)].
///
/// EnergyPlus FluidProperties.cc `DefaultPropGlyCpData`, concentration=0.5 row,
/// temperature index 19 (60°C): 3686 J/(kg·K). The table range at 50%
/// concentration over practical HVAC temperatures is 3_455–3_937 J/(kg·K)
/// (0–125°C). The rounded value 3_800 J/(kg·K) is the mid-range engineering
/// default used for single-zone residential simulation.
///
/// EnergyPlus FluidProperties.cc `DefaultEthGlyCpData`, concentration=0.5 row
/// gives an identical value of 3686 J/(kg·K) at 60°C, confirming the
/// approximation is reasonable for both glycol types.
pub const CP_PROP_GLYCOL_50PCT_J_KG_K: f64 = 3_800.0;

/// Specific heat of R-134a saturated liquid [J/(kg·K)] at typical residential
/// vapour-compression conditions.
///
/// ASHRAE Handbook of Refrigeration 2010, Chapter 30 — Thermophysical Properties
/// of Refrigerants, Table 9 (R-134a saturated properties): cp_liquid ≈ 1_430
/// J/(kg·K) at 30°C, ≈ 1_460 J/(kg·K) at 35°C, ≈ 1_490 J/(kg·K) at 40°C.
/// The rounded value 1_450 J/(kg·K) is the engineering default for the 35°C
/// design point typical of residential heat pump evaporator conditions.
pub const CP_R134A_SAT_LIQUID_J_KG_K: f64 = 1_450.0;

/// Specific heat capacity [J/(kg·K)] for the given working fluid type.
///
/// Sources:
/// - Water: 4_180 J/(kg·K) — ASHRAE HoF 2021 Ch.1; EnergyPlus `CPHW`.
/// - Glycol: 3_800 J/(kg·K) — EnergyPlus FluidProperties.cc
///   `DefaultPropGlyCpData`, 50% concentration at 60°C (3_686 J/(kg·K)
///   rounded to the mid-range engineering default for residential simulation).
/// - Refrigerant: 1_450 J/(kg·K) — ASHRAE Handbook of Refrigeration 2010
///   Ch.30 Table 9, R-134a saturated liquid at 35°C design point.
///
/// Matches the values used by `FluidSolverConfig::default()` in
/// `hares-envelope::fluid_solver` so that equipment supply temperature
/// calculations and fluid-solver energy balances use the same cp.
#[must_use]
#[inline]
pub fn cp_j_kg_k(fluid_type: FluidType) -> f64 {
    match fluid_type {
        FluidType::Water => CP_LIQUID_WATER_J_KG_K,
        FluidType::Glycol => CP_PROP_GLYCOL_50PCT_J_KG_K,
        FluidType::Refrigerant => CP_R134A_SAT_LIQUID_J_KG_K,
    }
}

// --- Atmosphere ---

/// Sea-level standard pressure (Pa). ISA 1976 / ICAO Doc 7488.
pub const SEA_LEVEL_PRESSURE_PA: f64 = 101_325.0;

/// ISA temperature lapse coefficient [1/m].
/// ISA 1976: p = p0 * (1 - L*h)^E where L = 2.25577e-5.
pub const ISA_LAPSE_COEFFICIENT: f64 = 2.255_77e-5;

/// ISA pressure exponent: E = g₀·M₀ / (R*·L).
///
/// U.S. Standard Atmosphere 1976 (NOAA-S/T 76-1562) Part 1 §1.2.5,
/// tropospheric layer (0–11 000 m):
///   g₀  = 9.80665 m/s²     — standard gravity (exact by definition)
///   M₀  = 0.0289644 kg/mol — mean molar mass of dry air at sea level
///   R*  = 8.31432 J/(mol·K)— USSA 1976 universal gas constant (intentionally
///          ～99.998% of the true value; see USSA 1976 §1.2.3 note)
///   L   = 0.0065 K/m       — tropospheric temperature lapse rate
///
/// → E = 9.80665 × 0.0289644 / (8.31432 × 0.0065) ≈ 5.2558761
///
/// Rounded to 8 significant figures from the full derivation value 5.2558761133….
/// EnergyPlus and ASHRAE HoF use the over-rounded 5.2559 (5 sig figs); HARES
/// stores the higher-precision USSA 1976 value. The practical difference at
/// 1 000 m is ～0.04 Pa — well within numerical noise.
pub const ISA_PRESSURE_EXPONENT: f64 = 5.255_876_1;

/// Minimum humidity ratio used as a floor guard in density calculations.
/// Prevents division by near-zero in moist air density formula.
pub const MIN_HUMIDITY_RATIO_DENSITY: f64 = 1e-5;

// --- Unit Conversions ---

/// Watts per ton of refrigeration. 1 ton = 12,000 BTU/h.
/// ASHRAE definition: 1 ton = 3516.8528... W.
pub const W_PER_TON: f64 = 3_516.852_842_066_667;

/// BTU/h per Watt. NIST exact conversion.
pub const BTU_PER_HR_PER_W: f64 = 3.412_141_633;

/// Cubic feet per minute to cubic meters per second conversion factor.
/// 1 ft^3 = 0.028_316_846_592 m^3 and 1 min = 60 s.
pub const CFM_TO_M3_S: f64 = 0.000_471_947_443_2;

/// US gallons per minute to kg/s water mass flow rate.
///
/// 1 US gallon = 3.785411784 L (NIST SP 811, exact); nominal water density
/// 1000 kg/m³. Used for tankless water heater minimum-flow threshold
/// conversion from GPM (user-facing) to kg/s (internal SI).
/// 1 GPM = 3.785411784 L/min × 1 kg/L / 60 s/min = 0.0630901964 kg/s.
pub const GALLONS_PER_MINUTE_TO_KG_PER_SECOND: f64 = 0.063_090_196_4;

/// Cubic meters per second to cubic feet per minute conversion factor.
pub const CFM_PER_M3_S: f64 = 1.0 / CFM_TO_M3_S;

/// Gas therms/hour to Watts conversion.
/// 1 US therm = 100,000 BTU_IT; 1 BTU_IT = 1055.055_852_62 J (NIST SP 811).
/// Conversion: 100_000 × 1055.055_852_62 / 3600 = 29_307.107_017_222_2 W per therm/hour.
/// Consistent with pint UnitRegistry used by OCHRE.
pub const GAS_THERMS_PER_HOUR_TO_W: f64 = 29_307.107_017_222_2;

/// kJ to J conversion factor.
pub const KJ_TO_J: f64 = 1_000.0;

/// kW to W conversion factor.
pub const KW_TO_W: f64 = 1_000.0;

// --- Time ---

/// Seconds per hour [s/h]. Exact by definition.
pub const SECONDS_PER_HOUR: f64 = 3_600.0;

/// Seconds per day [s/day]. Exact by definition.
pub const SECONDS_PER_DAY: f64 = 86_400.0;

/// Joules per kilowatt-hour [J/kWh]. 1 kWh = 1000 W × 3600 s = 3,600,000 J.
/// Exact by definition.
pub const J_PER_KWH: f64 = 3_600_000.0;

/// Minutes per day [min/day]. Exact by definition.
pub const MINUTES_PER_DAY: f64 = 1_440.0;

/// Hours per year [h/year]. ASHRAE 8760 h = 365 days × 24 h/day.
pub const HOURS_PER_YEAR: f64 = 8_760.0;
/// The non-leap year's seconds: 8760 h x 3600 s/h.
pub const SECONDS_PER_YEAR: f64 = 31_536_000.0;

/// Heating auxiliary operating hours per year [h/year].
///
/// ANSI/RESNET/ICC 301-2019 Equation 4.4-5/4.4-6 and DOE 10 CFR 430
/// Appendix N use 2080 h/yr when converting a heating system's annual
/// `ElectricAuxiliaryEnergy` (kWh/yr) to average auxiliary watts (fans,
/// pumps, controls), reflecting heating-season operation rather than
/// year-round continuous duty. OCHRE hvac.rb:1754 `get_default_boiler_eae`
/// applies this same divisor when converting boiler `ElectricAuxiliaryEnergy`
/// to watts.
pub const HEATING_AUXILIARY_HOURS_PER_YEAR: f64 = 2_080.0;

/// Boiler auxiliary operating hours per year [h/year].
///
/// Alias of [`HEATING_AUXILIARY_HOURS_PER_YEAR`], kept for callers that
/// name the boiler-specific case.
pub const BOILER_AUXILIARY_HOURS_PER_YEAR: f64 = HEATING_AUXILIARY_HOURS_PER_YEAR;

// --- Water Heater Performance Coefficients ---

/// UEF→EF linear regression slope for gas storage water heaters.
///
/// Maguire & Roberts (2020) NREL/TP-5500-68035 — derived from regression
/// analysis of ResStock waterheater.rb. Converts Uniform Energy Factor
/// (UEF, post-2015 DOE test procedure) to Energy Factor (EF, pre-2015
/// procedure) for gas-fired storage water heaters when only UEF is available.
///
/// EF = UEF_TO_EF_GAS_SLOPE × UEF + UEF_TO_EF_GAS_INTERCEPT
pub const UEF_TO_EF_GAS_SLOPE: f64 = 0.9066;

/// UEF→EF linear regression intercept for gas storage water heaters.
///
/// Maguire & Roberts (2020) NREL/TP-5500-68035. Paired with
/// `UEF_TO_EF_GAS_SLOPE` to convert UEF to EF for gas-fired storage
/// water heaters.
pub const UEF_TO_EF_GAS_INTERCEPT: f64 = 0.0711;

// --- Building Materials ---

/// Density of concrete [kg/m³].
///
/// ASHRAE HoF 2021 Ch. 33, Table 1 — Structural Concrete, 144 lb/ft³
/// converted to SI (144 × 16.0185 ≈ 2307 kg/m³). The ASHRAE-recommended
/// design value for heavyweight concrete with stone aggregate is
/// 2400 kg/m³, matching EnergyPlus's HeavyWeightConcrete material default.
pub const CONCRETE_DENSITY_KG_M3: f64 = 2400.0;

/// Specific heat capacity of concrete [J/(kg·K)].
///
/// ASHRAE HoF 2021 Ch. 33, Table 1 — standard value for concrete with
/// stone aggregate. Matches EnergyPlus's HeavyWeightConcrete default.
/// ASHRAE gives 840–920 J/(kg·K); 880 J/(kg·K) is the mid-range
/// engineering default used in residential energy simulation.
pub const CONCRETE_CP_J_KG_K: f64 = 880.0;

// --- Occupant Internal Gains ---

/// Total sensible heat gain per occupant [W/person].
///
/// ASHRAE HoF 2021 Ch.18 Table 1: 75 W sensible for seated adult office work.
/// Split into convective (70%) and radiative (30%) via OCCUPANT_CONVECTIVE_FRACTION and
/// OCCUPANT_RADIATIVE_FRACTION per ASHRAE HoF 2021 Ch.18 Table 1.
pub const OCCUPANT_SENSIBLE_GAIN_W: f64 = 75.0;

/// Latent heat gain per occupant [W/person].
///
/// ASHRAE HoF 2021 Ch.18 Table 1: 55 W latent for seated adult office work.
pub const OCCUPANT_LATENT_GAIN_W: f64 = 55.0;

/// Fraction of occupant sensible gain delivered as longwave radiation to surrounding
/// surfaces [-]. ASHRAE Handbook of Fundamentals 2021, Chapter 18, Table 1 specifies
/// approximately 30% radiative for typical residential occupancy (seated, light activity).
/// Applied to the sensible portion only; latent gain is entirely convective (moisture to air).
pub const OCCUPANT_RADIATIVE_FRACTION: f64 = 0.30;

/// Fraction of occupant sensible gain delivered as convection to the zone air node [-].
/// Complement of OCCUPANT_RADIATIVE_FRACTION: 1.0 − 0.30 = 0.70.
/// OCHRE treats the sensible gain as entirely convective (radiative = 0 by default);
/// this constant overrides that assumption to match ASHRAE HoF 2021 Ch.18 Table 1.
pub const OCCUPANT_CONVECTIVE_FRACTION: f64 = 0.70;

/// Stefan-Boltzmann constant [W/(m²·K⁴)].
/// NIST CODATA 2018: σ = 5.670374419 × 10⁻⁸ W·m⁻²·K⁻⁴.
pub const STEFAN_BOLTZMANN: f64 = 5.670_374_419e-8;

/// Linearised radiative heat transfer coefficient [W/(m²·K)].
///
/// `h_rad = 4·ε·σ·T³` — the first-order Taylor expansion of the
/// Stefan-Boltzmann radiation exchange about the pivot temperature `t_kelvin`.
/// Valid when the temperature difference between the two participating
/// surfaces is small compared to their absolute temperature (ΔT ≪ T).
///
/// ASHRAE HoF 2021 Ch.4 §4.3 "Radiation Heat Transfer"; Incropera et al.
/// *Fundamentals of Heat and Mass Transfer* 7th ed. §1.2.3 Eq.1.9.
///
/// * `emissivity` — surface emissivity [-], typically 0.84 (glass) or 0.90 (opaque)
/// * `t_kelvin`    -- linearisation pivot temperature (K); commonly 293.15 K (20°C)
#[must_use]
#[inline]
pub fn linearised_h_rad(emissivity: f64, t_kelvin: f64) -> f64 {
    4.0 * emissivity * STEFAN_BOLTZMANN * (t_kelvin * t_kelvin * t_kelvin)
}

/// Celsius to Kelvin offset (K).
/// ISA 1976 / NIST: T(K) = T(°C) + 273.15.
pub const CELSIUS_TO_KELVIN: f64 = 273.15;

/// Fahrenheit to Celsius offset.
pub const FAHRENHEIT_OFFSET: f64 = 32.0;

/// Fahrenheit to Celsius scale factor.
pub const FAHRENHEIT_SCALE: f64 = 5.0 / 9.0;

/// Density of liquid water as a function of temperature [kg/m³].
///
/// Kell (1975) rational polynomial, valid 0–80°C:
///   ρ(T) = [999.83952 + 16.945176·T − 7.9870401e-3·T²
///           − 46.170461e-6·T³ + 105.56302e-9·T⁴ − 280.54253e-12·T⁵]
///           / (1 + 16.879850e-3·T)
///
/// Reference: Kell, G.S. (1975). "Density, thermal expansivity, and
/// compressibility of liquid water from 0° to 150°C." J. Chem. Eng. Data,
/// 20(1), 97–105. Matches NIST IAPWS tabulated values within ±0.05 kg/m³
/// over 0–80°C.
///
/// `t_celsius`: liquid water temperature in °C; valid range 0–80°C.
pub fn water_density_kg_m3(t_celsius: f64) -> f64 {
    let t = t_celsius;
    let numerator = 999.83952 + 16.945_176 * t - 7.987_040_1e-3 * t * t - 46.170_461e-6 * t * t * t
        + 105.563_02e-9 * t * t * t * t
        - 280.542_53e-12 * t * t * t * t * t;
    let denominator = 1.0 + 16.879_850e-3 * t;
    numerator / denominator
}

// --- Thermostat Setpoint Plausibility ---

/// The lowest plausible resolved thermostat setpoint, in °C.
///
/// The plausibility bound a schedule-resolved setpoint must lie within at
/// construction. The OS-HPXML detailed-schedule convention carries the
/// thermostat setpoint columns in degrees Fahrenheit (converted at the
/// parse), so a Celsius file read under that convention lands an order
/// of magnitude outside every habitable setpoint - the check's purpose
/// is to fail that file at construction, naming the column and the
/// value, instead of driving the HVAC at it. 5 °C is above any
/// legitimate heating setpoint's freeze-protection floor and well below
/// any cooling setpoint; OS-HPXML's own manual-thermostat defaults
/// (68 °F heating, 78 °F cooling) sit far inside the band.
pub const SETPOINT_PLAUSIBILITY_MIN_C: f64 = 5.0;

/// The highest plausible resolved thermostat setpoint, in °C.
///
/// The upper half of the plausibility band
/// [`SETPOINT_PLAUSIBILITY_MIN_C`] states the contract for. 40 °C is
/// above any residential heating setpoint (energy-saving setbacks stay
/// above 10 °C; comfort heating stays below 30 °C) and an order of
/// magnitude above the converted OS-HPXML defaults.
pub const SETPOINT_PLAUSIBILITY_MAX_C: f64 = 40.0;

/// The thermostat's heating-disabled setpoint, in °C.
///
/// The value a setpoint schedule hour carries to declare the heating side
/// disabled for that hour, and the value the thermostat's own
/// schedule-override path (`no_space_heating`) installs for a disabled
/// side. The zone temperature never reaches it, so the mode logic never
/// selects Heating and the ideal dispatch's comfort band never bounds the
/// zone from below. A setpoint plausibility check admits exactly this
/// value (and [`COOLING_DISABLED_SETPOINT_C`]) outside the
/// [5, 40] °C band: it is the engine's off-state, not a misread
/// temperature.
pub const HEATING_DISABLED_SETPOINT_C: f64 = -999.0;

/// The thermostat's cooling-disabled setpoint, in °C. The cooling-side
/// half of [`HEATING_DISABLED_SETPOINT_C`]'s contract.
pub const COOLING_DISABLED_SETPOINT_C: f64 = 999.0;

// --- IEEE 1547-2018 DER abnormal-condition response ---

/// Nominal frequency the IEEE 1547 default profile is written against, in
/// Hz: the 60 Hz service the standard's default tables and droop slopes are
/// published for. A resolved profile carries its own
/// `Der1547Tables::nominal_freq_hz` (60 Hz unless the operator overrides
/// it), and this constant supplies that default. It is never read by
/// `Der1547Controller::step`, whose deadbands and droop denominators come
/// from the resolved profile.
pub const IEEE1547_NOMINAL_FREQ_HZ: f64 = 60.0;

/// Over-voltage must-trip point OV2's voltage, in per unit. IEEE 1547-2018 default
/// shall-trip settings (voltage Tables 11-13; the identical default across
/// Categories I, II and III), reproduced in NERC's "Bulk Power System
/// Reliability Perspectives on the Adoption of IEEE 1547-2018" Table 1.2
/// and the MISO Guideline for IEEE Std 1547 Implementation Table 3.
pub const IEEE1547_OV2_TRIP_V_PU: f64 = 1.20;

/// Over-voltage must-trip point OV2's clearing time, in seconds (all categories).
/// Same source as `IEEE1547_OV2_TRIP_V_PU`.
pub const IEEE1547_OV2_TRIP_T_S: f64 = 0.16;

/// Over-voltage must-trip point OV1's voltage, in per unit (all categories).
/// Same source as `IEEE1547_OV2_TRIP_V_PU`.
pub const IEEE1547_OV1_TRIP_V_PU: f64 = 1.10;

/// Over-voltage must-trip point OV1's default clearing time, in seconds,
/// Category I and II. Same source as `IEEE1547_OV2_TRIP_V_PU`
/// (Category III's default is 13.0 s).
pub const IEEE1547_CAT12_OV1_TRIP_T_S: f64 = 2.0;

/// Over-voltage must-trip point OV1's default clearing time, in seconds,
/// Category III. Same source as `IEEE1547_OV2_TRIP_V_PU`.
pub const IEEE1547_CAT3_OV1_TRIP_T_S: f64 = 13.0;

/// Under-voltage must-trip point UV1's voltage, in per unit, Category I and II.
/// Same source as `IEEE1547_OV2_TRIP_V_PU` (Category III's default is
/// 0.88 pu).
pub const IEEE1547_CAT12_UV1_TRIP_V_PU: f64 = 0.70;

/// Under-voltage must-trip point UV1's voltage, in per unit, Category III.
/// Same source as `IEEE1547_OV2_TRIP_V_PU`.
pub const IEEE1547_CAT3_UV1_TRIP_V_PU: f64 = 0.88;

/// Under-voltage must-trip point UV1's default clearing time, in seconds,
/// Category I. Same source as `IEEE1547_OV2_TRIP_V_PU`.
pub const IEEE1547_CAT1_UV1_TRIP_T_S: f64 = 2.0;

/// Under-voltage must-trip point UV1's default clearing time, in seconds,
/// Category II. Same source as `IEEE1547_OV2_TRIP_V_PU`.
pub const IEEE1547_CAT2_UV1_TRIP_T_S: f64 = 10.0;

/// Under-voltage must-trip point UV1's default clearing time, in seconds,
/// Category III. Same source as `IEEE1547_OV2_TRIP_V_PU`.
pub const IEEE1547_CAT3_UV1_TRIP_T_S: f64 = 21.0;

/// Under-voltage must-trip point UV2's voltage, in per unit, Category I and II.
/// Same source as `IEEE1547_OV2_TRIP_V_PU` (Category III's default is
/// 0.50 pu).
pub const IEEE1547_CAT12_UV2_TRIP_V_PU: f64 = 0.45;

/// Under-voltage must-trip point UV2's voltage, in per unit, Category III.
/// Same source as `IEEE1547_OV2_TRIP_V_PU`.
pub const IEEE1547_CAT3_UV2_TRIP_V_PU: f64 = 0.50;

/// Under-voltage must-trip point UV2's clearing time, in seconds,
/// Categories I and II. Same source as `IEEE1547_OV2_TRIP_V_PU`
/// (Category III's default is 2.0 s, `IEEE1547_CAT3_UV2_TRIP_T_S`).
pub const IEEE1547_CAT12_UV2_TRIP_T_S: f64 = 0.16;

/// Under-voltage must-trip point UV2's default clearing time, in seconds,
/// Category III. Same source as `IEEE1547_OV2_TRIP_V_PU`.
pub const IEEE1547_CAT3_UV2_TRIP_T_S: f64 = 2.0;

/// Over-frequency must-trip point OF2's frequency, in Hz (all categories).
/// IEEE 1547-2018 default frequency trip settings, reproduced in the MISO
/// Guideline Table 6 ("default settings and ranges of allowable settings
/// for Category I, II and III": all four points identical across
/// categories).
pub const IEEE1547_OF2_TRIP_F_HZ: f64 = 62.0;

/// Over-frequency must-trip point OF2's clearing time, in seconds (all
/// categories). Same source as `IEEE1547_OF2_TRIP_F_HZ`.
pub const IEEE1547_OF2_TRIP_T_S: f64 = 0.16;

/// Over-frequency must-trip point OF1's frequency, in Hz (all categories).
/// Same source as `IEEE1547_OF2_TRIP_F_HZ`.
pub const IEEE1547_OF1_TRIP_F_HZ: f64 = 61.2;

/// Over-frequency must-trip point OF1's clearing time, in seconds (all
/// categories). Same source as `IEEE1547_OF2_TRIP_F_HZ`.
pub const IEEE1547_OF1_TRIP_T_S: f64 = 300.0;

/// Under-frequency must-trip point UF1's frequency, in Hz (all categories).
/// Same source as `IEEE1547_OF2_TRIP_F_HZ`.
pub const IEEE1547_UF1_TRIP_F_HZ: f64 = 58.5;

/// Under-frequency must-trip point UF1's clearing time, in seconds (all
/// categories). Same source as `IEEE1547_OF2_TRIP_F_HZ`.
pub const IEEE1547_UF1_TRIP_T_S: f64 = 300.0;

/// Under-frequency must-trip point UF2's frequency, in Hz (all categories).
/// Same source as `IEEE1547_OF2_TRIP_F_HZ`.
pub const IEEE1547_UF2_TRIP_F_HZ: f64 = 56.5;

/// Under-frequency must-trip point UF2's clearing time, in seconds (all
/// categories). Same source as `IEEE1547_OF2_TRIP_F_HZ`.
pub const IEEE1547_UF2_TRIP_T_S: f64 = 0.16;

/// Frequency-droop (frequency-Watt) deadband, over-frequency side, in Hz
/// (all categories). IEEE 1547-2018 clause 6.5.2.7.2 defaults, reproduced
/// in the MISO Guideline Table 8 (dbOF = dbUF = 0.036 Hz, kOF = kUF = 0.05,
/// identical across categories).
pub const IEEE1547_FW_DEADBAND_OF_HZ: f64 = 0.036;

/// Frequency-droop (frequency-Watt) deadband, under-frequency side, in Hz
/// (all categories). Same source as `IEEE1547_FW_DEADBAND_OF_HZ`.
pub const IEEE1547_FW_DEADBAND_UF_HZ: f64 = 0.036;

/// Frequency-droop (frequency-Watt) slope, over-frequency side, in pu power per pu
/// frequency (all categories): a frequency deviation of 5 percent
/// of nominal beyond the deadband edge drives a full-nameplate power
/// change. Same source as `IEEE1547_FW_DEADBAND_OF_HZ`.
pub const IEEE1547_FW_SLOPE_OF: f64 = 0.05;

/// Frequency-droop (frequency-Watt) slope, under-frequency side, in pu power per pu
/// frequency (all categories). Same source as
/// `IEEE1547_FW_DEADBAND_OF_HZ`.
pub const IEEE1547_FW_SLOPE_UF: f64 = 0.05;

/// Enter-service (return-to-service) voltage window's lower bound, in per unit
/// (all categories). IEEE 1547-2018 clause 4.10.2 default enter-service
/// criteria (Table 4 of the standard), reproduced in the MISO Guideline
/// Table 9 and EPRI OpenDER's applied-settings file (`ES_V_LOW`).
pub const IEEE1547_ES_V_LOW_PU: f64 = 0.917;

/// Enter-service voltage window's upper bound, in per unit (all categories).
/// Same source as `IEEE1547_ES_V_LOW_PU` (`ES_V_HIGH`).
pub const IEEE1547_ES_V_HIGH_PU: f64 = 1.05;

/// Enter-service frequency window's lower bound, in Hz (all categories).
/// Same source as `IEEE1547_ES_V_LOW_PU` (`ES_F_LOW`).
pub const IEEE1547_ES_F_LOW_HZ: f64 = 59.5;

/// Enter-service frequency window's upper bound, in Hz (all categories).
/// Same source as `IEEE1547_ES_V_LOW_PU` (`ES_F_HIGH`).
pub const IEEE1547_ES_F_HIGH_HZ: f64 = 60.1;

/// Enter-service minimum intentional delay, in seconds (all categories): after a
/// trip, the DER stays disconnected until the voltage and frequency have
/// stayed within the enter-service windows for this long. IEEE 1547-2018
/// clause 4.10.3 ("Minimum delay of 300 s"), reproduced in the MISO
/// Guideline Table 9 and EPRI OpenDER's applied-settings file
/// (`ES_DELAY`).
pub const IEEE1547_ES_DELAY_S: f64 = 300.0;

// --- IEEE 1547-2018 autonomous voltage response ---
//
// The default Volt-VAR (Table 8) and Volt-Watt (Table 10) curves and their
// open-loop response times. The curves are published in IEEE
// injection-positive space: positive reactive power is vars delivered to the
// grid, so the Volt-VAR curve injects vars on an under-voltage and absorbs
// them on an over-voltage. `crates/hares-equipment/src/der1547_voltage.rs`
// converts once to the load-positive bus convention.

/// Volt-VAR curve breakpoint V1, in per unit: the lowest voltage in the
/// continuous-operation band. IEEE 1547-2018 Table 8 default Volt-VAR
/// control settings, the same table the MISO Guideline for IEEE Std 1547
/// Implementation reproduces.
pub const IEEE1547_VV_V1_PU: f64 = 0.92;

/// Volt-VAR curve breakpoint V2, in per unit: the under-voltage edge of the
/// zero-demand deadband. Same source as `IEEE1547_VV_V1_PU`.
pub const IEEE1547_VV_V2_PU: f64 = 0.98;

/// Volt-VAR curve breakpoint V3, in per unit: the over-voltage edge of the
/// zero-demand deadband. Same source as `IEEE1547_VV_V1_PU`.
pub const IEEE1547_VV_V3_PU: f64 = 1.02;

/// Volt-VAR curve breakpoint V4, in per unit: the highest voltage in the
/// continuous-operation band. Same source as `IEEE1547_VV_V1_PU`.
pub const IEEE1547_VV_V4_PU: f64 = 1.08;

/// The reactive power the Volt-VAR curve injects at and below V1, in per
/// unit of the apparent-power rating. Same source as `IEEE1547_VV_V1_PU`.
pub const IEEE1547_VV_Q1_PU: f64 = 0.44;

/// The reactive power the Volt-VAR curve requests at V2, in per unit of the
/// apparent-power rating. Same source as `IEEE1547_VV_V1_PU`.
pub const IEEE1547_VV_Q2_PU: f64 = 0.0;

/// The reactive power the Volt-VAR curve requests at V3, in per unit of the
/// apparent-power rating. Same source as `IEEE1547_VV_V1_PU`.
pub const IEEE1547_VV_Q3_PU: f64 = 0.0;

/// The reactive power the Volt-VAR curve absorbs at and above V4, in per
/// unit of the apparent-power rating. Same source as `IEEE1547_VV_V1_PU`.
pub const IEEE1547_VV_Q4_PU: f64 = -0.44;

/// The Volt-VAR function's default open-loop response time, in seconds: the
/// time the inverter takes to reach 90 percent of a step change in its
/// reactive output. IEEE 1547-2018 clause 5.3.3 default.
pub const IEEE1547_VV_OPEN_LOOP_RESPONSE_S: f64 = 5.0;

/// Volt-Watt curve breakpoint V1, in per unit: the highest voltage at which
/// the inverter may still deliver its full active power. IEEE 1547-2018
/// Table 10 default Volt-Watt control settings, the same table the MISO
/// Guideline for IEEE Std 1547 Implementation reproduces.
pub const IEEE1547_VW_V1_PU: f64 = 1.06;

/// Volt-Watt curve breakpoint V2, in per unit: the voltage at which the
/// ceiling reaches `IEEE1547_VW_P2_PU`. Same source as
/// `IEEE1547_VW_V1_PU`.
pub const IEEE1547_VW_V2_PU: f64 = 1.10;

/// The active-power ceiling the Volt-Watt curve holds at and below V1, in
/// per unit of the active-power rating. Same source as
/// `IEEE1547_VW_V1_PU`.
pub const IEEE1547_VW_P1_PU: f64 = 1.0;

/// The active-power ceiling the Volt-Watt curve holds at and above V2, in
/// per unit of the active-power rating. Same source as
/// `IEEE1547_VW_V1_PU`.
pub const IEEE1547_VW_P2_PU: f64 = 0.0;

/// The Volt-Watt function's default open-loop response time, in seconds:
/// the time the inverter takes to reach 90 percent of a step change in its
/// active-power ceiling. IEEE 1547-2018 clause 5.4.2 default.
pub const IEEE1547_VW_OPEN_LOOP_RESPONSE_S: f64 = 10.0;

// --- 50 Hz grid-code presets ---
//
// The named 50 Hz profiles the DER response layer resolves for a 50 Hz
// service: EN 50549-1, AS/NZS 4777.2:2020 Amd 2 Region A, and IEC 61727.
// Each constant carries its primary-source clause; the preset tables in
// `hares-equipment/src/der1547.rs` assemble them.

/// Nominal frequency the 50 Hz grid-code presets are written against, in
/// Hz (IEC 60038 Table 1 lower value).
pub const GRID_CODE_50HZ_NOMINAL_FREQ_HZ: f64 = 50.0;

// EN 50549-1:2019 + A1:2023, the static LFSM subset the residential
// generation/storage interface models. Clause 4.9.3 delegates the interface
// protection thresholds to the DSO, so this preset pins no trip defaults:
// the operator must declare all sixteen DSO protection fields.

/// LFSM-O over-frequency deadband, in Hz (EN 50549-1 clause 4.9.3.2).
/// `nominal_freq_hz + this` is the over-frequency droop's deadband edge.
pub const EN50549_1_FW_DEADBAND_OF_HZ: f64 = 0.20;

/// LFSM-U under-frequency deadband, in Hz (EN 50549-1 clause 4.9.3.3).
pub const EN50549_1_FW_DEADBAND_UF_HZ: f64 = 0.20;

/// LFSM-O over-frequency droop slope, in per unit power per per unit
/// frequency beyond the deadband edge (EN 50549-1 clause 4.9.3.2: 2 %/Hz of
/// P_M at 50 Hz, i.e. k = 0.05 pu per pu frequency).
pub const EN50549_1_FW_SLOPE_OF: f64 = 0.05;

/// LFSM-U under-frequency droop slope (EN 50549-1 clause 4.9.3.3).
pub const EN50549_1_FW_SLOPE_UF: f64 = 0.05;

/// Enter-service voltage window's lower bound, in per unit (EN 50549-1
/// clause 4.9.3.4 reconnection criteria).
pub const EN50549_1_ES_V_LOW_PU: f64 = 0.85;

/// Enter-service voltage window's upper bound, in per unit.
pub const EN50549_1_ES_V_HIGH_PU: f64 = 1.10;

/// Enter-service frequency window's lower bound, in Hz.
pub const EN50549_1_ES_F_LOW_HZ: f64 = 49.5;

/// Enter-service frequency window's upper bound, in Hz.
pub const EN50549_1_ES_F_HIGH_HZ: f64 = 50.2;

/// Enter-service minimum delay, in seconds (EN 50549-1 clause 4.9.3.4:
/// reconnection after the network has been within the window for 60 s).
pub const EN50549_1_ES_DELAY_S: f64 = 60.0;

// AS/NZS 4777.2:2020 + Amd 1:2021 + Amd 2:2024, Region A (Table 4.4
// frequency withstand limits, Table 4.5 frequency response limits, clause
// 4.5.3.2/4.5.3.3 response equations). Amendment 3:2026 is a later table set
// and is deliberately not aliased to this preset.

/// Under-voltage trip point 2's threshold, in per unit of the 230 V nominal
/// (70 V, Table 4.4).
pub const ASNZS4777_2_UV2_TRIP_V_PU: f64 = 70.0 / 230.0;

/// Under-voltage trip point 2's maximum clearing time, in seconds.
pub const ASNZS4777_2_UV2_TRIP_T_S: f64 = 2.0;

/// Under-voltage trip point 1's threshold, in per unit (180 V).
pub const ASNZS4777_2_UV1_TRIP_V_PU: f64 = 180.0 / 230.0;

/// Under-voltage trip point 1's maximum clearing time, in seconds.
pub const ASNZS4777_2_UV1_TRIP_T_S: f64 = 11.0;

/// Over-voltage trip point 1's threshold, in per unit (265 V).
pub const ASNZS4777_2_OV1_TRIP_V_PU: f64 = 265.0 / 230.0;

/// Over-voltage trip point 1's maximum clearing time, in seconds.
pub const ASNZS4777_2_OV1_TRIP_T_S: f64 = 2.0;

/// Over-voltage trip point 2's threshold, in per unit (275 V).
pub const ASNZS4777_2_OV2_TRIP_V_PU: f64 = 275.0 / 230.0;

/// Over-voltage trip point 2's maximum clearing time, in seconds.
pub const ASNZS4777_2_OV2_TRIP_T_S: f64 = 0.2;

/// Single-stage under-frequency trip threshold, in Hz (Table 4.4; the
/// standard's sustained-operation protection is one stage, so UF1 and UF2
/// share it).
pub const ASNZS4777_2_UF1_TRIP_F_HZ: f64 = 47.0;

/// Single-stage under-frequency trip maximum clearing time, in seconds.
pub const ASNZS4777_2_UF1_TRIP_T_S: f64 = 2.0;

/// Single-stage over-frequency trip threshold, in Hz.
pub const ASNZS4777_2_OF1_TRIP_F_HZ: f64 = 52.0;

/// Single-stage over-frequency trip maximum clearing time, in seconds.
pub const ASNZS4777_2_OF1_TRIP_T_S: f64 = 0.2;

/// Lower limit of the continuous-operation frequency range (f_LLCO), in Hz
/// (Table 4.4 Region A).
pub const ASNZS4777_2_F_LLCO_HZ: f64 = 49.75;

/// Upper limit of the continuous-operation frequency range (f_ULCO), in Hz.
pub const ASNZS4777_2_F_ULCO_HZ: f64 = 50.25;

/// Frequency at which the generation response reaches its maximum (f_Pmax),
/// in Hz (Table 4.5 Region A).
pub const ASNZS4777_2_F_PMAX_HZ: f64 = 48.0;

/// Frequency at which the over-frequency response reaches its minimum
/// (f_Pmin), in Hz.
pub const ASNZS4777_2_F_PMIN_HZ: f64 = 52.0;

/// Frequency at which a storage system's charging power reaches zero
/// (f_stop-ch), in Hz.
pub const ASNZS4777_2_F_STOP_CH_HZ: f64 = 49.0;

/// Frequency at which a storage system's discharging power reaches zero
/// (f_transition), in Hz.
pub const ASNZS4777_2_F_TRANSITION_HZ: f64 = 50.75;

/// Enter-service voltage window's lower bound, in per unit (207 V).
pub const ASNZS4777_2_ES_V_LOW_PU: f64 = 207.0 / 230.0;

/// Enter-service voltage window's upper bound, in per unit (253 V).
pub const ASNZS4777_2_ES_V_HIGH_PU: f64 = 253.0 / 230.0;

/// Enter-service frequency window's lower bound, in Hz.
pub const ASNZS4777_2_ES_F_LOW_HZ: f64 = 47.5;

/// Enter-service frequency window's upper bound, in Hz.
pub const ASNZS4777_2_ES_F_HIGH_HZ: f64 = 50.15;

/// Enter-service minimum delay, in seconds (clause 4.5.4: 60 s).
pub const ASNZS4777_2_ES_DELAY_S: f64 = 60.0;

// IEC 61727:2004 clauses 5.2 (voltage) and 5.4 (frequency), a PV-only
// profile: it has no storage/charging response and no frequency-Watt
// function.

/// Under-voltage trip point 2's threshold, in per unit (clause 5.2).
pub const IEC61727_UV2_TRIP_V_PU: f64 = 0.50;

/// Under-voltage trip point 2's maximum clearing time, in seconds.
pub const IEC61727_UV2_TRIP_T_S: f64 = 0.1;

/// Under-voltage trip point 1's threshold, in per unit.
pub const IEC61727_UV1_TRIP_V_PU: f64 = 0.85;

/// Under-voltage trip point 1's maximum clearing time, in seconds.
pub const IEC61727_UV1_TRIP_T_S: f64 = 2.0;

/// Over-voltage trip point 1's threshold, in per unit.
pub const IEC61727_OV1_TRIP_V_PU: f64 = 1.10;

/// Over-voltage trip point 1's maximum clearing time, in seconds.
pub const IEC61727_OV1_TRIP_T_S: f64 = 2.0;

/// Over-voltage trip point 2's threshold, in per unit.
pub const IEC61727_OV2_TRIP_V_PU: f64 = 1.35;

/// Over-voltage trip point 2's maximum clearing time, in seconds.
pub const IEC61727_OV2_TRIP_T_S: f64 = 0.05;

/// Single-stage under-frequency trip threshold, in Hz (clause 5.4).
pub const IEC61727_UF1_TRIP_F_HZ: f64 = 49.0;

/// Single-stage under-frequency trip maximum clearing time, in seconds.
pub const IEC61727_UF1_TRIP_T_S: f64 = 0.2;

/// Single-stage over-frequency trip threshold, in Hz.
pub const IEC61727_OF1_TRIP_F_HZ: f64 = 51.0;

/// Single-stage over-frequency trip maximum clearing time, in seconds.
pub const IEC61727_OF1_TRIP_T_S: f64 = 0.2;

/// Enter-service voltage window's lower bound, in per unit (clause 5.2
/// continuous-operation range).
pub const IEC61727_ES_V_LOW_PU: f64 = 0.85;

/// Enter-service voltage window's upper bound, in per unit.
pub const IEC61727_ES_V_HIGH_PU: f64 = 1.10;

/// Enter-service frequency window's lower bound, in Hz.
pub const IEC61727_ES_F_LOW_HZ: f64 = 49.0;

/// Enter-service frequency window's upper bound, in Hz.
pub const IEC61727_ES_F_HIGH_HZ: f64 = 51.0;

/// Enter-service minimum delay, in seconds. IEC 61727 clause 5.4 permits a
/// 20 s to 300 s reconnection window; 60 s is the model's chosen value,
/// matching the other 50 Hz presets.
pub const IEC61727_ES_DELAY_S: f64 = 60.0;

// The unconfigured-DER excursion watch band on a 50 Hz service: the
// continuous-operation band shared by EN 50549-1 clause 4.4.2 (unlimited
// operation) and IEC 61727 clause 5.2, [0.85, 1.10] pu and [49.0, 51.0] Hz.
// The 60 Hz watch band keeps the IEEE 1547 category-III/OV1 bounds
// [0.88, 1.10] pu and the [58.5, 61.2] Hz trip thresholds.

/// Unconfigured-DER under-voltage watch bound on a 50 Hz service, in per
/// unit.
pub const GRID_CODE_50HZ_UV_WATCH_PU: f64 = 0.85;

/// Unconfigured-DER under-frequency watch bound on a 50 Hz service, in Hz.
pub const GRID_CODE_50HZ_UF_WATCH_HZ: f64 = 49.0;

/// Unconfigured-DER over-frequency watch bound on a 50 Hz service, in Hz.
pub const GRID_CODE_50HZ_OF_WATCH_HZ: f64 = 51.0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linearised_h_rad_at_20c_is_physically_reasonable() {
        // At 20°C (293.15 K) with ε=0.9: h_rad ≈ 5.14 W/(m²·K)
        let h = linearised_h_rad(0.90, 293.15);
        assert!(
            (4.0..=7.0).contains(&h),
            "h_rad at 20°C should be ~5 W/(m²·K), got {h:.3}"
        );
    }

    #[test]
    fn linearised_h_rad_increases_with_temperature() {
        let h_cold = linearised_h_rad(0.90, 263.15);
        let h_hot = linearised_h_rad(0.90, 333.15);
        assert!(
            h_hot > h_cold,
            "h_rad should increase with temperature: h_cold={h_cold:.4}, h_hot={h_hot:.4}"
        );
    }

    #[test]
    fn linearised_h_rad_preserves_legacy_cube_bits() {
        for t_kelvin in [263.15_f64, 293.15, 295.0, 333.15] {
            let expected = 4.0 * 0.90 * STEFAN_BOLTZMANN * t_kelvin.powi(3);
            assert_eq!(
                linearised_h_rad(0.90, t_kelvin).to_bits(),
                expected.to_bits(),
                "the cubic arithmetic changed at {t_kelvin} K"
            );
        }
    }

    #[test]
    fn linearised_h_rad_correctness() {
        // NIST CODATA 2018: σ = 5.670374419 × 10⁻⁸ W·m⁻²·K⁻⁴
        let sigma_nist: f64 = 5.670_374_419e-8;
        assert!(
            (STEFAN_BOLTZMANN - sigma_nist).abs() < 1e-18,
            "STEFAN_BOLTZMANN constant ({STEFAN_BOLTZMANN:e}) diverges from NIST CODATA 2018 ({sigma_nist:e})"
        );

        // At ε=0.9, T=293.15 K (20°C): h_rad = 4·0.9·σ·293.15³ ≈ 5.143 W/(m²·K)
        let h_at_20c = linearised_h_rad(0.90, 293.15);
        let expected_at_20c = 4.0 * 0.90 * sigma_nist * 293.15_f64.powi(3);
        assert!(
            (h_at_20c - expected_at_20c).abs() < 1e-6,
            "linearised_h_rad(0.9, 293.15 K) = {h_at_20c:.6}, expected {expected_at_20c:.6}"
        );

        // At ε=0.9, T=295 K: h_rad ≈ 5.241 W/(m²·K)
        let h_at_295k = linearised_h_rad(0.90, 295.0);
        let expected_at_295k = 4.0 * 0.90 * sigma_nist * 295.0_f64.powi(3);
        assert!(
            (h_at_295k - expected_at_295k).abs() < 1e-6,
            "linearised_h_rad(0.9, 295 K) = {h_at_295k:.6}, expected {expected_at_295k:.6}"
        );
        assert!(
            (h_at_295k - 5.241).abs() < 0.001,
            "h_rad at T=295 K, ε=0.9 should be ~5.241 W/(m²·K), got {h_at_295k:.4}"
        );
    }
}
