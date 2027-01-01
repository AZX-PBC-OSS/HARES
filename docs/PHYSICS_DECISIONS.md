# Physics decisions

Recorded decisions where HARES resolves an input the HPXML file does not
state, or refuses to. Each entry names the rule, the source, and why the
stricter behaviour is correct for this codebase.

## The coil apparatus dew point and the psychrometric inversions solve exactly by certified safeguarded Newton

The DX coil's apparatus dew point solves the saturated-enthalpy residual
`F(T) = h_adp - h_sat(T, P)` and the bypass factor solves the concave
humidity-ratio residual `g(T) = (W_in - W_sat(T)) - m_c * (T_db - T)` by
a safeguarded Newton solver with analytic first and second derivatives
of the ASHRAE saturation polynomials, to a `1e-10 C` root tolerance.
The solver certifies its bracket on the liquid saturation branch first
(`[0.01, T_db]`) and the ice branch second (`[-100, min(T_db, 0.01)]`),
and an uncertified triple-point slit fails closed with an equipment
error instead of returning a guessed root or the bypass-factor floor.
The dew point and wet bulb inversions solve the same way, replacing a
`0.01 C` bisection. Non-finite or out-of-range inputs, entering air at
or above its saturation temperature, a non-positive coil `Ao`, and a
bypass factor with no heat-exchange path also fail closed where the
legacy loops could stall, step past a pole, or silently return an
approximate value.

The legacy coil SHR solver used a 50-iteration secant/perturbation loop
with a 1e-5 relative step tolerance, seeded at the entering dew point.
The bypass-factor solver used up to 100 bisection-halving iterations
with a 1e-3 relative residual tolerance, seeded at the outlet dew point.
The old SHR tolerance left the delivered SHR uncertain at the 1e-5
relative scale, its seed could sit near a saturation-curve pole, and the
loop could report convergence from a stalled step. The exact roots
eliminate the legacy 1e-5 to 1e-3 solver uncertainty and tighten the
coil state to the `1e-10 C` root tolerance; the golden manifests pin
the resulting bitwise digests, so a later change that moves a golden
digest beyond last-bit floating-point rounding reflects a real physics
change rather than coarse solver noise.

Source: OCHRE solves the same enthalpy residual with a 50-iteration
secant seeded at the entering dew point
(`vendors/OCHRE/ochre/utils/psychrolib_jit.py:315-349`,
`_calculate_shr_jit`), and EnergyPlus iterates the DX coil's SHR on the
same residual in `DXCoils.cc`. Both accept the legacy tolerances; HARES
replaces the iteration with an exact solve on the same residual, so the
psychrometric model is unchanged and only the root's precision moves.

The direction of the delta: the seven golden manifests whose window
solves a cooling coil move at the old tolerance's scale, with heating
and envelope columns moving in their last digits as second-order
conditioned-zone coupling. Two move through the exact wet bulb inversion
the heat pump water heater reads every step for its COP and capacity
curves, and the three manifests whose homes run no consumer of any
changed root (no delivered cooling, no heat pump water heater) stay
bitwise identical.

## DX cooling SHR is a full-on intensive property with a linear multi-speed blend

The DX cooling coil's sensible heat ratio is evaluated once per step at the
stage bracket's pre-startup, pre-part-load, pre-economizer steady full-on
capacity, paired with that stage's matching airflow, its own coil `Ao`,
and the post-fan-shaft-heat entering dry-bulb and humidity ratio. It does
not read the delivered part-load capacity, the startup ramp, or the
economizer free-cooling credit: those scale the delivered capacity after
the split, so `sensible = delivered_capacity * SHR` and
`latent = delivered_capacity - sensible`. A fractional multi-speed bracket on `VariableSpeedIdeal`
paths solves the low and high stages independently at their own full-on
capacity, airflow, and `Ao` and blends linearly,
`SHR = (1 - f) * SHR_lo + f * SHR_hi`. Ideal-mode discrete multi-stage
cooling (`TwoSpeedSetpoint`, `TwoSpeedTime`, `TwoSpeedAlternating`,
`MultiSpeedInterpolated`) uses capacity-weighted SHR blending instead;
see `## Discrete multi-stage DX staging in ideal mode and full-load
top-stage reporting` below. Zero delivered capacity (a latched
hold or a full economizer free-cooling credit) skips the coil solver and
rests `SHR`, the supply temperature, and the apparatus dew point on the
entering air.

Source: EnergyPlus evaluates the DX coil's steady-state SHR at the full-on
stage capacity and airflow (`DXCoils.cc:9764-9788`) and blends the low and
high stages linearly for a fractional multi-speed bracket
(`DXCoils.cc:13286`); OCHRE's `update_shr` uses the same per-stage linear
blend structure (`vendors/OCHRE/ochre/Equipment/HVAC.py:485-510`). The
previous code passed
the part-load-scaled delivered capacity with the full stage airflow into
the coil solver, so the enthalpy drop across the coil shrank with part
load, the apparatus dew point rose above the entering dew point, and the
SHR collapsed toward one (roughly 4-5% latent in a humid summer). The
AHRI 210/240 rated test point (`python/hares/defaults/HVAC Multispeed
Parameters.csv` per-stage `SHR` columns) seeds each stage's `Ao` through
`compute_coil_ao_by_stage`, so each stage's own SHR drives its own coil
effectiveness.

The constant-fan Henderson-Rengarajan (1996) latent-degradation model was
removed. Residential DX cooling in HARES runs a cycling-AUTO fan (the
blower's draw follows the part-load ratio), and EnergyPlus applies the
Henderson-Rengarajan correction only to continuous-fan operation
(`DXCoils.cc:9965-9972`); no cooling unit this codebase builds has that
operating mode, and the reported SHR already comes from the coil physics.
Continuous-fan operation, which would need off-step blower
electricity, off-step fan heat, and a thermostat `FAN=ON` control with no
HPXML source here, is not modeled.

The direction of the delta: humid-climate latent removal rises to a
realistic share (the assembled humid-climate mini-split cooler moves from
the broken low-latent summer regime to about 17% of its coil cooling), and
the seven cooling-active golden manifests move while the five manifests
with zero delivered cooling stay bitwise identical.

## ConditionedBuildingVolume stays required

`BuildingSummary/BuildingConstruction/ConditionedBuildingVolume` is
required: a document without it is a parse error, and a code-built
`Building` used with an infiltration input that needs the volume fails
solver construction. No default is substituted.

OpenStudio-HPXML defaults a missing volume to `ConditionedFloorArea ×
AverageCeilingHeight + ConditionedCrawlspaceVolume` with an 8 ft
`AverageCeilingHeight`
(<https://openstudio-hpxml.readthedocs.io/en/latest/workflow_inputs.html>,
"HPXML Building Construction"). HARES derives its ceiling height and zone
air volumes from the declared volume
(`crates/hares-input/src/hpxml/building.rs`), so defaulting the volume would
also silently replace those derived values with an 8 ft constant. Every
HPXML document OpenStudio-HPXML writes after applying its own defaults,
ResStock's included, carries the element, so the strict rule excludes no
document the reference toolchain produces.

## Missing SiteType resolves to suburban

A missing `<Site>/<SiteType>` resolves to the suburban terrain class for
the AIM-2 wind correction, without a warning: OpenStudio-HPXML's
documented default for the element ("HPXML Site",
<https://openstudio-hpxml.readthedocs.io/en/latest/workflow_inputs.html>).
A `<SiteType>` carrying a value outside `rural`, `suburban` or `urban` is
a parse error naming the element, the value and the allowed values; no
value is silently kept as something else.

## Shielding follows the facility type

When the HPXML declares no `<ShieldingofHome>`, the shielding class is
OpenStudio-HPXML v1.12.0's facility-type default
(`defaults.rb:822-830` `apply_site`, documented at
workflow_inputs.rst:480): well-shielded for an apartment unit or
single-family attached home, normal for single-family detached,
manufactured and anything else. The element's allowed values are
`normal`, `exposed` and `well-shielded`; a value outside that list is a
parse error naming the element, the value and the allowed values. The
building with neither `ShieldingofHome` nor `ResidentialFacilityType` is
an error naming `ResidentialFacilityType`: the element is a required
input of the reference (workflow_inputs.rst:622, "Yes" in the required
column), and OS-HPXML's own code path for the missing facility type (its
`else` branch, normal) is one its input validation prevents. The
direction of the delta: none on the committed runs (the facility-type
rule has run since the phase-1 fold carried it; the error arm moves no
run that built before).

## The infiltration height follows the OpenStudio-HPXML estimate

When the HPXML's air infiltration measurement declares no
`<InfiltrationHeight>`, the AIM-2 model runs at OpenStudio-HPXML v1.12.0's
estimate, ported from `HPXMLtoOpenStudio/resources/defaults.rb:5789-5856`
`get_infiltration_height_and_volume` (applied at `defaults.rb:1171-1174`,
documented at workflow_inputs.rst:1023, "estimated from other inputs
(e.g., ConditionedFloorArea, NumberofConditionedFloorsAboveGrade,
attics/foundations with WithinInfiltrationVolume=true, etc.)"): the
average ceiling height per conditioned floor above grade, plus half a
foot of rim joist and subfloor per added storey above the first
(defaults.rb:5804), plus the tallest attic and the tallest above-grade
foundation height within the infiltration volume, the foundation term
raised by its rim joist and sill plate (9 in, ASHRAE 140,
defaults.rb:5834-5835) and dropped for a walkout basement
(defaults.rb:5845-5848); a foundation with no FoundationWall element
contributes the assumed zone height instead
(`geometry.rb:1352-1359` `calculate_zone_height`'s assumption, since
HPXML's Wall elements carry no height: 8 ft for a basement or a garage,
3 ft for a crawlspace). HARES's previous default was the average ceiling
height times the floors above grade, which drops the foundation and
attic terms. The estimate reads the engine's own ceiling height, so a
building whose terms are all zero keeps its height on bits. The
direction of the delta: up on the fixtures that lack the element
(base.xml 2.4384 to 2.9718 m, the estimate's 9.75 ft, the value OS-HPXML
v1.12.0 defaults for the same file,
`HPXMLtoOpenStudio/tests/test_defaults.rb`
`test_infiltration_height_and_volume`); every golden's HPXML declares
`InfiltrationHeight`, so no golden moved. OCHRE takes the height the
HPXML carries (its `hpxml.py` infiltration section) and adds none of its
own; the estimate is OS-HPXML's defaults rule, which HARES now follows.

## The flue flag follows the OpenStudio-HPXML rule

When the HPXML's air infiltration measurement declares no
`<HasFlueOrChimneyInConditionedSpace>`, the flag is OpenStudio-HPXML
v1.12.0's rule, ported from `defaults.rb:5096-5132`
`get_flue_or_chimney_in_conditioned_space` (applied at
`defaults.rb:3418-3421`, documented at workflow_inputs.rst:1147-1155):
true when a non-electric heating system of the atmospheric types
(Furnace, Boiler, WallFurnace, FloorFurnace, Stove, SpaceHeater) sits in
conditioned space with an AFUE or percent efficiency below 0.89; true
when a non-electric fireplace sits in conditioned space; true when a
non-electric water heater sits in conditioned space whose energy factor,
or the equivalent calculated from its uniform energy factor
(`resources/waterheater.rb:1557-1577` `calc_ef_from_uef`), is below
0.63; false otherwise. HARES's previous default was false always. The
direction of the delta: the flag can only rise, and only on homes whose
atmospheric systems or non-electric water heaters qualify; every
committed golden's HPXML declares the element, so no golden moved.

## xsd:boolean lexical space

Every boolean element the HPXML parser reads is interpreted through
`parse_xsd_boolean`: exactly `true`, `false`, `1` and `0` after
whitespace collapse, anything else a parse error naming the element and
the value. The case variants (`True`) and the words `yes`/`no` are
outside the `xsd:boolean` lexical space and are rejected rather than
silently read as one of the boolean values.

## Deprecated flue element name

`<HasFlueOrChimney>` is the element's older name and is not read. A
document carrying it is a parse error naming the current element
`<HasFlueOrChimneyInConditionedSpace>`, so a declaration can never be
silently dropped.

## The ideal dispatch delivers the HVAC's own share of the zone sensible column

The ideal-capacity solve returns the zone sensible input column's absolute
value: the total zone gain the zone needs to land on the target. The column
mixes the HVAC delivery with every other gain (appliances, plug loads,
jacket losses, radiant and shortwave air shares) and the non-port
environmental injections written onto it during the input build (window
solar, exterior-skin share, interior ScriptF longwave), so the capacity
handed to the HVAC equipment is the column's value minus the current step's
non-port environmental injection and its non-HVAC port share
(`solve_ideal_capacity_for_target`,
`crates/hares-envelope/src/thermal_solver/stepping.rs`; see "The
ideal-capacity solve nets the current step's environmental and non-HVAC port
zone-column injections"). Before the first fix the dispatch was short by the
previous step's HVAC delivery (the solve subtracted the whole previous
column), which left the zone permanently below its heating setpoint and the
BESTEST 900 case 12 % under its annual heating energy.

Reference: OCHRE's ideal solve returns `h_desired` with the stated contract
"h_desired should be equal to self.delivered_heat"
(`vendors/OCHRE/ochre/Equipment/HVAC.py:424`, the solve at
HVAC.py:411-435): what the solve returns is what the equipment delivers.
The equivalent battery model publishes its energy window every step,
independent of the thermostat's call (`results.update(self.make_equivalent_battery_model())`,
HVAC.py:601-602, the model at HVAC.py:620-641); HARES's port had gated the
window on the thermostat FSM's transient mode, which at coarse resolution is
Deadband every step while the ideal loop delivers. The window now follows the
equipment's served axis (`crates/hares-equipment/src/hvac/equivalent_battery.rs`)
and publishes whenever the zone capacitance gate is open.

Measured direction of the delta: annual heating and cooling end uses move by
the double-counted share's energy, about 0.3 % on the yearly goldens and 2 %
on the fleet's gas-boiler home (the boiler had been heating to a setpoint the
zone never reached); the BESTEST 600 heating 3222.6 to 3100.9 kWh, cooling
6134.0 to 5737.7 kWh; the BESTEST 900 heating 948.2 to 1061.2 kWh (toward its
ASHRAE band); the BESTEST 640 heating 2144.3 to 2065.8 kWh.

## Every real HVAC class runs the solver's load-to-setpoint part load at every resolution

Every real HVAC class (central and room air conditioners, air-source,
mini-split, ground-source, and water-source heat pumps on both axes,
furnaces, boilers, and baseboards) runs one control law at every timestep.
The thermal solve returns the zone sensible capacity that lands the zone on
its setpoint (the preceding section's dispatch contract), the equipment
inverts that request through its own staging rule into a part-load ratio,
and the unit delivers that ratio's share of capacity within the step. There
is no separate sub-300 s control path: the former proportional-band runtime
fraction and its netted internal-gain correction produced permanent setpoint
droop below 300 s and a discontinuous jump in the other direction at 300 s,
and both are retired. The thermostat FSM stays the on/off latch and the
equivalent battery's window and baseline power follow the delivery. The
electric draw of DX equipment follows the runtime fraction `RTF = PLR / PLF`
with the part-load degradation `PLF = 1 - Cd (1 - PLR)` (EnergyPlus
`DXCoils.cc:9859` and the PLF curve's [0.7, 1] clamp at
`DXCoils.cc:1101-1131`, Cd = 0.25 per AHRI 210/240-2023 S6.6.3, the
vendor's `Coil:DX` default clamp); fuel and resistance coils scale their
delivered load and energy by the part-load ratio (EnergyPlus
`HeatingCoils.cc:1873-1874`). Telemetry reports the runtime fraction on every
cycling unit (`runtime_fraction`, alongside `part_load_ratio` and
`part_load_factor`).

A latched call with no current solver request runs the full-duty fallback
(variable speed at its top stage, the discrete modes at full duty through
their staging lockouts). Cooling counts these dispatch-starved steps in
`ideal_capacity_unsolved_steps`, so starvation is counted, never silent.
For non-forced ideal control, an arrived zero or wrong-sign request is an
authoritative off step; during an active forced heating call only a strictly
positive request is authoritative, and a zero or wrong-sign request takes the
forced full-duty fallback (with forced ER backup sized at rated capacity, the
matching delivery predicate and dynamic-duct preview reporting it). The forced
heating modes are `Heating`/`On` for simple heating and
`HeatingHP`/`HeatingER`/`HeatingHPAndER` for heat pumps; a non-heating override
does not create that exception, so an arrived zero or wrong-sign request still
holds the unit off. Heating engages from inside the thermostat deadband when a
request arrives, and cooling keeps its latch gate; both are intentional.

OCHRE's own control law differs by resolution, and an earlier revision of
this section cited it wrongly: OCHRE defaults `use_ideal_capacity` to true
at timesteps of five minutes or coarser and for four-or-more-speed units
(`vendors/OCHRE/ochre/Equipment/HVAC.py:239-241`), otherwise defaults to
discrete on/off cycling, and `run_duty_cycle_control` runs only from an
external Duty Cycle control signal (`HVAC.py:312-318`, the controller at
`HVAC.py:325`), never as OCHRE's own sub-hourly part-load path. HARES keeps
one load-to-setpoint law at every resolution instead of inheriting the
sub-five-minute bang-bang, because the retired proportional-band path is the
droop and cliff defect this section records.

Measured on this branch, default path: the six-hour active-window
resolution sweep delivers heating 23.294002 kWh at 900 s and 23.270805 kWh
at 60 s (a 0.10 % difference), cooling 14.543346 kWh at 900 s and
14.409095 kWh at 60 s (0.92 %), with every resolution from 1 s to 300 s
within 0.99 % of the 900 s energy and the 240-to-300 s gap at 0.075 %
heating and 0.038 % cooling, so no resolution cliff remains. The 0.5, 1.0,
and 2.0 C cooling hysteresis bands at 60 s sit within 0.13 % of their 900 s
runs. On the 60 s OCHRE parity corpus the conditioned-zone mean absolute
error measures 0.065 to 0.081 C on the CZ2A and CZ4A fixtures; the parity
references were regenerated on OCHRE's own ideal load-to-setpoint path so
both sides run one control law, and the same fixtures measured about 1.05 C
against the old bang-bang references under the retired control. Eleven of
the twelve golden manifests are 0-ULP unchanged and `resstock_2025_fleet`
recaptures for the intended 60 s control-law change. The paired benchmark
gate against the branch base pairs all 131 benchmarks with no confirmed
regression; the named targets' confirmation medians stay inside the 1.20x
gate bound with a worst of 1.07x. The Kiva ground coupling that surfaced
this defect is paired with the `initialize_from_weather_history`
annual-mean deep baseline repair recorded in the Kiva ground section below;
its magnitudes appear nowhere in this section.

## A declared HVAC load fraction is a sequential-allocation share, applied once at sizing

A declared HPXML load fraction (`FractionHeatLoadServed` /
`FractionCoolLoadServed`) is not a runtime multiplier. It is validated
and consumed once at roster freeze by the sequential-allocation plan and
once more by the autosizing pass; the step itself delivers up to 100
percent of the unit's own nameplate, so the served thermal and moisture
delivery and the metered electric and fuel input remain one energy at the
service boundary.

`SequentialHvacPlan` (`crates/hares-core/src/dwelling/sequential_hvac.rs`)
groups the space-conditioning units by `(zone, axis)`, validates the
per-axis aggregate `F = sum(f_i)` fail-closed above `1.01`, and orders the
members by their HPXML source rank, matching OpenStudio-HPXML's
`get_hpxml_hvac_systems` (`hvac.rb:5482`): the standalone cooling systems
first (with a central furnace sharing the lead cooling system's
distribution attached to it), then the remaining non-backup heating
systems, then the heat pumps sorted by their separate backup reference.
The plan precomputes each member's share `s_i = round5((f_i / R).min(1.0))`
of the remaining sensible load and the virtual residual share
`s_0 = round5(1 - F)` for `0 < F < 1.0`. In Step 3 each member is armed
with its share of the remaining load, stepped without a second
`update_control`, and its actual signed delivery is read back so a
capacity-limited or locked-out member cascades its shortfall to the next.
The virtual residual `s_0 * Q` is injected onto the dedicated
`ThermalCategory::ResidualIdealHvac` only when the real systems actually
deliver this step and at least one sits on an energized, non-islanded bus,
so a blackout, an island, an unavailable period, or a forced-off override
suppresses the residual together with the real delivery. A cooling residual
is delivered through the ideal cooling coil's `10 C` supply air state
(`RESIDUAL_IDEAL_COOLING_SUPPLY_TEMP_C`, matching OpenStudio-HPXML
`hvac.rb:1445-1464` and EnergyPlus `HVAC::SmallTempDiff` of `1e-5 K`): the
sensible request fixes the supply mass flow from the zone-to-supply
temperature difference, and any zone humidity above the `10 C` saturated
humidity ratio condenses at `LATENT_HEAT_VAPORISATION_0C_J_KG`. The step
pipeline writes the latent share to the thermal port and, when a matching
declared humidity accumulator is present, the matching moisture mass flow to
the zone humidity port before the observer snapshot advance, so both
`HumiditySolver` branches conserve moisture exactly. A
heating residual or dry zone carries no latent. A zone at or below
`10 C + 1e-5 K` receives neither sensible nor latent residual cooling, and
non-finite or invalid cooling-zone state fails closed to zero delivery.

A single full-fraction system (`members.len() == 1`, `F >= 1.0`) bypasses
the plan entirely and executes the legacy path bit for bit, which is why
every single-system golden and every OCHRE parity fixture is unchanged.
`space_fraction <= 0.0` still resolves to `OperatingMode::Standby` with
zero draw and delivery.

Legacy single-zone autosizing
(`crates/hares-core/src/dwelling/autosize.rs`) scales the raw zone design
heating, cooling, and backup loads by the axis fraction before the ACCA
Manual S oversizing factors and the `<AutosizingLimits>` clamps, matching
OpenStudio-HPXML (`hvac_sizing.rb:1694-1711`). A partial single-zone system
is therefore sized once to `f * Q_design` and delivers up to its whole
autosized nameplate, with no `f^2` starvation. Simultaneous multi-zone
autosizing keeps the raw zone load unscaled and leaves the fraction to the
runtime delivery plan. On either path, a resolved fraction of `0.0` skips
the design-day solve and keeps the positive-capacity floor while runtime
stays in `Standby`.

## A declared assembly R-value sets the resistance of the LUT layers

For an opaque boundary matched to an envelope LUT row, the declared
`AssemblyEffectiveRValue` (or the older `RValue`) sets the construction's
resistance: the selection algorithm is unchanged (the construction and
finish filters, then the row whose `Assembly R Value` plus the computed
OpenStudio-HPXML v1.9 standard `AirFilm` sum is nearest the declared R),
and every layer resistance of the matched row is then multiplied by
`k = (declared R - standard films) / sum(row layer resistances)`, so the
layers plus the standard films equal the declared R exactly. The row's
layer capacitances are kept: they are mass, not resistance. A declared R
between two rows now moves the resolved resistance continuously instead
of leaving it at the row's until it crosses a row boundary - the declared
resistance is the boundary's resistance, not a staircase over it. The
envelope scales compose after it: a layer's resolved resistance is the
row's times `k` times `opaque_r_scale`, its capacitance the row's times
`thermal_mass_scale`.

The films in the equation are the boundary's single-source combined
standard `AirFilm` sum, keyed by its actual boundary type, tilt,
`FloorOrCeiling`, and exterior adjacency (see "The standard AirFilm table
is the single source for declared assembly R stripping" below), because
that is the convention the declared R speaks: HPXML's assembly R-value
includes the standard films. HARES's own film resistances are
convection-only (the radiative part rides the interior LWR network), and
their weather-computed sums exceed legitimate declared assembly R values -
an uninsulated roof at R-2.3 IP (0.405 m²·K/W) sits below its
convection-only film sum on the reference corpus - so the network's films
cannot be the measure of either the scaling or the error below. The
boundary's total conduction resistance is the declared R in the
declaration's convention plus the film-convention difference. The legacy
`convention_films` two-constant OCHRE wrapper (0.1585 m²·K/W for walls and
roofs, 0.2642 m²·K/W for floor/ceiling boundaries) remains only for the
compatibility `lookup` and `lookup_with_policy` callers; production
assembly uses `lookup_with_standard_films`. A `NominalRValue` layer sum is
already material-only, so when no assembly R is declared it selects against
the row's material `Assembly R Value` with no film adjustment.

A declared R at or below the standard film sum leaves no material
resistance: it is a construction error naming the boundary, the declared
R and the film sum. The old `FallbackR` clamp
(`(r - r_film_int - r_film_ext).max(1e-6)`) hid a non-positive material
remainder behind a near-zero resistance instead of rejecting it.
Slab boundaries and ground-coupled foundation walls, boundaries with usable
explicit material layers, fenestration, typed foundation walls and boundaries
without a declared R are unchanged by the standard-film rule.

OCHRE uses the LUT row as is: the declared `AssemblyEffectiveRValue`
selects the row (`get_boundary_rc_values`, the nearest-row match HARES
implements) and the row's precomputed layer resistances are used
unchanged, so the declared resistance is inert between rows. HARES's
scaling is a deliberate deviation, recorded here; the calibration
consumer scales the declared R (a continuous knob) rather than the
LUT's `Resistance (m^2-K/W)` column, which the `k` normalisation makes
inert.

## Wet-appliance hot water follows the OpenStudio-HPXML daily volume

The clothes washer's and dishwasher's daily hot-water volume is the
OpenStudio-HPXML v1.12.0 `calc_clothes_washer_energy_gpd` and
`calc_dishwasher_energy_gpd` result (ERI >= 2019A branch,
`HPXMLtoOpenStudio/resources/hotwater_appliances.rb:824-888` and `:607-675`,
fetched from the v1.12.0 tag): the cycles-per-year rule takes the
operational form (`scy = 123 + 61 n_occ` washer, `scy = 91 + 30 n_occ`
dishwasher, FSEC PF-464-15 Eqs. 1 and 3) when `NumberofResidents` is given
and the RESNET HERS Addendum 81 asset form (Eq. 4.2-34 and Eq. 4.2-36a,
split by apartment unit against every other facility type) otherwise; the
label algebra with the `defaults.rb:5523-5530, 5586-5594` defaults turns the
rated kWh into the water term; `UsageMultiplier` scales the annual energy
and the daily volume alike; a negative result clamps at 0; a home with
`NumberofResidents` 0 has neither. `extension/AdjustedAnnualkWh` is the
adjusted annual energy: it is the resolved energy, never the rated input of
a second adjustment (its water term back-derives the label-cycle energy the
adjustment algebra would have produced).

The volume is drawn the way OpenStudio-HPXML draws it: spread over the
`hot_water_clothes_washer` and `hot_water_dishwasher` schedule columns with
the peak flow the column's daily equivalent full-load hours give
(`resources/schedules.rb:1353-1365`), untempered at the water heater's hot
supply temperature (the appliances' WaterUseEquipment carries no target
temperature schedule, `hotwater_appliances.rb:483-497, 520-534`: the full
hot withdrawal, never mixed with cold mains), through the water heater's
scheduled draw beside the tempered fixture draw. The volume converts to mass
at the drawn water's density (`water_density_kg_m3` at the water heater's
hot supply temperature, its setpoint by default). For a home without a
schedule file the generator produces both columns from the appliance's own
weekday, weekend and monthly fractions, the same
`MonthWeekdayWeekendSchedule` object that shapes the electric cycle
(`hotwater_appliances.rb:63-65, 155-157, 480-482, 517-519`), scaled to the
daily water volume instead of the daily energy. Under an unavailable period
the two columns zero on the same steps as `clothes_washer` and `dishwasher`,
through the paired energy-use column's table row
(`schedules.rb` `set_unavailable_periods`, `:1433-1437`). The appliance's
own draw loop on the water heater's demand channel and its fixed per-cycle
volume (15 L washer, 6 L dishwasher) are gone, so the daily volume no longer
depends on the step length.

OCHRE's difference is its older cycle equations: `parse_clothes_washer` and
`parse_dishwasher` (`vendors/OCHRE/ochre/utils/hpxml.py:1243-1278,
1336-1370`) use the pre-Addendum-81 asset equations
(`scy = 164 + 46.5 n_beds`, `dwcpy = 88.4 + 34.9 n_beds`) over the
occupancy-adjusted bedroom count, and the same untempered spread through the
same columns (`ochre/utils/schedule.py:350-370`, `ochre/Models/Water.py:286-290`,
flat 1000 kg/m3 water). The test_ochre_parity suite carries that documented
difference.

Measured direction of the delta (the dwelling goldens, annual appliance hot
water): the parity homes' washer 27.4 to 9.8 L/d and dishwasher 21.1 to
9.7 L/d; bldg0176227's washer 17.1 to 28.2 L/d and dishwasher 31.2 to
14.0 L/d at 900 s; the volumes are identical at 60, 900 and 3600 s where the
old replay drew 39.4 L/d at 3600 s against 17.1 at 900 s. The appliance
electric energies move with the cycles rule; domestic hot water energy moves
with the volumes, and space heating or cooling follows the tank gains.

## Thermostat setpoints resolve by the OpenStudio-HPXML rule

Each HVAC side's thermostat setpoints (heating and cooling separately)
resolve from the first source the OpenStudio-HPXML rule names
(`HPXMLtoOpenStudio/resources/hvac.rb` `apply_setpoints`, master
`57bd1b88`, lines 1641-1741): a schedule file's setpoint column when the
file carries one ("permit mixing detailed schedules with simple
schedules", hvac.rb:1665); otherwise the HPXML's own setpoints
(`get_hvac_setpoints`, hvac.rb:1768-1829), which are the hourly
`WeekdaySetpointTemps*Season` and `WeekendSetpointTemps*Season` extension
arrays when both are declared, and otherwise the constant
`SetpointTemp*Season` element expanded with its setback
(`SetbackTemp*Season` over `TotalSetbackHoursperWeek*` from
`SetbackStartHour*`, hvac.rb:1785-1798); otherwise the default profile,
OS-HPXML's manual-thermostat defaults of 68 F heating and 78 F cooling
(`defaults.rb:2827-2848` `apply_hvac_control`). When a schedule column and
HPXML setpoints are both given, OS-HPXML warns "Both 'heating_setpoint'
schedule file and heating setpoint temperature provided; the latter will
be ignored." (hvac.rb:1669-1675) and the column wins; the warning is an
expected-warning case in OS-HPXML's own validation suite
(`test_validation.rb`, the `schedule-file-and-setpoints` case). HARES
resolves the same precedence and warns for every ignored HPXML input, so
no choice is silent. The schedule-file setpoint columns are degrees
Fahrenheit in OS-HPXML's detailed-schedule convention ("Detailed Schedule
Inputs", <https://openstudio-hpxml.readthedocs.io/en/latest/workflow_inputs.html>;
converted in `resources/schedules.rb:1465-1484`), and HARES reads them the
same way: the parser converts every value of a `heating_setpoint` or
`cooling_setpoint` column from Fahrenheit to Celsius at the parse, once
per value, with the faithful formula `(t - 32.0) * 5.0 / 9.0` (the
`uom` conversion reached Celsius through the kelvin base with rounded
offset constants and landed ulps off the formula's exact value; the
Fahrenheit setpoint test's independent bit pin found it), so every
reader downstream sees one column of one
unit. The conversion is unit-for-unit: OS-HPXML's `convert_setpoints`
applies the on-off thermostat's deadband offset after its own conversion,
and HARES's deadband is the thermostat's own configuration, not a
schedule-column property; OCHRE converts the same columns from
Fahrenheit at its schedule load
(`vendors/OCHRE/ochre/utils/schedule.py:408-427`) with no offset. The
schedule-file setpoint columns are not pair-reconciled: OS-HPXML's own
semantics separate the sides by the on-off `offset_db` (the deadband
offset folded into the simple-setpoint profiles,
`hvac.rb:1809-1810`, and the thermostat's cutout difference,
`hvac.rb:1746`; its setpoint-adjustment loop runs only when both sides
resolve from HPXML setpoints, `hvac.rb:1690`), while OCHRE reconciles
the schedule columns at load, clipping every step whose cooling and
heating setpoints sit within 1 C of each other to half a degree around
their mean (`vendors/OCHRE/ochre/utils/schedule.py:620-629`); HARES
keeps the columns as written and records the divergence from OCHRE. The
direction of the change: a schedule file written for the HPXML ecosystem
(previously read as Celsius) drives cooler: a 70 F heating column reads
21.11 C, not 70 C, so heating energy and mean zone temperature fall on
any home whose schedule file carries setpoint columns; no committed
golden carries one, and no golden moved.

The active source per side is recorded where the setpoints resolve
(`crates/hares-input/src/setpoint_source.rs`, the equipment spec's
`heating_setpoint_source` / `cooling_setpoint_source`), so the run's
provenance names where each thermostat's setpoints came from: the schedule
column, the HPXML control, or the default profile. OCHRE lets the column
take precedence without a warning (`vendors/OCHRE/ochre/utils/schedule.py:408-427`);
the warning follows OS-HPXML, not OCHRE.

## A constant setpoint override replaces the resolved setpoint sources

A dwelling-level equipment override that sets a constant setpoint
(`setpoint.heating_setpoint_c` or `setpoint.cooling_setpoint_c`) replaces
the setpoint source the resolution stamped for that side (the schedule
column, the HPXML control's setpoints, or the default profile): the merge
removes the matching `*_setpoint_source`, so the constant is the tier the
thermostat reads. OpenStudio-HPXML has no equipment-override channel; the
override is HARES's configuration surface, and "accepted means applied"
(the engine's own rule) is what makes it a setpoint the thermostat
follows rather than a value the sources outrank. The equipment init's
deadband reconciliation never moves a side the config names a constant
for: the unnamed axis opens the gap, the same named-axis rule the
thermostat's control signals follow, and a violation with both sides
named is a construction error, since named constants never move and
there is no unnamed axis to open the gap on. OCHRE's thermostat resolves its
heating and cooling setpoints from its schedule and control signals the
same way every step (`vendors/OCHRE/ochre/Equipment/HVAC.py`), with no
constant-override tier; the record of the active source names the
override when it applies. The direction of the change: a run that sets a
constant setpoint override moves from the resolved tier to the constant
(the acceptance run's heating setpoint 20 C to 25 C, the delivered
heating and gas power up with it); no committed golden sets one, and no
golden moved.

## Weather reads follow the EnergyPlus interpolation rules

A weather step's values are the EnergyPlus weather rules' values, read
from the vendored EnergyPlus (commit `f7c103167a`) and its published
references. HARES previously resampled weather with PCHIP curves and a
half-hour record shift; both are gone, replaced by the rules below.

### Point values: Last Hour Interpolation

For an hourly file at a step shorter than an hour, every point field is
the linear last-hour interpolation, evaluated for the step's end:
`Value_TimeStep = LastHourValue * Weight_LastHour + ThisHourValue *
Weight_ThisHour`, `Weight_ThisHour = CurrentTimeStep /
NumberOfTimeStepsInHour`, `Weight_LastHour = 1 - Weight_ThisHour`
(EnergyPlus Input Output Reference, "Weather Data Hourly Interpolation",
`doc/input-output-reference/src/weather-data/weather-data-hourly-interpolation.tex`;
the loop at `WeatherManager.cc:3093-3121`, the weights at
`:8343-8347`). Hour 1 is 00:00:01 to 01:00:00, so a record's value is
reached at the end of its hour. The published weights for four steps per
hour are 0.25, 0.5, 0.75, 1.0 on the this-hour value; for six, 1/6 to
6/6. Interpolation runs only when the file has one record per hour and
the run has more than one timestep per hour (`WeatherManager.cc:3043`).

At a one-hour step each step takes the record of the hour it ends in.
The fields that interpolate linearly: dry bulb, dew point, relative
humidity, barometric pressure, wind speed, opaque sky cover and
horizontal infrared (`WeatherManager.cc:3094-3105`). Wind direction
interpolates on the circle with the same weight
(`interpolateWindDirection`, `:3174-3188`). Liquid precipitation is the
weighted hourly depth divided by the steps per hour (`:3119-3120`). Sky
temperature is recomputed from the step's interpolated inputs, never
interpolated itself (`calcSky`, `:3106-3113`). Day boundaries read the
previous day's hour-24 record as last hour; the run's first hour reads
the record the first-hour rule names (below).

### Solar values: the midpoint interpolation

The solar values on the weather file are average values over the hour,
and "For interpolation of hourly weather data (i.e., when the specified
timestep is greater than 1), the average value is assumed to be the
value at the midpoint of the hour" (EnergyPlus Engineering Reference,
"Weather File Solar Interpolation",
`doc/engineering-reference/src/climate-sky-and-solar-shading-calculations/climate-calculations.tex:304-306`).
The weights are EnergyPlus's `SolarInterpolation` table
(`WeatherManager.cc:8343-8375`): for an even number of steps per hour N,
the step ending at the half hour has weight 1.0 on its own hour's
record and the weight falls by 1/N per step each side (N = 4: 0.75,
1.0, 0.75, 0.5); for N = 3 the weights are 5/6, 5/6, 0.5; for odd
N >= 5 the two middle steps take `1 - 1/(2N)`. A step is before the
half hour when `2*ts < N`, at it when `2*ts == N` and after it when
`2*ts > N` (`WeatherManager.cc:3081-3091`). Before the half hour the
remainder goes to the previous hour's record, after it to the next
hour's (`:3074-3091`, `:3113-3116`): linear interpolation between hour
midpoints, evaluated at the end of each timestep. Beam and diffuse are
interpolated this way. After the half hour of hour 24, the next-hour
value is hour 1 of the same day's records, not the next day's hour 1
(`NextHr = (hour == 24) ? 1 : hour + 1`, `:3061-3065`); before the half
hour of hour 1, the previous-hour value is the previous day's hour 24
(`wvarsLastHr`, carried across days, `:3124`), except in the run's
first hour, where the first-hour rule names the record
(`:3050-3056`). The same interpolation is used for repeated warm-up
days (`idd/Energy+.idd.in:1488`).

### First hour, record labels, sub-hourly files

The first hour of the run interpolates from hour 24 of the run's first
day (`Hour24`, the default) or hour 1 (`Hour1`), the config field
`first_hour_interpolation` (EnergyPlus RunPeriod "First Hour
Interpolation Starting Values",
`doc/input-output-reference/src/overview/group-location-climate-weather-file-access.tex:717-721`).
"Note that this option only affects the first hour of the first day in
the entire run period" (`:721`); the code sets the whole previous-hour
record from it once per environment (`WeatherManager.cc:3050-3056`), so
it governs the solar previous hour of the run's first hour too. No step
reads a record before the run's first day.

A record's stamp labels its interval's end for EPW, TMY3 and ResStock
CSV (a record stamped `h` covers `(h - 1 h, h]`), and its interval's
start for PSM3 (a record stamped `t` covers `[t, t + interval)`, so an
hourly PSM3 record stamped `t` is the record of the hour ending
`t + 1 h`). The metadata carries this as the record label; a
sub-hourly file's records are the run's timesteps when the file's
interval equals the step, and the run is a construction error naming
both intervals when it does not, as EnergyPlus refuses the mismatch:
"Number of intervals per hour on Weather file does not match specified
number of Time Steps Per Hour" (`WeatherManager.cc:715-722`). A step
shorter than an hour must divide the hour (EnergyPlus allows only
timesteps per hour evenly divisible into 60,
`idd/Energy+.idd.in:925-936`). An hourly file at a step longer than an
hour keeps the interval mean of the records the step covers (EnergyPlus
has no timestep longer than an hour).

OCHRE shifts every record's stamp by a fixed `timedelta(minutes=30)`
whatever the file's interval (`ochre/utils/schedule.py:169`, applied at
`:110`) and its `resample().ffill()` (`:555`) carries the last stamp at
or before each step: a half-period lag and a zero-order hold. That is
the pvlib midpoint convention, which the EnergyPlus rules above
replace; the OCHRE comparison's own hold file (the adapter's
OCHRE-convention construction) is read directly at its interval.

### Where HARES's weather fields differ from EnergyPlus's

Three places, deliberate:

- **Surface albedo.** EnergyPlus does not carry the file's albedo into
  its per-timestep weather: the value is read only into the missing-data
  defaults (`WeatherManager.cc:2936-2938`, `:3031`) and the
  interpolation loop assigns no albedo. HARES holds the hour's record.
- **Total sky cover.** EnergyPlus interpolates total and opaque sky
  cover (`:3098-3100`); HARES's weather has no total sky cover field
  (`crates/hares-input/src/weather.rs`, opaque sky cover only), so that
  field has no counterpart to interpolate.
- **Global horizontal irradiance.** EnergyPlus keeps no global
  horizontal in its per-timestep weather (the `WeatherVars` set,
  `WeatherManager.hh:713-732`); HARES applies the same midpoint weights
  to GHI as to beam and diffuse, a HARES extension recorded as such.

## Weather is addressed by calendar date: typical and actual years, wrap, Feb 29

A run's steps read weather records by the step's **local standard time
calendar date and hour** (the site's standard offset; daylight saving
shifts schedules, not weather), never by a running index. The config
field `weather_year` selects the EnergyPlus rule: `typical` (the
default) or `actual` (RunPeriod "Treat Weather as Actual", which
defaults to No, `idd/Energy+.idd.in:1480-1484`).

- **Typical.** The file's month, day and hour address the records
  whatever the stamps' years: a run past Dec 31 continues at Jan 1 of
  the file (wrap by day of year, `WeatherManager.cc:929-941`). A file
  whose data period is not a complete year (Jan 1 to Dec 31) is a
  construction error naming the period and the inputs that need a
  complete year: the water-mains annual mean and monthly range and the
  ground temperature the parsers derive from twelve monthly dry-bulb
  means. EnergyPlus runs a partial typical period when the run lies
  inside it (`WeatherManager.cc:941-991`), but its weather-file
  water-mains correlation needs twelve complete months and otherwise
  falls back to a fixed 10.0 C; HARES always derives the mains from the
  weather file and substitutes no value it was not given, so a partial
  file has nothing to run on.
- **Feb 29.** In a non-leap run year a typical file's Feb 29 records
  are skipped (`WeatherManager.cc:2816-2828`, the condition at
  `:2817`). For a leap-year run over a file that has no Feb 29, HARES
  does what EnergyPlus does: Feb 29 is **not simulated** (EnergyPlus
  simulates such a year as a 365-day year: `IsLeapYear` requires the
  file to allow leap years (`:8456`), `LeapYearAdd` is 0 (`:873-876,
  1906`), and the missing Feb 29 is fatal only for actual weather
  (`:2832-2836`)). The run still covers the calendar interval
  `[start, start + duration)`: the clock steps from the last step of
  Feb 28 to Mar 1 00:00, no output row is labelled Feb 29, and every
  later date reads its own calendar date's records. Weather and
  synthetic annual schedules share the one rule (the schedule's own
  365-day row mapping); explicitly timestamped schedules instead use
  elapsed seconds from their first timestamp. A typical file that has
  Feb 29 records is read by a leap-year run, and then no day is skipped.
  A `start_time` on a
  skipped Feb 29 is a construction error naming the date.
- **Day types.** The day type every simulated date's readers see (the
  schedule's weekday and weekend profiles, the HPXML weekday/weekend
  setpoint profiles) is the date's own **calendar weekday**, including
  after a skipped Feb 29. This is the one weather edge case where HARES
  departs from EnergyPlus: EnergyPlus advances the day of week by one
  per simulated day (`WeatherManager.cc:2856-2859`), so after a skipped
  Feb 29 every later date is one weekday behind its calendar weekday,
  which its own Input Output Reference calls incorrect: "when the
  weather is treated as non-actual, the leap day will be skipped if it
  is not present, resulting in incorrect day types for the remainder of
  the year"
  (`doc/input-output-reference/src/overview/group-location-climate-weather-file-access.tex:597-601`).
  HARES does not reproduce that known defect: a schedule's weekday and
  weekend profiles must fall on the days the calendar says.
- **Actual.** The run's first and last steps must lie inside the
  file's own dated records (the stamps the parser keeps as the file
  states them; an `IntervalEnd` file's dated range runs from its first
  stamp less one interval to its last stamp), or construction fails
  naming both ranges (`WeatherManager.cc:904-926`, fatal at `:990`).
  A run that includes a Feb 29 the file has no records for fails
  construction naming the year (`:888-899`, `:993-996`).

The resolved clock a validate() reports carries the run's simulated
step count (the calendar steps less any skipped Feb 29), so a caller
checks a table's row count against the engine, not against its own
calendar arithmetic. At `tracing` debug, the calendar mapping and day
type are logged at each day boundary where a wrap or leap-day rule
applies.

## Warm-up converges by the EnergyPlus criteria

The run's warm-up repeats the run's first day until the EnergyPlus
warm-up convergence criteria are met
(`vendors/EnergyPlus/src/EnergyPlus/HeatBalanceManager.cc:3309-3430`,
`CheckWarmupConvergence`; the tolerances and day counts are the
`Building` object's fields N2 to N5, `idd/Energy+.idd.in:536-575`), or
until the maximum day count is reached, whichever comes first. After
each warm-up day, for every zone (EnergyPlus compares every zone,
unconditioned included):

- the daily maximum zone air temperature changed from the previous
  warm-up day by at most the temperature tolerance, and the daily
  minimum the same (`:3330-3336`, `:3342-3348`);
- the daily peak HVAC heating delivered to the zone: when today's peak
  exceeds 1e-4 W, both days' peaks are floored at 100 W (`MinLoad`,
  `:3320`) and the relative change must be at most the loads tolerance
  (`:3350-3364`); a peak at or below 1e-4 W passes;
- the daily peak HVAC cooling delivered to the zone, the same rule
  (`:3366-3380`).

The daily peak HVAC load is the zone's total sensible HVAC delivery:
the convective (air-side) sensible share plus the long-wave radiant
share of the `HvacHeating` or `HvacCooling` port category. EnergyPlus's
load criterion is not a pure air-side quantity for every system: a zone
system credited through `NonAirSystemResponse` puts its whole sensible
output into `SNLoad` and therefore into `airSysHeatRate` /
`airSysCoolRate` (`ZoneTempPredictorCorrector.cc:4104`,
`DataZoneEnergyDemands.cc:326-331`), including the radiant-convective
baseboards and the radiant cooling panel
(`ZoneEquipmentManager.cc:3908`, `:3921`, `:3959`, `:4066`), while the
high-temperature radiant system splits its output between the surfaces'
radiant balance and direct zone convective and latent gains
(`SumConvHTRadSys`/`SumLatentHTRadSys`), while the low-temperature radiant
systems reach only the surfaces' radiant balance; neither is credited
through `SNLoad` (`ZoneEquipmentManager.cc:3964`, `:3975-3992`). HARES
counts the whole sensible HVAC delivery (convective plus radiant) for
every HVAC class:
it matches EnergyPlus's credited total for the radiant-convective
systems above, and is deliberately more inclusive than `SNLoad` for
the surface-only radiant systems EnergyPlus does not credit there, so
a future HVAC class that reports `radiant_gain_w` is not under-counted.
No shipped HVAC class reports a non-zero radiant HVAC gain today, so
the criterion's numbers on the current catalogue are unchanged. The
100 W floor and the 1e-4 W pass-through threshold are applied to that
total exactly as before.

The recorded final-day residuals keep the worst-temperature summary
(`worst_zone`, the zone with the largest daily-maximum temperature
residual, and its own four residuals) and also carry `failing_zones`:
every zone that failed at least one check on the final warm-up day,
with its own four residuals and `failed_checks` naming which of the
daily max temperature, daily min temperature, daily heating load and
daily cooling load checks it failed. The summary row can name a
different zone than a failing one (a zone whose temperature residual
is largest may still pass while another zone fails a load check). The
non-convergence warning names each failing zone with its failed checks;
a converged day's `failing_zones` is empty.

The defaults are EnergyPlus's: the temperature tolerance 0.4 delta C,
the loads tolerance 0.04 (a fraction; the IDD gives the field
`\units W` at `Energy+.idd.in:542` but the code uses it as a
fraction), at least 1 and at most 25 warm-up days. A minimum above the
maximum is a configuration error in HARES; EnergyPlus silently resets
the maximum to the minimum with a warning
(`HeatBalanceManager.cc:686-697`). At the maximum without convergence
the run continues: the outcome is recorded on the run health, a
warning names each failing zone and its failed checks, and a health
policy may escalate the non-convergence to a run failure. EnergyPlus
reports its
`ShowSevereError` per unconverged zone and continues
(`:3382-3424`). A non-finite residual is never a comparison result:
it fails the run with `NanDetected` naming the zone and the day.

HARES previously compared only the last step's temperatures of the
conditioned zones between consecutive warm-up days at 0.5 delta C,
never the loads, the daily extremes, the unconditioned zones or a
minimum day count; the doc comment called 0.5 the EnergyPlus default,
which the EnergyPlus sources do not say (the IDD default is 0.4). The
days-run delta of the new criteria against the old rule, measured on
the warm-up fixtures: the conditioned homes that stopped at 2 days now
run 3 (their first day-over-day daily-extreme and load residuals sit
above the 0.4 and 0.04 tolerances the old rule never read), the leap
fixture now converges on day 2 where the old rule took 3, and the
heavyweight BESTEST 900 pair runs 4 days where the old rule stopped at
2 with a 5.2 delta C daily-min residual and a 47 percent load residual
still open. The per-day per-zone residual tables are in the
measurement log.

OCHRE runs a fixed `initialization_time` with no convergence test
(`vendors/OCHRE/ochre/Simulator.py:136-140`): the reference
initializes by simulating forward from the start for the fixed period
and resetting the clock, whatever the residuals. The warm-up's initial
condition feeds every record; a HARES-OCHRE comparison's first
simulated window inherits whatever each side's initialization
produced, so the days-run delta above is a difference between the two
initializations, not a defect of either.

## The billing month closes on the start's day-of-month anniversary

The monthly billing cycle's periods are anniversary-based: the run's
first period opens at the run's start and closes at the start's day of
month in the following month, midnight in the tariff's zone
(`compute_period_end` in `crates/hares-tariff/src/billing.rs`), so a
January 25 start bills January 25 through February 24 into one period.
The anchor day is the first period's start day, carried unchanged across
the closes: each period end is the anchor day clamped to that month's
length, so the chain never drifts. A December 31 start closes January
31, February 29, March 31, April 30 and keeps returning to the 31st;
computing each end from the previous end instead would close February 28
and stay on the 28th forever. A mid-run tariff attach joins the period
the anchored chain holds open at the attach instant.

A step's energy bills to the period whose span holds it: the dwelling
hands the tariff evaluator the step's end time, and the evaluator folds
the step in, then closes its period when that time has reached the
period end. The step ending at a period boundary is the closing period's
last step; the step starting there books to the period it opens. A
tariff attached exactly at a boundary opens the new period, and the
boundary step books to it on a mid-run attach and on a from-start run
alike: both routes agree, and every kWh is billed exactly once. A period
closed before its own end bills its fixed and demand charges prorated to
the span the tariff served, per the replacement and finalize rules.

The vendored OCHRE computes no utility bills, so this number has no
OCHRE comparison. Direction of the delta: no golden fixture's numbers
move (the one tariffed golden closes no billing boundary inside its run);
a run that spans a cycle boundary moves the boundary step's energy, cost
and peak from the closing period's summary to the opening one's, with
the totals across the periods unchanged.

## A not-applicable output value is null, never 0.0

An output column's cell reads null wherever the underlying quantity does
not apply to the current state, so the consumers' statistics (means,
sums) are not poisoned by zeros-as-data. The catalogue decides, per
variable, what a missing value means (`VariableDef.nullable`,
`crates/hares-output/src/catalogue.rs`), and every variable's
nullability is logged at catalogue build (`tracing` at `debug`):

| Variable class | Nullability | What a missing value means |
|---|---|---|
| Electric power, gas power, energy, capacity (thermal output), reactive power, backup resistance power (ER), fan power, main power, runtime fraction, latent gains, the on/off schedule state, the end-use aggregates | not nullable | physically zero when the component is inactive: the producer writes 0.0; a declared channel's absence is a wiring defect that fails the run (OR-5) |
| Operating mode, setpoint, SOC, COP, sensible heat ratio, speed index, defrost state, power factor at zero apparent power (was the 1.0 sentinel), the scheduled and runtime setpoint columns before the first reconcile, every actor telemetry field, every verbosity-8 pass-through field as its `TelemetryField` declares | nullable | a missing value is null in the report |
| Summed cells (duct losses, end-use aggregates) | nullable | a zeroed accumulator per step; null only when the dwelling has no contributing equipment, which the catalogue knows at assembly |

The producers that publish `None`: the heat-pump heater, the heat-pump
cooler and the air conditioner write COP `None` when the step's runtime
is 0 or the mode is Off (the ratio is undefined without compressor
input); the cooling equipment writes the sensible heat ratio only when
the step's sensible cooling is above 0 (the init insert of 1.0 is
removed). Metrics and aggregation: a sum skips nulls; a mean divides by
the count of non-null cells and the count is reported as the variable's
companion valid-count variable; a period or fold with no non-null cell
is null.
## A fleet's Enum column folds to the weighted operating Mode

A fleet's `Enum`-kind columns (the per-equipment operating modes, the
compressor speed, the EV connection state and charging level, an actor's
declared enum channel) fold by the weighted Mode in both fleet stages:
each home's over-time reduction takes the period's most frequent code,
ties to the lowest code, exactly the reporting reducer's Mode rule
(`crates/hares-output/src/reduce.rs`), and the across-homes fold takes
the code with the greatest summed home weight, ties to the lowest code.
A mean over mode codes is never taken: the codes are labels of an
enumeration, not quantities, and their mean is no code. A period whose
steps visit codes 0, 0, 0 and 2 reduces to 0, not to the mean 0.5; a
two-home fleet whose modes disagree folds to the code with the greater
summed weight, never to the average of the two codes. A home whose mode
cell is null does not vote, and a cell no home voted on is null.

Before this rule the fleet's unit-keyed rules averaged the mode columns
over time and across homes: the mode columns' unit is the dimensionless
`-`, so they took the mean through the dimensionless entry, and the EV
code columns fell through their name suffix to the mean as well. The
`Enum` column's field now carries its label count in the schema metadata
(`enum_labels`, written beside the unit by the schema builders), which is
what feeds the Mode rule's per-code counting in both stages.

Binary state columns (`VariableKind::State`: the on/off schedule column,
the defrost cycle state) keep the weighted mean, which is the duty
fraction, not the Mode.

OCHRE has no fleet fold to compare with: the fleet aggregation is HARES's
own surface, and this rule's only reference is the declared aggregation
of the catalogue itself. Direction of the delta: no golden moves (the
fleet goldens' verbosity-2 selection holds no `Enum` column, so every
golden compares bitwise); a fleet run at a selection that holds mode
columns moves those columns' cells from the mean of the mode codes to
the weighted Mode, carried by the acceptance tests.

## A fleet's `Time` labels are the local site time

The fleet's aggregate and covered-weight rows are labelled at each
period's start in **local site time**, as a naive Arrow
`Timestamp(Millisecond, None)`: the same convention every per-dwelling
output already follows (`03-output-reporting.md` OR-7), so the fleet's
`Time` is no longer the one output that is neither naive nor a
timestamp. The rule (`decision-log.md` `dl-i08-architecture.time` and
`.fleet`): a single-offset fleet's labels are the homes' own local wall
clock; a multi-offset fleet declares its alignment, and `LocalClock`
labels by the local wall clock each folded home's step in the row
starts at while `Instant(offset)` labels by the declared reference
zone's wall clock. The schema metadata records the offset, the homes'
shared site offset or the declared reference zone, as
`hares:utc_offset_s` (adding it to a label gives the UTC instant);
under `LocalClock` no single offset applies and none is recorded.

Before this rule the fleet's `Time` was a Utf8 RFC 3339 string: an
undeclared fleet and `Instant(+00:00)` rendered each row's start
instant in UTC with a `Z` suffix (a UTC-5 home's local midnight read
`2018-01-01T05:00:00Z`), `Instant(offset)` rendered the instant at the
declared offset, and `LocalClock` rendered the naive local period start
as text: labels, not timestamps, and UTC-shaped whatever the homes'
local time.

OCHRE has no fleet aggregation to compare with: the fleet's output
surface is HARES's own, and the per-dwelling convention it now follows
is the naive local standard time the engine reports everywhere else.
Direction of the delta: the three fleet goldens' `Time` labels move
from the RFC 3339 strings to the naive local timestamps in the
`aggregate` and `covered_weight` products (the `homes` and
`fleet_report` products carry no `Time` column and are unchanged); no
energy, power or weather number moves.

## Unified defrost physics and the HPXML timed reverse-cycle policy

Both defrost control modes now share one reverse-cycle EIR evaluator and one
power de-averaging rule, and HPXML air-source heat pumps resolve the
EnergyPlus/OpenStudio timed reverse-cycle policy.

The reverse-cycle EIR modifier is evaluated by one
`eval_reverse_cycle_defrost_eir` for both `Timed` and `OnDemand`. With no
configured curve (`defrost_eir_coeffs: None`), the modifier is the
OpenStudio-HPXML `Defrosteir` scalar `0.1528` (`hvac.rb:3401`), never the
legacy `1.0` fallback; a configured curve is always evaluated with the
standard `Curve:Biquadratic` term ordering
`c0 + c1*wb + c2*wb^2 + c3*db + c4*db^2 + c5*wb*db`, both inputs floored at
`15.555 C`, and the result clamped non-negative. The inlet wet-bulb is
required only when the curve has a nonzero wet-bulb coefficient (`c1`, `c2`,
or `c5`), so constant and outdoor-only curves and the `None` default skip the
inlet wet-bulb solve (coil saturation `humidity_ratio_from_twb` still runs);
a continuing discrete defrost event whose outdoor
conditions have crossed above `max_oat_defrost_c` still receives the
wet-bulb its curve needs in both preview and commit. The `OnDemand`
continuous compressor-power multiplier follows the EnergyPlus pre-defrost
basis `0.954 * (1 - time_fraction)` (`DXCoils.cc:11338, 11354, 11484,
11501`), replacing the post-defrost-capacity ratio `0.954 / 0.875`.

One mode-independent `defrost_power_multiplier` serves committing and
previewing steps on both the ideal and non-ideal paths: a continuous step
applies `defrost.power_multiplier`; a discrete Accumulating step applies the
bare `0.954` for `OnDemand`, and for `Timed` the unclamped
`power_multiplier / (1 - time_fraction)` (or `0.0` when `time_fraction` is
`1.0`), so high-duty overrides such as `0.166667` exceed unity in the
accumulating phase (for example `M_pwr_acc = 1.043081` at `-5 C`, `w = 0.0021`
and `1.064951` at `-5 C`, `w = 0.0016`) and fine-step discrete compressor
electricity and defrost extra power match the coarse-step continuous integral;
`Disabled` applies `1.0`. Discrete Accumulating capacity keeps the physical
`(capacity_multiplier / (1 - time_fraction)).clamp(0.0, 1.0)` ceiling so a
frosted coil never delivers more than 100% of its frost-free steady capacity.
Whenever `capacity_multiplier <= 1 - time_fraction` (which holds
unconditionally for `time_fraction <= 0.091`, including the EnergyPlus/OpenStudio
IDD default `0.058333` where `0.909 / (1 - 0.058333) = 0.9653 <= 1.0`, and for
`0.166667` at `-5 C`, `w = 0.0021`), the cap never engages and discrete
delivered heat converges to the continuous model; at elevated
`time_fraction > 0.091` in dry winter air where
`capacity_multiplier > 1 - time_fraction` (such as `0.166667` at `-5 C`,
`w = 0.0016`), the `1.0` ceiling bounds the discrete cycle's average capacity
at `1 - time_fraction`. `DefrostConfig::validate` also rejects negative or
non-finite `defrost_power_w`. The old
`if self.use_ideal` forks are gone, so preview and commit agree bit for bit
and the non-ideal discrete path de-averages compressor input power too.
Raw coil heat at full runtime remains `Q0 * M_cap`; HARES subtracts the melt
term `q_defrost_w` from delivered capacity for First-Law conservation, so tests
pin the raw coil heat, post-melt delivered capacity, fan heat, ordinary
compressor power, defrost power, total
power, and COP separately rather than asserting COP alone. Telemetry exposes
the post-melt `hp_capacity_w`, the melt term `defrost_q_w`, the defrost draw
`defrost_extra_power_w`, and the unit's component and total powers.

The timed default frequency is the EnergyPlus/OpenStudio IDD value
`0.058_333` (3.5 min/hr; `Energy+.idd.in:57479, 57635` and `OpenStudio.idd`).
ResStock 2025.1 single-speed heat pump IDFs emit `0.166667` solely because
OpenStudio `v3.9.0` `CoilHeatingDXSingleSpeed.cpp:711` hardcodes that value in
contradiction of both IDD defaults, while the multi-speed coil emits
`0.058333`; HARES keeps the IDD default and callers matching those single-speed
IDFs can set `defrost_time_fraction = 0.166667` explicitly (the high-duty test
covers that value).

HPXML resolution reads
`SoftwareInfo/extension/SimulationControl/AdvancedResearchFeatures/DefrostModelType`
fail-closed: `standard` or absent maps `air-to-air` and `mini-split` heat
pumps to `Timed + ReverseCycle + 0.058333` with `defrost_eir_coeffs: None`
(`0.1528`), insert-if-absent so explicit overrides win, and surviving the
autosize rebuild; `advanced` fails closed on air-source heat pumps
(`air-to-air` and `mini-split`), naming the XML path, `heat pump`, and system
id. For ground- and water-source heat pumps, HPXML leaves the typed config at
`DefrostConfig::default()` (`OnDemand`), while runtime construction supplies
`Disabled` for default `OnDemand` loop-source units and preserves explicit
non-`OnDemand` overrides (such as explicit `Timed`); typed and programmatic
`DefrostConfig::default()` stays `OnDemand`.

Direction of the delta: the ASHP-bearing goldens re-captured with
`git_dirty=false` (`full_year_900s_dst` under `-F dst`, `weather_wrap_900s`,
`leap_year_february_900s`, and `fleet_mixed_offset`), while the other eight
manifests stay bitwise identical. Gross consumption moves
`fleet_mixed_offset` home 1 189.14 to 188.34 kWh, `leap_year_february_900s`
162.85 to 162.60 kWh, `weather_wrap_900s` 232.38 to 229.37 kWh, and
`full_year_900s_dst` 11159.10 to 11090.55 kWh, with heating COP rising at
each. The 24 h OCHRE parity HARES heating record moved 24.3788 to 22.8496
kWh and the total 45.7862 to 44.2570 kWh; the 48 h thermal-trace HARES
heating record moved 23.3257 to 22.4363 kWh (the OCHRE sides are the
vendor's own, unmoved). The cz4a per-step diagnostics snapshot
(`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is re-captured
with the same physics: zone 1 temperature moves by up to 0.0315 C, zone 1
thermal gain rises by up to 829.9 W at step 7, and net electrical draw falls
by up to 623.1 W at step 8. All 13 Rust parity fixtures pass without a
`RecordedDivergence` change, both Python OCHRE suites pass with zero hidden
`OnDemand` overrides, `CHECKPOINT_VERSION` stays `36`,
`HEATER_CHECKPOINT_VERSION` stays `8`, `AC_CHECKPOINT_VERSION` stays `7`, and
no telemetry key is added. See `docs/alignment/DIVERGENCES.md` D-053.

Source: EnergyPlus `DXCoils.cc:11338, 11354, 11484, 11501` and
`Energy+.idd.in:57479, 57635`; OpenStudio-HPXML `hvac.rb:3401` and
`v3.9.0` `CoilHeatingDXSingleSpeed.cpp:711`; OCHRE `Equipment/HVAC.py:1150,
1172` for the older cycling equations HARES does not follow.

## The defrost penalty is applied by one model

A heat pump's defrost penalty exists in the engine as two models of the
same physics: the continuous EnergyPlus ERM 26.1 on-demand model (the
capacity multiplier `0.875 * (1 - tf)`, the melt term, the averaged
defrost power, OCHRE's implementation, `HVAC.py:1141-1166`) and a
HARES-specific discrete frost cycle that resolves the same penalty into
explicit events (a zero-capacity defrost of `cycle_duration_s` firing
once per `cycle_duration_s / tf` seconds). Both were applied at once: the
continuous multipliers on every frost-condition step and the
full-intensity events on top, so a cold-climate ASHP carried the penalty
twice (the composed run delivered about one point of capacity less than
the continuous model alone at near-freezing conditions and metered about
2.1x the continuous model's defrost electric, because the discrete
trigger also under-fired its own documented duty).

The rule now: the discrete frost cycle owns the penalty and the
continuous model feeds only the frost accumulator. The cycle's
Accumulating phase carries the bare frost derate (0.875 for OnDemand, and
`capacity_multiplier / (1 - time_fraction)` clamped to [0, 1] for Timed)
and the melt term without the continuous model's duty factor - the duty is
the cycle's own events - and its Defrosting phase draws the continuous
average concentrated into the event window (the draw is
`extra_power_w / tf`), so the cycle's averages reproduce the continuous
model's: the discrete and continuous-alone runs deliver the same heat
within 1 percent whenever the accumulating-capacity ceiling does not engage
(always for OnDemand and for Timed with `time_fraction <= 0.091`, including
the `0.058333` default; see the ceiling qualification above for elevated Timed
duty fractions in dry air) and meter the same defrost-electric integral. Power
de-averaging follows the unified `defrost_power_multiplier` in the
"Unified defrost physics and the HPXML timed reverse-cycle policy" entry
above (bare `0.954` for OnDemand, unclamped `power_multiplier / (1 - tf)`
for Timed). The cycle trigger honors its
documented duty: the trigger fires at
`cycle_duration_s * (1 - ewma_time_fraction)` frost-seconds, which gives
one `cycle_duration_s` event per `cycle_duration_s / tf` seconds (duty
tf), and the EWMA persists across events so no cycle re-ramps the
threshold. Disabling the discrete cycle (`defrost_discrete_cycle: false`)
selects the continuous model alone.

OCHRE runs the continuous model only. The discrete cycle remains a HARES
extension (the docs call the resolution out); its averaged behavior is
now the continuous model's within its step resolution, and at timesteps
coarse against the 210 s event the event occupies whole steps, which
quantizes the realized duty upward. Direction of the delta: the
ASHP-bearing goldens re-captured (`fleet_mixed_offset`,
`leap_year_february_900s`, `weather_wrap_900s`, `full_year_900s_dst`);
the defrost electric integral fell to the continuous model's own, and the
48 h OCHRE thermal trace's heating fell 31.37 to 28.96 kWh with the
overnight divergence against OCHRE tightening 1.23 to 0.78 C.

The coarse-dt guard (2026-10-26): the consolidation's own measurement
exposed the coarse-timestep regression it carried while it fixed the
fine-dt duty. At steps coarse against the 210 s event the event occupies
whole steps and the realized duty quantizes upward: 1.00x the documented
time fraction at 10 s, 1.12x at 60 s, 1.33x at 300 s, 2.66x at 900 s and
5.32x at 3600 s (at 3600 s the ASHP delivered zero heat every other frost
hour). This row repays that regression, and its record says so plainly:
the first fix's coarse-dt over-application is what moved the ASHP-bearing
goldens a second time. The repair: the discrete cycle resolves its event
only at steps the event can hold whole; when the step exceeds
`cycle_duration_s` (the event's own length, the cycle duration capped by
the max defrost duration) the engine auto-selects the continuous model
and the tracker stays dormant
(`DefrostCycleTracker::resolves_event_at`). The choice is against the
EnergyPlus defrost models (the external verification's items 1a through
2, all EXACT or DIVERGENT-DOCUMENTED): EnergyPlus has no discrete defrost
event at all; its ERM 26.1 fractional model applies the time-averaged
penalty at any timestep, so the continuous model is the E+-faithful
behavior at steps that cannot resolve the event. The rejected
alternative: pin a documented maximum step in the model's contract. A cap
that errors cannot stand, because the discrete cycle is the default and
the suite's own ASHP fixtures run at 900 s and 3600 s; a cap below the
event duration (60 s) would erase the event's temporal resolution across
the grid for at most a 14 percent duty gain and has no EnergyPlus
lineage; a cap at the event duration IS the auto-select with a second
number to drift. The duty table after the repair: 0.996 at 10 s, 1.12 at
60 s (the discrete regime's own quantization: the 210 s event spans four
whole 60 s steps, 240 s over 210 s), 1.00 at 300 s, 900 s and 3600 s
(the continuous model's own duty, the documented fraction exactly; the
Defrosting-step fraction is 0 there because the tracker is dormant). The
documented tolerance: the realized duty's multiple of the documented
fraction sits within 1.0 plus or minus 0.25 at every grid step (the
defrost duty-bound test, failing at the 1.33x/2.66x/5.32x readings
and passing after the repair). The boundary is a behavior surface, tested
one step each side: at exactly 210 s the event is one whole step and the
duty holds; one step below it the event spans two whole steps and the
quantization approaches 2x (the discrete regime's own documented edge and
boundary risk); one step above it the continuous model owns the
multipliers and its metering is bit-identical to the continuous model
alone. Direction of the delta: the ASHP-bearing goldens re-captured
again (`fleet_mixed_offset`, `leap_year_february_900s`,
`weather_wrap_900s`, `full_year_900s_dst`); every movement is the
coarse-dt over-application's removal (the 3600 s fixture's alternating
zero-heat frost hours end). The 48 h OCHRE thermal trace's records do
not move: the trace runs 60 s steps, inside the discrete regime the
guard does not touch, and its defrost-window pins stand re-verified with
this cause.

## Discrete multi-stage DX staging in ideal mode and full-load top-stage reporting

Before this change the ideal-capacity path pinned discrete multi-stage
cooling and `TwoSpeedTime` heating at Stage 0. Cooling's
`resolve_coil_capacity_point` and `calculate_performance`
returned the Stage 0 selection and reserved curve-corrected bracket
reselection for `VariableSpeedIdeal`, while heating fell through to
`select_speed_with_zone_temp(1.0, ...)`, whose `TwoSpeedTime` branch only
upshifted on a declining zone temperature (setpoint, alternating, and
interpolated modes could select high). Because the emergency-resistance
demand compared the request against Stage 0 capacity, a load above Stage 0
in `TwoSpeedTime` both fired COP 1.0 backup and held the zone at setpoint
so the high stage stayed unreachable. Separately,
`HeatPumpHeaterCore::init_from_typed` overwrote an explicit
`speed_control_mode` with its count-derived default (and only re-resolved
no-curve PLF `Cd` for mini-splits), and the resolved rated parameters
reported the stage table's first entry instead of the full-load top stage.

The ideal path now routes every discrete multi-stage mode
(`TwoSpeedSetpoint`, `TwoSpeedTime`, `TwoSpeedAlternating`,
`MultiSpeedInterpolated`) through the existing stack-only ladder helpers
(`curve_corrected_selection` on cooling; `curve_corrected_ladder` and
`bracket_against_capacity_ladder` on heating) against the
current-condition curve-corrected capacity ladder `C_0 <= ... <= C_top`.
For a gross pre-DSE request `Q`:

- `0 < Q < C_0`: Stage 0 cycles with `PLR = Q / C_0`, its PLF curve,
  and `F_0 * PLR` fan power.
- `C_k <= Q < C_{k+1}` (including the exact Stage-0 ceiling `Q == C_0`
  where `PLR = 1.0` and `f = 0`): the bracket weight is
  `f = (Q - C_k) / (C_{k+1} - C_k)` and continuous full-on operation
  applies (`PLR = PLF = RTF = 1.0`, without cycling degradation). Power
  is continuous across `Q = C_0` for standard normalized PLF curves
  (`PLF(1.0) = 1.0`), and even for non-normalized synthetic curves with
  `PLF(1.0) != 1.0` there is no downward power step across `[C_0, C_max]`.
  Total capacity and compressor
  power blend extensively as `(1 - f) X_k + f X_{k+1}`; the effective EIR
  is the capacity-weighted ratio `P_compressor / Q`; cooling sensible
  ratio is capacity-weighted,
  `S_eff = ((1 - f) C_k S_k + f C_{k+1} S_{k+1}) / Q` (via
  `blend_discrete_stage_capacity_weighted`), while `VariableSpeedIdeal` fractional cooling keeps linear SHR blending and
  diagnostic coil quantities (supply temperature, ADP, bypass factor)
  blend linearly on both paths; fan power blends each stage's full-on
  draw.
- `Q >= C_top`: the top stage runs full-on with the same unity factors.

The shared helpers `blend_discrete_stage_rate`,
`blend_discrete_stage_capacity_weighted`, and
`blend_discrete_stage_fan_power_w` are pure stack arithmetic (no
allocation, no transcendentals) so the step stays allocation-free.
Ideal discrete callers pass the bracket's `speed_frac` directly to
`interpolated_biquadratic` so the high-stage curve is evaluated,
leaving `HvacEquipment::curve_interpolation_frac` and every non-ideal
`TwoSpeed*` curve-selection path unchanged.

Heating brackets against the post-defrost ladder
`C_k_post = post_defrost_capacity_w(step, C_k_pre)`, falling back to the
pre-defrost ladder whenever the post-defrost ceiling is zero while the
pre-defrost ceiling is positive (a discrete defrost event or melt term),
so the compressor remains on with metered defrost draw and heat while
emergency resistance covers the load. A continuous resistive defrost
element `E_elem` is netted before sizing the coil: strictly below
`C_0_post + E_elem` Stage 0 solves its part-load ratio with the element
included and writes the duty cycle back; at `Q_gross == C_0_post + E_elem`
(`PLR = 1.0`) and above it Stage 0 / the bracket runs full-on with
`PLF = 1.0` (no cycling degradation), the element runs full, and above the
boundary the coil targets `Q_gross - E_elem`, keeping power continuous
across the boundary for normalized PLF curves (`PLF(1.0) = 1.0`) and
eliminating any downward power step across `[C_0_post + E_elem, C_max_post + E_elem]`.
The compressor power basis for a mid-bracket heating step is the
pre-defrost extensive capacity blend scaled by the startup multiplier and
the capacity-weighted corrected EIR so downstream defrost power
multipliers and extra power compose exactly. Preview, staging,
emergency-resistance demand, and commit all read one shared
`hp_available_operating_point`. In ideal mode the emergency-resistance
demand compares the gross pre-duct-loss request with available heat at the
selected operating point: post-defrost, startup-degraded, externally capped
compressor delivery plus defrost zone heat, and for discrete multi-stage
ideal heating also delivering fan heat (single-speed and
`VariableSpeedIdeal` staging thresholds omit fan heat, while the residual
backup equation subtracts fan heat generally), using strict `>`. At full
startup without external curtailment, an above-top request therefore tests
against the top-stage ceiling; startup degradation or curtailment can
require backup below the nameplate ceiling. When the compressor is
unavailable, any positive gross request is eligible for backup subject to
the existing temperature, cycle, and lockout gates. The residual formula
remains
`clamp(gross - hp_capacity - fan_power - defrost_zone_heat_w, 0, backup_capacity)`.

Non-mini-split heater initialization now honors an explicit
`cfg.common.speed_control_mode`, preserving the count-derived default
mapping when it is absent, and re-resolves the no-curve PLF degradation
coefficient `Cd` after the final speed mode is chosen (while honoring an
explicit `plf_cd` override). `resolved_cooling_parameters`
and `resolved_parameters` read the stage ladder's last capacity and EIR
(and the omitted-scalar cooling EIR fallbacks on the heat-pump cooler
wrappers do the same), so multi-stage units publish their full-load top
stage as `rated_capacity_w` and `rated_eir`; single-speed units are
unchanged. When a heat-pump cooler omits its scalar cooling EIR and has
no explicit PLF curve, the top-stage fallback also supplies the
SEER-derived PLF cycling coefficient used by `part_load_factor_at` in
`MultiSpeedInterpolated` fine-cycling and below-Stage-0 ideal-discrete
cycling.

Reference: EnergyPlus `DXCoils.cc`
(`CalcMultiSpeedDXCoilCooling:13300-13364`,
`CalcMultiSpeedDXCoilHeating:14153-14175`) blends discrete multi-stage
total, sensible, and latent rates and full-on compressor powers
extensively by `SpeedRatio` with `PLF = 1.0` at the default
`PLRImpact = false` (`Energy+.idd.in:54700-54709, 57646-57650`). OCHRE
(`HVAC.py:859-928, 990-1054`) forbids discrete thermostat selectors in
ideal mode; the divergence is recorded as D-054 in
`docs/alignment/DIVERGENCES.md`.

Direction of the delta: no committed golden or OCHRE parity fixture
carries multi-stage DX, so all 12 golden manifests and 13 OCHRE parity
fixtures remain bitwise identical with zero recaptures. Global
`CHECKPOINT_VERSION` (`35`) and `AC_CHECKPOINT_VERSION` (`7`) are
unchanged, while `HEATER_CHECKPOINT_VERSION` bumps from `7` to `8` to
persist `plf_state` directly on `HeaterState` for exact restore-instant
PLF parity across ideal full-on and non-ideal full-duty operation. Outside the shared zero-capacity
correction, which releases the compressor at a zero external ceiling and
suppresses discrete defrost delivery without a positive pre-defrost power
basis, and the omitted-scalar top-stage PLF derivation described above,
`VariableSpeedIdeal`, single-speed, and every fine-cycling path retain
their previous arithmetic; existing snapshots remain bitwise unchanged.
The staging and blending rules are pinned by the staging,
cooling, and heating unit tests, the assembled staging, checkpoint, and
allocation integration tests, and the Python HVAC and checkpoint tests.

## The ideal-mode defrost ceiling and the 47 F capacity-retention pivot

An air-source heat pump's ideal-mode heating runs the solver's capacity
request through two coupled corrections that the earlier code applied out
of order or not at all.

The defrost correction. The step's frost state is evaluated once from the
outdoor psychrometrics and the rated capacity (`DefrostWeatherEval`) and
threaded into the discrete-cycle advance and the committing step; the
staging, delivery-interlock, and forced-mode previews recompute the same
pure evaluation through one shared post-defrost availability helper, so
the Step 1c preview, the Step 1e/2c interlocks, staging, and the commit
never disagree during a frost step. The frost capacity derate is applied
to the compressor's curve-corrected capacity before the ideal request is
clamped and before the emergency-resistance demand is evaluated, so a
frost-shortened compressor calls for backup whenever the post-defrost
available capacity falls below the pre-duct-loss request; the backup
residual subtracts the post-defrost compressor capacity, the blower heat,
and any resistive-defrost zone share. The ideal part-load ratio divides
the request, net of the continuous resistive-defrost element's
runtime-scaled zone heat, by the un-curtailed post-defrost capacity when
the compressor is on control; because the element's runtime fraction
tracks the compressor's, the split is solved from their combined delivery
so the coil and element together close the request rather than stack on
it. The emergency-resistance-only arm keeps the backup capacity as its
denominator. The variable-speed arm keeps its selected bracket while
solving its duty from the same balance and pricing compressor power from
the selected pre-defrost capacity. Neither
demand-response curtailment nor frost loss therefore creates a saturation
discontinuity. The reverse-cycle defrost electric draw follows EnergyPlus
(`DXCoils.cc:11354, 11501`) for both `Timed` and `OnDemand`:
`DefrostEIRFT * (rated_capacity_w / 1.01667) * time_fraction * rtf`, with
`rtf = (plr / plf).clamp(0.0, 1.0)`. The fixed-power contribution is
`config.defrost_power_w` for OnDemand and
`config.defrost_power_w * time_fraction` for Timed. `DefrostEIRFT = 0.1528`
when no curve is configured, and the standard
`Curve:Biquadratic` evaluation with `15.555 C` floors otherwise. The
`OnDemand` continuous input-power multiplier is `0.954 * (1 - time_fraction)`
(`DXCoils.cc:11338`); the unified `defrost_power_multiplier` de-averages the
discrete Accumulating phase across both ideal and non-ideal commit and
preview paths (see the "Unified defrost physics and the HPXML timed
reverse-cycle policy" entry above). A step whose emergency-resistance
residual is zero canonicalizes its operating mode to `HeatingHP` before
the idle resolution.

The retention pivot. HPXML pins an air-source heat pump's cold-weather
capacity either through `<HeatingCapacity17F>` (the AHRI 210/240 H3
low-ambient rating) or through the general
`<HeatingCapacityRetention>` fraction/temperature pair. Both narrow to one
anchor: the fraction of the 47 F rated capacity the unit holds at a
declared outdoor dry-bulb. HARES re-anchors the heating capacity
biquadratic to OpenStudio-HPXML's `calc_heat_cap_ft_spec` line
(`hvac.rb:2348-2370`), linear in outdoor temperature with the
outdoor-quadratic and indoor-outdoor cross terms zero:

`C_new(T_i, T_o) = C_old(T_i, R) + (C_old(T_i_rated, R) - F_ret) / (R - T_ret) * (T_o - R)`

with `R = 47 F` and `T_i_rated = 70 F`. The re-anchor keeps the curve's
value at the 47 F rated outdoor dry-bulb exactly (the uniform coefficient
scaling it replaced drifted the rated capacity and left cold-outdoor
quadratic bowing), and sets the cold-outdoor slope so the maximum stage
hits the declared fraction at the declared temperature. A multi-stage unit
re-anchors the ladder as a whole: the maximum stage takes the exact pivot
and every lower stage becomes the maximum stage's re-anchored curve scaled
by its own rated ratio, so the stage ladder stays strictly ascending
wherever it delivers positive capacity and the runtime's bracket selection
cannot invert. A declared pair outside `fraction in (0.0, 1.5]` or
`temperature in [-50, 7] C`, a partial wrapper, a non-finite value, a
conflict with `<HeatingCapacity17F>`, or any retention on a ground- or
water-source heat pump fails closed at both the HPXML parse and the typed
configuration initialization boundaries.

Direction of the delta: the ASHP-bearing goldens re-captured
(`full_year_900s_dst`, `weather_wrap_900s`, `leap_year_february_900s`,
and `fleet_mixed_offset`); the remaining eight manifests stay bitwise
identical. The 24 h OCHRE parity heating record moved 23.7491 to 24.4770
kWh and the 48 h thermal-trace heating record 22.7786 to 23.3257 kWh (the
OCHRE side is the vendor's own, unmoved). The `DefrostWeatherEval`,
post-defrost availability, and retention re-anchor are all pure and add
no serialized or mutable checkpoint state (`CHECKPOINT_VERSION` stays at
`34`).

Source: EnergyPlus `DXCoils.cc:11338, 11354, 11501` and the
`Coil:Heating:DX` defrost reference; OpenStudio-HPXML v1.8.1
`HPXMLtoOpenStudio/resources/hvac.rb:2348-2370`; OCHRE
`Equipment/HVAC.py:1141-1172` for the non-ideal cycling equations HARES
preserves.

## A gas boiler's flue loss leaves outdoors, the jacket share heats the zone

The boiler's combustion residual (fuel input minus useful output) is
split by the shared `combustion_loss_split` (the gas water heater's
flue-versus-delivered pattern, generalised to the two destinations the
residual has): the flue share (`flue_loss_fraction`, default 0.9) leaves
outdoors and the jacket share (the complement) heats the boiler's
surrounding space. Before, the entire residual was routed to the zone as
jacket loss, which manufactured free heat: a non-condensing boiler at
AFUE 0.80 has a residual near 20 percent of its fuel input, so about a
sixth of the burned gas came back as zone heat. ASHRAE puts a boiler's
jacket loss at a few percent of the fuel input; the 0.9/0.1 split of the
residual puts the jacket there.

OCHRE's gas boiler is a stub and EnergyPlus's `Boilers.cc` loses the
stack to its air node; the gas water heater's split
(`flue_loss_fraction`, default 0.10 of the combustion heat, outdoors) is
the pattern the helper extracts. Direction of the delta: the heating gas
in boiler-bearing fixtures rises (the flue share is no longer free zone
heat) and the zone's free heat falls; `fleet_mixed_offset` re-captured.
## Equipment configuration fields are stored in SI

Every equipment config field that carries a power, an energy or an
apparent power is stored in SI and named for its unit: `capacity_w`,
`inverter_capacity_w`, `max_charge_w`, `max_discharge_w`,
`inverter_capacity_va` (an apparent power, dimensionally W), `capacity_j`,
`max_charging_power_w`, `v2l_max_discharge_w`, `v2g_max_discharge_w`,
`power_limit_w`, `fuel_economy_j_per_m`, `charger_capacity_va`,
`rated_power_w`, `capacity_min_w`, `grid_import_limit_w`,
`export_limit_w`, `delta_w_per_s`, `crankcase_heater_w` and
`zone_capacitance_j_per_k`; the loads' raw keys carry the same rule
(`active_power_w`, `phase_<n>_power_w`, `power_profile_max_w`,
`power_constant_w`, `event_power_w_series`). Every value that enters a
config in another unit is converted once, with `uom`, at the boundary
where it is read: the HPXML resolvers (a document value in W enters with
no conversion; a value in kW or kWh converts once), the schedule
resolver, the defaults loaders (the external data files keep their own
unit columns), the catalogue fills (the compiled-in catalogues keep
datasheet values as data and convert in their fill methods), the
override merge and the Python constructors. An equipment that still
computes in kW converts the SI config value once at construction. OCHRE
stores these fields in kW and kWh; the boundary to it converts once.

The rule removes the per-equipment hand-written conversion factors and
the caller's need to know which fields are not SI: every config a caller
builds or reads is SI, and the read-back reports the resolved parameters
directly from the SI fields.
## PV roof attachment and coverage follow the envelope's own orientation

The roof a PV array shades is decided once at assembly, from the
orientation the envelope already registered for that roof's solar gains
(the environment's surface geometry: tilt, azimuth and the
omnidirectional flag), never from the PV code's own defaults. The
matching rule: a roof with an azimuth matches a PV within 15° of azimuth
and 10° of tilt, the closest by summed difference; an omnidirectional
roof (the envelope registers an exterior roof with no azimuth as
omnidirectional, azimuth-averaged Perez irradiance) has no azimuth to
compare, so it matches by tilt alone, every PV within 10° of its tilt
attaching whatever the PV's azimuth, and the arrays' coverages sum on
that roof. A flat plane (a roof or an array whose tilt is at or below
`1e-6` degrees) is azimuth-independent the same way: neither side has
an azimuth that means anything, so the azimuth difference cannot
disqualify the candidate or affect the sum.

The match is only the first pass; the attachment is decided over the
whole fleet of arrays, deterministically and independently of
declaration order. Arrays are placed largest DC capacity first
(equal capacities keep declaration order), and each array in turn
takes the roof with the largest remaining area among the roofs tied on
the smallest summed orientation difference (differences within
`1e-12` degrees count as tied, areas within `1e-9` m² of the largest
count as tied, and the smallest boundary index breaks an area tie).
An explicit attachment (an array pinned to a boundary id) reserves its
collector area from its roof's budget before any automatic placement,
so an auto-attached array never double-books the area an explicit
array already claimed. A PV without
a tilt or an azimuth is an assembly error naming
the PV and the HPXML element (`ArrayTilt`, `ArrayAzimuth`): OpenStudio-
HPXML requires both (`EPvalidator.sch`, through
`defaults.rb` `apply_pv_systems`). A PV that matches no roof attaches to
none, and the run's warning log names it and the nearest roof's azimuth
(when it has one) and tilt differences, the unattached warnings
emitting in declaration order.

An array can also opt out of the roofs entirely. The HPXML
`PVSystem/Location` element resolves to a typed mount location, `roof`
(the default when the element is absent), `ground` or `other`; an
empty or unresolvable value such as `wall` fails
HPXML parsing closed, the error naming the element and the accepted
values. The typed config carries the same field (`mount_location`,
defaulting to `roof`), and an override can move an array between roof
and non-roof in both directions. Only a `roof` mount takes part in the
attachment above and registers coverage; a `ground` or `other` mount
assembles detached from every roof with zero warnings, even when its
collector area exceeds every roof's. The pairing fails closed: a
`ground` or `other` mount carrying an explicit roof attachment is a
configuration error naming the mount location, the boundary id and
both remedies, enforced in the typed config, in every override
channel and in the hybrid PV-battery form, before any roof area is
reserved.

The coverage an attached array registers on the roof is its collector
area over the roof's area, and the collector area per watt of DC
nameplate is a named constant, `COLLECTOR_AREA_PER_W` = 2/420 m²/W: a
420 W panel presents 2 m² of collector: a 21 %-efficient module at
standard test conditions (1000 W/m²; 420 W over 0.21 × 1000 W/m² is
2.0 m²). The efficiency is PVWatts v8's Premium
module assumption, not an assumption of 20 % and not PVWatts's
default: the PVWatts v8 area-free capacity form divides the DC
nameplate by the module's STC efficiency (SSC `cmod_pvwattsv8.cpp`,
`module_m2 = dc_nameplate / stc_eff / 1000`), and its `module_type`
defaults to 0, Standard, at 19 %, under which a 420 W module presents
2.21 m²; the three assumptions in the source are Standard 0.19,
Premium 0.21 and thin film 0.18, and no 20 % is among them. The
constant is HARES's own pairing of a 420 W module with the 2 m² its
premium efficiency needs. A roof whose summed coverage exceeds 1 is
an assembly error naming the roof, its area and the PVs on it;
nothing clamps it silently. The boundary is on bits: the check
compares the sum against 1 with no tolerance, so a summed coverage of
exactly 1 assembles and a sum a single ulp above 1 fails, the
fail-fast error naming the roof, its area, the PVs on it and their
summed coverage.

OCHRE does not couple its PV to the roof's solar gains at all: the
envelope model carries no PV shading, and a PV without a tilt or an
azimuth takes the roof closest to south with preference to west
(`PV.py` `__init__`, `(roof_data["Az"] - 185).abs().idxmax()`), or the
site latitude and south when the model has no roof. HARES shades the
matched roof by `(1 - coverage)` because its envelope solves the roof's
heat balance explicitly; the attachment rule above keeps the array and
the shaded surface on the same orientation. Direction of the delta: a
covered roof's solar gains fall on the sunlit steps, so moving an array
from a small garage roof (41.5 % coverage) to a main roof it shades
more lightly (10.8 %) trades main-roof solar for garage-roof solar.
The array's electrical generation is bitwise unchanged; moving roof shading
shifts the affected building's thermal trajectory and its derived HVAC,
comfort, peak, energy, and energy-closure metrics. The measurement log
(`docs/python.md`, "Numeric changes") records representative measured
movements for the two re-captured manifests; the other ten manifests
(default and DST) and all 13 OCHRE parity fixtures stay bitwise identical
(0-ULP).

## The part-load inverter omits night tare so PV generation stays non-negative

The part-load inverter models (the nominal-voltage Sandia model, the
tabulated efficiency curve, and the PVWatts curve lowered into Sandia) have a
self-consumption onset `P_s0` below
which a physical inverter draws a small night-time tare. HARES does not
model that draw: it clamps the AC output to `0.0 W`
(`ElectricPower::Generation(0.0)`) whenever `P_dc <= P_s0`, matching NREL
PVWatts (`cmod_pvwattsv7.cpp`, which zeroes AC at and below the tare). The clamp exists because the PV electrical summary and the
run metrics both assume a PV end-use column that is never positive. The
step pipeline checks the observation once, where it is built: a negative
PV observation (PV equipment drawing power) is an
`electrical_summary_pv_observation` invariant violation
(`crates/hares-core/src/dwelling/step_pipeline.rs`, the check on `-pv_w`),
and the metrics calculator reads the PV column as generation only when it
is negative (`crates/hares-output/src/metrics.rs`, the `pv_gen_w` read
filtering `*pv < 0.0`). A night-tare draw would be a positive PV column:
it would trip the invariant and, if it reached the metrics, be silently
dropped from gross generation while inflating the load behind the meter.
Clamping at the source keeps the non-negative-generation contract true for
every consumer. The clamp suppresses external and baseline-power-factor
reactive delivery too, while the DC-side observation the array already
produced is retained. An autonomous Volt-VAR response with
`q_at_night = true` is the deliberate exception: it operates the dark
inverter as a STATCOM without creating an active-power tare draw.

## The PV interconnection check applies the NEC 2023 continuous-output factor and a unity-PF three-phase current

The NEC 2023 Art. 705.12(B)(2) busbar summation is
`1.25 * I_inv + I_main <= 1.20 * I_bus`, so the continuous PV backfeed
current a service permits is `(1.20 * I_bus - I_main) / 1.25`, and the
inverse busbar requirement is `(1.25 * I_inv + I_main) / 1.20`, reducing
to `6.25 * I_inv` when the main breaker matches the busbar. The earlier
implementation omitted the 125% continuous-output multiplier and used
`I_inv <= 1.20 * I_bus - I_main`, overstating the legal continuous AC
output by 25%: a 100 A busbar with a 100 A main breaker permits 16 A, not
20 A, and a 200 A busbar with a 200 A main breaker permits 32 A, not
40 A. The correction changes the electrical constraint; the roof and
inverter DC-limit formulas are unchanged. Whole-panel rounding preserves
every hard capacity ceiling without rounding down a non-binding target.

The service-aware path evaluates the same arithmetic under each
`BusbarRule`. `Nec120PercentOppositeEnds` uses the corrected formula,
`ServiceRated` caps the inverter at `min(I_bus, I_main)` from the ratings
the service actually declares, and `IecLoadSideSummation` caps it at
`I_bus - I_main` and fails closed when either rating is absent. The
forward current is converted to AC power with the service's unity-power-
factor voltage: line-to-line for split phase (240 V), line-to-neutral for
single phase (230 V), and `sqrt(3) * V_LL` for a balanced three-phase wye
(692.82 V at 400 V). A three-phase service is always evaluated as
balanced at unity power factor; HARES never infers a non-unity power
factor for the interconnection check. The reverse helper
(`required_service_ampacity`) uses the same voltage, so 10 kW on a 400 V
three-phase wye service is 14.43375673 A per phase.

An explicit service table defaults its busbar rule to `ServiceRated`, not
to the NEC 120% rule: explicit voltages never imply a jurisdiction or a
120% busbar allowance. Declaring an explicit service ampacity alongside
the legacy `main_panel_ampacity`/`main_breaker_ampacity` pair fails
closed rather than choosing one, and a legacy breaker override without its
panel rating fails closed because the busbar requirement cannot be
formed.

## Unavailable periods apply to the end uses their table rows name

OpenStudio-HPXML's unavailable periods
(`/HPXML/SoftwareInfo/extension/UnavailablePeriods/UnavailablePeriod`,
v1.12.0) are applied with the reference's semantics: the four period
types (`Vacancy`, `Power Outage`, `No Space Heating`, `No Space
Cooling`) become per-step flags on the run's calendar schedule rows, by
the half-open rule (begin month/day at the begin hour to end month/day
at the end hour, both dates inclusive as days, an end before the begin
wrapping through the year end), and every schedule column whose row in
`resources/data/unavailable_periods.csv` the period applies to zeroes
on the flagged steps, for a schedule file and a generated schedule
alike (`resources/schedules.rb` `set_unavailable_periods`, the two-step
column lookup that remaps the hot-water columns to their energy-use
rows). A schedule file's own four flag columns must match the periods
on the file's own resolution: HARES reads the columns and ignores
nothing.

The design level of a column is computed from its mean over the steps
no applying period flags (the pre-period column), because
OpenStudio-HPXML computes every design level and peak from the
schedules before the periods are applied (`schedules.rb` `:1242,
:1296`); the two agree when the file's unflagged values are the
unmodified schedule, as in an OpenStudio-HPXML export.

The setpoint-driven end uses gate at the equipment through the step's
flags, beside `bus_energized`: space heating and cooling duty forced to
0 with the thermostat setpoints unchanged (including the Portable Heater,
which answers the `space_heating` row) (`resources/hvac.rb:42-71`,
`schedules.rb:1438-1441, 1455`); the water heater's control setpoint
held at 2 C for the step, freeze protection and not off, so standby
losses continue (`schedules.rb:673-676, 1452-1454`,
`resources/waterheater.rb:18, 183-188, 2053`); a battery or an EV idle
through the step; mechanical ventilation off under its row; the
dehumidifier off under its row (`dehumidifier`, a `Power Outage` only:
the zeroed availability schedule stops the unit, the humidistat
setpoints untouched and its control resumed after the step). The loads
that follow a schedule column or a profile are gated by the table row
their class declares, so a profile the columns cannot reach stops with
them. PV and generators are in no row and keep running: an HPXML
`Power Outage` period is the reference's end-use convention (the
occupants stay too), and it does not de-energize the bus; the physical
outage model (`Dwelling::set_grid_voltage`,
`docs/outage-behavior.md`) is unchanged.

The natural-ventilation availability rides every period whatever its
type (`resources/airflow.rb:337, 570-597`): `always unavailable`
closes the step's natural ventilation, `always available` and `regular
schedule` leave it. Direction of the delta: less heating, cooling and
occupant energy on the flagged days, never a renormalized remainder.

## The run state is held in SI units

The run state (billing accumulators, metrics totals and peaks, equipment
state and checkpoints, the electrical ports and summary, the per-step
results and the telemetry under every reporting key) is held and
computed in SI: watts, joules, VAR and joules per metre. Every quantity
leaves the engine's objects in SI, and each reporting surface converts
once at its own boundary: the output columns convert once in the row
plan (`Unit::from_si`, the kW/kWh/therms-per-hour cells the reports
name), the billing summaries convert once at their close, the metrics
records convert once at `finish`, and the HELICS/gym surfaces publish SI
with their own units. OCHRE holds the same quantities in kW and kWh; the
boundary converts once.

Two units `uom` 0.38 lacks are defined in `hares-types::si_units` with
`uom`'s exported `unit!` macro, at the factors HARES's conversion
constants already carried (so the move is bitwise neutral):

- the `therm` (energy) = 100 000 × `uom`'s `btu_it` = 105 505 600 J.
  `uom`'s `btu_it` is the rounded 1055.056 J, so this therm is 14.738 J
  (1.3969e-7 relative) larger than OpenStudio-HPXML v1.12.0's
  (1055.05585262 J per Btu); the gas therms/hour columns carry that
  relative move. Adopting the exact OpenStudio-HPXML constant is a
  numeric change of its own commit.
- the `btu_it_per_hour` (power) = 0.293 071 07 W (NIST), the value
  `BTU_PER_HOUR_TO_WATT` held before the move.

The scheduled load's gas schedule enters in W (`gas_constant_w`,
`gas_profile_max_w`); the parent's therms-per-hour raw keys are removed
and name their replacement.

## The control layer is held in SI units

The control layer - actor parameters, actor state and telemetry, and the
control signals and power setpoints - is held and computed in SI, under
the same rule as the run state: every quantity is stored under a name
that ends in its SI unit (`capacity_j`, `max_charge_w`,
`fuel_economy_j_per_m`, `average_speed_m_per_s`,
`daily_drive_distance_mean_m`, `range_anxiety_distance_m`,
`away_charge_power_w`, `surplus_deadband_w`; the signal fields
`active_power_w`, `reactive_power_var`, `max_power_w`,
`ramp_rate_w_per_s`, `var`, `energy_j`, `power_w`), and every value that
enters in another unit is converted once, with `uom`, at the boundary
where it is read: the actor registry's parameter checks and fills, the
Python builders (the catalogue's datasheet figures convert once), the
OCHRE `P Setpoint` mapping, and the HELICS/gym/protocol-bridge signal
bodies. The demand-response action string carries an explicit unit
(`PowerLimit:<max>W`); a bare number is rejected. The published actor
variables keep their kW reporting spellings (`pv_kw`, `load_kw`,
`charge_kw`, `bms_pv_actual_kw`): a declared variable name is a
reporting name, the value under it is SI, and the row plan converts
once. The EV driver's behavioural defaults are named SI constants
(`ev_driver::defaults`) written from the documented values (30 mi,
30 mph, 20 mi, 6.6 kW); no value moved.

## Runtime multipliers scale loads, DHW draws, occupancy, and operable windows once

The runtime multiplier controls are persistent zero-order-hold state: every
piece starts at its neutral value (`1.0` for the usage and occupancy
multipliers, `None` for the operable-window override), latches until replaced,
survives no-action steps, stochastic resets, checkpoints, and `SteppableFleet`
snapshots, returns to neutral on a full rebuild (`reset_with_seed` or fresh
construction), and is released by writing its neutral value. `ControlSignal::UsageMultiplier` validates a finite
factor `>= 0.0` (canonicalizing `-0.0` to `+0.0`; factors above `1.0` are
supported) and carries the `Schedule` priority tier.

**Loads.** `ScheduledLoad`, `EventBasedLoad`, and `WetAppliance` keep a
separate runtime usage multiplier; on `ScheduledLoad`, this stays separate
from the configured schedule `usage_multiplier`, so `resolved_parameters()`
reports the configured baseline unchanged. The multiplier is applied once to
the base power on the electric
and fuel schedule and event-cycle paths, orthogonally to `LoadFraction` and
leaving absolute `PowerSetpoint` values unscaled: `let scaled = if m == 1.0 {
base } else { base * m };`. The explicit `1.0` branch is bitwise pass-through,
an event or stochastic schedule still advances its RNG, replay cursors, and
phase timing at `m == 0.0`, and a non-finite product fails closed before any
port write. `expected_mean_power_w()` carries the same multiplier, and
restoring an equipment checkpoint clears the transient
`power_setpoint_override`.

**Water heaters.** All five water heater models (`HeatPumpWH`, `ResistanceWH`,
`GasWH`, `TanklessWH`, `IndirectTank`) route their fixture and untempered
appliance draw streams through one `water_heater::scale_dhw_draws` helper
immediately after reading the fixture, appliance, and mains sources and before
the total-flow sum, tempering valve, tank or tankless solve, draw-volume
tracker, fluid port contribution, and telemetry. At `m == 1.0` both streams
pass through on bits; otherwise both streams scale once. Before control or
tank state mutates, each storage model validates its scaled streams and the
pre-step mass-to-volume and draw-volume calculations through
`water_heater::validate_storage_draw_volumes_l`, which also checks the mass-time
load against the observer density floor so the post-step observer volume and
its hourly accumulation stay finite. After the tank solve,
`water_heater::storage_observer_draw_volume_l` records the volume at the
established post-step top-node density, preserving default behavior there as
well. Tankless hot-side demand and fuel input are
likewise validated before its tracker or ports. Because a water heater's own
usage multiplier scales only its fixture and appliance draw streams while
`LoadFraction` remains strictly on heating duty, and a wet appliance's usage
multiplier scales only the appliance's electric or fuel cycle, the water-heater
draw is scaled once by the water heater's multiplier and never squared.
Restoring a water heater checkpoint clears its transient `ctrl_load_fraction`
and `TanklessWH.power_limit_w`.

**Occupancy.** `Dwelling` validates the occupancy multiplier as finite and
`>= 0.0` (canonicalizing `-0.0` to `+0.0`). One shared calculation computes
`base = fraction * occupancy_scale` and, when the multiplier is not exactly
`1.0`, `base * occupancy_multiplier`; that single count drives
`apply_occupancy_gains()`, `Telemetry.occupants_present`, and the
`OccupantsPresent` observation, and the count and all three gain channels are
checked for finiteness before any port write. The value rides
`DwellingCheckpoint`; `load_checkpoint` replaces it after pre-mutation
validation, while `restore_building_state` keeps the new segment's default.

**Operable windows.** `Dwelling` validates the open-fraction override as
finite in `[0.0, 1.0]` (canonicalizing `-0.0` to `+0.0`) or `None`. The
precedence is exact across the four policies:

- `no_vent` always yields `0.0`; the override is stored but cannot enable the
  airflow network.
- `automatic_comfort` with `Some(f)` replaces
  `config.open_fraction * schedule_factor` with `f` directly and skips schedule
  evaluation while still enforcing the policy's temperature gate
  (`T_in > t_base_c` and `T_out < T_in`) and post-AFN adjustment.
- `scheduled` with `Some(f)` replaces
  `config.open_fraction * schedule_factor` with `f` directly and skips schedule
  evaluation.
- `forced_open` with `Some(f)` replaces `config.open_fraction` with `f`.

Across every active policy, `UnavailablePeriod(Some(false))` still forces
`0.0`, the outdoor temperature and humidity cutoffs, the predictive and actual
port HVAC interlock (`close_on_hvac`), and `max_ach` remain authoritative;
`None` executes the legacy arithmetic bit-for-bit, `Some(0.0)` short-circuits
the airflow solve, and zero-aperture or unconfigured homes remain zero-flow
no-ops. `AirflowIdentity` keys the override bitwise and keys
`nv_schedule_fraction` as `None` while overridden, so schedule transitions hit
the airflow cache while any override change misses. The override rides
`ThermalSnapshot` across both checkpoints and building-state restores.

## Natural ventilation is the EnergyPlus AirflowNetwork single-zone model

The natural-ventilation model in
`crates/hares-physics/src/natural_ventilation.rs` is a direct port of the
EnergyPlus `AirflowNetwork` low-rise formulation: a set of vertical
apertures connected to one indoor zone node, each driven by the local
wind pressure and by vertical buoyancy, solved for the zone reference
pressure that balances their mass flows.

The primary sources, per equation:

- **Local terrain wind profile.** The meteorological 10 m wind is
  corrected to each aperture's mid-height with the ASHRAE power law
  (EnergyPlus `DataEnvironment::WindSpeedAt`; ASHRAE Handbook of
  Fundamentals, Chapter 24, Eq. 4 and Table 1). The existing
  `TerrainClass` pairs supply the exponents (`Rural` 0.14/270,
  `Suburban` 0.22/370, `Urban` 0.33/460); the per-aperture factor
  `v_terrain_factor = V_ref(z_mid) / V_met` and the 10 m factor are
  precomputed once at construction, so the hot loop evaluates no `pow`.
- **Surface-averaged wind pressure coefficient.** The Swami & Chandra
  (1988) low-rise correlation, "Correlations for Pressure Distribution
  on Buildings and Calculation of Natural-Ventilation Airflow", ASHRAE
  Transactions 94(1): 243-266 (EnergyPlus `Solver.cpp` `CalcWindPressureCoeffs`).
  The correlation is sampled at `0, 30, ..., 360` degrees into
  `WindPressureTable { cp: [f64; 13] }` at construction, with
  `cp[12] == cp[0]` so runtime interpolation wraps without a
  discontinuity; the hot loop interpolates linearly and evaluates no
  `sin`, `cos` or `log`.
- **Vertical aperture integration.** Each aperture integrates its
  vertical buoyancy and wind pressure exactly as EnergyPlus
  `SimpleOpening` (Walton 1989, NISTIR 89-4072; Brown & Solvason 1962,
  "Natural convection through rectangular openings in partitions",
  International Journal of Heat and Mass Transfer 5: 859-868). The
  neutral height `Y = Delta P_0 / B` splits the one-way and two-way
  regimes, and `|y|^{3/2}` is evaluated as `|y| * sqrt(|y|)` with no
  `pow`. A single buoyant aperture recovers the Brown & Solvason
  exchange `(Cd / 3) A sqrt(g H |Delta rho| / rho)` in the Boussinesq
  limit.
- **1D mass balance.** The zone reference pressure is the unique root of
  `Phi(p) = sum_k m_dot_net,k(p) = 0`, found by safeguarded
  Newton-Raphson with a bisection fallback in one allocation-free scan.
  Whenever the AFN solve runs, non-convergence fails closed with a typed
  `HaresError`; the solver never returns a midpoint or zero on failure.
- **Single-sided floor.** When every active aperture lies on one facade,
  or on opposite facades under parallel wind, uniform wall-averaged
  pressure coefficients leave no cross-facade pressure. The solved
  exchange is floored by the Warren & Parkins (1985) 10 m reference-wind
  estimator, "Single-sided ventilation through open windows",
  ASHRAE/DOE/BTECC Conference on Thermal Performance of the Exterior
  Envelopes of Buildings III, pp. 209-228 (Eq. 14):
  `Q_w,SS = 0.025 * sum(A_eff) * V_ref(10 m)`, combined with the AFN
  exchange by `max(Q_AFN, Q_w,SS)` per CIBSE AM10 and EN 16798-7:2017,
  not in quadrature.
- **Comfort gate and cap.** The OCHRE comfort gate and the 20 ACH cap
  apply outside the pressure solve
  (`apply_comfort_gating_and_cap`), recording
  `ClampSite::NaturalVentilationAdj` and
  `ClampSite::NaturalVentilationAchCap` under the `observe` feature.

### Deliberate divergences

- **Continuous isothermal open-orifice limit.** When the density
  difference is below the numerical threshold, EnergyPlus falls back to a
  `generic_crack` closed-window relation whose crack coefficient HPXML
  does not supply. HARES instead evaluates the exact `B -> 0`
  open-orifice limit,
  `m_dot_k = sgn(Delta P_mid,k) Cd_k A_eff,k sqrt(2 rho_up |Delta P_mid,k|)`,
  which is continuous with the buoyancy branches and needs no invented
  crack coefficient.
- **Standard gravity `g = 9.80665`.** EnergyPlus's `SimpleOpening`
  integration uses the literal 9.8; HARES holds the standard value.
- **Centered sill.** OpenStudio-HPXML places a window's origin at the
  foundation top (`geometry.rb`, `z_origin = foundation_top`); HARES
  centres each aperture in its storey band,
  `z_bot,k = z_fnd + k (H_c + H_rim) + (H_c - H_w) / 2`, introducing no
  arbitrary sill constant. `H_rim = 0.5 ft = 0.1524 m` is the OS-HPXML
  rim-joist-plus-subfloor height per storey above the first.
- **Warren floor on parallel-wind terraces.** Warren & Parkins validated
  the estimator for single-sided openings; HARES extends it to
  opposite-facade terraces under exact parallel wind, where the AFN
  cross-pressure also vanishes. This is a conservative extension beyond
  the validated single-sided case.
- **Terrain-only wind pressure, no Deru & Burns `SC`.** The window wind
  pressure uses the terrain-corrected wind alone. The Deru & Burns
  shielding multiplier `SC` remains on the AIM-2/ELA infiltration path
  and is deliberately not applied on top of the AirflowNetwork pressure,
  matching EnergyPlus, which corrects the wind globally upstream.

### Grounded HPXML geometry

The `solver_builder` builds one `OpeningSpec` per operable window per
storey band: the openable area is
`window.area * window.fraction_operable * 0.5` (the ANSI/RESNET/ICC 301
sash share) and the runtime open fraction is 0.20, yielding
OpenStudio-HPXML's `area * fraction_operable * 0.5 * 0.2` (0.067 of the
window area under the default 0.67 operable fraction). A window's
openable area is distributed across `ceil(floors_above_grade)` bands
with weights `min(1, f - k) / f`. The pressure-coefficient side ratio is
the gross exterior conditioned wall area over the wider orthogonal side's
area,
recovering `area_m2 + subsurface_area_m2` so attached windows and doors
do not distort the ratio. The aperture height is the parsed overhang
height (`DistanceToBottomOfWindow - DistanceToTopOfWindow`), an explicit
configured window height (`"configured"` in synthetic fixtures), or the
4.0 ft OS-HPXML default. Standard resolved defaults raise no warning, so
`hares-fleet` never marks an ordinary home `HomeStatus::Degraded`.

The behavioral pins live in
`crates/hares-physics/src/natural_ventilation.rs` (the Swami & Chandra
table against EnergyPlus, the Brown & Solvason identity, the flow
regimes, the mass-balance residual, and the single-sided floor) and in
`crates/hares-core/tests/natural_ventilation_stack.rs` (the gross-area
side ratios, the OpenStudio-HPXML open area, the storey band
distribution, and the overhang height on real HPXML fixtures).

## Operable windows are a scheduled, interlocked control layer on the airflow network

The AFN model above solves the physics for a given effective open
fraction. The control layer that decides that fraction each step is
canonical configuration (`NATURAL_VENTILATION_OVERRIDE_KEY`, the exact
peer of the `envelope` override) with four modes, validated fail-closed
at construction (`crates/hares-input/src/natural_ventilation.rs`):

- **`automatic_comfort`** (the default when operable windows exist):
  opens only while the zone is warmer than both the outdoors and
  `t_base_c`, applies OCHRE's adjustment factor
  `adj = clamp((T_zone - t_base_c) / (T_zone - T_out), 0, 1)`, and caps
  the exchange at `max_ach` (default 20). The outdoor humidity gate
  defaults to `0.0115` kg/kg (OCHRE's "From BA HSP" value) and can be
  overridden to another positive value or cleared to JSON `null`.
- **`scheduled`**: the opening fraction rides a stateless schedule;
  the comfort gate, the adjustment factor, and every outdoor cutoff
  default off, so night-flush and reverse-stack schedules run
  (`adj = 1.0`). Supplying `t_base_c` fails closed.
- **`forced_open`** (the EnergyPlus `VentControlType::Const` analogue):
  opens to the configured `open_fraction` (default 0.20) with no
  schedule and no comfort gate. It still honors `UnavailablePeriod`,
  `close_on_hvac`, and the `max_ach` cap.
- **`no_vent`**: disables natural ventilation outright (`F_open = 0`,
  zero AFN iterations) but keeps a distinct
  `resolved_model()["natural_ventilation"]` entry, distinguishable
  from the `None` a dwelling without operable windows reports.

**Stateless schedule rules.** A natural-ventilation schedule must be
a daily profile, column reference, solar-aware source, or time-window
schedule with no noise state; `ScheduleSource::value_at_stateless`
evaluates those arms and returns a typed error for every stochastic
variant, so the ventilation policy is a pure function of validated
configuration, weather, and the step's schedule row. A constant opening
uses `forced_open` with its `open_fraction`, not a constant schedule.
Every schedule value must lie finitely in `[0, 1]`; corrupt data errors
rather than clamping.

**Three-state `UnavailablePeriod` precedence.** The availability
manager's `natural_ventilation` flag (the upstream resolved state
documented above) composes with the mode's own schedule as
OpenStudio-HPXML's availability manager does (`airflow.rb:337,
570-597`): `always unavailable` closes the step's ventilation,
`always available` forces the scheduled fraction to 1.0 (overriding a
closed regular-schedule hour, but never bypassing `no_vent`, the HVAC
interlock, the outdoor cutoffs, the comfort gate, or the `max_ach`
cap), and `regular schedule` reads the mode's schedule. Highest
priority of all, `no_vent` or an active HVAC interlock closes the
windows outright.

**The comfort gate's base temperature.** OCHRE derives its
natural-ventilation base from the thermostat when both scheduled
setpoints exist (`(T_heat + T_cool) / 2`) and falls back to the fixed
73 °F otherwise (`Envelope.py:612, 1228-1230`). HARES keeps the
fixed base: `t_base_c` defaults to 22.778 °C (73 °F, OCHRE's own
fallback constant) and is an explicit validated configuration field,
never read from the setpoints. This is ledger entry **D-047** in
`docs/alignment/DIVERGENCES.md`.

**Phase-consistent HVAC interlock.** `close_on_hvac` (default true)
closes the operable windows when an indoor space-conditioning unit is
calling or will deliver. The step pipeline resolves the interlock
phase-consistently: Step 1c previews each indoor unit's call through
the pure `Equipment::preview_hvac_call` (zero FSM, timer, or latch
mutation on top of the non-committing `prepare_control`), the
interlocked window state feeds the ideal-capacity solve and the
integration, Step 2a runs the single committing `update_control`
pass, and Step 2c reconciles an actor control change with a
lockout-preserving `refresh_ideal_capacity_staging`, re-solving once
when the open-window solve produced flow and an ideal unit will
deliver. The integrate pass also closes the windows when a space
conditioning fan actually delivered. Every interlocked row of the
equipment and actor truth table sizes its ideal capacity and
integrates against the same window state.

On the production StarMesh path, the open-window preview before the call
decision is lightweight: it computes the step's duct airflow context
without an airflow-network solve. When a calling step's final committing
prepare ends with the windows closed, the lightweight preview skips the
open-window airflow-network solve and the closed commit returns before
`model.solve_step`. Input validation still runs in the same typed-error
order through the preview and the committing prepare. ScriptF and other
non-StarMesh configurations keep the legacy open-preview prepare followed
by the closed committing prepare. The fail-closed non-convergence rule
above still holds whenever the AFN solve runs.

**ASHRAE 152 separation.** The interlock's predictive window closure
never feeds the ASHRAE 152 duct-leakage model: `hvac_fan_active`
inside `prepare_inputs` remains strictly the actual-port
`HvacHeating` / `HvacCooling` (over 1 W), preserving the single-owner
duct-leakage contract for `CFM25`-ducted homes. With
`close_on_hvac = false`, simultaneous HVAC delivery and open-window
ventilation is intentional: the airflow network stays natural-only
plus the separate ASHRAE 152 leakage, never a coupled
duct-pressure network.

**Post-integration committed-`T_z^{n+1}` diagnostic closure.** After
the state swap, the solver re-evaluates the reported
`infiltration_w`, `ventilation_w`, `natural_ventilation_w`,
`combined_airflow_sensible_w`, and per-zone infiltration gains
against the committed post-step zone temperature (each component's
conductance times the same driving gap), and the zone air heat
balance residual reads the discrete operator that actually stepped.
This is reporting only: no AFN, AIM-2, duct-leakage, or humidity pass
re-runs, no state trajectory moves, and the interlocked and open
steps both close (the interlocked step's natural-ventilation gain is
exactly zero). The derivation and its bounds live in
`docs/thermal-envelope-solver.md`.

The behavioral pins live in
`crates/hares-core/tests/natural_ventilation_stack.rs` (the mode
policy, the interlock truth table, the environment-evaluation and
allocation bounds, the checkpoint continuity, and the
committed-temperature closure through the assembled dwelling) and in
`crates/hares-input/src/natural_ventilation.rs` (the validated
configuration, the mode-dependent defaults, and the schedule rules).

## The runtime transcendental math is pinned to the libm crate

Every direct runtime `f64` and `f32` transcendental in the deterministic
physics call paths (such as `sin`, `cos`, `tan`, `asin`, `acos`, `atan`,
`atan2`, `exp`, `ln`, `log2`, `log10`, `powf`, `cbrt`, `hypot`, and the
hyperbolic functions) is computed by the `libm` crate's pure-Rust
implementation, never the platform's libm. The same input to these
operations produces the same bits on any platform. The stochastic
sampling residual is scoped explicitly below.

The mechanism: glibc (Linux) and Apple's libm (macOS) both compute
these functions to high accuracy, but not to the same bits; on some
inputs the results differ by one ULP. The engine's step amplifies that:
a one-ULP difference in a solar-geometry cosine becomes a last-bit
difference in the step's fluxes, and the step repeats tens of thousands
of times in a run, so the drift surfaces in sparse rows as multi-ULP
differences in the products. Two proofs fixed the mechanism. The
six-leg bisect: the macOS leg of the golden-agreement workflow fails
at every tree it can test, back to the first commit that carries golden
manifests, so the divergence predates every state the goldens could
have pinned on a code change. The reactive path's causal proof: pinning
the single transcendental on `resstock_2025_fleet`'s only transcendental
surface (the ZIP load's `tan_phi`, `c432d527`) made that fixture
identical on the macOS leg while every Linux golden stayed bitwise.

The scope: 162 runtime call sites across 44 files (the call-site census
at `d1e56d9f`) plus the four ASHRAE 152 `f64::exp` sites in
`calculate_dse` the census missed. Every substitution is
argument-for-argument into the same function family: no algebraic
rewrite, no fma introduction, no precomputation. The scalar migration
removed the direct platform-math call sites in `crates/*/src` outside
test modules; stochastic sampling remained a separate residual.

A follow-up guard closed the two surfaces the first sweep left open:
integer powers and complex transcendentals. `f64::powi` and `f32::powi`
are not bit-stable either (LLVM's `llvm.powi` multiplication order is
unspecified across targets and optimization levels), so every constant
power is now a single-evaluated multiply (`x * x`, `x * x * x`,
`let x2 = x * x; x2 * x2`), `state_space.rs`'s `2^n` scaling uses
`libm::ldexp`, and `zone_geometry.rs`'s decimal scaling uses
`libm::pow`. `num_complex::Complex`'s transcendental and polar methods
reach the platform libm through `num-traits/std` feature unification,
so its complex `cosh`/`sinh`/`norm` sites are now composed from
`libm::{cosh, sinh, cos, sin, hypot}` and the eigenvalue diagnostics use
`libm::hypot` directly.

The operations that cannot differ across platforms stay
unpinned: `sqrt` (IEEE 754 correctly rounded), `mul_add` (fma is
exactly defined), `abs`, `floor`, `ceil`, `to_radians` and `to_degrees`
(pure `core` `const fn` single multiplications on the pinned Rust
1.99.0), and `DMatrix::<f64>::complex_eigenvalues()` (pinned nalgebra
0.35.0 composes it from basic arithmetic and `sqrt` alone).

The guard is static, not a scan script. Root `clippy.toml` lists 135
entries in `disallowed-methods`: the 50 scalar transcendentals,
`f64::powi` and `f32::powi`, 30 `num_complex::Complex` inherent methods,
27 `num_complex::ComplexFloat` trait methods, and 26 `num_traits::Float`
trait methods, plus the 22 transcendental `rand_distr` types in
`disallowed-types`. `num_traits::Pow::pow` is intentionally left
unbanned because its single trait def-path covers deterministic
integer-exponent implementations alongside float and complex exponents;
float and complex exponentiation still routes through `libm`. The strict
`cargo clippy --workspace --lib --bins --locked -- -D warnings` lanes
(default, `--all-features`, and `--release`) run in CI and `make lint`,
so a new production call fails the build. The `--all-targets` lanes keep
`-D warnings` and allow only those two lints, so the analytical test and
bench oracles are untouched. The allowed primitives above are
deliberately absent from the list.

Stochastic sampling is the remaining open residual:
`rand_distr`'s `StandardNormal`, `LogNormal`, `Exp`, and `Poisson`
samplers reach the platform libm through `num-traits/std`, so the seeded
`DistributionKind` and schedule-diversity draws are not yet
cross-platform bit-identical. The 22 parameterized transcendental
`rand_distr` types listed in `clippy.toml` are guarded, so a new production
use of one of those types outside the annotated seam fails the build. This
is not a complete stochastic seal: unit-struct samplers (`StandardNormal`,
`Exp1`) cannot be caught by `disallowed-types`, and unlisted parameterized
samplers such as `NormalInverseGaussian` and `multi::Dirichlet` also remain
in this stochastic-sampling residual. The two existing seam sites are annotated:
`DistributionKind::sample` carries a narrow
`#[expect(clippy::disallowed_types)]`, while the schedule-diversity site
carries a matching seam comment because Clippy does
not flag its unit-struct value expression.

Closing the residual means replacing `rand_distr`'s samplers, which changes
the seeded ChaCha8 draw stream and is therefore an explicit output-contract
decision for the operator rather than a silent swap.

The cost, paid once: the golden corpus and the B1 baseline re-captured
at the pinned tree with every movement attributed to the mechanism (the
measurement ladder's re-anchor row, 2026-10-22). Nine of the ten
default manifests' digests moved plus the dst manifest's;
`resstock_2025_fleet` stayed bitwise. All 13 calibration losses moved
within the last bits (the worst 5,155 ULP, 9.4e-13 relative). The
pinned libm's pure-Rust transcendentals cost about 15 percent more wall
on the capture workload than glibc's optimized assembly, compute-bound
(the CPU time rose the same fraction): the accepted price of
cross-platform bit-identity.

The alternatives, rejected:

1. Capture the goldens per platform. Each platform then compares
   against its own capture, and the claim the workflow exists to make
   (the same bits everywhere) is unachievable by construction: nothing
   would ever compare Linux's bits to macOS's. A checkpoint written on
   one platform could not be resumed bit-exactly on another.
2. Scope the workflow's contract to a tolerance. The contract weakens
   from bitwise to within-epsilon, and the one-ULP amplifier becomes an
   accepted slow drift that no fixture can catch.

The pin keeps the contract bitwise and pays once.


## The ASHRAE 140 validation bands pin the current edition

The engine's BESTEST validation bands (tests/bestest/reference_bands.rs,
docs/validation.md) pin the CURRENT edition's published Annex B8 example
results (ANSI/ASHRAE 140-2023, the publicly fetchable Std140_TF_Results
report, sha256 recorded in the research ledger), not a superseded
edition's.

The decision (2026-10-22, the operator's call): the research found the
pinned bands were 140-2017's Tables B8-2 and B8-3a, that the current
edition is 140-2023 (140-2020 to 140-2023 is editorial renumbering;
addenda a and b exist), that all nine of the pinned bands differ from
the current Annex B8 bands with none shared, and that the engine's case
600 cooling drift baseline (5506.8 kWh) sits INSIDE the current band
while outside the pinned one: the engine's physics is defensible under
the current edition and the stale pin was the defect.

The consequences: the fabric tests' citation is Section 5.2 in 140-2017
and 140-2020 and Section 7 in 140-2023; the in-tree table citations
resolve to the current B8-1, B8-2 and B8-5 numbering; the "140-2017
errata" of earlier references is Addendum a (approved 2020-09-01),
which replaced the Annex B8 example results, and no separate errata
sheet exists; the suite's weather remains TMY3 725650 (the public
report's "TMY2" label conflicts with ASHRAE's own file list; the engine
runs the TMY3 file).

The alternatives rejected: keeping the 140-2017 pins (validating
against a superseded edition that the engine's own measured drift
baseline fails while the current band passes); pinning the normative
Annex A3 acceptance ranges (UNVERIFIABLE-WEB until the standard's pages
are supplied; the row's record says so and the upgrade path stays open).

## The ZIP load model evaluates at the actual voltage across the full admitted band

The grid-signal channel admits a per-unit service voltage of exactly 0.0
(the utility-outage signal) or a finite value in [0.5, 1.5] pu
(`Dwelling::set_grid_voltage`, the HELICS voltage contract). The
electrical solver's aggregate load scale
(`crates/hares-envelope/src/electrical_solver.rs` `zip_load_scale`)
formerly clamped the voltage into [0.9, 1.1] pu before evaluating the ZIP
polynomial, with a per-step warning when the raw value lay outside: a 0.7
pu sag read as 0.9 pu every step forever. The clamp is removed. The
polynomial terms are evaluated at the ACTUAL per-unit voltage, over the
channel's whole admitted band, and at any finite value a caller can
construct: the static ZIP model's voltage dependence is the physics the
model name carries, and substituting a band edge for the given voltage is
the input-substitution class the engine's own rules forbid.

Architecture note (why the default dwelling still reads near-constant
power at the aggregate): the voltage response of a real dwelling lives
per equipment. Every ZIP-governed load (scheduled and event loads) scales
its own draw through its resolved `ZipLoad` row
(`hares-physics::zip::ZipLoad::apply`) at the bus voltage, which has never
clamped, and the per-equipment rows are the literature's measured
compositions (Bokhari 2014, Hajagos & Danai 1998, Arif 2013 via the OCHRE
ZIP Parameters table). The aggregate solver scale exists for the
like-for-like electrical-balance comparison and would double-scale the
ports if a non-default composition were set on top of the
per-equipment application, so the assembled dwelling builds it pure
constant-power: the aggregate's pure-P default is the no-double-count
choice, not a claim that the premise has zero voltage sensitivity (the
premise's true aggregate composition is reported by
`Dwelling::premise_zip`). Removing the clamp makes the aggregate helper
agree with the per-equipment physics wherever it is actually evaluated.

Motor-driven families at the deep-sag bands: HARES models their
deep-sag response with their static ZIP rows and adds no dynamic
stall/lockout model. The decision follows the reference tool: EnergyPlus
(the vendored sources) carries no voltage-dependent motor-stall physics
for zone-level residential equipment; its only stall curves
(`Fans.cc` `plTotalEffStallCurveNum`, the variable-flow fan's part-load
efficiency stall) are fan aerodynamics, not motor response to service
voltage, because envelope equipment in EnergyPlus responds to control
signals, not to a bus voltage. The residential motor classes' literature
ZIP rows the engine already runs (pumps and compressor motors: Hajagos &
Danai 1998, fitted across the sag band) encode the measured static draw
of those families at deep sag, elevated where the measured composition
says so; a dynamic stall model (a stalling threshold, locked-rotor draw,
thermal consequence) would be new behavior with no reference in the
toolchain, so it is recorded here as a non-model rather than silently
absent. The per-step clamp warning is gone with the clamp: in-band
evaluations are legitimate physics, never a warning; the boundary
setters and the HELICS diagnostics count out-of-band values at the
boundary where they are rejected, and no census site exists because no
clamp remains.

Direction of the delta: none. The assembled dwelling's aggregate scale
is the pure-P identity before and after, so no committed golden moves;
the deep-sag response this change makes available is the aggregate
helper's agreement with the per-equipment physics (witnessed by the
solver's brownout vectors at 0.5/0.7/0.88 pu).

## The typed equipment's draw evaluates its declared row at the actual voltage (the deep-sag entry's completion)

The brownout analysis caught the two halves of the load model
disagreeing: the ZIP table scores each class a
voltage response, while every typed equipment's real draw was pinned to
constant power: the reactive-only projection forced the real side to
`(0, 0, 1)` and only the reactive side of the row was used, so the
resistance water heater's element drew its rated 110.348223229 W bitwise
at 1.0 and 0.5 pu (its own row is pure impedance: the physics is a
quarter of the watts and a quarter of the heat), the ASHP's compressor
answered 599.910799 W at 0.5 pu where its recorded Hajagos & Danai row
predicts 1.145 (a +15.5 percent rise), and the ventilation fan sat at
19.950000 W across the whole band against a fan row predicting 0.355 at
0.5 pu. The pin is removed. Every typed equipment's real draw now
evaluates its resolved row's real polynomial at the ACTUAL bus voltage:
the physics-computed draw is the row's nominal draw and the row scales
it: the scheduled loads' existing behavior, extended to the typed
fleet. The thermal sides follow the drawn watts where the conversion is
the element itself (the resistance water heater, the electric
baseboard, furnace and boiler elements, the ER backup strips, the pan
and crankcase and defrost heaters: a resistor delivers exactly its
drawn watts as heat, so the delivered heat scales with the draw and the
energy balance holds), and stay with the equipment's own physics where
the equipment's performance model owns the delivery (the compressors'
capacity curves and COPs, the fans' airflows, the pumps' hydraulics):
the static row's response is the draw's, and the row's elevation at
deep sag degrades the effective COP exactly as the measured families'
elevation implies. The control composition (duty, load fraction, power
limit) acts on the rated draw and the voltage response multiplies the
result: the multiplications commute with the shed, and the power
limit's threshold sees the true, voltage-scaled
draw. At the reference voltage the multiplier is exactly 1.0 (the
model's declared pure redistribution, the coefficient sums validated to
1), so every row whose coefficient sum is exactly 1.0 in
floating point evaluates unchanged; the fan family's sum carries a
last-ulp residue (0.26 + 0.9 - 0.16 = 1.0000000000000002), and the
residue the old polynomial evaluation baked into the fan draws and the
recorded goldens is the identity's correction: the fleet_mixed_offset
golden's ceiling-fan column and the cascade's metrics moved by one ulp
and were re-captured (twice-identical), every other fixture bitwise
unchanged. The recorded direction of the delta above still holds.

Shape constraint, stated and enforced: the
evaluated response is monotone non-decreasing in voltage across the
admitted [0.5, 1.5] pu band for every load class whose physics is
monotone. The resistive classes are monotone increasing through their
impedance share (P = V²/R); the constant-power share is flat by
declaration; the recorded motor families (the Hajagos & Danai 1998
pumps and compressor rows and the fan family) evaluate as fitted,
because the paragraph above licenses their deep-sag elevation as the
measured static draw of families fitted across the sag band; and every
other class evaluates through the monotone form: a row whose stationary
point falls inside the admitted band below nominal is held at the
stationary value on the deeper-sag side, so the evaluated response
never rises as the voltage falls. The concrete witness is the
refrigerator class: its Bokhari 2014 row (5.03, -8.48, 4.45) is a
second-order fit around nominal voltage whose quadratic extrapolation
turns at 8.48/(2·5.03) = 0.842942 pu inside the admitted band: the
measurement recorded the refrigerator drawing 80.170430 W at 0.5 pu against
53.466985 W at 0.7 pu (1.4675x nominal at half voltage), the
stalled-draw class, while this record says no stall model exists. The
held form answers 0.875924 at every voltage below the turn: monotone,
below nominal, and free of the extrapolated stall class. No load class
outside the recorded families keeps a turn: a deeper sag can never
draw more.

## The premise aggregate's weights are the components' nominal draws (the assembled normalization)

The premise aggregate's `deep_sag_scale` is the number the stepping
engine answers for the moment's composition: the weighting-draw-weighted
mean of each governing equipment's own deep-sag response. The weight is
the moment's consumption: a bidirectional flow contributes its positive
part, and a generation report contributes nothing (a load exporting
draws no power). A report that violates its own flow's contract (a
negative consumption, a generation value outside the non-negative export
range, a non-finite value) is broken core state rather than a report of
zero: its own `net_consumption_w` may read a negative export as a
consumption, so it carries no weight and no expectation stands in for
it. For an
equipment whose draw is scaled through a single resolved row, that
response is the row's evaluation and un-scaling the stepped draw through
the same row recovers the reference draw to within the rounding of one
division (the double round-trip is exact for many pairs but not for every
one, so the aggregate's single-row weight carries a one-ulp bound, not a
bit-for-bit identity). For a multi-component unit (an air conditioner's
compressor, blower and crankcase heater; a heat-pump water heater's
compressor, backup element and fan/parasitic; a dehumidifier's on-cycle
draw and off-cycle parasitic; the electric furnace and
boiler's element and blower/pump; the heat pump's compressor, fan, pump
and resistive elements) each component evaluates its OWN row or its own
flat response, so no single published row un-scales the blend: the unit's
weight is the components' nominal draw (each final scaled component
un-scaled through the row that scaled it) and its response is the
components' actual evaluated draws over the components' nominal draws. The premise
aggregate reads the unit's reported nominal draw
(`Equipment::nominal_electric_draw_w`) and answers the assembled ratio.
The form, the source: the units' own scaling sites (the deep-sag entry's
completion, above); the alternative rejected: normalizing the blended
draw by the primary row's polynomial, which published the compressor
row's 1.145 for an air-conditioner moment whose assembled response is
1.01333 (1000 W compressor at 1.145 plus 200 W blower at 0.355 over
1200 W nominal, a 13 percent overstatement) and the heat-pump water
heater row's 0.60125 for a backup-only moment whose response is the
backup element's impedance share 0.25 (P = V²/R, a 2.4 times
overstatement); a feeder study reading the aggregate at a deep sag
would state a response the engine does not answer. At the reference
voltage every multiplier is exactly 1.0, so the assembled response is
the identity and no committed golden moves.

Why the single-row bound is one ulp and not the generic two-rounding
bound of two: the stepped draw is the reference draw scaled once
(`fl(x*m)`, one rounding within the unit roundoff 2^-53 of the true
product) and the un-scale divides the same multiplier out (a second
rounding). The exact quotient `fl(x*m)/m = x*(1 + d)` with
`|d| <= 2^-53` sits strictly inside one ulp of the reference draw
(`x*2^-53 < ulp(x)` for x in its binade, since x < 2^(e+1) there), and
rounding that quotient to nearest can only land on the reference draw
or one of its immediate neighbours: the intermediate error is bounded
by the product's half-ulp, not by a half-ulp of the result, so the two
roundings cannot compose to two ulps of x. The preconditions are a
normal product and quotient (subnormal rounding carries unbounded
relative error): the stated draws and the band's multipliers (0.25 to
2.25) keep every product and quotient between 0.125 W and 2.25e5 W,
comfortably normal, which is what the range pin sweeps.

The base the aggregate divides by is the reference-voltage draw of the
operating state the step ran, so it carries the control composition the
step applied: duty cycle, load fraction, a commanded flat power, and an
active power limit (the capped reference draw, not the nameplate rating). The base is what the same controls draw
at the reference voltage whichever side of the voltage multiplier an
implementation applies them: the air conditioner caps its rated draw
before the voltage response, while the heat pump heater clamps its
already-scaled draw (the cap holds the final watts), so its base replays
the shed-then-cap composition on the nominal components and a cap that
binds at every voltage reports the identity response, not the uncapped
blend. A scheduled load's `PowerSetpoint` override commands real power
and is not row-scaled, so its base is the commanded draw and its response
is exactly 1.0. The aggregate accepts a base only when it is finite and
positive; any other report falls back to the row's single-row
evaluation.

On an energized bus a row evaluation that is not finite and positive is
also a draw the bus cannot supply: the classes that publish an
expectation (the scheduled and event loads) scale their reference draw by
the row and report the draw clamped at zero, so the expectation carries
no weight and the aggregate weights only loads whose response is a
positive multiplier. A published `deep_sag_scale` is therefore always a
positive, finite multiplier, and the near-dead bus (the 0.01 pu edge of
the de-energized boundary) degrades to `None` exactly as the 0.0 pu
outage does when no load keeps a positive response. A stepped report
that is not a draw (a negative watt value, violating
`ElectricPower::Consumption`'s non-negative invariant, or a non-finite
one from a broken core state) is no evidence of an observed zero either:
the roster publishes no weight for it (the unknown-mean semantics) and
no expected mean stands in for a stepped moment, so a broken report
never fabricates an "inspected and empty" zero. The same holds for a
positive report whose assembled response is not a finite positive ratio
(a report that dwarfs its base, or a base that dwarfs the report): the
base's acceptance rule bounds the base, not the ratio, and such a moment
carries no weight rather than its expected mean.

## The pf = 0.0 sentinel is a reactive-only switch (the secondary real response keeps its row)

The `pf = 0.0` sentinel means "no reactive ZIP configured" and scopes
to the reactive side of the whole unit: the primary component's Q (its
row's own pf is the sentinel) and every secondary fan/pump component's
Q (`secondary_motor_zip` substitutes the constant-power row into the
reactive sums). Real power is outside the sentinel's meaning: a
secondary fan/pump's real response evaluates its own physical
component row (`FAN_MOTOR_ZIP` / `LOOP_PUMP_ZIP`, as fitted), the
sentinel or not. The form, the source: the units' own scaling sites
and the component-assignment contract in
`docs/equipment/power-factor.md`; the alternative rejected: letting
the sentinel's constant-power substitution reach the secondary real
multiplier, which flattened the fan and pump real responses to the
identity at every voltage (0.355 became 1.0 at 0.5 pu) while the
unit's `resolved_zip` still declared a governing real response; a
user disabling reactive power with the documented sentinel silently
lost the blower's and loop pump's deep-sag response, a Q-only flag
changing real power. A unit sidecar carrying the sentinel is validated
on its real sum alone (the reactive sum is unconstrained when pf = 0),
so the flattening was reachable by configuration. The sentinel or
not, the secondary's row is unchanged by the unit-level `"zip"`
sidecar whenever the unit's pf is nonzero, so no energized 1.0 pu
fixture moves and no committed golden moves. (A per-equipment
`secondary_pf` override is a separate, explicit retarget of the
matching secondary component's reactive row; it likewise leaves real
power untouched.)

## Residential load models do not read grid frequency (the named gap)

The grid-signal channel's frequency input is accepted, validated and
stored: `set_frequency` admits a finite value in [40, 80] Hz, rejects
and counts out-of-band values at the boundary, and stores it in
`GridState::frequency_hz` for the step. No residential load model reads it.
The frequency-response check held a 59 Hz excursion beside a 0.7 pu
sag and a pure 58 Hz excursion: every state channel (per-equipment
power, zone temperatures, SOC, modes, the meter total, the reactive
flows) was bitwise identical to the sag-only run. No residential load
composes with it.

The absence is deliberate and recorded: nothing in the recorded
decisions or the reference stack supports a frequency response
coefficient for any residential load class in this engine. The load
model of record is the OCHRE ZIP parameter table, whose columns are
voltage-only (Zp/Ip/Pp/Zq/Iq/Pq/pf: no frequency term); the IEEE Task
Force load-model form the engine's rows follow is the voltage polynomial
the rows carry; and EnergyPlus (the vendored sources, the reference tool
the stall decision examined) supplies no supply-frequency physics for
zone or plant equipment to port: its Fans, Pumps and DX coils carry no
line-frequency input, and the V/Hz relationship (a motor's air-gap flux
proportional to volts per hertz, torque capability with it) is a drive
control model, not a measured static response of residential equipment
to a grid-frequency excursion, for which no coefficient source exists in
the toolchain. A frequency-dependent motor response (flux, slip,
speed-cubed fan affinity) would be new behavior with no reference in
the toolchain, exactly the class the stall decision records as a
non-model rather than silently absent: it is recorded here the same
way. The named gap: a frequency-excursion study reads zero load response
by construction; when the gap was recorded, the channel's only consumers
were the setters, the validators and the test constructors. A load-response
study needing one must land the coefficient source and the record first,
and retire this entry.

Scope update, the DER response layer's landing: the gap's load-side
statement stands (no residential load class reads the channel), but DER
equipment now reads it. The inverter-based DER equipment (the PV, the
battery's inverter, the EV's export leg) reads
`GridState::frequency_hz` for its IEEE 1547 frequency trip tables and
frequency-droop function when a `der_1547` block configures them, per
the entry "The DER inverters answer the grid signals per IEEE 1547 when
configured" (the coefficient source the gap demanded, landed and cited
there). Unconfigured DERs also read the declared nominal and
instantaneous frequencies to evaluate the scaled excursion watch band,
but still have no frequency-driven power response. Telemetry and
observations publish both channels; named reports publish the
instantaneous channel.

## The MSHP pan heater runs on ambient temperature alone

The minisplit heat pump's condensate pan heater draws its rated 0.150 kW
whenever the outdoor dry bulb is below its 0 C threshold, independent of
compressor operation: standby and ER-only steps carry the draw. The form
is the reference implementation's own: OCHRE's
`MinisplitAHSPHeater.calculate_power_and_heat`
(`ochre/Equipment/HVAC.py:1489-1497`) sets `pan_heater_on =
pan_heater_kw > 0 and t_ext < pan_heater_temp` after the base class's
power computation, where the class attributes rate the draw at
`pan_heater_kw = 0.150` kW below `pan_heater_temp = 0` C
(`HVAC.py:1482-1483`), and the draw joins `electric_kw` scaled by the
space fraction with no thermal output ("no impact on sensible heat",
`HVAC.py:1493`). The real appliance's element keeps the condensate pan
from freezing whenever the outdoor coil compartment is cold, whether or
not the compressor ran that hour, so the reference's temperature-only
gate is the physical form and the previous compressor-gated form
under-counted every winter standby hour to zero.

The rated draw also converts once where the unit changes: the class
attribute is a kW value and the field it lands in joins the watt-valued
electric sum, so the previous read carried 0.15 W where the reference
carries 150 W.

Alternative rejected: keeping the compressor gate (the pan heater only
while the compressor runs) would model a relay wired to the compressor
contactor that the reference appliance does not have, and would keep the
winter standby under-count the pan-heater column exists to catch.

Direction of the delta: no committed golden fixture moves (the pan
heater exists only on the `Minisplit` variant and no committed golden
home declares a mini-split heat pump). The reference-corpus parity
comparison's peak-minute residual for `cz5a_minisplit_gas_wh` measures
12.56 percent, inside the default 20 percent band with no override: the
ER-only design-temperature minute now fills its ideal load continuously
on both sides (OCHRE's 0.15 kW pan draw is already in its reference
peak, `HVAC.py:1482-1497`), so the earlier full-rated-backup divergence
at the peak is closed.
## The run-level energy closure identity

The run reports its own energy closure. On `RunHealth::energy_closure`
(`crates/hares-core/src/health.rs`), each production step integrates the
three terms the per-step thermal invariant
(`invariants.rs::check_thermal`) already enforces:

    residual = integral of ( sum(q_gains) - dE_stored - q_loss ) dt

- `q_gains` [W]: the thermal solver's external term, the capacitance-weighted
  `B_d*u` product, plus the affine coupling term the coupled steps carry.
- `dE_stored` [W]: `sum C_i*(T_next_i - T_prev_i)/dt` over every thermal node.
- `q_loss` [W]: the solver's conduction term, the negated capacitance-weighted
  `(F-I)*x_prev` redistribution, positive when heat leaves the network.

The three terms are the step map's AFFINE DECOMPOSITION, not physical
quantities. The input vector carries the outdoor-air and ground
temperatures as absolute degrees Celsius and the state is Celsius, so
`u = 0` means every boundary at 0 C: `q_loss` is the heat the envelope
would release decaying toward a 0 C environment and `q_gains`' boundary
component is the re-injection from the boundary temperatures measured
against that same reference. Each term carries a component proportional
to the absolute boundary temperatures; the components cancel only in the
residual, which is why the residual is exact while the terms are not
physical. The report therefore publishes NO gains column and NO
envelope-conduction column: read as a house's annual gains and conduction
the two terms state three orders beyond the dwelling's own loads (the
year fixtures' goldens read 1,056.3 MWh on each against a 9.2 MWh/yr
house), and a reader would conclude the meters explain a hundredth of
gains that do not exist. The row publishes instead: the stored change
(`stored_delta_wh`, a difference, so no boundary reference), the
delivered end-uses (the ports' meters, an attribution),
`tolerance_gross_wh` (`sum |q_gains| * dt`, named for the tolerance whose
relative term scales with exactly this quantity) and the residual. The
physical gains and conduction themselves are not recoverable from the
affine terms by a reference conversion: the exact physical account needs
the source side (every non-boundary injection path, including the
coupling paths' affine term) reconciled against the meters, which is the
meter-versus-network reconciliation's own deferred surface.

The report states the integrated residual as an energy (`system.residual_wh`,
Wh; the kilowatt-hour form divides by 1000) and in ppm of the integrated
gross flux (`system.residual_ppm_of_gross`, the integral of
`sum|q_gains|*dt`, the same quantity the per-step relative tolerance scales
with). The row's named columns are the stored delta-E, the delivered
end-uses, the tolerance's gross and the residual; the identity's
equation is the first one above, and the delivered end-uses are an
ATTRIBUTION within the affine gains term, not a fourth balance term.
The delivered column is an attribution and is never closed against
anything: no equation reconciles it against the network's receipt, so
the report cannot see a port that meters delivery the network does not
receive (a dropped or duplicated `B_d*u` column, a capacity substitution
that clamps the network entry while the meter reports the request), nor
a network entry that never reaches a port meter; in every such case the
residual still reads zero, because it is built from the same three terms
as the invariant. That reconciliation is its own deferred row, the
meter-versus-gains reconciliation: a port-only input vector built from
the same `apply_port_*_inputs` passes and run through the same `B_d`
yields the delivery the network actually receives, and the meters
compare against that receipt directly, no double counting anywhere (the
double-count objection this paragraph previously raised answered a
proposal nobody made: reconciling the meters against a port-only
receipt adds no term to the balance). The class is the end-use
reconciliation the OCHRE fixtures already run (meter against the zone
heat the network received); deferred here, named so a reader knows the
delivered column is checked by nothing rather than by the residual.
The delivered column splits per zone
(`zones[].delivered_end_use_wh`, sensible + radiant + short-wave watts,
latent excluded because latent is the humidity domain's account and never
enters the thermal network). The stored unit is Wh after
`RunHealth::discarded_state_energy_wh`, the run-health energy precedent:
the SI naming rule bans unit segments like `kwh` from identifiers, so the
kilowatt-hour statement lives in the docs and the conversion, not in the
field names.

Why the residual is a system row and not per zone: the RC network's wall
and mass nodes are shared across zones through the A-matrix (StarMesh
couples every surface), so the stored and conduction terms have no zone
addressing a per-zone first law could use. The per-zone rows carry the
terms the zones' own wiring addresses: the port delivery into the zone and
the zone air node's own storage (`zones[].zone_air_stored_wh`). A per-zone
residual computed from the zone air balance alone read the semi-implicit
coupling split's artifact (legitimately order 100-900 W on freefloat-class
swings at hourly steps) until the full-column Woodbury coupling closed the
zone air balance to machine precision (see "Zone airflow and exterior
longwave conductances couple through the full-column Woodbury
exponential-backward-Euler operator" below); the report keeps the system row because
the shared-mass terms have no zone addressing, not because the zone balance
is off.

Why the report exists at all: the per-step tolerance `max(1 W, 1e-6*gross)`
admits each step's residual silently, and integrated over a year the
tolerance's 1 W floor admits at most 8.76 kWh of bias a run never had to
show anyone (1 W over the year's 31,536,000 s; the ~4.4 kWh this entry
previously quoted is half of that ceiling and had no derivation). The
report makes the accumulation visible instead of gating it a second time:
a residual outside the per-step tolerance already quarantines the dwelling
through the invariant, so the report is telemetry (never a health event),
and its job is to state what the tolerance actually absorbed. The
discrimination witness pins it: near-zero on an honest run, and exactly the
injected imbalance on a perturbed one
(`crates/hares-core/tests/energy_closure_report.rs`).

Warm-up steps are excluded: the warm-up convergence loop is a replay of the
run's first day to reach initial conditions, discarded before the horizon,
and its energy is not the run's account. The fleet folds the per-home
residual distribution (the mean and the nearest-rank p99 of the signed
per-home residuals in Wh, and the same distribution in ppm of each home's
own `tolerance_gross_wh`, the fleet's ppm mean a mean of per-home ratios,
not a fleet-wide denominator) and the warm-up days-run per dwelling
(`hares-fleet`'s `FleetResult::energy_closure_telemetry`).

Alternative rejected: reporting the phase's loose first-law sanity check
(`energy_balance_residuals`, the `|C_zone*dT/dt - q_port|` comparison)
instead of the exact discrete zone-air closure
(`zone_air_balance_residual_w`). `energy_balance_residuals` intentionally
omits the matrix-exchange and airflow terms, so it reads kW during transients
on multi-node models and integrating it would report wall-mass
redistribution as a conservation violation; `zone_air_balance_residual_w`
closes the discrete operator exactly but is a per-zone diagnostic, not an
integrated system account. The system identity integrates the exact
three-term balance instead.

## The generated family's behavioral diversity is per-home draws on the 301 profiles

A config with no schedule source runs the generated family, and the
family no longer hands every home the same 301 columns: each home's
schedule is generated from the ANSI/RESNET/ICC 301-2022 Addendum C default
profiles after that home's own behavioral draws
(`hares_types::diversity`). The draws are five dimensions, keyed on the
scenario-mixed per-dwelling key: the presence timing (a discrete uniform
hour shift over plus or minus 3), the occupancy level (a mean-one
lognormal, sigma 0.15, clamped to [0.6, 1.6]), the appliance diversity
factors (six appliances, each a mean-one lognormal, sigma 0.25, clamped to
[0.5, 2.0]), the water-draw timing (plus or minus 2 hours) and the water
level (a mean-one lognormal, sigma 0.30, clamped to [0.5, 2.0]).

The source. The central profiles are the 301 Addendum C defaults the
schedule-sources provenance contract pins. The SPREADS are this
codebase's calibrated choice: neither the 301 addendum nor the NREL
End-Use Load Profiles report publishes a per-home spread for these
profiles, so the sigmas are stated here rather than borrowed. The clamp
folds the fleet mean by at most 0.075 percent and the variance by up to
4.71 percent below the unclamped lognormal at the widest spread; the
closed forms and their quadrature-referenced pins are
`hares_types::diversity::the_fleet_scale_moments_are_the_clamped_lognormals`.

The alternative rejected is OS-HPXML v1.12.0's stochastic occupancy
family (`BuildResidentialScheduleFile`: the Markov presence chains over
seven ATUS activities, 2013-2017). The engine runs no ATUS chain and
carries no activity model, so copying the chains would claim a
calibration the vendored data does not support; varying the 301 profiles
per home is the smaller claim. A schedule CSV is never diversified:
measured, upstream and hand-built schedules pass through untouched whatever
the knob says. The parameter table, the provenance tiers and the
`SimulationConfig.schedule_diversity` knob are docs/schedule-sources.md.
## The DER inverters answer the grid signals per IEEE 1547 when configured

The recorded defect: the PV at a sustained 0.5 pu sag held
2569.856304378 W bitwise, the same output as the 1.0 pu run, because the
only voltage dependence a DER inverter had was the de-energized bus
(`inverter_online = bus_energized(bus_id)`), and at restoration from an island
the PV was immediately back at full output with no reconnection timer.
The frequency channel's own gap entry (above) records the load-side
frequency-response gap. This entry records the DER response layer that
closes both, for the inverter-based DER classes (the PV, the stationary
battery's inverter, the EV's V2L/V2G export inverter).

The form: an explicit per-equipment configuration surface, `der_1547`,
on the PV, Battery and EV configs. **Unconfigured (the default): the
pre-1547 behavior is kept** - the inverter rides any energized-bus
excursion as a pinned source and only a de-energized bus stops it - and
the layer is not silent about it: the first grid excursion the layer
declines to govern is warned once per equipment (naming the equipment,
the excursion and the `der_1547` key) and every excursion event is
counted in `der1547_unconfigured_excursions` telemetry. The excursion
watch band is the service's grid-code continuous-operation band: the
60 Hz default band [58.5, 61.2] Hz (with the category-III UV1 0.88 pu and
shared OV1 1.10 pu), or the 50 Hz band [49.0, 51.0] Hz and
[0.85, 1.10] pu shared by EN 50549-1 clause 4.4.2 and IEC 61727 clause
5.2 on a 50 Hz service. **Configured:** the block names the DER's grid
code: a legacy `category` (I, II or III), a named `grid_code`
(`ieee_1547_cat_i`/`ii`/`iii`, `en_50549_1`,
`as_nzs_4777_2_2020_a2_region_a`, `iec_61727`), or `custom`, plus
optional parameter overrides. Exactly one of `category` and `grid_code`
must be set. A named profile pins its nominal frequency (a non-standard
service frequency belongs to `custom`), and the resolved profile must
match the declared service `simulation.grid.frequency_hz`: a 60 Hz
profile cannot be attached to a 50 Hz service. The legacy `category`
path keeps its own `nominal_freq_hz` override plus the six-field
completeness guard; a non-60 Hz nominal requires every frequency
threshold and enter-service bound declared explicitly. The overrides are
the operator-settable surface (each parameter maps to one of the
standard's setting names, and an out-of-range or non-finite override is
a configuration error naming the parameter).

The category this model's defaults follow is **Category II** (the
residential DER class the engine models). The default values, and the
public reproductions they are pinned against (the standard's tables are
IEEE-copyrighted; these reproduce them verbatim):

- Voltage shall-trip defaults, Category II (IEEE 1547-2018 voltage
  shall-trip tables; NERC, "Bulk Power System Reliability Perspectives
  on the Adoption of IEEE 1547-2018", March 2023, Table 1.2; MISO,
  "Guideline for IEEE Std 1547 Implementation", Table 3): OV2 1.20 pu /
  0.16 s, OV1 1.10 pu / 2.0 s, UV1 0.70 pu / 10 s, UV2 0.45 pu / 0.16 s.
  (Category I differs in UV1's clearing time, 2.0 s; Category III in
  OV1 13 s, UV1 0.88 pu / 21 s, UV2 0.50 pu / 2 s; both pinned from the
  same sources.)
- Frequency shall-trip defaults (identical across categories; MISO
  Table 6): OF2 62.0 Hz / 0.16 s, OF1 61.2 Hz / 300 s, UF1 58.5 Hz /
  300 s, UF2 56.5 Hz / 0.16 s.
- Frequency-droop (frequency-Watt) parameters (identical across
  categories; IEEE 1547-2018 clause 6.5.2.7.2 defaults, MISO Table 8):
  dbOF = dbUF = 0.036 Hz, kOF = kUF = 0.05 pu power per pu frequency.
- Enter-service criteria (identical across categories; IEEE 1547-2018
  clauses 4.10.2/4.10.3 defaults, MISO Table 9): voltage within
  [0.917, 1.05] pu, frequency within [59.5, 60.1] Hz, held for a
  minimum 300 s delay before the DER re-energizes.

The dynamic forms follow EPRI's OpenDER reference implementation
(`epri-dev/OpenDER`, the IEEE 1547-2018 model of record; EPRI Report
3002030962): each shall-trip point is an on-delay timer
(`ConditionalDelay`, Eq. 3.12.4-2..4) whose accumulated in-band time
integrates the timestep and caps at the clearing time; the point trips
when the accumulator reaches the window, and the clearing time is a
maximum, so a step whose accumulated time reaches it is a tripped step.
The trip latches: a tripped inverter ceases to energize (no active
power, no vars, and for the bidirectional battery inverter neither leg
conducts) until the enter-service delay completes inside the
enter-service windows. The frequency-droop function adjusts active power
in injection space: inside the deadband, nothing; beyond it, a linear
ramp from the pre-disturbance output latched on engagement, at
1/(nominal x k) pu per Hz - over-frequency down toward the injection floor
(zero for a generation-only inverter, the negative charge limit for the
battery), under-frequency up toward the available injection, the same
reference equations OpenDER uses (Eq. 3.7.1-12/13/14). With the default
tables a full-output inverter's ramp cannot reach the floor inside the
frequency trip bands (at OF1's edge the reach is 0.388 pu, leaving a
1.0 pu output at 0.612 pu), so a full-output inverter's deep
over-frequency excursion trips rather than ramping to zero output. The
floor is the standard's zero, not a surface-specific clamp: a partly
loaded inverter (an output below the 0.388 pu reach) is curtailed to
zero inside the trip band while its ride-through timer runs, and the
trip still fires at the window's end.

The discrete-time statement is the model's own: the engine steps at 900 s
(typically), so a trip-band excursion reached in one step trips on that
step and the 300 s reconnection delay completes within one step at
nominal conditions - the pre-1547 restoration behavior is preserved at
the 900 s timestep and the delay's pin lives at fine timesteps, where
the ride-through windows hold step by step. OpenDER's open-loop response
time (5 s) and reaction time for the droop are below any timestep the
engine runs and are not modeled; the shape the row pins is the
steady-state reference, not the filtered response. Momentary cessation
(the ride-through operating mode where the inverter ceases to energize
without disconnecting) is not modeled: the shall-trip settings govern
the whole ride-through window instead, which is the default settings'
own semantics.

The per-disturbance accounting, stated: each trip point's accumulator
resets on the first step its condition does not hold, so two 6 s sags
separated by a recovery are two rides (neither borrows the other's
time), and the clearing time is a maximum: a step whose in-band time
reaches it exactly is a tripped step (a disturbance held for exactly the
window trips; it does not ride). The enter-service window's bounds are
inside the window: a bus at 0.917 or 1.05 pu, at 59.5 or 60.1 Hz,
accumulates the delay. The delay is a minimum and the windows are the
criterion, so a zero-length delay (the operator surface admits 0.0)
still reconnects only on an in-window step: the windows gate the return
to service whatever the wait. The trip ends the ride-through measurement:
the firing step reports the window it reached, the firing point's own
window and never another band's timer that ran on the same step (a 0.4 pu
sag fills both UV1's and UV2's timers and reports UV2's 0.16 s, not UV1's
10 s), and the latched inverter's per-disturbance timers are spent (the
ride-through channel resets when the point trips), so a save taken while
the latch holds carries no partial window. A trip condition that holds on
a reconnection-delay step is not re-evaluated: the latch keeps the reason
its own trip set and the enter-service clock is the windows' alone, so a
deeper band on such a step re-fires nothing and renames nothing while its
out-of-window reading spends the clock.

A simultaneous voltage and frequency excursion runs both trip paths: the
eight points are independent on-delay timers, a step in two bands
accumulates both, and the point that reaches its window trips the
inverter. The standard sets each point against its own disturbance and
does not rank them; the reason the model publishes is the first fired in
the tables' fixed order (the deeper point before the shallower within a
class, the voltage points before the frequency points), while the trip
itself is the same whichever point names it. Every equipment publishes
its own trip state on the step it fires, and the dwelling's dense
per-DER channel is aligned with the equipment roster, so a step that
trips several DERs publishes each at its own index in the roster's
order. The six channels' names (`der1547_tripped`,
`der1547_trip_reason`, `der1547_ride_through_s`,
`der1547_enter_service_s`, `der1547_fw_adj_pu`,
`der1547_unconfigured_excursions`) are the consumer's contract, not an
internal spelling: each is pinned by its literal name with a value only
that channel produces, so a rename shows as a broken pin rather than a
silent break for the reader keyed on it.

The frequency-droop pre-disturbance anchor is the inverter's undrooped
output at the step the deadband is crossed, held while the excursion
holds: the model's own output for that step is the operating point the
disturbance found, and a controller with no earlier step is not anchored
at zero. The reference governs whenever it differs from the model's own
output: a zero anchor holds the inverter at the floor (zero injection)
for the rest of an over-frequency excursion even as its irradiance or
dispatch would otherwise raise it, and the layer returns the model's own
output bitwise when the two coincide, so the undrooped path stays
unchanged. An inverter whose export function is off (the EV's export leg
between dispatch steps) clears the anchor, so an excursion that ended
while the inverter was idle cannot anchor the next ramp; a stale anchor
would let an over-frequency droop command more than the pre-disturbance
output. The island model reads the latch: a battery whose trip latch is
set has ceased to energize and is not an island source (an island
founded on it would run the loads on phantom power), while an island
bus another source holds up counts toward the latched inverter's
enter-service delay as any in-window bus does. The EV's export leg
answers the same question from its delivered export, which a tripped
step zeroes, so a latched EV cannot found an island either.

A tripped inverter owes nothing to a demand-response event: its
delivered interchange is zero while the latch holds (for the
bidirectional battery inverter neither leg conducts, so the inverter
throughput is zero and the port carries the standby draw; a cold pack's
cell heater is a bus load rather than inverter throughput and keeps its
supply while the utility is up), and the DR level is the grid's
command rather than the inverter's state, so the trip suspends the
obligation without spending or clearing it: the DR-scaled discharge
resumes on the step the latch clears. The same DR fraction bounds the
frequency-Watt function's up-ramp, because the DR level is the
operator's cap on the delivered output, not a pre-disturbance
operating point the response may exceed: each class's availability
input carries the cap the delivered export was already under (the
battery's is the deliverable discharge bound: the DR fraction with the
export and external power limits, the same composition `clamp_power`
applies to its own output; the EV's carries the fraction and the
resolved leg's own budget, its rating and the pack heater's priority
draw included, its pre-disturbance output already the DR-scaled,
heater-budgeted export). A full shed
(GridEmergency) therefore holds zero export through an under-frequency
excursion, and a partial shed caps the ramp at the shed level.

The droop's absorption leg is bounded at the sink the same way. An
over-frequency excursion ramps active power down through zero into
charge, and the charge it commands is a charge command like the model's
own: the battery's floor is the deliverable charge bound (the DR
fraction with the import and external power limits), and the pack's
charge capability derate and a configured charging-curve LUT's fraction
apply to the delivered charge through `clamp_power`. Without the bound
an over-frequency excursion would absorb through a service's import
limit or a full shed. An EV profile without charge-leg response keeps a
zero export floor; EN 50549-1, custom, and AS/NZS storage instead carry the
negative deliverable charge bound. An under-frequency
excursion would export a near-reserve pack's heater headroom without
the availability's heater budget, landing the pack's SOC below its
reserve floor. Both ramps' references compose as the floor-bounded ask
capped at the available injection: the up-ramp rises from the anchor and
caps at the availability input, and the down-ramp - whose anchor is the
crossing step's operating point - floors at the injection floor and then
caps at the availability, so a capability that tightened inside a held
excursion (a falling irradiance, a deepening shed, a pack cooling toward
its charge floor) governs the reference the same way it governs the
model's own output. The cap composes last: an availability below the
floor is a contradictory pair (the DER cannot reach the floor's
injection), and the availability governs there, so the response never
commands past what the DER can deliver and never invents the floor.

The composed delivery's order, one table (each corner pinned by its
named witness; the layer's inputs in parentheses):

| Class | The delivered power's composition, in order | The corner pin |
|---|---|---|
| PV | the array's irradiance output (weather, soiling, shading), then the operator curtailment (fraction, then limit), then the layer's reference, then the DC follows the delivery. The availability input IS the irradiance-capped output, so the layer's window is the whole composition and no caller-side re-clamp exists | `pv::tests::witness_der1547_pv_droop_reference_never_exceeds_the_available_irradiance` (a falling sky inside a held excursion: the composed output is the dim sky's deliverable, not the stale anchor's ask) |
| Battery | `determine_target_power` (whose `clamp_power` applies the temperature capability and a configured charging-curve LUT), then the layer's reference (the availability input = the deliverable discharge bound, the floor = the deliverable charge bound: the DR fraction, the import/export limits, the external power limit), then `clamp_power` again on the layered reference, then the pack's SOC and thermal machinery. The droop runs only on a step the pack is dispatched on: a zeroed row, a dead bus and a disconnected pack take no response (the trip tables still watch) | `battery::tests::witness_der1547_battery_droop_absorption_obeys_the_charge_bound` (the import limit, the full shed), `witness_der1547_layered_reference_delivery_obeys_the_charge_capability` (the cold pack's derate on the delivered charge) and `witness_der1547_an_unavailable_period_takes_no_droop_response` (the zeroed rows) |
| EV (export leg) | `compute_discharge` (the heater's priority budget), then the layer's reference (the availability input = the resolved leg's own export budget times the DR fraction: its rating, the pack's energy above that leg's floor, and the heater's priority share, never the pack-wide dispatch ceiling that may be a smaller sibling leg's; the floor = the negative deliverable charge bound for a storage profile, 0 for a generation profile). A reference that drives the leg into absorption is re-tagged as the charge leg, so the pack credits `P_ac * eta` and the port energy reconciles | `ev::tests::witness_der1547_ev_droop_export_obeys_the_heater_budgeted_ceiling`, `witness_der1547_ev_droop_availability_is_the_resolved_legs_budget` (both legs enabled: a smaller V2L rating does not bind the V2G leg's reference), `der1547_as_nzs_storage_response_ramps_ev_from_export_to_charge` (the AS/NZS stage-two ramp drives the export leg into absorption) and `der1547_as_nzs_storage_absorption_credits_the_pack_at_the_charger_efficiency` (the pack credits `P_ac * eta`) |
| EV (home charge leg) | EN 50549-1 and custom storage apply the Generic response; AS/NZS storage applies its under-frequency charge curtailment and over-frequency ramp toward the negative deliverable charge bound. SOC headroom and the charger/setpoint allocation shared with the heater still govern; away charging remains on its own site's supply. IEEE profiles leave the charge leg bitwise and clear the droop anchor. The trip tables never govern the charge leg | `ev::tests::der1547_en50549_storage_response_governs_ev_charging`, `der1547_as_nzs_storage_response_curtails_ev_charging`, `der1547_as_nzs_charge_curtailment_frees_supply_for_the_heater`, `der1547_as_nzs_storage_charge_ramp_respects_the_soc_ceiling`, `der1547_as_nzs_storage_charge_response_respects_the_total_power_setpoint`, and `witness_der1547_ev_export_trips_on_a_sustained_06pu_sag_and_charge_is_load_side` |

The PV needs no caller-side re-clamp and the battery needs one because
of what each class's availability input can carry: the PV's input is
the array's full capability (the irradiance-capped output itself), so
the layer's window is the whole composition; the battery's inputs are
the operator bounds only (the temperature capability and the LUT are
invisible to them), so the caller re-clamps the layered reference with
`clamp_power`, the same function that bounds the model's own target.

The checkpoint answer: the PV, Battery and EV formats are now v8, v7 and
v12. They carry the layer's run state and live DER configuration, including
the apparent-power rating, reactive authority and controller snapshot; Battery
and EV also carry the reactive-online state so an online unity-power-factor
zero remains distinguishable from an offline zero. Earlier blob versions are
refused with the typed version-mismatch error rather than migrated or
re-derived. A save taken mid-disturbance restores the exact 1547 state, the
accumulator's window position included, into a controller reconstructed from
the checkpoint's own live profile and rating rather than the configuration the
destination was built with. The availability and floor inputs remain per-step
caller values (stateless), so nothing of a capability cap is carried, and a
restored step recomposes them from its own weather, dispatch and limits as the
live twin does.

The layer's scope per DER class: the PV's inverter is governed at every
step (a de-energized bus is the extreme under-voltage: the trip it
produces is latched, and the return to service follows the enter-service
delay, which closes the immediate-restoration defect's other half); the
battery's and the EV export's layers govern **grid-connected operation
only** - on a utility-outage step the outage model's contract governs
instead (its timers reset and a latched trip waits on the enter-service
windows), because those inverters can be their island's grid-forming
source and the layer must never trip one off the island it is holding up
(the islanded-operation constraint). The EV's charge leg is the vehicle's
load-side behavior and never trips, but a storage profile's frequency
response still governs it; the layer's trip tables gate the export leg
alone, while the battery's layer gates its inverter's both legs (one
bidirectional DER inverter).

The step's own availability follows from that scope. The EV's export
function conducts only on a commanded discharge step, so the steps it
does not conduct (an idle export leg, an unavailable period) clear the
droop anchor and do not advance a timer: the channels read the run state
there, which keeps a latch already set reported and holds its
enter-service clock where it stopped. The battery's inverter stays
connected and supplied across its dispatch-row zeroing (the HPXML
unavailable-period convention zeroes the rows, not the connection: its
standby draw continues), so its trip tables keep watching the bus and an
excursion on such a step trips it as any other step's would. Its
frequency-Watt response does not run there: the period, a dead bus and a
disconnected pack all command zero interchange, so the layer steps for
its trip tables and its return-to-service clock, the step's published
adjustment is zero, and the step clears the droop anchor (a step that
conducted nothing cannot anchor the next ramp). The step the pack is
dispatched on re-anchors on its own output. The return-to-service clock
is the latched inverter's own state machine, not the pack's dispatch:
the battery's delay accrues on the period's in-window steps and the
inverter can reconnect through the period, while the EV's unstepped
layer holds its latch and its clock through it.

The fail-safe de-energizes an inverter on a non-finite bus voltage or
frequency and latches `input_invalid` on an untripped controller. The trip
spends the ride-through timers and starts the enter-service wait from zero;
an already-latched controller keeps its original reason and wait unchanged.
Return to service still requires the resolved enter-service windows and
delay. The composition with the unavailable period follows
from each class's scope: the battery's layer steps through the period,
so the fail-safe fires on its unavailable steps too; the EV's layer does
not step there, so the period's idleness cannot fire it (an unstepped
layer sees no reading at all).

Alternative rejected: defaults always on. The engine's existing
scenarios (and their goldens and parity fixtures) were built against the
pre-1547 inverter behavior, and turning the trip tables on without a
configuration act would silently change every fleet run's DER response -
the exact "silent default" class the quality bar bans. The explicit
surface, the warn-once and the counted excursion keep the unconfigured
runs honest and byte-compatible. A second alternative, porting OpenDER's
full dynamic chain (the low-pass filter, the reaction time, momentary
cessation, the enter-service soft-start ramp), is deferred: none of it
is observable at the engine's timestep resolution, and each piece would
be untestable behavior at this resolution rather than pinned physics.

## The DER inverters resolve named grid-code profiles, and the dynamic-DER pieces are deferred

The 50 Hz international profiles: the same `der_1547` surface accepts a
named `grid_code` alongside the legacy `category`, so a PV, Battery or
EV inverter can be configured against a primary-source 50 Hz grid code
instead of a hand-declared 50 Hz override set. The named profiles and
their tables:

- **EN 50549-1:2019 + A1:2023 (static LFSM subset).** Nominal 50 Hz.
  Clause 4.9.3 delegates the interface-protection thresholds to the
  DSO, so this profile pins no trip defaults: all sixteen UV/OV/UF/OF
  fields are mandatory, and an incomplete profile fails in one error
  naming every absent field. LFSM-O: `dbOF = 0.20 Hz`, `kOF = 0.05`,
  reference `FrozenPower` (`P_M`, the pre-disturbance output) for a
  non-synchronous generator and `RatedPower` (`P_max`) for storage.
  LFSM-U: `dbUF = 0.20 Hz`, `kUF = 0.05`, reference `RatedPower` for
  both. Enter-service [0.85, 1.10] pu, [49.5, 50.2] Hz, 60 s.
- **AS/NZS 4777.2:2020 + Amd 1:2021 + Amd 2:2024, Region A.** Nominal
  50 Hz. Voltage trips UV2 70/230 pu / 2 s, UV1 180/230 pu / 11 s, OV1
  265/230 pu / 2 s, OV2 275/230 pu / 0.2 s (Table 4.4). Single-stage
  frequency trips UF1 = UF2 47.0 Hz / 2 s and OF1 = OF2 52.0 Hz /
  0.2 s. The frequency-Watt curve is the standard's own (Table 4.5,
  clauses 4.5.3.2/4.5.3.3): f_LLCO 49.75, f_ULCO 50.25, f_Pmax 48.0,
  f_Pmin 52.0, f_stop-ch 49.0, f_transition 50.75 Hz. Generation ramps
  under-frequency from the pre-disturbance output toward `P_max` at
  `f_Pmax` and over-frequency toward zero at `f_Pmin`; storage
  interpolates a discharge the same way, curtails a charging pack to
  zero at `f_stop-ch`, curtails a discharging pack to zero at
  `f_transition`, and ramps the charge toward the configured charge
  floor at `f_Pmin`. A pack already charging preserves its charge rate
  through the discharge-curtailment stage, and the stage-2 ramp starts
  from that preserved rate so the curve is continuous at the
  transition. Enter-service [207/230, 253/230] pu, [47.5, 50.15] Hz,
  60 s. Amendment 3:2026 is a later table set and is deliberately not
  aliased to this profile.
- **IEC 61727:2004 (clauses 5.2 and 5.4).** Nominal 50 Hz, PV-only.
  Voltage trips UV2 0.50 pu / 0.1 s, UV1 0.85 pu / 2 s, OV1 1.10 pu /
  2 s, OV2 1.35 pu / 0.05 s. Single-stage frequency trips UF1 = UF2
  49.0 Hz / 0.2 s, OF1 = OF2 51.0 Hz / 0.2 s. The frequency-Watt
  function is disabled, so attaching the profile to an energy-storage
  inverter or supplying any `fw_*` override fails closed. Enter-service
  [0.85, 1.10] pu, [49.0, 51.0] Hz, 60 s (a modelling choice inside the
  clause's 20 s to 300 s reconnection window).
- **`custom`.** Every one of the twenty-six core fields (the nominal
  frequency, the sixteen interface-protection fields, the four
  frequency-Watt parameters and the five enter-service parameters) is
  mandatory, so a custom profile can never inherit a 50 Hz trip point
  from a 60 Hz default. `fw_of_ref` alone keeps a default
  (`RatedPower`).
- **IEEE 1547 categories I/II/III by name.** The named profiles resolve
  to the same tables as the legacy categories, so a `grid_code` spelling
  can replace `category` without changing the arithmetic; the legacy
  `category` serde shape (`{"category":"II"}`) is unchanged.

The technology is a property of the equipment, not the configuration:
the PV inverter is a non-synchronous generator and the battery and EV
inverters are energy-storage inverters. The profile resolves against
that technology once at `init()`, so the per-step response carries no
technology branch and no allocation. EN 50549-1 and custom storage apply
the Generic response to the EV's home charge leg as well as its export leg;
AS/NZS storage applies its charge curtailment at `f_stop-ch` and stage-2
ramp toward the negative deliverable charge bound. SOC headroom and the
charger's operator and heater allocation limits still govern. Away charging
stays on its own site's supply. IEEE profiles retain their export-only
charge-leg behavior, and non-synchronous or disabled profiles never govern
charging. The single-stage 50 Hz
profiles report the stage-1 label (`UF1`, `OF1`, and `UV1`/`OV1` for an
identical voltage pair) while the numeric codes stay the historical
`0..=9`; the deeper point's on-delay timer still fires first, and the
label is remapped to the stage-1 name when the two stages are identical.

The deferred dynamic-DER non-goals, stated so the boundary is explicit:
the 20 s hysteresis hold, the enter-service soft ramp-up (`es_ramp_s`, WGra
16.67 %/min), the rolling 10-minute mean over-voltage (258 V), UVRT /
OVRT, ROCOF, phase-jump immunity and anti-islanding are not modeled. None
is observable at the engine's timestep resolution, and each would be
untestable behaviour at that resolution rather than pinned physics. IEEE
1547 immediate reconnection remains bit-identical.

The open-loop response timing and the Category B Volt-VAR/Volt-Watt curves
are modeled across PV, Battery (including DC-coupled hybrid), and EV
inverters: a first-order lag whose response time is the standard's 90-percent
open-loop time (an explicit zero response time is the algebraically exact
QSTS mode), the Table 8 reactive droop with its per-technology nighttime
policy, and the Table 10 active-power ceiling composed with frequency-Watt
(see [equipment/pv.md](equipment/pv.md), [equipment/battery.md](equipment/battery.md),
and [equipment/ev.md](equipment/ev.md)).

## The DR release lands ahead of the solve, and the solve reads the thermostat's call

A GridEmergency shed on an ideal-path HVAC unit must release into a
metered recovery: the first post-curtailment step delivers the capacity
the solver-feedback solve computed for it (OCHRE HVAC.py:424 "h_desired
should be equal to self.delivered_heat"; EnergyPlus meters the DX coil's
PLR to the zone's computed load), never the unit's raw full duty.

Two defects in the release's timing produced the unmetered dump. The DR
duration's countdown lived in `update_control`, which the thermal
pipeline then invoked twice per step (once before the solver-feedback
phase, once after the control dispatch; Step 1c now calls
`prepare_control`, which HVAC classes override to be non-committing
while default-hook thermal equipment still delegates to
`update_control`), so the event burned twice its wall
time and the release landed on the second control pass - after the
solve, which read the still-forced-off mode and solved nothing; the
release step then ran the raw duty, which for the ideal path is the
full-duty arm's 1.0. The countdown now advances once per step, in
`step()` after the step's dispatch decision (at the step's end, or at
the ventilation's on/off decision ahead of its early returns): the
release lands on the next step's first control pass, ahead of the
solve, and the event sheds every step its window overlaps. The
step's own interval is the last one the timer consumes, so the step
that closes the event still dispatches under the event's level (a
partial shed's last step keeps its load fraction, not a mid-dispatch
revert). The rule is the same for every DR-capable equipment, not the
HVAC cores alone: the water heaters, the indirect tank and the tankless
heater also advanced the timer in `update_control` (twice per step from
the pipeline's two control passes, and a third time from their own
`step`'s re-run), and the ventilation advanced there twice per step
(its `step` does not re-run `update_control`); the water heaters
therefore burned three timesteps of the event per step and the
ventilation two. The battery and the EV (one control pass per step)
decremented before the step's dispatch, releasing one named step early.
All of them advance the timer in `step()` now. Measured on the
`cz6b_pv_battery_ev` fixture at 900 s (the event-release scenario):
the release step formerly delivered 14.06 MJ against a 3.48
MJ correction need plus 0.34 MJ of gains offset (2.5x the
computed-need bound; 4.05x the bare correction), driving the zone 25.63
to 20.09 C in one step, 4.35 C below the 24.44 C setpoint, then a
six-step rebound; the fixed release delivers 3.37 MJ (0.72x the
correction) and lands the zone from above with no rebound.

The duration is the steps the event covers, so the boundary is a
contract too: a zero-second event is legal (`duration_s` is validated to
a finite value of at least zero) and names no step, so it resolves to no
event at all and sheds nothing; the classes apply that boundary through
one resolver, `demand_response_command`. A duration that is not a whole
number of timesteps covers every step whose interval overlaps the
window, and a partial final overlap sheds the step in full: a 90 s event
at 60 s steps sheds the step it lands in and the step after (the
release's revert runs at the step's end, never mid-dispatch). A later
command supersedes a
running one: its level applies and the countdown restarts from its own
duration.

The solve's own gate read the step's dispatch mode. `update_control`
assigns it before the solver-feedback phase, and its forced-off branches
(a de-energized bus, a DR shed, an explicit Off) return before the
thermostat re-reads, so the solve saw Off while the thermostat's call
still stood. A control signal landing at the dispatch (a DR cancel, a
setpoint override) then flipped the second control pass back to Cooling,
and the step dispatched a call the solve never saw: the raw duty,
unmetered to the zone's need. The gate now reads the thermostat FSM's
latched call (`thermostat_fsm.mode`), which the forced-off branches leave
intact, so the solve runs for the call the dispatch may honor; the idle
mode a step publishes never reaches the read, because every control pass
re-derives the mode from the same latch.

A step whose solve the pipeline still starves (a thermal-setpoint
override lands with the control dispatch, after the solver-feedback
phase) falls back to full duty (1.0 for every speed mode; variable-speed
modes select their top stage, while discrete modes preserve staging
lockouts), unmetered to the zone's need, and the fallback is counted, not
silent: `ideal_capacity_unsolved_steps` in the equipment's health
counts and the run's health.

Alternative rejected: delivering nothing on an unsolved step. It is the
purer reading of the OCHRE contract, but the pipeline's setpoint timing
starves the override's first cooling step by construction, and
delivering nothing there collapses the delivery for the run (the
starved step publishes Standby, which starves the next solve): the
raw-duty fallback is load-bearing, and the honest form is the countdown
fix plus the count, not a delivery collapse.

## The island forms one step after the outage, and a DR shed does not reach it

Two rules complete the island's semantics
(`docs/cosim.md`, `docs/outage-behavior.md`):

The island's formation condition reads the previous step's utility
outage and the source availability (both end-of-previous-step state)
beside the step's own utility voltage. The outage signal's first step
is therefore a dead-bus step (every load force-offs at the control
level), and the island forms on the second step when an available
source holds the bus; a source that dies inside a formed island still
collapses it one step later (availability is end-of-previous-step
state, unchanged). The former resolution read the outage fresh and the
availability with a lag, so a battery-backed home islanded on the
outage step itself - no transfer detection delay - contradicting the
documented one-step lag. The restoration collapse is unchanged (a
formed island collapses on the restoration step; the interchange is the
meter's net flow again).

A demand-response shed is a grid-supporting curtailment: it scales the
battery's grid interchange (the dispatch limits, `clamp_power`). It is
neither the grid-forming capability that islands a home nor a limit on
the island's internal balance: `island_source_available` keys on
capability (grid-forming hardware, dischargeable energy above the floor,
the discharge derate) and drops the DR term, and while islanded the DR
fraction does not scale the island's internal dispatch, because during a
utility outage there is no interchange to curtail. The former rule let a
grid operator's DR event reach through the outage gate and remove the
only source serving the home: a full shed collapsed a formed island,
blacked out a battery-backed home for the event's duration while the
pack held usable charge, and re-formed the island at the event's end.

Reference: IEEE 1547-2018's separation of grid-supporting from
grid-forming functions (a curtailment command curtails grid support; the
islanding function is the transfer switch and the grid-forming inverter,
and its eligibility is capability, not dispatch); the island semantics
`docs/cosim.md` states ("a battery with usable charge" is an available
source; the islanding model is intentionally minimal, with the internal
imbalance surfaced as `island_unserved_w`/`island_excess_w`, never
enforced by load shedding). The alternative rejected: keeping the DR term
in the availability and accepting the collapse as correct shed behaviour
- the DR is a grid-connected control, and honoring it inside an outage
removes the home's resilience function exactly when the DR event and the
outage coincide, which is the resilience scenario the island exists for.
The EV keeps its delivered-export form of the same capability pattern
(its availability reads the previous step's delivered watts, so a
shed EV delivers nothing and no island forms on it); the event's
fraction scales the EV's islanded dispatch itself, the dispatch the
island runs on, because lifting it would keep a fully shed EV
delivering and the island alive through the event.

## The event dwell's coarse step carries its powered fraction

An event load's dwell shorter than the simulation step powers its fraction
of that step, not the whole step: the step's flows are the step's averages
(the whole-step allocation convention), so a 30 s dwell inside a 3600 s
step carries `P x 30/3600` watts and deposits `30 s x P` of energy,
exactly the dwell's own. A dwell longer than the step spans steps whole
and its tail step carries the remaining fraction. A wet appliance's cycle
crossing several phases within one step blends their energies
(`sum(phase_power x seconds_in_phase) / dt`). A forced Active mode owns
the whole step at its pinned phase's power: the command pins the mode and
the phase timer does not run under it.

The alternative rejected is all-or-nothing step occupancy (the step that
contains any of the dwell carries the full rated power): it overstates the
event's energy by `dt/dwell` (120x for a 30 s dwell at 3600 s), and read
off the power channel's rising edges it merged clustered starts - two
starts in consecutive steps are one run of two powered steps - which read
as a start-rate drift of -11 percent at 900 s and -47 percent at 3600 s
(407 measured starts against the closed form's 458, 191 against 360,
seed-independent). With the duty semantics the start rate's
resolution-invariant observable is the integrated duty divided by the
per-start energy: the number of successful draws, whose closed form
(`p_step = 1 - (1 - p_hour)^(dt/h)`, the renewal count `N x p_step`) the
rate pins hold at 60, 300, 900 and 3600 s; the rising edges are pinned
separately as the run structure the Bernoulli draw sequence predicts.

The start probability's own normalization (the per-hour basis compounded
to the step) is unchanged, as is the draw sequence: the duty changes the
power a short dwell carries within its step, nothing else. The replayed
event path (a schedule kW series) is untouched: its occupancy is whole
steps by construction.

Hand-computed reference: a 1000 W load with a 30 s dwell at 3600 s steps
carries 8 1/3 W for the step containing its start (energy 30 000 W·s, the
dwell's exact energy); at 60 s steps a 90 s dwell carries 1000 W for its
first step and 500 W for its second (the 30 s tail over the step's 60 s),
the energy 60 s x 1000 W + 60 s x 500 W = 90 000 W·s, again exact.

## The scheduled mechanical-ventilation flow is a runtime schedule input

The thermal solver's forced ventilation flow was a build-time constant
(`ventilation_flow_m3_s`, or a per-zone entry in
`MechanicalVentilationParams::zone_flow_m3_s`), so no fixture could
express an hour-resolved fan - ASHRAE 140's night-ventilation cases
(650/950) operate a 1703.16 standard m3/h fan (5.2.2.1.5.2.a) ON from
1800 to 0700 and OFF from 0700 to 1800 (5.2.2.1.5.2.b), and a constant
stand-in at that rate or a rate between the windows models a different
case.

The surface: the synthetic fixture's `[ventilation] flow_schedule_m3_s`
table carries 24 hourly fan rates in m3/s (index h is the hour
[h:00, h+1:00), the step-start convention the 640 fixture's
`heating_schedule_c` uses). The schedule build expands the table to
per-step values - each step reads the value of the hour its start time
falls in, the same zero-order hold the event-load columns and the
environment's schedule-row addressing follow - and the thermal solver's
configuration reads the column's value from the schedule payload every
step (`MechanicalVentilationParams::flow_schedule_col`). The schedule is
the flow's most specific input: it replaces the constants on the indoor
zone; the constants remain the default when no column is declared. The
fan's mass flow is the volumetric rate times the step's own outdoor
density at the station pressure, so the altitude correction Table 5-160
asks of sea-level-fixed programs is inherent and the adjusted rate does
not apply. Waste heat from the fan is zero (5.2.2.1.5.2.b): the surface
carries no fan power.

The cases' thermostat gating rides the setpoint profiles the profiles
already ride: `cooling_schedule_c` joins `heating_schedule_c` in the
synthetic `[setpoints]` table, and a profile hour may carry the engine's
disabled setpoint (`HEATING_DISABLED_SETPOINT_C` /
`COOLING_DISABLED_SETPOINT_C`) to declare that side off for the hour.
The disabled value is the value the thermostat's own schedule-override
path installs for a disabled side (`no_space_heating` /
`no_space_cooling`), so the setpoint plausibility checks (the resolve's
profile check and the FSM's init band) admit each side's own disabled
value outside the [5, 40] degree C band: they are declared off-states,
not misread temperatures, and every other out-of-band value keeps
failing (the other side's sentinel included, since a heating setpoint of
+999 degrees C drives heating at every hour rather than off).
The zone's start-hour initialization treats a disabled hour as the
side's absence (a zone initialized at -999 degrees C is the off-state
leaking into the initial condition, not a comfort start).

The alternative rejected: expressing the night ventilation as a constant
fan with an on-window multiplier, or gating the cooling with a high
plausible setpoint (the zone temperatures the free-float cases reach
exceed any sentinel inside the band on some hour of some year). The
first models a different case; the second expresses the off-state as a
temperature the case does not declare and silently changes behaviour
when a case's zone exceeds it.

The combination mode: ASHRAE 140 Section 7.2.2.1.5 specifies the fan flow
"in addition to specified infiltration", so the fixture's
`[ventilation] combination = "additive"` selects
`ScheduledVentilationCombination::Additive`: the unbalanced airflow term is
`(q_inf + q_nat) + q_forced` (0.4731 + 0.0180 = 0.4911 m3/s for Cases 650
and 950, 3.73 percent above the quadrature `sqrt(0.0180^2 + 0.4731^2) =
0.47344 m3/s`). The field is optional and defaults to
`ScheduledVentilationCombination::Quadrature`, the OCHRE Pythagorean
combination every fixture without the key keeps bitwise. The combination is
separate from `MechanicalVentilationParams::balanced`, which owns ERV/HRV
recovery balance: a balanced system always uses the recovery form
`(q_inf + q_nat) + q_forced * (1 - recovery)`, whatever the combination
field says. Under `Additive` the component flows stay unscaled, so
`h_infiltration_w_k + h_natural_w_k + h_forced_sensible_w_k` still equals
`h_inf_w_k`.

Source: ANSI/ASHRAE 140-2017 (as amended) Sections 5.2.2.1.5.1.1,
5.2.2.1.5.2 and Table 5-160, and Section 7.2.2.1.5's additive night
ventilation combination; `docs/thermal-envelope-solver.md`.

## The envelope's RC split resolves every layer at three sub-layers per diurnal penetration depth

The envelope discretization's split rule (`split_layer_count`,
`crates/hares-envelope/src/boundary_rc.rs`) turns each material layer into
n sub-layer RC nodes, each holding its capacitance at the sub-layer's
center with half its resistance wired to each side (the node-centered
finite-volume scheme; steady-state R and total capacitance are exact for
any n). The rule formerly qualified layers on material class (density
above 100 kg/m³ and conductivity above 0.1 W/(m·K)) and resolved at two
sub-layers per penetration depth (sub-layer thickness δ_p/2, δ_p =
√(αP/π) the 1/e diurnal penetration depth). Both halves under-resolved
thick insulation: the BESTEST 900 floor slab's 1.007 m insulation layer
(ρ=12, k=0.04) never split at all - one lumped node for a layer three
penetration depths deep - and the ISO 13786 transfer-matrix witness
(`crates/hares-envelope/tests/iso13786_periodic_response.rs`) measured the
consequence: the slab's transmitted diurnal wave halved (decrement factor
0.134 against the analytic 0.261) with the phase 3.6 h early and storage
at −2 percent. The lumped chain's dispersion error is the resolution's
governing budget: the discrete propagation constant errs by (γΔ)²/24
(first order of the arccosh expansion of 1 + (γΔ)²/2, γ = (1+i)/δ_p the
exact diurnal propagation constant, Δ the sub-layer thickness), so a
layer N penetration depths deep carried by m sub-layers per depth
transmits its wave with amplitude and phase error ≈ N/(12m²). Two per
depth leaves 6 percent over three depths (measured −5.8 percent on the
witness with the gates removed); three per depth bounds it near 3
percent (measured −3.5 percent on the decrement factor, −0.10 h on the
lag, −2.0 percent on the areal heat capacity).

The fix: the diffusion-length criterion applies to every layer - n =
ceil(3·thickness/δ_p), no material-class gate (a layer thin relative to
δ_p/3 already returns one node, so thin insulation, sheathings and air
gaps are untouched; the walls' own counts only rise where the layer is
genuinely thick against its own diffusion length). The ISO witness's
floor assertions moved from the drift lock (0.1343/8.73 h) to the
analytic values in the same 5 percent tolerance class the 900 wall's
pins use, and the 900 wall's own residuals improved (its concrete
resolves 2 → 3 nodes: decrement −3.9 to −1.9 percent).

Alternative rejected: keeping two sub-layers per depth and lifting the
MIN_CAPACITANCE_J_K floor instead. Four sub-layers per depth drives the
R25 slab's sub-node capacitance to 781 J/K, under the 1000 J/K floor,
and the floor then lifts every sub-node's capacitance: the measured
transmitted wave moved BACKWARD (0.192, lag +1.6 h) - inflated storage
attenuates the wave. Raising the floor's threshold to admit finer
discretizations would un-guard the precomputed path's zero-capacitance
merges for no accuracy gain: three per depth keeps every witness
sub-node above the floor and inside the tolerances.

Reference: ISO 13786:2007 §6.2 (the transfer-matrix method the witness
implements); Incropera & DeWitt §5.8 (the penetration depth); the
measured residuals in the witness's tolerance comments and the BESTEST
drift-lock re-measurement of 2026-11-01 (the resolved floor buffers the
zone: 600 heating −2.1 percent, cooling −1.6 percent, 640 heating energy
−3.2 percent, 600FF peak −1.3 K, 900FF min +0.06 K; the committed golden
fixtures are bitwise unchanged - their homes route the envelope LUT and
the then-current slab F-factor path, neither of which the split rule touches).

## The envelope's resolved layer chains condense to five-node band-limited ladders

The RC split rule's resolution (three sub-layers per diurnal penetration
depth) took the synthetic path's state count from 6 to 91 per assembly and
the episode benches with it (+74 to +116 percent). The reclamation is a
model reduction on the assembled chain: a material layer resolving more
than five sub-layer nodes (`MAX_RESOLVED_SUBNODES`,
`crates/hares-envelope/src/boundary_rc.rs`) condenses to a five-node
ladder (six resistances, five capacitances) that holds the layer's series
resistance and total capacitance exactly and reproduces the layer's own
ISO 13786 propagator response at the diurnal period - the periodic
transmittance phasor (the decrement factor and the lag it defines) and
the areal heat capacity - to the fit's residual, recorded per reduced layer
chain in
`EnvelopeDiagnostics::reduction_fit_exceedance_count` past a 2 percent
bound. The fit is a damped Gauss-Newton over the ladder's R/C splits,
each split through a softmax so the two exact sums hold by construction,
started from the even placement with deterministic perturbation restarts.
Layers at five or fewer sub-layer nodes are untouched bit for bit, and
the reduction does not apply to a same-zone boundary's kept chain (a
dead-end fin with an adiabatic cut surface is not a two-faced layer; the
propagator's form does not describe it).

Why five: the cap is the measured reach boundary of the pinned
constructions' deepest layer, the R25 slab's 1.007 m insulation (3.05
penetration depths). A brute reach study over each ladder family (tens of
thousands of splits, then bounded local refinement) measured the family's
closest approach to the layer's own propagator response: five nodes
reproduce it to 1.3 percent on the transmittance magnitude (the phase to
0.05 h, the areal capacity to 0.04 percent) and reproduce the 10-node
chain's response exactly (the magnitude and the phase both under 1e-9),
where four nodes miss the witness's lag budget (0.22 h against the 0.2 h
class), and below that the family is not inside the witness's class at
all (the lag residual 0.71 h at three, 1.83 h at two, against the 0.2 h
budget the chain's own -3.5 percent decrement residual leaves of the ±5
percent class). The 900 wall's
concrete (one penetration depth) reproduces at two nodes to 0.3 percent
but sits below the cap anyway (three sub-layer nodes), so the witness's
600 and 900 wall pins hold bit for bit; only the R25 slab's floor
condenses, and its witness residuals improve from the chain's own
dispersion (-3.5 percent decrement) to the reduced form's (-2.1 percent).

The alternatives, measured and rejected:
- Two nodes per layer (the dispatch sketch): the reach study's own
  baseline. The R25 slab's insulation misses the witness's lag budget by
  an order of magnitude (1.8 h against 0.2 h); the synthetic face's
  4.8-penetration-depth layer misses the ±5 percent class entirely (the
  best two-node form reaches only -44 percent on the transmitted wave's
  amplitude, +5.1 h on the lag). No free-parameter count in a 2-node
  family (5 parameters) reaches a deep layer's response: the family's
  transfer function has two real poles, the layer's has fifteen.
- Matching the reduced ladder to the assembled chain's response instead
  of the analytic propagator: works (the chain is one more rational
  response the family can target) but pins the reduction to the chain's
  own dispersion residuals; matching the propagator carries the ISO
  class's full budget and improves the witness.
- Whole-boundary reduction (one ladder per boundary, not per layer):
  the same reach wall - a boundary's composite response is at least as
  high-order as its deepest layer's - and it loses the per-layer
  composition the same-zone zero-flux cut and the surface-node wiring
  read back.
- Krylov or balanced truncation of the assembled state matrix: exact in
  the reduced coordinates, but the projected state is no longer a vector
  of node temperatures; the solver, the diagnostics and the observe path
  read nodes by ID (the surface nodes, the zone airs), so projection is
  state-space surgery the codebase's structure resists.
- Depth-graded caps (reducing only thin layers, keeping deep ones
  resolved): holds every pin but reclaims nothing - the synthetic path's
  bench cost is exactly its 4.8-penetration-depth faces, and the same
  dispersion scaling (three nodes per penetration depth) that makes them
  expensive is what makes them accurate. The ISO tolerance and the state
  count are one scaling law at the model level; the ladder's per-layer
  fit is what breaks it (five nodes carry the exact diurnal response of
  a layer the chain needed ten nodes to resolve to 3.5 percent).

State counts: the default synthetic building's six material faces
resolve 15 sub-layer nodes each and condense to 5 ladder nodes each:
91 states to 31 (the checkpoint's `envelope_state` vector and the
per-dwelling model storage with it). The precomputed LUT path, the
fallback-R path and the solve loop are untouched.

The fit's target is the single diurnal frequency the ISO 13786
characteristics are defined at; the model's contract is the annual to
diurnal band, not the broadband chain. Measured on the 900 floor's
reduced layer, the transmittance phasor residual is 3.7 percent at a
period three times the diurnal (1.8 percent on the magnitude, 0.41 h on
the lag) and 0.04 percent at the annual period, and the assembled
boundary holds the 5 percent witness class at the 3-day harmonic
(`engine_periodic_response_matches_iso_13786`'s second-frequency arm).
The 8-hour harmonic measures 40 percent on the reduced layer (the
unreduced chain itself measures 12.6 percent there), so the shorter
periods are outside the model's contract and carry the chain's own
diurnal dispersion.

The five-node reach was measured on the R25 slab's 3.05 penetration
depths. A layer deeper than that lies outside the family's reach: the
default synthetic building's six faces resolve 4.8 penetration depths,
and their five-node fits carry a 24 percent diurnal transmittance phasor
residual (0.94 h on the lag), past the 2 percent bound. The assembly
keeps the fit and counts it in
`EnvelopeDiagnostics::reduction_fit_exceedance_count` (six per
auto-generated default building), pinned by
`reduction_counts_a_fit_past_the_residual_bound`; a fit inside the bound
stays uncounted (`reduction_does_not_count_a_fit_inside_the_bound`). The
alternatives were measured: keeping the 15-node chains for layers past
the reach forfeits the row's reclamation, and a depth-graded node count
would need nine nodes for this face (its best fits at six, seven, eight
and nine nodes measure 14, 7.2, 3.0 and 0.36 percent), carrying 55
states for the default building. The row's budget is five nodes; the
counter is its record, so the accuracy cost is counted rather than
hidden.

## A same-zone boundary is one adiabatic zero-flux fin subdivided at the ISO diurnal scale

A same-zone (party or interior) boundary has no exterior face: both sides
sit in the same zone, and EnergyPlus models such a surface as `Adiabatic`,
`T_so(t) = T_si(t)` (`HeatBalanceSurfaceManager.cc`). The boundary is
therefore a dead-end thermal-mass fin the zone couples to through its
inside face, not a two-faced layer. The treatment has three parts, all in
`crates/hares-envelope/src/boundary_rc.rs` and shared by the material
path, the precomputed LUT path, and `crates/hares-core/src/resolved.rs`
(the envelope read-back).

The cut. `cut_same_zone_fin` plans the EnergyPlus zero-flux plane. Under
a uniform ramp the adiabatic surface's exact inside-face effective
capacitance is `C_eff = sum_i C_i (R_before_i + R_i/2) / R_tot`,
`R_before_i` the resistance exterior to layer `i`. The planner keeps the
layers from the interior face out to the plane `x*` where the kept
capacitance equals `C_eff`, scaling both `R` and `C` of the cut layer by
its kept fraction (the proportional `splitR`). Cutting there reproduces
the adiabatic surface's DC effective capacitance exactly while leaving
the interior resistance intact. A stack symmetric to the bit takes the
exact half cut (even `n` keeps the interior `n/2` layers whole, odd `n`
keeps the middle layer's interior half); an asymmetric stack scans from
the interior face and cuts at the interior-most plane on a
zero-capacitance plateau, so no `0/0` enters the fraction, and a cut
within `1e-12` of an interface omits the zero-thickness sliver. A stack
with no capacitance returns an empty plan (no fin to keep); a non-finite
or negative layer, or a stack with zero resistance but positive
capacitance, is a typed `HaresError` (the plane is underdetermined). The
cut runs before subdivision on both build paths.

The subdivision. `split_rc_layer_count` resolves each kept layer into
`n = max(1, ceil(3 * sqrt(omega * r * c / 2)))` equal sub-layers, the
same ISO 13786 diurnal criterion `split_layer_count` already used for
every two-faced material layer (three sub-layers per diurnal penetration
depth). The precomputed path converts the LUT's kJ to J before the call
and scales the cut layer's `(r, c)` by its kept fraction; the material
path scales the cut layer's thickness by its kept fraction before
`split_layer_count`. Both paths call the same planner and the same rule,
so a material layer and its precomputed row resolve identically.

The result. `BoundaryDiagnostic.r_total_m2_k_w` reports the physical
kept-fin series resistance plus the interior film, so
`crates/hares-core/src/resolved.rs` reads
`r_effective_m2k_w = diagnostic.r_total_m2_k_w` uniformly for
exterior-facing and same-zone boundaries (the `div_ceil(2)` slice and the
separate `same_zone_fin_chain` formula are deleted). The node-centered
chain omits the cut surface's opening half-resistor, so the read-back
reports the fin's exact series while the network dynamics are the
finite-volume discretisation from the plane.

Accuracy. The DC cut is exact by construction
(`same_zone_cut_keeps_the_exact_adiabatic_effective_capacitance`). Under
the 24-hour harmonic the assembled network holds the exact full-stack
`Adiabatic` response across all ten `Adjacent*` constructions plus
`Indoor Furniture` and `Interior Wall`
(`same_zone_diurnal_response_matches_the_full_adiabatic_stack`): the
`kappa_24h` amplitude is within 0.8 percent with film and 1.52 percent
bare, and the phase within 1.0 degree with film and 1.5 degrees bare.
`Indoor Furniture` resolves at 4 nodes and `Interior Wall` at 2, the ISO
rule's counts. The subdivision also matches the already-cut continuous
fin directly (`same_zone_diurnal_subdivision_matches_the_continuous_cut_fin`).

Party-wall subsurfaces. A `<Door>` or `<Window>` attached to a same-zone
adiabatic party wall is omitted from the parsed boundaries and attachments
(`crates/hares-input/src/hpxml/building.rs`), following EnergyPlus's
prohibition (`SurfaceGeometry.cc:5246`, `:5661`), OpenStudio-HPXML
v1.12.0's `delete_adiabatic_subsurfaces()` (`measure.rb:395`,
`hpxml.rb:1995-2008`) and OCHRE's post-wall skip
(`ochre/utils/hpxml.py:109-133`). The parent wall keeps its gross area;
door area subtraction reads one source of truth (the kept door
attachments). A standalone explicit same-zone door without
`AttachedToWall` still resolves to the `Door` construction. See
DIVERGENCES D-033.

Alternatives rejected. Keeping the former `ceil(n/2)` layer-count slice
(or the separate `same_zone_fin_chain` formula) is the bug this replaces:
it splits no resistance on an odd layer and subdivides no precomputed
layer, measuring up to -71.2 percent effective capacitance on `Adjacent
Floor`, -30.1 percent on `Adjacent Ceiling`, +51.6 percent DC / +39.4
percent diurnal on `Adjacent Attic Wall`, -21.9 percent on `Adjacent
Wall / CMU`, and -47.6 percent with film / -51.1 percent bare on `Indoor
Furniture`. Halving by layer count instead of locating the zero-flux
plane misplaces the plane whenever the stack is asymmetric; the weighted
`C_eff` scan is the exact rule. Subdividing before cutting would split a
layer the cut then partially discards.

Reference: EnergyPlus `Adiabatic` (`HeatBalanceSurfaceManager.cc`), ISO
13786:2007 §6.2 (the diurnal penetration depth and the transfer-matrix
characteristics the tests measure), and the reference tools'
adiabatic-subsurface removal above.

## The ideal controller enforces both bounds of a non-degenerate comfort band

The ideal-capacity HVAC's per-step target is resolved against both bounds of a
non-degenerate comfort band. `IdealHvac::ideal_band_targets` advertises the
heating and cooling bounds while the band is armed, and `SolverFeedbackActor`
solves the heating bound first; when that solve is not positive it solves the
cooling bound through the cached shared prefix and Woodbury factorization and
delivers the cooling capacity only when the uncontrolled step would cross it.
An in-band step that crosses neither bound resolves to zero delivery on the
heating bound, so the band's freedom to float is preserved. A degenerate band
(the standard's "20,20 bang-bang" clamp, Case 195) has no outside direction,
so the signed solve delivers both ways, heating when the envelope loses and
cooling when it gains.

The earlier form targeted only the heating bound from strictly inside the
band and relied on a sign filter, later with a 1e-9 C slack at the cooling
edge, to discard the cooling-bound solve. The strict pre-step gate produced a
two-step limit cycle on BESTEST 600 (the zone oscillating 20.0 to below 13 C
with heating on every other hour), an annual mean 3-4 K under the declared
setpoints, and heating loads 18-25 percent under the ASHRAE 140 band floors.
The single-target form still left a mid-band step that crossed the cooling
bound uncooled until the next step. Resolving both bounds in one step keeps
the landing inclusive without the slack and without dropping either crossing.

`IdealHvac` delivers the signed capacity of the resolved bound while its
cached target is armed and delivers zero when the target is cleared by
forced-off, outage, unavailable-period, or control-error paths. The reported
operating mode follows the signed delivery when nonzero, so a hysteresis-held
opposite FSM mode cannot publish cooling under a heating mode. Dynamic-ducted
heating holds off a step whose duct moisture exchange makes net delivered
thermal nonpositive rather than publishing a negative heating output and
negative equivalent-battery capacity.

Reference: EnergyPlus Engineering Reference, "Zone HVAC Ideal Loads Air
System"; ASHRAE 140-2017 §5.2.3.1.2 (Case 195's "20,20 bang-bang" thermostat)
and §5.2.3.16 (Case 395's "20,27" deadband).

## The synthetic fixture's declared setpoint pair reaches the thermostat
## verbatim

The HPXML residential setpoint reconciliation previously re-centred
every pair whose cooling-minus-heating gap was below `2 * hysteresis`
(the default 2.0 °C), including the synthetic fixtures'. ASHRAE 140's
in-depth Case 195 declares the "20,20 bang-bang" as the case definition
itself; the reconciliation rewrote it to 19/21, the zone then floated
19-21 instead of clamping at 20, and the pinned band targeted a
different thermostat than the standard's. The resolver now changes only
a strictly inverted pair, moving both axes to its exact midpoint.
Equipment initialization enforces the analytical
`min_setpoint_gap_c()` or an explicit configured `deadband_c`, so the
fixture's declared `deadband_c = 0.0` keeps its equal pair valid and
untouched. The alternative rejected remains a synthetic-path bypass
flag: the general input and equipment rules preserve the declared pair
without one. The general rule is recorded below under "The thermostat's
minimum setpoint gap is analytical, and strictly inverted HPXML pairs
reconcile to the midpoint".

## The frozen interior horizontal film keys on the tilt's geometry

The frozen interior convection's enhanced/reduced branches (the ASHRAE
Simple table's 4.040/0.948 horizontal, 3.870/2.281 tilted) were taken
from the interpolated typical zone temperatures' above/below comparison.
EnergyPlus's per-step form evaluates
`(T_zone − T_surface) · cos(tilt_outward) > 0` (ConvectionCoefficients.cc
`CalcASHRAESimpleIntConvCoeff`; surface tilts are with respect to the
OUTWARD normal): the comparison that decides the branch is the ZONE AIR
against the SURFACE, not the two air sides against each other. The
temperature-based proxy answered a different question and froze the
roof-class ceiling in the summer regime (the reduced 0.948, the hot
ceiling above cooler air) where the correlation's winter branch is the
enhanced 4.040: the cold ceiling above the zone's warm air drives the
strong coefficient. The floor-class froze in the enhanced where the
physics is the reduced stable stratification, winter and summer alike.
The frozen rule now evaluates the sign of the tilt factor alone: a
roof-class surface (the outward normal up) freezes the enhanced value,
a floor-class (the outward normal down) the reduced one. The roof-class
choice is the winter regime the comparative cases verify (the summer
per-step form runs reduced; the frozen model's compromise is the
registered D-031's). The synthetic ground face now carries no
convective exterior film (the ground is a fixed-temperature node in
solid contact; the engine's own slab path and the ASHRAE reference
tables carry the same zero). Measured on the BESTEST family: the
ceiling's film resistance 1.0549 → 0.2475 m²·K/W moves 600 heating
3027.1 → 3962.5 (the band floor 3993), 600FF peak 73.02 → 70.35 (the
ceiling 68.4), 900FF min 3.33 → 2.49 (the ceiling 2.2): every
free-float and conditioned metric toward its band. The tilt the frozen rule reads is the boundary's OUTWARD normal, and
an HPXML Floor element's comes from its `FloorOrCeiling` field: a floor
(the interior zone's floor over a garage, crawlspace, or another unit)
faces down (180 degrees, the reduced branch); a ceiling (the attic
floor above the zone) faces up (0, the enhanced one). The element's
`tilt_deg` carries that outward tilt, so both the film and the
interior beam distribution (which gives a floor `sin(altitude)` of the
direct beam and a ceiling none) read the face the zone actually sees.
Collapsing both to the ceiling's 0 froze the enhanced value on every
floor, the regime the warm side above the face never takes, and
deposited no direct beam on floors. Measured on the resstock
single-family parity fixture (`resstock_bldg0112631_24h`, the
crawlspace and garage floors): the zone temperature MAE against OCHRE
moves 0.616 to 0.310 C. The alternatives rejected: re-keying only the
film call on `FloorOrCeiling` (the solar path's geometry would stay
wrong) and keeping the temperature-keyed branch, which flipped a
garage floor's film with the garage's temperature and put the reduced
branch on it only in winter.

Production runs the unified two-sided StarMesh Schur/Norton TARP
projection described in D-031 and `docs/thermal-envelope-solver.md`: every
conditioned interior RC surface reconstructs its surface temperature from the
floating-surface Schur map and applies the EnergyPlus detailed interior TARP
coefficient for both signs of the surface-air difference. The ASHRAE Simple
film remains the A-matrix linearization baseline; the retired per-step
diagnostic form and OCHRE's clamped-delta frozen form remain recorded in
D-031.

## The scheduled ventilation flow's conductance joins the discretized RC model

A fixture declaring `[ventilation] flow_schedule_m3_s` (the BESTEST 650/950
night-purge fan, and any synthetic configuration with a scheduled fan) gets,
for each distinct non-zero rate in the schedule's table, a discretized model
variant whose continuous matrices carry that rate's sensible conductance on
the indoor zone's air row (and its outdoor driving column) before the
zero-order-hold discretization. The step selects the variant by exact bit
match with the schedule's per-step read; the per-step full-column Woodbury
airflow coupling keeps only the residual (the recovery offset, the operating
density's ratio, and the infiltration and natural-ventilation shares). The
constants' ventilation
path (no declared schedule column) keeps the same split: its whole
conductance rides the per-step coupling as before, now through the
full-column Woodbury operator rather than the legacy diagonal blend.
Every variant is discretized at the recovery-independent unrecovered
operating-density conductance, so construction, live recovery updates, and
snapshot restore all share the same variant matrices. Recovery effectiveness
(`-eta * g_vent`) rides the full-column Woodbury coupling: a live ventilation
recovery or balance change (live fan roster update or per-step HRV
bypass/defrost effectiveness) updates the affected couplings in place from
the retained airflow density without re-discretizing the variants or
replacing the live thermal or ground-domain state. The thermal snapshot
carries the live roster's shared balance and direction as well as its flows
and recovery efficiencies, so restoring after a live roster change resumes
the written configuration rather than the rebuilding solver's defaults. For
the thermal state the combination mode (`ScheduledVentilationCombination::Additive`
or the default quadrature) enters through `h_inf_w_k`: the coupling subtracts
the variant's baked fan conductance from it, so the additive total is carried
as the variant plus the residual with no double-counting, and the component
conductances still partition it.

The form the variant replaces: the fan's conductance rode only the zone
air row's post-step diagonal (`x_next[zone] = ((N·x + B_eff·u)[zone] +
h·b_eff·T_out) / (1 + h·b_eff)`), which lands the zone air node on the
correct quasi-steady blend but leaves every surface row's within-step
dynamics integrating against a fan-free air node. Inside the step the air
node equilibrates with the surfaces, the air+surface pair's heat is
conserved, and the mass cannot discharge: the zone row's damping acts after
the dynamics, not during them. On BESTEST 950 the concrete walls ended every
purged night at the temperature they would hold without the fan (~30 C
surfaces at 07:00 with the zone air purged to 19-23 C), the annual cooling
ran 1765.8 kWh against the ASHRAE 140-2023 Annex B8 band [586, 707] (2.50x
the ceiling), and the purge removed 27 percent of Case 900's cooling where
the reference range removes about 75 percent. The coupling's loss is proven
by the timestep sweep the diagnosis ran: the annual cooling gave 1765.8 at
the 3600 s step, 1247.8 at 900 s, 923.2 at 300 s, converging toward the
band as the within-step coupling recovered, because at finer steps the
fan-free pair's conservation holds for less time per hour.

The source: ASHRAE 140's zone heat balance puts the ventilation term
(`m·cp·(T_out − T_zone)`) in the air node's balance simultaneously with the
interior film conductances, so the surfaces discharge into fan-pinned air
continuously; the exact ZOH of that linear coupling is what the variant
discretizes. OCHRE's `linearize_infiltration` mode
(`Envelope.py add_infiltration_resistances`) puts the same linearized
infiltration and ventilation conductance into its RC network as an
EXT-to-zone resistor. The alternative rejected: sub-stepping the coupled
step (the 300 s sweep number is still 923.2, above the ceiling, and the cost
lands on every purged step). Measured at the 3600 s step on the Denver
TMY3 fixture year: 950 cooling 1765.8 → 648.1 kWh (in band, the band
midpoint's neighbourhood), 650 cooling 4860.4 → 4515.3 kWh (in band), every
no-ventilation case bit-identical (the variant path is reachable only
through a declared schedule column).

## Infiltration coupling spreads over the full input column

The per-step infiltration heat transfer is `h_inf * (T_forcing - T_zone)`
injected at the zone-air node. The zone-air row uses the semi-implicit
diagonal form (`x_zone = (rhs + d * T_forcing) / (1 + d)`, `d = h_inf *
B_eff[zone, input]`), while every other coupled state row receives the
explicit zero-damping coupling forcing `h_inf * B_eff[k, input] * (T_forcing
- x_zone_old)`. The fixed point therefore injects the heat through the full
`B_eff` input column (the exact discrete response of a constant input over
the step), so the steady-state heat balance is exact for any timestep. Multiple
zones may each carry infiltration: their diagonal entries aggregate before the
row division, preserving the same full-column fixed-point balance alongside
the zero-at-fixed-point skin relaxation. The input-column forcing
entries are part of the coupling tuple stream as `(row, 0.0, forcing)`; the
checkpoint snapshot validator accepts a zero coefficient when the forcing
itself is bounded (`|forcing| <= 1e4 K`, the state-temperature forcing bound).

Why: the former diagonal-only entry used only `d = h_inf * B_ii`, which
injects `h_inf * (T_forcing - T_zone) * B_ii * e_i` instead of the continuous
heat through the whole input column. For a small-capacitance attic the omitted
column shares biased the steady state by `O(dt)`: against the independent
EnergyPlus/ASHRAE attic balance at `54.457429 C`, the solver read `54.990670
C` at 600 s (`+0.533 K`) and `55.890784 C` at 3600 s (`+1.433 K`), a `0.900 K`
timestep spread. With the input-column spread the same balance reads
`54.4574295 C` at 600 s and `54.4574296 C` at 3600 s (spread `6.3e-9 K`),
and the independent balance stays exact at the production 1-minute step.
The same correction is pinned in `crates/hares-envelope/tests/
multi_zone_coupling.rs` (`attic_infiltration_balance_is_timestep_independent`
and `multi_zone_infiltration_balance_is_timestep_independent`).
The scheduled ventilation variants already fold their fan conductance into the
continuous matrices before discretization; their residual infiltration and
natural-ventilation share is now spread the same way.

Alternatives rejected: an exact rank-1 implicit input-column solve (Woodbury
update over every coupled step and the ideal-capacity solve, changing the
coupling tuple contract and snapshot representation) and sub-stepping for
large timesteps (same accuracy gain is available in the ZOH column without
paying per-substep cost). The eliminated-skin damping (`rad_frac > 0`) stays
a diagonal zero-at-fixed-point relaxation because it has no steady-state heat
source; the legacy linearised `rad_frac == 0` branch still uses the
diagonal-only form and is recorded as an open limitation (spreading it
pushed the six-surface paired benchmark above the 1.20 release ceiling).

Measured direction: the corrected infiltration heat raises heating loads and
lowers cooling loads in the BESTEST cases with infiltration (600 heating
4050.4 to 4862.9 kWh and cooling 6027.4 to 5712.6; 640 heating energy 2534.8
to 3104.3; 650 cooling 5031.1 to 4873.3, now in band; 900 heating 1222.5 to
1937.7 and cooling 2840.0 to 2391.5; 600FF peak 74.97 to 72.52 and min -12.79
to -13.70 C; 900FF peak 48.01 to 45.67, now in band, and min 2.765 to -0.267
C; 920 heating 3031.4 to 4001.1; 950 cooling 776.9 to 784.7). The 195/395
windowless controls have zero infiltration and are untouched by the
infiltration spread itself, while the inclusive 90.001 degree windward
boundary and skin-damping threshold moved 195 heating 3806.0 to 3806.9 kWh
and 395 heating 4519.9 to 4521.7 kWh. All 12 golden manifests were
re-captured; exact movements are in the `docs/python.md` Numeric changes
ledger and `docs/alignment/DIVERGENCES.md` D-064.

## The price pipeline's precedence: an applied price wins over the tariff feed for its step

A dwelling's price for a step resolves from two sources: the tariff
evaluator attached with `Dwelling::set_tariff` (the background feed, a
deterministic function of the clock) and an explicitly applied price
signal (`Dwelling::set_price_signal` and the per-field
`Dwelling::update_price_signal`, reached by the fleet's broadcasts and
the HELICS `grid/price`, `grid/export_price` and `grid/ghg_intensity`
topics). The rule: the explicitly applied price is
the operator's hand and wins for the one step it was applied on; the
tariff's signal governs every step no explicit price was applied on. The
machinery is an applied-price marker on the dwelling, set by every
application and consumed by the step that follows it, so an application
overrides exactly the step it landed on and the tariff resumes on the
next.

The alternative rejected: the tariff always governs (the pre-fix
behavior), which silently discarded every applied price on a
tariff-attached run: the environment view every consumer reads was
overwritten from the evaluator each step, so a co-simulation's price
topic and a scenario script's price events had no effect on the bill or
the controllers while the run reported the channel valid. The other
alternative, a typed refusal when both sources are present, is wrong for
the co-simulation's shape: a tariff and a live price topic are the
normal configuration, and the topic's updates are intermittent, so the
two sources must compose per step, not exclude each other.

The tariff evaluator feeds the import and export prices; it has no
carbon-intensity source. The stored GHG intensity therefore carries
across a tariff step unchanged, the same persistence the no-tariff arm
gives it: the environment view is recomputed each step, and the tariff
arm reads the intensity from the stored signal rather than from the view
it just reset (which published `None` from the first tariff step on and
undid the per-field update one step after its application).

## The outdoor-air economizer: the dry-bulb changeover, the damper's two positions and the credited DX stage load

The outdoor-air economizer declares on the central air conditioner's
typed config (`economizer`, off by default: an unconfigured unit's
telemetry keys, descriptor fields and frames are a damper-free unit's
own). The form is the dry-bulb one: the damper opens to its free-cooling
position when the thermostat calls for cooling and the outdoor dry-bulb
is below the changeover setpoint (default 10.0 °C per ASHRAE 90.1-2022
§6.5.1.4 economizer changeover guidance, the citation the cooling
compressor's own minimum-OAT lockout already carries); a warm outdoor,
a lockout hold or no cooling call rests it at the minimum position (the
configured IAQ floor's flow). The lockouts are EnergyPlus' economizer
control's own shape (`MixedAir.cc` `Checksetpoints` and the
`TempLowLim` gate): the outdoor dew point above the configured limit
(dampers cannot dehumidify; the `DPTempLim` gate) and the outdoor
dry-bulb below the configured floor (the `TempLowLim` gate) each hold
the damper at the minimum position with the mechanical cooling running.
Either limit unconfigured is not operative, the same semantics the
EnergyPlus IDD gives the blank fields. The compressor's minimum-OAT
lockout suppresses the whole unit below its floor, so a changeover
setpoint at or below that floor leaves no free-cooling band; the config
validation rejects the empty band with a typed error naming both fields
rather than accept a declaration that can never fire. The enthalpy
changeover form (comparing total enthalpies) is the alternative
rejected: the design names the dry-bulb form.

The damper's free-cooling delivery is the unit's own zone-facing flow:
the damper's outdoor-air sensible cooling (`ρ·V·cp·(T_zone − T_out)·PLR`
at the outdoor-condition density) is credited against the DX stage load
in the same step: one flow, one load, one value in the port's cooling
contribution, the reported `thermal_output_w` and the
`economizer_free_cooling_w` telemetry. A cooling call pins the zone at
or above (setpoint − hysteresis) while the changeover requires the
outdoor air below the changeover setpoint, so the driving difference
dominates the fan's waste heat; a step where the fan's own waste heat
exceeds the damper's OA cooling plus the deferred coil is floored at
zero (counted in the clamp census) because the cooling category's sign
convention cannot carry a heat gain. The credit is the lesser of the
flow's outdoor-air cooling and the stage load: a damper that could
deliver more than the call is credited at the call, so the zone's
sensible trajectory does not over-cool past the no-economizer
delivery. The damper's flow is fan-driven:
the flow, its fan-power share and the credit all scale with the fan's
on-fraction (the step's part-load ratio), and with the controls' load
fraction and an active power limit, so the thermostat's latched
zero-duty steps move no outdoor air. The damper's minimum flow clamped
to its design flow (a damper whose minimum passes more air than its
full-open design) is a counted clamp, not a silent hold.

Alternatives rejected: crediting only the full-open position (leaves the
minimum-position flow's cooling unnetted and flips the cooling
category's sign on the latch's zero-duty steps); routing the OA load
through the envelope's ventilation coupling (double-counts it against
the unit's own port and trips the HVAC thermal consistency check;
the damper is the unit's surface, not a parallel ventilation path); the
mixed-air coil state (the coil entering the mixed temperature) for the
same double-counting reason and because the OA's flow would then need
its own envelope path anyway. The OA's latent load is not modeled: the
dry-bulb form's credit is sensible-only, and the humid lockout bounds
the case where that omission would matter.

## The BESTEST internal-gain radiant fraction is the standard's case input

The eight gains-bearing BESTEST case fixtures (600, 600FF, 640, 650,
900, 900FF, 920, 950) declare `internal_gains_radiant_fraction = 0.6`:
the internal gains are 200 W, 100% sensible, 60% radiative and 40%
convective. The source is the standard's own clause, ASHRAE 140-2017
Addendum a Section 5.2.1.7, carried by 140-2023 Section 7's fabric
specification, whose informative note names the load "equipment,
lights, people, etc.". The entry records the CASE INPUT contract for
the BESTEST cases, not a universal equipment default: the engine's
defaults and every non-BESTEST dwelling keep their own gains
conventions (the HPXML resolvers' per-load radiant splits, the
occupant schedule's 70/30 sensible split), and nothing outside the
eight fixtures reads this value.

The contest, adjudicated. The fixtures previously declared 0.3 and
the in-repo surfaces attributed it to EnergyPlus: a unit test
asserting "the EnergyPlus BESTEST authoritative value" (now
`bestest_600_internal_gains_radiant_fraction_matches_ashrae_140`), the
Case 600 and 900FF test comments' "per EnergyPlus BESTEST IDF
specification", the 900FF root-cause test's attribution of its
measured −0.295 °C delta to the 0.3 split (the measurement is the
standard's 60/40 split's, and the test now computes that split), the
thermal-pathway port test's "30/70 split, BESTEST 900/600" comment
(now an explicitly arbitrary wiring split), and the OCHRE runner's
gains comment (reconciling that comment is the OCHRE comparison's own
work). The 0.3 is the I/O
Reference's generic OtherEquipment example value (the IDD's
`Fraction Radiant` field default is 0), never the BESTEST case value.
The EnergyPlus-artifact question closes with the official reference
fetched: NREL's BESTEST-GSR reference implementation (now
NatLabRockies/BESTEST-GSR), which generates the EnergyPlus BESTEST
models, defines the gains as the `OS:OtherEquipment:Definition` object
"ZONE ONE OthEq 1 Definition": Design Level 200 W, Fraction Latent 0,
Fraction Radiant 0.6, Fraction Lost 0
(`shared_resources/bestest_resources.osm`). The official E+-based
BESTEST reference runs the 60/40 split; the claimed "E+ v9.6 BESTEST
IDF overrides to 0.3" is refuted by the artifact (the EnergyPlus
repository itself carries no BESTEST IDF under `testfiles/`, verified
by listing its contents). The rejected alternative is the
occupant-convention reading plus the claimed EnergyPlus BESTEST IDF
0.3 override.

Measured direction of the delta (each of the ten annual cases run at
both commits, the parent c90f5f46 and the tip; the engine is untouched,
so every movement is the split's): 600 heating 3962.481116 to
4033.911883 kWh (enters its band), 600 cooling 5466.121835 to
5411.481456 kWh (leaves its band, 20.5 below the floor: the one
worsened residual), 640 heating energy 2489.196688 to 2543.689729 kWh,
650 cooling 4515.286511 to 4460.518595 kWh, 900 heating 1308.992884 to
1342.637964 kWh (still below its floor; the deficit halves from 70.0),
900 cooling 2406.477181 to 2414.283991 kWh, 920 heating 3167.274253 to
3218.034154 kWh, 920 cooling 2676.002725 to 2696.103031 kWh, 950
cooling 648.128364 to 629.396857 kWh, 600FF peak 70.353152 to
70.248155 C (still 1.85 K over its ceiling), 900FF peak 45.637798 to
45.528453 C, 900FF min 2.487962 to 2.379882 C (still 0.18 K over its
ceiling); the zero-gain in-depth controls 195 and 395 are bitwise
unchanged at both commits. The closure hypothesis that the corrected
split closes the family's out-of-band residuals is killed: 600
heating's residual closes, 900 heating's and 900FF minimum's improve
and remain out, 600FF's peak remains out, and 600 cooling's residual
is new and worse. The correction stands because the case inputs are
the standard's; the remaining residuals are the residual-attribution
study's starting state, and no band moved.

## The HRV/ERV recovery effectiveness is derived from the HVI/CSA C439 rated metrics, and a coreless balanced fan carries none

An HPXML whole-building `VentilationFan` declaring recovery ratings
(`SensibleRecoveryEfficiency`, `AdjustedSensibleRecoveryEfficiency`,
`TotalRecoveryEfficiency`, `AdjustedTotalRecoveryEfficiency`) gets its core
effectiveness from
`hares_physics::ventilation::derive_hrv_erv_effectiveness`, not from the
rated numbers read verbatim and not from the legacy
`(TRE - SRE).max(0.0)` subtraction, which collapsed latent recovery to zero
whenever `TRE <= SRE`, including the certified ERV rating rows used to
validate this derivation.

The rated metrics are apparent efficiencies measured with the fan's own
power in the airstream, so the inversion (HVI Publication 920 / CAN-CSA
C439) splits the fan power evenly between the streams
(`P_sup = P_exh = 0.5 * P_fan`), derives the sensible axis at the heating
rating condition and the total axis at the cooling rating condition with a
cooling-magnitude denominator, and pairs the latent axis with the same
after-fan outlet station the sensible axis locates
(`T_out = T_core + P_sup / (m_c * cp)`,
`h_out = h_in - eps_T_app * H`, `W_out = W(T_out, h_out)`). An omitted
`<FanPower>` defaults to the ANSI/RESNET 301 `1.0 W/CFM` before the
derivation; a rating pair the kernel rejects fails the build, and a raw
latent effectiveness below zero clamps to zero with a structured warning.
The per-metric rating rules are the OpenStudio-HPXML Schematron's: an HRV
declares exactly one sensible rating and no total rating, an ERV exactly one
of each (mixed `SRE + ATRE` and `ASRE + TRE` allowed), and any fan without
a heat-recovery core declares none.

`<FanType>balanced</FanType>` resolves to the dedicated `Balanced`
ventilation type: a 50/50 supply/exhaust fan with no heat-recovery core, so
zero sensible and latent effectiveness (a supplied non-zero rating fails
the build), no bypass and no defrost derating. It never inherits the HRV
type's 70% default recovery. Exhaust-only, whole-house and unrecognized fan
types keep their existing unbalanced resolution. Supply-only fan types
(including central fan integrated supply) resolve to the dedicated coreless
`SupplyFan` type with supply-side fan power, zero sensible and latent
recovery, no bypass, and no defrost derating; a supplied non-zero recovery
rating fails the build there too.

Out of scope for this change, recorded as follow-ups: supply-fan waste-heat
injection to the zone thermal port, multi-fan flow-weighted aggregation, and
HPXML airflow precedence.

Source: HVI Publication 920 rating procedure and CAN/CSA C439; the exact
numeric oracles and the 8 HVI-certified RenewAire cross-form rows live in
`crates/hares-physics/src/ventilation.rs`, the boundary rules in
`crates/hares-input/src/hpxml/ventilation.rs`, and the end-to-end behaviour
in `crates/hares-core/tests/ventilation_flow_envelope_coupling.rs`.

## HRV/ERV economizer bypass is opt-in and thermodynamically gated

An HPXML HRV or ERV declares no bypass, and HARES now matches that: the
three config fields `bypass_temp_min_c`, `bypass_temp_max_c` and
`bypass_indoor_min_temp_c` must be supplied together, or the bypass is
disabled. An incomplete triple fails closed at init naming every missing
field, a non-finite value fails naming the field and value, an inverted
outdoor band fails naming both bounds, and any bypass field on a coreless
`ExhaustFan`, `SupplyFan`, or `Balanced` unit fails naming the unit and type. The old
`18..24 °C` default silently actuated a bypass damper on every HPXML
HRV/ERV, zeroing recovery and cutting supply-fan power even when outdoor
air was warmer than the zone or the zone already wanted heat.

When configured, one predicate
`Ventilation::is_bypass_active(t_outdoor, w_outdoor, t_indoor, w_indoor)`
decides the step's bypass state and drives the sensible and latent
effectiveness, the `0.6` supply-fan power fraction and the `bypass_active`
telemetry together:

- inclusive outdoor band `[bypass_temp_min_c, bypass_temp_max_c]`,
- strict sensible free cooling `t_outdoor < t_indoor` (equality never
  actuates the damper),
- strict indoor comfort floor `t_indoor > bypass_indoor_min_temp_c`, which
  protects a heating call and keeps the furnace deadband from fighting the
  bypass without coupling the equipment to the HVAC pipeline,
- for an ERV with latent recovery, strict
  `moist_air_enthalpy(t_outdoor, w_outdoor) < moist_air_enthalpy(t_indoor, w_indoor)`,
  so cool but humid outdoor air keeps the core in circuit.

The predicate is written in negated positive form and explicitly rejects
non-finite temperatures and humidity ratios, so every `NaN` runtime input
fails closed to `false`. `moist_air_enthalpy` floors `w` with `f64::max`,
where `NaN.max(MIN_HUMIDITY_RATIO)` yields the floor rather than `NaN`;
without the explicit check a `NaN` humidity ratio would evaluate to a dry,
low outdoor enthalpy and fail open. This matches EnergyPlus, whose
economizer bypass is opt-in (`EconomizerFlag = false` with no
`ZoneHVAC:EnergyRecoveryVentilator:Controller`) and whose
`DifferentialDryBulbAndEnthalpy` control gates on outdoor enthalpy.

`resolved_parameters()` reports `bypass_configured` only for heat-recovery
units (`Hrv` and `Erv`, omitting it on coreless `ExhaustFan`, `SupplyFan`,
and `Balanced` units) and reports the three thresholds in Celsius only when
configured.
`VentilationCheckpoint` is unchanged: the bypass is configuration, not state.

Source: EnergyPlus `HVACStandAloneERV.cc` and `MixedAir.cc` economizer
control (the opt-in `EconomizerFlag` and the `DifferentialDryBulbAndEnthalpy`
enthalpy gate).

## Window absorbed-inward solar is `SHGC - τ`, not `(SHGC - τ) · N_i`

Standard glazing optics split the solar heat gain coefficient into the
directly transmitted and the inward-flowing absorbed fractions
(ASHRAE Handbook of Fundamentals 2021 Ch. 15, ISO 15099 Sec. 4.2.1):

```text
SHGC = τ + N_i · α_sol   ==>   SHGC - τ = N_i · α_sol
```

`SHGC - τ` is therefore already the inward-flowing absorbed solar
fraction, and the true glass absorptance is
`α_sol = (SHGC - τ) / N_i`. EnergyPlus computes exactly this
(`vendors/EnergyPlus/src/EnergyPlus/Material.cc`:
`SolarAbsorb = (SimpleWindowSHGC - Trans) / InflowFraction`) and OCHRE
does the same (`vendors/OCHRE/ochre/utils/envelope.py`: `absorptivity =
(window_shgc - transmittance) / radiation_frac`).

Two HARES sites had treated `SHGC - τ` as the raw glass absorptance and
multiplied by `N_i` (`WindowSolarProperties::radiation_frac`) a second
time, dropping the `1 - N_i` share of every window's inward absorbed
solar:

- `ThermalSolver::resolve_one_window` stored `(SHGC - τ) · N_i` as the
  incident absorbed gain, so `through_glass_w + absorbed_zone_w` fell
  short of `area · SHGC · poa` and contradicted cooling autosizing
  (which uses the full SHGC).
- `window_diffuse_share` passed `α = SHGC - τ` into the diffuse pool
  distribution, which applies `N_i` once more, so the window's interior
  back-absorption was under-weighted by `N_i` in `SUM1`.

Both now use the EnergyPlus and OCHRE decomposition:
`resolve_one_window` stores `(SHGC - τ)` directly, so
`through_glass_w + absorbed_zone_w == area · SHGC · poa` invariant to
`N_i`, and `window_diffuse_share` divides by `N_i` before the
distribution applies it, so the window's inward back-absorption weight is
`Area · (SHGC - τ)`. `WindowSolarProperties::validate` fails closed at
construction when `radiation_frac` is outside the finite `(0, 1]` or
when the diffuse transmittance plus the recovered glass absorptance
exceeds `1.0 + 1e-12`, so the division cannot reach a silent clamp or a
zero fallback.

Measured direction of the delta (the affected BESTEST cases run at the
parent and the tip, every movement the windowed solar's): Case 600
cooling 5411.481456 to 5708.166274 kWh (enters its band, the under-floor
drift baseline retired) and heating 4033.911883 to 4004.540334 kWh;
Case 900 heating 1342.637964 to 1255.408798 kWh (the deficit widens,
still under the floor) and cooling 2414.283991 to 2621.722660 kWh; Case
600FF peak 70.248155 to 73.255065 °C and minimum -12.002474 to
-11.946046 °C; Case 900FF peak 45.528453 to 46.998743 °C (now over the
ceiling) and minimum 2.379882 to 2.764613 °C. The windowless in-depth
controls are bitwise unchanged at both commits: 195 heating 3979.967248
and cooling 601.819095, 395 heating 4385.568651 and cooling 11.081156.

## The ISO 13370 reduced annual-harmonic slab model remains the analytical ground oracle

A slab-on-grade or buried slab floor exchanges heat with the ground through
a three-dimensional path whose length is set by the floor's size and edge
insulation, not by its area alone. The compact 2D Kiva ground domain
described below is the production coupling for HPXML slab floors. ISO
13370:2017's reduced annual-harmonic method (`iso13370_slab_ground`,
`hares-physics::ground`) remains the analytical oracle the 2D kernel is
verified against and the analytical model EnergyPlus's Kiva boundary
condition also rests on:

- The characteristic dimension is `b_prime = A / (0.5 P)` (ISO 13370
  Sec. 9.3), the floor build-up resistance is
  `r_f = thickness / lambda_concrete + carpet_fraction * r_carpet +
  whole_slab_r`, and the effective thickness is
  `d_t = w + lambda_g (R_si + r_f + R_se)`. The steady conductance follows
  the standard's continuous branch at `x = d_t + 0.5 z`: the
  `2 lambda_g / (pi b_prime + x) * ln(pi b_prime / x + 1)` form below
  `b_prime` and `lambda_g / (0.457 b_prime + x)` at or above it.
- Annex D edge insulation reduces the perimeter's linear thermal
  transmittance by `psi_ge`; a vertical edge uses `m = 2` and a horizontal
  one `m = 1`, and when vertical and horizontal edges are both declared the
  larger reduction wins. Exterior-horizontal and partial under-slab
  insulation are two horizontal placements, for which this reduced model has
  no composition rule: declaring both is a slab-scoped construction error
  rather than silently dropping either layer. Whole-slab insulation remains
  composable with an edge layer.
- The periodic conductance `h_pe` (Annex C Eq. C.7 / Annex D Eq. D.5)
  carries the annual ground harmonic; its ratio to the steady conductance
  gives the equivalent depth `z_eq = -delta ln(h_pe / h_ss)` with
  `delta = sqrt(alpha * 365 / pi)`. In the oracle path the ground
  temperature the floor sees is the Kusuda-Achenbach term at `z_eq` on the
  existing zero-allocation ground-temperature cache.

The former ISO dwelling assembly emitted the floor exterior-to-interior as
the massless
ISO soil (`R_fictitious`, `C = 0`), the real concrete capacitor
(`R_concrete`, `C = rho cp thickness`) and a massless carpet plus
whole-slab layer: `merge_zero_capacitance_nodes` then yielded one capacitor
for a concrete slab and none for a dirt crawlspace, so the soil thermal
mass was never double-counted with `z_eq`. Production Kiva-coupled slabs
emit only their real `[whole-slab insulation, concrete, carpet]` layers and
couple the exterior face to the 2D soil domain directly, with no ISO soil
resistance or `z_eq`. The StarMesh network keeps its convection-only
interior film (the radiative part rides the zone's interior star).
A Kiva-coupled slab reports its real layers under `RValueSource::KivaSlab`;
`RValueSource::SlabIso13370` remains for a slab boundary without a Kiva
driver.

The F-factor perimeter method is retained only as the typed ASHRAE
90.1-2022 Table A6.3.1-1 API (`f2_ashrae_90_1`), whose legacy scalar
`f2_coefficient` entry point delegates to the `24 in. vertical` row; no
production path calls it. A buried `FoundationWall`'s own ISO `U_bw`,
flux-weighted depth and above-grade strip are likewise retained in the
analytical oracle; production HPXML slabs and below-grade walls resolve
through the compact 2D Kiva ground domain. See the foundation wall
ground-coupling decision below.

At the time of that ISO decision, the over-coupled legacy path was removed
and the floor exchanged less heat with the ground, so the winter heating
draw fell (the full-year hourly fixture's heating 10585.44 to 7885.91 kWh).
Cooling moved downward on the full-year fixtures and upward on the shorter
DER and economizer fixtures. That change re-captured the ten moving
slab-bearing golden manifests; `resstock_2025_fleet` and
`fleet_same_offset_300s` were bitwise identical. See
`docs/alignment/DIVERGENCES.md` D-043 and D-018.

## HPXML duct leakage has one owner: the dynamic duct model or the static ASHRAE 152 fallback

An HPXML duct system leaks air through two distinct paths, and HARES
charges each one exactly once. The ASHRAE 152 duct distribution
efficiency (DSE) path already folds the fan-on infiltration interaction
into its load factor: `hares-physics::ashrae152::calculate_dse` resolves
the supply and return leakage flows from either a direct fraction or a
`CFM25` measurement, evaluates
`infil_fan_off = 0.35 * house_volume_ft3 / 60.0` in IP units, applies the
superposition `(infil_fan_off^1.5 +/- imb_flow^1.5)^0.67`, and carries
the difference from the fan-off baseline into the seasonal DSE for both
`Percent` and `CFM25` ducts. `imb_flow` is the absolute supply-return
leakage imbalance; a depressurisation whose imbalance exceeds the fan-off
baseline drives the infiltration term to zero.

Charging the same leakage a second time as a dynamic per-step
infiltration in `ThermalSolver` double-counts it. HARES previously
aggregated HPXML `Percent` leakage into
`ThermalSolverConfig::{supply_duct_leakage_m3_s, return_duct_leakage_m3_s}`
in `build_default_solvers`, so an HPXML-built dwelling paid the ASHRAE
152 infiltration term twice on every HVAC-active step. That aggregation
is removed: an HPXML-built dwelling leaves both dynamic fields at their
`0.0` default. Historically that made static ASHRAE 152 DSE the sole owner;
the current single-owner rule is dynamic-or-static, with the live coupled
duct model owning duct leakage when geometry and direction are known and
static ASHRAE 152 DSE owning it otherwise. This matches the
vendored OCHRE reference (`ochre/utils/equipment.py` applies DSE only;
its envelope model carries no dynamic duct-leakage infiltration) and
OpenStudio-HPXML, which treats detailed EMS dynamic ducts and static DSE
as mutually exclusive rather than combining them.

The two dynamic fields remain public and functional for a standalone,
non-DSE `ThermalSolver` caller that models ducts itself. An HPXML dwelling
with complete duct geometry and a known mechanical-flow direction now uses
the live coupled duct model (`duct_model.rs`) for duct leakage,
conduction, and mechanical-imbalance infiltration; the static ASHRAE 152 DSE
path remains the fallback when dynamic geometry is incomplete or the
mechanical direction is unknown. In both cases an HPXML-built dwelling keeps
`ThermalSolverConfig::{supply_duct_leakage_m3_s, return_duct_leakage_m3_s}`
at `0.0`, so the envelope solver never charges the same leakage a second
time. The envelope solver's `duct_leakage_infiltration_m3_s` interaction is
evaluated in the IP units for which ASHRAE 152 defines its empirical
equation. The expression is not
unit-scale invariant (`1.5 * 0.67 = 1.005`, not `1.0`), so direct SI
evaluation would not reproduce the standard: the function converts the
house volume to `ft^3` and the leakage flows to `CFM`, evaluates the three
branches against `infil_fan_off_cfm`, and scales the caller's base
infiltration by the dimensionless `adjusted / infil_fan_off` ratio. With
nonzero leakage, it returns `0.0` when the base rate or the fan-off
baseline is zero; it passes the base rate through unchanged when both
leakage flows are zero. For the canonical `75 / 25 CFM25` system in a
`21,600 ft^3` house the ratio is `1.1896689`.

`CFM25` precedence is resolved per duct, with presence aggregated per
side. `compute_duct_dse_params` records
`supply_cfm25_present` / `return_cfm25_present` when a duct
carries a `CFM25` measurement, including an explicit `Some(0.0)` for
tight ducts, and a present measurement overrides that duct's stale
`leakage_fraction` and suppresses the zone type's default leakage class
fallback. Independent `Percent` and `CFM25` ducts on the same side
describe distinct leak paths, so `resolve_side_leakage` adds their
resolved fractions and fails closed with a typed error when the sum
leaves `[0, 1)`; a non-finite or negative programmatic `CFM25` is
rejected at the same boundary.

Measured direction: removing the second, fan-gated infiltration charge
lowers heating draw on all nine `Percent`-ducted golden manifests. Net
infiltration load generally becomes less negative, with fixture-specific
exceptions such as `der_pv_battery_ev_900s` (-0.5431 to -0.5438 kWh).
For example, `consumer_shape_900s` heating moves 1529.75 to 1527.13 kWh,
`full_year_hourly` 7920.46 to 7919.91 kWh, and `full_year_900s_dst`
9908.08 to 9904.34 kWh. The three unaffected manifests are
bitwise identical: `der_pv_battery_900s` declares `CFM25` leakage,
`fleet_same_offset_300s` models no ducts, and `resstock_2025_fleet`'s
sole ok home has no ducts. The `cz4a_ashp_hpwh` fixture's pinned
per-step diagnostics snapshot
(`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is re-captured
with the same cause.

## Storage water heaters partition tank UA, classify gas skin loss by EF, and target the effective setpoint in coarse steps

`StratifiedTank` now partitions its configured `ua_w_per_k` instead of
adding end-cap conductance on top of it. With `ua_end_cap_w_per_k` unset,
the cylindrical geometry sets the split: `a_top = pi r^2`,
`a_side = 2 pi r h`, `u_overall = ua_w_per_k / (2 a_top + a_side)`,
`ua_end = u_overall a_top` and `ua_side_total = u_overall a_side`. The side
share is spread across the nodes in proportion to node volume, and `ua_end`
is attached to both the top and bottom nodes, so a single-node tank carries
both physical end caps. An explicit `ua_end_cap_w_per_k` is validated
fail-closed: it must be non-negative and finite, and `2 cap` may not exceed
`ua_w_per_k`; the side share is then `ua_w_per_k - 2 cap`. Either way the
per-node UAs sum to exactly `ua_w_per_k` for every `n >= 1`, including the
unequal 2-node `[1/3, 2/3]` split and custom `node_volumes_m3`, guarded by a
debug assertion. Before, the side walls carried the full `ua_w_per_k` and
each end cap added a further 10 percent, so every storage water heater
(`GasWH`, `ResistanceWH`, `HeatPumpWH`, `IndirectTank`) over-counted jacket
conductance by 20 percent (`n >= 2`) or 10 percent (`n = 1`); the whole-tank
UA the DOE EF/UEF energy balance already fixes in `water_heater_ua.rs` was
inflated rather than partitioned. The OCHRE `Water.py:250-258` and
EnergyPlus ERM 26.1 cylindrical split is the reference.

`GasWH`'s `skin_loss_fraction` is classified from the water heater's raw
`energy_factor`, or from `uniform_energy_factor` through the RESNET gas
relation `0.9066 uef + 0.0711`, falling back to the burner conversion
efficiency only when the config carries neither. The cutoffs are OCHRE's:
`< 0.70` gives `0.64`, `< 0.80` gives `0.91`, otherwise `0.96`.
OpenStudio-HPXML v1.12 uses `(0.64, 0.77)` instead; OCHRE's boundaries are
kept because the gas tank's UA and pilot split are calibrated against OCHRE
and the parity fixtures pin OCHRE's classification (the `bldg0176227` EF
`0.67` home resolves to `0.64`, while the UEF conversion tests pin all three
bands).
Before, the burner conversion efficiency (`0.773` to `0.82`) fed the
classifier, so an atmospheric tank carrying `conversion_efficiency` beside
`energy_factor` or `uniform_energy_factor` classified as `0.91` or `0.96`
and pushed 42 to 50 percent more jacket heat into the zone.

The zone jacket heat is now the signed post-step
`tank.skin_loss_w() * skin_loss_fraction`, emitted as a `JacketLoss` thermal
port contribution whenever its magnitude exceeds `1e-3 W`, so a tank cooler
than its ambient draws heat from the zone. This matches `ResistanceWH` and
`IndirectTank`, and `HeatPumpWH` on its `dt <= 300 s` fast path; a partitioned
`dt > 300 s` `HeatPumpWH` step publishes the pre-mixing
`StratifiedTank::applied_skin_loss_w` summed over its substeps instead (see
the coarse-step sub-stepping decision). It replaces the pre-step clamped
`ua_w_per_k * (avg_temp_before - ambient).max(0)` estimate. The same scaled
value reaches `tk::SKIN_LOSS_W` through the single writer
`StratifiedTank::update_node_telemetry_with_skin_loss`, which `GasWH::step`
calls once; previously the separate scaled write was immediately overwritten
by the later `update_node_telemetry` call with the tank's unscaled value. The
main-burner flue share stays in `tk::FLUE_LOSS_W` and the standing pilot's uncaptured heat stays in
`pilot_heat_to_flue_w`, so neither leaks into the jacket.

`ResistanceWH`'s coarse-step (`dt >= 300 s`) ideal-capacity sizing now
evaluates `effective_setpoint_c(env)` once after `step` commits the
ramp-limited setpoint and passes it to both the upper and lower element
`ideal_capacity_for_node` calls, instead of the raw configured setpoint.
Demand-response setbacks and the `UnavailablePeriods` `2.0 C` freeze
protection therefore bound coarse-step heating exactly as the fine-step
hysteresis already did, and tempered-draw mixing reads that same committed
setpoint.

Measured direction: the end-cap over-count is gone, so each tank's
configured conductance to its surroundings is lower, and the corrected gas
fraction (0.64 for the atmospheric EF band in the corpus, replacing the
inflated 0.91 or 0.96) delivers less jacket heat to conditioned space. On
the CZ4A fixture the zone-1 sensible gain falls from `365.2` to `351.4 W` at
the first step, and the re-pinned per-step diagnostics snapshot records the
whole trace. The changed coupling moves each fixture's water-heating draw
and HVAC and envelope loads: the full-year hourly fixture's water heating
falls `3563.13` to `3560.87 kWh` while its heating electric draw rises
`360.15` to `360.20 kWh` (heating load `7919.91` to `7921.04 kWh`), and the
fleet's electric-resistance home's water heating rises `23.26` to `27.22
kWh` from a mid-week coarse-step draw-recovery shift. Warm-up convergence
also improves on `der_pv_battery_ev_900s` (`converged: false, days_run: 25`
to `converged: true, days_run: 5`), `weather_wrap_900s` (`converged: false,
days_run: 25` to `converged: true, days_run: 2`), and `full_year_900s_dst`
(`days_run` 4 to 2). All twelve golden manifests move and are re-captured;
none stays bitwise identical.

## The resistance water heater's setpoint ramp advances once per step

`ResistanceWH::update_control` used to write the ramp-limited setpoint back
onto `self.setpoint_c`. The dwelling thermal pipeline runs `update_control`
at Step 1c (via `prepare_control`'s default delegation before actor decisions)
and again at Step 2a (after control dispatch), and `ResistanceWH::step` ran it
a third time, so every ramped `Dwelling::step` advanced the setpoint by
`3 * max_rate * dt` instead of `1 * max_rate * dt`. `update_control` now previews against
`ramped_setpoint_c(env.time_step_secs())` without mutating `self.setpoint_c`
(or `resolved_parameters()["setpoint_c"]`): it evaluates the safety cutout,
DR/override/duty gate, grid-outage gate, thermostat hysteresis, and
element-priority dispatch, and when a ramp rate is configured it also restores
`upper_element_on` and `lower_element_on` after the preview so an uncommitted
pass does not alter prior hysteresis state (when no ramp rate is configured,
`update_control` still updates the element flags in place to preserve the
existing no-ramp path). `step` owns the single commit, computing
`step_sp = ramped_setpoint_c(dt.as_secs_f64())` once, assigning
`self.setpoint_c = step_sp`, and evaluating the same
`evaluate_control(env, step_sp)` the preview used. Because both paths read one
committed base setpoint and ramped previews preserve the element flags,
repeated `update_control` calls under a ramp are idempotent, a ramp that
crosses the thermostat deadband previews the same mode the step commits, a
mid-ramp tank that overshot the prior setpoint keeps its element on, and a
target reversal between two passes ramps from the committed setpoint rather
than from a preview that was never committed.

The demand-response setback and the `UnavailablePeriods` 2 C freeze
protection ride on the effective setpoint, so they continue to bypass the
ramp; `ThermalSetpoint` and `thermal_release()` still move
`target_setpoint_c` immediately (and `setpoint_c` immediately only when no
ramp rate is configured), with the release ramping `setpoint_c` back at the
configured rate during subsequent steps. The coarse-step (`dt >= 300 s`)
ideal-capacity sizing and the tempered-draw mixing read the committed ramped
setpoint, preserving the effective-setpoint coarse-step sizing documented
above. When `setpoint_ramp_rate_c_per_s` is `None`, `ramped_setpoint_c`
returns `self.setpoint_c` bit for bit, so no-ramp runs keep exact 0-ULP
parity.

Measured direction: a ramped run now advances the setpoint by exactly one
`max_rate * dt` step per timestep. The previous triple advance made a
`6 C/min` ramp with `60 s` steps move `18 C` on the first step instead of
`6 C`; the owning unit tests and the dwelling-level integration test pin the
corrected single-step progression, the release ramp, the deadband-crossing
preview, mid-ramp hysteresis, target reversal, and the checkpoint round-trip.

## The storage tank jacket insulates the side wall only, with a high-EF positivity bound

`apply_jacket_r_value` used to place the exterior blanket in series with the
whole tank `1 / ua_w_per_k`: `1 / (1 / ua_w_per_k + R_jacket / A_side)`. That
wrapped the flat end caps, the fittings, and the gas burner's central flue
path in insulation they do not have, and it silently returned `ua_w_per_k`
for a non-positive or non-finite jacket. The model is now Bounded Model B',
the Polly & Burch / OpenStudio-HPXML side-wall subtraction. The blanket
insulates the cylindrical side wall only, in parallel with the unjacketed end
caps and everything else:

```text
radius        = 0.5 * diameter
A_cap         = pi * radius^2
A_side        = pi * diameter * height
A_total       = A_side + 2 * A_cap
UA_side_cap   = ua_w_per_k * (A_side / A_total)
UA_side_pre   = min(A_side / R_pre, UA_side_cap)
UA_unjacketed = ua_w_per_k - UA_side_pre
UA_side_post  = UA_side_pre / (1 + (UA_side_pre / A_side) * R_jacket)
ua_adj        = UA_unjacketed + UA_side_post
```

`R_pre` is the pre-jacket side-wall resistance: the factory foam plus the
interior and exterior surface films. `FactorySkinInsulation::Standard` is
2-inch foam (`R_pre = (2 * 5 + 1 / 1.3 + 1 / 52.8)` in IP units, converted
through `r_value_ip_to_si`), and `ThinFuel` is 1-inch foam for fuel-fired
storage tanks below the OpenStudio-HPXML `EF < 0.7` threshold. The
classification follows OpenStudio-HPXML's fuel-tank rule, not vendored
OCHRE's inverted electric check. `GasWH` resolves `ef_for_skin_loss` once,
from the raw `energy_factor` or the UEF-converted EF (falling back to the
burner conversion efficiency only when the config carries neither), and uses
that single authority for both the jacket's factory-foam class and the gas
skin-loss fraction, so the two cannot disagree.

The last line is algebraically the OpenStudio-HPXML
`UA_adj = ua_w_per_k - (R_jacket / (R_pre + R_jacket)) * (A_side / R_pre)`,
rewritten with `R_side_pre = A_side / UA_side_pre` so that `UA_side_post`
stays finite as `R_jacket` approaches `f64::MAX` instead of becoming
`Inf / Inf = NaN`. Whenever `R_eff_tank = A_total / ua_w_per_k <= R_pre` the
`.min(UA_side_cap)` bound is inactive and the result matches OpenStudio-HPXML
to within a floating-point rounding step. That covers every gas tank, heat
pump, indirect tank, and electric tank up to roughly `EF 0.93`.

On modern high-EF electric tanks the bound is deliberately active. When
`R_eff_tank > R_pre`, raw OpenStudio-HPXML subtraction implies a negative
unjacketed residual conductance and an unphysical UA: the shipped ResStock
`tests/fixtures/resstock/2025.1/bldg0000007/home.xml` (30 gal electric,
`EF 0.97`, `R-6.2`) resolves a pre-jacket `ua_w_per_k` of
`0.4138463385892128 W/K` with `A_side = 1.2414636683726912 m^2` and
`A_total = 1.4118072083726911 m^2`, so `R_eff_tank = 3.41 m^2 K/W >
R_pre = 1.90 m^2 K/W`. Raw subtraction gives
`0.17536911658560664 W/K` (a `-57.6%` drop, exceeding even the `-24.2%`
full-tank wrap limit), and at `R-20` it goes negative
(`-0.010624573449138863 W/K`). HARES caps the pre-jacket side conductance at
its area-weighted share instead, giving `0.3256111446132093 W/K` at `R-6.2`
and `0.22898275332020515 W/K` at `R-20`, both strictly positive and below
`ua_w_per_k`. As the jacket R grows without bound the adjusted UA converges
smoothly to the unjacketed end-cap conductance `ua_w_per_k * 2 * A_cap /
A_total = 0.049933199032594446 W/K`, never overflowing or returning NaN. This
area-weighted cap is a deliberate HARES thermodynamic-consistency bound, not
a verbatim OpenStudio-HPXML line, and the divergence is intentional for the
high-EF tanks OpenStudio-HPXML's fixed-foam subtraction cannot represent.

Every invalid boundary (non-finite or negative `ua_w_per_k` or `R_jacket`,
non-finite or non-positive `height`, `diameter`, or derived area, or a
non-positive adjusted conductance or one outside
`[UA_unjacketed, ua_w_per_k]`) fails closed with
`HaresError::Equipment` naming the offending field and value rather than
clamping a defective result.
An absent, zero, or zero-`ua_w_per_k` jacket returns `ua_w_per_k` bit for bit,
so no-jacket runs keep exact 0-ULP parity and no golden manifest moves. The
adjustment runs once at construction, before `StratifiedTank` partitions the
total conductance area-proportionally across the side nodes and both end caps
with `ua_end_cap_w_per_k: None`, so `sum(ua_per_node) == ua_w_per_k` still
holds identically.

## Window overhang shading is the exact 2D infinite-width model, composed in one hoisted POA pass

HPXML `<Overhangs>` on an exterior vertical window declares only a depth
`D` and the distances from the wall top to the window top and bottom
(`h_top`, `h_bot`, with window height `H = h_bot - h_top`). It carries no
window width and no lateral eave extension, so HARES resolves the
overhang as an infinite-width horizontal plane above the window and
applies the exact closed-form 2D model:

- **Beam sunlit fraction `f_beam`.** ASHRAE Handbook of Fundamentals Ch. 15
  vertical profile-angle projection. For a sun at altitude `alt` and a
  surface-sun azimuth difference `delta`, the cross-multiplied test is
  `D sin(alt)` against `h_bot cos(alt) cos(delta)` and
  `h_top cos(alt) cos(delta)`, so the beam is fully shaded (`f_beam = 0`),
  fully sunlit (`f_beam = 1`), or partially shaded by
  `(h_bot - D sin(alt) / (cos(alt) cos(delta))) / H`, clamped to `[0, 1]`.
  The cross-multiplication avoids both `tan(alt)`'s zenith singularity and
  division by `cos(delta)` at grazing incidence, and a sun at or below the
  horizon, or at zenith, is handled in its continuous limit.
- **Sky-dome view factor `R_dome`.** The exact 2D Hottel crossed-strings
  ratio in cancellation-resistant rationalized form,
  `R_dome = (h_top + h_bot) / (hypot(D, h_top) + hypot(D, h_bot))`. The
  `1/2` in the vertical-wall sky view factor (`F_sky = 0.5`) cancels
  identically, leaving `R_dome` in `(0, 1]`; the factor is precomputed once
  in `OverhangGeometry::new`.
- **Horizon band and ground reflection.** `R_horiz = 1.0`: an infinite
  horizontal plane at the window head does not occlude the 0 deg horizon
  band. Ground-reflected irradiance and the angle-of-incidence and glazing
  IAM are unchanged, because an overhead overhang obstructs neither the
  ground hemisphere nor the incidence angle of an unshaded ray.

The shaded beam scales the direct and circumsolar terms by `f_beam` and
the isotropic and Perez dome terms by `R_dome`; the composition lives in
the single hoisted `PerezStepSky` / `PrecomputedOrientation` path that
`EnvironmentManager`'s `SolarProjectionPlan` and the standalone
`perez_tilted_irradiance_with_overhang` both evaluate, so a shaded
orientation is projected once per step and scattered to every surface
that shares its `(tilt, azimuth, overhang)` key with zero inner-loop
allocations. The solver consumes the shaded plane-of-array irradiance
directly and keeps the `SHGC - tau` absorbed-inward split linear
(`through_glass_w + absorbed_zone_w == area * SHGC * poa_iam_weighted`),
so the shading is applied exactly once. Exterior longwave radiation is
shaded on windows only: `PreparedExteriorSurface::new` scales
`window_sky_coeff` by `sky_dome_factor`, leaving the opaque `f_sky`,
`beta` and `beta_f_sky` untouched. This follows EnergyPlus's C++
implementation (`SolarShading.cc`, `WindowManager.cc`), which uses the
`sigma T_out^4` sky term rather than the Engineering Reference's prose
`0.9` overhang emissivity multiplier; the difference is noted here so a
future re-alignment does not "fix" the C++ behavior back.

### Three-way comparison against a real continuous eave and OpenStudio `addOverhang`

OpenStudio-HPXML's translator derives a synthetic single-rectangle width
`W = Area / H` and calls `SubSurface::addOverhang(D, h_top)`, which
hardcodes lateral extensions equal to `h_top` on each side
(`W_ov = W + 2 h_top`). Hourly clear-sky IAM-weighted Perez simulations
across latitudes 18.4 deg N, 26 deg N and 40 deg N compare the exact 2D
infinite-width model against a real 10 m continuous residential roof eave
and against OpenStudio `addOverhang`:

| Scenario | Inf (kWh/m^2) | Real 10 m eave | OS `addOverhang` | `(Inf - 10m)/10m` | `(OS - 10m)/10m` |
|---|---:|---:|---:|---:|---:|
| 40N, W1 (S, 1.35 m) | 950 | 950 | 994 | 0.0% | +4.6% |
| 26N, W1 (S, 1.35 m) | 723 | 724 | 766 | -0.1% | +5.8% |
| 18.4N, W1 (S, 1.35 m) | 586 | 587 | 631 | -0.1% | +7.6% |
| 18.4N, single West (1.2 m) | 963 | 963 | 976 | 0.0% | +1.3% |
| 40N, flush head (`h_top = 0`, S, 1.2 m) | 864 | 862 | 967 | +0.2% | +12.2% (+32.6% summer) |
| 40N, aggregated facade (`W = 6.0 m`, S) | 1019 | 1020 | 1029 | -0.1% | +0.9% |
| 40N, W3 (S, 10 ft porch) | 226 | 230 | 320 | -1.9% | +39.1% |
| 40N, W3 (N, 10 ft porch) | 202 | 206 | 246 | -1.7% | +19.7% (`R_dome` +93%) |

The exact 2D infinite-width model matches a real 10 m continuous roof eave
to `0.0%` to `0.2%` annually (`1.7%` to `1.9%` on the 10 ft porches),
while OpenStudio's CAD heuristic fabricates lateral extensions: it
collapses to zero extension at `h_top = 0` (`+12.2%` annual, `+32.6%`
summer), invents 18 ft lateral extensions on first-floor windows with
`h_top = 9 ft`, narrows 10 ft porch roofs into strips (`+19.7%` to
`+39.1%`, with a `+93%` `R_dome` bias), and derives unphysical widths from
`Area / H` on aggregated facades. The closed-form Hottel factor also
carries no sky-discretization error, so the exact analytical acceptance
oracles hold without a contract mutation. A future finite-width feature
(such as ASHRAE 140 BESTEST Case 610/910 with explicit width and left and
right lateral extensions) can add a constructor beside `OverhangGeometry`
without carrying dead fields today.

### The HPXML parse contract

`<Overhangs>` is read once per window through `units_attr` and
`convert_length_to_m`, and resolved into one of three states:

- A positive, finite depth with both window distances present, finite and
  ordered (`0 <= h_top < h_bot`) and a window height within the ceiling
  height yields `Some(OverhangGeometry)` and preserves `Window.height_m`
  exactly for the AFN natural-ventilation aperture.
- A zero depth with no distances, a degenerate `0/0` distance pair, or a
  valid ordered pair resolves to no overhang with zero warnings, so an
  HPXML exporter that emits `Depth = 0` is not warned on. Malformed,
  partial, inverted, or above-ceiling distance declarations still fail
  closed.
- A missing, empty, malformed, non-finite or negative depth, a negative
  top distance, or a positive depth with both distances absent degrades to
  no overhang with one structured warning naming the window; a
  positive-depth overhang that declares only one of the two distances is a
  hard parse error, because the AFN aperture height requires both
  explicitly. Skylights resolve to no overhang with one warning, since
  they are non-vertical, and a programmatic non-vertical window or
  skylight carrying geometry is warned on once at blueprint construction
  and resolves to no effective overhang across the environment, solver,
  longwave, autosizing and resolved model.

When a valid geometric overhang is active, an `<ExteriorShading>/<Type>`
of `"external overhangs"` or `"awnings"` is suppressed to `1.0` with one
warning, matching OpenStudio-HPXML's `constructions.rb` and
`EPvalidator.sch`; every other shading type composes multiplicatively and
is left alone when the geometry degraded to no overhang. Synthetic TOML
construction sets `overhang: None` and gains no new schema key.

Measured direction: the shading removes summer beam and dome solar, so
every metrics-bearing overhung golden home's window transmitted solar
falls (by roughly `3%` to `18%` on the committed fixtures), its cooling
load falls or stays zero, and its heating load rises as the zone loses
passive solar. The `der_pv_battery_900s` manifest declares no overhangs
and stays bitwise identical. The `cz4a_ashp_hpwh` fixture's pinned
per-step diagnostics snapshot
(`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is re-captured
with the same cause: all 60 rows of the midnight hour move as the window
exterior longwave sees less sky, zone 1 warming by `0.0001` to `0.0007` C
and, on the 52 rows whose printed gain changes, its sensible gain falling
by `2.4` to `9.2` W. The OCHRE parity and
free-float and conditioned oracle suites still pass inside their bands;
the OCHRE 48 h thermal trace records move with the deliberate divergence
(window-solar mean ratio `0.9885` to `0.7393`) and are re-measured. See
`docs/alignment/DIVERGENCES.md` D-045.

## The dehumidifier's default performance map is the raw Winkler (2011) curve, not a rated-point-normalized EnergyPlus fit

The standalone dehumidifier shipped with default CAP-FT and EF-FT biquadratics
lifted from the EnergyPlus `WindACRHControl.idf` `ZoneHVAC:Dehumidifier:DX`
example. Those coefficients were fitted only across `[21.0, 32.22] C x [40, 80] %`
and were then evaluated across the full `[10, 40] C x [0, 100] %` operating
envelope: at `10 C / 50 % RH` the normalized legacy capacity collapsed to
`0.006013` against the generic map's `0.124990`, and at `40 C / 100 % RH` the
legacy energy factor collapsed to `0.116` against `1.630748`. The runtime also
divided each curve output by its value at the 80 F / 60 % rated point
(`water_removal_curve_rated_value`, `evaluate_normalized_curve`), a
renormalization EnergyPlus and OpenStudio-HPXML do not perform: both multiply
the rated capacity and energy factor directly by the raw curve output
(`ZoneDehumidifier.cc` `CalcZoneDehumidifier`; OpenStudio-HPXML
`apply_dehumidifiers`). At the exact rated point the raw curve returns `0.985984733` (CAP-FT) and `0.984755502`
(EF-FT), so the division biased water removal by `+1.421449 %` and the energy
factor by `+1.548049 %` and broke exact algebraic cancellation with
OpenStudio-HPXML's IEF conversion.

The defaults are now the generic OpenStudio-HPXML dehumidifier map
(Winkler, Christensen, and Tomerlin 2011, NREL/TP-5500-52791, Table 10), the
`w_coeff` / `ef_coeff` constants in `apply_dehumidifiers`, algebraically
transformed from the upstream RH-percent axis to HARES's RH fraction
(`d' = 100 d`, `e' = 10000 e`, `f' = 100 f`). The runtime evaluates them raw
and declares the upstream numerical envelope `[-100, 100] C x [0, 1]`. The
default part-load factor is the OpenStudio-HPXML linear curve
`PLF = 0.90 + 0.10 PLR` clamped to `[0.7, 1.0]` (`pl_coeff` and
`DXDH-PLF-fPLR` in `apply_dehumidifiers`), replacing the identity PLF that
omitted the cycling loss. The compressor operating band is the
OpenStudio-HPXML `[10.0, 40.0] C` inclusive (`apply_dehumidifiers`), replacing
the EnergyPlus IDD default 35.0 C maximum.

Two failure modes are now handled as a thermodynamic cutoff
(`ZoneDehumidifier.cc:712-774`): a finite non-positive CAP-FT or EF-FT output,
or a zero served-load fraction, returns the off-cycle face (zero water and
latent, `PLR = RTF = 0`, `PLF = 1.0`, with the off-cycle parasitic draw
preserved) without latching the humidistat off, and a finite non-positive curve
shutoff warns once per initialization or state restore. On the non-positive
EF-FT branch specifically, EnergyPlus `ZoneDehumidifier.cc` sets total
`ElectricPowerAvg = 0.0`, whereas HARES deliberately keeps the off-cycle
parasitic standby draw (`inactive_snapshot(parasitic)`, matching the normal
off-cycle and CAP-FT cutoff paths, as documented in `docs/equipment/hvac.md`).
Non-finite zone temperature, RH, bus voltage,
or curve output fails the step closed with a typed invariant violation before
any port or state commit, rather than clamping to a plausible value. The
published `CoreState.operating_mode` is derived from the step's actual flows
(`Standby` when the off-cycle parasitic draws power at zero runtime), so the
`validate_core_contract` mode/flow guard accepts every step. The checkpoint
format is unchanged: the one-shot warning flag is transient and never
serialized.

Water density stays the constant `1.0 kg/L` approximation; the corrected
comment records the EnergyPlus reference
`RhoH2O(15.7) = 998.951388651686 kg/m^3 = 0.998951388652 kg/L`,
`0.104861134831 %` below unity, so the approximation's error is stated at its
actual magnitude rather than the previously claimed `+/-0.35 %` at 26.7 C.

An `integrated_energy_factor`-only rating is converted from its 10 CFR 430
Appendix X1 test condition to the AHAM 80 F rated capacity and energy factor
with the same raw curves, matching OpenStudio-HPXML's
`convert_dehumidifier_ief_to_ef`: the curve value at 65 F (portable) or 73 F
(whole-home), 60 % RH divides the rated capacity and the energy factor, so a
step at the test condition recovers the stated rating. An explicit
`energy_factor` takes precedence, and an IEF-only rating whose product class is
absent fails closed at both config validation and HPXML resolution rather than
substituting a test condition. This is the OpenStudio-HPXML composite-rating
approximation: the IEF is treated as a pure efficiency rating at the test
condition, and the off-cycle parasitic draw is never inferred from it, so a unit
whose composite IEF folds in a parasitic component keeps the config's explicit
`off_cycle_parasitic_load_w` (or zero).

## A ResStock CSV's opaque sky cover is the measured diffuse fraction squared, not clear sky

The ResStock simplified 8-column AMY CSV carries no sky cover or horizontal
infrared field, and the loader used to fill the cover with `0.0` (clear sky
all year) and the infrared with `0.0`. Over the 47 unique EPW files in the
fixture and vendor trees (928,584 valid rows) that clear-sky assumption
carries a mean sky-temperature bias of `-3.79 K` and a mean absolute error of
`3.82 K`; cloudy climates over-cool by `1.9 %` to `8.8 %` on annual cooling.

When the file supplies no authoritative columns (below), a daytime row
(`GHI >= 25.0 W/m²`) now takes the measured diffuse fraction directly:
`N = 10.0 * (DHI / GHI)²` tenths with the fraction clamped to `[0, 1]` so a
cloud-edge row whose diffuse exceeds its global reads ten tenths, and the
product clamped to `[0, 10]` (`estimate_opaque_sky_cover_from_solar`,
`crates/hares-input/src/resstock_csv.rs`). A dark row inside a run of at most
48 hours interpolates linearly in timestamp between the bracketing daytime
estimates; a leading or trailing dark run of at most 48 hours holds the
nearest daytime estimate so a short run at the year's edge never reaches
across the Dec 31 to Jan 1 wrap. The run's duration is its row count times
the source step, not the anchors' separation, so an exactly 48-hour dark run
still interpolates. A longer dark run (Alaska polar night, a 92-hour
`GHI < 25 W/m²` run in the `G0202900_2018.csv` fixture) and an all-dark
synthetic input take EnergyPlus's missing-data default of `5.0` tenths
(`WeatherManager.cc:1758`), reported once per file at debug level, never per
row and never as a warning: a night-only input is valid, and fleet home
status must not change because a file has no daylight. The interpolation cap
is an engineering bound chosen here, not an EnergyPlus rule; EnergyPlus
initializes every record's missing cover to the same `5.0` default.

When the CSV header does carry an authoritative field, the measured value
wins, with EnergyPlus's sky-temperature precedence: `Horizontal Infrared
Radiation Intensity` (finite in `(0.0, 700.0] W/m²`, matching the EPW ceiling;
at or above `50.0 W/m²` it drives the sky temperature directly) and `Opaque Sky
Cover` (finite in `[0.0, 10.0]` tenths, consumed by the Clark-Allen and Walton
cascade on rows below the infrared threshold) are matched case-insensitively,
a duplicate header or an out-of-range value fails closed, and `Total Sky Cover`
never matches the opaque column: Kasten-Czeplak's `C^3.4` relation was
calibrated against total cover, and substituting it for the thermal-IR opacity
measure would invert the very confusion the estimation exists to avoid. Cover
and infrared are stored on the weather series, so resampling propagates them
and recomputes sky temperature; no downstream consumer reads a sky temperature
that predates the cover it was computed from.

The estimate is deliberately location-independent: every production path
(`ParsedWeather::parse`, so Dwelling, Fleet, and the Python blueprints) parses
the weather before site-location resolution at zero elevation, latitude,
longitude, and timezone, and the diffuse fraction needs no geometry at all.
It is an empirically validated proxy for thermal-IR sky opacity, not a direct
cloud observation: evaluated against measured horizontal infrared through the
same Clark-Allen and Walton cascade across those 47 EPWs it reduces the mean
absolute sky-temperature error from `3.82 K` to `2.22 K` (bias `-3.79 K` to
`-0.08 K`), and across the 45 hourly files from `3.86 K` to `2.08 K` (bias
`-3.82 K` to `+0.29 K`), with no real station regressing; overcast maps to
`N = 10.0`, optically thin cirrus to roughly `N = 1.6`, and clear Rayleigh
skies to `N = 0.1` to `0.5`. The EPW, TMY3, and PSM3 parsers are untouched,
so their established sky-temperature behavior and golden manifests are
unchanged.

## Coarse-step HeatPumpWH sub-steps at 300 s with exact outer-step aggregation

`HeatPumpWH::step` used to evaluate thermostat control once at the start of
`dt` and hold the compressor, backup element, fan, and parasitics at that
dispatch for the whole step. At `dt = 900 s` or `3600 s` that produced three
coupled errors: an initially-off compressor could not start mid-step during a
draw, an active backup element latched for the whole outer step (`4.5 kW`
for up to `3600 s`, about `16.2 MJ` into a 50-gal tank, roughly `+20.6 K` at
`COP = 1.0`), and a draw larger than one tank volume clipped against
`StratifiedTank::step_tempered`'s single-step tank-volume clamp.

`HeatPumpWH::step` now partitions `dt` into exact integer-nanosecond
substeps of at most `MAX_HPWH_SUBSTEP_NS = 300 * 10^9 ns` whenever
`dt.as_nanos() > MAX_HPWH_SUBSTEP_NS`. The `dt <= 300 s` path is a single
substep through the shared `step_substep` evaluation and `commit_step` path;
its result is bitwise identical to the pre-change single-step result, so an
edit to the shared substep code can still move that path and must be checked
against the bitwise parity lane. The partition is
`n = ceil(total_ns / MAX)`, `base = total_ns / n`, `rem = total_ns % n`,
`sub_ns = base + (k < rem)`, so the substeps sum to the outer `dt` exactly
(`900 s` gives `3 x 300 s`, `3600 s` gives `12 x 300 s`) with no rounding
drift. The substep count is checked into `usize` and fails closed with
`HaresError::Equipment` when unrepresentable. The ceiling is driven by the
`dt: Duration` argument, never by `env.time_res`.

Control is re-evaluated on every substep (`update_control_with_inlet` at the
current condenser temperature, deadbands, `MutuallyExclusive`/`Simultaneous`,
`hp_only_mode`, `ModeOverride`, and the min-on/off timers), while the
once-per-step invariants resolve before the loop: the evaporator inlet (one
wet-bulb solve per outer step), the three `ScheduleSource` reads (so each
cursor advances once), the draw and mixing-valve invariants, the
grid/ZIP/voltage multipliers, and the psychrometric fractions. The COP and
capacity curves run per substep, and a non-finite COP fails closed through
`HaresError::InvariantViolation { check_name: "hpwh_cop_finite" }`.

The outer step publishes exact Joule-over-`dt` averages: every power, heat,
and gain channel accumulates `value_k * dt_sub_s` and divides once by the
outer `dt_s`, so a reported electric power is the energy-weighted mean of the
substeps rather than the final substep's value. On partitioned steps, the
published jacket loss power is the duration-weighted average of the pre-mixing
`StratifiedTank::applied_skin_loss_w` across substeps
(`sum(applied_skin_loss_w * dt_sub_s) / dt_s`), written to
`ThermalCategory::JacketLoss` when its magnitude exceeds `1e-3 W` and to the
node telemetry on every partitioned step (the single-substep `dt <= 300 s`
path retains post-mixing `StratifiedTank::skin_loss_w()` for bitwise parity).
The effective `tk::COP` is
`sum_delivered_hp_j / sum_comp_elec_j` clamped to `[0, 8]`, and the unclamped
`zone_heat_extraction_w = delivered_hp - compressor` is preserved. `step` and
`load_state` share one `aggregate_operating_mode` helper so both
`tk::OPERATING_MODE` and `core_output.state.operating_mode` restore the same
mode from the final-substep flags widened by any aggregated component draw,
keeping earlier activity visible when the final substep is off. Ports,
telemetry, the draw tracker, the `ctrl_load_fraction = 1.0` reset, and the
demand-response duration decrement commit once after the loop. The checkpoint versions are unchanged
(`CHECKPOINT_VERSION = 32`, `HPWH_CHECKPOINT_VERSION = 6`,
`STRATIFIED_TANK_CHECKPOINT_VERSION = 1`), and steady-state stepping
allocates nothing (stack-only substep accumulators and reused scratch
buffers).

Measured direction: the 300 s ceiling bounds a backup substep to
`4.5 kW * 300 s = 1.35 MJ` (about `+1.72 K` on 50 gal) and lets the
compressor start mid-draw. Every `dt <= 300 s` run is bitwise identical: the
60 s `resstock_2025_fleet` and 300 s `fleet_same_offset_300s` golden
manifests and all 13 60 s OCHRE parity fixtures are unchanged. The three
900 s `cz4a_ashp_hpwh` manifests move because their 900 s HPWH steps now
sub-step, and because the heat pump's evaporator cools its zone the movement
reaches the coupled HVAC and envelope ledgers as well. On `full_year_900s_dst`,
electric end-use energy (`total_energy_kwh.per_end_use`) moves as follows:
`water_heating` rises `1038.991` to `1057.977 kWh` (with peak water-heating
draw rising `0.6607` to `4.501 kW`), `hvac_heating` falls `4989.148` to
`4983.868 kWh`, and `hvac_cooling` falls `381.774` to `377.090 kWh` (the
corresponding envelope thermal loads `envelope_loads_kwh` move from
`10047.125` to `10034.294 kWh` for `hvac_heating_kwh` and from `372.560` to
`363.454 kWh` for `hvac_cooling_kwh`), while `unmet_load_hours` falls `191.0`
to `168.0`. On the two short windows (`weather_wrap_900s` and
`leap_year_february_900s`), electric `water_heating` moves by less than
`0.8 kWh`, electric `hvac_heating` by less than `0.9 kWh`, and envelope
thermal `hvac_heating_kwh` by less than `1.4 kWh`. The exact per-manifest
columns and metric deltas are recorded in `docs/python.md` under "Numeric
changes".

## Site-resolved barometric pressure follows the resolved elevation, not the parse-time placeholder

The ResStock simplified AMY CSV carries no barometric pressure column, so the
loader synthesizes the ISA standard-atmosphere pressure and previously baked
`101.325 kPa` at a `0.0 m` parse-time elevation into every row of
`WeatherTimeSeries::pressure_kpa`. Site resolution patched the elevation on
`WeatherMeta` afterward but left the shared, immutable pressure vector alone,
so every ResStock home simulated at sea level regardless of where it stood: a
home at `988.0092 m` ran about `12.6%` high in barometric pressure, and the
outdoor humidity ratio the psychrometrics derive from it was correspondingly
low.

A weather series now records the provenance of its pressure column.
`WeatherMeta::pressure_source` is `PressureSource::Explicit` when the per-row
values are authoritative (measured EPW/TMY3/PSM3 records, configured synthetic
weather, or caller-supplied programmatic series) and
`PressureSource::ElevationDerived` when the loader synthesized them from a
parse-time elevation placeholder (ResStock CSV). `WeatherTimeSeries::resample`
preserves the tag. Consumers resolve pressure from their own resolved site
elevation only for the elevation-derived case; an explicit vector is read
bitwise and a site override never rewrites it.

The pressure is derived from one helper,
`hares_physics::air_properties::standard_pressure_kpa`, which delegates to
`standard_pressure_pa` (ISO 2533:1975 section 2.7 Eq. 12 / U.S. Standard
Atmosphere 1976 Part 1 section 1.2.5 tropospheric constants, in the ASHRAE
Handbook of Fundamentals 2021 Ch. 1 Eq. 3 form). The previous private
`resstock_csv::isa_pressure_kpa` duplicate and its silent `1.0 kPa` floor are
deleted, so the parse-time and site-resolved pressures cannot drift apart.

Elevations are bounded once, at `[-500.0, 9000.0] m` and finite, by the shared
`is_valid_elevation_m` guard, and every boundary that admits an elevation fails
closed outside it: `SiteLocationOverride::validate`, HPXML `extract_site`
after unit conversion, `parse_resstock_csv_str`,
`parse_weather_override_location`, and `StepWeatherEvaluator::new` on the
resolved site. Raw EPW/TMY3/PSM3 file header elevations are left as their
files state them. The guard protects the ISA pressure and the Perez airmass
alike.

The site-resolved evaluation adds no per-step cost. `StepWeatherEvaluator::new`
evaluates `standard_pressure_kpa` once for an elevation-derived series and
stores the scalar; the step, the forcing table, and the initial zone moisture
read that scalar instead of the placeholder vector, with no per-step `pow`, no
allocation, no mutation or cloning of the shared `Arc<ParsedWeather>`, and no
change to the `ForcingRow` layout. The multi-elevation fleet key already
carries the resolved elevation bits, so homes sharing one weather handle still
share forcing tables exactly when their elevations agree.

## The ISO 13370 below-grade wall model remains the analytical ground oracle

A ground-coupled `FoundationWall` exchanges heat with the soil through a
path set by its burial depth, its build-up, and the exposed perimeter of
the slab or basement it bounds. Production HPXML below-grade walls now
couple to the compact 2D Kiva ground domain described below. ISO
13370:2017's below-grade wall equations
(`iso13370_foundation_wall_steady_state` and
`iso13370_foundation_wall_group_periodic`, `hares-physics::ground`) remain
the analytical oracle, and the HPXML parser builds the wall's real
construction from the declared `<FoundationWall>` rather than from OCHRE's
static soil construction-table rows.

The HPXML construction (`foundation_wall_thermal.rs`, `hares-input`) covers
all eight `<FoundationWall><Type>` structures with the OpenStudio-HPXML
v1.12.0 SI material properties. Typed solid concrete uses `1.802848875
W/(m*K)` (the HPXML `12.5 Btu*in/(h*ft^2*F)` declaration) while the slab
keeps `1.312675 W/(m*K)`: HPXML declares no universal concrete
conductivity and the two elements are different materials. A declared
`AssemblyEffectiveRValue` strips only the HPXML interior wall film
`0.119755 m^2*K/W` (0.68 h*ft^2*F/Btu), the structural wall, and the
interior finish; exterior and interior insulation `<Layer>` intervals
intersect the strip's height range, preserving exterior-versus-interior
mass ordering. The above-grade strip is the declared wall height minus the
burial depth, and it is emitted as a second `FoundationWall` boundary whose
`exterior` is outdoor. A connected slab's `exposed_fraction =
min(sum(connected slab exposed perimeter) / sum(connected ground wall gross
length), 1.0)` apportions the ground-coupled area before the split, so a
garage-adjacent or walkout wall carries only its exposed share. Only a wall
whose `exterior` is ground is split or scaled; a non-ground interzonal
or party wall keeps its full area and adjacency. Basement windows and doors
are reattached to the outdoor above-grade sibling so the natural-ventilation
openings keep an outdoor parent.

The below-grade ISO oracle forms `d_w = lambda_g (R_si_wall + R_wall + R_se)`
with the ISO wall film `R_si_wall = 0.13 m^2*K/W`, replaces `d_t` with `d_w`
when `d_w < d_t` (`d_eff = min(d_t, d_w)`, never the reverse), and reports
the massless fictitious soil resistance outside the real build-up as
`R_fictitious = 1 / U_bw - R_si_wall - R_wall`, with no separate exterior
film subtraction: the ground edge is a fixed-temperature node, matching the
slab kernel. That former ISO dwelling assembly emitted the wall
exterior-to-interior as `[massless R_fictitious, exterior insulation,
structural wall, interior insulation, interior finish]`, with zero exterior
film, so no `Soil-12in` capacitor or `*FicR` placeholder survived and the
soil mass was never double-counted. Production Kiva-coupled below-grade
walls keep their real typed layers and couple the exterior face to the 2D
soil domain directly, with no ISO soil resistance or `z_eq`.

Each member wall's own burial depth drives its steady-state `U_bw` in the
ISO oracle. The periodic coupling is the ISO Annex H whole-basement second
term, computed once per connected slab/basement group from the group's
exposed perimeter, resolved slab burial depth, and area-harmonic wall
resistance, then distributed to the member walls by their steady-state
conductance share. Multiplying the perimeter by the wall count would
double-count the basement periodic path (a six-wall basement would receive
six copies); the group total sums exactly with the slab's own first
periodic term. The group maps to one equivalent Kusuda depth
`z_eq = -delta ln(H_pe_group / H_ss_group)` in the oracle path; a finite
`z_eq` deeper than the wall is physically valid on a shallow wall and is
not rejected. The ISO oracle reports `R_total = 1 / U_bw` under
`RValueSource::FoundationWallIso13370`; a Kiva-coupled wall reports its
real layers under `RValueSource::KivaFoundationWall`, and the StarMesh
network keeps the convection-only interior film. Ground-coupled below-grade
walls are excluded from `EnvelopeScales` (matching slabs), and the
above-grade outdoor strip scales normally.

At the time of that ISO wall decision, routing the ground-coupled walls
through ISO soil resistance and restoring their above-grade strips removed
the legacy over-coupling, so the ground-coupled heating and cooling draws
moved toward the physical value. Nine of the eleven default golden
manifests re-captured (`consumer_shape_900s`, `der_pv_battery_900s`,
`der_pv_battery_ev_900s`, `economizer_shoulder_season`,
`fleet_mixed_offset`, `full_year_hourly`, `leap_year_february_900s`,
`month_boundary_billing_3600s`, and `weather_wrap_900s`); the DST
`full_year_900s_dst` re-captured under `-F dst`. `fleet_same_offset_300s`
(a building with neither a slab nor a ground-coupled wall) and
`resstock_2025_fleet` (three crawlspace homes with no conditioned slab)
stayed bitwise identical. See `docs/alignment/DIVERGENCES.md` D-048. The
production Kiva domain's measured impact is recorded below.

## Under-slab insulation sits below the concrete, and the StarMesh surface injection is exact

Two slab-assembly decisions follow from the same single-source-of-truth
rule.

First, `kiva_slab_layers` (`hares-core::dwelling::envelope_lut`) places
the whole-slab insulation in the exterior massless layer on the cold side
of the concrete capacitor, leaving only the carpet above the concrete:
`[whole-slab insulation, concrete, carpet]`. No massless ISO soil layer is
emitted beside it, because the coupled 2D Kiva ground domain owns the soil;
the concrete mass stays thermally coupled to the room instead of being
split off from it by insulation above it, matching OpenStudio-HPXML's
`apply_kiva_foundation_slab` exterior-to-interior stack.

Second, every conditioned interior RC surface in StarMesh mode receives the
exact Schur/Norton injection of its floating surface node
(`BuildingRC::surface_schur_maps`): the reduced weights `W_I` and the
Thevenin terms are computed once at assembly using one `G_FF` LU
factorization per component and one solve per mapped surface, the
surface's existing input column is filled with `W_I[:, s] / C_i`, and its
interior radiant fraction is one so solar and radiant ports deposit once
into that column. This replaces the two-path convection-only divider,
which ignored the surface-to-star radiation path (`G_rad`); it adds no
state, no input column, and no hot-loop allocation. `ScriptF`,
unconditioned-zone surfaces, and massless non-ground boundaries keep the
established divider.

Because the exact injection has a direct zone-air component, the zone-air
balance accounting (`ZoneExchangeRow::env_col_coeffs`) now includes every input column
with a nonzero `B_d` row, so the direct Norton surface columns add no
spurious `zone_air_balance_residual_w`.

The original floor-only projection addressed a sunlit floor warmer than the
indoor air while its concrete core was still colder, using a conservative
backward-Euler TARP upward term above the A-matrix's frozen winter downward
`0.948 W/(m^2*K)` film. The next section records the generalization of that
projection to a unified two-sided TARP correction across every conditioned
interior RC surface. The pre-projection input vector still rides the thermal
snapshot as `floor_buoyancy_pre_u` (the field name retained for compatibility)
so the first post-restore ideal-capacity solve matches the continuous run;
design-day window solar follows the same prepared interior distribution as
the runtime, and design-day equipment autosizing
(`autosize_design_day_heating` / `autosize_design_day_cooling`) runs the same
projection and ideal-capacity fold against a scratch copy of the solver (the
`dc_gain_autosize` entry points do not apply the projection).

## Unified two-sided StarMesh Schur/Norton interior TARP convection

Every conditioned interior RC surface in StarMesh mode shares one interior
convection model: `InteriorConvectionSurface` carries the exact Schur/Norton
surface reconstruction, the surface area, the outward-normal tilt, the static
ASHRAE Simple film the A-matrix freezes, and the self Thevenin resistance.
`InteriorConvectionPrepared` (`hares-physics/src/film_coefficients.rs`) holds
the prepared interior TARP enhanced/reduced slopes matching EnergyPlus
`CalcASHRAEDetailedIntConvCoeff` and clamps the coefficient from below at
`TARP_LOW_H_CONV_LIMIT_W_M2_K = 0.1` (`DataHeatBalance.hh` `LowHConvLimit`).
Vertical surfaces use 1.31; non-vertical surfaces select the enhanced
`9.482 / (7.238 - |cos(tilt)|)` or reduced `1.810 / (1.382 + |cos(tilt)|)`
branch from the sign of `(T_air - T_surface) * cos(tilt_outward)` so floors,
ceilings, walls, and tilted surfaces all follow the same signed-cosine rule.

The projection applies `delta_h = h_live - h_static` as an equal-and-opposite
transfer between the surface and zone-air input columns, so the First Law
holds exactly. The backward-Euler balance

```
x + r_eff * A * (h_live(x) - h_static) * x = x0
```

is solved by `solve_interior_tarp_convection` in the cube-root coordinate
with a safeguarded Newton solve and an explicit residual check. The Thevenin
condition `1 - r_eff * A * h_static > 0` guarantees a positive coefficient for
every positive `h_live`, making both `h_live > h_static` and
`h_live < h_static` unconditionally stable at any timestep; the root always
preserves the sign of the unaugmented difference. There is no activation
threshold and no withheld negative correction, so walls and ceilings at low
delta-T and sunlit warm surfaces both correct the frozen film.

For uncoupled solves, the `N_surf x N_surf` port interaction response
`R_port` and the unit transfer responses are precomputed at construction for
the base model and each scheduled-flow variant, adding zero Woodbury columns
(so Cases 195 and 395 remain zero-column-coupling controls). When column
couplings are active, the same response matrix is assembled from the active
Woodbury transfer responses. A deterministic damped Newton solve converges
the coupled multi-surface system against an explicit flux residual, with the
bounded Gauss-Seidel solve retained as a fallback. Both paths fail closed with a typed error on invalid
resistance, Thevenin violation, or non-convergence. The ideal-capacity solve
folds the nonlinear transfer into its target zone input with a fused
block-ordered Newton solve and the nested safeguarded capacity root as a
fail-closed fallback; design-day sizing uses the same fold. The inside-face
boundary diagnostic reconstructs the same Schur surface and evaluates the
same prepared TARP coefficient.

The dead explicit `PerStepTarp` runtime path is retired: `FilmCoefficientModel`,
`InteriorConvectionInjection`, diagonal convection coupling entries, and the
legacy identity-coupled stepping branches are removed.
`ThermalSnapshot::last_diag_coupling` remains in the v11 snapshot wire
layout for schema compatibility, is always serialized as `None`, and fails
closed at restore if a payload supplies `Some(_)`; the schema versions stay
`CHECKPOINT_VERSION = 45`, `THERMAL_SNAPSHOT_SCHEMA_VERSION = 11`, and
`ENVELOPE_VERSION = 4`.

## An inter-zone boundary's exterior face radiates to the adjacent zone's star node, and the enclosed-zone ScriptF wiring includes the garage

In the production StarMesh assembly every enclosed zone carries a star
node, and each surface's interior face connects to it with the linearised
radiative conductance `G_rad = h_rad(e) * A`. The StarMesh loop, however,
connected only the boundaries whose interior side sits in the zone; a
non-same-zone inter-zone boundary's exterior face (a foundation ceiling, an
attic floor, a garage ceiling, or a garage wall facing another enclosed
zone) kept the convection-only exterior film `1 / h_conv` with no longwave
term. The crawlspace floor's reduced A-matrix resistance therefore read
`1.888 m^2*K/W` where the combined convection-plus-longwave film reads
`0.997 m^2*K/W` (about 1.9x too insulating), the garage walls were
similarly over-insulating, and the roof-to-attic-floor longwave path
(including a radiant barrier's effect) was severed.

The exterior face now connects its `outer_surface_node` to the adjacent
zone's `star_node` with the same linearised conductance, at the resolved
exterior emissivity: `0.90` for an opaque face, `0.84` for fenestration,
and `0.05` for an attic face behind a radiant barrier. Both nodes are
capacitance-free floating nodes, reduced out by `reduce_floating_nodes()`,
so the production StarMesh change adds zero RC state variables and composes
with the floating-node Schur partition. The exterior film splits into a
convection half plus the floating radiation edge exactly as the interior
film already did; `r_outer_half_m2_k_w` mirrors the interior film fold so
the reported half-resistance stays exact, and `n_cap_nodes` subtracts the
outer surface node alongside the interior one so
`BoundaryDiagnostic::n_rc_nodes` stays exact and an all-massless inter-zone
boundary assembles without panicking. The reported `r_total_m2_k_w` and the
`ResolvedBoundary::r_effective_m2k_w` / `films_m2k_w` read-back remain the
convection-only conduction series; the longwave conductance rides only the
assembled A-matrix.

Source: in its optional `internal_radiation_method="linear"` mode, OCHRE
connects every surface to its zone's `-rad` star node with
`radiation_res = 1 / (4 * e_factor * t_ref^3)` at `t_ref = 20 C` and
removes the star node by the star-mesh transform
(`vendors/OCHRE/ochre/Models/Envelope.py:522-523, 1056-1059`), with the
exterior emissivity defaulting to `0.05` for an attic radiant barrier and
`0.90` otherwise (`Envelope.py:220-228`). OCHRE's default mode (and the
mode used to generate the parity corpus) is
`internal_radiation_method="full"` (full `T^4` interior radiation).
EnergyPlus forms the surface-to-star longwave exchange in
`InitInteriorRadExchange`. HARES's pre-change path omitted the edge on the
exterior side, so this change aligns HARES with both references rather than
diverging from them.

The direction of the delta: the restored longwave coupling raises the
effective conductance across every non-same-zone inter-zone boundary, so a
conditioned zone loses more heat to its unconditioned neighbour in winter
and gains more in summer. The nine default manifests with an enclosed
unconditioned zone and the DST manifest re-capture; `fleet_same_offset_300s`
(no enclosed unconditioned zone) and `resstock_2025_fleet` stay bitwise
identical. The measured movements are in `docs/python.md`.

The enclosed-zone predicate `include_interior_lwr` also matches
`ZoneType::Garage`, so a garage joins the attic and the foundation as an
enclosed zone. In the experimental `ScriptF` path this wires the garage's
material nodes and its inter-zone exterior faces, so its radiant and solar
gain distributes area-weighted to its surfaces. Production `StarMesh`
keeps its indoor-only material-node surface wiring: an enclosed
unconditioned zone's surfaces (attic, garage, foundation) share the zone
sensible input and its `last_u` layout is unchanged, while every
`SpaceKind::Indoor` zone (conditioned or floating unconditioned) and both
faces of an indoor-to-indoor `InterzonePartition` participate in interior
convection, LWR, and interior solar distribution. The experimental
`ScriptF` interior-LWR path is completed alongside: unconditioned material
nodes receive their `inner_wiring` and inter-zone boundaries their
`outer_wiring` `B_c` columns and `surfaces_by_zone` registration; and
`BoundaryDiagnosticInfo::RCNode`, `interior_convection_surfaces`, and the
Schur surface wiring guard explicitly on `is_indoor_interior` so the extended
wiring never leaks unconditioned enclosed-zone surfaces into indoor
diagnostics.

## Ducted ideal-mode equipment sizes from the pre-DSE demand

The ideal-capacity solve returns the served zone's post-DSE sensible
demand: the watts the zone must receive to land on the target after the
duct routing splits them. That post-DSE value stays the dispatch
contract end to end: `ControlSignal::IdealCapacity` and the cached
`ideal_capacity_w` carry post-DSE served-zone sensible watts across
`ThermalSolver::solve_ideal_capacity_for_target`, `SolverFeedbackActor`,
and the sequential HVAC allocation, none of which divide by the duct
distribution efficiency (DSE) or overwrite the signal on application.
The equipment side inverts once, through the single canonical helper
`HvacEquipment::pre_dse_capacity_w`
(`crates/hares-equipment/src/hvac/duct_distribution.rs`): at
`dse >= 1.0` (ducts in the served zone) it returns the load bit for
bit, at `0 < dse < 1` it divides and caps to `signum * f64::MAX` on
overflow, and when `dse <= 0.0`, `dse` is non-finite, or `zone_load_w`
is non-finite it fails closed with `0.0 W`, the same fail-closed
contract a zero declared load fraction follows.
`has_served_zone_delivery` requires a positive effective DSE, so every
furnace, heat pump, and cooling core preview and delivery predicate
agrees with the committing pass.

Every ideal-mode consumer sizes from the inverted demand: the simple
heating duty for gas and electric furnaces (a bit-for-bit identity on
boilers and baseboards, whose effective DSE is 1.0), the heat pump
heater's step compute, control resolution, staging refresh, and the
operable-window delivery predicates, and the cooling core's coil
capacity point, performance, and staging refresh. The routing sends
the `(1 - dse)` share of gross equipment output to the duct zone under
`ThermalCategory::DuctLoss`. With available capacity, fan-free heating
closes the solved post-DSE sensible demand exactly, and a heat-pump
backup residual subtracts blower heat before filling the remaining
demand. Other fan-powered heating retains that heat. When the live dynamic
duct model is active, `pre_dse_capacity_w` returns the served-zone demand
unchanged and the static DSE pre-division is never applied: the equipment
inverts the signed served-zone demand through the coupled duct forward
model itself, including return-plenum conduction, leakage, and mechanical
imbalance, so the physical duct losses and regain are solved once. The
static `AlreadyModeled` and `Credit` tiers keep the pre-DSE inversion
contract described here. On cooling the
inverted pre-DSE net-sensible request is further inverted through coil
`SHR`, economizer credit, and fan heat as described below; after routing,
the served zone's net sensible delivery closes the original demand.
Heating-side fan-heat inversion stays a separate follow-up across all
`dse`; cooling `SHR` and fan-heat inversion are completed by the
class-wide net-sensible ideal-capacity section below.

Before the change the equipment consumed the post-DSE demand directly
and delivered only `dse * Q_zone_net`: ducted homes drooped up to
1.9 C below their heating setpoint, sized variable-speed stages one
bracket low, and starved emergency resistance backup exactly when
`C_hp * dse < Q_zone_net <= C_hp` (the heat pump alone could meet the
zone load but not the gross demand its ducts waste).

Reference: OCHRE solves the ideal capacity across the duct split
directly, so the solved equipment output is what the equipment
delivers before the zone fractions divide it ("h_desired should be
equal to self.delivered_heat",
`vendors/OCHRE/ochre/Equipment/HVAC.py:411-429` with the quote at
HVAC.py:421, the zone-fraction distribution at HVAC.py:418-419 and
HVAC.py:565). EnergyPlus sizes
the unitary system's coil from the zone load and applies duct losses
to the delivered air stream (`UnitarySystem.cc:11734-11863`,
`DuctLoss.cc:495-506`), and OpenStudio-HPXML divides the zone load by
the ASHRAE 152 duct efficiency before the equipment equations
(`hvac.rb:5551-5625`, `airflow.rb:558-595`).

Measured direction of the delta: the ten ducted coarse-timestep golden
manifests listed in [docs/python.md](python.md) under "Numeric
changes" re-capture against `0e649e7cd`. Year-scale unmet load drops
across all three full-year fixtures (`full_year_hourly` 983.0 to
333.0 h, `full_year_900s_dst` 166.75 to 78.25 h, and
`consumer_shape_900s` 91.25 to 88.0 h), drops 6.25 to 6.0 h on
`der_pv_battery_ev_900s`, clears to 0.0 h on all three short winter
fixtures (`month_boundary_billing_3600s` 35.0 to 0.0 h,
`leap_year_february_900s` 2.25 to 0.0 h, `weather_wrap_900s` 2.25 to
0.0 h), and holds on the other three moved manifests. The
`fleet_same_offset_300s` and `resstock_2025_fleet` manifests stay
bitwise identical, and all 13 Rust OCHRE parity fixtures remain
unchanged.

## Cooling ideal-capacity inversion closes net sensible demand across every DX class

`ControlSignal::IdealCapacity` stays the signed post-DSE served-zone net
sensible demand. Cooling equipment of every DX class (`AirConditioner`,
`RoomAC`, `ASHP Cooler`, `MSHP Cooler`, `GSHP Cooler`, `WSHP Cooler`)
inverts it exactly through `crates/hares-equipment/src/hvac/ideal_cooling.rs`:
the signed delivery `D(T, s, E, H) = s * max(T - E, 0) + min(T, E) - H`
nets coil sensible cooling, economizer free-cooling credit `E`, and blower
plus outdoor-air fan shaft heat `H` (stage blower power follows the cubic
affinity law). Single-speed and below-low cycling solve the piecewise
linear inverse with the single-speed and multi-stage cap-versus-startup
orders preserved; variable-speed ideal solves the exact bracket root of the
piecewise delivery equation `N(f) = request` with interpolated bracket
capacity `T = b(f)` clamped to the capacity ceiling, covering free-cooling,
capped, and DX-plus-economizer pieces, selecting the lowest-stage root on a
non-monotonic bracket and saturating at the reachable bracket maximum;
discrete multi-stage ideal partitions at the capacity ceiling and economizer
crossing and solves the exact quadratic on the DX-plus-economizer segment.
The solver reuses stack-bounded stage `CoilResult` values, previews startup
without mutating the timer, and preserves the post-economizer compressor
runtime fraction for crankcase suppression and the companion interlock.
`IdealHvac` applies the same net-sensible inversion
(`shr - rated_eir * fan_power_ratio`) in `step_inner` for ideal-capacity
cooling, and `THERMAL_OUTPUT_W` is fan-inclusive (`coil_w + fan_heat_w` in
`thermal_flows_for_delivered`). Control passes clear the signed request when
they disarm the comfort target, and `save_state` persists the current request
directly so an immediate restore and re-save cannot erase it. `IdealHvac`
checkpoints carry the source
step's delivered coil capacity, fan heat, operating mode, and runtime
ideal-capacity mode, so restore reproduces the source step's sensible and
latent split and fan-heat accounting bit-for-bit for both ideal and
curve-corrected non-ideal steps instead of re-deriving output from an armed
request. Because the
persisted cooling request changed from gross coil capacity to
target-filtered net-sensible served-zone demand and the checkpoint now
carries the delivered step output and mode, `IdealHvac` checkpoints advance
from version `2` to `3`; at the default `shr = 1.0, fan_power_ratio = 0.0`
the inversion factor is exactly one and the legacy path is 0-ULP unchanged.
`AC_CHECKPOINT_VERSION` stays `7`.

## Room AC nameplate ratings include the fans, so the separate blower defaults to zero

A Room AC nameplate EER/CEER rating already includes its evaporator and
condenser fans, so `CoolingCore::init_from_typed` initializes
`fan_power_w_per_m3_s` to `0.0` when `RoomAcConfig.fan_power_w_per_m3_s`
is absent. An explicit finite non-negative SI override is validated and
honored, and re-initialization clears any prior override. Central air
conditioners and heat pumps keep their configured fan power and design
airflow. This removes the phantom separate fan draw and fan heat that
otherwise inflated Room AC electric input and netted against cooling,
without changing any Python API or stub.

## The thermostat's minimum setpoint gap is analytical, and strictly inverted HPXML pairs reconcile to the midpoint

Two thermostat decisions follow from the same alignment with
OpenStudio-HPXML's setpoint handling.

First, the minimum cooling-minus-heating separation every validation,
initialization, runtime signal, and diagnostic requires is
`ThermostatConfig::min_setpoint_gap_c()`, not a fixed multiple of the
hysteresis. With the switching convention
`turn_on = setpoint - dir*hysteresis*(1 - offset)` and
`turn_off = setpoint + dir*hysteresis*offset`, the heating turn-off edge
meets the cooling turn-on edge when
`cooling - heating = (2*offset - 1)*hysteresis`, so the analytical minimum
that prevents simultaneous heating and cooling eligibility is `0` for
`offset <= 0.5` (every non-inverted pair satisfies it) and
`(2*offset - 1)*hysteresis` above. The previous hardcoded
`2 * hysteresis` floor had no switching-band meaning: at the OCHRE default
offset `0.2` it demanded `2.0 C` of separation where the bands already
separate any non-inverted pair, silently lowering heating setpoints by
`0.17` to `1.00 C` on valid homes and counting false
`cross_tier_deadband_events` on them. A runtime
`ControlSignal::ThermalSetpoint` that carries its own `deadband_c`
validates against that explicit band instead of the analytical minimum;
the analytical minimum reads the live configured hysteresis, so no
checkpointed field is added.

Second, an HPXML pair whose cooling setpoint sits below its heating
setpoint in a given hour is a strict inversion, and OpenStudio-HPXML
accepts it: the minimum gap is `0 C` and the inverted pair reconciles to
the exact midpoint `0.5 * (heating + cooling)`
(`HPXMLtoOpenStudio/resources/hvac.rb:1652-1773`). HARES applies the same
rule in `resolve_hvac` (`ThermalSetpoints::reconcile_inverted_to_midpoint`)
across the weekday and weekend profiles and in
`determine_initial_indoor_temp_c` for the hour-0 pair, so an inverted home
starts around the midpoint instead of above the cooling turn-on.
OpenStudio-HPXML's `apply_setpoints` also branches on the calendar season
(`HeatingSeason` / `CoolingSeason`), one-sidedly clamping the off-season
axis on heating-only and cooling-only days; HARES does not currently model
those branches, applying the overlapping-season midpoint rule uniformly
across the resolved 24-hour weekday and weekend profiles. Equipment
initialization validates every pair against
`min_setpoint_gap_c()` (an explicit configured `deadband_c` honored) and
widens a pair below that minimum to the required separation, symmetrically
around the midpoint when no axis is a named constant and on the unnamed
axis alone otherwise; at the default offset the resolved midpoint pair
passes verbatim. At HPXML resolution, equal and non-inverted pairs
(however narrow) pass through verbatim: HARES no longer widens a narrow
pair to a symmetric band. OCHRE differs by design: it separates any pair
within `1 C` to the midpoint `+/- 0.5 C` (`schedule.py:620-629`,
`Deadband Temperature (C)` default `1` in `HVAC.py:218`), a fixed-gap rule
OpenStudio-HPXML does not apply. On the inverted
`resstock_bldg0112631_24h` fixture (`72 F / 68 F`) that leaves OCHRE at
`20.611 / 21.611 C` and HARES at the midpoint `21.111 / 21.111 C`; the
resulting HVAC energy (`59.2372 kWh` against OCHRE `44.6493 kWh`,
`+32.7 %`) and peak power (`0.9210 kW` against OCHRE `0.5147 kW`,
`+78.9 %`) divergence is recorded as D-052 in
`docs/alignment/DIVERGENCES.md` and locked two-sided in
`tests/parity/metrics.rs`, not tuned away.

Reconciliation is recorded, never silent: the dwelling carries the
`SetpointReconciliation` diagnostic with the original and reconciled
weekday and weekend profiles, and resolution logs a `tracing` warning
with the inverted-hour count and worst inversion, while no
fleet-degrading warning is emitted. The pure arithmetic is IEEE-754
adds, subtracts, multiplies and compares only, so `CHECKPOINT_VERSION`
(`34`) and every per-equipment checkpoint version are unchanged.

## Instantaneous panel capacity references 100% of the main breaker

`ElectricalService::nominal_capacity_va(voltage_pu)` returns the
instantaneous nominal apparent-power capacity
`I_main * power_voltage_factor_v() * voltage_pu` in volt-amperes,
referenced to 100% of the declared `main_breaker_a` with no hidden
derate. NEC 2023 (Articles 100, 210.20(A), 215.2(A)(1), 215.3 and
230.42(A)(1)) and UL 489 apply an 80% factor only to sustained loads of
3 hours or longer; instantaneous whole-panel peaks are evaluated against
the full breaker rating. Consumers that plan sustained loads apply the
80% continuous planning margin explicitly at their own seam: the helper
never bakes one into instantaneous capacity, so a hidden derate cannot
double-apply downstream.

The voltage factor is the service's own unity-power-factor voltage
(line-to-line for split phase, line-to-neutral for single phase, and
`sqrt(3) * V_LL` for a balanced three-phase wye), so a 100 A main
breaker is 24 kVA instantaneous on a 120/240 V split-phase service and
`100 * sqrt(3) * 400` VA on a 230/400 V three-phase wye. A service that
declares no `main_breaker_a` has no capacity (`None`), not a default;
zero per-unit voltage (a dead bus) is zero capacity, not a failure.

## Instantaneous panel headroom is the full-rating margin on two SI channels

The instantaneous panel headroom channels reference the same 100% main
breaker basis as `ElectricalService::nominal_capacity_va`, not the 80%
continuous planning margin. NEC 2023 (Articles 100, 210.20(A), 215.2(A)(1),
215.3 and 230.42(A)(1)) and UL 489 apply the 80% factor only to sustained
loads of three hours or longer; instantaneous whole-panel peaks are evaluated
against the full breaker rating. The 80% planning margin is a separate
sustained-load convention that downstream planners apply explicitly at their
own seam, so it is documented here rather than baked into a hidden derate.

For a declared `main_breaker_a`, a completed step (`initialized`), the raw
utility voltage `v_pu = latest_env.grid.voltage_pu`, and the retained
aggregate solved nets `(P, Q)` in watts and reactive volt-amperes
(import-positive), the two channels are:

```text
S_cap        = main_breaker_a * power_voltage_factor_v() * v_pu   [VA]
headroom_va  = S_cap - libm::hypot(P, Q)                          [VA]
headroom_w   = sqrt((S_cap - |Q|) * (S_cap + |Q|)) - P            [W]
```

`headroom_w` is the further unity-power-factor active import available at the
current reactive power before reaching the apparent-power circle. The
radicand is factored so the exact boundary `|Q| == S_cap` yields zero rather
than rounding-noise `NaN`, and so neither term squares into overflow near the
circle. `headroom_va` is the bidirectional apparent-power thermal margin: it
goes negative on import overload, reverse-power export overload, and reactive
overload alike. `headroom_w` is `NaN` once `|Q| > S_cap` because no active
power can satisfy the circle at that reactive power; the apparent margin is
still finite negative.

Both channels share one guard order:

1. Before the first completed step, when no main breaker is declared, or when
   `v_pu`, `P` or `Q` is non-finite or `v_pu` is negative, both channels are
   `NaN`.
2. When `v_pu == 0.0` (including `-0.0`), matching `GridState::grid_outage()`,
   both channels are exactly `0.0`. This covers a dead bus and an islanded
   bus alike because the utility service voltage is the reference, never the
   island-formed bus voltage.
3. Otherwise the formulas above apply, including the `NaN` active margin when
   `|Q| > S_cap`.

`panel_headroom_w` (`Unit::Watt`) and `panel_headroom_va` (`Unit::VoltAmpere`)
are exposed on `DwellingTelemetry`, resolved in the zero-allocation
`ObservationPlan` jump table, and computed by one pure helper shared by the
telemetry snapshot and the live `Dwelling::observe_into` executor. They derive
from live dwelling state (the retained solved electrical nets, the raw grid
voltage and the live `electrical_service`) rather than completed-step
diagnostics, so they are not step-derived and stay readable immediately after
a restore or a live `upgrade_panel` call between steps. The raw
`latest_env.grid.voltage_pu` is read, not the island-formed bus voltage, so an
islanded outage reports the zeroed pair rather than island capacity. No
default `hares-output` report column is added: existing runs keep their
bitwise output parity.

## Air-source heat pump crankcase heating is owned by the heating side with an overlap-only companion interlock

The crankcase heater is a standby resistive load that keeps the shared
compressor sump warm whenever outdoor air is below the equipment's
activation threshold and the compressor is not running. HARES now follows
the EnergyPlus and OpenStudio-HPXML equation in one shared helper
(`crates/hares-equipment/src/hvac/crankcase.rs`): when the rated power is
finite and positive, outdoor air is finite and below the threshold, and the
optional quadratic capacity curve `[c0, c1, c2]` evaluates non-negative,
the draw is `rated_w * curve_factor * (1 - max(heating_rtf, cooling_rtf))`
with both runtime fractions clamped to `[0, 1]`. A non-positive rated
or non-finite rated power, non-finite outdoor air, a NaN threshold, or
outdoor air at or above the threshold returns zero.

Ownership follows the physical compressor's operating axis. A paired or
heating-only air-source heat pump (ASHP, 50 W default at a 10.0 C
threshold; MSHP, 15 W default at 0.0 C) assigns the crankcase heater to
`HeatPumpHeater` on `EndUse::HVAC_HEATING` and leaves the paired cooler at
0 W, so the load is billed once where the compressor belongs. A
cooling-only air-source heat pump assigns it to `HpCooler` on
`EndUse::HVAC_COOLING`. Direct `HeatPumpCoolerConfig` construction defaults
to 0 W because it cannot know whether a paired heater owns the compressor;
the HPXML cooling-only path supplies the defaults above explicitly, while a
direct cooling-only caller enables the draw with explicit
`crankcase_heater_w`. A standalone central air conditioner keeps the 50 W
default with a 12.8 C direct-construction threshold and the 12.78 C HPXML
threshold; a room air conditioner defaults to 0 W; ground- and water-source
heat pumps disable the heater with an explicit zero and reject any explicit
positive watts fail-closed at initialization and resolution. HPXML
`<HeatPump>` accepts both the standard
`<extension><CrankcaseHeaterPowerWatts>` and the direct
`<CrankcaseHeaterWatts>`; a present direct value takes precedence over the
extension value, and negative or non-finite values are rejected
fail-closed. HPXML rejects positive GSHP/WSHP watts at both resolution and
initialization, while programmatic positive GSHP/WSHP watts are rejected at
initialization. An air-source heat pump config marked `is_mini_split = true`
takes the mini-split crankcase defaults (15 W / 0 C on the heating side and
the 0 C threshold on the cooler side).

During economizer free cooling, the delivered cooling runtime fraction
scales by the residual DX load fraction (zero when the economizer covers
the entire stage load), so a fully covered step reports the compressor off
and keeps the crankcase energized. `HeatPumpHeater` evaluates the draw
with the final post-duty, post-demand-response and post-`PowerLimit`
compressor runtime fraction
(ER-only operation has a zero heating runtime fraction, so the crankcase
remains energized, matching the EnergyPlus compressor lockout). The draw
follows bus energization, energized-fraction availability, nominal-draw
accounting and the resistive `(V / V0)^2` voltage response, contributes
zero reactive power and zero indoor sensible heat, and is not scaled by
the served-zone `space_fraction` while the unit is active
(`space_fraction > 0.0`); a zero `space_fraction` holds the unit in
`Standby` and draws 0 W. It publishes `CRANKCASE_KW` telemetry in
SI watts and a verbosity-8 `Crankcase Power (kW)` column; `MAIN_POWER_KW`
and COP remain compressor-only.

A paired cooler and heater share one physical compressor, so a cooler's
delivered compressor runtime fraction suppresses the heater's crankcase
draw through `max(heating_rtf, cooling_rtf)`. With default thresholds the
cooling lockout (`10.0 C` ASHP, `10.0 C` MSHP) is at or above the crankcase
threshold (`10.0 C` ASHP, `0.0 C` MSHP), so cooling and crankcase heating
can never overlap: roster planning leaves the companion map empty, the
equipment execution order is bitwise unchanged, and the step pipeline does
no extra work. When a custom configuration genuinely overlaps
(`cooling_min_oat_c < crankcase_threshold_c`), roster planning orders the
cooler before the heater and forwards the cooler's delivered compressor
runtime fraction (or zero after a failed or rolled-back cooler step) into
the heater, which consumes and clears the transient companion input at the
start of `compute_step` so an early return cannot leak it into a later
step. Pairing uses only the explicit `compressor_pair_id` hook; zone
equality, names, ranks and adjacency are never inferred. Two same-axis
units sharing one non-empty identifier fail closed, and an overlapping
heater/cooler pair fails closed naming the need for explicit matching
identifiers or distinct identifiers for separate physical compressors only
when an unidentified opposite-axis unit has no matched counterpart. A
matched pair is exempt from the unidentified-overlap failure. Non-overlapping
defaults, single-mode units with no
overlapping unidentified opposite-axis unit, and explicit half-pairs
(including after a partner is removed mid-run) remain accepted without cost.

`EnvironmentState` carries no companion runtime field. `CHECKPOINT_VERSION`
stays at `36`, `PINNED_SCHEMA_SHA256` and every per-equipment checkpoint
version stay unchanged, and `load_state` resets the transient crankcase
draw and companion runtime fraction.

## HVAC blower electric power follows the cubic affinity law with one shared design airflow

Forced-air HVAC blowers now follow the fan affinity law
(`crates/hares-equipment/src/hvac/staging.rs`):

```text
fan_power_w(q) = (q / q_design)^2 * fan_power_w_per_m3_s * q
```

with explicit multiplication (no `powi`) and an exact bitwise linear
short-circuit at `q == q_design` (and while `q_design <= 0.0`), so a
single-speed unit or a paired unit at its shared design point keeps its
rated draw at 0 ULP. Non-positive flow or specific fan power returns zero.
In ideal discrete multi-stage mode (`is_ideal_discrete`),
`blend_discrete_stage_fan_power_w` evaluates each bracketing stage's
full-on fan power through the same law and blends linearly, so that staged
path inherits cubic scaling without Jensen bias. Each stage coil evaluates
its entering air with that stage's own full-on fan shaft heat, and the
resulting stage SHRs blend by corrected capacity; the metered fan draw is
the linear stage blend.

Every forced-air typed config (`CentralAirConditionerConfig`,
`RoomAcConfig`, `GasFurnaceConfig`, `ElectricFurnaceConfig` and
`HeatPumpCommonConfig`) carries an optional `design_airflow_m3_s` override
with SI `DescribeFields` metadata. Initialization rejects an explicit
non-finite or non-positive value and an explicit value below the unit's
own maximum primary-stage airflow by more than `1e-6` relative, and
defaults an absent value to that own maximum.

A heating and cooling unit that share one air handler run against one
physical blower. Immediately before equipment construction, `Dwelling`
resolves `Q_design = max(Q_heat_max, Q_cool_max)` once from the final
effective post-autosize, post-override merged configs. The resolution uses
only primary heating and cooling stages (backup capacity, separate backup
furnaces and economizer outdoor-air flow are excluded) and only explicit
physical pairing identities: paired HPXML heat pumps matched one-to-one by
the shared heat-pump system identifier (or the deterministic paired
element token when a `<HeatPump>` omits its identifier), programmatic
heat-pump pairs matched one-to-one by their shared explicit
`compressor_pair_id`, and non-backup HPXML furnaces paired one-to-one with
central air conditioners sharing one `DistributionSystem/@idref`. Zone
equality, equipment names and sequence ranks are never used as pairing
evidence. Missing, unpaired or ambiguous identities fall back to each
unit's own maximum airflow, and an explicit
caller `design_airflow_m3_s` always wins over the derived value.

An absolute `fan_power_w` declaration is normalized at the unit's own
maximum primary-stage airflow, `Q_own_max = C_own_max * airflow_m3_s_per_w`,
where `C_own_max = max_capacity_w * (1 + CC_CHARGE_DEFECT * charge_defect_ratio)`
(`CC_CHARGE_DEFECT = 0.9`) for DX equipment and unadjusted `max_capacity_w`
for furnaces (`max(rated capacity, primary-stage capacities)` for furnaces;
the maximum primary stage or rated capacity for DX units), as
`fan_power_w_per_m3_s = P_abs / Q_own_max`. On a
shared air handler with `Q_design > Q_own_max`, the fan curve evaluates at
the unit's own max stage as `P(Q_own_max) = P_abs * (Q_own_max /
Q_design)^2` (for example, a staged furnace rated 8 kW with a 10 kW top
stage and `P_abs = 400 W` draws 400 W at 10 kW and 204.8 W at 8 kW; with
`Q_design = 2 * Q_own_max` it draws 100 W at `Q_own_max`).

During ER-only heating, the indoor fans size their airflow from the full
primary heating design capacity (`max(heating_capacities_w)`, never Stage 0
and never backup capacity) multiplied by the part-load ratio, consistently
in the step and in both delivery previews; during `HeatingHPAndER` the
selected compressor stage airflow governs. The economizer outdoor-air
damper penalty remains the linear incremental term
`oa_flow * fan_power_w_per_m3_s`
(`linear_fan_power_w`) so the cubic law is not applied across the combined
coil and damper flow, while the cooling coil's entering-air shaft heat
routes through the cubic `fan_power_w`. `design_airflow_m3_s` is immutable
initialization config and adds no checkpoint state; `CHECKPOINT_VERSION`
and every per-equipment version stay unchanged.

## Ceiling fans follow the OpenStudio-HPXML cooling-month duty rule

A ceiling fan's nominal annual energy is resolved from the HPXML `<CeilingFan>`
entry and then scaled by the climate's cooling months. OpenStudio-HPXML
`hvac.rb` and `defaults.rb` define the fan algebra and the cooling-month rule:
the fan runs at full monthly shape only in months whose mean dry-bulb is
strictly above 63.0 F, and the annual duty factor is the unweighted mean of
the twelve monthly mask values, `sum(months) / 12.0`. Scaling the annual
energy by that duty factor before schedule normalization keeps the daily shape
intact while removing the months the climate does not cool (a 0/12 climate
yields a clean `0.0 W` design level with no divide-by-zero). The rule applies
to the regional climate, not to the run window, so a short winter simulation
still sees the home's true cooling-season fan power.

The weather side derives the mask from the dwelling's full-year weather
series. `WeatherTimeSeries::monthly_avg_dry_bulb_c` returns twelve calendar
month means: unstamped full-year native-step series reuse the shared EPW
monthly aggregator, while stamped series group each record by the calendar
month of the interval it covers, handling leap years, sub-hourly records, and
`IntervalEnd` records whose closing instant falls on a month boundary. A
series with fewer than twelve populated calendar months returns `None`;
climate is never inferred from a partial run slice or an annual mean
substitution. `ceiling_fan_months_from_monthly_dry_bulb` then applies the
strict `temperature_c_to_f(t_c) > 63.0` threshold to each monthly mean.

Schedule injection applies the duty factor once for `Ceiling Fan` across all
three resolution tiers: the detailed CSV column, the HPXML simple profile
(explicit twelve month multipliers when present, else the climate mask), and
a cloned default profile carrying the climate mask. The mask travels in a
small schedule-injection context built by `Dwelling::build_from_blueprint`
from the dwelling's weather, so the shared `Arc<ParsedDefaults>` is never
mutated; a climate-dependent fan whose weather lacks full-year monthly
averages fails assembly closed with an error naming `Ceiling Fan`. An explicit
`max_electric_power_w` remains authoritative, `UsageMultiplier` stays
runtime-only and is applied once by `ScheduledLoad`, and the runtime
`month_multiplier_*` controls of D-013 are unchanged. No sibling scheduled
load, `ScheduledLoad`, or `Default Schedule Parameters.csv` entry receives
the climate rule.

HPXML ceiling fan resolution also follows OpenStudio-HPXML's input priority.
`<LabelEnergyUse>` wins over `<Airflow><Efficiency>`: with label energy use
`p_w` the annual energy is `count * p_w * 10.5 * 365.0 / 1000.0` kWh, and
without it the fan's airflow efficiency gives
`count * (3000.0 / efficiency_cfm_per_w) * 10.5 * 365.0 / 1000.0`, defaulting
to 42.6 W (equivalently `3000.0 / 42.6 cfm/W`) when both are omitted.
`NumberofResidents == 0` emits a zero-energy `Ceiling Fan` spec so a CSV column
cannot resurrect an active fan. An omitted `<Count>` defaults to raw
`NumberofBedrooms + 1.0`, using a dedicated raw-bedroom helper so sibling
appliance formulas keep their occupant-adjusted bedroom count. An absent
`Lighting/extension/CeilingFanMonthlyScheduleMultipliers` array is not
inserted as an empty `month_multipliers` parameter, so the schedule resolver
can see its absence and fall back to the climate mask.

Measured direction of the delta: the 2/12, 5/12, and 9/12 month regimes match
the OpenStudio-HPXML design levels (27.22, 68.05, and 122.49 kWh/yr at
70.4 cfm/W). The committed `fleet_mixed_offset` and `fleet_same_offset_300s`
manifests re-capture with lower ceiling fan energy and second-order thermal
coupling to heating, cooling, internal gains, peak power, comfort, and unmet
hours. `resstock_2025_fleet` stays bitwise identical and is not touched:
the affected home's pre-existing attic-geometry warning marks it degraded,
so the fleet excludes the whole home from the aggregate fold and its fan
changes do not reach the products. The other six manifests, including
`full_year_900s_dst` under the `dst` feature, also remain
0-ULP unchanged, and `CHECKPOINT_VERSION` stays at `36`.

## HPXML PV systems resolve to roof or ground NOCT, physical IAM, and the PVWatts part-load inverter

HPXML `<PVSystem>` entries previously resolved with no array type (so a roof
array silently took the open-rack 45 C NOCT), no incidence-angle modifier, and
a flat scalar inverter efficiency with a 1:1 DC:AC rating, overpredicting
generation relative to OpenStudio-HPXML and EnergyPlus PVWatts. The resolver
now applies the HPXML defaults while leaving direct `PvConfig`, `DcPvConfig`,
and Python `PV(...)` defaults untouched.

- **Array type and NOCT:** `Roof` (explicit or omitted `<Location>`) resolves
  to `array_type: "RoofMounted"` (derived NOCT 49 C) and `Ground` or `Other`
  resolves to `array_type: "OpenRack"` (derived NOCT 45 C), with `noct_c` left
  unset so the array type remains authoritative. OpenStudio-HPXML branches
  only on roof versus ground, so HPXML `Other` takes the open-rack mapping.
- **Optical IAM:** every HPXML array enables the existing
  `PvIamConfig::Physical` modifier with `n = 1.526` for `Standard`, `ThinFilm`,
  or omitted `<ModuleType>` and `n = 1.3` for `Premium`, `k_per_m = 4.0`, and
  `thickness_m = 0.002`. De Soto Fresnel beam transmittance plus the
  Brandemuehl-Beckman effective diffuse and ground angles matches the PVWatts
  v7/v8 optical approach; its diffuse and ground incidence-angle attenuation
  sits about 0.5 % below PVWatts v5's diffuse modifier, and the Premium index
  approximates the antireflective glazing Sjerps-Koomen value. No new IAM
  variant or harvest branch was added.
- **Thermal residual:** cell temperature stays the steady-state SAM-NOCT model
  rather than PVWatts's transient `pvwatts_celltemp` filter. That steady-state
  versus transient residual is deliberate and unchanged.
- **Inverter:** a resolved HPXML efficiency at or below 0.995 (including the
  default 0.96 when `<InverterEfficiency>` is omitted) emits
  `inverter_model: PvWatts { nominal_efficiency, dc_ac_ratio: 1.10 }` with
  `inverter_efficiency: None`. The PVWatts curve
  `eta = (A * plr + B / plr + C) * nominal_efficiency / eta_ref`
  (`A = -0.0162`, `B = -0.0059`, `C = 0.9858`, `eta_ref = 0.9637`) is lowered
  algebraically at initialization into the existing Sandia quadratic
  (`P_dc0 = P_ac0 / nominal_efficiency`, `P_s0 = r0 * P_dc0`,
  `C0 = (nominal_efficiency / eta_ref) * A / P_dc0`), so runtime evaluation
  adds no curve variant or hot-loop branch and `dc_from_ac` stays an exact
  allocation-free inverse. `nominal_efficiency` is bounded at 0.995,
  conservatively below the approximately 0.997364 value whose peak efficiency
  reaches unity, so every accepted curve satisfies the First Law.
- **Rating and overrides:** the resolver keeps `inverter_capacity_w` as
  explicit `<Inverter><MaxPowerOutput>` or `None`, never pre-baking
  `capacity_w / 1.10`. `PvConfig::effective_inverter_capacity_w` resolves an
  omitted rating to `total_dc / dc_ac_ratio` on the PVWatts path and to
  `total_dc` otherwise (preserving the direct API 1:1 default).
  On the active electrical path and whenever an explicit rating is
  configured, `PV::init_typed` unifies the curve's `P_ac0`, the stored
  `inverter_capacity_w`, the omitted `inverter_capacity_va`, and the IEEE
  1547 Volt-Watt and frequency-Watt active-power base on that one rating.
  The inactive legacy scalar path with no explicit rating retains its
  nameplate-times-efficiency droop base so direct API behavior stays
  unchanged. Dwelling-level `capacity_w` overrides therefore rescale the
  derived rating, while explicit inverter ratings and overrides stay
  authoritative.
- **Idealized efficiencies and fail-closed values:** an explicit HPXML
  `<InverterEfficiency>` in `(0.995, 1.0]` cannot be represented by the
  PVWatts curve, so resolution emits the flat scalar `inverter_efficiency`
  with `inverter_model` unset and pushes a structured warning naming the PV
  system, the declared value, and the 0.995 First-Law bound. Non-finite,
  non-positive, above-one, or unparseable values fail closed with an
  `InvalidField` naming the inverter element.
- **Shared multi-PV-system inverter residual:** HPXML can attach multiple
  `<PVSystem>` entries to one `<Inverter>` (`base-pv-battery.xml`). HARES
  resolves each system into its own typed PV equipment, so each derives its
  own inverter rating from its own DC capacity when `<MaxPowerOutput>` is
  omitted. A shared-inverter residual against one aggregated inverter remains
  and is pinned by `der_pv_battery_900s`.

Measured direction of the delta: `consumer_shape_900s`,
`der_pv_battery_900s`, `der_pv_battery_ev_900s`, and `fleet_mixed_offset`
home 2 re-capture with lower PV generation and shifted net energy, peak
export, net battery end-use energy (positive net charging), and renewable
fraction; `resstock_2025_fleet` stays bitwise identical and is not touched
because the affected home's pre-existing attic-geometry warning marks it
degraded and excludes the whole home from the aggregate fold. The seven
remaining manifests (`economizer_shoulder_season`, `full_year_900s_dst`
under the `dst` feature, `full_year_hourly`, `leap_year_february_900s`,
`month_boundary_billing_3600s`, `resstock_2025_fleet`, and
`weather_wrap_900s`) stay 0-ULP unchanged. All 13 Rust OCHRE parity
fixtures and the Python OCHRE parity suite pass with zero regressions and
no tolerance widening, and `CHECKPOINT_VERSION` stays at `36`.

## The standard AirFilm table is the single source for declared assembly R stripping

The OpenStudio-HPXML v1.9 combined standard `AirFilm` resistance
(`HPXMLtoOpenStudio/resources/materials.rb`) is the one film convention
HARES uses when a declared HPXML `AssemblyEffectiveRValue` is turned into
material resistance. `crates/hares-physics/src/film_coefficients.rs`
exposes it as `standard_combined_air_film_r(StandardAirFilmBoundary)`,
keyed by the boundary's actual `AirFilmBoundaryType`, tilt, `FloorOrCeiling`,
and `exterior_adjacent` flag rather than a `ZoneLabel` or boundary-name
list. The IP constants are 0.197 (`Outside`), 0.68 (`Vertical`), 0.61
(`FlatEnhanced`), and 0.92 (`FlatReduced`); sloped roofs average the exact
exponential correlations `0.002 * exp(0.0398 * pitch_deg) + 0.608` and
`0.32 * exp(-0.0154 * pitch_deg) + 0.6` in IP before conversion. Each IP
quantity is converted to SI per face (`r_value_ip_to_si`) and the faces
are then summed: vertical walls, rim joists, and doors get `Vertical`
inside plus either `Outside` or `Vertical` outside (typed or ground
foundation walls and fenestration have separate production paths);
roofs get the averaged slope correlation inside plus `Outside` outside (the
skylight variant shares that arithmetic but production fenestration bypasses
it); `Floor` takes
`FloorAverage` on both faces when `FloorOrCeiling::Ceiling` and
`FlatReduced` plus `Outside` or `FlatReduced` when `FloorOrCeiling::Floor`;
and a slab takes `FlatReduced` on the interior face only. The exponential
terms use `libm::exp` for deterministic arithmetic. The verified SI oracles
are 0.15445 for an exterior wall, 0.23951 for an inter-zone vertical wall,
0.26945 for an attic ceiling, 0.32404 for a floor over a garage, 0.16942
for a flat roof, and 0.160288 for a 6:12 sloped roof (m^2*K/W).

Production boundary assembly (`crates/hares-core/src/dwelling/envelope_lut.rs`)
computes this standard film sum once per boundary. LUT row selection receives
it through `EnvelopeLookup::lookup_with_standard_films`, and layer scaling
uses the same sum directly, so a declared assembly R selects the nearest row
in the same standard-film convention and scales the matched row by
`k = (declared R - standard_films) / sum(row layer resistances)`. A
`NominalRValue` layer sum is already material-only and
selects against the row's material R with zero film adjustment. The legacy
`EnvelopeLookup::lookup`, `lookup_with_policy`, and `convention_films` entry
points remain compatibility wrappers over the old OCHRE two-constant
convention (0.1585 m^2*K/W for walls and roofs, 0.2642 m^2*K/W for
floor/ceiling names) for
existing callers; production assembly never uses them. On `RCPath::FallbackR`
the material-only resistance is `declared - standard_films` rather than
the old runtime convection-only `declared - r_film_int - r_film_ext`, and
the `.max(1e-6)` clamp is gone: a non-finite declared R fails closed with
an error naming the boundary and declared value, and a declared R at or
below the standard film sum fails closed with an error that also names the
film sum. `boundary_rc.rs` adds the runtime convection-only films once to
that material-only fallback resistance.

The standard-film ownership predicate leaves usable explicit material
layers, fenestration Step 1, slab boundaries, and typed or ground-coupled
foundation walls untouched. `CHECKPOINT_VERSION` stays 36 and no persisted
state changes. BESTEST boundaries carry explicit material layers, so all
ten active BESTEST cases remain bitwise identical; `tests/bestest/mod.rs`
pins every `run_case` metric's exact `f64::to_bits()` value as the
explicit-material zero-ULP lock, to be re-measured deliberately whenever
exterior or ground physics change. The `cz4a_ashp_hpwh` per-step
diagnostics snapshot
(`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is re-captured
with the declared-R movement (first step `zone1_temp_c` 17.9885 to
17.9886, `zone2_temp_c` -4.0957 to -4.0977, `opaque_solar_lwr_w`
-10145.5 to -10145.9 W).

## PermanentSpa direct loads fail closed

A standalone HPXML `PermanentSpa` resolves its own `Pumps/Pump` and `Heater`
annual loads, while a spa referencing a pool through `AttachedToPool`
inherits the pool's resolved loads. A spa that declares both
`AttachedToPool` and direct loads is rejected fail-closed, and any declared
pump or heater whose annual load cannot be resolved is rejected rather than
skipped so a usable sibling cannot mask it. A direct-load failure reports
the direct-load path and system identifier instead of blaming an absent
`AttachedToPool`.

## Persistent HVAC controller capabilities gate remote demand response without altering thermostat physics

HPXML 4.x gives `HVACControl` an optional `ConnectedDevice` child with a
required `IsConnected` and an optional `DemandResponseCapability`. OCHRE has
no per-unit controller connectivity, wiring or remote demand-response
addressability state and does not read those elements, so its demand-response
signals apply to any served HVAC unit. HARES parses the declaration once from
the HPXML `BuildingDetails` XML under `find_hvac_control` and persists it per
thermostat-owning unit. Missing `ConnectedDevice` resolves to
`Unspecified { Unspecified }`; `IsConnected=false` resolves to `Conventional`,
whose effective remote addressability is `NotAddressable`; `IsConnected=true`
with `DemandResponseCapability` true, false or absent resolves to `Smart` with
`Addressable`, `NotAddressable` or `Unspecified` respectively. A missing or
non-boolean `IsConnected`, a non-boolean `DemandResponseCapability`, and
`IsConnected=false` with `DemandResponseCapability=true` fail closed as HPXML
parse errors. `ControlType` and `CommunicationProtocol` are ignored, and line
voltage is never inferred from the equipment class or distribution type.

The persistent controller metadata keeps connectivity and wiring orthogonal.
`Conventional + Addressable` is unrepresentable by construction: a
conventional thermostat has no nested remote-addressability field, an update
asking for both is rejected, and upgrading `Conventional` to `Smart` without
naming `remote_dr_addressable` yields `Smart { NotAddressable }` rather than
silently enrolling the home in utility demand response. Declaring or
preserving `Addressable` on equipment that lacks
`ControlCapabilities::DEMAND_RESPONSE` (including `IdealHvac`) fails closed,
so an all-HVAC update over a mixed roster rejects atomically before any unit
changes. `deadband_precision_c` is the existing configured thermostat
hysteresis, not the active event band: any supplied value must be finite and
non-negative. When an update actually changes the configured band, the
candidate must pass the thermostat class band range and satisfy the required
setpoint gap on the current scheduled pair: cycling units enforce the live
analytical minimum `ThermostatConfig::min_setpoint_gap_c()`, whereas
`IdealHvac` establishes explicit-band provenance on a configured-band
transition and enforces the full candidate band as the required setpoint gap
(matching an explicitly configured `deadband_c`, and persisting that provenance
across checkpoints). Naming a `deadband_precision_c` equal to the current
configured band is not a band transition: it skips the band-transition gap
check and preserves an `IdealHvac` unit's implicit analytical provenance even
when another capability field changes in the same update, and an update whose
resolved controller already matches the current state is a no-op returning
false or zero without recording a replay blocker.
Explicit event bands persist in `RuntimeSetpointOverride.deadband_c`, survive
a configured-band update, and release back to the new configured baseline.
Live controller mutations apply no physics or state perturbation: thermal and
electrical solver state, RNG, clock, schedule cursors, static and runtime
setpoints, active event bands, cycle and lockout timers, and active
demand-response state are untouched, and toggling smart connectivity or wiring
never changes the switching band. Empty updates are rejected, and an effective
change refreshes the resolved-model entry and records the equipment-changed
replay blocker once.

Remote demand-response addressability is enforced by one shared equipment
gate called from both `validate_signal` and `apply_control` after the static
capability check and numeric-bounds validation. Only a `DemandResponse`
signal that resolves through `demand_response_command` to a level other than
`Normal` is active curtailment; after those earlier checks pass, `Normal` and
a zero duration always pass the addressability gate as a harmless release,
even on an explicitly not-addressable unit.
Legacy `Unspecified` controllers continue to accept demand response so
existing homes retain their behavior. Named validation and named dispatch to
an explicitly not-addressable unit fail closed. A statically supported,
numerically valid broadcast `ByEndUse` active demand-response signal treats
each matched not-addressable HVAC unit as structured expected non-delivery:
the unit is skipped without
incrementing `rejected_control_signals`, without emitting a warning, and
without entering the cross-pass priority ledger, so a later lower-priority
local comfort control still reaches it. The skip count is exposed as the
transient per-step telemetry field `dr_non_addressable_signals` and the
per-equipment telemetry vector `equipment_remote_dr_addressable` (`1.0`
addressable, `0.0` explicitly not addressable, `NaN` for unspecified HVAC and
non-HVAC equipment), with matching `ObservationPlan` channels
`dr_non_addressable_signals` and `remote_dr_addressable[Name]`. The transient
count resets on assembly, checkpoint restore, and each step.

The simple-heating HVAC classes track a finite demand-response duration and
decrement it once at step end, matching the other DR-capable HVAC cores. HVAC
checkpoint restore validates the decoded controller metadata, support,
configured band, runtime event band, hysteresis consistency and any
demand-response duration before mutating any field. Per-equipment checkpoint
versions advance for the added persisted fields: baseboard `3 -> 4`, furnace
`4 -> 5`, boiler `5 -> 6`, air conditioner `7 -> 8`, heater `8 -> 9` and
ideal HVAC `3 -> 4`. The global `CHECKPOINT_VERSION` stays `36` and no
`Equipment::resolved_parameters()` entry changes. Every pre-existing fixture
used by the golden manifests resolves to unspecified controller metadata,
leaving those manifests 0-ULP unchanged in both the default and `-F dst` runs.

## Terrain- and height-corrected dynamic DOE-2 exterior convection with a certified skin solve

The static exterior film is built once per boundary from the site's resolved
terrain class (D-008), the surface's OpenStudio-HPXML / EnergyPlus centroid
height, and the terrain- and height-corrected annual-average local wind
(`terrain_wind_speed_for_class`). The DOE-2 baseline composes the MoWITT
windward/horizontal and leeward correlations with TARP natural convection and
HARES's ASHRAE 2005 material roughness factor (D-010). Window Step-1
`r_glass + Ri + Ro = 1 / U` decomposition, the `T_sky` estimation, and the
opaque-surface default exterior longwave emissivity 0.9 are unchanged; outdoor
fenestration later
joined the live exterior balance with a site-average combined film baseline
and Woodbury conductance residual (D-023, D-026, D-064). That baseline's
linearised radiation uses the programmatically supplied Boundary emittance,
defaulting to the 0.84 glass value; HPXML and synthetic windows currently
always leave it unset and take that default. The experimental ScriptF window
interior-LWR split divides the interior film into the assembled boundary
series (glass, interior film, and baseline exterior film).

Each timestep evaluates live exterior convection from the current wind and
direction (MoWITT forced `3.26 * V^0.89` windward/horizontal and
`3.55 * V^0.617` leeward through `libm::pow`, with the surface's local wind
factor already applied and EnergyPlus's inclusive 90.001 degree windward
incidence boundary), dynamic TARP buoyancy selected by the signed outward
`cos(tilt)` and the live surface-minus-air difference in the signed cube-root
coordinate (via pinned deterministic `libm::cbrt`), and the roughness multiplier
applied to the forced excess.
`PreparedExteriorSurface` stays within four 64-byte cache lines and keeps the
construction-derived convection inputs (local wind factor, roughness factor,
signed-tilt natural-convection slopes, azimuth, and baseline conductance), the
exact forced coefficient memoized on the wind bits, and an exact-bit
per-surface evaluation memo covering eliminated-skin, direct-node, and live
window surfaces (cleared on checkpoint restore so work-accounting counters
match a fresh process). Construction-time window constants (the zone-side
resistance, baseline exterior film and conductance, and emissivity-sigma) live
in a compact sidecar table parallel to `config.exterior_surfaces`, and the
sub-floor exterior-film fallback warning is emitted once at construction while
the per-step diagnostic flag records whether it was used. The live coefficient and its analytic surface-temperature
derivative are built by `ExteriorConvectionPrepared`, which precomputes the
signed natural-convection slopes and roughness factor once per surface. The
skin bracket cube roots are memoized on the outdoor air-temperature bits.
Eliminated-skin surfaces (`rad_frac > 0`) solve the exact balance
`T_s = t_init + (Q_solar + Q_lwr(T_s) + DeltaQ_conv(T_s)) * rad_res`, where
`DeltaQ_conv(T_s) = (G_live(T_s) - G_base) * (T_air - T_s)`, in the signed
cube-root coordinate `y = cbrt(T_s - T_air)`. That coordinate makes the TARP
natural term linear in `|y|`, removing the cube root from every Newton
iteration while preserving the balance. The initial Newton seed is derived
deterministically from the persisted exterior surface temperature and current
outdoor air temperature, so a fresh-process checkpoint restore reproduces the
continuous trajectory bitwise. An exact-input skin point memo only skips
recomputation when the environment bits, RC node temperature bits, and
persisted warm surface temperature all repeat; its presence cannot change the
certified result. Local certified Newton attempts, with a second Newton
refinement when the first tolerance bracket misses, certify nearby roots with
tolerance-width brackets of exact Kelvin width `<= 1e-10 K`. When they cannot
certify promptly, an early-certified Newton continuation reuses those evaluated
points and mirrors the full-bracket iteration sequence, evaluating only the
lower wide-bracket endpoint to establish bracket orientation. If the
continuation cannot certify, the allocation-free
`safeguarded_newton_with_stats_early_certification` kernel solves the
`[-100, 200] C` bracket with `x_tol = 1e-10 K` and `max_iter = 128`, analytic
residual and derivative with the dynamic-convection derivative, bisection
fallback at the zero-difference cube-root derivative singularity, and
fail-closed errors carrying surface ID and solve context. The certified bracket
width is converted to a Kelvin upper bound for `max_skin_bracket_k`.
State-dependent skin damping candidates above the static upper bound are
evaluated in `build_coupling` against the active flow model's `B_eff`, and
gains above the 0.15 dimensionless feedback-gain threshold enter the
semi-implicit diagonal as a zero-at-fixed-point coupling, so steady injection
is unchanged while a high-wind light outer node stays linearly stable. Failed
`integrate_inner` steps restore the pre-step exterior warm-start temperatures
before returning so checkpointed `lwr_t_prev_c` never advances on error. No
A-matrix is rebuilt, and the hot loop allocates nothing.

Outdoor window surfaces solve the series balance
`T_s = T_ext + (T_zone - T_ext) / (1 + R * h_out(T_s))` in the signed
cube-root coordinate `y = cbrt(T_s - T_ext)` with the shared allocation-free
bracketed safeguarded-Newton kernel in `hares_physics::scalar_solver`, passing
separate residual-only bracket-endpoint and derivative-carrying interior hooks
with `(t_surface_c, h_out)` context, certifying a `<= 1e-13 K` temperature
bracket and evaluating DOE-2 convection at the live local wind plus the exact
linearised longwave at the programmatically supplied Boundary emittance
(defaulting to the 0.84 glass value; HPXML and synthetic windows currently
always use it) without per-iteration cube roots. The exact-input
window memo keys on `(t_ext, wind_speed, wind_dir, t_zone)` (sky temperature
does not enter the skin solve) and caches its derived conductance residual
and `U_live / h_out_live` ratio so memo hits repeat the same bits without
recomputing the divisions and subtraction.

Direct-node opaque surfaces (`rad_frac == 0`) evaluate the full `T^4` LWR
diagnostic, linearised radiative coupling, and live DOE-2 convection at the
current node temperature with pinned deterministic `libm::cbrt` (memoized on
exact `(t_ext, t_sky, wind_speed, wind_dir, t_node)` bits) and inject
`DeltaG * (T_air - T_node)` explicitly into the node input; the semi-implicit
coupling carries only positive radiative damping. Per-model zero-transfer
input columns are precomputed once at construction; `build_coupling` validates
each raw candidate before omitting an inert zero-transfer column, keeps
`coupling_buf`, `last_coupling`, and the committed Woodbury products aligned
on the active columns only, and preserves the inert-only two-term balance gain
layout. Diagnostics replace the old
iteration-cap and lag counters with `skin_solver_iterations` (zero on exact
memo hits), `skin_solver_memo_hits`, `skin_solver_full_bracket_fallbacks`,
`max_skin_bracket_k`, and `max_skin_residual_k` across the solver, capture
cache, and component gains.
`EnvIdentity` and `AirflowIdentity` continue to key on wind speed and
direction. `CHECKPOINT_VERSION = 36`, `THERMAL_SNAPSHOT_SCHEMA_VERSION = 5`,
and `HARESFS\0 ENVELOPE_VERSION = 3` are unchanged.

Measured direction of the delta against `dd5cd4c8a`: all 12 committed golden
manifests were re-captured from a clean committed checkout (`git_dirty: false`
at `59c7892db`, identical under default and `-F dst` `compare-all`);
representative movements are `full_year_hourly` gross consumption `9233.0695`
to `9332.7577 kWh` and cooling COP `1.3234` to `1.4565` (comfort `8552.0` and
unmet `208.0 h` unchanged); `full_year_900s_dst` (`-F dst`) gross consumption
`11097.4653` to `11281.3761 kWh`, cooling COP `2.6820` to `2.6960`, heating
COP `2.0020` to `2.0024`, comfort `8677.0` to `8665.5 h`, and unmet `83.0` to
`94.5 h`; `consumer_shape_900s` gross consumption `12153.7531` to `12291.6335
kWh`, cooling COP `2.3863` to `2.4299`, comfort `8680.5` to `8671.0 h`, and
unmet `79.5` to `89.0 h`; and `fleet_same_offset_300s` home net energy
`36.6002` to `38.3815`, `47.4467` to `48.4733`, and `39.7078` to `41.5391
kWh` (the full 12-manifest ledger is in `docs/python.md` under "Numeric
changes"). All 13 Rust parity fixtures pass; the `resstock_bldg0112631_24h`
recorded HVAC actual moves `59.2372` to `57.1752 kWh` (`0.9210` to `0.9207 kW`
peak), and the `cz4a_ashp_hpwh_active` unconditioned attic residual moves
`1.017` to `1.251 C`, inside the fixture's `1.4 C` measured-residual band for
the calm-wind TARP natural branch at 0.0 m/s first-hour wind versus the static
wind-averaged film. The conditioned comparison against OCHRE is diagnostic for
the attic: OCHRE freezes the attic-roof exterior film at `0.067285 m^2*K/W`
(`h_ext = 14.8622 W/(m^2*K)`), so the warm-season attic MAE against that
reference moved from 1.62 to 3.73 C in spring and from 2.07 to 4.57 C in
summer, with the remaining baseline residual also carrying the deliberate
divergences in D-008, D-009, D-010, D-025, and D-031.
`tests/conditioned_oracle.rs` no longer gates on an OCHRE attic MAE; it
enforces ideal-mode scheduled comfort-band and setpoint tracking, dynamic-mode
setpoint telemetry, seasonal HVAC activation, and physical attic coupling
invariants, while the attic equations are pinned against an independent
EnergyPlus/ASHRAE steady-state balance in
`attic_steady_state_matches_energyplus_surface_and_zone_balances` and the real
HPXML roof wiring in
`beopt_attic_roofs_wire_suburban_centroid_wind_and_roughness`. The balance
check claims equation-level fidelity to EnergyPlus and OpenStudio-HPXML
correlations plus independent balance closure; no whole-house EnergyPlus
simulation was run for comparison. Python OCHRE parity passes (62 passed, 10
strict xfails across the full `-m ochre` suite): the 24 h HARES records move
`22.8496` to `21.8109 kWh` heating and `44.2570` to `43.2183 kWh` total with
water heating `11.3668 kWh` unchanged, and the 48 h thermal trace moves
`22.4363` to `20.4142 kWh` heating, `2.1654` to `2.1927 C` worst-6 h,
`0.4102` to `0.4461 C` mean, `1.0704` to `1.0684 C` overnight worst, and
`0.4112` to `0.4235 C` overnight mean. The 10 active BESTEST cases are
re-pinned exactly in `tests/bestest/mod.rs`; the ASHRAE 140 Annex B8 bands are
unchanged, and out-of-band metrics carry measured drift baselines. The
`cz4a_ashp_hpwh` diagnostics snapshot is re-captured (`17.9886` to `17.9895 C`
zone 1, `-4.0977` to `-4.0088 C` zone 2, `-10145.9` to `-10195.6 W` opaque
solar plus longwave, last step `electrical_net_w` `2820.0071` to `2810.4949
W`). The paired release benchmark against `dd5cd4c8a` (three interleaved
rounds, median head/base ratios) measures
`thermal_step/full_step_6_surfaces_15min` `1.1528` (`406.9` to `469.1 ns`),
`prepare_solve_integrate/six_surfaces_15min` `1.1629` (`406.6` to `471.0 ns`),
`window_distribution/four_window_zone_15min` `0.9900` (`452.4` to `447.0 ns`),
`single_building/30_day` `1.1289` (`388.6` to `435.8 ms`), and
`single_building/1_year` `1.1380` (`4.332` to `4.926 s`), all within the 20
percent release ceiling. See `docs/alignment/DIVERGENCES.md` D-064.

## Dynamic ducts resolve the return plenum, airstream, duct zone, and mechanical imbalance

`crates/hares-physics/src/duct_model.rs` implements one zero-allocation
coupled forward and inverse duct model shared by cooling and heating
equipment. For a prepared stage with full-on dry-air mass flow `m_on`,
supply and return conductances `UA_s` and `UA_r`, and leakage fractions
`f_s` and `f_r`, preparation validates the geometry and evaluates the two
duct effectiveness exponentials exactly once:
`B_s = exp(-UA_s / (m_on * cp))`, `B_r = exp(-UA_r / (m_on * cp))`, and
`k = B_s - f_s`. A stage whose `k` is not strictly positive, whose
conductance or flow is non-finite, or whose leakage leaves `[0, 1)` fails
closed with a typed error.

The on-cycle forward model couples the upstream return plenum, the supply
airstream, and the unconditioned duct zone. With
`delta = T_dz - T_in` and full-on signed airstream heat `Q_on` (coil,
blower, in-series emergency resistance, and active resistive defrost
terms), the return-plenum rise is
`delta_T_rp = ((1 - B_r) + f_r) * delta` and the supply-air state is
`T_sa = T_in + delta_T_rp + Q_on / (m_on * cp)`. The supply conduction
coefficient is
`C_conduction = m_on * cp * ((1 - B_s) + k * ((1 - B_r) + f_r)) * delta`,
and the duct-zone on-cycle gain is
`DZ_on = (1 - B_s + f_s) * m_on * cp * (T_sa - T_dz) + (1 - B_r) * m_on * cp * (T_in - T_dz)`.
The exact sensible identity
`A_on + DZ_on = Q_on + (f_r - f_s) * m_on * cp * delta` closes to better
than `1e-12 W` across balanced, supply-only, exhaust-only, duct-pressurized,
and duct-depressurized regimes. Latent heat is
`Q_air_latent = (1 - f_s) * G_l(plr)` for the served zone and
`DZ_latent = f_s * (G_l(plr) + r * m_on * h_fg * (W_in - W_dz))` for the
duct zone, with the corresponding moisture flow dividing by `h_fg` so the
humidity port conserves water exactly.

Part-load composition separates the average airstream output from fan
runtime. The fan runtime fraction is `r = clamp(plr / plf(plr), 0, 1)`,
while the average sensible airstream is
`Q_air_sensible = k * G_s(plr) + r * C_conduction` and the duct-zone gain
is `DZ_sensible = r * DZ_on`. Mechanical ventilation and duct leakage share
one general imbalance composition: for a fan-off infiltration flow `Q_inf`
and baseline supply and exhaust flows `(S0, E0)`, adding the duct imbalance
`x = r * K` to the supply or exhaust leg gives
`delta_q(r) = (F - F0) + Q_inf^2 / (Q_inf + I) - Q_inf^2 / (Q_inf + I0)`,
with `F = max(S, E)`, `I = |S - E|`, and the `Q_inf == 0` limit handled
explicitly. The outdoor sensible and moisture load
`rho_out * delta_q(r) * cp * (T_out - T_in)` and
`rho_out * delta_q(r) * (W_out - W_in)` reaches the conditioned zone, and
direct interzone mixing is linear in `r`. Outdoor makeup reaches a
depressurized duct zone (`f_r > f_s`) and is zero for a pressurized duct
zone (`f_s > f_r`), the direction-aware First-Law choice recorded as D-066
in [DIVERGENCES.md](alignment/DIVERGENCES.md).

The inverse solver is unified behind the same committing forward function.
When `plr == rtf` and the mechanical baseline is balanced, it solves the
quadratic
`K * (A + B_out * K) * r^2 + (A * Q_inf - K * Z) * r - Z * Q_inf = 0`
with explicit `K == 0`, `B_out == 0`, `Q_inf == 0`, and linear-degeneracy
handling, numerically stable Citardauq roots, a forward residual check, the
smallest admissible root in `[0, 1]`, and the concave stationary peak
`r_star = (Q_inf / K) * (sqrt(B_out * K / (A + B_out * K)) - 1)` when it
lies in `(0, 1)`. With `PLF != 1.0` or an unbalanced baseline `(S0, E0)`,
the solver partitions `[0, 1]` at the PLF clamp bounds, capacity caps, the
mechanical-imbalance crossover `x = I0`, and model critical points, then
uses deterministic zero-allocation closed-form or bracketed roots with a
final forward residual check. Cold-snap negative delivery fails closed to
an affine emergency-resistance backup: with `k > 0`, the heater runs the
heat pump at full PLR and its resolved runtime fraction, then computes
`Q_er_req = (Z - Q_cond(Q_hp + Q_fan, full PLR)) / (B_s - f_s)` clamped to
`[0, Q_er_max]`, holding off when even the maximum backup leaves net
delivery non-positive. The backup equation includes `defrost_resistive_thermal_w`
and `continuous_defrost_thermal_w` while preserving
`defrost_power_capacity_w` for compressor power, and is continuous at
`Q_er_req == 0`. Cooling composes per-stage airflow and cubic blower power
through stack-allocated `IdealStageEvaluation` values, reuses the existing
`ideal_stage_cache` without duplicating coil or psychrometric solves, and
never pre-divides the served demand by a static DSE while dynamic ducts are
active. `IdealStageCacheKey` is unchanged. When a single-airstream heating
or cooling request exceeds the reachable delivery, equipment commits the best
reachable operating point rather than defaulting to full runtime. This
includes interior peaks caused by duct-driven infiltration and
caller-supplied PLF curves. Supplemental resistance instead follows the
full-on affine backup rule above.

The live context crosses the equipment boundary as a `Copy`
`DuctStepContext`. `MechanicalVentilationParams` carries a config-only
`MechanicalVentilationDirection` derived from `VentilationConfig`
(`resolved_mechanical_direction`, with `Unknown` for raw unbalanced
configurations without a declared ventilation type); the field is never
checkpointed and `THERMAL_SNAPSHOT_SCHEMA_VERSION` stays `5`.
`ThermalSolver::last_prepared_duct_step_context` returns the prepared
context and `Equipment::set_duct_step_context` forwards it to every HVAC
wrapper. `step_pipeline.rs` injects each required prepared, re-prepared, or
lightweight preview context before ideal evaluation, including the first
post-restore step. On the production StarMesh path, a lightweight
state-neutral preview supplies the same context before a natural-ventilation
HVAC call preview without duplicating the full prepare, and the committing
prepare still delivers its final context on both calling and idle steps. When
a calling step's final committing prepare ends with the windows closed, the
lightweight preview skips the open-window airflow-network solve and the
closed commit returns before `model.solve_step`. Input validation still runs
in the same typed-error order through the preview and the committing
prepare, and non-convergence still fails closed whenever the AFN solve runs.
ScriptF and other non-StarMesh configurations keep the legacy open-preview
prepare followed by the closed committing prepare. A dynamic unit that is
evaluated without a received context fails closed with a typed error rather
than silently assuming a default airflow. A restored unit clears its context
until the next prepared or lightweight preview context.

`CHECKPOINT_VERSION` stays `36`, the per-equipment HVAC checkpoint versions
stay unchanged (`BASEBOARD` `4`, `FURNACE` `5`, `BOILER` `6`, `AC` `8`,
`HEATER` `9`, `IDEAL_HVAC` `4`), `THERMAL_SNAPSHOT_SCHEMA_VERSION` stays `5`,
`HARESFS\0 ENVELOPE_VERSION` stays `3`, and `EnvironmentState` is unchanged.
All evaluation uses stack
storage and deterministic `libm` transcendentals, so the hot step performs
no heap allocation. `tk::DUCT_INFILTRATION_W` is an additive internal
telemetry channel for the served-zone infiltration load and never becomes
an output column.

Measured impact and golden recapture: ten of twelve `frame_golden`
manifests move and are re-captured with `git_dirty=false`; the hydronic
`fleet_same_offset_300s` stays bitwise identical, and `resstock_2025_fleet`
stays bitwise identical because only its no-duct home contributes to the
aggregate while the other two homes, including the dynamic-duct crawlspace
home, are degraded and excluded by the fleet health policy. Exact movements
are in [python.md](python.md) under "Numeric changes". The 24 h and 48 h
OCHRE records, the `resstock_bldg0112631_24h` recorded HVAC energy, and the
`cz4a_ashp_hpwh_active` unconditioned attic MAE residual record are
re-measured in D-065.

Pinning tests: `crates/hares-physics/src/duct_model.rs` (First-Law
closure across all five imbalance regimes, direction-aware makeup,
PLR/RTF separation, unbalanced mechanical breakpoint, zero-infiltration
and stationary-peak cases, exact inverse round trips, negative-delivery
cold-snap closure and continuity, and fail-closed validation),
`crates/hares-physics/tests/duct_model_zero_alloc.rs`,
`crates/hares-core/tests/duct_step_context_plumbing.rs`,
`crates/hares-core/tests/duct_leakage_percent.rs`,
`crates/hares-core/tests/ducted_ideal_capacity.rs`,
`crates/hares-core/tests/equipment_zone_resolution.rs`,
`crates/hares-core/tests/whole_step_allocation.rs`, and the equipment
unit tests in `duct_distribution.rs`, `air_conditioner.rs`,
`heat_pump/heater.rs`, and `furnace.rs`.

## Duct distribution uses four ordered tiers with a corrected static ASHRAE 152 fallback

All four ducted HVAC families share
`HvacEquipment::init_duct_distribution`. The precedence is:

1. An explicit per-season `dse_heat` or `dse_cool` override on `DuctConfig`.
   The served fraction is the clamped DSE, `DE = DSE`, and the `(1 - DSE)`
   remainder is discarded outdoors with no modeled duct zone.
2. The live dynamic duct model when one unconditioned duct zone is modeled
   with complete geometry (supply and return summed UA, leakage fractions,
   conditioned volume, and positive fan flow) and a known mechanical-flow
   direction.
3. The corrected static ASHRAE 152 split. With one modeled duct zone, the
   `AlreadyModeled` policy caps the served share at the clamped `DE` from
   `DSE_no_regain`, sends `1 - DE` to the duct zone under
   `ThermalCategory::DuctLoss`, and discards any remaining share outdoors;
   return-dominant outcomes whose empirical DSE exceeds `DE` are capped
   conservatively rather than rejected. With an unmodeled or multi-location
   duct zone, the `Credit` policy serves the bitwise `calculate_dse` result
   with no modeled duct zone; direct callers with exterior-wall ducts and a
   modeled `duct_zone_id` take `AlreadyModeled`. This removes the previous double credit of thermal regain (D-065 in
   [DIVERGENCES.md](alignment/DIVERGENCES.md)).
4. Unity `1.0` for conditioned-space ducts or absent ducts.

HPXML ducts carry summed per-duct conductance from
`<DuctEffectiveRValue>` (parsing in `building.rs`, aggregation and fallback
in `resolve_hvac.rs`), converted from IP to SI and validated finite and
positive. The resolver accumulates exact `area / R_eff` per duct rather
than an area-weighted mean R, keeps an explicit `Some(0.0)` leakage
distinct from absent `None`, and carries the complete geometry through
`autosize.rs`'s `duct_keys` allowlist so a capacity rebuild does not drop
dynamic duct fields. When ducts span more than one distinct unconditioned
zone, the resolver emits a structured warning naming the locations and
falls back to static ASHRAE 152 `Credit` with `duct_zone_id: None` rather
than assigning combined losses to the first zone. If a dynamic unit's
prepared context has `Unknown` direction, the unit logs a once-per-unit
warning and uses its corrected static fallback. The resolver carries the
resolved site latitude and longitude onto `DuctConfig` and through the
autosize `duct_keys` allowlist, so the static ASHRAE 152 climate-station
lookup uses the dwelling's site rather than legacy default coordinates;
standalone configs with no site keep the legacy default. `GasFurnace` passes
its configured stage count plus low-stage capacity and airflow into the
shared initializer, while `ElectricFurnace` passes its configured stage count
with no low-stage capacity or airflow (the initializer substitutes the
high-speed values when selecting the multi-speed static factors).

Dynamic ducted heating declares humidity ports by passing
`self.hvac.dynamic_ducts_active()` as `rebuild_thermal_ports`'s
`needs_humidity` flag, so served-zone and duct-zone moisture transport
reaches the humidity solver. The dead
`seasonal_multiplier` helper and the fictional table tests were deleted
from `ashrae152.rs`; the normative `Credit` wrapper remains bitwise
compatible with `calculate_dse`. Served delivery stays under the
equipment's `ThermalCategory::HvacHeating` or `HvacCooling`, the duct zone
receives only its pure physical gain under `ThermalCategory::DuctLoss`,
and `tk::DUCT_LOSS_W` reports pre-duct airstream output minus net conditioned
delivery (including duct-induced infiltration and interzone mixing) when that
exchange is a loss in the active delivery direction. It clamps a net gain to
zero, so a smaller duct-zone heat gain cannot erase a larger net loss
elsewhere in the delivery, while the physical exchange remains in the duct-zone
energy balance. The additive internal
`tk::DUCT_INFILTRATION_W` separately reports the infiltration component.

Pinning tests: `crates/hares-physics/src/ashrae152.rs` (bitwise `Credit`,
`AlreadyModeled` conservative cap and non-positive-DE rejection, and removed
multiplier),
`crates/hares-equipment/src/hvac/duct_distribution.rs` (all four tiers,
dynamic context fail-closed and unknown-direction fallback, humidity ports,
and `DUCT_INFILTRATION_W`), `crates/hares-input/src/hpxml/resolve_hvac.rs`
(`<DuctEffectiveRValue>` parsing, summed UA, explicit-zero leakage,
multi-location warning and fallback, autosize rebuild preservation),
`crates/hares-core/src/dwelling/autosize.rs`, and the assembled HPXML
integration tests in `crates/hares-core/tests/ducted_ideal_capacity.rs`,
`duct_leakage_percent.rs`, and `equipment_zone_resolution.rs`.

---

## Zone airflow and exterior longwave conductances couple through the full-column Woodbury exponential-backward-Euler operator

The thermal step's state-dependent conductances are coupled exactly through
the discrete operator instead of a post-step diagonal blend. Each per-step
conductance between a state node and a fixed driving temperature enters the
step as a `ColumnCoupling` record (state index, direct input column,
conductance, driving temperature) in `crates/hares-envelope/src/state_space.rs`;
`stepping.rs::build_coupling` collects them from the airflow paths
(infiltration, natural ventilation, and the scheduled-ventilation residual
that the active flow variant's discretized matrices do not already carry)
and from the linearized exterior longwave conductance of `rad_frac == 0`
surfaces. Records sharing a `(state, column)` site coalesce additively with
signed-cancellation safety: groups merge only on bitwise-identical driving
temperatures, and a group drops only when both its net conductance and its
net `h * T_drive` sums are zero, so opposite-sign records never cancel
silently.

The coupled step applies a full-column Woodbury correction to the
zero-order-hold base step: with `x_raw = A_d x + B_d u` computed once, the
correction solves `M q = H (T_drive - x_raw[I])` with `M = I + H B_d[I, C]`
and applies `x_next = x_raw + U q` in deterministic saxpy order. This is a
full-column Woodbury exponential-backward-Euler coupling (`theta = 1.0`),
not an exact matrix exponential of the newly coupled system. Its steady
state is the continuous network's exact DC fixed point (the coupled step
maps the coupled equilibrium to itself, measured below `1e-9` percent
across conductances `50..5000 W/K` and timesteps `60..36000 s`), but its
dynamic response is first-order in `dt`. Treating the conductance as
step-constant does not remove that dynamic error, and no result should be
read as more accurate than first order on a single step.

The factorization never assumes a Cholesky form. `B_d[I, C]` need not be
symmetric or positive semidefinite, and scheduled-flow variants carry signed
residual conductances (the variant's discretized matrices withhold their
share of the zone's airflow conductance, and the coupling carries the
remainder, which can be negative) that can leave `M` indefinite.
The scratch factors `M` through closed-form `m = 0/1/2` fast paths (the
two-by-two determinant path falls back to LU on a badly scaled or non-finite
determinant) and deterministic partial-pivoting LU for `m >= 3`, every path
checking finite pivots against a scale-aware singularity threshold and
failing closed with a typed error naming the pivot and scale. The per-step
validation applies the same checks to the restored snapshot records, so a
singular or non-finite persisted coupling fails closed at restore.

The zone air balance closes exactly on the coupled paths:
`zone_air_balance_residual_w` reads the committed step's own discrete
operator rows with the committed coupling corrections absorbed into the
effective input vector and stays below `1e-10 W` on free-float and
conditioned steps on both the coupled Woodbury and uncoupled paths. Airflow
diagnostics report the same split they always did
(residual plus the variant's baked share summing to the committed total),
evaluated at the committed post-step temperature.

The persisted state layout is versioned explicitly: `ThermalSnapshot.last_coupling`
is retyped to the coupling records with an optional `last_diag_coupling` beside
it retained for wire compatibility (the retired `PerStepTarp` path always
serializes it as `None`), `THERMAL_SNAPSHOT_SCHEMA_VERSION`
advances from `5` to `9`, and `CHECKPOINT_VERSION` advances from `36` to
`40` (the port-share repair below adds the prepare non-HVAC port input
vector, the full-column late-arrival delta, the non-port environmental
zone-column injection, and the explicit three-phase input state (unprepared,
prepared, integrated) to schema v9). Zero-coupling steps keep the previous bitwise path. Cases 195 and 395 carry
no active column coupling, so they are structural zero-column-coupling
controls; both are re-measured with the combined operator. On the combined
tree the committed-fixture 3600 s versus 300 s drift measures `+0.1324`
percent winter heating and `+0.8718` percent summer cooling
(`tests/bestest/timestep_sweep.rs`), within the 2 percent bound, and the
14-day BESTEST sweeps stay within the unconditional 5 percent bound (worst
Case 640 heating drift is 3.54 percent). All twelve golden manifests are clean
with `git_dirty=false` under default and `-F dst` `compare-all`; the eleven
moved frame and fleet manifests are re-captured from the committed tree while
`resstock_2025_fleet` stays bitwise identical (movements in `docs/python.md`
under "Numeric changes"; alignment record in
`docs/alignment/DIVERGENCES.md` D-067). The ten active BESTEST cases are
re-measured on the combined tree: Case 600 heating `5410.42` and cooling
`6064.25` kWh, Case 640 heating energy `3460.41` kWh, Case 650 cooling
`5134.54` kWh, Case 900 heating `2349.66` and cooling `2332.23` kWh, Case
920 heating `4236.72` and cooling `2843.15` kWh, Case 950 cooling `756.98`
kWh, Case 195 heating `4359.94` and cooling `706.59` kWh, Case 395 heating
`4935.94` and cooling `15.76` kWh, Case 600FF peak `67.15` C and minimum
`-13.56` C, and Case 900FF peak `43.10` C and minimum `-0.12` C. No band
was widened.

## The ideal-capacity solve nets the current step's environmental and non-HVAC port input vectors

`solve_ideal_capacity_for_target` solves for the absolute zone sensible
input column value that lands the zone on its target. The input build writes
the non-port environmental injections onto that column before the ports: the
window solar air share, the window sky-longwave correction, the iterative
opaque exterior-skin share, and the interior script-F longwave air fraction.
Previously the solve subtracted only the previous integrate's non-HVAC
convective port share, so the environmental share entered the column twice
and IdealHVAC under-cooled by that amount, overshooting the setpoint by
`g_zone(dt) * env_u_z` (`+1.77 K` at 3600 s versus `+0.72 K` at 300 s on
sunlit Case 600). `build_input_vector` now stages those column values and
commits them only after every fallible step of the build succeeds; the solve
subtracts that zero-lag term together with the non-HVAC port share. The
exterior and interior ScriptF radiative warm starts are likewise saved before
a speculative prepare or integrate and restored if that phase fails, so a
retry cannot inherit surface state from the rejected build. The public
`DomainSolver::resolve` entry point also runs its prepare and integrate phases
as one transaction: a failure in either phase restores the committed state
captured at resolve entry, including the non-port environmental share and
other solve-read state, rather than leaving the just-committed prepare in
place.

The first port-share repair also exposed that the previous integrate's
convective-only share was both stale and incomplete: the production pipeline
deposits occupancy gains before `prepare_inputs`, so an ordinary gain ramp
made the previous step's estimate wrong on the measured step, and the
radiant and shortwave passes add their own air-node shares to the zone
column that the convective-only estimate never included. `build_input_vector`
now derives the prepare build's non-HVAC port share after the convective,
radiant, and shortwave passes: the column's added watts less the HVAC
convective categories (heating, cooling, dehumidification, and residual
ideal). `build_input_vector` derives the complete non-HVAC port-only input
vector across every input column after the convective, radiant, and shortwave
passes: convective and radiant contributions less the HVAC categories, plus
the shortwave pass (always `InternalGain`). Equipment gains deposited after
prepare (plug loads, appliances, generators, batteries) are unavailable when
the solve runs, so integrate also derives and persists the late-arrival delta
(the integrated port-only vector less that step's prepared vector, including
late radiant and shortwave surface injections), and the solve adds the
previous delta to a prepared background and nets the zone column's prepared
plus late shares. An integrated background already contains that delta, so a
solve between integrate and the next prepare does not add it again. That
full-column late estimate lands repeated late radiant and shortwave gains on
target just as the zone-column terms do. When interior convection surfaces are
configured, the ideal solve's background and the convection capacity fold
read that prepared-plus-late background, so late radiant and shortwave slab
gains net the same way and a restored snapshot matches the live solve bit for
bit. The previous integrate's
convective-only map stays in the snapshot for legacy compatibility and
checkpoint round-trip; built-in HVAC no longer consumes it.
`ThermalSnapshot` schema `9` serializes the prepare non-HVAC port input
vector, the full-column late-arrival delta, and the per-zone non-port
environmental zone-column injection alongside the explicit three-phase
input state (unprepared, prepared, or integrated), so a checkpoint preserves
the solve phase and a standalone integrate without an immediately preceding
prepare cannot donate its gains as late arrivals to the next prepare or reuse
an older prepared baseline. Standalone integration publishes its integrated
port vector with a zero late delta, so an ideal solve before the next prepare
nets the same gains as its background. Because the non-port environmental
injection travels with the snapshot, a restored prepared or integrated
snapshot solves bit-identically to the live run without a fresh prepare.
`THERMAL_SNAPSHOT_SCHEMA_VERSION` advances from `6` to `9` and
`CHECKPOINT_VERSION` from `37` to `40` over this change (schema
`7`/version `38` counted only the zone-column shares, schema `8`/version `39`
added the full-column vectors, and schema `9`/version `40` added the non-port
environmental zone-column injection and the explicit three-phase input
state).

With the combined live exterior convection, ideal-capacity netting, and
interior-convection late-gain repairs, the re-measured BESTEST rows in
`tests/bestest/mod.rs` are the values above; Cases 195 and 395 remain
structural zero-column-coupling controls (no active column couplings), and no
ASHRAE 140 band was widened.
The 14-day BESTEST sweep suite (`tests/bestest/timestep_sweep.rs`) bounds every
refinement unconditionally within 5 percent of the finest limit (worst
3600-to-300 drift: Case 640 heating 3.54 percent) and keeps monotonicity as a
diagnostic only; the opt-in annual provenance test remains available with
`cargo test --release -p hares-core --test bestest
timestep_sweep::annual_bestest_energy_and_peak_temperature_converge_over_the_sweep
-- --exact --ignored --nocapture`. The eleven moved frame and fleet golden
manifests were re-captured cleanly from the committed tree with
`git_dirty=false` under default and `-F dst` `compare-all`; `resstock_2025_fleet`
stays bitwise identical. Environmental, prepared, and
late-arrival target landing is pinned by
`crates/hares-envelope/tests/ideal_capacity_netting.rs` (including the
sunlit-zone snapshot restore cases), with additional delivery checks in
`crates/hares-core/tests/dr_recovery_metering.rs`,
`tests/bestest/mod.rs`, and `tests/bestest/timestep_sweep.rs`.

## The dwelling pipeline refreshes prepared non-HVAC port gains before thermal equipment

`solve_ideal_capacity_for_target` reads the prepared background plus the
previous integrate's full-column late-arrival delta, so a direct solver caller
that deposits equipment gains between prepare and integrate still lands on
target. In the dwelling pipeline the prepared background predates the
`ExecutionStage::Independent` and `ExecutionStage::Electrical` equipment
(plug loads, appliances, batteries, generators), so predicting their current
gains from the previous step made a transient load turning off overcool the
zone below the thermostat cut-out and drop ideal cooling for a full step.
`ThermalSolver::refresh_prepared_port_inputs` recomputes the current non-HVAC
port-only vector through the same injection traversal as the prepare build,
stages the per-column delta into the prepared background (or the
interior-convection pre-transfer vector, leaving the projected `last_u` to the
upcoming integrate), clears the late-arrival delta, and leaves the shared
prefix to refill on the next ideal solve while the cached `N·x`, the airflow
and environment captures, and the Woodbury factorization stay intact. Both
public refresh helpers return `Result<bool, HaresError>`: when a cross-source
coupled Kiva driver cannot be re-solved the call returns `Err` with the
committed prepared background, recorded port sources, late delta, and
shared-prefix validity unchanged, so the caller rejects the ports instead of
adopting a stale driver. The
legacy pipeline calls `refresh_prepared_port_inputs_retaining_late_delta` at
the start of the thermal leg, and the coordinated pipeline calls the clearing
refresh once before the first thermal entry in `coordinated_ordinary_loads`
(or at the end of that pass when no thermal entry ran) and re-dispatches the
re-solved ideal capacities through the existing reconciliation path. In the
legacy pipeline, the thermal-stage equipment that steps after the refresh
deposits duct and water-heater jacket losses as late non-HVAC gains, so
retaining the previous step's late-arrival estimate keeps those thermal-stage
loads in the ideal-capacity solve while the background still updates to the
current pre-thermal gains; the coordinated pipeline clears the stale late
delta because its deferred source and storage gains are not thermal-stage
loads. Sequential HVAC groups then solve against the refreshed background.
Observer dispatch captures include the pre-thermal refreshed ideal-capacity
signals alongside any earlier solve. The legacy Step 1e ideal-capacity solve
runs only when the predictive interlock already closed the windows; open-window
steps defer that solve to the pre-thermal refresh, which always runs its
deferred ideal-capacity pass when the scheduled phase left it for later and
owns the open-window delivery latch that closes the windows and re-solves once
when ideal delivery is available. Repeated ideal-capacity solves in
one prepared step reuse the target-independent scalar-tail gain and
effective-gain and the single-surface interior-convection transfer response and
fold coefficients through a cache invalidated on prepare, integrate, active
model, or coupling changes; the reused values are bitwise identical to
recomputation. The heat-pump heater's post-dispatch staging refresh advances
the compressor availability hysteresis that the no-call committing pass
skips, so a late ideal request stages against the same availability state as
one arriving before control dispatch. The
42-home EnergyPlus Tier 1B oracle
shows the repaired one-step cooling-dropout count on the troublesome ResStock
homes dropping from 172 to 0 (bldg 2344), 164 to 0 (bldg 3243), 85 to 16
(bldg 54372), and 42 to 3 (bldg 30808), with 26 of 38 evaluated homes
improving 15-minute electric RMSE relative to the prior branch head.

## BESTEST fixtures carry the gross south wall and the flat-open rural terrain

ASHRAE 140 Section 7.2.1 defines the base building's gross south wall as
21.6 m2 (8.0 m by 2.7 m), matching the north wall; the synthetic builder
deducts attached window areas from the declared wall, so the active fixtures
now declare the gross 21.6 m2 and the seven south-glazed cases assemble a
9.6 m2 net opaque south wall while Cases 195, 395, and 920 carry the full
21.6 m2 opaque wall. The same section specifies a flat, open, unobstructed
site; the fixtures now declare `site_type = "rural"`, which flows through the
existing HPXML `SiteType` to the rural wind profile and raises the local wind
factor and live exterior convectance from the suburban default. On the
combined tree the BESTEST cases re-measure at Case 600 heating 5410.42 kWh
and cooling 6064.25 kWh, Case 640 heating energy 3460.41 kWh, Case 650
cooling 5134.54 kWh, Case 900 heating 2349.66 kWh and cooling 2332.23 kWh,
Case 920 heating 4236.72 kWh and cooling 2843.15 kWh, Case 950 cooling
756.98 kWh, Case 195 heating 4359.94 kWh and cooling 706.59 kWh, Case 395
heating 4935.94 kWh and cooling 15.76 kWh, Case 600FF peak 67.15 C and
minimum -13.56 C, and Case 900FF peak 43.10 C and minimum -0.12 C. No ASHRAE
140 band is widened. Case 600 and Case 900 cooling sit inside Annex B8 and
Annex A3 Case 600 cooling is within [5000, 6830] kWh; Case 900 cooling is
17.8 kWh below the Annex A3 floor, Case 650 and Case 950 cooling remain
above their B8 ceilings, the windowed heating rows remain above their B8
ceilings, and Case 900FF peak sits 0.2 C below its B8 floor. The annual
3600/900/300 s sweeps converge within the five-percent bound for every case,
including Case 650 (5134.54/5108.80/5120.86 kWh) and Case 950
(756.98/749.72/750.77 kWh), and the night-ventilation schedule carries the
standard's 1800-0700 fan window with the density-corrected 0.4731 m3/s rate.

---

## Replacement state continuity is opt-in and fails closed at domain boundaries

`StateTransferPolicy::Fresh` is the default replacement contract and leaves
the replacement's freshly initialized state untouched. Under
`StateTransferPolicy::Preserve` (Rust) or `replace_equipment(...,
transfer_state=True)` (Python), the donor's typed continuity state is
captured, validated, and applied to the initialized replacement before any
roster, schedule, actor, identity, or warning state commits, so a rejected
transfer leaves the dwelling bitwise unchanged.

Each domain keeps its own first-law or physical contract:

- A storage water heater carries the volume-weighted mean tank temperature and
  draw, mains, and appliance schedule-source positions. The mean must be
  finite and within `[0, 100)` C; every replacement node is initialized
  verbatim to that mean, eliminating the cold-start recovery spike. When the
  carried temperature exceeds the replacement's high limit, a structured
  warning names the unit and the replacement's own high-limit cutout holds
  heating off without clamping stored thermal energy. A garage-sited heat pump
  water heater keeps its host-zone evaporator cooling coupling.
- A battery replacement at the same capacity and chemistry preserves the
  donor checkpoint's SOC, degradation, rainflow, and cell temperature
  (bit-stably when the hardware and DER configuration also match). The donor
  SOC must be finite and within the replacement's `[min_soc, max_soc]` window;
  an out-of-window or non-finite SOC fails closed. The replacement's configured
  import/export connection limits, inverter rating, and DER 1547 profile and
  rating always win; a layer both units configure carries the donor's live run
  state reconciled onto the replacement profile and rating, a donor without a
  layer keeps the replacement's configured controller, an untripped donor
  layer is dropped when the replacement configures none, and removing a
  latched trip fails closed. A hardware or DER configuration change keeps
  checkpoint-idle transient output until the next step rather than publishing
  donor flows under the wrong configuration. A capacity change initializes
  a fresh degradation anchor and sets
  `E_old = soc_old * E_nom_old`,
  `E_added = s_init * max(E_nom_new - E_nom_old, 0)`, where `s_init` is the
  replacement config's initial SOC (0.5 when omitted), and
  `s_raw = (E_old + E_added) / E_nom_new`; a non-finite or out-of-bounds
  `s_raw` fails closed instead of silently creating or destroying energy.
- An EVSE upgrade carries the `EvCheckpoint` and the built-in
  `EvDriverActor` state while taking charger and EVSE hardware from the
  replacement config. The replacement's configured DER 1547 profile and rating
  win (the donor run state is reconciled onto them), and a chemistry change,
  infeasible SOC bounds, or removal of a latched DER 1547 trip fails closed. A
  change in EVSE or pack hardware resets transient flow and V2L dispatch state
  to checkpoint-idle so the replacement never claims the donor's delivery. A
  fresh EV added mid-run seeds its driver's estimated SOC from the joining
  equipment, anchors the civil day with no same-day phantom trip, and
  reconciles the observed home connection state; a live replacement takeover
  re-seeds the driver's SOC belief from the replacement's conserved SOC.
- A cooking range or clothes dryer carries its active cycle phase and
  remaining or elapsed clock proportionally onto the replacement phase
  duration: exact seconds when durations match, the donor phase fraction
  otherwise. Its random-stream identity and position and both schedule-source
  cursors transfer, and a cross-family appliance swap fails closed.
- An HVAC replacement carries the donor's static, scheduled, and runtime
  setpoints, setpoint schedule sources, and resolved setpoint provenance on
  the axes both donor and replacement serve; an axis the donor does not serve
  keeps the replacement's configured state. The thermal and humidity solver
  vectors stay untouched and the replacement resets its elapsed
  anti-short-cycle, defrost, startup, speed-staging, and lockout timers, its
  sticky control/demand-response state, external capacity-fraction cap,
  disabled-speed state, and stale operational telemetry, and starts in
  `Deadband`. The replacement keeps its own configured `min_on_time_s`,
  `min_off_time_s`, and thermostat band; an incompatible runtime band, or a
  gap below the replacement's minimum that a single-axis
  replacement cannot close by reconciling its unserved static partner axis,
  fails closed. A dual-axis replacement fails closed on a narrow merged pair.

When a replacement changes an actor seed, the affected built-in battery-management
and EV-driver actors are rebuilt from the replacement equipment on either policy;
only under `Preserve` do they take over the evicted actor state. An unchanged seed
with a surviving actor target keeps the existing actor under either policy. Global
`CHECKPOINT_VERSION` (`40`),
`THERMAL_SNAPSHOT_SCHEMA_VERSION` (`9`),
and the HARESFS envelope version stay unchanged.

Pinning tests: `crates/hares-equipment/tests/water_heater_tests.rs`,
`crates/hares-equipment/src/battery/continuity.rs`,
`crates/hares-equipment/src/ev/tests/continuity.rs`,
`crates/hares-equipment/src/hvac/continuity.rs`,
`crates/hares-equipment/src/event_load/continuity.rs`,
`crates/hares-core/src/dwelling/state_transfer.rs`, and the assembled
Dwelling tests in `tests/live_equipment_continuity/` (the
water-heater, battery, EV, HVAC, appliance, portable-heater, and cross-domain
modules), `crates/hares-core/tests/live_equipment_spec.rs`,
`crates/hares-core/tests/der_1547_end_to_end.rs`,
`crates/hares-core/tests/warmup_stochastic_neutrality.rs`,
`tests/python/test_py_equipment_continuity.py`,
`tests/python/test_py_equipment_mutation.py`, and
`tests/python/test_py_dwelling_integration.py`.

## Live duct sealing mutates the resolved duct distribution with monotonic ports

A `DuctSealingUpdate` carries optional supply and return leakage fractions,
supply and return nominal R-values, and a direct-DSE override. An empty update,
a non-finite value, leakage outside `[0.0, 1.0)`, an R-value at or below zero,
or a DSE outside `(0.0, 1.0]` fails closed before any unit mutates.
`Dwelling::update_duct_sealing` returns the unit's `effective_duct_dse()`
verbatim: the static split's served fraction for direct-DSE and static ASHRAE
152 units, `1.0` for a live dynamic-duct unit, and the legacy effective DSE
for a legacy unit. The `ResolvedDuctDistribution` and
`DuctDistributionDict` read-back exposes the mode, effective
DSE, split fractions, leakage, R-values, conductances, and the dynamic
ASHRAE 152 fallback served fraction, which stays `None` when unrepresentable
and is never masked to `1.0`.

Live updates run through the shared two-phase prepare, backup, apply, and
rollback path: every target is validated and resolved read-only first, no-op
targets are filtered, and `Dwelling::seal_all_ducts` applies the update to
every ducted unit atomically and reports how many changed. On a unit carrying
a retained duct conductance (including a latent-dynamic unit still on the
static tier) an R-value update recomputes the duct conductance
from the updated insulation while retaining the implied film-resistance delta,
so the result is independent of update order; an unchanged R-value preserves
the exact prior UA, a zero prior UA stays zero, and an undetermined finite
positive conductance fails closed. Updated leakage or
geometry can activate the live coupled model or a duct-loss share, extending
the dwelling's thermal and humidity port layout monotonically without
reordering existing slots. Furnace, air-conditioner, and heater checkpoints
persist a postcard-safe duct snapshot at per-equipment versions 6, 9, and 10
(now 6, 10, and 11 after the startup-reset-count persistence advance), with
the cooler wrappers forwarding the air-conditioner version, and restore
rebuilds the extended ports in the zero-allocation commit path. A restored
dynamic unit starts without a duct context until the next prepared or
lightweight preview context.

Ductless units report `None` from the equipment `duct_distribution` read-back
while retaining their internal unity distribution for physics and
checkpointing. A restored duct snapshot must declare the same live
`sealing_supported` capability the unit derives; a mismatch fails closed
before mutation.

Pinning tests: `crates/hares-types/src/duct_sealing.rs`,
`crates/hares-equipment/src/hvac/duct_distribution.rs`,
`crates/hares-core/src/dwelling/duct_sealing.rs`,
`crates/hares-core/tests/ducted_ideal_capacity.rs`,
`crates/hares-core/tests/checkpoint_resume.rs`,
`crates/hares-core/tests/checkpoint_restore_alloc.rs`,
`crates/hares-core/tests/warmup_stochastic_neutrality.rs`,
`crates/hares-core/tests/whole_step_allocation.rs`,
`tests/python/test_py_dwelling.py`, and
`tests/python/test_checkpoint_resume.py`.

## Portable heaters are resistive plug loads, not central HVAC

The dedicated `"Portable Heater"` class models a plug-in resistance heater as
a `PLUG_LOADS` internal gain with fixed `ExecutionStage::Independent`,
`ThermalCategory::InternalGain`, `CoreCapabilities::ELECTRIC | REACTIVE |
HAS_MODE`, and `ControlCapabilities::POWER_SETPOINT | POWER_LIMIT |
LOAD_FRACTION | MODE_OVERRIDE`. It resolves the pure-resistance ZIP row
(`zp = 1.0`, unity power factor, zero reactive coefficients) from the shared
ZIP defaults, scales rated and thermostat-driven draws by `V^2`, keeps a
one-shot `PowerSetpoint` voltage-invariant, requires finite positive
`rated_power_w`, and rejects invalid `radiant_fraction`, setpoint, or
deadband values at initialization. It delivers unity Joule heating
(`Q_sensible == P_elec`, latent zero) split by `radiant_fraction` into
convective and radiant gains.

Control precedence is deterministic: dead bus or a space-heating unavailable
period (`Power Outage` / `No Space Heating`) to `0 W`, sticky
`ModeOverride::Off`, one-shot `PowerSetpoint` capped by rated power and the
current limit, sticky `ModeOverride(Heating | On)`, optional local thermostat
hysteresis on `local_setpoint_c` and `deadband_c`, then the `initial_on`
latch. Sticky `LoadFraction` composes on the rated and thermostat paths and
sticky `PowerLimit` applies immediately without ramp delay. The heater
declares no `THERMAL` or `THERMAL_SETPOINT` capability and no thermostat
axes, so it never enters `SequentialHvacPlan`, the operable-window HVAC
interlock, central heating setpoints, or the seasonal HVAC COP and HSPF
denominators; its electric input books under plug loads and its heat under
internal gains. `PortableHeaterState` version 1 is postcard-safe with
explicit fields and no serde defaults, load validates every field before
assignment, and steady-state stepping uses dense telemetry slot caches with
zero heap allocations.

Pinning tests: `crates/hares-equipment/src/portable_heater.rs`,
`crates/hares-physics/src/zip.rs`,
`crates/hares-equipment/tests/lifecycle.rs`,
`tests/live_equipment_continuity/{portable_heater,cross_domain}.rs`,
`crates/hares-core/tests/companion_interlock.rs`,
`crates/hares-core/tests/natural_ventilation_stack.rs`,
`crates/hares-core/tests/end_use_rollup.rs`,
`crates/hares-core/tests/whole_step_allocation.rs`,
`tests/python/test_equipment_zip_voltage_response.py`,
`tests/python/test_py_equipment_continuity.py`,
`tests/python/test_py_equipment_mutation.py`, and
`tests/python/test_py_dwelling_integration.py`.

---

## A foundation group's ground coupling is a compact two-dimensional Kiva ADI domain

HPXML slabs and below-grade foundation walls exchange heat two-way with a
compact 2D finite-volume soil domain (`hares-physics::kiva_2d`) instead of
the ISO 13370 reduced annual-harmonic soil resistance and equivalent depth.
One deterministic `GroundDomain2D` is built per connected foundation group
in boundary construction order: a shared space or zone slab plus its
below-grade foundation walls, or a standalone slab or wall group. The
characteristic length is `L_p = A / P_exposed`; the horizontal coordinate
runs from the symmetry plane at `x = 0` through the floor to an adiabatic
far-field boundary at `x = L_p + 40 m`, and the vertical coordinate runs
from exterior grade down to an adiabatic deep boundary at `z = 40 m`.

The mesh is graded in both directions from a 0.2 m minimum cell dimension
with growth ratios capped at the Kiva 3.0 limit (defaults 1.6 in x and 1.45
in z), giving roughly 112 to 200 active cells and at most 8 KiB of state
plus scratch per domain. A basement domain removes the foundation cavity so
its floor and below-grade wall are distinct faces. All persistent state,
fluxes, and grade boundary terms are preallocated, so a step performs no
heap allocation.

Step advancement is Peaceman-Rachford ADI: the x direction is implicit and
then explicit over the half steps, and the z direction is explicit and then
implicit. Each active row and column is normalized by its cell width so the
tridiagonal factors fall into a few one-dimensional types cached on the exact
bit patterns of `dt_s` and the face boundary resistances; the x sweep updates
independent rows in lockstep and the z sweep eliminates bottom up and
back-substitutes in place. The solves use temperature differences from the
previous state, so a uniform field under neutral forcing stays bit for bit
unchanged. Precomputed one-dimensional geometric reciprocals, a per-step
horizontal TARP wind cache, and hoisted sky and solar terms keep the
persistent state plus scratch inside the 8 KiB budget with no hot-loop
allocation. Weather-history initialization uses a pure-Rust banded Cholesky
factorization that reuses one call-local scratch across all five solves,
hoists the state-independent matrix assembly out of the Newton loop, evaluates
the residual with the five-point stencil, and scales the factor and triangular
solves by reciprocal pivots, with a damped Newton iteration over the exterior
grade linearisation, falling back to a Picard derivative where the TARP
air-temperature-crossing derivative is singular or exceeds half the boundary
conductance, and failing closed on a non-positive or non-finite pivot. The
Picard-clamped branch cusp can stall that damping in two ways: a monotone
folded-slope crawl that the stale rule misreads and dampens down, and a
sign-alternating oscillation whose slowly decaying envelope never triggers the
stale rule. A solve that exhausts the 500-iteration baseline therefore retries
once from the untouched starting iterate with a direction-aware rescue policy:
over-relaxation capped at 4.0 through monotone same-sign progress, a
midpoint-safe pullback on a dominant-cell sign flip, oscillation-aware
halving at unit damping, and an eight-iteration windowed stagnation guard,
under the same discrete equations, 1e-9 K
raw-step tolerance, per-pass iteration cap, relaxation floor, and Picard
guard, restoring the Newton iterate with no heap allocation. Inputs that
converge on the baseline keep it bit for bit, and the total outer-iteration
count across baseline and rescue passes is reported on
`InitializationReport`; the targeted annual-history and buoyancy-crossing
witnesses complete in at most 30 outer iterations, and the solver fails closed
after both passes if it still cannot converge. The exterior grade surface
uses the shared DOE-2 exterior convection correlation at the default 0.03 m
grade centroid height with the `Rough`
roughness class, solar absorptance 0.9, thermal emissivity 0.9, absorbed
horizontal solar `0.9 * GHI`, and longwave exchange with the supplied sky
temperature. Soil properties default to the physical HPXML `<Soil>`
conductivity `k` and diffusivity `alpha` with `rho * cp = k / alpha`;
OpenStudio's 0.1 Btu/(lb*F) soil default is not applied on that default path.
The optional
`soil_volumetric_heat_capacity_j_m3_k` override (J/(m^3*K)) is threaded
through `Building`, `DwellingConfig`, and the reserved `envelope` override
namespace on both `Dwelling` and `DwellingBlueprint`, and through the Python
stub; a present value must be a finite positive JSON number, and `null`,
non-numeric, non-finite, zero, or negative values fail closed at assembly.
The reserved `envelope` override's `soil_capacity_mode` names the capacity
model: `physical_hpxml` (the default) keeps the physical HPXML `k / alpha`
capacity, while `energyplus_parity` is an explicit, fail-closed parity
preset that overrides only the volumetric heat capacity to the pinned
OpenStudio-HPXML `BaseMaterial.Soil` values written into ResStock/EnergyPlus
`Foundation:Kiva:Settings` inputs (`1842.3 * 418.7 = 771,371.01 J/(m^3*K)`,
not the EnergyPlus IDD object defaults) and retains the HPXML conductivity,
so Kiva derives its effective diffusivity from `k / (rho * cp)`. The parity
preset is for attribution against EnergyPlus inputs, not a physical soil
property, and never governs
by default. Combining it with an explicit numeric override (or a
programmatic `Building` capacity) fails closed naming both fields, and
unknown tokens fail closed at assembly. The mode threads through the same
single resolution path as the numeric override into every Kiva ground
domain.
Foundation insulation is accepted as full under-slab resistance, optional
vertical or horizontal edge insulation, and optional basement wall
insulation; combining exterior horizontal edge insulation with partial
under-slab horizontal insulation fails closed, matching the existing
horizontal edge-insulation contract.

Each domain initializes from the dwelling's daily weather history. An
annual-mean deep-ground steady-state baseline anchors the 40 m zero-flux
column to the annual mean dry-bulb temperature (the EnergyPlus
`deepGroundTemperature = annualAverageDrybulbTemp` anchor) independent of the
start day; four 30-day implicit lead-in steps then cover `start_day - 120`
through `start_day`, each driven by block-averaged daily outdoor air, sky
temperature, and wind (zero solar, matching EnergyPlus's Kiva initialization
boundary conditions), with the indoor boundary following
the EnergyPlus outdoor-temperature blend between recovered heating and
cooling setpoints. This removes the old single-day no-solar steady solve and
its three steps stopping 30 days early, which froze the deep column to the
stale day on spring and summer starts and collapsed their cooling loads.
Floor and wall faces warm through their own
indoor-air-to-face resistances, the ISO interior film plus the real slab or
wall construction resistance, parallel-effective across connected members
of one face. Annual history requires a complete consecutive year: absolute
dates for an actual year, the file-calendar month and day sequence for a
typical TMY file, or 365 or 366 whole step-days when undated. Non-annual
history takes the explicitly labeled approximate harmonic fallback with a
tracing warning and one structured `WarningLog` entry naming the day count
and fallback; an actual-year history with an interior day gap is
classified non-annual instead of misaligning dates after the gap.

The dwelling RC stack keeps each slab's real concrete, carpet, and
whole-slab insulation layers and each below-grade wall's typed materials,
insulation, and finish. ISO `r_fictitious` and `z_eq` are removed only for
Kiva-coupled slabs and walls; programmatic `Floor` boundaries stay on
`GroundDriver::LegacyKusuda` unless their exterior zone is explicitly
`Outdoor`. The BESTEST raised floor declares `exterior_zone = "Outdoor"`
and is covered by the Section 7 conformance section below.
`GroundDomain2D` is a deterministic `GroundDriver::KivaInterface` driver
preserving the 99-driver bound and reserved-node collision guards. The
prepared-port refresh helpers `ThermalSolver::refresh_prepared_port_inputs`
and `ThermalSolver::refresh_prepared_port_inputs_retaining_late_delta`
return `Result<bool, HaresError>`: a cross-source coupled Kiva driver refresh
stages the updated background and commits atomically, a failed solve leaves
the committed prepared state unchanged, and
`solve_ideal_capacity_for_target` refreshes the coupled driver columns after
a non-zero late-arrival delta and routes failure into its existing degraded
fallback; fallible Kiva interface reconstruction returns `HaresError::Envelope`
(or `ThermalSolverError::Configuration` in design-day sizing) instead of
panicking. The
resolved read-back reports the real layer stacks under
`RValueSource::KivaSlab` and `RValueSource::KivaFoundationWall`, while the
ISO 13370 functions remain analytical oracles in `hares-physics::ground`.
One `GroundDomain2D` owns a single burial depth. Connected walls must agree
on one burial depth and connected slabs without walls must agree on one
burial depth, both within a machine round-off envelope; wall-wall and
slab-slab conflicts fail closed. A connected slab whose resolved burial depth
matches the uniform wall depth times `min(1, wall length / exposed
perimeter)`, equivalently `min(wall_depth, total_below_grade_wall_area /
slab_exposed_perimeter)`, is accepted as the parser's walkout dilution from
`resolve_connected_wall_depth`; any other wall-slab depth mismatch fails
closed at assembly naming the wall, slab, both depths, and the expected
depth. When walls are present the single domain uses the maximum of the
uniform wall depth and all slab depths; explicit per-member-depth Kiva
domains are deferred future work.

Per-step coupling is an equal-and-opposite operator split. HARES advances
its RC network against the start-of-step conductance-weighted interface
temperature between the HARES state row and the mapped soil face cell; a
massless StarMesh boundary uses its floating-surface Schur reconstruction so
the interface includes the radiation star's exchange as well as convection;
sibling solar and radiant source terms are included after the complete source
vector is assembled. The exterior-face flux follows from the HARES outer-face
state and conductance,
is applied to that soil face, and the domain advances by exact `dt_s` only
during a committed integrate. Prepare and ideal-capacity trial solves never
advance soil state, and a failed integrate restores both soil cells and
pending interface temperatures bitwise. The updated interface temperature
is stored for the next step.

`ThermalSnapshot` serializes soil temperatures and pending interface state
in deterministic construction order and validates schema version, domain
count, vector lengths, finiteness, and domain and face mapping before any
mutation. In human-readable JSON the ground-domain temperature vectors encode
as packed little-endian `f64` bit patterns in padded standard base64 and fail
closed on non-finite values, while binary postcard and the schema-reflection
trace keep the plain `Vec<f64>` encoding. `THERMAL_SNAPSHOT_SCHEMA_VERSION` is
11 and `CHECKPOINT_VERSION` is 45 (`HARESFS\0 ENVELOPE_VERSION` is 4); the
air-conditioner and
heat-pump-heater checkpoints advance from versions 9 and 10 to 10 and 11 to
persist `startup_reset_count`; checkpoints written by earlier builds are
rejected at load with a version-mismatch error and no migration path. The
global versions advanced to 11 and 43 to persist sorted step-start doorway
mixing records, per-zone metrics plan/accumulators, per-zone mechanical
ventilation flows, the live ventilation roster's shared balance and direction,
and the multi-head per-zone metric inputs and accumulators, with the operator
factorization rebuilt on restore. Full-year bitwise checkpoint save and restore continuity, zero
hot-loop allocation, and the fail-closed snapshot validation are pinned in
`crates/hares-core/tests/checkpoint_resume.rs`,
`crates/hares-core/tests/whole_step_allocation.rs`,
`crates/hares-core/tests/checkpoint_restore_alloc.rs`, and
`crates/hares-envelope/tests/kiva_ground_coupling.rs` and
`kiva_ground_zero_alloc.rs`.

The duct-loss diagnostics follow the active delivery direction: `HVAC Duct
Losses (W)` is a nonnegative loss magnitude clamped at zero on a net gain,
and `Duct Loss Heat Gain - Indoor (W)` is the signed loss deposited in the
modeled unconditioned duct zones, positive in heating and negative in cooling,
zero when duct-zone exchange assists the active delivery direction (duct heat
gain to the airstream in heating, or duct heat removal from the airstream in
cooling). A smaller duct-zone heat gain no longer hides a larger net loss
elsewhere in the delivery, while the physical exchange stays in the duct-zone
energy balance.

Measured impact: all twelve golden manifests pass `frame_golden
compare-all` in the default and `-F dst` lanes. Ten manifests moved and
were recaptured from a clean committed tree with `git_dirty` false:
`consumer_shape_900s` heating 2284.17 to 2031.70 kWh, cooling 3677.26 to
7690.84 kWh, comfort
8658.25 to 8657.25 h, and duct loss 34.4743 to -1364.82 kWh;
`der_pv_battery_900s` cooling 6.90 to 9.35 kWh, comfort 163.75 to 162.5 h,
and duct loss -1.5146 to -2.0521 kWh; `der_pv_battery_ev_900s` heating
6.60 to 0.00 kWh and cooling 30.08 to 70.39 kWh; `economizer_shoulder_season`
heating 228.00 to 249.76 kWh and cooling 22.55 to 17.59 kWh;
`fleet_mixed_offset` home 1 heating 60.27 to 65.88 kWh, home 2 heating
102.99 to 109.55 kWh, and home 2 duct loss 39.2408 to 42.2260 kWh;
`full_year_900s_dst` heating 10355.83 to 9298.29 kWh and cooling 576.85 to
1274.76 kWh; `full_year_hourly` heating 9096.48 to 8141.90 kWh and cooling
825.88 to 1661.78 kWh; `leap_year_february_900s` heating 197.31 to
213.77 kWh; `month_boundary_billing_3600s` heating 747.15 to 792.38 kWh;
and `weather_wrap_900s` heating 298.30 to 324.85 kWh.
`fleet_same_offset_300s` and `resstock_2025_fleet` stay bitwise identical.
All 13 Rust parity fixtures and BESTEST (0-ULP unchanged on its
explicit-material and programmatic `Floor` boundaries) pass; the recorded
parity anchors re-anchor to the measurements with the 2D Kiva ground domains:
`cz4a_ashp_hpwh_active` attic MAE 1.654315 C, `cz6b_resistance_res_wh`
4.795982/6.383620 kWh HVAC
and 5.116342/6.703980 kWh total site (moved from wide relative bands of
`23.1/21.9%` to a tightened 2 percent two-sided `RecordedDivergence` lock
while the other 2 percent locks and margins are unchanged), and
`resstock_bldg0112631_24h` HVAC actual 53.547893 kWh / 0.920575 kW peak and
water-heating actual 12.660668 kWh. The cz4a diagnostics snapshot
(`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) re-captures from
the live run for the Kiva initialization repair: all 60 of 60 data rows move,
with the first step's zone 1 thermal gain moving from `11842.3` to `11817.1`
W. The external 42-home `DSE = 1.0` EnergyPlus comparison recorded for
the pre-repair full-year runs had a pre-DSE cooling-load median residual of
+0.53 percent for all 19 Slab homes (-0.36 percent over the 4 natural
`DSE = 1.0` Slab homes) and -7.76 percent for all 7 Heated Basement homes.
The post-repair 42-home `DSE = 1.0` EnergyPlus Tier 1B comparison scores 38
of 42 homes `ok`, matching the base count, with the same 4 pre-existing
adapter failures remaining unscored; `bldg0005659` is restored to `ok`, all
37 previously scored homes are unchanged from the prior branch head, and
research findings fall from 40 to 11 across all 42 homes (36 to 9 on the 37
previously scored). Delivered cooling residual versus EnergyPlus moves from
-17.19 to -1.60 percent, net electric from -6.71 to -2.61 percent, full RMSE
mean from 0.545640 to 0.505634 kW (31 improved, 7 worse), and mean absolute
NMBE from 7.96 to 3.40 percent. Delivered heating aggregate bias moves from
+0.41 to -4.84 percent (+0.28 to -4.87 percent on the 37 previously scored
homes) while per-home heating mean absolute error improves from 36.05 to
22.88 percent; the heating median abs error moves from 9.60 to 10.91
percent, and 7 homes have higher full RMSE. Both canonical NIST NZERTF Year
1 and Year 2 fixtures initialize and run with converged warmups and zero
health counters: Year 1 HVAC moves from 3227.253 to 3289.066 kWh (+1.92
percent), Year 2 HVAC from 3643.761 to 3583.448 kWh (-1.66 percent), and
Year 2 dehumidifier from 589.686 to 403.030 kWh (-31.65 percent). Indoor
20-probe RMSE rises from 0.8286 to 0.9462 C (Year 1) and from 1.0335 to
1.1217 C (Year 2), increasing the pre-existing warm bias by about 0.11 and
0.10 C. The Python 48 h BEopt OCHRE
trace records re-pin under the unchanged 2 percent two-sided margin (48 h
heating 22.7712 to 24.8884 kWh, worst 6 h 2.2492 to 2.1208 C, 48 h mean
0.4836 to 0.4492 C, overnight worst 1.1470 to 1.1403 C, overnight mean
0.4600 to 0.4315 C). The observe-build conditioned oracle's compact-Kiva
floor-coupling difference measures 489 W (total heating-mean delta 543 W);
the current comparison isolates the documented named model differences per
scenario and season and holds the residual to the 600 W gross-regression
bound.
The measured intrinsic Kiva cost is 0.72 microseconds per
`kiva_2d/adi_step` on the slab geometry, 0.92 microseconds per
`kiva_2d/adi_step_basement` on the 194-cell basement geometry, and 0.26
milliseconds for annual weather-history initialization. The full
interleaved screen round pairs 131 benchmarks with 0 regressions and 0
screen flags; the 3 new `kiva_2d` benchmarks are unpaired against base.
Host glibc 2.39 sensitive 3-round medians are `single_building/1_year`
1.138 (rounds 1.138, 1.145, 1.123; median within the 1.15 local guard),
`single_building/30_day` 1.118, `fleet_snapshot/json_snapshot/10` 1.068,
and `fleet_snapshot/json_snapshot/500` 1.020. CI image glibc 2.43 paired
runs give `fleet_snapshot/json_snapshot/500` 1.017 median across 10 rounds
(range 0.944-1.103) and `json_snapshot/100` 1.119 across 3 rounds. A host
glibc 2.39 3-round `json_snapshot/100` check saw two allocator-trim
outliers (1.290, 1.304, then 1.024), while fixed 10-round medians remained
1.085 on host glibc 2.39 and 1.102 under glibc 2.43, reflecting
per-process glibc trim/page-fault sensitivity in single rounds. Every
other measured median remains within the standing 1.20 gate with no
accepted-ratio exemptions and the local 1.15 guard unchanged.

Pinning tests: `crates/hares-physics/tests/kiva_2d_physics.rs`
(1D zero-solar analytical amplitude and phase, 2D steady cross-check
against ISO `U_bf` and `U_bw`, steady fixed-point residuals, cached-factor
rebuild parity and boundary energy closure across timestep and boundary
modes, insulation monotonicity, mesh and time-step refinement),
`crates/hares-physics/tests/kiva_2d_contracts.rs` (fail-closed geometry,
forcing, soil override, and snapshot validation),
`crates/hares-physics/tests/kiva_2d_initialization.rs` (weather-history
convergence within bounded outer iterations including a buoyancy-crossing
day, start-date deep-mean and seasonal upper-layer regression coverage, and
labeled harmonic initialization), `crates/hares-physics/tests/kiva_2d_zero_alloc.rs`,
`crates/hares-envelope/tests/kiva_ground_coupling.rs` (multi-step interface
energy closure, prepare and ideal-capacity immutability, rollback, snapshot
continuity, and fail-closed restore), `crates/hares-core/tests/checkpoint_resume.rs`
(full-year bitwise Kiva restore and v40 rejection),
`crates/hares-core/tests/whole_step_allocation.rs` and
`checkpoint_restore_alloc.rs` (zero hot-loop and bounded restore
allocations), `crates/hares-core/tests/envelope_assembly_r.rs` and
`crates/hares-core/tests/blueprint_validate.rs` (connected ground domains,
real RC stacks, both construction paths, soil override propagation and
fail-closed validation), `tests/python/test_kiva_soil_override.py` (Python
override parity and rejection across both entry points), and
`frame_golden compare-all` in the default and `-F dst` lanes. See
`docs/alignment/DIVERGENCES.md` D-069, D-018, D-043, and D-048.

## The BESTEST lightweight timber floor uses the standard material properties

ASHRAE 140 Table 5-2 / 7-1 and NREL's BESTEST-GSR reference implementation
give the lightweight cases' 25 mm timber floor layer a density of
650 kg/m3 and a specific heat of 1200 J/(kg K). The six lightweight
fixtures (195, 395, 600, 600ff, 640, and 650) previously carried the wall
siding values 530 kg/m3 and 900 J/(kg K); the corrected layer raises its
areal capacitance from 11,925 to 19,500 J/(m2 K), leaves its material
resistance unchanged at 0.178571 m2 K/W, and crosses the diurnal RC split
threshold from one sub-layer to two. The assembled timber layer carries
936,000 J/K at the 48 m2 floor area, and the floor's capacitance-bearing
RC node count rises from six to seven (the insulation layer's ten resolved
sub-layers condense to the five-node band-limited ladder). The four
heavyweight fixtures (900, 900ff, 920, and 950) are bitwise unchanged.

Measured on the combined tree, Case 600 heating moves 4809.96 to 4532.73
kWh and cooling 6251.35 to 5882.85 kWh, Case 640 heating energy 3035.53 to
2790.49 kWh and cooling 6048.46 to 5627.47 kWh, Case 650 cooling 5309.00
to 4732.57 kWh, Case 195 heating 4359.94 to 4353.11 kWh and cooling 706.59
to 699.77 kWh, Case 395 heating 4935.94 to 4918.63 kWh and cooling 15.76
to 10.44 kWh, and Case 600FF peak 70.73 to 66.01 C and minimum -13.63 to
-12.83 C. Cases 600 and 650 cooling and the Case 600FF peak enter their
Annex B8 bands without any band change, the Case 600FF minimum moves
further inside its band, and Case 900FF keeps its 44.7285 C peak and
+0.7323 C minimum. Annex A3 Case 650 minus Case 600
cooling moves to -1150.282 kWh inside [-1540, -950], Case 600 July 14 RMSE
moves to 0.1540 kWh below 0.1921, and Case 600 February 1 RMSE moves to
0.2425 kWh below 0.4194. The remaining out-of-band rows (600 heating, 640
heating energy, 900 heating, 920 heating, 195 heating, 950 cooling, and
Case 900 July 14 RMSE) stay on their measured drift baselines or records
with no band widened. At that pre-conformance point the OCHRE reference
runner, synced to the same floor row, measured 4402.01 kWh heating inside
[3993, 4504] and 5475.98 kWh cooling inside [5432, 6162]. The Section 7
conformance correction below re-measures both rows.

## The BESTEST Section 7 fixtures declare the conformant raised floor and typical-year inputs

All ten active BESTEST fixtures (`tests/fixtures/bestest/{195,395,600,600ff,640,650,900,900ff,920,950}.toml`)
now declare the ASHRAE 140-2017 Addendum a Section 5.2.1 and 140-2023
Section 7.2.1.5 conformance contract, evaluated through the same production
solver path at each fixture's registered timestep (3600 s hourly; 900 s for
Case 640's subhourly morning recovery ramp, below):

- **Raised floor:** `exterior_zone = "Outdoor"` with no Kusuda or Kiva
  ground coupling, zero underside solar absorptance, the case's exterior
  emittance, `Rough` exterior texture, and a wind-sheltered underside
  (`exterior_wind_factor = 0.0`). The floor's stored
  `solar_absorptance`/`emittance` pair remains the interior-face optics
  (interior floor absorptance `0.6`, interior emittance `0.1` on Case 195
  and `0.9` on the others), so the underside no longer reads the interior
  floor absorptance. The optional per-boundary `BoundaryExteriorOverride`
  carries these exterior-face fields; its fields default to `None`, so every
  non-BESTEST boundary keeps its shared optics, material-derived roughness,
  and terrain/height wind factor unchanged. Dynamic zero-wind natural
  exterior convection is used (Section 5.2.1.9.3a permitted route), not the
  Table 5-7 constant alternative. The existing tilt-180 exterior longwave
  formula exchanges with surrounding ground at the ambient/outdoor air
  temperature (`sky_view_factor(180) = 0`, `beta(180) = 0`); a behavioural
  pin in `crates/hares-envelope/src/longwave_radiation.rs` locks it.
- **Typical-year horizon:** every active fixture starts at
  `2023-01-01T00:00:00-07:00` with `duration = 31536000`, so the non-leap
  year runs the full 31,536,000 s horizon and includes Dec 31 (8760 hourly
  steps; 35040 steps for Case 640 at its 900 s recovery-ramp timestep). The
  previous leap-2024 start with the typical-year Feb 29 skip ran only 8736
  hourly steps and omitted the EPW's coldest day.
- **Underfloor insulation minimum mass:** the `1.003 m`/`1.007 m` underfloor
  insulation layer declares the Table 5-2 footnote b (and high-mass Tables
  5-28/5-32) minimum density/specific heat `0/0` on all ten fixtures. Its
  zero-capacitance chain node is conservatively floored at
  `MIN_CAPACITANCE_J_K = 1,000 J/K` by the assembly, so the lightweight floor
  carries three RC nodes (the timber's two diurnal sub-layers plus the
  floored insulation node; the timber layer carries 936,000 J/K at 48 m2)
  and the heavyweight floor keeps its concrete mass.
- **Exterior texture:** ASHRAE 140 Table 5-6 declares walls, roof, and raised
  floor `Rough`. The fixtures carry `exterior_roughness = "Rough"` on the
  owning boundary override rather than relabelling the HPXML
  `outside_material` (`wood shingles or shakes` keeps its EnergyPlus
  material roughness mapping in `film_coefficients.rs`), and all opaque
  exterior surfaces assemble with DOE-2 roughness factor `1.67`.
- **Site metadata:** the ten fixtures declare
  `[simulation.site_location]` latitude `39.833`, longitude `-104.6509`, and
  elevation `1650.0` from normative Table A1-1 (the Denver EPW header rounds
  the coordinates to `39.83` and `-104.65`), instead of the stale synthetic
  `1609 m / 39.76 / -104.86` hardcode. The
  resolved site carries these values and a standard-time offset `-7.0`; the
  1650 m pressure is 0.506% below the 1609 m value and moves the
  fan/infiltration and zone-capacitance rows accordingly.
- **`ground_temp_c` with `epw_path`:** a declared
  `[weather] ground_temp_c` now replaces the parsed EPW ground series instead
  of being silently ignored (`crates/hares-core/src/dwelling/synthetic.rs`).

The current measured rows and named limitations are recorded in the measurement ledger under "The interior exchange projection uses exact-T^4 StarMesh longwave and dynamic ISO 15099 window convection" below.

Pinning tests: `tests/bestest/mod.rs` (`zero_ulp_pin` and the 900FF
extremes), `tests/bestest/conformance.rs`
(full non-leap-year horizon at each registered timestep, raised-floor
boundary at the assembled solver, separate interior floor optics, Rough
exterior texture, resolved site metadata), `tests/bestest/material_check.rs`
(0/0 underfloor mass, RC node count, optics),
`crates/hares-core/src/dwelling/envelope_lut.rs`
(`raised_floor_exterior_override_zeroes_static_wind_and_sets_roughness`),
`crates/hares-core/src/dwelling/synthetic.rs`
(`synthetic_ground_temp_override_applies_with_epw_path`),
`crates/hares-envelope/src/longwave_radiation.rs`
(`tilt_180_exterior_longwave_exchanges_with_ground_at_air_temperature`),
`tests/bestest_strict_b8.rs`, `tests/bestest_strict_b8/residual_arms.rs`,
`tests/python/test_ochre_bestest_600.py`, and the OCHRE script identity
checks. `CHECKPOINT_VERSION` (45), `THERMAL_SNAPSHOT_SCHEMA_VERSION` (11),
and `ENVELOPE_VERSION` (4) are unchanged; production goldens are not
recaptured here.

## Doorway buoyancy mixing couples simultaneously through the thermal, humidity, and ideal-HVAC solves

Open interior doorways exchange air by buoyancy through the Brown and Solvason
(1962) vertical-opening law, `W. G. Brown and K. R. Solvason, "Natural
convection through rectangular openings in partitions - I: Vertical
partitions", International Journal of Heat and Mass Transfer 5(9):859-868,
NRC Paper No. 170, p. 861 Eq. (6)`, with the sharp-edged discharge coefficient
`DEFAULT_DOORWAY_DISCHARGE_COEFF = 0.60` and standard gravity `9.80665 m/s^2`.
The one-way exchange is `Q_vol = (1/3) * C_D * W_eff * H^(3/2) *
sqrt(g * |dT| / T_avg)` with `W_eff = open_fraction * W`, dry-air mass flow
`m_dot = rho_da * Q_vol`, and sensible conductance `h_mix = rho_da * c_p *
Q_vol`. The temperature-only ideal-gas/Boussinesq approximation evaluates the
mean absolute temperature from the two zone temperatures and the dry-air
density at the two-zone mean temperature and humidity ratio, so humidity
changes the air density but not the buoyancy pressure difference. The
sensible conductance is evaluated directly from `Q_vol`, never by dividing by
`|dT|`, so equal zone temperatures give exact zero flow and conductance with no
singularity; the same dry-air mass flow carries water vapour.

The conductance is frozen once at step start (a single pass, no Picard
iteration). The thermal step composes the doorway exchange with the live
full-column Woodbury operator through the fixed operator's Green's response so
infiltration-versus-doorway and conduction-versus-doorway splitting errors are
eliminated and the committed sensible flows are pairwise equal and opposite. The humidity solver consumes those shared dry-air mass flows in a
simultaneous symmetric positive-definite M-matrix solve with a preallocated
flat Cholesky factor, publishes each exchange's moisture mass flow, and clamps
zone humidity ratios to saturation only after the solve. The joint `K x K`
ideal-HVAC solve forms its zone-temperature sensitivity matrix from the same
fixed-plus-doorway operator and reuses the step's factorization, so every
conditioned zone target is reached in one step under conductive partitions and
doorway mixing. Identical same-zone requests deduplicate, conflicting same-zone
targets fail closed, a singular or ill-conditioned sensitivity matrix fails
closed, and a non-degenerate comfort band resolves its active heating or
cooling bound without delivering while the free response sits inside the band.
Single-zone dwellings with no doorway connections keep the untouched scalar
paths bit for bit.

Doorway sizing uses the assembly-resolved `sizing_open_fraction`: an explicit
override wins, a permanent opening keeps its declared fraction, and a closeable
door defaults to `0.0` for Manual J room isolation. The design-day solve uses
sea-level dry air because the design day carries no humidity or pressure state.
`ResolvedModel.doorways` and the Python resolved-model read-back expose that
sizing state.

Pinning tests: `crates/hares-envelope/src/interzone_mixing.rs`,
`crates/hares-envelope/tests/multi_zone_coupling/doorway.rs`,
`crates/hares-envelope/tests/design_day_autosizing.rs`,
`crates/hares-core/src/actors/solver_feedback.rs`,
`crates/hares-core/tests/resolved_model.rs`, and
`crates/hares-core/tests/multizone_end_to_end.rs`.

## Inter-zone partitions keep their full RC stack and never take the adiabatic party-surface cut

Every boundary endpoint is an explicit `ZoneRef`: `Modelled(ZoneKey)` for a
declared zone, or `Adiabatic`, `Outdoor`, or `Ground` for a boundary condition.
Only `ZoneRef::Adiabatic` and same-key `Modelled(a)` to `Modelled(a)` boundaries
take the EnergyPlus adiabatic zero-flux-plane cut (the party-surface rule that
splits the stack into an ISO 13786 diurnal sub-layer chain). A boundary joining
two distinct modelled indoor zones resolves as
`BoundaryCategory::InterzonePartition` and retains its full reduced multi-layer
RC chain, so the explicit partition construction is never misclassified as
same-zone internal mass and never cut at the adiabatic plane.

Both partition faces receive orientation-aware interior still-air films (the
adjacent face uses the flipped normal), a floating outer surface node in
StarMesh mode, interior longwave and solar distribution registration, TARP
metadata, and per-zone diagnostics. Conditioned and floating unconditioned
indoor zones alike participate in interior convection, longwave radiation, and
interior solar distribution; enclosed non-indoor spaces keep their existing
wiring. Explicit partitions subtract twice their area from the auto-generated
partition wall mass budget, overdraw fails closed, and the remaining mass is
distributed deterministically by floor area unless explicit per-zone residual
areas are declared. A linked conductive door scales its effective conductive
area by `1 - open_fraction` for a constant opening fraction and fails closed
when its fraction is scheduled.

Pinning tests: `crates/hares-input/src/hpxml/building.rs`,
`crates/hares-envelope/src/boundary_rc.rs`,
`crates/hares-core/src/dwelling/solver_builder.rs`,
`crates/hares-core/tests/envelope_assembly_r.rs`, and
`crates/hares-core/tests/multizone_end_to_end.rs`.

## HPXML v4.2 zones and the canonical ZoneManifest sidecar declare multi-zone identity and fail-closed bindings

HPXML v4.2 `<Zones>/<Zone>/<Spaces>/<Space>` declarations carry canonical zone
keys from `SystemIdentifier`, optional `ZoneName` display names, strict
conditioned/unconditioned `ZoneType`, per-space `FloorArea`, `Volume`, and
`CeilingHeight`, and surface ownership through `AttachedToSpace`; HVAC,
dehumidifiers, loads, and per-zone `HVACControl` profiles bind through
`AttachedToZone`, which the schema declares at the HVAC, HVACControl,
Appliance, and VentilationFan positions the parser reads. Malformed declarations, duplicate zone or space identities,
ambiguous `living space` adjacency with multiple conditioned zones, and
floating unconditioned zones without geometry fail closed. A space's explicit
`Volume` must agree with `FloorArea * CeilingHeight` within the shared geometry
tolerance, and when `ConditionedBuildingVolume` is declared the summed
conditioned `Space` volumes must agree with it within the one-percent
conditioned-area tolerance.

The canonical `ZoneManifest` (`schema_version = 1`, `deny_unknown_fields`, TOML
or JSON) is shared by `DwellingConfig.zone_manifest` and `SyntheticTomlConfig`.
It declares zones (key, kind, conditioning, display name, geometry, and
setpoints, plus optional infiltration weights, residual partition-mass areas,
and ventilation flows on indoor zones), explicit two-sided partitions with
exactly one of a construction name, an effective R-value, or explicit material
layers (conflicting forms fail closed), doorways with constant
or stateless-schedule opening fractions, per-zone HVAC bindings, occupancy
assignments, and zone-load bindings. Unknown fields, unsupported schema
versions, duplicate keys, dangling references, duplicate doorway connections,
invalid conductive-door links, occupancy shares that do not sum to one,
incomplete infiltration-weight sets, and indoor-only fields declared on
non-indoor zones fail closed. `conditioning = "conditioned"` on a
non-indoor manifest zone is rejected as well: a zone is conditioned only
when it is an indoor zone declared conditioned, matching HPXML (which merges
a conditioned attic or garage into the conditioned indoor space) and keeping
the solver, autosizing, equipment binding, and metrics consumers on one
invariant. Sidecar area accounting permits additional
non-indoor zones and indoor-to-non-indoor reclassification that preserves
total area, while indoor-area growth or total-area loss beyond one percent
fails closed. One-zone
HPXML `<Zones>`, sidecar, and synthetic declarations normalize to the legacy
`"conditioned"` identity together with their building and resolved bindings, so
an equivalent one-zone input executes the legacy single-zone path. A
one-zone overlay derives volume from an explicitly declared height and height
from an explicitly declared volume before inheriting geometry, and rescales an
inherited height by a changed floor area so the resolved dimensions stay
consistent; the final resolved area/height/volume triple is revalidated
within the same geometry tolerance, so an inconsistent inherited override
fails closed before the building is mutated; an overlay with no geometry
override preserves the inherited dimensions exactly. Zone setpoints
(`heating_setpoint_c`, `cooling_setpoint_c`, or the nested `setpoints` block)
are accepted only on conditioned indoor zones; declaring any of them on a
non-indoor or unconditioned indoor zone fails closed, and a non-empty manifest
must declare at least one indoor zone. The overlay is atomic: a staged clone
carries every mutation and fallible check (duplicate explicit non-empty
partition ids, boundary-id collisions, doorway door links, partition wall-mass
overdraw, occupancy resolution), and the building is replaced only after all of
them succeed, so a rejected overlay leaves it untouched. On every successful
non-empty overlay the building conditioned totals are derived from the
resolved `SpaceKind::Indoor && Conditioning::Conditioned` zones:
`conditioned_volume_m3` is the sum of their volumes and `ceiling_height_m` is
that volume over their summed floor area, failing closed before commit when no
conditioned indoor zone exists or the derived totals are non-finite or
non-positive. Infiltration weighting, AIM-2/CFM50 normalization, duct
DSE volume, autosizing floor area, and the infiltration and surface height
estimates therefore read the same conditioned geometry the manifest declared,
including when a former indoor zone is reclassified as unconditioned.

`apportion_by_floor_area` is an opt-in expansion helper for a single-zone HPXML
source split by a sidecar: it derives occupancy shares by floor area, splits
unbound raw zone-heat loads into per-zone instances scaled by floor area, and
binds a single-instance water heater, dehumidifier, or ventilation fan to the
conditioned host zone. It is rejected on synthetic TOML and on an already
multi-zone HPXML source. Multi-zone runtime occupancy, HVAC, dehumidifier, and
ventilation bindings must name their zone explicitly; unbound whole-building
controls fail closed instead of falling back to the default thermostat.
Multiple coreless ventilation fans may serve distinct zones when they share
the same balanced/direction/recovery configuration. Duplicate fans in one zone,
mixed recovery models, or more than one heat-recovery fan fail closed because
the coupled solver has one flow per zone and one shared, dynamically derated
recovery model. The same roster invariants are enforced at assembly and on
every live equipment add or replacement; a replacement is validated against the
surviving roster with the evicted fan excluded. Live fan addition, removal, and
replacement atomically reconcile the solver's shared recovery model and
per-zone effective flows, so a removed fan leaves no stale ventilation load;
removing the last fan restores the construction-time fan-free mechanical
direction baseline instead of leaving the removed fan's direction in place.
When a scheduled ventilation flow is configured, the variants stay on their
recovery-independent unrecovered operating-density discretization and a live
recovery or balance change updates the affected couplings in place while
preserving the live thermal state and ground-domain state. The dwelling keeps
the target's current declared ventilation roster beside the live solver
configuration: assembly captures the construction configuration, and a live
roster change moves its declaration update in place and applies it by
reference, taking each fan's declared rated flow rather than its last-step
effective flow. `restore_building_state` on a started or finished target
reinstalls that target's current declared roster (rated flows and declared
shared physics, including live equipment changes) instead of the prior run's
last-step dynamic flows, while `load_checkpoint` and
`prepare_checkpoint_restore` keep restoring the checkpoint's dynamic live
roster. Full initial
recovery is valid: the recovery offset cancels the fused conductance through
the full-column coupling without changing the variant matrices, so later
bypass or defrost derating stays consistent.
A manifest may bypass HPXML controls only when it
supplies heating and cooling setpoints for every conditioned indoor zone. The
append-only deterministic
`ZoneMap` is the single identity registry, and role lookup fails closed with
candidate context when a role is missing or ambiguous.

Pinning tests: `crates/hares-input/src/hpxml/declared_zones.rs`,
`crates/hares-input/src/zone_manifest/mod.rs`,
`crates/hares-core/src/dwelling/blueprint.rs`,
`crates/hares-core/tests/blueprint_validate.rs`,
`crates/hares-core/tests/multizone_blueprint_validate.rs`, and
`crates/hares-core/tests/equipment_zone_resolution.rs`.

## Multi-zone design-day autosizing solves every conditioned zone simultaneously

When HPXML omits `HeatingCapacity` or `CoolingCapacity`, the multi-zone
autosizing pass resolves each equipment spec's own `zone_key`/`zone_id` and
runs one coupled `K x K` design day for all conditioned zones: every
conditioned zone is held at its own design setpoint while floating
unconditioned rooms float, and each zone records its own directional peak load. Opposite-mode
demand from a neighbouring zone does not become capacity for the active design
day. Doorway mixing during sizing uses the assembly-resolved
`sizing_open_fraction` with sea-level dry air, and cooling adds each zone's own
Manual J sensible internal gain.

Multi-zone equipment receives the raw zone design load without scaling by its
runtime load-served fraction: the fraction remains a runtime sequential
delivery share, not a nameplate multiplier. Legacy single-zone autosizing keeps
its scalar loop and axis-fraction scaling before the ACCA Manual S oversizing
factors and `<AutosizingLimits>` clamps. Parsed space- and building-level
Manual J internal gains now feed that loop; other single-zone inputs stay bit
identical. A zero axis fraction skips the
design-day solve on both paths and leaves the positive capacity floor while the
runtime holds the unit in `Standby`. Space-level HPXML `<ManualJInputs>` must
declare sensible, latent, and occupant values consistently across conditioned
spaces and are rejected fail-closed when mixed; whole-building inputs are the
explicit fallback and are apportioned by conditioned floor area only in
multi-zone sizing.

Pinning tests: `crates/hares-core/src/dwelling/autosize.rs`,
`crates/hares-envelope/tests/design_day_autosizing.rs`,
`crates/hares-core/tests/autosize_from_config.rs`, and
`crates/hares-core/tests/multizone_end_to_end.rs`.

## Multi-zone persistence and the Python zone-label fix are versioned at thermal snapshot 11 and checkpoint 43

`ThermalSnapshot` schema version `11` persists the sorted step-start doorway
mixing records (connection identity, endpoints, frozen sensible conductance,
dry-air mass flow, volumetric flow, and open fraction), the sorted per-zone
mechanical ventilation forced flows, the live roster's shared balance and
direction, and the solver-owned Kiva ground domain states beside the existing
coupling and input-phase state. Restore validates
the records and flows before mutating state and rebuilds the doorway operator
factorization deterministically, so the first post-restore simultaneous
ideal-HVAC solve reproduces the continuous run bit for bit.
`DwellingCheckpoint` version `43` carries that snapshot together with the
roster-frozen per-zone metrics plan and accumulators, including the multi-head
per-zone metric inputs and accumulators, with the pinned
checkpoint schema digest re-pinned and the fuzz checkpoint seeds refreshed;
`THERMAL_SNAPSHOT_SCHEMA_VERSION = 11` and `CHECKPOINT_VERSION = 43`, while
`HARESFS\0 ENVELOPE_VERSION` advances from `3` to `4` and no existing
per-equipment checkpoint version changes for multi-zone state. Checkpoints
written at thermal schema 10 or earlier or checkpoint version 42 or earlier
are rejected with a version-mismatch error and no migration path. Per-zone metrics key every modelled zone by canonical key, keep
floating unconditioned indoor zones out of comfort and unmet accounting, score
unserved conditioned zones with zero available capacity, and report
`worst_zone_unmet_load_hours` as the maximum eligible conditioned zone's
unmet-load hours.

On a multi-zone report the legacy building-wide `Scheduled/Runtime
{Heating,Cooling} Setpoint (C)` and `Unmet HVAC Load (C)` columns are present
but null: mixing a single unit's setpoint with the conditioned-floor-area
weighted mean `Temperature - Indoor (C)` across conditioned indoor zones would
hide other zones' unmet loads. The per-zone setpoint columns (verbosity 7) and
per-zone metrics are the multi-zone surface, and `Temperature - Indoor (C)`
remains the conditioned-floor-area weighted mean of the conditioned indoor
zones only. Partial-setpoint scoring on a multi-zone run counts conditioned
zones with declared setpoint columns only and ignores the legacy building-level
chain; single-zone runs keep scoring the building-level chain unchanged.

The Python step dictionaries previously special-cased `zone_id.0 == 0` in both
`py_dwelling.rs` and `py_fleet.rs`, emitting `Temperature - Zone_1 (C)` for the
first zone while the Rust output roster used `Temperature - Indoor (C)`. That
dead branch is removed from both paths and both now read the dwelling-owned
`ZoneLabelCache` derived once from the `ZoneMap`: single-zone homes emit
`Temperature - Indoor (C)`, `Temperature - Attic (C)`, and
`Temperature - Zone_N (C)` keys, while multi-zone homes emit each zone's unique
display name or canonical key through the same label rule as the Rust output
columns. This is a user-visible key migration recorded in the release notes:
callers reading the old `Temperature - Zone_1 (C)` key must read
`Temperature - Indoor (C)`, and a legacy attic zone's old
`Temperature - Zone_2 (C)` key must read `Temperature - Attic (C)`.

Pinning tests: `crates/hares-envelope/src/thermal_solver/snapshot.rs`,
`crates/hares-core/tests/checkpoint_resume.rs`,
`crates/hares-core/tests/metrics_comfort_hours.rs`,
`crates/hares-core/tests/multizone_end_to_end.rs`,
`crates/hares-core/tests/whole_step_allocation.rs`,
`crates/hares-core/src/dwelling/zone_labels.rs`,
`crates/hares-python/src/py_dwelling.rs`,
`crates/hares-python/src/py_fleet.rs`, and
`tests/python/test_gym_batch_step.py`.

## Multi-head mini-splits evaluate one shared outdoor condenser across canonically ordered indoor heads

The `"Multi Head Mini Split"` composite is one equipment instance with one
shared variable-speed outdoor condenser and `N >= 2` indoor heads bound to
distinct conditioned indoor zones. Its descriptor labels its end use by the
active (or last non-off) outdoor mode (`HVAC_HEATING` or `HVAC_COOLING`).
Mode-sensitive `ByEndUse` broadcasts reach it only in that mode, while
thermostat-setpoint broadcasts can address either served axis. It declares
both `HVAC_HEATING` and `HVAC_COOLING` as dual end uses. Heads are
sorted once at construction by `(ZoneId, head_id)`
and every calculation, port deposit, telemetry write, residual attribution and
checkpoint blob follows that order, so declaration-order permutations are
bitwise identical. The composite's outdoor and head state, including its HVAC
controller metadata and each head's configured switching band, is persisted in one
equipment-local `MULTI_HEAD_MSHP_CHECKPOINT_VERSION = 2` blob inside the
existing opaque equipment checkpoint; validation decodes and checks the whole
canonical topology, outdoor-mode enum invariants, finite values, bounded
fractions, defrost tracker and version before any field mutates, so a
mismatched version or malformed blob fails closed with a typed equipment error
naming the equipment and head and leaves the composite unchanged.

Each timestep runs the same ordered sequence into pre-allocated scratch and
commits state and ports atomically only after every value validates finite.
Stage 1 resolves each head's schedule, runtime setpoints/overrides and
thermostat FSM; every calling head publishes an `IdealTarget { zone, target_c,
axis }` and `SolverFeedbackActor` solves all active zone targets jointly,
failing closed when a calling head receives no `IdealCapacityForZone` or the
joint result omits a requested zone. Stage 2 solves each active head's
fan-aware coil capacity: heating in closed form `Q + F(Q) = D` with `F(Q) =
P_fan * Q / Q_max`, and cooling by at most 40 bounded bisection iterations on
`Q * SHR(Q) - F(Q) = D` with tolerance `max(1e-6 W, 1e-9 * D)` and a `1e-5 W`
jitter allowance around the coil SHR solve; endpoint saturation leaves the
remainder as unmet demand. At off-nominal voltage, the fan-heat term uses the
same voltage-scaled served fan power as the fan meter. Stage 3 arbitrates the
outdoor mode from the
original sensible heating and cooling demands before SHR inflation: summed
sensible demand for `LoadPriority`, calling-head counts for
`ZoneCountPriority`, and the named master head for `MasterZone` (zero master
demand selects `Off`), with exact positive ties resolving to the lowest
canonical calling head. Stage 4 computes load-weighted entering dry-bulb and
wet-bulb temperatures from pre-outdoor-limit active head requests and composes
the shared outdoor defrost. Stage 5 evaluates the selected outdoor model.

For `VrfSysCurve` the evaluation follows the EnergyPlus `CalcVRFCondenser`
ordering: `CAPFT` and `EIRFT` evaluate over `(entering air, outdoor dry bulb)`
with optional high-outdoor curves selected at `outdoor_temp_boundary_c`;
available capacity is `rated_capacity * f_cr * CAPFT * M_cap` on heating (and
without `M_cap` on cooling), then `Q_eff = Q_avail * F_max`. The pre-cap raw
PLR is `(sum Q_cap / piping_factor) / Q_eff`, multiplied on heating by
`(1 + Q_defrost_load / Q_eff)` and never clamped before high-curve selection.
For positive raw PLR, `C = min(1, PLR_raw / min_plr)`, `PLR_eval =
clamp(PLR_raw, min_plr, 1.5)`, `PLF = clamp(plf_fplr(C), 0.7, 1.0)` and `RTF =
min(1, C / PLF)`. The clamp keeps every cubic evaluation inside the `[0, 1.5]`
domain its validator proved safe while `plr_raw` is reported unclamped.
`eir_fplr_high` is selected strictly when raw PLR exceeds
`1.0`, otherwise `eir_fplr_low`. Compressor power is `rated_capacity *
rated_eir * CAPFT * EIRFT * EIRFPLR(PLR_eval) * RTF * M_defrost_power`
with no `f_cr` factor in rated compressor power, and defrost power is its base
draw times `RTF`. `f_cr` scales available outdoor capacity only. Non-finite
available capacity fails closed; zero effective capacity reports full unmet
demand and zero compressor power rather than manufacturing a finite PLR. The
mode is `Off` only when real electrical, reactive, and thermal flows are all
zero; parasitic draw keeps the requested mode active instead of producing an
active mode with zero flows.
Entering temperatures are not recomputed after allocation. A positive external
`PowerLimit` first scales available capacity, active draw and `RTF` before
allocation; its post-allocation active-plus-fan closure then scales allocated
delivery, active draw and `RTF` once more if needed, before final head SHR and
unmet residuals are evaluated.

Stage 6 allocates the deliverable head capacity through a closed
`CapacityAllocationPolicy`: `WaterFilling` is the default and reproduces
EnergyPlus `LimitCoilCapacity` by equalizing the common cap across active
requests, `PriorityOrder` allocates sequentially in `(priority, ZoneId,
head_id)` order, and `ProRata` scales every active request proportionally.
All policies satisfy `0 <= Q_del_i <= Q_cap_i` and `sum(Q_del_i) =
min(sum(Q_cap_i), available)`. Stage 7 reevaluates final head fan power,
cooling SHR (with optional Henderson-Rengarajan cycling latent degradation at
the shared `RTF`) and sensible delivery, deposits per-zone thermal and humidity
ports in canonical order, and records exact net-sensible unmet heating and
cooling demand, including full original demand on mode-suppressed heads.
Stage 8 evaluates single outdoor crankcase and pan-heater parasitics (below),
ZIP voltage scaling once, and component-specific residual attribution. Shared
active power (`compressor + defrost`) attributes by delivered coil share,
falling back to rated capacity across active-mode calling heads during a
zero-delivery discrete defrost event; shared standby power (`crankcase + pan`)
attributes by rated capacity across all heads in the last non-off mode
(heating before any active step), including mode-suppressed heads; per-head
fans are directly owned. In each shared group the last canonical positive
weight head `k*` receives the residual `max(0, meter - prefix)` for real power
(and the signed residual for reactive power), while inactive heads receive
exact `0.0`. The end-use electric channels split the meter exactly: an active
non-off mode books the whole meter to its active channel and exact `0.0` to
the inactive channel, while standby books to the last non-off channel. The
defrost `capacity_reduction_factor` multiplies the active defrost capacity
multiplier, and `resistive_defrost_zone_fraction` must be `0.0` (positive
values fail closed because outdoor resistive zone leakage is not modelled).
The electrical meter written to the single port and to
`CoreOutput` carries identical `f64` bits, per-head electric sums close on the
meter within `1e-12 W`, and `CoreOutput` thermal output equals the signed sum
of per-zone thermal output. Stage 9 commits the state, defrost tracker and
ports only after every staged value is finite.

Pinning tests: `crates/hares-equipment/src/hvac/multi_head/tests.rs`,
`crates/hares-equipment/src/hvac/multi_head/physics.rs`,
`crates/hares-equipment/src/hvac/multi_head/allocation.rs`,
`crates/hares-equipment/src/hvac/multi_head/controls.rs`,
`crates/hares-core/tests/multi_head_runtime.rs`,
`crates/hares-core/tests/multi_head_inputs.rs`, and
`crates/hares-core/tests/whole_step_allocation.rs`.

## The multi-head combination-ratio envelope and `min_plr` are explicit HARES decisions

The `Multi Head Mini Split` combination ratio is recomputed from final
capacities on each axis as `CR_m = sum(head rated_m) / outdoor_rated_m`. HARES
fails closed when `CR_m` is outside the residential engineering envelope
`[0.50, 1.50]` and emits one initialization advisory warning when it lies in
`(1.30, 1.50]`. This envelope is a HARES residential engineering decision, not
a universal EnergyPlus bound.

The EnergyPlus VRF Engineering Reference defines the combination-ratio factor
for `CR >= 1.0` as `max(1.0, cubic(CR))`, whereas the vendored `SizeVRF`
routine calls `CurveValue` directly with no inline lower clamp and relies on
optional input-file curve output limits (such as `[1.0, 1.2]` cooling and
`[1.0, 1.023]` heating in `DOAToVRF.idf`). HARES evaluates the correction as
follows: with no correction curve or `CR < 1.0`, `f_cr = 1.0`; with a curve
and `CR >= 1.0`, the declared input domain must contain `CR` (a domain miss
fails closed), the finite cubic is evaluated, the curve's own declared
optional `output_min`/`output_max` limits apply (any `output_max` must be
`>= 1.0`, and there is no universal `1.2` default), and then the Raustad /
Engineering Reference lower floor `max(1.0, value)` applies. A lower-clamp
activation or a unity-point deviation `|f_cr(1.0) - 1.0| > 0.05` emits one
bounded diagnostic warning per axis. The named cooling preset
`[0.618055, 0.381945, 0.0, 0.0]` with limits `[1.0, 1.2]` and the heating
preset `[0.96034, 0.03966, 0.0, 0.0]` with limits `[1.0, 1.023]` reproduce
the reference witnesses `1.1145835` and `1.011898` at `CR = 1.3`. The factor
scales available outdoor capacity only, never rated compressor power.

Outdoor autosizing follows EnergyPlus `SizeVRF`: each autosized head is sized
from its own zone's simultaneous multi-zone design-day load with the existing
oversizing factors, and an autosized outdoor axis takes the terminal sum
`sum(head rated_m) / CR_design` with `CR_design` defaulting to `1.0` and
validated in `[0.50, 1.50]`. It is never divided by the piping correction
factor. Actual post-capacity combination ratios are validated only after all
head and outdoor capacities are final, and the strict typed-config rebuild
preserves every resolved curve, bound, stage ratio, EIR, SHR, speed mode and
`plf_cd` bitwise.

`min_plr` precedence is explicit configuration first; otherwise a custom
outdoor stage table uses its lowest-to-top stage capacity ratio when below
`1.0`; the documented fallback default is `0.25`, explicitly a HARES MSHP
policy default rather than a universal EnergyPlus default. The
`MultispeedStages` outdoor model accepts only a continuous speed-control mode
(`MultiSpeedInterpolated` or `VariableSpeedIdeal`; single- and two-speed
modes fail closed in v1) and at least three non-decreasing stages. Its stage
capacities include `f_cr`, per-stage `CAPFT`, defrost capacity multiplier and
`F_max`; the operating request is clamped to `Q_op = min(Q_cond_req,
Q_avail_top)` so power never extrapolates above the top stage, and `Q_min =
max(Q_avail_stage0, min_plr * Q_avail_top)` separates bracketing with `RTF =
1` from Stage-0 PLF cycling with `RTF = min(1, C / PLF)`. Using residential
single-split mini-split curves in `MultispeedStages` mode emits one
consolidated initialization warning per outdoor axis naming it as a
multi-head inverter proxy rather than manufacturer VRF system curves.

Pinning tests: `crates/hares-equipment/src/hvac/multi_head/config.rs`,
`crates/hares-equipment/src/hvac/multi_head/physics.rs`,
`crates/hares-equipment/src/hvac/multi_head/stage_table.rs`,
`crates/hares-core/src/dwelling/autosize.rs`, and
`crates/hares-core/tests/multi_head_inputs.rs`.

## Multi-head cold-standby parasitics, discrete defrost, and the reversal lock are HARES extensions

EnergyPlus VRF returns early at zero terminal load and therefore models no
cold-standby outdoor parasitics. HARES models one outdoor crankcase heater on
the single compressor (default `15 W` below `0 C`, scaled by `(1 - RTF)` and an
optional quadratic temperature factor) and one condensate pan heater owned
once by the heating-capable outdoor unit (default `150 W` below `0 C`,
configurable to `0 W` for pure EnergyPlus VRF parity, not scaled by `RTF` or
head count). Both are zeroed when the electrical bus is de-energized and are
scaled by resistive `V_pu^2` and the availability fraction. An idle outdoor
unit that still draws parasitics publishes `OperatingMode::Standby`, not
`Off`, because the core-output contract forbids non-zero flows in `Off` mode;
the standby draw attributes by rated-capacity weights over all heads in the
last non-off mode, while the active draw keeps its delivered-capacity weights.
The `space_fraction` residual attribution semantics and exact meter/port bit
identity described above are HARES conventions shared with the other classes.

The composite uses the shared frost core with the `VrfEnergyPlus` defrost power
model, which omits the legacy single-head `defrost_power_w` term. The field
must therefore be `0.0`; any nonzero value fails closed rather than silently
changing no physics. On-demand
`M_cap = 0.875 * (1 - f)` and `M_power = 0.954 * (1 - f)`; timed `M_cap =
clamp(0.909 - 107.33 * delta_omega, 0, 1)` and `M_power = clamp(0.90 - 36.45
* delta_omega, 0, 1)`, with the `[0, 1]` clamps documented as HARES safety
guards. Continuous defrost is the `VrfSysCurve` default. The existing discrete
`DefrostCycleTracker` is supported as an optional extension: it advances once
per `step()` and, between events, re-normalizes the averaged weather derate
onto the non-defrost active fraction (`capacity = 0.875 * capacity_reduction_factor`
and `power = 0.954` for `OnDemand`; `capacity =
clamp(M_cap / (1 - f), 0, 1) * capacity_reduction_factor` and `power =
max(M_power / (1 - f), 0)` for `Timed`), which is explicitly a HARES
coarse-step extension rather than EnergyPlus event-level parity. Reverse-cycle defrost load enters heating raw PLR multiplicatively and
is never subtracted a second time from available capacity; the base defrost
power is scaled by the shared condenser `RTF` exactly once.

The mode reversal lock defaults to `300 s` and is validated in `[0.0, 3600.0]`,
with `0.0` disabling it for EnergyPlus parity. The timer advances strictly
once in `step()`, continuing while the outdoor unit is `Off`; entering `Off`
is immediate and does not reset it; restarting the same non-off mode is
immediate; an opposite-mode request while the timer is below the lock holds
the previous non-off mode if any head still has demand in that mode and
otherwise holds `Off`, preventing an intervening `Off` step from bypassing the
lock; the timer resets only when an actual `Heating <-> Cooling` reversal
commits. Heads demanding the rejected mode are mode-suppressed with zero
delivery and full original sensible demand recorded as unmet, and the mode,
timer, last non-off mode and defrost tracker all ride the composite's atomic
checkpoint blob so mid-reversal and mid-defrost restores are bitwise
continuous.

Pinning tests: `crates/hares-equipment/src/hvac/multi_head/tests.rs`,
`crates/hares-equipment/src/hvac/multi_head/step.rs`,
`crates/hares-equipment/src/hvac/multi_head/controls.rs`,
`crates/hares-equipment/src/hvac/multi_head/checkpoint.rs`, and
`crates/hares-core/tests/multi_head_runtime.rs`.

## The interior exchange projection uses exact-T^4 StarMesh longwave and dynamic ISO 15099 window convection

The StarMesh A-matrix bakes interior radiation conductances linearised at
293.15 K and the simple-window decomposition bakes one static interior
film into each glass node. The production solver now reconstructs every
conditioned interior RC surface and conditioned exterior window glass node
from its construction-time floating-surface Schur map and injects the
nonlinear delta per step in two ordered projections:

- **Exact-T^4 interior longwave (L):** for each zone's area-and-emissivity
  weighted StarMesh radiation enclosure (`InteriorRadiationEnclosure`),
  the exact T^4 radiosity net flux `q_i = w_i sum_j(ea_j T_j^4) - ea_i
  T_i^4` is evaluated at the reconstructed surface temperatures and
  injected as the delta from the baked 293.15 K linearised flux. The
  enclosure preserves the existing area-weighted topology and the
  `EMISSIVITY_WINDOW = 0.84` glass edge; no uniform `T_ref` or `h_rad`
  scaling and no ScriptF outdoor-driving-temperature arm is used. The
  correction is solved to its fixed point with guarded Anderson(1) vector
  acceleration and a 1e-9 W residual tolerance; invalid shapes or non-finite
  temperatures fail closed or reject the construction metadata.
- **Dynamic ISO 15099 window interior convection (W):** each conditioned
  exterior window glass node receives one dedicated input column
  (Norton weights from its floating-surface Schur map), and each step
  evaluates the ISO 15099 section 8.3.2.2 interior natural-convection
  coefficient at the reconstructed glass and zone-air temperatures, the
  site pressure, the solved zone humidity ratio, the existing moist-air
  density helper, and the dry-air/water-vapour specific-heat mixture. The
  film uses the general window height (an explicit fixture height when
  present, otherwise `NaturalVentilationConfig::DEFAULT_WINDOW_HEIGHT_M =
  1.2192 m`; no BESTEST-only 2.0 m special) and applies the equal-and-
  opposite delta from the static decomposition film. Window emissivity is
  the unified 0.84 policy on both the U-factor decomposition and the
  StarMesh edge.
- **Combined ideal-capacity fold:** the conditioned-zone ideal capacity is
  solved against the exact combined L+W and unified two-sided TARP
  response so a delivered capacity lands the zone on the declared
  thermostat bound. The opaque TARP reconstruction includes the window
  glass-node sibling sources, so its backward-Euler flux closes at the
  fully reconstructed final state on both uncoupled and Woodbury-coupled
  paths. Design-day sizing uses the same fold against its scratch solver.
  The pipeline defers the nonlinear projection from the pre-dispatch
  prepare vector to the post-dispatch integrate phase. The capacity result
  is cached for exact-key integrate replay; a replay miss invalidates that
  result and solves cold, so a capacity solve's cache history cannot change
  the delivered state. The hot path remains allocation-free. Restore
  invalidates those result and warm caches before adopting the checkpoint's
  thermal state, and a failed prepare or integrate restores the committed
  pressure and humidity capture with the other rolled-back inputs. The
  construction validates the initial window-film environment, and the
  environment-aware restore seam
  (`ThermalSolver::restore_state_with_environment`, used
  by both dwelling checkpoint restore paths) rejects missing zones and
  invalid (non-finite or non-positive pressure, or non-finite or negative
  humidity) film inputs before mutation, then captures the staged
  checkpoint site pressure and solved zone humidity before any
  post-restore ideal-capacity solve, so dynamic window-film continuation
  stays bitwise identical; a snapshot-only `restore_state` leaves those
  environment inputs at construction-time values. Window heat-gain
  diagnostics include both dynamic interior corrections at the committed
  glass and zone temperatures, and massless Kiva ground drivers include the
  corrected window-glass source in their implicit interface solve.
- **Performance constraints:** all response columns, sensitivities,
  geometry, enclosure coefficients, and scratch buffers are preallocated
  at construction; the per-step path performs no heap allocation, no
  schema or version change (`THERMAL_SNAPSHOT_SCHEMA_VERSION` 11,
  `CHECKPOINT_VERSION` 45, `ENVELOPE_VERSION` 4), and the checkpoint
  restore path stays bitwise identical.

Measured on the ten active BESTEST fixtures (8760 hourly steps, exact annual
values rounded here):

| Case | Annual heating (kWh) | B8 band | Annual cooling (kWh) | B8 band | Peak/min (C) |
| --- | ---: | --- | ---: | --- | --- |
| 195 | 4069.212994 | [3951, 4217] in | 600.081365 | [592, 712] in | 20.00 / 20.00 |
| 395 | 4637.335136 | [4565, 5145] in | 10.729808 | [4, 21] in | 27.00 / 20.00 |
| 600 | 4434.271977 | [3993, 4504] in | 5940.353075 | [5432, 6162] in | 27.00 / 20.00 |
| 600FF | 0 | [0, 0] in | 0 | [0, 0] in | 67.02 / -13.09 |
| 640 | 2747.273725 (energy) | [2403, 2682] +65.27 over | 5702.961416 | no B8 cooling band | 27.00 / 10.00 |
| 650 | 0 | [0, 0] in | 4858.870398 | [4186, 4945] in | 35.65 / -18.17 |
| 900 | 1768.077123 | [1379, 1814] in | 2439.531559 | [2267, 2714] in | 27.00 / 20.00 |
| 900FF | 0 | [0, 0] in | 0 | [0, 0] in | 44.82 / 0.77 |
| 920 | 3411.801428 | [2956, 3607] in | 2793.316344 | [2549, 3128] in | 27.00 / 20.00 |
| 950 | 0 | [0, 0] in | 696.616237 | [586, 707] in | 34.35 / -13.59 |

Case 900FF minimum enters [0.6, 2.2] C at 0.773108 C (+0.173108 K margin);
Case 600 heating and Case 900 heating enter their B8 bands; Case 640
heating energy is the only remaining B8 residual (2747.274 kWh, +65.274
over 2682) and keeps the heating disposition open. All 15 evaluated A3 rows are WITHIN, both A3 groups remain REFUSED only for the unchanged
incomplete fixture set, 900C 2439.532 is inside [2350, 2600], R900 0.0760 <
0.0967, R600 0.0797 < 0.1921, and every default timestep-sweep metric stays
within the unchanged 5 percent bound. Case 950 annual cooling 696.616 <= 707
is an Annex B8 band [586, 707], not an Annex A3 row.
No BESTEST band, drift tolerance, fixture U/SHGC, schema, or golden file was
changed.

A named limitation of the current shortwave model is the absent absorbed-zone
solar split: transmitted solar is distributed across interior surfaces by
area-weighted absorptance without a separate absorbed-zone partition, and
`crates/hares-envelope/src/thermal_solver/solar.rs` is unchanged. The current
Case 950 annual cooling 696.616 kWh sits inside its Annex B8 band [586, 707]
(the Annex A3 Case 950 row is the Case 950 - Case 900 cooling difference),
Case 900 July 14 RMSE 0.0760 kWh is below the 0.0967 limit, and Case 900
annual cooling 2439.532 kWh is inside the A3 [2350, 2600] range. All five heating rows are recorded: Case 600 4434.272 kWh
inside [3993, 4504], Case 640 2747.274 kWh energy over 2682, Case 900
1768.077 kWh inside [1379, 1814], Case 920 3411.801 kWh inside [2956, 3607],
and Case 195 4069.213 kWh inside [3951, 4217]; Case 640 alone remains outside
B8, so the heating disposition stays open with no constant tuned.

The exact-T^4 and window physics also moves the non-BESTEST recorded pins,
each re-measured on this tree and locked without weakening a band:
`tests/parity/metrics.rs` `cz6b_resistance_res_wh` HVAC actual
5.296925517 -> 5.289248370 kWh and total site actual 5.617285309 ->
5.609608161 kWh (reference sides and raw divergences 17.14 % / 16.32 %);
`cz4a_ashp_hpwh_active` attic MAE 1.749375905 -> 1.750248007 C;
`cz5a_minisplit_gas_wh` peak HVAC actual 11.733299822 -> 11.731578109 kW
against unchanged 14.809398647 kW (20.78 % raw); `resstock_bldg0112631_24h`
HVAC actual 44.226860682 -> 43.435736805 kWh (raw divergence 12.25 %), peak
0.920562882 -> 0.920609974 kW, water-heating actual unchanged at
12.484825831 kWh; Python 24 h OCHRE parity HARES heating 22.3728 ->
22.1711 kWh and total 43.7803 -> 43.5786 kWh; and the 48 h thermal trace
HARES heating 22.8180 -> 22.4908 kWh, worst-6 h 2.2069 -> 2.2277 C, 48 h
mean 0.4503 -> 0.4542 C, overnight worst 1.1569 -> 1.1581 C, and overnight
mean 0.4523 -> 0.4572 C. The two-stage HVAC curve test's cooling stage
capacities move from [1300, 2100] W to [800, 1400] W and its heating stage
capacities move from [6000, 10000] W to [5500, 9000] W so the high stage is
still exercised at 60/900/3600 s under the lower design loads; every
stage-control assertion is unchanged. The
`alignment_oracles_regressions` cold-start activity centres move from step
6 to step 20 (ASHP) and step 8 to step 22 (mini-split) under the same
physics, and the warm-up non-finite regression now matches the live
interior-exchange `Envelope` error message. The observe-build conditioned
oracle records the named model difference between HARES and OCHRE per
scenario and season (for the ideal winter heating mean, 1807.45 W against
OCHRE's 2543.78 W, a 736.3 W named difference with a 446.4 W compact-Kiva
floor heat-gain component) and holds the residual to the unchanged 600 W
gross-regression bound.

The remaining fixture pins that depended on the old load level are
recalibrated without weakening an assertion: the cz4a diagnostics snapshot
re-captures from the live run; the autosizing clamp fixture moves to a
colder pre-dawn January window (January 18 at 05:00) so the clamped
nameplate stays above the ASHRAE 152 duct validity floor; the two-stage
HPXML heating fixture nameplate moves from 4000 to 3000 Btu/h so the
above-top load still reaches the top stage and backup at every resolution;
the ER lockout fixtures seed the cold-start zone with a 4 C setpoint
deadband so the backup element runs before the setpoint raise while the
heat pump alone still lifts the zone during lockout; the heating
load-fraction fixtures use the colder pre-dawn or evening hours where
heating demand is live; the humid-summer mini-split latent share re-pins to
19-21% at the measured 20.37% (central AC 26.35%); and the natural-vent
60 s window-closure test skips the full-defrost fan-only step when checking
dynamic-duct exercise.

## Explicit physics profiles: Accurate is the exact default and Fast is a provisional simplified opt-in

`SimulationConfig.physics_profile` selects the physics fidelity profile:
`accurate` (the default) or `fast`. The value is a closed two-variant enum
(`hares_input::PhysicsProfile`) with snake_case serde spelling, a stable
`as_str`/`Display` label, and a `FromStr` error naming both accepted tokens.
An absent `SimulationConfig` TOML/JSON key resolves to `accurate`; an unknown
token is rejected; the value always serializes explicitly and travels through
config, run provenance, replay exports, dwelling checkpoints, fleet snapshots, and golden
manifest/header identity. No HPXML element, override key, CLI flag,
environment variable, Cargo feature, or global selector changes it, and a
fleet never mixes profiles.

`fast` is a first-class typed opt-in inside the same solver, not a separate
implementation and not a silent downgrade. In this release it remains
**provisional and unadvertised**: the committed measured validation envelope
records legitimate cases above the pre-registered ceilings (Case 195, 395,
and 950 cooling hourly load MBE and delivered-energy ratio, and the
delivered-energy active median), and the paired resource campaign does not pass every affected
wall/RSS comparison, so Fast carries no BESTEST, A3, EnergyPlus-parity, or
performance claim and is not publicly accepted. Its measured summary, declared
envelope, and pre-registered ceilings are in `docs/validation.md`; three
committed Fast golden manifests and short-window Fast pins lock representative
outputs. Accurate remains the correctness default. Both profiles keep the same solver,
the same shared non-interior-exchange physics (exterior skin/convection and
longwave, solar, infiltration, multi-zone doorway mixing and partitions,
ground coupling, ducts, HVAC, equipment, and weather), the same closure and
invariant checks, the same fail-closed validation style, and zero steady-state
hot-path allocation.

### Accurate exact interior exchange and its boundaries

Accurate is the default profile. Its interior-exchange model is
EnergyPlus-aligned, not a claim of complete EnergyPlus parity:

- **Interior convection:** every conditioned interior RC surface (including
  both faces of an inter-zone partition and floating unconditioned indoor
  zones) carries the exact Schur/Norton floating-surface reconstruction and
  evaluates the EnergyPlus detailed TARP coefficient on both sides of the
  signed surface-air difference. The projection solves
  `x + r_eff * A * (h_live(x) - h_static) * x = x0` in the cube-root
  coordinate with a safeguarded Newton solve (enhanced/reduced TARP slopes and
  the `TARP_LOW_H_CONV_LIMIT_W_M2_K = 0.1` lower clamp), and injects
  `delta_h = h_live - h_static` as an equal-and-opposite surface-to-zone
  transfer. The coupled multi-surface solve and the ideal-capacity fold use
  the same nonlinear response; the pre-projection input vector and the
  capacity result are cached only for exact-key replay and invalidated on
  restore or a replay miss. There is no activation threshold and no withheld
  negative correction.
- **Interior longwave:** each zone's emitted StarMesh radiation enclosure
  (`surface_len >= 2`) reconstructs its surface temperatures from the same
  Schur maps and injects the exact area/emissivity-weighted T^4 radiosity net
  flux minus the baked 293.15 K linearized flux. An enclosure with fewer than
  two surfaces is not eligible and reports the effective linearized model
  (`star_mesh_linearized_293k`). The glass edge keeps the unified 0.84 window
  emissivity and the opaque interior emissivity stays the resolved boundary
  value.
- **Window interior convection:** each conditioned exterior window glass node
  has one dedicated Norton input column and evaluates the ISO 15099 section
  8.3.2.2 interior natural-convection coefficient at the solved glass and
  zone-air temperatures, site pressure, solved zone humidity ratio, moist-air
  density, and dry-air/water-vapour `cp` mixture, using the general window
  height default (`1.2192 m`) unless the fixture declares one. It injects the
  difference from the static U-factor decomposition film as an equal-and-
  opposite glass-to-zone transfer. A dwelling with no eligible exterior window
  reports the effective static film (`static_u_factor_film`).
- **Surface injection and capacity fold:** every eligible conditioned
  interior RC surface receives the exact Schur/Norton surface injection with
  `radiation_frac = 1.0` (all absorbed solar and radiant gain deposits at the
  floating surface node once), and adjacent indoor partition faces carry their
  own outer Schur maps. The ideal-capacity solve folds the combined nonlinear
  convection/longwave/window response into its target-zone input with a fused
  block-ordered Newton solve and a nested safeguarded capacity root as fallback;
  design-day sizing runs the same fold against a scratch solver. Missing
  eligible metadata, columns, maps, or enclosure coverage fails closed with a
  typed error naming the profile and the broken wiring; there is no automatic
  downgrade to a simpler profile.
- **Known boundaries:** the exact interior-exchange physics does not model a
  detailed double-pane cavity or glass-absorbed shortwave warming, and the
  shortwave model has no absorbed-zone solar split. Those are named limits of
  the Accurate interior exchange: the profile is aligned with EnergyPlus's
  interior-convection/radiation/window formulation, not a complete parity
  claim for every surface and glazing detail. A zero-eligible category is
  allowed and truthfully reports its effective linearized, frozen, or static
  model while the profile token stays `accurate`.

### Fast simplifications

Fast restores the legacy simplified interior-exchange wiring inside the same
solver. Every simplification below is a deliberate, documented approximation;
the set is coherent and shared physics is untouched. Fast does no per-step
exact interior-exchange work and allocates no exact-only scratch.

#### Frozen ASHRAE Simple orientation films

Fast freezes the interior convection coefficient in the A-matrix by
orientation and never evaluates a per-step TARP correction:

```text
h_c = 3.076 W/(m^2 K)   vertical (|cos(tilt)| < 0.3827)
h_c = 4.040 W/(m^2 K)   horizontal (|cos(tilt)| >= 0.9239), warm side below (cos(tilt) > 0)
h_c = 0.948 W/(m^2 K)   horizontal (|cos(tilt)| >= 0.9239), warm side above (cos(tilt) < 0)
h_c = 3.870 W/(m^2 K)   tilted (0.3827 <= |cos(tilt)| < 0.9239), warm side below (cos(tilt) > 0)
h_c = 2.281 W/(m^2 K)   tilted (0.3827 <= |cos(tilt)| < 0.9239), warm side above (cos(tilt) < 0)
G_conv = h_c * A        static conductance carried in the A-matrix
R_film = 1 / h_c
```

The direction rule is the geometric one: `tilt` is the outward-normal tilt,
so a roof-class surface (outward normal up, interior face toward the warm
zone) freezes the enhanced value and a floor-class surface the reduced one.
This is EnergyPlus's ASHRAE "Simple" interior convection table
(`CalcASHRAESimpleIntConvCoeff`) and matches the frozen-film model OCHRE
uses. **Rationale:** the frozen film is stable, linear, cheap, and matches
TARP within about 0.12% on vertical surfaces at the 12.9 K reference
temperature difference; it is the same baseline the Accurate projection
linearizes around. **Known limitations and scope:** agreement varies with
the temperature difference, and the film ignores its live value and direction
(the branch choice can change the coefficient severalfold; the frozen horizontal
values alone are 4.040 versus 0.948, and buoyancy on a sunlit floor or cold
ceiling is not captured), so Fast should not be used where surface-film
directionality or comfort extremes are the quantity of interest.

#### Baked 293.15 K linearized StarMesh longwave

Both profiles bake the StarMesh inter-surface radiation network at the
293.15 K reference temperature; Fast keeps that linearized network as its
entire interior longwave model, with no exact-T^4 delta:

```text
h_rad(epsilon, T_ref) = 4 * epsilon * sigma * T_ref^3, T_ref = 293.15 K
G_rad = h_rad(epsilon, 293.15 K) * A
h_rad(0.90, 293.15 K) ~= 5.143 W/(m^2 K)
```

Each interior surface and each exterior window glass edge connects to the
zone star node with `G_rad`, and the star-mesh (Y-Delta) elimination folds
the exchange into the RC conductance matrix. **Rationale:** the linearized
conductance is exact at the reference point, preserves energy conservation
in the network, and replaces a nonlinear per-step radiosity fixed point with
one precomputed linear operator. **Known limitations and scope:** the true
coefficient scales with `T^3`, so the linearization error grows as surface
temperatures move away from 20 C (free-float peaks/troughs, strong solar
gain, radiant asymmetry, and attic/garage extremes are the most sensitive
cases). It does not model surface-to-surface T^4 non-linearity or the
emissivity/radiosity redistribution around an enclosure. The ray-tracing
topology and window emissivity policy are shared with Accurate; only the
per-step nonlinear correction is omitted.

#### Static U-factor window interior film and absent glass-node columns

Fast keeps the static interior film from the window's U-factor
Step-1 decomposition and gives each window no dedicated glass-node input
column, Schur map, or dynamic exchange metadata:

```text
R_int(U) = 1 / (0.359073 * ln(U) + 6.949915)        for U < 5.85 W/(m^2 K)
R_int(U) = 1 / (1.788041 * U - 2.886625)             for U >= 5.85 W/(m^2 K)
R_ext(U) = 1 / (0.025342 * U + 29.163853)
R_glass(U) = 1 / U - R_int(U) - R_ext(U)
h_si = 1 / R_int(U)
h_conv = max(h_si - h_rad(0.84, 293.15 K), 0.1)
G_window,conv = A * h_conv
G_rad(glass) = A * h_rad(0.84, 293.15 K)
```

**Rationale:** the EnergyPlus Window Calculation Module's Step-1
decomposition supplies a physically consistent rated interior film and glass
resistance; keeping it static avoids the dedicated glass-node columns and the
per-step ISO 15099 evaluation while retaining the window's U-factor
conduction path and the shared exterior window model. **Known limitations
and scope:** the film does not respond to zone-air or glass temperature,
site pressure, zone humidity, or window height; there is no dedicated
glass-node input column or Schur map, so the dynamic interior-film correction
is absent and the glass-node heat-gain diagnostics use the static film. The
window U-factor, SHGC, solar transmittance, overhang, and exterior film physics are
unchanged from Accurate; only the interior film dynamics and glass-node
wiring differ.

#### Slab-only Schur/Norton injection and the two-path radiation divider

Fast requests primary interior Schur targets only for `Slab` boundaries
(plus massless ground-coupled foundation walls needed for Kiva
reconstruction) and passes no outer adjacent-indoor-face target maps. Only a
slab with indoor interior wiring receives the exact Schur/Norton floating-
surface injection with `radiation_frac = 1.0`; every other surface keeps the
base-style two-path divider:

```text
q_surface = radiation_frac * q
q_air     = (1 - radiation_frac) * q
radiation_frac = R_film / (R_film + R_inner_half)
```

with the window path using the Step-1 U-factor decomposition divider
`radiation_frac = R_int / (1/U)` as already described, and the divider
falling to `1.0` when there is no inner half-layer. **Rationale:** this is
the legacy coherent slab-linear wiring: the slab's floating surface node is
still eliminated exactly through its Schur/Norton map, while non-slab
surfaces use the simpler parallel conductance divider without an outer
partition-face map. **Known limitations and scope:** non-slab surfaces do not
get exact surface-temperature reconstruction for solar/radiant injection,
adjacent indoor partition faces do not get separate outer Schur maps, and the
window glass-node columns are absent (as above). The thermal state dimension
is unchanged; only input columns and metadata are trimmed. If exact interior
metadata or extra window columns appear under Fast, construction fails closed
naming the profile and wiring rather than running a hybrid state.

#### No per-step interior projection and the retired slab floor-buoyancy projection

Fast applies no nonlinear interior-exchange projection and no floor-buoyancy
projection:

```text
Fast: h_live = h_static, delta_h = 0, delta_q_projection = 0, delta_q_floor_buoyancy = 0
Accurate: delta_h = h_live(x) - h_static, solved through the backward-Euler balance
          x + r_eff * A * delta_h * x = x0
```

The earlier slab-only floor-buoyancy projection (a conservative backward-
Euler upward TARP term `h_up = 9.482 / (7.238 - |cos(tilt)|) * dT^(1/3)`
above the frozen winter downward film) is retired entirely: Accurate no
longer runs it because its unified two-sided TARP projection covers every
conditioned interior surface and both signs of `delta_h`; Fast does not
restore it. **Rationale:** Fast resolves its interior surface balance through
the frozen linear A-matrix plus the slab-linear injection, so adding a
nonlinear per-step projection would reintroduce the exact path's scratch,
iteration, and coupling work it is meant to omit. **Known limitations and
scope:** Fast does not correct the frozen film for live surface-air
temperature difference, sunlit floor buoyancy, or cold-ceiling buoyancy, and
it does not fold a nonlinear interior exchange response into the ideal-
capacity solve. Because the retired slab floor-buoyancy projection is absent
from both profiles, **Fast is not bitwise identical to the pre-profile
engine**: it differs from the old base wiring on slab homes (where the
retired floor-buoyancy projection ran) and is not guaranteed bit-identical
elsewhere, and it makes no pre-exact bitwise compatibility promise. Consumers
needing old-engine bits must pin an old engine build; no legacy profile or
slab floor-buoyancy toggle exists.

### Profile identity, read-back, and persistence

The single `PhysicsPlan` in `hares-core` (beside `SolverInputs` and
`build_default_solvers`) owns every profile-to-wiring decision: Schur target
selection, outer Schur maps, window glass-node columns, exact metadata
population, fail-closed post-build validation, and the effective read-back.
The solver hot path never reads `PhysicsProfile`; it branches only on
metadata emptiness/active flags (`has_nonlinear_interior_exchange()`,
`interior_exchange.is_active()`), so there is one solver and no duplicated
Fast/Accurate implementation. Fast trims exact-only construction: exact
vectors, response bases, and `InteriorExchangeState` row/needed-row tables
are zero-length or skipped when no nonlinear interior exchange is active, and
the dynamic-window diagnostic/restore/design-day call sites are gated the
same way.

`ResolvedModel.physics` (Rust), `Dwelling.resolved_model()["physics"]`, and
`DwellingBlueprint.validate()["physics"]` (Python) report the built solver's
effective identity and models from metadata after plan validation, never from
the requested flag alone:

```text
profile: accurate | fast | experimental_script_f
interior_longwave: star_mesh_exact_t4 | star_mesh_linearized_293k | script_f_experimental
interior_convection: tarp_per_step | ashrae_simple_frozen
window_interior_convection: iso_15099 | static_u_factor_film
```

There is no duplicate top-level `physics_profile` field or key. A zero-
eligible category reports the effective fallback model while the profile
token stays as requested. The experimental ScriptF construction keeps its
readback-only `experimental_script_f` / `script_f_experimental` identity,
which cannot be persisted: checkpoint save, load, prepare, and building
restore refuse it with a typed `InvalidState` before serialization or
mutation.

`DwellingCheckpoint` carries a required top-level `physics_profile` with no
serde default, and `CHECKPOINT_VERSION` is `45` (`THERMAL_SNAPSHOT_SCHEMA_VERSION`
stays `11`, `HARESFS\0 ENVELOPE_VERSION` stays `4`, and the runtime sidecar
stays `2`). Validate checks the format version and then the profile
immediately, before thermal validation or any mutation, on load, prepare,
restore, segmented continuation, Python, and fleet snapshot paths; a
cross-profile checkpoint fails with a typed `InvalidState` naming the
building, both profiles, and the remediation, while a same-profile full
checkpoint restore stays bitwise and re-saves the same checkpoint bytes. The raw
`ThermalSnapshot` schema-11 `migrate_legacy_window_inputs` policy is narrow
and asymmetric: a raw snapshot carries no profile identity, so a Fast raw
snapshot restored directly into an Accurate solver is zero-filled at the new
window columns and accepted as legacy, while an Accurate raw snapshot
restored into a Fast solver does not migrate (`window_count == 0`) and fails
the input-length validation. This is not bidirectional raw cross-profile
rejection; the dwelling checkpoint's top-level profile gate is the
profile-compatibility boundary, and no checkpoint-level legacy compatibility
claim is made across profile layouts.

Fleet construction enforces one profile per aggregating fleet with a typed
`FleetError::HeterogeneousPhysicsProfiles` (Python `ValueError`) naming both
homes and both profiles, checked deterministically before partial preparation
errors; it applies to `Fleet::from_buildings`, `SteppableFleet` constructors,
Python wrappers, and multi-dwelling gym/vector runtimes that aggregate one
result. `VecDwellingGymEnv` is explicitly exempt because its environments are
independent instances. `Fleet::from_resstock` accepts an optional profile
(`None` resolves to the default) and threads it through `resstock_sim_config`
to every home; separate fleets may use different profiles and a fleet never
silently filters homes. `SimulationPlan` carries one config (and therefore
one profile) across all segments.

Golden manifests and headers bind the profile explicitly: `GoldenDoc`
requires `physics_profile` with no serde default, dwelling and fleet
manifests require `[simulation].physics_profile` (rejecting a top-level key),
`resstock_fleet` requires the top-level key (rejecting `[simulation]`), and a
header/manifest mismatch fails with typed
`FrameGoldenError::PhysicsProfileMismatch` naming the golden path, header
profile, and manifest profile before any run, digest, or frame write in
Compare, Delta, compare_all_one, and materialize. The ResStock adapter passes
the manifest's profile to `Fleet::from_resstock`. All twelve committed golden
manifests and headers explicitly declare `accurate`, and three Fast manifests
and headers explicitly declare `fast`; no golden format version field exists,
and all fifteen compare bitwise identical under `frame_golden compare-all`
(fourteen in the default lane and `full_year_900s_dst` in the `-F dst` lane).

Pinning tests: `crates/hares-input/src/config.rs`,
`crates/hares-core/src/dwelling/physics_plan.rs`,
`crates/hares-core/tests/wiring_properties.rs`,
`crates/hares-core/tests/checkpoint_regressions.rs`,
`crates/hares-core/tests/whole_step_allocation.rs`,
`crates/hares-core/tests/physics_profile_e2e.rs`,
`crates/hares-envelope/src/thermal_solver/snapshot.rs`,
`crates/hares-envelope/tests/interior_exchange.rs`,
`crates/hares-fleet/src/fleet/tests/construction.rs`,
`crates/hares-fleet/src/fleet/tests/snapshot.rs`,
`crates/hares-fleet/tests/physics_profile_e2e.rs`,
`tools/frame_golden/tests/{golden,manifest,cli,physics_profile_e2e}.rs`, and
`tests/python/test_physics_profile_e2e.py`.

## The BESTEST Case 640 morning setback recovery ramps linearly at subhourly steps

ANSI/ASHRAE 140-2020/2023 Section 7.2.2.1.4 defines Case 640's thermostat
schedule as 10 C from 23:00 to 07:00, a linear ramp from 10 C at 07:00 to
20 C at 08:00, 20 C from 08:00 to 23:00, and 27 C cooling all hours. The
fixture and the synthetic setpoint surface previously stepped 10 -> 20 C at
07:00 on a 3600 s grid; because the lightweight zone air node's time constant
is minutes, holding the hour's constant setpoint drove the zone to ~19 C in
the first ten minutes of the recovery hour, inflating morning pick-up and
annual heating energy to 2747.274 kWh, above the unchanged Annex B8
[2403, 2682] kWh band.

The synthetic `[setpoints]` table gains `heating_ramp_hours` (default empty,
`crates/hares-core/src/dwelling/synthetic.rs`): a list of hours whose heating
setpoint ramps linearly from the previous hour's endpoint to that hour's
endpoint instead of stepping at the hour boundary. `heating_schedule_c`
remains the single owner of the 24 hourly endpoints; the declaration fails
closed when `heating_schedule_c` is absent, an hour is outside `0..24`, an
hour repeats, or either ramp endpoint is the heating-disabled sentinel. Each
step inside a declared hour targets the ramp at that step's end, including a
step that crosses the ramp's start boundary, and steps outside ramp hours hold
their hour's value. The ramp resolves at any `time_res` up to one hour (a
3600 s step evaluates the hour's endpoint, the pre-ramp step); a coarser step
that could skip the declared ramp hour is rejected at construction. A run that
starts inside a ramp initializes the zone from the instantaneous value at its
resolved civil start, including the site's DST rule, rather than the hour's
target endpoint. The expansion emits the canonical
`heating_setpoint` schedule column, which the assembly reads through the existing
`ScheduleSource::ColumnRef` chain, warm-up replay, and checkpoint
serialization with no schema or checkpoint version change.

The canonical column also closes two latent gaps on the same seam: the
both-axis `Ideal HVAC` unit (`crates/hares-input/src/schedule_resolve.rs`)
consumes the `heating_setpoint` and `cooling_setpoint` columns like the
standard heating/cooling classes (its non-column tiers stay with those
classes, so one-sided fixtures emit no default-profile warning), and replacing
a resolver-seeded `DailyProfile` source with a column clears the profile's
hour-0 companion constant so neither `IdealHvac::init` nor `HvacCore::init`
reads it as a user-named deadband axis. On the synthetic path, a declared ramp
clears the resolver-seeded heating profile from the specs before the
blueprint freezes, so the ramped column is the sole active heating source and
raises no false HPXML/column overlap warning while
`Building::heating_weekday_setpoints_c` still supplies the initial zone
temperature and autosize inputs.

`tests/fixtures/bestest/640.toml` now declares `time_res = 900` (4 steps per
hour, 35040 steps per year) and `heating_ramp_hours = [7]`. Measured on this
tree at 900 s: Case 640 annual heating energy 2676.354 kWh (inside [2403,
2682]), annual cooling 5706.377 kWh (no Annex B8 cooling band), peak zone
temperature 27.00 C and minimum 10.00 C; Annex A3 Case 640 - Case 600 heating
-1757.918 kWh and cooling -233.977 kWh, and Case 640 February 1 r 0.9965 and
RMSE 0.2308 kWh (limit < 0.6559). Every active BESTEST metric sits inside its
unchanged Annex B8 band, so `tests/bestest/mod.rs`'s out-of-band
`drift_baseline` table and bypass are retired and Case 640's five zero-ULP
pins are re-measured. The committed profile-validation envelope was
re-measured on the same tree so its Corpus A fingerprint and Case 640
diagnostics cover the updated fixture. The earlier measurement table above
(Case 640 2747.274 kWh, +65.27 over 2682) and its "heating disposition
remains open" note are superseded by this entry. No band, tolerance, fixture
U/SHGC, golden manifest, fenced solver file, or schema/checkpoint version
changed.
