# Deliberate Divergences from Reference Implementations

Every entry is a place where HARES knowingly differs from OCHRE (or another
reference) on physics. Each divergence exists because the first-principles
derivation or a more authoritative reference (EnergyPlus Engineering
Reference, ASHRAE) demands it. Anyone re-aligning with the reference
implementation will "fix" these back; this ledger is what stops that.

The two references are framed by their design goals. OCHRE is a
controls-first residential co-simulation tool: its physics models are
deliberately lightweight, in service of performance and simplicity for
residential controls research, and a simpler model there is consistent
with that design goal. EnergyPlus is the validated building-physics
reference HARES measures itself against. The divergences below exist
because HARES's charter is physics depth; OCHRE remains the parity
corpus for control semantics, input conventions and fleet scheduling.

Entry format: quantity → reference behavior → HARES behavior →
justification → class → measured impact → pinning tests. The class is
the triage taxonomy's: (a) the reference keeps this model simple, and
HARES follows the deeper upstream reference (EnergyPlus, ASHRAE,
OpenStudio-HPXML); (b) HARES's own model was defective, since fixed;
(c) architecture, a HARES convention; (d) comparison, an artifact of
the references' differing scopes.

---

## D-001: Exterior radiative-split resistance (`rad_res_k_w`)

- **Quantity:** the outside skin's radiative coupling: the film's parallel
  split against OCHRE's bare-film divider.
- **Reference behavior:** OCHRE `BoundarySurface.radiation_res =
  res_film / area` (Envelope.py:257). The exact parallel form
  `res_film * res_material / (res_film + res_material) / area` is present in
  OCHRE's source but **commented out** (line 258), with the note
  "radiation resistance assumes res_material >> res_film".
- **HARES behavior:** `skin_rad_coupling` (solver_builder.rs) emits the exact
  parallel (Thévenin) form `R_film·R_half/(R_film + R_half)/area`.
- **Justification:** Eliminating the skin node from the outside-face heat
  balance (outdoor, R_film, skin, R_half, mass node) gives the exact skin
  equation `T_skin = t_init + (solar + q_lwr)·R_parallel` with
  `R_parallel = R_film·R_half/(R_film+R_half)`; the divider injection
  `rad_frac = R_film/(R_film+R_half)` plus the series A-matrix edge is then
  exact at every state, for any resistance ratio. The bare-film form
  over-drives the skin by `(solar + q_lwr)·R_film²/(R_film+R_half)` whenever
  the outermost half-layer conducts comparably to the film (wood siding,
  stucco, metal skins; the ASHRAE 140 case-600 wall). EnergyPlus
  `CalcOutsideSurfTemp` solves the outside face with every path carrying its
  own parallel conductance, with no film-split approximation at all.
- **Class:** (a). The reference's divider uses the bare film, exact when
  `res_material >> res_film` (the condition its source's comment states);
  HARES follows the exact parallel form, the deeper upstream physics.
- **Measured impact:** steady-state free-float error 0.392 K on an assembled
  siding wall pre-fix, exact post-fix; freefloat-oracle opaque exterior gap
  vs OCHRE 30.9 % → 7.3 % once this fix and the absorbed-flux diagnostic
  semantics (D-002) both landed; BESTEST/parity zone-temp MAEs moved only
  ~3×10⁻⁴ K (their skins are not thin-skin dominated).
- **Pinning tests:** `crates/hares-envelope/tests/exterior_skin_balance.rs`
  (closed-form steady state, insulated + conducting skins),
  `solver_builder::tests::skin_rad_coupling_uses_parallel_resistance`,
  `longwave::tests::iterative_skin_temperature_satisfies_exact_skin_balance`.

## D-002: Exterior skin diagnostics report absorbed flux, not the injected share

- **Quantity:** what the exterior-skin diagnostics report: the skin-level
  absorbed flux against the rad_frac-scaled injection.
- **Reference behavior:** OCHRE reports `surface.solar_gain` (absorbed at the
  skin, W (`Irradiance (W) × absorptivity`, Envelope.py:1133) and
  `surface.lwr_gain` (net skin LWR); the rad_frac-scaled injection into the
  RC node is internal and unreported.
- **HARES behavior (since the diagnostic correction):** `opaque_solar_w`,
  `exterior_lwr_w`, and `opaque_solar_lwr_w` report the skin-level quantities
  across BOTH
  application paths (iterative + linearized), accumulated where the physics
  computes them, not `u`-vector deltas at module boundaries, which mixed
  injected and absorbed semantics and read `opaque_solar_w` as 0.0 on any
  fully iterative-routed building.
- **Justification:** like-for-like parity with OCHRE's
  "{boundary} Ext. Solar/LWR Gain (W)"; a diagnostic that is a view of the
  mechanism cannot silently disagree with it.
- **Class:** (b) in HARES (the mixed semantics were HARES's own error),
  recorded as the contract of record.
- **Measured impact:** the freefloat oracle's opaque comparison became
  like-for-like (see D-001); the earlier gross/net confusion becomes
  unprovable: the gross is the absorbed skin flux, the zone load is the
  inside-face convection (`wall/floor/roof_heat_gain_w`).
- **Pinning tests:** `exterior_skin_balance.rs`
  (`assert_exterior_diagnostics_split_honestly`: absorbed solar exact, net
  skin LWR at the converged skin temperature, sum identity).

## D-003: Per-step TARP interior convection (retired diagnostic path and production two-sided projection)

- **Quantity:** the interior convection the reported zone loads carry: the
  per-step temperature-dependent TARP film against the frozen A-matrix film.
- **Reference behavior:** OCHRE's interior film conductance is frozen at
  init-time in the A-matrix.
- **HARES behavior:** production uses the unified two-sided StarMesh
  Schur/Norton TARP projection described in D-031 and
  `docs/thermal-envelope-solver.md`: every conditioned interior RC surface
  reconstructs its surface temperature from the floating-surface Schur map
  and applies the EnergyPlus detailed interior TARP coefficient for both
  signs of the surface-air difference as an equal-and-opposite
  surface-to-zone transfer (`delta_h = h_live - h_static`). The A-matrix's
  ASHRAE Simple film remains the frozen linearization baseline; ScriptF,
  unconditioned-zone, and massless non-ground boundaries keep the static
  film. The earlier per-boundary net-convection diagnostic and injection
  path is retired. The default `accurate` profile runs this unified
  projection; the provisional `fast` profile keeps the frozen ASHRAE Simple
  orientation films with no per-step projection (see D-072).
- **Justification:** EnergyPlus ERM 26.1 ("Inside Heat Balance"): Interior
  Convection. The unified projection carries the physical TARP convection on
  the surface-to-zone transfer for both enhanced and reduced branches.
- **Class:** (a). The detailed TARP model is the EnergyPlus default interior
  convection algorithm; the frozen ASHRAE Simple film is the A-matrix
  linearization baseline, and OCHRE's clamped-delta frozen TARP form is
  recorded in D-031.
- **Measured impact:** the unified projection's measured movements are
  recorded with D-031 and in `docs/PHYSICS_DECISIONS.md`; the BESTEST and
  parity bounds hold.
- **Pinning tests:**
  `crates/hares-envelope/src/thermal_solver/interior_convection.rs`
  (enhanced/reduced branches and exact flux closure),
  `tests/envelope_opaque_loads.rs`, and `tests/bestest/mod.rs`.

## D-004: Gross consumption = load behind the meter

- **Quantity:** the gross-consumption metric's definition: the load behind
  the meter against the net column's positive part.
- **Reference behavior:** none (OCHRE reports net-column positive parts);
  this was HARES's own semantic error, recorded here because the fix is a
  deliberate contract.
- **HARES behavior (since the metric correction):** `gross_consumption_kwh`
  = net total plus self-consumed PV generation (the load actually served), so
  `net == gross_consumption − gross_pv` holds exactly for PV-only export;
  `renewable_energy_fraction` = PV / gross load, unclamped (a net-positive
  home honestly reports > 1.0).
- **Justification:** an always-exporting PV home consumed real energy;
  reporting 0.0 consumption (the positive part of the net meter) is false at
  the moment it matters most. Battery-discharge-to-grid breaks the identity
  by design (documented on the field).
- **Class:** (b) in HARES (the positive-part reading was HARES's own
  semantic error), recorded as the contract of record.
- **Measured impact:** the identity holds exactly on the corpus's PV
  exporters (the resstock_smoke invariants, 5/5); the failure the fix removed
  is a home reporting 0.0 consumption while serving real load.
- **Pinning tests:** `crates/hares-output/src/metrics.rs`
  (`finish_separates_net_consumption_and_pv_generation`,
  `renewable_fraction_uses_abs_for_negative_pv`,
  `zero_net_with_high_gross_consumption_and_pv_is_correct`,
  `all_negative_power_gives_negative_net_positive_gross_pv`),
  `tests/resstock_smoke.rs` energy invariants (5/5, includes the PV
  exporters).

## D-005: Appliance and plug-load heat has a radiant part

- **Quantity:** the split of appliance, plug-load and fuel-load heat into a
  convective part on the air and a long-wave radiant part on the surfaces.
- **Reference behavior:** OCHRE adds an equipment's radiative gain fraction
  to its convective fraction and puts the sum on the zone air node
  (`ochre/Equipment/Equipment.py:80-85`, injected at line 197). Its source
  notes the gap: "FUTURE: separate convection and radiation, move radiation
  gains to the surfaces around the zone".
- **HARES behavior:** appliance, plug-load and fuel-load heat is split into
  a convective part on the zone air and a long-wave radiant part of 0.6 of
  the sensible fraction, distributed to the zone's interior surfaces. The
  ceiling fan, all of whose power is sensible heat, is 0.558 radiant.
- **Justification:** OpenStudio-HPXML v1.12.0 gives appliances
  `frac_radiant: 0.6 *` their sensible fraction
  (`HPXMLtoOpenStudio/resources/hotwater_appliances.rb`: washer 80, dryer
  121 and 132, dishwasher 172, refrigerator 220, freezer 268, range 309 and
  320), plug loads and fuel loads the same (`misc_loads.rb:89`,
  `misc_loads.rb:186`) and the ceiling fan `frac_radiant: 0.558`
  (`hvac.rb:1635`). EnergyPlus v24.2.0 carries an equipment's radiant part
  separately from its convected part (`InternalHeatGains.cc:7666-7667`) and
  distributes the radiant part to the zone's surfaces, not the air. Radiant
  heat warms the room's mass first, so air-only injection overstates how
  fast the air temperature responds.
- **Class:** (a). The reference keeps this model simple: the whole
  sensible gain goes to the zone air (its source's FUTURE note names the
  surface split as future work); HARES follows the deeper upstream
  reference (OpenStudio-HPXML's radiant fractions, EnergyPlus's surface
  distribution).
- **Measured impact:** conditioned-zone temperature MAE against the OCHRE
  1-hour fixtures, all-convective then with this split:
  cz2a_gas_furnace_ac_res_wh 0.690 to 0.677 °C, cz2a_pv_ev 0.908 to 0.899,
  cz4a_ashp_hpwh 0.888 to 0.887, cz4a_battery_only 0.883 to 0.867,
  cz4a_pv_battery 0.851 to 0.836, cz4a_pv_only 0.894 to 0.882,
  cz5a_ev_charging 0.884 to 0.867, cz5a_ev_only 0.882 to 0.866,
  cz5a_minisplit_gas_wh 1.711 to 1.622, cz6b_pv_battery_ev 0.875 to 0.860,
  cz6b_resistance_res_wh 0.746 to 0.696. One fixture moves away from OCHRE:
  resstock_bldg0112631_24h zone temperature 0.408 to 0.421 °C, HVAC energy
  20.1 % to 21.8 %, site energy 5.14 % to 5.26 %.
- **Pinning tests:** `crates/hares-core/tests/appliance_zone_gains.rs`
  (`hpxml_appliance_gains_reach_the_conditioned_zone`,
  `resstock_event_load_replay_delivers_its_gains`,
  `overridden_sensible_fraction_keeps_the_radiant_and_visible_shares`,
  `every_gain_override_changes_the_split`),
  `gain_fractions::tests::radiant_part_of_sensible_leaves_the_rest_convective`,
  `resolve_loads::tests::resolver_carries_the_radiant_share`. With
  the heat made all convective, the resolver test fails when the resolver
  gives no radiant share and the others fail when the load drops its radiant
  part.

## D-006: Lighting heat is 0.2 convective, 0.6 radiant and 0.2 visible

- **Quantity:** lighting heat's split: 0.6 long-wave radiant, 0.2 visible
  short-wave, 0.2 convective, against OCHRE's all-convective.
- **Reference behavior:** OCHRE gives every lighting load
  `Convective Gain Fraction (-)` 1 and `Radiative Gain Fraction (-)` 0
  (`ochre/utils/hpxml.py:1522-1527`, under "TODO: get default
  fractions/multipliers for lighting"), so all lighting heat reaches the
  zone air.
- **HARES behavior:** lights in a space give 0.6 of their power as long-wave
  radiant gain to the interior surfaces, 0.2 as visible short-wave (D-007)
  and the remaining 0.2 to the zone air. Exterior lighting has no zone and
  gives no zone heat.
- **Justification:** OpenStudio-HPXML v1.12.0 `Model.add_lights` sets
  `FractionRadiant` 0.6, `FractionVisible` 0.2 and `ReturnAirFraction` 0
  (`HPXMLtoOpenStudio/resources/model.rb:249-251`). EnergyPlus v24.2.0
  takes the convected part as the remainder of those fractions
  (`InternalHeatGains.cc:1393`) and the radiant part as
  `Q * FractionRadiant` (line 7639).
- **Class:** (a). The reference's all-convective fractions are a
  simplifying assumption (its source's TODO note asks for default
  fractions); the split follows OpenStudio-HPXML's and EnergyPlus's.
- **Measured impact:** conditioned-zone temperature MAE, appliance split only
  then with this lighting split: cz5a_minisplit_gas_wh 1.622 to 1.743 °C,
  cz6b_resistance_res_wh 0.696 to 0.708, resstock_bldg0112631_24h 0.421 to
  0.441 (all three away from OCHRE); cz2a_gas_furnace_ac_res_wh 0.677 to
  0.676, cz2a_pv_ev 0.899 to 0.898, cz4a_ashp_hpwh 0.887 to 0.884,
  cz4a_battery_only 0.867 to 0.863, cz4a_pv_battery 0.836 to 0.834,
  cz4a_pv_only 0.882 to 0.880, cz5a_ev_charging 0.867 to 0.865,
  cz5a_ev_only 0.866 to 0.862, cz6b_pv_battery_ev 0.860 to 0.858.
  cz5a_minisplit_gas_wh short-window HVAC energy 64.25 % to 64.15 % and site
  energy 17.15 % to 17.19 %.
- **Pinning tests:** `appliance_zone_gains.rs`
  (`hpxml_lighting_splits_convective_radiant_and_visible`,
  `overridden_sensible_fraction_keeps_the_radiant_and_visible_shares`,
  `every_gain_override_changes_the_split`),
  `gain_fractions::tests::visible_part_takes_the_short_wave_path`,
  `resolve_loads::tests::lighting_carries_a_visible_part`,
  `resolve_loads::tests::resolver_carries_the_radiant_share`. Each
  fails when lighting is made all convective, at the resolver or at the
  equipment.

## D-007: Visible light is absorbed like transmitted diffuse solar

- **Quantity:** where the lights' visible part is deposited: the zone's
  short-wave distribution against the zone air.
- **Reference behavior:** OCHRE has no short-wave internal gain; the visible
  part of lighting is zone-air heat (D-006).
- **HARES behavior:** the visible part travels on its own short-wave port
  value and is spread over the zone's interior surfaces by the
  transmitted-solar distribution, as diffuse: in proportion to area times
  inside solar absorptance, each surface's share split between its node and
  the zone air by its radiation fraction. A zone with no interior surface
  list takes the gain at its air node.
- **Justification:** EnergyPlus v24.2.0 computes the lights' visible gain
  as `Q * FractionShortWave` and adds it to the space's `QLTSW`
  (`InternalHeatGains.cc:7640,7649`), then adds `QLTSW` to the enclosure's
  diffuse short-wave, `EnclSolQSWRad = EnclSolQD + sumSpaceQLTSW`
  (`HeatBalanceSurfaceManager.cc:3687-3693`), which the inside faces absorb
  by their solar absorptance.
- **Beyond EnergyPlus:** EnergyPlus also counts each window's diffuse
  transmittance and inside absorptance in the enclosure's absorption sum
  (`SUM1`, `HeatBalanceSurfaceManager.cc:4272`; `solVMULT = 1 / SUM1` at
  line 4315), so part of the visible light leaves through the glazing.
  HARES gives windows no share of the distribution, so all of the visible
  light stays in the zone, absorbed by the opaque surfaces. The window share
  is an open item for the transmitted-solar distribution as a whole.
- **Measured impact:** against sending the visible part to the zone air,
  the conditioned-zone temperature MAE moves by 0.0003 to 0.011 °C:
  cz5a_minisplit_gas_wh 1.749 to 1.743, cz6b_resistance_res_wh 0.719 to
  0.708, cz4a_battery_only 0.864 to 0.863, cz5a_ev_only 0.863 to 0.862,
  cz4a_ashp_hpwh 0.885 to 0.884, and the other OCHRE-paired fixtures by less
  than 0.001 °C toward OCHRE; resstock_bldg0112631_24h 0.436 to 0.441, away
  from OCHRE.
- **Pinning tests:**
  `thermal_solver::tests::shortwave_gains_are_absorbed_like_transmitted_diffuse_solar`
  (every short-wave watt is deposited, by area times absorptance) and its
  `_in_star_mesh_mode` twin for the default interior mode,
  `crates/hares-envelope/tests/thermal_pathway_physics.rs`
  (`zone_sensible_breakdown_debug_must_include_radiant_air_residual`,
  `star_mesh_breakdown_splits_shortwave_between_surface_and_air`). Each
  fails when the visible part is sent to the zone air in its mode.
  `production_step_injects_shortwave_gain` fails when the production step
  leaves the short-wave gain out.

## D-008: Wind terrain from the site, not an assumed rural one

- **Quantity:** the wind terrain (the Sherman-Grimsrud multiplier and
  exponent) driving the attic and garage leakage.
- **Reference behavior:** OCHRE drives attic and garage leakage with
  rural terrain, multiplier 0.85 and exponent 0.20, whatever the site
  ("assumed rural for now", `ochre/utils/envelope.py:648-649`). OS-HPXML
  v1.12.0 takes the terrain from the HPXML `SiteType`: (0.85, 0.20) rural,
  (0.67, 0.25) suburban, (0.47, 0.35) urban (`airflow.rb:200-221`), in
  its Sherman-Grimsrud factor `f_t_SG` (`airflow.rb:2766`).
- **HARES behavior:** the site's `SiteType` sets the terrain, and attic
  and garage leakage use OS-HPXML's `f_t_SG`
  (`sherman_grimsrud_terrain_factor`, `hares-physics/src/infiltration.rs`).
  A file without a `SiteType` is suburban, OS-HPXML's default
  (`defaults.rb:817-818`), with a warning in the dwelling's log; a value
  outside rural, suburban and urban is a parse error (`parse_site_type`,
  `hares-input/src/hpxml/building.rs`).
  This follows OS-HPXML and departs from OCHRE.
- **Justification:** the input states the terrain. A suburban house does
  not see open-country wind.
- **Class:** (a). The reference holds one terrain class for every site
  (a simplifying assumption its source's "assumed rural for now" note
  states); OS-HPXML reads the site's type, and so does HARES.
- **Measured impact:** `data/examples/BEopt_example.xml` is suburban. At
  its attic (2.36 m of hip above a 2.44 m walls top), f_t falls from 0.610
  (the ASHRAE power law HARES used before) to 0.558, against OCHRE's 0.741,
  and the wind coefficient by 16 %. Summer attic MAE against the OCHRE
  conditioned oracle rose from 2.14 to 2.16 °C. The move is away from
  OCHRE by design.
- **Pinning tests:** `infiltration::tests::ela_wind_terrain_factor_is_os_hpxml_sherman_grimsrud`
  and `conversions::tests::the_site_type_sets_the_terrain`. Both fail when
  suburban terrain takes OCHRE's rural (0.85, 0.20) or the site type is
  ignored for rural. The second also pins the suburban default.

## D-009: A gable attic's volume from its span and pitch

- **Quantity:** a gable attic's zone volume and its leakage height.
- **Reference behavior:** OS-HPXML v1.12.0 has one attic rule, a square
  hip under the roofs whatever their shape: volume one third of the roof
  footprint times a height of 0.5 sin(atan(slope)) sqrt(footprint)
  (`geometry.rb:1315-1330` and `:1373-1393`, "Assume square hip roof").
  OCHRE sizes a gable attic from its gable walls: rise
  sqrt(gable area × tan(pitch)), volume half the floor area times it
  (`ochre/utils/hpxml.py:617`, in `parse_hpxml_zones`).
- **HARES behavior:** a gable attic (walls to the outside under roofs of
  one pitch facing two opposite ways) takes its geometric volume, half the
  roof footprint times the ridge rise (span / 2) tan(pitch). The span is a
  side of the rectangle whose area is the roof footprint and whose
  perimeter is the conditioned wall area over the storey wall height. The
  ends' area comes from the outside gable walls: two or more are the ends
  themselves and must be of equal size, and a single one is read both as
  one end and as both ends together (a detached sample writes the two ends
  as one wall, an attached unit's single outside gable wall is one end
  whose twin is the party-side attic wall), the reading whose ends agree
  with a span's triangle winning. The end area must lie from 0.98 to
  (1 + 2 × 5 ft / span)² times that span's triangle: no smaller than the
  triangle beyond rounding, and no larger than the deepest eaves OS-HPXML's
  home builder offers (5 ft,
  `BuildResidentialHPXML/resources/options/geometry_eaves.tsv`) would make
  it. Across the committed ResStock and OS-HPXML sample homes, every gable
  whose span the walls fix has ends of 0.9993 to 1.0008 times its
  triangle, the attached units' single outside wall included;
  BEopt's, whose ends include 2 ft eaves, are 1.28. The span must
  also be well determined: a 0.25 % error in the walls' area (a heuristic,
  three times that largest disagreement) may move it by at most 10 %, which
  rejects a footprint near a square (`gable_rise_m`,
  `hares-input/src/hpxml/zone_geometry.rs`). Where the input does not
  determine the span (an attic over a garage, floors that do not match the
  footprint, a smaller upper storey, no floor counts, gable ends that
  disagree with the span or are of different sizes, a footprint near a
  square), the attic keeps
  OS-HPXML's hip, with a warning naming why.

  The ridge rise is also the attic's height for its leakage: the stack
  coefficient grows with it and the wind coefficient takes the
  attic's top above grade (`attic_infiltration_method`,
  `hares-core/src/dwelling/solver_builder.rs`). OS-HPXML feeds its
  leakage the hip height (`calc_wind_stack_coeffs`,
  `airflow.rb:2749-2771`, with `calculate_zone_height`,
  `geometry.rb:1362`), so a gable attic's leakage departs from OS-HPXML's
  too: on `base.xml` the rise is 7.5 ft against the hip's 8.216 ft, a 9 %
  lower stack coefficient.
- **Justification:** the hip rule undercounts a gable attic's air:
  OS-HPXML's `base.xml` gable holds 143.4 m³ and the hip gives 104.7 m³
  (−27 %). OCHRE's gable-wall formula inherits whatever the gable walls
  include. BEopt's include the eave overhang: 144.5 ft² per end on a
  30 ft span, whose 6:12 triangle is 112.5 ft². That raises the ridge
  from 7.5 to 8.5 ft and the volume by 13 %. The stack effect is driven by
  the height of the air column the attic actually holds, which is the
  ridge rise of the geometry whose volume it takes.
- **Class:** (a) against both references' rules: the hip undercounts the
  volume and OCHRE's gable-wall rise inherits the eaves; HARES reads the
  input's geometry.
- **Measured impact:** on `data/examples/BEopt_example.xml` the attic is
  127.4 m³ at a 2.29 m rise. OS-HPXML's hip gives 87.7 m³ and OCHRE 144.4
  m³. Attic MAE against the OCHRE conditioned oracle, from the hip to this
  volume (both at the then MediumRough roof roughness): summer 2.16 to
  1.77 °C (dynamic), spring 1.76 to 1.47 °C, winter 1.55 to 1.44 °C.
  OCHRE's eave-inflated volume would give 1.55, 1.30 and 1.39 °C; that
  closer agreement is not taken. Indoor MAE is unchanged within 0.01 °C.
  The leakage height alone moves little: with the hip height (2.36 m)
  in place of the rise (2.29 m) for the leakage only, at the current
  roughness, the attic MAE moves by at most 0.008 °C in any scenario
  (summer 0.894 to 0.886 °C, winter 1.275 to 1.279 °C).
- **Pinning tests:** `hpxml_parsing_tests::a_gable_attic_takes_its_geometric_volume`,
  `hpxml_parsing_tests::eaves_in_the_gable_walls_do_not_raise_the_attic`,
  `hpxml_parsing_tests::an_attached_unit_s_gable_end_is_its_full_outside_wall`,
  `hpxml_parsing_tests::a_gable_attic_of_unknown_span_is_a_square_hip_with_a_warning`,
  and `structural_envelope_oracle` (`beopt_building_structure`,
  `beopt_rc_network_topology`, `beopt_ua_parity`). With OS-HPXML's hip,
  the first two and all three structural tests fail. With OCHRE's
  gable-wall rise, the eaves test and the three structural tests fail;
  `a_gable_attic_takes_its_geometric_volume` does not discriminate it,
  since `base.xml`'s gable walls are exactly their triangles and both
  rules give 7.5 ft there.
  `solver_builder::tests::a_gable_attic_leaks_by_its_geometric_rise`
  pins the leakage coefficients to the rise and fails with the hip
  height.

## D-010: Outside convective roughness from the surface's material

- **Quantity:** the outside convective film's roughness class of each
  surface: the material's EnergyPlus record against one `Rough` for
  everything.
- **Reference behavior:** OS-HPXML v1.12.0 gives every surface the
  roughness `Rough` (multiplier 1.67): `model.rb:49` and `:95` default
  `roughness: 'Rough'` and no caller passes another. OCHRE hardcodes 1.67
  for every outside surface, its material lookup commented out
  (`ochre/utils/envelope.py:393`).
- **HARES behavior:** an outdoor-facing wall or rim joist takes the
  roughness class of its HPXML `Siding`, a roof of its `RoofType`, a
  foundation wall of its `Type` (`MATERIAL_ROUGHNESS` and
  `outside_layer_roughness`, `hares-physics/src/film_coefficients.rs`).
  One rule: a material takes the Roughness field of the record that names
  it in EnergyPlus v24.2.0's `datasets/ASHRAE_2005_HOF_Materials.idf`,
  searched family by family (the `Siding:` records for a siding, the
  `Shingles:` and roofing records for a roof, then the exterior finish
  layers F06-F15, the masonry M01-M09 and the concrete records); a
  material that is a kind of a named one takes that record, and a green
  roof, which has none, takes `Material:RoofVegetation`'s default
  roughness (`idd/Energy+.idd.in:5064-5072`). The table cites each
  record by name and line:

  | HPXML material | Dataset record (line) | Class |
  |---|---|---|
  | wood siding | Siding: Wood - bevel 13 by 200mm - lapped (2047) | Rough |
  | stucco | F07 25mm stucco (124) | Smooth |
  | synthetic stucco | F06 EIFS finish (116) | Smooth |
  | vinyl siding, aluminum siding | Siding: Hollow-backed (2062) | Smooth |
  | brick veneer | M01 100mm brick (332) | Medium Rough |
  | stone veneer | F10 25mm stone (148) | Medium Rough |
  | asbestos siding, fiber cement siding | Siding: Asbestos-cement 6.4mm (2022) | Very Rough |
  | composite shingle siding | Asphalt shingles (1897) | Very Rough |
  | masonite siding | Siding: Hardboard 11mm (2037) | Medium Smooth |
  | asphalt or fiberglass shingles, shingles | Asphalt shingles (1897) | Very Rough |
  | wood shingles or shakes | Shingles: Wood 400mm - 190-mm exposure (2007) | Medium Rough |
  | slate or tile shingles | Slate - 13mm (1907) | Very Rough |
  | concrete tiles | F14 Slate or tile (180) | Very Rough |
  | metal surfacing | F08 Metal surface (132) | Smooth |
  | plastic/rubber/synthetic sheeting | Built-up roofing - 10mm (1902) | Very Rough |
  | expanded polystyrene sheathing | EPS molded beads 16 kg/m3 (810) | Very Rough |
  | concrete (roof), solid concrete (foundation wall) | Concrete: sand and gravel 2400 kg/m3 (1018) | Medium Rough |
  | concrete block (all cores) | M05 200mm concrete block (364) | Medium Rough |
  | double brick | M01 100mm brick (332) | Medium Rough |
  | wood (foundation wall) | Siding: Wood - plywood 9.5mm - lapped (2057) | Rough |
  | green roof | Material:RoofVegetation default | Medium Rough |

  The Engineering Reference's Walton table gives stucco and brick as its
  Very Rough and Rough examples; the dataset's stucco and brick records
  are Smooth and Medium Rough, and the dataset is followed. Where two
  records in the searched families name the same material, the family
  order decides: wood shingles take `Shingles: Wood 400mm` (2007, Medium
  Rough) over the roofing family's `Wood shingles - plain and plastic
  film faced` (1912, Very Rough), and composite shingle siding takes
  `Asphalt shingles` (1897) over the asphalt siding records `Siding:
  Asphalt roll` and `Siding: Asphalt insulating` (2027, 2032), which name
  roll and board sidings, not shingles; all three are Very Rough. An
  absent element takes the material OS-HPXML defaults it to, with a
  warning in the dwelling's log: wood siding for a wall or rim joist
  (`defaults.rb:1338`, `:1379`), asphalt shingles for a roof (`:1268`),
  solid concrete for a foundation wall (`:1431-1433`). An explicit value
  that names no material ("other", "unknown", "not present", the pre-v4
  "none", "no one major type", "cool roof") is treated as absent, a HARES
  policy (OS-HPXML defaults only an absent element), with a warning that
  says so. A value outside the element's HPXML enumeration is an error
  naming the boundary. Doors, floors and slabs, which have no material
  element in HPXML, take `Rough` without a warning, as OS-HPXML gives
  them; glazing takes glass's Very Smooth. A synthetic (TOML) building
  names a boundary's material with `outside_material`. ASHRAE 140 states
  no outside roughness; its fixtures' walls and roof deck are the same
  wood (k 0.14 W/m·K, 530 kg/m³), named wood siding (Rough) on the walls
  and, on the roof, wood shingles (Medium Rough), the only wood material
  HPXML's `RoofType` has. The plywood record a wood deck would take
  (`Siding: Wood - plywood`, 2057, Rough) is not a roof material in
  HPXML, so Medium Rough is a modelling choice. It matters little: with
  the roof at Rough instead, case 600's annual cooling load is 6086.1
  against 6110.3 kWh (−0.4 %) and its heating load 3223.2 against 3227.5
  kWh, and case 900's heating load 952.9 against 952.0 kWh; every BESTEST
  pinned bound holds either way.
- **Justification:** EnergyPlus's DOE-2 and TARP outside convection scale
  forced convection by the roughness of the outside material layer.
  OS-HPXML builds that layer without passing the roughness its material
  has, so a shingle roof and a vinyl wall convect alike. The dataset
  record for the same material is the evidence for each class; every row
  departs from OS-HPXML's one `Rough`.
- **Class:** (a). EnergyPlus's roughness-by-material is the physics;
  OS-HPXML gives every surface the one `Rough` class.
- **Measured impact:** on `data/examples/BEopt_example.xml` (asphalt
  shingle roof, vinyl siding), attic MAE against the OCHRE conditioned
  oracle in the dynamic runs:

  | Run | Summer (°C) | Spring (°C) | Winter (°C) |
  |---|---|---|---|
  | HARES's old MediumRough default | 1.77 | 1.47 | 1.44 |
  | OS-HPXML's and OCHRE's 1.67 | 1.48 | 1.24 | 1.37 |
  | Material roughness | 0.89 | 0.78 | 1.28 |

  Indoor MAE moves by at most 0.03 °C. The oracle is not evidence for any
  class: the closer summer and spring agreement comes from departing from
  OCHRE's own 1.67. The winter attic cold bias, about −1.2 °C, is not a
  roughness effect (roughness moves the winter attic by 0.05 °C); its
  cause is not yet established.
- **Pinning tests:** `film_coefficients::tests::every_hpxml_material_takes_its_energyplus_roughness`
  (each row against its record),
  `film_coefficients::tests::a_layer_without_a_material_takes_os_hpxml_default_material`,
  `film_coefficients::tests::a_material_outside_the_layer_enumeration_is_an_error`,
  `conversions::tests::only_material_bearing_boundaries_read_their_material`
  and `conversions::tests::finish_type_roughness_changes_exterior_film_resistance`.
  All but the third fail when every surface takes OS-HPXML's `Rough`.

## D-011: The equivalent battery holds the multiplied zone capacitance

- **Quantity:** the equivalent battery's capacitance basis: the multiplied
  zone capacitance against the air alone.
- **Reference behavior:** OS-HPXML v1.12.0 multiplies every zone's air
  capacitance by one temperature capacitance multiplier, 7 by default
  (`simcontrols.rb:27-28`, `defaults.rb:219-221`); it has no equivalent
  battery. OCHRE's equivalent battery reads its zone's capacitance, which
  carries the same 7 (`ochre/Equipment/HVAC.py:625-640`,
  `Models/Envelope.py:443-446`).
- **HARES behavior:** every zone's air node takes the building's
  multiplier, and the dwelling hands the conditioned zone's capacitance,
  multiplier included, to each HVAC unit's equivalent battery, whose
  energy and its minimum and maximum scale with it
  (`hares-equipment/src/hvac/equivalent_battery.rs`). This is a
  consequence of the multiplier, not a departure from either reference:
  HPXML homes with furniture boundaries previously took 1 on the
  conditioned zone.
- **Justification:** a design decision, not a reference's: neither
  OS-HPXML nor EnergyPlus defines an equivalent battery. HARES makes the
  battery describe the storage its thermal solver integrates, so with the
  multiplier on the zone, the same capacitance is in the battery, as in
  OCHRE's. A battery defined on the air alone would report a seventh of
  the storage the simulated zone shows.
- **Class:** none (a consequence of the capacitance multiplier, not a
  departure from either reference).
- **Measured impact:** the conditioned zone's capacitance on the golden
  `consumer_shape_900s` home (`bldg0176227`, 749.8 m³) is 1.7644 kWh/K
  against 0.2521 kWh/K before, and on `BEopt_example.xml` (271.8 m³)
  0.6403 against 0.0915 kWh/K. A calibration reading the equivalent
  battery's energy, minimum and maximum sees seven times the storage on
  such homes, and the zone recovers its thermostat band seven times more
  slowly.
- **Pinning tests:** `equipment_zone_resolution::the_equivalent_battery_holds_the_multiplied_zone_capacitance`
  (a unit's largest maximum energy at the default 7 is seven times its
  value at 1) and `boundary_rc::tests::zone_capacitance_requires_a_positive_multiplier`.

## D-012: The one-hour parity windows' delivered energy against OCHRE's envelope model

- **Reference behavior:** OS-HPXML v1.12.0 builds each surface from its
  HPXML construction and drives its zones with the weather; its zone air
  carries one temperature capacitance multiplier, 7 by default
  (`defaults.rb:219-221`, applied to EnergyPlus's
  `OS:ZoneCapacitanceMultiplier:ResearchSpecial`,
  `simcontrols.rb:27-28`). EnergyPlus v24.2.0's zone heat balance
  integrates that network, and its residential heating equipment cycles
  on and off at rated capacity under its thermostat
  (`EnergyPlus/HVACManager.cc`, the on/off system cycling).
- **OCHRE's model:** its envelope is a fitted RC network over the same
  multiplied capacitance (`ochre/Models/Envelope.py:442-446`), its HVAC
  heating column carries the blower power inside the end use
  (`Equipment/HVAC.py:514-519` and `:547-554`), and its water heater and
  other equipment differ in detail from the constructions above.
- **HARES behavior:** the constructions, film coefficients and
  infiltration rules of OS-HPXML v1.12.0 (the departures of record are
  D-008 to D-010). An HPXML `ElectricResistance` heating system that
  references a forced-air distribution system resolves as an
  `Electric Furnace`, so its declared ducts and supply fan enter the
  heating balance instead of being discarded as a ductless baseboard.
- **Measured impact:** on `cz6b_resistance_res_wh` (a resistance furnace
  at the -26 °C design temperature, one hour from the pinned start both
  sides hold): both models cycle the element at its rating (HARES
  10.551 kW, the HPXML's 36000 W; OCHRE 10.944 kW, the element plus its
  0.39 kW blower), and the ducted ElectricResistance resolves through the
  Electric Furnace path with its supply fan and duct distribution. Under
  the unified two-sided StarMesh TARP interior convection, the exact-T^4
  interior longwave, and dynamic ISO 15099 window interior convection
  (D-070), HARES delivers 5.289248 kWh of HVAC energy against OCHRE's
  6.383620 kWh and 5.609608 kWh of total site energy against 6.703980 kWh:
  17.14 % less HVAC energy and 16.32 % less total site over the window,
  locked two-sided within 2 % of each side's measured anchor, and the indoor
  temperatures agree within the corpus's 0.6 C band.
  The corpus's other heated fixture, `cz2a_gas_furnace_ac_res_wh`, sits
  at 17.0 % on the same window shape; its unheated variants at 0.5 %.
- **Class:** (a). The reference models the envelope as a fitted RC network
  over the same multiplied capacitance, consistent with its controls-first
  scope; HARES keeps the deeper upstream physics (the constructions and
  film coefficients OS-HPXML builds). No HARES change
  is made toward OCHRE's numbers.
- **Documented bound:** the fixture's bands in `tests/parity/metrics.rs`
  (`fixture_rule`) lock each side within 2 % of its measured anchor through a
  two-sided `RecordedDivergence`: 5.289248369527674 kWh actual against
  6.383620372011027 kWh reference for HVAC energy, and 5.609608161055773 kWh
  against 6.703980163539126 kWh for total site (measured divergences of about
  17.14 % and 16.32 %).
- **Pinning tests:** the corpus's drift lock
  (`parity::parity_outputs_against_reference_corpus`, which fails when
  the residual leaves the documented bound),
  `equipment_zone_resolution::the_equivalent_battery_holds_the_multiplied_zone_capacitance`
  and the structural envelope oracles pin the capacitance and the
  constructions the bound stands on, and
  `hpxml::resolve_hvac::tests::ducted_electric_resistance_resolves_as_electric_furnace`
  pins the ducted electric resistance mapping.

## D-013: A load's month multipliers scale its schedule

- **Quantity:** a scheduled load's month multipliers: a scale on the
  month's draw against OCHRE's zero-only reading.
- **Reference behavior:** OCHRE reads a scheduled load's
  `month_multipliers` only to zero the schedule in the months whose
  multiplier is exactly 0 (`ochre/Equipment/ScheduledLoad.py:36-40`, "for
  ceiling fans"); any other value is ignored. An HPXML load's monthly shape
  is already in the schedule OCHRE builds for it.
- **HARES behavior:** `month_multiplier_0` to `month_multiplier_11` scale
  the electric and gas draw of a scheduled load, and the event power of an
  event load or wet appliance, in their month, whatever the schedule's
  source; a daily profile's own month factors stay its shape and the
  multipliers apply on top. A multiplier of 0 turns the month off, as in
  OCHRE. A negative or non-finite multiplier is a parameter error.
- **Justification:** the parameter names a scale factor, and an input of
  0.5 that changes nothing is a silent substitution. Zeroing is the special
  case of scaling, so every input OCHRE gives meaning to means the same in
  HARES.
- **Class:** (a) on the parameter's meaning: the reference implements the
  zero-only case, scoped to ceiling fans in its source; zeroing is
  the special case of scaling.
- **Measured impact:** none on the committed inputs: no resolver writes
  the per-month keys (an HPXML extension's `MonthlyScheduleMultipliers`
  feeds the schedule profile's own monthly shape, which OCHRE bakes into
  its generated schedule the same way), so they come only from an
  equipment's own parameters or an override, and no fixture or golden
  sets them.
- **Pinning tests:** `scheduled_load::tests::month_multipliers_scale_a_daily_profile`,
  `scheduled_load::tests::month_multiplier_zeroes_schedule_in_target_month`,
  `event_load::tests::month_multiplier_scales_event_output`,
  `event_load::tests::month_multiplier_zero_suppresses_event_output`,
  `schedule_helpers::tests::negative_and_non_finite_month_multipliers_are_parameter_errors`.

## D-014: ASHP single-speed heating defaults from the RESNET anchor model, not the OCHRE CSV

- **Quantity:** the default heating capacity and EIR temperature curves of
  a single-speed air-source heat pump (the curves HARES substitutes when
  the HPXML document supplies no biquadratic coefficients).
- **Reference behavior:** OpenStudio-HPXML v1.12.0 anchors the default
  heating model on RESNET HERS Addendum 82: capacity 1.0 at the 47 °F
  rating point and `qm17full = 0.626` at 17 °F
  (`HPXMLtoOpenStudio/resources/defaults.rb:8254`), EIR
  `eirm17full = 1.356` at 17 °F (`defaults.rb:8287`), both linear in
  outdoor temperature between and below the anchors (the defaulted
  datapoints all sit at the rated indoor temperature: `correct_ft_cap_eir`
  sets each heating datapoint's indoor temperature to the 70 °F
  `AirSourceHeatRatedIDB`, `hvac.rb:2956-2968`; the E+ coil reads them
  through a
  `Table:Lookup` with linear extrapolation and `output_min: 0.0`,
  `hvac.rb:3240-3252`; the no-detailed-data biquadratic fallback carries
  ±100 °C curve limits, `hvac.rb:3254-3266`). EnergyPlus evaluates the
  curve inputs clamped to the curve's limits (the CurveManager),
  resets a negative capacity modifier to 0 with a warning
  (`DXCoils.cc:10950-10965`), runs the compressor only above
  `MinOATCompressor` (`DXCoils.cc:10874-10876`), and applies the on-demand
  reverse-cycle defrost model
  (`DXCoils.cc:10995-10999`: `1/(1 + 0.01446/dw)`, capacity
  `0.875·(1-FDT)`, power `0.954·(1-FDT)`).
- **HARES behavior (since this fix):** the single-speed ASHP default
  capacity curve is the reference's capacity line in °C
  (`0.813 + 0.02244·To`, exact at the anchors and by extrapolation), and
  the default EIR curve is the quadratic through the reference's three
  points (1.0 at 8.333 °C, 1.356 at -8.333 °C, 1.785449 at -17 °C).
  Typed `DefrostConfig::default()` keeps the E+ on-demand model (constants
  shared: `heat_pump/constants.rs:7-12`), HPXML air-source heat pumps resolve
  the timed reverse-cycle policy (D-053), and the curve machinery already
  mirrors the E+ CurveManager clamping (`hares-physics`
  `biquadratic.rs:23-30`).
- **Justification:** OCHRE 0.9.2's default curves
  (`ochre/defaults/HVAC Heating/Biquadratic ASHP Heater.csv`,
  `Single_1`) are the old DOE-2 fits OS-HPXML itself shipped before
  v1.12.0, with ±100 °C bounds that clamp nothing
  (`min_Tdb`/`max_Tdb` rows); extrapolated to -17 °C they read capacity
  0.485 and EIR 1.545 where the reference's anchor model reads 0.432 and
  1.785: the COP came out 16% optimistic at the temperature where this
  class of unit runs just above its -17.8 °C lockout. Class
  (a): the reference's default curve set keeps the pre-v1.12.0 DOE-2
  vintage the sentence above names; HARES keeps the current
  reference physics. OCHRE 0.9.2 keeps the seasonal
  `HSPF / 3.412141633` rated-COP conversion
  (`ochre/utils/hpxml.py:855-856`); HARES instead converts a single-speed
  air-source `HSPF` to its 47 F gross rated `COP` through the
  OpenStudio-HPXML / ResStock 2025.1 quadratic regression
  (`COP_47 = 0.0353*HSPF^2 + 0.0331*HSPF + 0.9447`,
  `crates/hares-physics/src/hvac_ratings.rs`), which OpenStudio-HPXML
  applies directly to a stated `HSPF` and the later v1.12.0 reference
  resolves through its Addendum 82 `cop47full` interpolation table
  (`defaults.rb:8288-8298`). Seasonal HSPF already
  folds in cold-weather degradation, defrost, fan power, and cycling
  losses, so using it directly as the 47 F gross point double-counted
  those losses and biased OCHRE's rated compressor EIR high; the two
  rated points now diverge, for `HSPF = 9.5` OCHRE reads
  `9.5 / 3.412141633 = 2.784` against HARES's regression `4.445`, while
  the curve shapes still agree and the D-014 curves are unchanged. The
  single-speed analytical policy is explicit: a one-speed unit never
  queries the multispeed CSV on either axis, so the anchor-model default
  curves above remain the single-speed ASHP's whole heating model. A
  stated `HSPF2` folds onto `HSPF` by the ducting-aware MINHERS Addendum
  71f ratio (0.85 ducted, 0.90 ductless) before the same 47 F gross COP
  regression, so the *2 transition metric reaches the identical rated
  point a legacy `HSPF` statement would.
- **Measured impact:** for the 12 kW, HSPF 9.5 ASHP of the pinning tests
  at -17 °C outdoor (dry January air, RH ≈ 80%), the curve's normalized
  COP against the seasonal `HSPF / 3.412141633` reference point moves
  1.80 → 1.56, capacity at -17 °C 5.82 kW → 5.18 kW (the absolute rated
  point now comes from the 47 F gross COP regression above, so the
  production compressor COP at every temperature is higher than these
  reference-normalized figures). Between the anchors
  the quadratic EIR sits within ~3% of the reference's rational form
  (at 0 °C: 1.101 vs 1.137); above the rating point the quadratic turns
  EIR back up where the reference's linear power model keeps improving
  COP (at 20 °C: 1.118 vs 0.709): heating there is rare and modulated
  down, and the old curve understated the gain too (1.083 measured
  ratio). The two-speed and variable-speed ASHP defaults and the MSHP
  defaults keep the OCHRE CSV columns (no measured case; their
  extrapolation below the 17 °F anchor is a candidate for its own row).
- **Pinning tests:**
  `crates/hares-equipment/src/hvac/default_curves.rs`
  (`ashp_single_capacity_matches_resnet_anchor_model`,
  `ashp_single_eir_matches_resnet_anchor_model`,
  `ashp_single_compressor_cop_at_minus_17c_stays_above_one`),
  `crates/hares-equipment/src/hvac/heat_pump/heater.rs`
  (`ashp_default_curves_match_reference_at_minus_17c`),
  `crates/hares-equipment/src/hvac/hvac_core.rs`
  (`ashp_default_multi_speed_curves_match_ochre_csv_columns`). Each
  fails when the defaults revert to the OCHRE CSV's `Single_1` column.

---

## D-015: A conditioned basement merges into the conditioned space

- **Quantity:** the thermal zone a conditioned foundation (a finished
  basement, an explicitly conditioned crawlspace) occupies, and the HVAC
  capacity its air receives.
- **Reference behavior:** OS-HPXML v1.12.0 maps every conditioned
  location into the one conditioned space: `geometry.rb`
  `get_space_from_location` (1704-1716) rewrites
  `HPXML::conditioned_locations` (hpxml.rb:12311-12316: conditioned
  space, basement - conditioned, crawlspace - conditioned, other housing
  unit) to `LocationConditionedSpace`, and the HVAC serves that zone
  (`hvac.rb:97` and every `apply_*` entry point). Surfaces adjacent to a
  conditioned below-grade location get their adjacent surface created
  inside `LocationConditionedSpace` (geometry.rb:1495-1502), and the
  conditioned floor area and building volume count the basement
  (`geometry.rb` `apply_conditioned_floor_area`, 750-771).
- **OCHRE behavior:** the fork keeps a finished basement a separate
  `Foundation` zone with no setpoint and no HVAC serving it
  (`ochre/utils/hpxml.py:673-684` builds it for
  `total_floors > indoor_floors`; hpxml.py:688-689 leaves it unvented
  with no infiltration method), and routes 20% of a heater's DSE-adjusted
  capacity into it as a duct-style split (`ochre/Equipment/HVAC.py:181-184`).
  The zone floats between ground and indoor temperature instead of being
  conditioned space.
- **HARES behavior (since this fix):** a conditioned foundation parses as
  the conditioned zone (`parse_zone_label`), builds no Foundation zone
  (`build_zone_map`), and its surfaces, loads and ducts account to the
  conditioned zone; the conditioned zone's floor area is the full
  `ConditionedFloorArea`, the basement's included. The OCHRE 20%
  basement heat fraction is not reproduced: OS-HPXML has no such split
  because the space is one zone.
- **Justification:** class (a) against OCHRE, class (b) fix in HARES:
  HARES's `parse_zone_label` read any label containing "basement" as a
  Foundation zone before the conditioned check, so `base.xml`'s
  conditioned basement sat unheated at 7.6 °C on 15 January. The
  reference merges the space; OCHRE keeps a separate floating Foundation
  zone served by the 20% heater split, a model with no conditioned
  basement setpoint.
- **Measured impact:** base.xml, 15 January, ideal HVAC at the 68 °F
  heating setpoint: the basement's zone went from 7.3 °C (a separate
  floating Foundation zone, the ledger's 7.6 °C) to tracking the
  setpoint within the deadband; the HVAC's delivered heating for the day
  changed by the basement's ground-coupled load (pre-fix the
  `<Conditioned>` flag moved nothing: the two models were bitwise
  identical). On the Denver July day the merged ground-coupled basement
  holds the zone under the defaulted 78 °F cooling setpoint where the
  separate-zone model called for cooling. The committed goldens and the
  thirteen parity fixtures carry no conditioned basement and are unchanged.
- **Pinning tests:** `tests/conditioned_basement.rs`
  (`conditioned_basement_is_held_at_the_setpoint`,
  `conditioned_basement_loads_reach_the_hvac`),
  `crates/hares-input/tests/hpxml_parsing_tests.rs`
  (`conditioned_basement_merges_into_the_conditioned_zone`). Each fails
  when the label parse reverts to a separate unheated foundation zone.

---

## D-016: Diffuse short-wave leaves back out through the windows

- **Quantity:** the share of a zone's diffuse short-wave pool
  (transmitted diffuse solar plus the lights' visible part) that passes
  back out through the glazing instead of being absorbed indoors.
- **Reference behavior:** EnergyPlus v24.2.0 pools an enclosure's diffuse
  short-wave and distributes it over the opaque surfaces AND the windows:
  each opaque surface joins the denominator with `Area × AbsIntSurf`
  (`HeatBalanceSurfaceManager.cc:4206`), each window with
  `Area × (TransDiff + AbsDiffBack)` (`:4272`), `solVMULT = 1/SUM1`
  (`:4315`); the opaque surfaces absorb their share (`:3773-3774`), the
  windows' glass layers absorb their `AbsDiffBack` share (`:3837-3892`)
  and the transmittance-weighted share is deposited nowhere: it leaves
  back out through the glazing. The lights' visible gain joins the same
  pool (`EnclSolQSWRadLights`, `:3693`) and scales by the same
  `solVMULT` (`:3749-3753`).
- **OCHRE behavior:** the fork spreads ALL transmitted solar over the
  zone's surfaces by `Area × absorptivity` including the windows' own
  absorptivity (`ochre/Models/Envelope.py:548-558`); its comment says
  "some heat is reflected back out of the windows and lost" while the
  window's own share is deposited (its `absorptivity` excludes the
  transmittance, and the whole pool is delivered: the view factors sum
  to 1 and `zone.radiation_heat` reaches the zone air, Envelope.py:1198).
  Nothing leaves.
- **HARES behavior (since this fix):** the diffuse distribution's
  denominator gains each zone's windows at
  `Area × (τ_diffuse + (SHGC − τ) / N_i)` (`solar.rs`
  `window_diffuse_share` feeding `distribute_solar_weights`, the same
  structure as the EnergyPlus `SUM1`). `SHGC − τ` is already the
  inward-flowing absorbed fraction `N_i · α_sol`, so dividing by `N_i`
  recovers the true glass absorptance `α_sol = (SHGC − τ) / N_i`; the
  distribution applies `N_i` once more, so the window's inward
  back-absorption weight is `Area × (SHGC − τ)` and its outward conducted
  weight is `Area × (SHGC − τ) · (1 − N_i) / N_i`. The transmittance-weighted
  share of the pool leaves (lost). One path for transmitted solar and
  lighting: both flow through `distribute_transmitted_solar`.
- **Justification:** class (a) against OCHRE, class (b) fix in HARES:
  HARES distributed the diffuse pool over the opaque surfaces only (the
  windows carried `solar_absorptance = 0.0`), so every transmitted
  diffuse watt was absorbed indoors; the reference loses the window's
  transmittance share through the glazing. The N_i split follows
  HARES's own SHGC decomposition for consistency between the beam and
  diffuse paths; EnergyPlus resolves the glass-layer heat balance
  explicitly (a later refinement if the layer model arrives).
- **Measured impact:** the window's transmittance share of the diffuse
  and lighting pool leaves the zone instead of being absorbed. The
  committed goldens were re-captured with the corrected absorbed-inward
  split (see "Window absorbed-inward solar is `SHGC - τ`, not
  `(SHGC - τ) · N_i`" in `docs/PHYSICS_DECISIONS.md`), whose larger
  movement dominates the re-capture: `full_year_hourly` moves its
  `envelope_loads_kwh.hvac_cooling_kwh` 498.83 to 625.15 kWh and its
  `hvac_heating_kwh` 11185.64 to 10868.75 kWh, and the free-float
  BESTEST 900FF peak sits at 46.998743 °C with its minimum at
  2.764613 °C. The committed goldens are the re-captured values; the
  pinning test closes the balance exactly (pool == opaque + out +
  inward).
- **Pinning tests:** `crates/hares-envelope/src/thermal_solver/solar.rs`
   (`diffuse_pool_leaves_back_out_through_the_windows`: the closed-form
   EnergyPlus shares and the energy closure;
   `solar_distribution_conserves_energy_randomized`: the conservation
   identity with windows in the denominator). Each fails when the
   distribution reverts to the opaque-only denominator.

---

## D-017: The fixtures' hot-water draw reaches the tank

- **Quantity:** the fixtures' share of a dwelling's domestic hot-water
  draw (sinks, showers, baths: the `hot_water_fixtures` schedule column),
  as a load on the storage tank.
- **Reference behavior:** the fixtures' draw is the dwelling's main
  hot-water load. OS-HPXML v1.12.0 sizes the water heater's load from the
  fixture demand (`WaterHeatingSystem`'s `FractionDHWLoadServed` applies
  to the fixture plus appliance draw, the ANSI/RESNET 301 reference of
  14.6 + 10 gal/day per adjusted bedroom plus the distribution waste);
  EnergyPlus `WaterHeater:Mixed` receives it as the plant hot-water
  demand. The draw schedule integrates to the normalized daily volume
  (here 256.1 L/day, the RESNET reference for 3.6 adjusted bedrooms and
  this fixture's standard distribution).
- **OCHRE behavior:** the fixture draw never reaches the tank. The
  schedule builder names the fixtures column "Water Fixtures (L/min)"
  (`ochre/utils/schedule.py:47` mapping, `convert_water_column` at
  `:350-368`) but the tank model reads "Water Heating (L/min)"
  (`ochre/Models/Water.py:179`, `:287`); no rename bridges the two, so
  `update_water_draw` sees the `.get` default 0 every step and only the
  clothes-washer and dishwasher columns flow (`Water.py:288-290`). The
  release tag v0.9.2 carries the mismatch (upstream commit b781132
  renamed the schedule side to "Water Fixtures" and the tank side with
  it, but the vendored tree's `Water.py:287` still reads the old name,
  as does the upstream v0.9.2 tag's own `Water.py`); the tank silently
  heats the appliances' draw and standby only. Measured on the parity
  window: the tank receives 15.6 L over 24 h (the dishwasher alone; the
  washer's draw is 0 that day) and the water heater draws 1.01 kWh.
- **HARES behavior:** the fixtures' normalized draw reaches the tank:
  `normalize_draw_profile` scales the schedule fractions to the RESNET
  daily volume (`crates/hares-input/src/draw_profile.rs`), and every
  storage water heater, the heat pump unit included, pulls it through the
  tempered-draw path (`crates/hares-equipment/src/water_heater/tank.rs`
  `step_tempered`, the TMV volume ratio of OCHRE Water.py:303-325). The
  heat pump water heater receives the fixture draw and the dynamic mains
  temperature from the same schedule sources as the resistance, gas and
  indirect tanks, so its tank load and energy follow the same normalized
  volume. The tank draws
  259 L over the measured day and the element delivers the closed form:
  draw enthalpy 9.14 kWh + standby 1.16 kWh + storage 0.00 kWh =
  10.27 kWh, measured to 0.3 %.
- **Justification:** class (a): the fixtures' schedule column is absent
  from the reference's tank implementation (the schedule builder names
  the column, the tank model never reads it), a dropped input rather
  than a physics choice. EnergyPlus-grade physics is the target; the
  dwelling's water-heating energy follows the HPXML's declared fixture
  demand.
- **Measured impact:** the parity week's water heating is 78.56 kWh
  (HARES) against OCHRE's 11.37 kWh (6.9x), and the 24 h window's
  12.28 kWh against 1.01 kWh (12.2x). The reference scale: the
  fixtures' 256 L/day at the 40.6 C delivery temperature is
  8.1 kWh/day of delivered enthalpy, plus the tank's standby (0.9 to
  1.2 kWh/day at this UA) and the appliances' own hot draws (up to
  0.8 kWh/day): the flat-draw closed form measures 10.27 kWh/day at
  the equipment level (the balance identity to 0.3 %), the parity
  week's peaky draw 11.2 kWh/day averaged. OCHRE's 1.6 kWh/day average
  is the appliance draws and standby only; its fixtures draw nothing.
  The 24 h total-electric parity gap is this difference plus the D-012
  envelope class.
- **Pinning tests:** `crates/hares-equipment/src/water_heater/
  resistance.rs`
  (`element_energy_matches_the_draw_enthalpy_closed_form`: the 24 h
  element energy equals draw enthalpy + standby + storage and dominates
  the standby-only floor a lost draw would leave, so re-aligning with
  OCHRE's dropped column fails the test);
  `crates/hares-core/tests/wet_appliance_hot_water.rs`
  (`hpwh_draw_is_fixture_plus_wet_appliances_independent_of_step`: the
  heat pump water heater's scheduled draw equals the fixture plus clothes
  washer plus dishwasher mass at 60, 900 and 3600 s, so dropping the
  fixture column fails the test); `tests/python/
  test_ochre_parity.py` (the 24 h Water Heating case: a strict xfail
  whose reason quotes the measured pair and this register entry).

---

## D-018: Slab ground temperature from the EPW's shallow ground table

- **Quantity:** the undisturbed ground temperature driving a
  slab-on-grade floor's conduction.
- **Reference behavior:** OS-HPXML v1.12.0 sets EnergyPlus's
  `Site:GroundTemperature:Shallow` from the weather file's GROUND
  TEMPERATURES table (`HPXMLtoOpenStudio/resources/location.rb`
  `apply_ground_temps`: `weather.data.ShallowGroundMonthlyTemps`);
  the EPW carries the measured monthly shallow ground temperatures for
  the station (Denver Intl AP, 0.5 m: 0.36 C January to 16.66 C May).
- **OCHRE behavior:** the ground temperature is a DOE-2 correlation of
  the air temperature (`ochre/utils/schedule.py` `import_weather`, the
  `t_ground` block citing DOE-2 `src\WTH.f`): an annual sinusoid around
  the annual mean air temperature with a phase lag, never reading the
  EPW's ground table. Measured over the winter conditioned oracle:
  OCHRE's ground drives at 6.53 C mean where the EPW table's shallow
  temperature sits at 2.78 C.
- **HARES behavior:** the ground boundary reads the EPW's ground
  temperature table (the weather file's monthly shallow temperatures,
  carried through the weather state; the deep ground term uses the
  Kusuda-Achenbach correlation whose parameters derive from the same
  table). Since `D-043`, a slab floor's ground coupling is the ISO 13370
  reduced annual-harmonic model, whose equivalent depth `z_eq` is
  evaluated on the same zero-allocation ground-temperature cache: the
  slab's ground temperature is the Kusuda term at `z_eq` (about 1.6 m for
  a slab-on-grade), still seeded by the EPW table, rather than the 0.5 m
  shallow node the legacy F-factor path read. **Superseded in the live
  production path by D-069** for HPXML slabs and below-grade foundation
  walls, whose Kiva domains initialize from the daily weather history; the
  EPW ground-table seeding remains for the legacy Kusuda cache and this
  entry remains the historical record.
- **Justification:** class (a): the reference derives its ground
  temperature from an air-based DOE-2 correlation and does not read the
  EPW's ground table. The EPW table is the OS-HPXML v1.12.0 source;
  HARES follows the measured station data.
- **Measured impact:** before D-043's slab model, the slab's floor heat
  gain over the winter conditioned oracle was HARES -216.6 W mean against
  OCHRE -724.8 W (OCHRE's warmer correlated ground heated the slab;
  HARES's measured 2.78 C January ground did not). On the free-float
  winter oracle this was the largest single component gap (Floor -26.7 W
  HARES against +183.3 W OCHRE) and pushed the free-float indoor mean
  apart (HARES 11.43 C, OCHRE 13.38 C, MAE 1.94 C).
- **Pinning tests:** the free-float and conditioned oracles' floor
  heat-gain diagnostics (`tests/freefloat_oracle.rs`,
  `tests/conditioned_oracle.rs`, observe builds) carry the per-scenario
  means; the weather state's ground temperature binding is pinned by
  the EPW weather parity tests (`crates/hares-input/tests/
  weather_parity.rs`).

---

## D-019: A BEopt/OCHRE-format input's declared microwave is modelled once

- **Quantity:** the microwave oven's energy and gains on an input whose
  schedule is a BEopt/OCHRE event file (the `Occupancy (Persons)` family).
- **Placement note:** this row is placed and numbered by the register
  audit. The count-once fix and the pinning tests below land with their
  own in-flight block; at the audit's base a `microwave` schedule column
  still auto-creates the 100 kWh/yr Microwave load on an OS-HPXML-derived
  building. The in-flight block's own copy of this entry sits under
  D-015, a number the folded conditioned-basement merge already holds:
  that copy is dropped at the fold and this D-019 is the entry of
  record.
- **Reference behavior:** OS-HPXML v1.12.0 models no microwave appliance:
  its bundled HPXML v3 schema has no `Microwave` element, its appliance
  set (`hotwater_appliances.rb`) has no microwave, its schedule files
  carry no microwave column (`schedules.rb`), and the microwave's energy
  sits inside the residual "other" plug loads that `defaults.rb`
  `get_residual_mels_values` sizes from RECS 2020 (the residual is
  applied to `PlugLoadTypeOther`, `defaults.rb:4766`, values from
  `defaults.rb:7505-7530`). The vendored OCHRE agrees on the accounting
  and goes further: it has no Microwave equipment at all (the appliance
  set `ochre/utils/hpxml.py:1663-1683` reads ClothesWasher, ClothesDryer,
  Dishwasher, Refrigerator, Freezer and CookingRange only; `MEL_NAMES`
  maps only `TV other` and `other`, `ochre/utils/hpxml.py:38-40`), and a
  schedule CSV column it does not know raises
  (`ochre/utils/schedule.py:448` indexes `ALL_SCHEDULE_NAMES`, which has
  no microwave row, `ochre/utils/schedule.py:15-105`).
- **HARES behavior (since the count-once fix):** the microwave is modelled
  exactly once, and only when the input's own accounting separates it. On
  an OS-HPXML-derived building (the `occupants` schedule family) the
  microwave energy stays in the residual plug loads and a `microwave`
  schedule column shapes nothing additional: it is reported unread, like
  any other column no mapping applies to. On a BEopt/OCHRE-format input
  (the `Occupancy (Persons)` event family) a `microwave` column or an
  explicit `<Microwave>` element models the microwave once, with
  OS-HPXML's plug-load radiant split (`rad_frac = 0.6 * sens_frac`,
  `misc_loads.rb:89`) over the electric range's sensible split HARES
  already carries (0.72 sensible, 0.08 latent).
- **Justification:** class (b) at the root and class (a) on top. The
  double count was HARES's own bug: a `microwave` column auto-created a
  100 kWh/yr Microwave load on top of a residual already containing the
  microwave energy, which neither reference does; fixed at the root. The
  BEopt branch is the deliberate divergence: BEopt's own accounting
  models the microwave as an appliance, so an input of that family that
  declares one is honoured once instead of dropped the way OCHRE drops
  it; its gains take the reference's plug-load radiant split rather than
  OCHRE's radiative-gain-fraction-zero MEL form
  (`ochre/utils/hpxml.py:1553-1559`).
- **Measured impact:** no checked-in HPXML fixture or schedule file
  carries a microwave column or a `<Microwave>` element, so every golden
  compares bitwise, both profiles. The modelled change is on new inputs:
  an OS-HPXML building with a microwave column loses the 100 kWh/yr
  double count (its plug-load total is the residual alone), and a
  BEopt/OCHRE-format input's declared microwave moves 43.2% of its input
  power radiant (0.6 of the 0.72 sensible) instead of none of it.
- **Pinning tests:**
  `crates/hares-input/src/schedule_resolve.rs`
  (`an_os_hpxml_schedules_microwave_column_counts_only_the_residual_mels`,
  `the_microwave_column_is_unknown_only_outside_the_beopt_family`,
  `microwave_csv_column_creates_spec_with_event_schedule_and_nonzero_energy`
  for its radiant-split assertion),
  `crates/hares-core/tests/schedule_columns.rs`
  (`a_microwave_column_on_an_os_hpxml_building_counts_only_the_residual_mels`).

---

## D-020: The MSHP's default speed stages are evenly spaced at a flat EIR

- **Quantity:** the speed stages (per-stage capacity and EIR) a
  mini-split heat pump heater gets when its input declares no stage list.
- **Reference behavior:** OCHRE's no-input MSHP is definite: every
  mini-split is 4-speed (`ochre/utils/hpxml.py:866-868`, "MSHP always
  variable speed"), and the stage table comes from the multispeed CSV row
  keyed on equipment name, rated efficiency and speed count, raised when
  the row is missing (`ochre/Equipment/HVAC.py:774-786`): capacity ratios
  0.40, 0.60, 0.80 and 1.20 of rated with per-stage COPs declining with
  speed (at 9.2 HSPF: 5.14, 3.96, 3.53 and 3.11). The rows are per-product
  calibrations (their "Received From" column names the calibrated building
  or BEopt) but they are OCHRE's shipped default for every mini-split of
  that efficiency: provenance, not applicability. The first stage's ratio
  is the minimum modulating load: below it the unit runs speed 1 at a part
  load ratio (`HVAC.py:1005-1008`); the separate `capacity_min` defaults
  to 0 W (`HVAC.py:103`) and HPXML `MinimumCapacity` is never read.
  Dispatch modulates continuously between adjacent stages with interpolated
  per-stage EIRs (`HVAC.py:1005-1018`, `1029-1054`). EnergyPlus's
  `Coil:Heating:DX:MultiSpeed` takes two to four explicit stage capacities
  and COPs with no spacing default and linearly interpolates between
  consecutive speeds to meet the load (Engineering Reference, coils.tex,
  "Coil:Heating:DX:MultiSpeed"): it supports the modulation mechanism and is
  silent on the no-input table.
- **HARES behavior (since this fix):** the resolve layer applies the
  shipped `defaults/HVAC Multispeed Parameters.csv` for every multi-speed
  lookup, and every row OCHRE ships (`ASHP Cooler`, `ASHP Heater`,
  `MSHP Cooler`, `MSHP Heater`) is OCHRE's, verbatim down to the
  "Received From" provenance column, pinned line-for-line against the
  vendored reference CSV. The shipped file had re-derived rows: the
  `MSHP Heater` ratios renormalized to a 1.0 top (0.33333, 0.5, 0.66667,
  1.0, commit `6debdf13`), capping the unit at rated where the
  reference's top stage delivers 1.2 times rated; the `ASHP Heater`
  4-speed ratios renormalized by 1/1.17 and the `MSHP Cooler` ratios by
  1/1.2 with re-derived COPs on their 11.0 HSPF and 14.5 SEER rows
  (commits `f0ea43ad`, `5e5a3e7e`). Those were broken windows: the
  reference's data is the reference's data, and however much a
  re-derivation might have merit it must not live silently in a defaults
  file that carries OCHRE's values. The heater's no-stage fallback
  generates OCHRE's ratios instead of the even family it generated before
  (0.25, 0.50, 0.75, 1.00 at a flat EIR); the fallback keeps a flat EIR
  (it has no CSV access; the resolve layer owns the per-stage COPs), and
  `eir_part_load_benefit` or explicit `stage_heating_eirs` still win. A
  declared `min_compressor_fraction` (HPXML `MinimumCapacity`) keeps the
  even family from that fraction as the explicit override: declaredness
  is explicit (an `Option` through the resolve path, not a sentinel
  compare), so a declared 0.25 keeps the even family too. The lookup that
  applies these rows is now continuous: a requested efficiency between the
  family's anchors interpolates the bracketing rows' stage COPs and SHRs,
  one beyond them scales the boundary anchor proportionally and clamps to
  the metric's physical bounds, and a request for fewer speeds than the
  family carries selects the endpoints-preserving subset
  (`round(k * (m - 1) / (n - 1))` for `k = 0..n-1`, `m` the stored
  family's stage count and `n` the requested count) with the source
  top-capacity ratio kept (a 4-to-2 down-sample of the `MSHP Heater`
  rows keeps the 1.2 top).
  OCHRE does none of this: its loader keys the row on (equipment name,
  rated efficiency, speed count) and raises on any miss (`HVAC.py:774-786`),
  so a unit rated between its calibrated anchors, or declared at two speeds
  against a four-speed family, has no OCHRE counterpart. The shipped rows
  themselves stay verbatim and byte-pinned; the continuous machinery only
  derives from them at resolve time and never writes back. The fan's
  specific power normalizes to the top stage's airflow (OCHRE's
  `rated_flow_rate = max(flow_rate_list)`, `HVAC.py:145-150`), sized
  after the stage table is final. The biquadratic temperature curves are
  a different mechanism and keep the OCHRE CSV columns (D-014); the CSV's
  Air Flow Ratio columns are unread on both sides (D-032).
- **Out-of-scope rows:** every row OCHRE ships is restored and pinned.
  The shipped CSV's remaining families (`Gas Furnace`, `Air Conditioner`,
  `GSHP Cooler`, `GSHP Heater`) have no OCHRE row: they are HARES-only
  data, unchanged by this fix, among them the `GSHP Heater` 4-speed rows
  whose capacity ratios were scaled from the pre-restore renormalized
  `ASHP Heater` ratios by the ground-loop premium.
- **Justification:** class (b) at the data layer and the fallback. The
  reference answers the no-input case (the CSV row, raise on miss) and
  EnergyPlus declares stages explicitly; HARES's renormalized ratios,
  re-derived rows and even-spacing family matched neither. The modulation
  model is not the gap: HARES's variable-speed ideal path interpolates
  stages the way OCHRE's ideal capacity does.
- **Measured impact:** no bitwise golden carries a mini-split. The
  mini-split parity fixture (`cz5a_minisplit_gas_wh`, HeatingCapacity
  36000 Btu/h = 10.55 kW, HSPF 9.2, no stage list) resolves to OCHRE's
  exact stage table (4.22, 6.33, 8.44 and 12.66 kW at EIRs 0.1945, 0.2525,
  0.2833 and 0.3215); before the fix it ran the renormalized ratios (3.52,
  5.28, 7.03 and 10.55 kW). Its parity metrics are unchanged within bands:
  the reference window's outdoor temperature (-19.4 °C) sits below the 0 °F
  compressor lockout both sides default to (`hpxml.py:947-951`), so the
  window never operates the compressor and the stage table's only vote
  there is the fan's capacity-proportional flow (`staging.rs:466`); the
  peak residual measures 12.56 %, inside the default 20 % band, because
  both sides now fill the ideal load continuously.
- **Pinning tests:** `crates/hares-input/tests/hvac_csv_tests.rs`
  (`shipped_multispeed_rows_match_ochre_verbatim` fails when any row
  OCHRE ships reverts to a re-derivation, provenance included;
  `mshp_heater_rows_match_ochre_capacity_ratios_and_cops` covers all
  seven `MSHP Heater` rows; `mshp_cooler_14_5_seer_row_is_ochres`),
  `crates/hares-equipment/src/hvac/heat_pump/heater.rs`
  (`mshp_default_stages_follow_ochre_stage_table`,
  `mshp_declared_min_compressor_fraction_25_keeps_even_family`,
  `mshp_fan_power_normalizes_to_the_top_stage`,
  `mshp_eir_identical_across_all_stages`,
  `mshp_stage_heating_eirs_preserved_when_is_mini_split`). The first three
  fail when the shipped CSV's rows revert, when a declared 0.25 collapses
  into the undeclared default, or when the fan sizing reverts to the
  pre-expansion normalization.
- **State:** FOLDED as `6785c32b`..`b0dcf2e6` on the head (2026-10-08,
  branch `row/d020-mshp-stages` rebased onto the folded
  `row/b17-hw-volume` chain): the CSV verbatim restore, the default
  stage table, the declared cooler fan power and the byte pin all on
  the head, this entry's number unchanged by the fold. The branch's
  committed goldens predated the wet-appliance volume fold and were
  re-captured at it (`282244b2`, `abb4ab95` on the branch, then
  `b0dcf2e6`), the nine goldens identical at the fold gates.

## D-021: The HPWH's low-power compressor class is a continuous UEF transition

- **Quantity:** the trigger and curve treatment of a heat pump water
  heater's low-power compressor class (the 120 V product family's
  distinct COP and capacity curves and widened ambient lockout).
- **Reference behavior:** OCHRE's HPXML import triggers the low-power
  coefficients by an exact-equality sentinel, `UEF == 4.9`
  (`ochre/utils/hpxml.py:1174-1181`), documented there as "a temporary
  flag for designating 120V HPWHs in [the] panels branch of ResStock",
  and applies its preset values (cop, setpoint, hp-only mode, tank
  temperature) as a hard switch for that one product class.
- **HARES behavior:** the parser never substitutes the product presets:
  the COP always derives from the UEF
  (`low_power_hpwh_auto_detected_from_uef_without_hardcoded_presets`),
  and the low-power transition is continuous, a linear cross-fade of the
  COP and capacity curve outputs over UEF in [4.8, 5.0]
  (`cop_curve_selection`, `heat_pump_wh.rs`), with the widened
  ambient lockout bounds applied with the blend.
- **Justification:** class (a). The reference triggers the low-power
  coefficients by an exact-equality sentinel (its source's temporary
  flag for one SKU family), a step discontinuity on a continuous
  parameter; HARES keeps the coefficients (verified against
  `WaterHeater.py:469-470`) and generalizes the trigger to the UEF band
  the flag intended.
- **Measured impact:** no committed fixture or golden carries a UEF in
  [4.8, 5.0] or a low-power HPWH, so no golden moves; the divergence is
  on new inputs, where a UEF of 4.95 gets 75% of the low-power curves
  instead of OCHRE's standard-coefficient hard no at 4.9 exactly.
- **Pinning tests:** `crates/hares-input/tests/hpxml_parity.rs`
  (`low_power_hpwh_auto_detected_from_uef_without_hardcoded_presets`),
  which fails when the parser reverts to the sentinel's preset
  substitution and COP.

## D-022: The ZIP model wires the real coefficients to P and the reactive to Q

- **Quantity:** which ZIP coefficient array drives real power and which
  drives reactive power at off-nominal bus voltage.
- **Reference behavior:** OCHRE cross-wires them (the quoted names are
  OCHRE's own Python, in its kW):
  `ochre/Equipment/Equipment.py:200-218` (`run_zip`) computes
  `reactive_kvar = electric_kw * pf_mult * zip_p.dot(v_quadratic)` and
  `electric_kw = electric_kw * zip_q.dot(v_quadratic)`, so the real
  coefficients scale the vars and the reactive coefficients scale the
  watts.
- **HARES behavior:** `ZipLoad::apply` (`hares-physics/src/zip.rs`) scales
  real power by the real coefficients `(zp, ip, pp)` and reactive power
  by the reactive coefficients `(zq, iq, pq)`, the physically correct
  wiring (the Z/I/P decomposition of each quantity's own voltage
  response).
- **Justification:** class (a). The reference's wiring applies the two
  coefficient arrays swapped against their documented per-quantity
  meanings; no reference derives Q's voltage
  response from P's coefficients.
- **Measured impact:** none on the committed frames: at nominal voltage
  the two wirings coincide (both coefficient arrays sum to about one),
  and no committed frame carries a voltage event, so the cross-wiring's
  tens-of-percent error at off-nominal voltage touches no committed
  frame. The class table's rows (OCHRE's ZIP Parameters.csv values)
  carry strongly non-flat reactive coefficients, so the error is real
  on any input that drives the bus off 1.0 pu.
- **Pinning tests:** `crates/hares-physics/src/zip.rs`
  (`real_power_follows_the_real_coefficients_and_reactive_the_reactive_off_nominal`,
  `apply_is_bit_identical_to_legacy_arithmetic_for_all_class_rows`).
  The first fails when the wiring reverts to OCHRE's cross-wired form.

## D-023: The window's U-factor decomposes into glass and both films

- **Quantity:** the resistance split of a window's U-factor into the
  glass-only resistance and the interior and exterior film resistances.
- **Reference behavior:** OCHRE sets the window's exterior film
  resistance to zero and lumps it into the glass:
  `create_rc_data` (`ochre/Models/Envelope.py:302`, used at :294-304)
  sets `res_ext_w = 0` and `r_window = 1/U - res_int_w`.
- **HARES behavior:** `window_u_factor_decomposition`
  (`hares-physics/src/solar.rs`) recovers the EnergyPlus Window
  Calculation Module's Step-1 decomposition: the interior film from the
  U-factor's embedded assumption, the exterior film from the shared
  `window_exterior_film_r_nfrc` correlation, and the glass as the
  remainder, so solar parameters are computed against the true glass-only
  resistance. Outdoor fenestration then replaces the static boundary
  exterior film with the site-average combined film (DOE-2 convection at
  the terrain- and height-corrected annual local wind plus linearised
  radiation at the programmatically supplied Boundary emittance, defaulting
  to the 0.84 glass value; HPXML and synthetic windows currently always use
  that default) for the RC baseline, while the runtime solver tracks the
  live film (D-026); the rated Step-1 film stays the rating decomposition
  and the inter-zone exterior face film. The experimental ScriptF window
  interior-LWR split divides the interior film into that same assembled
  series (glass, interior film, and baseline exterior film) rather than
  the rated 1/U. Design-day
  sizing therefore uses the site-average baseline `u_base` instead of the
  NFRC 5.5 m/s rated `U` because the sizing API takes no design-day wind
  speed; DC-gain autosizing skips windows as before.
- **Justification:** class (a). The EnergyPlus Window Calculation
  Module's Step 1 defines all three resistances; absorbing the exterior
  film into the glass overstates the glass resistance the absorbed
  solar acts on. EnergyPlus's runtime window balance uses site exterior
  convection and radiation rather than the rating wind.
- **Measured impact:** the assembled resistance is exact to 1e-10 across
  the pinned U-factor range, so the decomposition changes no input that
  carried the same U-factor; the solar parameters the glass-only
  resistance feeds are the outputs the solar parity tests pin. On the
  Case 900FF annual run the net-area wall fix and live window film move
  the free-float extremes from 43.10/-0.12 C to 44.73/0.73 C, both inside
  the Annex B8 bands; the design-day film shift is recorded in D-064.
- **Pinning tests:** `crates/hares-physics/tests/solar_parity.rs`
  (`window_decomposition_low_e_double_pane` and the sibling
  decomposition tests at U 5.5, 6.5 and 1.0, plus the error cases),
  `crates/hares-core/src/dwelling/conversions.rs`
  (`window_boundary_input_carries_eplus_r_glass_and_film_resistances`),
  `crates/hares-core/src/dwelling/envelope_lut.rs`
  (`site_type_and_storey_height_move_outdoor_film_baselines`,
  `outdoor_window_site_baseline_film_uses_programmatic_boundary_emittance`),
  `crates/hares-core/src/dwelling/solver_builder.rs`
  (`high_u_window_lwr_split_matches_assembled_resistance`), and
  `tests/structural_envelope_oracle.rs` (site-baseline window UA).
  `outdoor_window_site_baseline_film_uses_programmatic_boundary_emittance`
  pins the programmatic Boundary contract by setting `Boundary.emittance`
  directly. Together they fail if the exterior film is absorbed into the
  glass or frozen at the NFRC rating value, if the baseline ignores a
  programmatically supplied Boundary emittance, or if the ScriptF split falls
  back to the rated 1/U.

## D-024: A leap-year EPW keeps its February 29

- **Quantity:** the rows of an 8784-row (leap-year) EPW weather file
  that reach the simulation.
- **Reference behavior:** OCHRE strips February 29 from a leap-year
  EPW at import (`ochre/utils/schedule.py:172-175`, "leap year, remove
  Feb 29 data"), keeping 8760 rows.
- **HARES behavior:** the EPW parser keeps the full 8784 rows
  (`crates/hares-input/src/epw.rs`, the leap-year handling); annual
  simulations run 366 days; weather reads address the calendar date and hour
  (wrapping by day of year for typical years), and schedules address
  cyclically across the year boundary.
- **Justification:** class (a). The reference keeps the 8760-row year by
  dropping Feb 29's records, where EnergyPlus runs
  leap-year weather natively; the calendar-date and cyclic addressing make the
  extra day a handled case, not an index error.
- **Measured impact:** the leap-year golden
  (`tests/fixtures/golden/leap_year_february_900s`, a February window
  crossing the 29th) holds the preserved-day behaviour bitwise; no
  other committed input is a leap-year EPW.
- **Pinning tests:** the leap-year golden frame (bitwise, both
  profiles, via `frame_golden compare-all`) and
  `crates/hares-input/tests/weather_parity.rs`'s leap-year series-length
  checks.

## D-025: Zone capacitance density from the site's pressure, not a constant

- **Quantity:** the air density in a zone's air-node capacitance.
- **Reference behavior:** OCHRE uses the constant rho_air = 1.2041
  kg/m³ for every zone's capacitance
  (`ochre/Models/Envelope.py:11`, read at :442-446).
- **HARES behavior:** the capacitance's density comes from the ideal
  gas law at the site's standard atmospheric pressure for its
  elevation, at the RC network's 20 °C linearization temperature
  (`derive_zone_capacitances`, `hares-envelope/src/boundary_rc.rs`;
  sea-level pressure when the elevation is unknown).
- **Justification:** class (a). The capacitance scales the zone's
  thermal mass; a Denver site's air is about 17 percent thinner than
  the constant assumes. OCHRE's own infiltration code carries a TODO
  against the same constant.
- **Measured impact:** a Denver site's capacitance is about 18 percent
  below the constant's (the standard pressure at 1.6 km elevation
  carries a density near 0.99 kg/m³ against 1.2041), so the golden
  homes' zones integrate correspondingly lighter air nodes; the goldens
  are the re-captured values. The infiltration module keeps the same
  constant OCHRE uses (its ELA-based form does not read the density).
- **Pinning tests:** `boundary_rc::tests::zone_capacitance_follows_the_zone_volume`
  (asserts the ideal-gas density, so reverting to the 1.2041 constant
  fails it) and the boundary capacitance test at the non-sea-level
  site (`boundary_rc.rs` tests, the ideal-gas assertion repeated).

## D-026: Windows take part in the exterior long-wave exchange

- **Quantity:** the exterior long-wave (sky, ground, air) exchange of
  window surfaces.
- **Reference behavior:** OCHRE computes no window exterior LWR at all:
  windows carry no thermal node (`t_idx=None`) and are skipped in its
  exterior radiation solve (`_solve_exterior_radiation`), their LWR
  implicit in the U-factor.
- **HARES behavior:** outdoor window and skylight boundaries solve the
  exterior glass skin against the zone-side resistance (interior film plus
  glass) and the live combined exterior film (DOE-2 convection at the live
  wind plus exact linearised longwave at the programmatically supplied
  Boundary emittance, defaulting to the 0.84 glass value; HPXML and synthetic
  windows currently always use the default) with the shared allocation-free
  bracketed safeguarded-Newton solve in `hares_physics::scalar_solver` in the
  signed cube-root coordinate `y = cbrt(T_s - T_ext)`, using separate
  residual-only bracket-endpoint and derivative-carrying interior hooks with
  `(t_surface_c, h_out)` context, certifying a `<= 1e-13 K` temperature
  bracket, and exact-input memoization on the determining environment and zone
  bits
  (caching the derived conductance residual and `U_live / h_out_live` ratio). Construction-time window constants are hoisted into a sidecar
  table and the sub-floor exterior-film fallback warns once at construction.
  The conductance residual
  `(U_live - U_base) * A` enters the full-column Woodbury coupling on the
  window's zone column against the site-average combined baseline film, and
  the sky correction is `(U_live / h_out_live) * q_lwr_per_m2 * area` with
  the effective sky-air temperature form (`thermal_solver/longwave.rs`),
  reported as `window_exterior_lwr_w`. The static baseline below the
  1.0 W/(m^2*K) natural-convection floor falls back to the ASHRAE
  conventional exterior coefficient (34 W/(m^2*K)) with a warning, and the
  same fallback baseline feeds `u_base` and the design-day sky scaling.
  Window exterior conduction diagnostics carry the owning window's
  `surface_id` and add only that surface's live residual, without
  attributing a sibling window's residual to the wrong boundary. The full
  `window_heat_gain_w` also includes the dynamic ISO 15099 interior
  convection and exact-T^4 interior longwave corrections at the committed
  glass and zone temperatures.
- **Justification:** class (a). EnergyPlus computes the full exterior
  convection and long-wave balance for windows by iterating on the window's
  exterior surface temperature inside the surface heat balance loop; the
  T_eff form is the same exchange on the RC network's terms.
- **Measured impact:** clear-night attic and window cooling the
  free-float BESTEST cases see that OCHRE's windows cannot; live wind now
  moves the window film and the Case 600/900/900FF/920 rows move to the
  measured values recorded in `docs/python.md` under "Numeric changes",
  with the committed goldens re-captured and all 12 manifests moved.
- **Pinning tests:** `thermal_solver/longwave.rs` tests
  (`window_lwr_uses_computed_h_out_not_fallback`,
  `window_lwr_falls_back_to_ashrae_below_guard`,
  `window_lwr_guard_threshold_applied_at_h_out_one`,
  `window_skin_memo_matches_uncached_after_checkpoint_restore`,
  `window_conduction_diagnostic_sums_live_deltas_for_each_window`,
  `window_conduction_diagnostic_excludes_undiagnosed_windows`,
  `window_exterior_lwr_scales_by_sky_dome_factor_and_leaves_opaque_unchanged`)
  and `crates/hares-envelope/tests/exterior_skin_balance.rs`
  (`window_heat_loss_responds_to_live_exterior_wind_speed`). Each fails
  when windows are dropped from or frozen out of the exterior balance
  again.

## D-027: A scheduled space's moisture blends by humidity ratio

- **Quantity:** the moisture (and wet-bulb) of the air an HPXML
  equipment sees in a location with no modelled thermal zone ("other
  heated space" and friends).
- **Reference behavior:** OS-HPXML v1.12.0 runs such equipment against
  a dry-bulb blend of the indoor and outdoor series
  (`geometry.rb` `get_temperature_scheduled_space_values`) and averages
  the two sources' RELATIVE HUMIDITIES for the ambient RH
  (`waterheater.rb` `apply_hpwh_loc_temp_rh_sensors`, :1124).
- **HARES behavior:** the dry-bulb follows the same blend and floors;
  the moisture blends the two sources' HUMIDITY RATIOS at the same
  weights (ASHRAE Handbook Fundamentals 2021 ch. 1, adiabatic mixing
  of two moist-air streams), holds the ratio through the location
  floor, and the wet-bulb is the thermodynamic wet-bulb of the blended
  state (`hares-core/src/ambient_air.rs`).
- **Justification:** class (a) against OS-HPXML. Averaging relative
  humidities does not conserve water vapour and applies at a dry-bulb
  neither source had; the ratio blend is the physically consistent
  mixing rule.
- **Measured impact:** no committed fixture places an HPWH or other
  equipment in a scheduled space, so no golden moves; on new inputs the
  blended placement's RH differs from OS-HPXML's average by the mix's
  nonlinearity (largest when the sources' temperatures differ most).
- **Pinning tests:** `hares-core/src/ambient_air.rs` tests
  (`dry_bulb_follows_the_scheduled_space_table`,
  `wet_bulb_comes_from_the_blended_humidity_ratio`,
  `single_source_placements_carry_their_source_moisture`). The second
  fails when the moisture reverts to an RH average.

## D-028: The ASHP compressor lockout default is 0 °F, EnergyPlus's coil default is -8 °C

- **Quantity:** the default minimum outdoor dry-bulb temperature for
  compressor operation of a single-speed air-source heat pump whose
  input declares no lockout.
- **Reference behavior:** EnergyPlus's `Coil:Heating:DX:SingleSpeed`
  defaults "Minimum Outdoor Dry-Bulb Temperature for Compressor
  Operation" to -8 °C. OCHRE defaults to 0 °F (-17.78 °C) with an
  explicit "0F default" annotation (`ochre/Equipment/HVAC.py:1208`,
  its HPXML parser at `hpxml.py:947-951`), and OS-HPXML defaults
  `CompressorLockoutTemperature` to 0 °F for single-speed air-to-air
  heat pumps.
- **HARES behavior:** the default lockout is -17.78 °C
  (`DEFAULT_HP_LOCKOUT_TEMP_C`, `heat_pump/constants.rs`), following
  OCHRE and OS-HPXML against EnergyPlus's coil default, with a 0.5 °C
  hysteresis band.
- **Justification:** the residential references' default reflects the
  practical minimum operating temperature for typical residential
  non-cold-climate ASHPs as manufactured and installed; the E+ object
  default serves a wider equipment class. HARES keeps the residential
  default. Deliberate on both sides; recorded because D-014's curve
  work anchors this unit's -17 °C analysis on the same lockout.
- **Measured impact:** none on the committed frames (no committed
  fixture relies on the default's edge; the lockout's behavioural
  effect is pinned at -20 °C outdoor in the defaults test).
- **Pinning tests:** `crates/hares-equipment/tests/hvac_tests.rs`
  (`ashp_defaults_match_reference`: the compressor delivers nothing at
  -20 °C outdoor with no declared lockout).

## D-029: A generating PV's power-factor setpoint uses an unsigned pf

- **Quantity:** the sign convention of a PV inverter's reactive power
  under a `PowerFactorSetpoint` control signal.
- **Reference behavior:** OCHRE encodes the generating-vars case in the
  pf's own sign: a negative signed power factor commands gen-P/consume-Q
  (`ochre/Equipment/PV.py:194-196`).
- **HARES behavior:** the power factor keeps its (0, 1] magnitude
  semantics and a generating PV at pf < 1 supplies vars, so bus
  Q = -|P|·tan(acos(pf)); var absorption is commanded by the separate
  `ReactiveSetpoint` signal, positive = absorbing
  (`hares-equipment/src/pv/mod.rs`, the setpoint handling).
- **Justification:** one convention across the control surface: the pf
  setpoint names a magnitude, the reactive setpoint names a signed var
  target; OCHRE's negative-pf encoding overloads a magnitude field with
  a sign. The same operating intent produces the same bus vars on both
  sides.
- **Class:** none (a control-interface convention, not a physics
  disagreement); recorded because re-aligning the control surface to
  OCHRE's encoding would flip the sign of every commanded-var case.
- **Measured impact:** none on the committed frames (no committed
  fixture drives a PV pf setpoint); the convention is pinned at the
  equipment level.
- **Pinning tests:** `crates/hares-equipment/src/pv/mod.rs`
  (`power_factor_setpoint_signal_computes_q`,
  `pv_baseline_pf_supplies_vars_and_passes_port_core_validator`,
  `pv_power_factor_setpoint_zeros_q_setpoint`),
  `crates/hares-equipment/tests/lifecycle.rs` (the `ReactiveSetpoint`
  absorption case).

## D-030: Defrost recovery leaves a small latent gain on the zone

- **Quantity:** the latent gain a reverse-cycle-defrost heat pump leaves
  on the zone while it recovers from the defrost.
- **Reference behavior:** EnergyPlus's DX heating coils produce no latent
  output in any mode (its upstream issue #7440 records the gap); OCHRE
  treats every heating step as all-sensible, SHR 1.0
  (`ochre/Equipment/HVAC.py:458-462`).
- **HARES behavior:** during an active reverse-cycle defrost of a unit
  whose declared heating SHR is below 1.0, the step carries a small
  positive latent gain, `capacity × (1 − SHR) × defrost_time_fraction`,
  from the indoor coil's surface moisture evaporating into the supply
  air; every non-defrost step and every SHR = 1.0 unit stays exactly
  all-sensible (`heat_pump/heater.rs`).
- **Justification:** HARES goes beyond both references: the E+ gap is
  recorded upstream, and the mechanism (condensate re-evaporating on the
  coil the defrost just warmed) is real where the declared SHR says the
  unit's heating is not all-sensible.
- **Class:** beyond the references (a deliberate extension, not a
  disagreement with a reference's physics).
- **Measured impact:** none on the committed frames (no committed
  fixture declares a sub-1.0 heating SHR, so the gain is zero everywhere
  committed); the gain appears only on inputs that declare the split.
- **Pinning tests:** `crates/hares-equipment/tests/hvac_tests.rs`
  (`heating_latent_nonzero_during_defrost_with_sub1_shr`,
  `heating_latent_zero_with_default_shr_during_defrost`, and the
  normal-heating zero above them).

## D-031: The frozen interior film's horizontal and tilted values are the ASHRAE Simple table's

- **Quantity:** the static interior film resistance the A-matrix freezes
  for non-vertical surfaces (the ceiling under an attic, a roof's attic
  face, floors over garages and crawlspaces, a slab's conditioned face):
  which convection model the frozen values come from.
- **Reference behavior:** OS-HPXML v1.12.0 sets its EnergyPlus models'
  inside convection algorithm to TARP (`simcontrols.rb:24-25`) and
  EnergyPlus evaluates the TARP model (Walton 1983, Eqs. 90-92) each step
  at the actual surface-air difference and direction. OCHRE freezes the
  same TARP model at init time at the clamped operating point
  `delta_t = max(12.9, |t_ext - t_int|)` over its interpolated typical
  zone temperatures (`envelope.py:342-402`, the clamp at `:374`), one
  value for both faces of a boundary.
- **HARES behavior:** the A-matrix's static film is the ASHRAE "Simple"
  algorithm's convection-only values (E+ `ConvectionCoefficients.cc`
  `CalcASHRAESimpleIntConvCoeff`: vertical 3.076, horizontal 4.040
  enhanced / 0.948 reduced, tilted 3.870 / 2.281). The frozen direction
  is geometric (2026-11-02, the under-heating class's fix): the
  correlation's enhanced branch belongs to the surface whose warm side
  is BELOW it (E+'s per-step form evaluates
  `(T_zone − T_surface) · cos(tilt_outward) > 0` with surface tilts
  given with respect to the OUTWARD normal), so the frozen rule
  evaluates the sign of the tilt factor alone: a roof-class surface
  (the outward normal up, the interior face pointing down at the zone's
  warm air) freezes the enhanced value, a floor-class surface the
  reduced one. (The earlier direction rule compared the two air sides'
  interpolated typical temperatures, which froze the winter ceiling in
  the summer regime.) The tilt is the boundary's outward normal: an
  HPXML Floor element takes it from `FloorOrCeiling` (a floor faces
  down, 180; the attic ceiling faces up, 0), so a floor over a garage,
  crawlspace, or another unit reaches the reduced branch and the
  interior beam distribution. Production now uses the unified two-sided
  StarMesh Schur/Norton interior TARP projection (`InteriorConvectionSurface`,
  `InteriorConvectionPrepared`, and `solve_interior_tarp_convection`), which
  corrects `delta_h = h_live - h_static` for both signs of the surface-air
  difference on every conditioned interior RC surface; the frozen ASHRAE
  Simple values remain the A-matrix baseline. The experimental
  `PerStepTarp` enum, diagonal injection records, and legacy sandwich
  operator are retired. Both profiles keep the frozen ASHRAE Simple values in
  the A-matrix; `accurate` corrects `delta_h = h_live - h_static` per step
  while the provisional `fast` profile keeps the frozen values as its entire
  interior convection model (see D-072).
- **Justification:** on vertical surfaces the two frozen forms agree
  (3.076 against TARP's 1.31·12.9^(1/3) = 3.0723, 0.12%), so the choice
  of baseline is invisible there. On horizontal and tilted surfaces the
  two frozen forms disagree by up to 2x (the reduced horizontal: 0.948
  against 1.782), and the unified correction applies either sign of the
  conductance difference. The geometric direction rule puts the winter ceiling
  in the enhanced class, E+'s own per-step branch for the heating regime, where the
  earlier rule kept the reduced value. The static film is the
  A-matrix's linearization baseline, and the ASHRAE Simple table is a
  defensible baseline: it is EnergyPlus's own default inside convection
  algorithm when none is set (`DataHeatBalance.hh:613`,
  `DataHeatBalance.hh:1842`, the vendored pin's lines, `f7c103167a`, the
  file unchanged from v26.2.0-IOFreeze; v24.2.0 has the
  same defaults at `:588` and `:1780`). Re-aligning the baseline to
  OCHRE's frozen form is the alternative reading; this entry keeps the
  choice recorded either way.
- **Class:** (a) against OCHRE: the reference freezes the TARP model at
  one clamped operating point (its source comment: "Using TARP
  model for interior surfaces, constant deltaT"), a constant-film form
  consistent with its A-matrix discretization; the 12.9 K clamp is
  OCHRE's own operating-point choice.
- **Measured impact:** the direction rule's 2026-11-02 correction
  re-baselines the horizontal films; the numbers below were measured
  under the earlier temperature-keyed direction (the reduced winter
  ceiling) and predate it: they establish the OCHRE-alternative's
  scale, not the current baseline's position. On the winter conditioned
  oracle (`tests/conditioned_oracle.rs`, `beopt_winter_48h`), freezing
  OCHRE's TARP form in place of the ASHRAE Simple values moves the attic
  mean 3.57 to 3.71 °C against OCHRE's 4.82 (the cold bias -1.25 to
  -1.11 °C), the attic MAE 1.30 to 1.14 °C, and the winter roof heat
  gain -277.7 to -221.1 W against OCHRE's -239.6 W; on the summer oracle
  the same move is the attic mean 29.47 to 29.30 against OCHRE's 28.96
  (the hot bias +0.51 to +0.34 °C) with the MAE 0.899 to 0.563, and on
  the spring oracle the MAE 0.791 to 0.589. The retired explicit per-step
  TARP path's historical measurement moved the attic 0.03 C and no further
  (the 2026-10-08 triage measurement); the current production path is the
  unified two-sided projection described above. The floor
  coupling's frozen films therefore contribute at most about 0.14 °C of
  the conditioned-attic winter cold bias on the two boundaries probed
  (the deck's attic face and the attic floor; the slab's conditioned
  face is in the same film class and was not probed) and do not
  establish it; the record's residual stays open with its cause
  unestablished. The BESTEST movement the geometric rule carries is
  attributed in `tests/bestest/mod.rs`'s `drift_baseline` re-measurement
  note (600 heating toward the band floor, 600FF peak and 900FF min
  toward their ceilings).
- **Pinning tests:**
  `crates/hares-physics/src/film_coefficients.rs`
  (`the_attic_floor_s_frozen_films_are_the_ashrae_simple_horizontal_values`
  and `the_raised_floor_s_frozen_film_is_the_reduced_horizontal_value`
  fail when the frozen films take OCHRE's values or the direction rule
  reverts to the temperature-keyed one;
  `ashrae_simple_vertical_returns_3_076`,
  `ashrae_simple_horizontal_roof_class_freezes_enhanced`,
  `ashrae_simple_horizontal_floor_class_freezes_reduced`
  fail when any frozen value moves), and `config.rs`'s
  `the_enum_default_is_the_production_pin` fails if the derive default
  re-points off the production pin.

## D-032: The multispeed CSV's Air Flow Ratio columns are unread on both sides

- **Quantity:** the per-stage fan flow of a multi-speed HVAC unit whose
  stage table comes from the multispeed CSV (`HVAC Multispeed
  Parameters.csv`): whether the CSV's `Air Flow Ratio` columns set it.
- **Reference behavior:** OCHRE never reads the columns. The string
  "Air Flow Ratio" appears nowhere in its Python; the multispeed loader's
  comment says it updates "capacity ratios, air flow ratio, EIR, SHR"
  (`HVAC.py:790`) while the code updates only capacity, EIR and SHR
  (`HVAC.py:792-795`). The dispatch derives every stage's flow rate from
  the stage's capacity, `flow_rate_list = [cap / 1000 / rho_air /
  cp_air / delta_t for cap in self.capacity_list]` for the dynamic units
  a mini-split belongs to, `ratio * capacity` for the rest
  (`HVAC.py:126-145`), and normalizes the fan power per unit flow by
  `rated_flow_rate = max(flow_rate_list)`, so the top stage draws the
  declared fan power ("Rated Auxiliary Power (W)", fed by HPXML
  `FanPowerWatts`, `hpxml.py:900-911`).
- **HARES behavior:** the columns are parsed into
  `HvacMultispeedParameters.airflow_ratios` and unread, the same dead
  data. The dispatch is capacity-proportional flow
  (`airflow_m3_s_for_capacity_w`, `staging.rs:466`) and the fan's
  specific power divides by the top stage's airflow, sized after the
  stage table is final (the heater's and the cooler's inits), so the top
  stage draws the declared fan power, OCHRE's normalization. Reading the
  columns would
  diverge from the reference's code: the MSHP Heater's CSV flow ratios
  (0.55556, 0.66667, 0.77778, 1.0) disagree per stage with its capacity
  ratios (0.4, 0.6, 0.8, 1.2), whose proportional flow the reference
  actually dispatches. The continuous resolution keeps them dead: an
  interpolated rating takes the lower bracket's airflow ratios (an
  inter-bracket disagreement is recorded as an advisory flag only), and a
  down-sampled table subsamples the source rows' ratios without ever
  reading them into the fan model. The capacity-proportional dispatch is
  unchanged.
- **Justification:** class (a). The reference's loader comment
  misdescribes its code; the code is the behavior, and HARES follows the
  code. The columns stay dead data on both sides.
- **Measured impact:** none through the multispeed dispatch: both sides'
  per-stage flows are capacity-proportional and both sides' top stage
  draws the declared fan power, so the CSV's flow ratios never enter
  either model. The heater's no-stage fallback sized the fan before the
  stage expansion, overdrawing the 1.2 top stage by 20%; the sizing now
  runs after it.
- **Pinning tests:** `crates/hares-equipment/src/hvac/heat_pump/heater.rs`
  (`mshp_fan_power_normalizes_to_the_top_stage` fails when the fan sizing
  reverts to the pre-expansion normalization), and the same pin on the
  cooler's side,
  `crates/hares-equipment/src/hvac/heat_pump/cooler.rs`
  (`mshp_cooler_fan_power_normalizes_to_the_top_stage`), whose init applies
  the identical normalization to the cooling stage table: a declared
  cooler fan power that never reached the fan was a dropped input.

## D-033: The HPXML "other" location family is one adiabatic zone

- **Quantity:** the thermal treatment of HPXML locations naming another
  unit or an unmodelled heated space: the "other" label family ("other
  housing unit", "other heated space", and the rest).
- **Reference behavior:** OS-HPXML v1.12.0 splits the family by label.
  "Other housing unit" is one of `HPXML::conditioned_locations`
  (hpxml.rb:12311-12316), so a surface facing it joins the one
  conditioned space via `geometry.rb` `get_space_from_location`
  (:1704-1716), and a skylight over such a surface seats there too (the
  skylight rule reads the parent surface's conditioned-ness).
  "Other heated space" is not a conditioned location: equipment placed
  there reads a scheduled-space blend of the indoor and outdoor dry-bulb
  (`geometry.rb` `get_temperature_scheduled_space_values`, D-027's
  moisture treatment), its own unmodelled zone's state, not the
  conditioned space's. OCHRE keeps no such split: every multifamily
  label in the family is an adiabatic same-zone boundary
  (`ochre/utils/hpxml.py:78`), rewritten to match its non-Adjacent
  neighbor (`hpxml.py:96-97`). All three references reject a subsurface
  on an adiabatic surface: EnergyPlus prohibits a door or window on an
  adiabatic face (`SurfaceGeometry.cc:5246`, `:5661`), OpenStudio-HPXML
  v1.12.0 deletes the attached subsurfaces before area subtraction
  (`measure.rb:395`, `hpxml.rb:1995-2008`,
  `delete_adiabatic_subsurfaces()`), and OCHRE skips them in its
  post-wall pass (`ochre/utils/hpxml.py:109-133`).
- **HARES behavior:** HARES follows OCHRE. `parse_zone_label` sends every
  label containing "other" to `ZoneType::Adjacent` (the OCHRE adiabatic
  reading), and `rewrite_adjacent_zone_pair` merges the Adjacent side of
  a boundary into its non-Adjacent neighbor, so a wall to "other heated
  space" acts as same-zone thermal mass and a surface to "other housing
  unit" is treated conditioned only when its neighbor on the boundary is
  (the rewrite landing it there, as the multifamily fixture's party
  walls do). The party surface's construction is stamped before the
  rewrite: an adiabatic opaque surface resolves to its `Adjacent*` row
  (`Adjacent Wall`, `Adjacent Attic Wall`, `Adjacent Garage Wall`,
  `Adjacent Floor`, `Adjacent Ceiling`, `Adjacent Foundation Wall`,
  `Adjacent Rim Joist`), never to the same-zone `Indoor Furniture` mass
  the flattened pair would otherwise select. A `<Door>` or `<Window>`
  whose `AttachedToWall` names a same-zone adiabatic party wall is
  skipped, so it never enters the parsed boundaries or records an
  attachment (`crates/hares-input/src/hpxml/building.rs`); per the
  references' prohibition, the parent wall keeps its gross area and no
  party subsurface enters the envelope; a standalone explicit same-zone
  `<Door>` without `AttachedToWall` still resolves to the `Door`
  construction. The same-zone boundary the family flattens is one
  adiabatic fin: HARES cuts the stack at the EnergyPlus `Adiabatic`
  zero-flux plane and resolves each kept layer by the ISO 13786 diurnal
  rule (`docs/PHYSICS_DECISIONS.md`, "A same-zone boundary is one
  adiabatic zero-flux fin"), where the former treatment kept
  `ceil(n/2)` layers and halved the cut layer's capacitance. Name
  resolution and construction lookup are separate steps:
  the shipped defaults carry no `Adjacent Garage Wall` rows in
  `Envelope Boundary Types.csv` or `Envelope Materials.csv`, so a
  garage party wall against the shipped defaults fails closed, naming
  the boundary and `Adjacent Garage Wall`, and resolves only when an
  overlay supplies the backing construction and material rows. The
  skylight's conditioned-seating rule consequently reads
  the REWRITTEN adjacency: its comment lists only the labels the OS-HPXML
  list holds that survive the rewrite as conditioned, and no Adjacent
  survives to it (the parse_boundaries invariant).
- **Justification:** class (a) against OS-HPXML, taken deliberately:
  OCHRE keeps one adiabatic zone for the family rather than OS-HPXML's
  per-label split, and OCHRE is the parity reference; HARES
  reproduces its zone model (as D-015 reproduces its conditioned-space
  merge) instead of the OS-HPXML rule OCHRE declines. The two labels'
  outcomes differ (a skylight over "other heated space" seats conditioned
  in HARES when the surface's other side is the conditioned space, where
  OS-HPXML's rule refuses it); re-aligning to the per-label split would
  move the multifamily physics and is not taken. Registered so the
  conflation of the two references' vocabularies is on the ledger, not
  only in site comments.
- **Measured impact:** committed inputs carry the family
  (`base-bldgtype-multifamily.xml`'s party walls name "other housing
  unit"; resstock homes name it and "other heated space", the fleet's
  bldg0000004/6/7 among them). The zero-flux cut and diurnal subdivision
  move every fixture that carries a same-zone boundary, so all twelve
  goldens re-captured (`consumer_shape_900s`, `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `fleet_mixed_offset`, `fleet_same_offset_300s`, `full_year_hourly`,
  `full_year_900s_dst`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, `resstock_2025_fleet`,
  `weather_wrap_900s`); the multifamily fixtures additionally carry the
  party-wall subsurface skip. The measured deltas are in
  `docs/python.md`'s numeric-change ledger.
- **Pinning tests:** `crates/hares-input/src/hpxml/building.rs`'s rewrite
  tests (the "other housing unit" adjacency pair collapsing to its
  neighbor, the both-sides case to conditioned) pin the OCHRE rewrite
  the treatment stands on. The `Adjacent*` resolution is pinned
  by `crates/hares-input/tests/hpxml_parity.rs`
  (`multifamily_party_surfaces_use_the_adjacent_construction`,
  `multifamily_party_surface_mass_matches_the_adjacent_rows`) and by
  `crates/hares-core/tests/resolved_model.rs` (the assembled capacitance
  the party constructions produce). The party-wall subsurface skip is
  pinned by `hpxml_parity.rs`'s
  `committed_resstock_party_wall_doors_are_skipped`,
  `party_wall_keeps_its_gross_area_after_party_door_subtraction`,
  `garage_party_wall_door_is_skipped_and_the_wall_keeps_its_gross_area`,
  `party_wall_subsurfaces_are_skipped_for_all_adjacent_locations`,
  `skipping_party_subsurfaces_emits_structured_debug_events` and
  `explicitly_same_zone_door_resolves_to_the_door_construction`. The
  zero-flux cut and diurnal subdivision are pinned by
  `crates/hares-envelope/src/boundary_rc.rs`'s
  `same_zone_cut_keeps_the_exact_adiabatic_effective_capacitance`,
  `same_zone_diurnal_subdivision_matches_the_continuous_cut_fin` and
  `same_zone_diurnal_response_matches_the_full_adiabatic_stack`. The
  fail-closed garage boundary is pinned by
  `crates/hares-core/src/dwelling/conversions.rs`'s
  `garage_party_wall_fails_closed_without_backing_rows` and
  `garage_party_wall_resolves_with_backing_rows`.

## D-034: Schedule addressing is cyclic past the table's span

- **Quantity:** the environment's schedule table read past the table's own
  span: what the run's last steps read when the address runs past the last
  row, on both the generated and the CSV path (`compute_schedule_idx`).
- **Reference behavior:** none; OCHRE drives schedules from Python datetime
  objects and has no table-addressing convention to diverge from. The
  convention at issue is HARES's own schedule-table convention, independent of
  the weather path's local-standard-time calendar-slot addressing.
- **HARES behavior:** the address is CYCLIC. The address past the table's span
  wraps modulo `table_len` to the cycle's opening rows, relative to the
  addressing origin the table declares (`ScheduleTimestampOrigin`): the annual
  calendar's Jan 1 for a `SyntheticAnnual` table (index-only or generated,
  `(365-day ordinal seconds) / step`), the first timestamp's UTC instant for
  an `ExplicitOffsetAware` CSV, and the first timestamp's local standard-time
  wall clock for an `ExplicitLocalNaive` CSV. The schedule-backed sources'
  own `BoundaryPolicy::Wrap` policy offers the same cyclic read at the
  equipment layer. An explicitly timestamped table that cannot cover the
  run's span is reported once at initialization by the structured `"schedule"`
  coverage warning (`ScheduleTimeSeries::coverage_warning`), which names the
  table's covered range and the run's needed range and conditionally adds
  leap-year drift and offset-mismatch diagnostics; the cyclic wrap remains the
  addressing rule the warning accompanies, not a replacement for it.
- **Justification:** the wrap is the pinned convention, not an accident:
  `schedule_index_wraps_after_schedule_length` and
  `schedule_value_is_loaded_each_timestep` pin the modulo read past the
  span from the repository's earliest snapshot, and the annual tables the
  CSV path ships (8760 rows) never reach the wrap inside a year. The
  alternative (clamping an out-of-span address to the table's LAST row,
  "a schedule holds its end state") was assessed against the edge below
  and rejected: it breaks the two pinned periodic-read tests for no
  schedule-side benefit (the annual CSVs the fixtures ship never leave the
  span).
- **The edge, as the convention's example:** a five-day March run at 900 s
  over America/Denver's 2024 spring-forward
  (`start_time = "2024-03-09T00:00:00-07:00"`, `civil_timezone =
  "America/Denver"`). The generated table spans the run in fixed-offset
  time; after the Mar 10 spring-forward the civil clock runs up to 3600 s
  past the table's end, so the run's LAST FOUR steps' civil addresses
  fall past the span and wrap to the cycle's opening rows: they read
  January's rows (the Occupancy profile's 0.00833 night fraction), not
  the end state the fixed-offset table's last row holds. The year-boundary
  crossing (a Dec 31 run's Jan 1 step reading the Jan 1 profile) is the
  same cyclic convention in span and is pinned separately
  (`generated_schedule_dec31_wraps_to_the_jan1_profile`).
- **Class:** (c). Architecture/convention: the schedule read past the span is
  the cycle's continuation, taken deliberately as the schedule-table
  convention; any re-alignment to a hold-the-end read must move the
  convention, on the record.
- **Measured impact:** none on the shipped fixtures (annual tables, runs
  inside the span, the year-boundary case in span by the ordinal reset);
  the DST tail edge affects only a run whose civil clock overflows a
  run-spanning table, the March edge shape above. An explicitly timestamped
  CSV run past its span wraps the same way and is reported once by the
  `"schedule"` coverage warning, so an uncovered explicit schedule is visible
  in the run's warnings rather than silent.
- **Pinning tests:**
  `crates/hares-core/src/environment.rs`
  `dst_run_tail_past_the_generated_tables_span_wraps_per_the_cyclic_convention`
  (the spring-forward tail reading the cycle's opening rows),
  `schedule_index_wraps_after_schedule_length`,
  `schedule_value_is_loaded_each_timestep`,
  `generated_schedule_dec31_wraps_to_the_jan1_profile`,
  `crates/hares-input/src/schedule.rs`'s `coverage_warning` tests and
  `crates/hares-core/src/environment.rs`
  `cross_year_explicit_schedule_addresses_by_elapsed_seconds_and_warns_uncovered`
  (elapsed-seconds addressing across years with the warning).

## D-035: The declared HVAC load fraction is a sequential-allocation share, not a runtime delivery scale

- **Quantity:** what a declared HPXML load fraction (`FractionHeatLoadServed`
  / `FractionCoolLoadServed`) multiplies at runtime, and how a zone whose
  declared fractions do not cover the whole load is served.
- **Reference behavior:** OCHRE `HVAC.py:556-565` scales the RESULTS side
  only: `delivered_heat`, `electric_kw`, `fan_power`,
  `gas_therms_per_hour` each `*= self.space_fraction`, under the source's
  own note "reduce delivered heat (only for results) and power output
  based on space fraction / Note: sensible/latent gains to envelope are
  not updated". EnergyPlus allocates a zone's load across the systems
  that serve it (`ZoneEquipmentManager.cc:4833-4866`), and
  OpenStudio-HPXML builds that ordered `SequentialLoad` list
  (`hvac.rb:1414-1504`) after ranking the systems with
  `get_hpxml_hvac_systems` (`hvac.rb:5482`).
- **HARES behavior (since this fix):** the fraction is not a runtime
  multiplier. `SequentialHvacPlan` (`dwelling/sequential_hvac.rs`) is
  built at roster freeze: systems are grouped by `(zone, axis)`, the
  per-axis aggregate `F = sum(f_i)` is validated fail-closed above `1.01`,
  and the members are ordered by their HPXML source rank. Each member is
  asked for `s_i` of the remaining sensible load, where
  `s_0 = round5(1 - F)` is the virtual residual share and
  `s_i = round5((f_i / R).min(1.0))` with `R` the remaining declared
  fraction, and the virtual residual `s_0 * Q` is injected onto the
  dedicated `ThermalCategory::ResidualIdealHvac` when the real systems
  actually deliver and one sits on an energized, non-islanded bus. A
  cooling residual is split at the ideal coil's `10 C` supply air, so its
  latent share condenses against the zone humidity and writes the matching
  moisture mass flow to the humidity port; a heating residual remains
  sensible-only (D-060). A unit still delivers up to 100 percent of its own
  nameplate, so its meter and its served delivery stay one First Law at the
  service boundary (the property this entry originally recorded). A single
  full-fraction system bypasses the plan and keeps the legacy path bit for
  bit.
- **Justification:** a runtime `* sf` on the served delivery double-counts
  a fraction that OpenStudio-HPXML already applied once when it sized the
  nameplate to `f * Q_design` (`hvac_sizing.rb:1694-1711`): the old shape
  starved a `0.4` system to `0.16` of design load. EnergyPlus resolves
  the same problem with sequential allocation, so HARES follows that
  contract and leaves the declared fraction to the allocator and, on the
  legacy scalar path, the sizing pass.
- **Class:** (a). HARES follows the EnergyPlus / OpenStudio-HPXML
  sequential-allocation contract rather than OCHRE's results-only
  scaling.
- **Measured impact:** `fleet_same_offset_300s` (three `bldg0000002`
  homes, active Room AC cooling at `f = 0.4`) is re-captured; the exact
  movements against `fda3e7b7c` are in the numeric log under
  `docs/python.md`. The other eleven golden manifests and all 13 Rust
  OCHRE parity fixtures are bitwise identical.
- **Pinning tests:** `crates/hares-core/tests/hvac_load_fraction_assembly.rs`
  (the assembled source order, the `0.9999` cooling residual, the `1.01`
  aggregate boundary, the outage/island/unavailable suppression, the
  capacity spillover, the staged setpoints, and the checkpoint restore)
  and `crates/hares-core/tests/autosize_from_config.rs` (fraction-aware
  sizing through the real assembly path).

## D-036: The declared load fraction is consumed by the plan and legacy sizing, never re-applied at runtime

- **Quantity:** whether the furnace, boiler, baseboard, air conditioner,
  and heat pump classes share one convention for the declared HPXML load
  fraction.
- **Source:** the HPXML `FractionHeatLoadServed` / `FractionCoolLoadServed`
  element. The resolver reads it into `fraction_load_served` for the
  symmetric heating units or the axis key for heat pumps, and equipment
  init keeps it as the static `space_fraction` (absent means the whole
  load, `1.0`; validated fail-closed in `[0.0, 1.0]`). The value feeds the
  sequential plan and, on the legacy scalar path, the autosizing pass rather
  than the step's output scaling.
- **Reference behavior:** none to cite for the fuel units. OCHRE's
  furnace is a resistance element whose meter scales (`HVAC.py:556-565`,
  D-035) with the gains arriving unscaled; OCHRE's gas boiler is a stub.
  EnergyPlus and OpenStudio-HPXML apply the fraction through sequential
  allocation and sizing, not through a runtime multiplier.
- **HARES behavior (since this fix):** every HVAC class shares one runtime
  rule. The fraction is validated into the roster-frozen sequential plan;
  legacy single-zone autosizing also scales it into the design load, while
  simultaneous multi-zone autosizing retains the full raw zone load. No
  class multiplies its served delivery or meter by the fraction at runtime.
  For cooling, the served share is a
  signed net sensible demand inverted piecewise across the six DX classes
  and `IdealHvac` (D-061), and the Room AC's zero separate blower default is
  an initialization parameter rather than a fraction effect (D-062).
  `space_fraction <= 0.0` still fails closed to `OperatingMode::Standby`
  with zero draw and delivery. The earlier per-class split (symmetric
  heating units scaled delivery, the compressor classes scaled only the
  meter) is retired together with the unified scaling that replaced it.
- **Justification:** one fraction, consumed once, keeps the served
  delivery and the meter one First Law and removes the `f^2` starvation
  and the `1 / f` COP inflation the old shapes produced.
- **Class:** (d). Comparison-artifact: the entry exists because the
  references' scopes differ (OCHRE has no sequential allocator to compare
  against), and it now records that the unified HARES contract supersedes
  the earlier per-class split.
- **Measured impact:** the shipped single-system fixtures run at
  `f = 1.0`, where the two conventions coincided, so no single-system
  golden moved. The partial-fraction multi-system fixtures (for example
  `base-hvac-multiple.xml`, fractions 0.1 to 0.2) now deliver the stated
  share through the sequential cascade. The exact
  `fleet_same_offset_300s` movements are in the numeric log under
  `docs/python.md`.
- **Pinning tests:** the parity fixtures' fuel-unit end-use
  reconciliation, the per-class step tests in `furnace.rs`, `boiler.rs`,
  `baseboard.rs`, and the compressor classes' conservation sweeps, plus
  the assembled sequential-allocation tests in
  `crates/hares-core/tests/hvac_load_fraction_assembly.rs`.

## D-037: `EER2` folds to `EER` by the RESNET 301-2022 Addendum C ducting-aware table

- **Quantity:** the `EER` a stated `EER2` rating converts to for central
  air conditioners and heat-pump coolers, and whether the conversion
  depends on the equipment's ducting.
- **Reference behavior:** ANSI/RESNET/ICC 301-2022 Addendum C-2024
  Table 4.4.4.1(1) pairs each `EER2` test procedure with the equipment's
  ducting: the ducted split and packaged ratio is 0.95
  (`EER = EER2 / 0.95`) and the ductless ratio is 1.00
  (`EER = EER2 / 1.00`). OCHRE has no `EER2` behavior at all: its parser
  accepts `Percent`, `AFUE`, `EER`, `SEER` and `HSPF` and raises on any
  other units (`ochre/utils/hpxml.py:850-858`), so no parity contract
  constrains this conversion.
- **HARES behavior (since this fix):** canonicalization folds `EER2` onto
  `EER` by the ducting-aware factor (`hvac_rating.rs`
  `eer2_to_eer_factor`): divided by 0.95 when the equipment has ducts,
  passed through unchanged when ductless, with the fold recorded as
  `RatingConversion::ResnetRegression` provenance. This replaces an
  earlier undifferentiated `1 / 0.96` factor that averaged the split and
  packaged test variants and applied the result to ductless units too.
- **Justification:** class (b). The prior factor was an approximation
  ("the exact factor varies by equipment type ... which HPXML cannot
  distinguish") where the standard's own ducting-aware table exists, and
  it inflated a ductless unit's `EER` by about 4% with no test-procedure
  difference to justify it. HPXML does distinguish the case that matters
  here: ducted versus ductless distribution.
- **Measured impact:** a ducted 15.0 `EER2` unit converts to 15.79 `EER`
  (15.63 under the old factor); a ductless 15.0 `EER2` unit converts to
  15.00 (15.63 before). The converted value drives the analytical
  single-speed `EIR = 3.412141633 / EER`, so those units' rated compressor
  efficiencies moved accordingly.
- **Pinning tests:** `crates/hares-input/src/hvac_rating.rs`
  (`eer2_canonicalizes_by_ducting` fails when either arm reverts),
  `crates/hares-input/src/hpxml/resolve_hvac.rs`
  (`eer2_ducted_is_converted_to_eer_with_resnet_301_2022_factor`,
  `eer2_ductless_passes_through_unchanged`).

## D-038: `CSPF` is a native cooling rating converted from the ISO standard, not a regression

- **Quantity:** the cooling model of a unit rated only in the ISO 16358-1
  seasonal performance factor (`CSPF`): whether HARES accepts the rating,
  and what it converts to at one speed and at many.
- **Reference behavior:** none. OCHRE's parser rejects the units outright
  (`ochre/utils/hpxml.py:850-858`, "Unknown inputs for HVAC Cooling
  efficiency"), so a `CSPF`-only document has no OCHRE model and there is
  no OCHRE conversion to diverge from.
- **HARES behavior (since this change):** `AnnualCoolingEfficiency
  [Units="CSPF"]` parses on cooling channels only (heating and backup
  channels reject it). Speed inference follows the equipment class: a room
  air conditioner is one speed; a mini-split keeps its declared count or
  the four-speed default; a ducted central air conditioner or air-to-air
  heat pump rated only in `CSPF` fails closed without an explicit
  `<CompressorType>`. A fixed-speed air-cooled unit converts analytically
  by ISO 16358-1:2013 Clause 6.4 (`hares-physics` `hvac_ratings.rs`): the
  ratio `alpha` between `CSPF` and the rated 35 C `COP` is derived from
  the standard's own 15-bin T1 distribution (`alpha = 1.0619019842759088`,
  `EIR_35 = alpha / CSPF`), and the Clause 6.4.4 cycling coefficient
  `C_D = 0.25` reaches the runtime as the typed config's explicit
  `plf_cd` without touching the Winkler startup ramp. The conversion is
  scoped strictly to the standard's air-cooled coverage (ISO 5151,
  ISO 13253, ISO 15042): fixed-speed ground- and water-source heat pumps
  fail closed, since the air-side T1 bins and the air-cooled cycling
  coefficient do not describe their loops. A multi-speed `CSPF` unit
  resolves native `CSPF` rows from the loaded defaults first; otherwise
  only the 4-speed ductless `MSHP Cooler` bridges through the
  Park et al. (2020) Table B1 alternative linear fit
  (`SEER = 1.039 * CSPF - 0.088` Wh/Wh, `R^2 = 1.000`), gated on the
  paper's Table 4 market envelope ([4.10, 12.31] Wh/Wh) and reported with
  one consolidated warning naming the citation, the market-screening
  caveat, and the native-CSV override. Every other multi-speed `CSPF`
  configuration fails closed with a missing-rated-point error. The
  paper's primary sigmoid fit and its statistics belong to a different
  equation and are never attached to the linear arm.
- **Justification:** class (a). The reference declines the rating
  entirely; HARES accepts the metric the equipment classes in scope
  actually publish and converts it from the primary source (the ISO bin
  summation) rather than a fitted regression, and refuses the
  configurations no primary source covers instead of guessing. The one
  fitted bridge (Park et al. 2020) is scoped to the exact equipment class
  the study measured (ductless variable-speed mini-splits),
  envelope-checked, and warned.
- **Measured impact:** none on the parity corpus: no fixture rates a unit
  in `CSPF`, and OCHRE raises on the units before any model exists. The
  capability is new coverage, not a changed number on an existing path.
- **Pinning tests:** `crates/hares-physics/src/hvac_ratings.rs`
  (`t1_bin_hours_sum_to_the_reference_total`,
  `t1_load_numerator_is_the_exact_analytical_value`,
  `t1_energy_denominator_and_alpha_match_the_derivation`,
  `park_bridge_matches_table_b1`),
  `crates/hares-input/src/hpxml/resolve_hvac.rs`
  (`cspf_fixed_speed_room_ac_resolves_analytically_with_iso_plf_cd`,
  `cspf_fixed_speed_ducted_ac_and_heat_pump_coolers_resolve_analytically`,
  `cspf_ground_and_water_source_heat_pumps_fail_closed`,
  `cspf_four_speed_mini_split_bridges_park_inside_the_envelope`,
  `cspf_four_speed_mini_split_outside_the_envelope_fails_closed`,
  `cspf_two_speed_mini_split_without_native_rows_fails_closed`),
  `crates/hares-equipment/src/hvac/cooling_config.rs`
  (`explicit_plf_cd_overrides_the_derived_coefficient`),
  `crates/hares-input/tests/hvac_csv_tests.rs`
  (`native_cspf_rows_load_and_resolve_without_crossing_kinds`).

## D-039: The `Room AC.csv` `Single_1` flow-fraction EIR correction is excluded from the 1-speed path

- **Quantity:** whether a one-speed `Room AC` carries the shipped
  `Room AC.csv` `Single_1` `eir_ff` flow-fraction correction, whose value at
  flow fraction 1.0 is `1.1549`.
- **Reference behavior:** none. OCHRE's room air conditioner model does not
  read a flow-fraction EIR multiplier for a single-speed unit, so no parity
  contract constrains this correction.
- **HARES behavior (since this change):** the composition-time resolver's
  narrow single-speed path loads the `Single_1` `capacity_ft` and `eir_ft`
  polynomials only for a one-speed `Air Conditioner` and `Room AC`. It does
  not load `capacity_ff`, `eir_ff`, `plf_fplr`, or bounds for those units, so
  the legacy one-speed model is preserved. Loading the row's `eir_ff` would
  raise the unit's EIR by about 15.5% at rated flow, a change no reference
  model makes.
- **Justification:** class (b). The CSV's `eir_ff` column is a test-derived
  correction for a different modelling convention; the legacy HARES
  single-speed path never applied it, and applying it now would silently
  move every one-speed room air conditioner. The typed curve schema still
  accepts a caller-declared `eir_ff` when one is genuinely wanted.
- **Measured impact:** a one-speed `Room AC` resolves the same temperature
  curve pair as before, with no flow-fraction EIR multiplier, so its
  evaluated EIR is unchanged. The shipped CSV is unmodified.
- **Pinning tests:** `crates/hares-input/tests/dx_resolve.rs`
  (`room_ac_single_speed_emits_temperature_only_curves`),
  `crates/hares-input/tests/hpxml_parity.rs` (the 40-variant resolver audit,
  which asserts exactly one expected `eir_ff` normalization warning when the
  full `Room AC.csv` row is loaded directly), and the `MSHP_COOLING_DEFAULT_STAGE_RATIOS`
  fallback tests.

## D-040: A one-speed `ASHP Cooler` keeps its built-in curve pair, not the `Single_1` CSV row

- **Quantity:** the temperature curves a one-speed air-to-air heat-pump
  cooler evaluates through: the built-in `default_cooling_curve_pair(false)`
  pair, or the shipped `ASHP Cooler.csv` `Single_1` row.
- **Reference behavior:** none. The reference model resolves its one-speed
  heat-pump cooler curves from its own table; there is no OCHRE row to match
  bit-for-bit.
- **HARES behavior (since this change):** the narrow single-speed typed-curve
  loading applies to a one-speed `Air Conditioner` and `Room AC` only. A
  one-speed `ASHP Cooler` stays on `default_cooling_curve_pair(false)`, so its
  evaluated capacity and EIR are exactly the values every `frame_golden`
  manifest was baselined against. A one-speed mini-split cooler (`MSHP
  Cooler`) does borrow the `ASHP Cooler` `Single_1` family, because the
  mini-split path already selected that family before this change.
- **Justification:** class (b). The built-in pair is the continuity anchor
  for the golden corpus; routing a one-speed `ASHP Cooler` through the CSV row
  would re-baseline all 12 manifests for no physical improvement. The
  mini-split borrower is a distinct equipment class whose pre-existing
  fallback selection is preserved.
- **Measured impact:** none on the parity corpus: all 12 `frame_golden`
  manifests remain bit-identical under the default features and under
  `-F dst`, and `DefaultsDigest` is unchanged.
- **Pinning tests:** `frame_golden compare-all` (default and `-F dst`),
  `crates/hares-input/tests/dx_resolve.rs` (the one-speed `ASHP Cooler`
  resolution case), and `crates/hares-input/tests/hpxml_parity.rs`.

## D-041: Mechanical-ventilation recovery effectiveness is derived from the HVI/CSA C439 rated metrics, not read verbatim

- **Quantity:** the core sensible and latent effectiveness an HPXML HRV or
  ERV runs at: how the declared recovery ratings (`SRE`, `ASRE`, `TRE`,
  `ATRE`) and the rated fan power become the effectiveness the equipment
  applies per step and the envelope's ventilation balance consumes.
- **Reference behavior:** OpenStudio-HPXML `airflow.rb` applies the rated
  metrics verbatim as the heat exchanger's effectiveness and substitutes the
  total fan power into both airstreams; its v1.13.0 form also reverses the
  cooling-condition denominator's sign, which contradicts the same unit's
  `SRE`/`TRE` versus `ASRE`/`ATRE` ratings by up to 21.2 percentage points
  on the HVI-certified EV130 row (tracked upstream in
  OpenStudio-HPXML#1811). The pre-change HARES resolver was its own defect:
  it read `SRE`/`TRE` only and set the latent axis to
  `(TRE - SRE).max(0.0)`, which collapsed latent recovery to zero whenever
  `TRE <= SRE`. That includes the certified ERV rows used to validate this
  derivation, whose latent recovery was therefore discarded.
- **HARES behavior (since this change):** the rated metrics are apparent
  efficiencies measured with the fan's own power in the airstream, so HARES
  inverts them through the HVI Publication 920 / CAN-CSA C439 rating
  conditions (`hares-physics::ventilation::derive_hrv_erv_effectiveness`):
  the fan power splits evenly between the streams
  (`P_sup = P_exh = 0.5 * P_fan`), the sensible axis is derived at the
  heating rating condition, the total axis at the cooling rating condition
  with a cooling-magnitude denominator (`H = h_in - h_exh > 0`), and the
  latent axis follows from the consistent after-fan outlet station
  (`T_out = T_core + P_sup / (m_c * cp)`, `h_out = h_in - eps_T_app * H`,
  `W_out = W(T_out, h_out)`), so the outlet temperature and humidity ratio
  are one station pair. An omitted `<FanPower>` defaults to the
  ANSI/RESNET 301 `1.0 W/CFM`; a fan with no heat-recovery core
  (`<FanType>balanced</FanType>`) declares no recovery ratings and resolves
  to the zero-recovery `Balanced` ventilation type, never the HRV default.
- **Justification:** class (a). The reference's verbatim ratings are the
  simpler model, but they credit the fan's own power to each airstream in
  full and its v1.13.0 cooling denominator is sign-reversed; the deeper
  upstream reference (HVI Publication 920 / CAN-CSA C439) is the measurement
  standard the ratings themselves are certified under, and its inversion is
  what makes the rated numbers physically usable as core effectiveness. The
  latent axis's pre-change subtraction was class (b): a HARES defect that
  discarded latent recovery whenever the declared TRE did not exceed SRE.
- **Measured impact:** the inversion reproduces all 8 HVI-certified
  RenewAire lab rows across both rating forms (within 0.006 sensible and
  0.020 latent), with exact numeric oracles at `1e-12`; on a humid-climate
  dwelling the derived latent recovery lowers the air conditioner's latent
  cooling load about 7 percent against an equivalent-sensible-effectiveness
  HRV. All
  12 golden manifests remain bitwise identical (`CHECKPOINT_VERSION`
  unchanged). Exhaust-only and whole-house fan resolution is unchanged;
  supply-only and central fan integrated supply now resolve as coreless
  `SupplyFan` types with supply-side fan power, zero recovery, no bypass, and
  no defrost derating rather than passing through the unrecognized-type HRV
  fallback or classifying as exhaust fans.
- **Pinning tests:** `crates/hares-physics/src/ventilation.rs` (the numeric
  oracles, the RenewAire cross-form agreement, the fail-closed bounds),
  `crates/hares-input/tests/hpxml_parsing_tests.rs` (the per-metric rating
  rules and the balanced mapping), and
  `crates/hares-core/tests/ventilation_flow_envelope_coupling.rs` (the
  end-to-end latent-load comparison, the winter recovery with frost
  derating, and the balanced fan).

## D-042: HPXML resolves a combustion tankless water heater's bedroom-indexed standby parasitic, not the zero stub

- **Quantity:** the continuous electric standby draw of an HPXML-resolved
  non-electric instantaneous water heater, present whether or not the burner
  fires.
- **Reference behavior:** OpenStudio-HPXML's EnergyPlus path models no
  standby electric draw for an instantaneous water heater; its source
  carries the explicit comment `# FUTURE: These are always zero right now;
  develop smart defaults.` OCHRE instead assigns the bedroom-indexed
  ANSI/RESNET 301 on-time fractions as `5.0 + 60.0 * on_time_frac` W, with
  the fraction selected from `[0.0269, 0.0333, 0.0397, 0.0462, 0.0529]`
  for one through five bedrooms (`vendors/OCHRE/ochre/utils/hpxml.py`).
- **HARES behavior (since this change):** an HPXML-resolved non-electric
  instantaneous unit draws OCHRE's bedroom-indexed standby parasitic on its
  electrical port each step, whether or not the burner fires. An explicit
  `parasitic_power_w` (including `0.0`) overrides the default. Direct typed
  construction has no bedroom count and defaults an absent parasitic to
  `0.0 W`. An electric unit draws none, and a grid outage zeroes the draw
  with the unit's other electric parasitics.
- **Justification:** class (a). OpenStudio-HPXML's zero is an explicit
  placeholder its own source defers, not a measured standby draw; HARES
  follows OCHRE's bedroom-indexed ignition-controller draw, and the
  `parasitic_power_w` override keeps the zero stub reachable for a caller
  who wants it.
- **Measured impact:** the OCHRE three-bedroom sample resolves `7.382 W`;
  a five-bedroom home resolves `8.174 W` (`71.6 kWh/yr`). The draw adds no
  heat, so it moves electric energy only, and no `frame_golden` manifest
  uses an instantaneous water heater.
- **Pinning tests:** `crates/hares-input/src/hpxml/resolve_water_heater.rs`
  (`gas_tankless_parasitic_power_computed_from_hpxml_bedrooms`,
  `combustion_tankless_parasitic_power_covers_propane_and_oil`,
  `electric_tankless_parasitic_power_is_none`),
  `crates/hares-equipment/src/water_heater/tankless.rs`
  (`gas_parasitic_electric_draw_present_when_burner_firing`,
  `gas_parasitic_power_configurable`,
  `absent_combustion_parasitic_defaults_to_zero_for_typed_construction`), and
  `crates/hares-core/tests/tankless_wh_tempering.rs`
  (`standby_parasitic_power_override_reaches_the_assembled_unit`).

## D-043: A slab floor's ground coupling is the ISO 13370 reduced annual-harmonic model

- **Quantity:** the steady-state and periodic thermal conductance between a
  slab-on-grade or buried slab floor and the ground, and the equivalent
  ground depth that drives it.
- **Reference behavior:** OCHRE gives every foundation floor a
  geometry-independent material resistance (`Foundation Floor,
  Uninsulated`, `R_mat = 0.970132 m2*K/W`) and drives it from a DOE-2
  air-temperature correlation (D-018). OpenStudio-HPXML and EnergyPlus
  resolve a slab-on-grade through the ASHRAE 90.1 Table A6.3.1-1 F-factor
  perimeter method and a Kiva-style ground model. The pre-change HARES
  path was its own defect: it computed `r_slab = A / (F2 * P) -
  r_film_int` with the convection-only film `1 / 0.948 = 1.054852
  m2*K/W`, stealing `0.8907 m2*K/W` from every StarMesh slab whose
  radiation-plus-convection film is `0.1642 m2*K/W`; it applied the
  heating-season slab-on-grade `F2` unconditionally to buried Heated
  Basement and crawlspace slabs; it read the `12 in. horizontal` Table
  A6.3.1-1 row where the F-factor's own definition is the `24 in.
  vertical` row; and it drove every slab from the 0.5 m shallow ground
  node. Measured, a 7 ft Heated Basement slab (`~849 ft2`) resolved
  `99.30 W/K` (`U = 1.259 W/(m2*K)`); separately, a `1200 ft2`
  slab-on-grade reached `~1.76x` its ASHRAE F-factor nominal.
- **HARES behavior (since this change):** **Superseded in the live
  production path by D-069**, which couples HPXML slabs to a compact 2D
  Kiva domain; the ISO 13370 model and its `RValueSource::SlabIso13370`
  label remain the analytical oracle and the label for a slab boundary
  without a Kiva driver. In the former production assembly,
  `iso13370_slab_ground` (hares-physics::ground) resolves the floor's
  total conductance from
  ISO 13370:2017's reduced annual-harmonic method: the characteristic
  dimension `b_prime = A / (0.5 P)`, the floor build-up `r_f` (concrete
  plus carpet plus whole-slab insulation), the C0-continuous branch at
  `x = wall_thickness + lambda_g (R_si + r_f + R_se) + 0.5 z` against
  `b_prime`, Annex D edge insulation (declaring both exterior-horizontal
  and partial under-slab horizontal edge insulation fails closed), and the
  periodic conductance `h_pe` whose ratio to the steady conductance gives
  the equivalent Kusuda depth `z_eq = -delta ln(h_pe / h_ss)`. The
  dwelling assembly emits the massless ISO soil outside the real concrete
  capacitance (one capacitor for a concrete slab, none for a dirt
  crawlspace) so the soil thermal mass is never double-counted with
  `z_eq`; `z_eq` rides the existing zero-allocation ground-temperature
  cache as the boundary's foundation depth; the diagnostics report
  `R_total = R_fictitious + R_f + R_si` and `UA = A / R_total` under
  `RValueSource::SlabIso13370` while the StarMesh network keeps the
  convection-only interior film; production Kiva-coupled slabs report
  `RValueSource::KivaSlab` with their real layers. `f2_ashrae_90_1` carries the full ASHRAE
  90.1-2022 Table A6.3.1-1 API; the legacy scalar `f2_coefficient` is
  retained for backwards compatibility and delegates to the `24 in.
  vertical` row. A buried `FoundationWall`'s own ISO `U_bw`, flux-weighted
  depth and above-grade strip have since landed; see D-048.
- **Justification:** class (a) with a class (b) component. The reference's
  geometry-independent material R is simpler and consistent with OCHRE's
  controls-first design goal; HARES follows the deeper upstream standard,
  ISO 13370:2017, whose reduced annual-harmonic method is the analytical
  basis EnergyPlus's Kiva model also rests on and which ASHRAE 90.1 itself
  points to for slab-on-grade. The pre-change path's film subtraction,
  unconditional F2 and wrong Table row were HARES defects.
- **Measured impact:** the 24 h OCHRE parity heating draw falls from HARES
  34.677 to 33.477 kWh against OCHRE's unmoved 30.997 kWh (the difference
  moves from +11.9% to +8.0%); the thermal trace's 48 h heating falls
  39.211 to 31.081 kWh and its temperature divergence grows (worst 6 h
  1.892 to 2.199 C, overnight worst 0.784 to 1.001 C), because OCHRE's
  floor model and the ISO 13370 floor respond differently. Ten of the
  twelve golden manifests are re-captured; the full-year hourly fixture's
  heating falls 10585.44 to 7885.91 kWh and its cooling 607.80 to 553.54
  kWh, the DST full-year's heating 12462.73 to 9747.34 kWh and cooling
  473.67 to 390.43 kWh, and the consumer shape's heating 1664.37 to
  1522.96 kWh with cooling 4082.49 to 3827.38 kWh. `resstock_2025_fleet`
  compares bitwise identical: its slab-bearing building finishes degraded
  on an unrelated attic warning, and a warned home enters no cell of the
  fleet aggregate. `fleet_same_offset_300s` is bitwise identical: its
  building carries no slab and no ground-coupled wall.
- **Pinning tests:** `crates/hares-physics` (the ISO 13370 analytical
  oracles and the Table A6.3.1-1 rows), `crates/hares-core/tests/
  envelope_assembly_r.rs` and `resolved_model.rs` (the concrete/dirt
  assembly and the live `Kiva 2D slab` read-back; `SlabIso13370` remains
  only for a slab boundary without a Kiva driver), `crates/hares-envelope/src/
  boundary_rc.rs` and `tests/structural_envelope_oracle.rs` (the dirt-floor
  radiative participation and controlled-DC StarMesh conductance),
  `frame_golden compare-all` (default and `-F dst`), and the OCHRE parity
  suite (`tests/python/test_ochre_parity.py`,
  `tests/python/test_thermal_trace.py`).

## D-044: HARES honors HPXML `<DSTObserved>` civil-clock schedule shifting; OCHRE keeps schedules on standard time

- **Quantity:** the civil-clock rule that addresses synthetic annual
  schedules, HPXML `DailyProfile` thermostats, time windows, monthly
  schedule multipliers, time-of-day actors, battery management, EV
  charging, and the water-heater draw tracker: whether the run reads those
  consumers through local daylight-saving civil time or through local
  standard time.
- **Reference behavior:** vendored OCHRE never reads
  `<DSTObserved>` from the HPXML file. Its building schedule keeps the
  weather file's fixed standard-time UTC offset unless a caller passes a
  `time_zone` argument, and its own schedule assembly
  (`vendors/OCHRE/ochre/utils/schedule.py`) maps rows through that fixed
  offset, so a DST-observing home's setpoints, appliance draws and EV
  charging stay on standard-time wall-clock addresses all year.
- **HARES behavior (since daylight saving became unconditional):** daylight saving is compiled in
  unconditionally and resolved by precedence: an explicit
  `civil_timezone` supplies its IANA rule; `daylight_saving = "off"`
  forces standard time whatever the files declare; otherwise a home
  declaring `<DSTObserved>true</DSTObserved>` reads its civil-clock
  consumers through a fixed-date window taken from the HPXML extension
  dates, else a numeric EPW window, else the US default (`3/12` to
  `11/5`), and every other home runs on standard time. Solar position,
  irradiance, weather rows, water mains temperature, report timestamps
  and the RL clock stay on standard time either way; only schedule
  consumers shift, by one hour inside the window.
- **Justification:** class (a). EnergyPlus applies the weather file's
  daylight-saving period to schedule-driven loads
  (`ScheduleManager.cc:2888-2915`) and OpenStudio-HPXML writes
  `<DSTObserved>` and its extension dates into every home it produces,
  so the deeper upstream references treat the declaration as binding.
  OCHRE's fixed-offset default is consistent with its
  controls-first design goal, and its behavior is recovered exactly by
  `daylight_saving = "off"` (or a home that declares
  `<DSTObserved>false</DSTObserved>`), which is what the OCHRE parity
  suites and oracle tests run under.
- **Measured impact:** the five golden manifests whose runs cross a
  daylight-saving window move and are re-captured:
  `consumer_shape_900s`, `full_year_hourly`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season` and
  `full_year_900s_dst`. The other seven compare bitwise identical.
- **Pinning tests:** `crates/hares-core/tests/timezone_weather_regressions.rs`
  (the EnergyPlus `FixedDateWindow` transition-hour tests and the
  standard-time invariance of solar, weather and mains),
  `crates/hares-core/tests/forcing_table.rs` (dwellings with different
  daylight-saving rules share one forcing table), and the end-to-end
  `Dwelling` shift tests in
  `crates/hares-core/tests/timezone_weather_regressions.rs`.

## D-045: HPXML window overhangs shade the plane-of-array irradiance and the window sky view; OCHRE models no overhangs

- **Quantity:** the beam and sky-dome shortwave irradiance a
  vertical window receives, and its exterior longwave sky view, when its
  HPXML `<Overhangs>` declares a depth and window-top offset: whether the
  simulation applies the geometric shading of an overhead eave or porch
  roof, or treats every window as an unshaded plane.
- **Reference behavior:** vendored OCHRE has no overhang model. Its
  envelope reads the window's plane-of-array beam and diffuse irradiance
  and its sky view factor from the surface geometry alone, so a window
  with a 2 ft eave or a 10 ft porch roof receives exactly the irradiance
  of a flush facade, and its exterior longwave exchange sees the full
  vertical-wall sky view.
- **HARES behavior:** HPXML `<Overhangs>` on a vertical window resolves
  to an `OverhangGeometry` and shades the window end to end. The beam
  sunlit fraction is the exact 2D infinite-width ASHRAE HoF Ch. 15
  profile-angle projection and the sky-dome factor is the rationalized
  Hottel crossed-strings ratio
  `(h_top + h_bot) / (hypot(D, h_top) + hypot(D, h_bot))`, with the
  horizon band at `1.0` and the ground reflection and angle-of-incidence
  and glazing IAM unchanged. The shading is composed in the single
  hoisted `PerezStepSky` / `PrecomputedOrientation` pass that
  `EnvironmentManager` and the standalone autosizing entry point share,
  and the window-only exterior longwave sky coefficient scales by the
  same sky-dome factor while the opaque terms stay untouched. The
  geometry is parsed once with fail-closed distance checks, zero-depth
  overhangs normalize to no shading with no warning. Overhangs with
  invalid depths or no window distances, and skylights, degrade to no
  shading with one structured warning, and an active overhang suppresses an
  `<ExteriorShading>` of `"external overhangs"` or `"awnings"` to avoid
  removing the same shade twice.
- **Justification:** class (a). OpenStudio-HPXML writes `<Overhangs>`
  into the homes it produces and its translator passes them to the
  OpenStudio SDK, and EnergyPlus shades the window shortwave and longwave
  paths geometrically (`SolarShading.cc`, `WindowManager.cc`), so the
  deeper upstream references treat the declaration as binding. OCHRE's
  omission is consistent with its controls-first, lightweight envelope
  design goal. The exact 2D infinite-width model is chosen over the
  OpenStudio `addOverhang(D, h_top)` heuristic because the HPXML contract
  declares no window width: the exact model matches a real 10 m
  continuous roof eave to `0.0%` to `0.2%` annually, while
  `addOverhang`'s `W + 2 h_top` lateral extensions fabricate an 18 ft
  eave on a first-floor window with a 9 ft head, collapse to zero
  extension at a flush head (`+12.2%` annual, `+32.6%` summer), and turn
  10 ft porch roofs into narrow strips (`+19.7%` to `+39.1%`, with a
  `+93%` sky-dome bias on one window).
- **Measured impact:** the shading removes summer beam and dome solar, so
  each metrics-bearing overhung golden home's window transmitted solar
  falls, its cooling load falls or stays zero, and its heating load rises
  as the zone loses passive solar. All eleven overhung manifests are re-captured;
  `der_pv_battery_900s` (no `<Overhangs>`) stays bitwise identical to
  `4f50ea18d` (SHA-256
  `1f2bc82d6de82a20a439c68c188219b32fcdee8aef84bb0c88726bea761ac4bf`).
  Representative movements against `4f50ea18d`: `consumer_shape_900s`
  window solar `3162.75` to `2594.27 kWh` (`-18.0%`), cooling `3822.55` to
  `3497.48 kWh` (`-8.5%`), heating `1529.00` to `1611.42 kWh` (`+5.4%`),
  gross consumption `12350.77` to `12234.21 kWh`; `full_year_hourly` window
  solar `1492.07` to `1347.02 kWh` (`-9.7%`), cooling `548.93` to `492.93
  kWh` (`-10.2%`), heating `7921.04` to `8003.63 kWh` (`+1.0%`); the DST
  full-year window solar `1493.27` to `1345.83 kWh` (`-9.9%`) with cooling
  `405.39` to `352.44 kWh` (`-13.1%`) and heating `9948.01` to `10049.83
  kWh` (`+1.0%`); `fleet_mixed_offset`'s three homes
  each lose `6%` to `9%` of window solar and gain `0.7%` to `2.8%` of
  heating; `resstock_2025_fleet` (metrics empty) moves only its fleet
  `aggregate` digest. The OCHRE comparison suites move with the
  divergence and stay inside their bands (all 13 parity fixtures pass on
  `4f50ea18d`; the detailed before/after table below was measured against
  baseline commit `81157bc82` with `cargo nextest run -p hares-core
  -F observe --test parity --test freefloat_oracle --test
  conditioned_oracle` and `tests/python/test_ochre_parity.py`'s HARES
  simulation helpers, where the OCHRE side of every pair is the vendor's
  own and unmoved):

  - Rust `tests/parity` (12 complete fixtures, 48 checks): the HVAC and
    total-site relative deviations move by at most `0.052` and `0.046`
    percentage points on eleven fixtures and by `7.07` and `0.45` points
    on `resstock_bldg0112631_24h` (HVAC `11.479` to `4.413 %`, total site
    `2.607` to `2.155 %`), the conditioned zone-temperature MAE moves by
    at most `0.005 C`, and the peak HVAC power is unchanged on every
    fixture. Representative pairs:
    `cz2a_gas_furnace_ac_res_wh` HVAC `3.642` to `3.693 %`,
    `cz5a_minisplit_gas_wh` HVAC `4.453` to `4.501 %`,
    `cz6b_resistance_res_wh` HVAC `21.969` to `22.011 %` and total site
    `20.801` to `20.840 %`, and `resstock_bldg0112631_24h` zone MAE
    `0.287` to `0.283 C`.
  - Python `test_ochre_parity.py`: the 1 h window is bit-identical (every
    compared column unchanged, the one-hour cooling of `0.025 kWh`
    included); over 24 h the shading raises HVAC heating `23.5991` to
    `23.9817 kWh` (`+1.6 %`) and total `45.9565` to `46.3392 kWh`
    (`+0.8 %`) while cooling and every non-HVAC end use are unchanged.
  - Free-float oracle (3 scenarios): HARES window-solar means fall from
    `190.29` to `160.62 W` (spring 72 h, deviation `+0.3 %` to
    `+15.8 %`), `206.45` to `183.63 W` (summer 48 h, `+1.0 %` to
    `+12.0 %`), and `145.94` to `142.16 W` (winter 48 h, `+0.8 %` to
    `+3.3 %`); the indoor MAE moves by at most `0.16 C` (summer `1.496`
    to `1.401 C`), the attic MAE by at most `0.001 C`, and the opaque
    solar-plus-LWR means by at most `2.3 W`. The three solar-override
    runs keep the external POA override authoritative (their window
    shortwave is unchanged) while the window-only exterior longwave still
    shades, so the unshaded baseline now shades and the
    baseline-to-override indoor MAE gaps widen (spring `+0.580` to
    `+0.741 C`, summer `+0.317` to `+0.423 C`, winter `+0.175` to
    `+0.186 C`).
  - Conditioned oracle (3 scenarios, ideal and dynamic): the heating and
    cooling load means move as the shading removes passive solar: ideal
    spring heating `1084.82` to `1123.18 W`, ideal summer cooling `349.48`
    to `328.30 W`, ideal winter heating `2080.11` to `2082.74 W`, dynamic
    spring heating `1057.69` to `1095.72 W`, dynamic summer cooling
    `335.4` to `316.4 W`, and dynamic winter heating `2018.77` to
    `2021.26 W`; the indoor MAE moves by at most `0.02 C` and
    the attic MAE by at most `0.012 C`.

  The OCHRE 48 h thermal trace moves with the divergence and its
  records are re-measured: window-solar mean ratio `0.9885` to `0.7393`,
  worst sampled step error `9.2%` to `39.1%`, HARES 48 h heating `21.5018`
  to `22.5923 kWh`, the worst-6 h zone divergence `2.1993` to `2.1805 C`,
  the 48 h mean `0.4161` to `0.4107 C`, and the overnight worst zone
  divergence `1.0007` to `1.0323 C` and the overnight mean `0.4127` to
  `0.4124 C` (the OCHRE side is the vendor's own and unmoved).
- **Pinning tests:** `crates/hares-physics/src/solar.rs` (the exact
  `f_beam` and Hottel `R_dome` analytical oracles and the shaded
  Perez/isotropic composition),
  `crates/hares-input/src/hpxml/building.rs` (the reconciled `<Overhangs>`
  parse matrix, the fail-closed distance errors, and the
  `<ExteriorShading>` deduplication),
  `crates/hares-core/tests/surface_irradiance.rs` (orientation
  deduplication and non-aliasing, the standalone and on-the-fly shaded
  POA bit-identity, and the solar-override bypass),
  `crates/hares-envelope` (window-only longwave scaling, the `SHGC - tau`
  closure, and both cooling design-day autosizing loops),
  `crates/hares-core/tests/resolved_model.rs` and
  `tests/python/test_resolved_model.py` (the overhang read-back),
  `frame_golden compare-all` (default and `-F dst`), and the OCHRE
  `tests/parity`, free-float and conditioned oracle suites.

## D-046: The dehumidifier `IEF` rating converts through the OpenStudio-HPXML composite-rating approximation

- **Quantity:** how an HPXML `IntegratedEnergyFactor` rating becomes the AHAM
  80 F energy factor and rated capacity the runtime steps on, and what the
  off-cycle parasitic draw is.
- **Reference behavior:** vendored OCHRE does not model dehumidifiers at all
  (`ochre/utils/hpxml.py` carries a `TODO: add dehumidifier`), so there is no
  OCHRE conversion to diverge from. The deeper upstream reference is
  OpenStudio-HPXML `apply_dehumidifiers` / `convert_dehumidifier_ief_to_ef`
  (`hvac.rb`), which divides the IEF and the capacity by the raw Winkler curve
  value at the 10 CFR 430 Appendix X1 test condition (65 F portable, 73 F
  whole-home, 60 % RH).
- **HARES behavior (since IEF conversion):** an `integrated_energy_factor`-only
  rating is converted with the same raw Winkler curves, so a step at the test
  condition recovers the stated capacity and IEF. The product class comes from
  the new `dehumidifier_type` config field, populated by the canonical
  `BuildingDetails/Appliances/Dehumidifier/Type` element; an IEF-only rating
  with no product class fails closed at both config validation and HPXML
  resolution. An explicit `energy_factor` takes precedence. The off-cycle
  parasitic draw is never inferred from IEF; a unit whose composite IEF folds in
  a parasitic component keeps the config's explicit `off_cycle_parasitic_load_w`
  (or zero). A `<Dehumidifier>` under `Systems/HVAC` is rejected, since HPXML 4.x
  places the element under `BuildingDetails/Appliances`.
- **Justification:** class (a). The reference declines the equipment class
  entirely; HARES accepts the rating the class publishes and converts it from
  the primary source (OpenStudio-HPXML, which follows 10 CFR 430 Appendix X1)
  rather than a fitted regression. The composite-rating approximation is the
  reference's own treatment: the IEF is a single-condition composite and the
  curves carry no parasitic term, so no parasitic can be recovered from it.
- **Measured impact:** none on the parity corpus: no fixture carries an
  IEF-only dehumidifier, and OCHRE skips the element without creating a model.
  The capability is new coverage, not a changed number on an existing path.
- **Pinning tests:** `crates/hares-equipment/src/hvac/dehumidifier.rs`
  (`portable_ief_converts_to_aham_rated_values_and_round_trips`,
  `whole_home_ief_converts_to_aham_rated_values_and_round_trips`,
  `ief_without_capacity_keeps_the_default_rated_capacity`,
  `ief_without_type_fails_closed`),
  `crates/hares-equipment/src/hvac/cooling_config.rs`
  (`dehumidifier_ief_without_type_is_rejected`,
  `dehumidifier_type_serializes_as_kebab_case`),
  `crates/hares-input/tests/hpxml_defaults_regressions.rs`
  (`hpxml_portable_ief_dehumidifier_converts_and_steps_end_to_end`,
  `hpxml_whole_home_ief_dehumidifier_converts_and_steps_end_to_end`,
  `hpxml_explicit_ef_dehumidifier_without_type_steps_end_to_end`,
  `hpxml_ief_without_type_fails_resolution`,
  `hpxml_invalid_or_empty_dehumidifier_type_fails_resolution`,
  `hpxml_systems_hvac_dehumidifier_fails_resolution`).

## D-047: The automatic-comfort natural-ventilation gate uses a fixed configured base temperature, not the setpoint midpoint

- **Quantity:** the base temperature the `automatic_comfort`
  natural-ventilation comfort gate requires the zone to exceed:
  a fixed validated configuration field versus a value derived from the
  scheduled thermostat setpoints.
- **Reference behavior:** OCHRE derives the base from the thermostat
  whenever both scheduled setpoints exist
  (`Envelope.py:1228-1230`,
  `t_base = (self.heating_setpoint + self.cooling_setpoint) / 2`),
  falling back to the fixed `_T_BASE_C = 73 °F` only when a setpoint
  is missing (`Envelope.py:611-612`). Its ventilation gate therefore
  tracks the scheduled setpoints, and shifts when demand response or a
  schedule moves them.
- **HARES behavior:** `t_base_c` is an explicit validated
  configuration field defaulting to `22.778 °C` (73 °F, OCHRE's
  own fallback constant), independent of the thermostat setpoints.
  The `scheduled` and `forced_open` modes reject it and bypass the
  comfort gate entirely; `no_vent` disables ventilation outright.
- **Justification:** class (c). The AFN foundation's comfort gate is a
  pure function of validated configuration, weather, and the step's
  stateless schedule row, so the ventilation policy never moves when a
  demand-response event or a schedule change shifts the setpoints, and
  the gate cannot become stale across the step pipeline's control
  passes: the non-committing preview and the committing
  `update_control` resolve the same base because neither derives it
  from evolving thermostat state. For fixed setpoints, a caller can
  recover OCHRE's midpoint by computing it in the configuration (the
  Python surface accepts any finite `t_base_c`). HARES does not track
  later setpoint-schedule or demand-response changes into that fixed
  field. The fixed default is OCHRE's own fallback constant, so
  setpoint-free homes agree by construction.
- **Measured impact:** a home whose scheduled setpoint midpoint
  differs from 22.778 °C gates differently: heating 22.0 °C and
  cooling 25.0 °C give a 23.5 °C OCHRE base, so OCHRE suppresses
  ventilation in the 22.778 °C to 23.5 °C band where HARES allows it.
  No golden manifest moves from this ledger entry: the fixed base is
  the standing behavior the manifests already pin (the re-captures
  recorded in `docs/python.md` attribute their own interlock and
  diagnostic-closure movements).
- **Pinning tests:** `crates/hares-input/src/natural_ventilation.rs`
  (the mode-dependent defaults: `t_base_c` defaulting to
  `22.778`, rejected outside `automatic_comfort`) and
  `crates/hares-envelope/src/thermal_solver/infiltration.rs` (the
  comfort gate closing at the fixed base against a 22.778 °C
  fixture).

## D-048: A buried foundation wall's ground coupling is the ISO 13370 steady-state and whole-basement periodic model

- **Quantity:** the steady-state and periodic conductance between a
  below-grade foundation wall and the ground, and the above-grade strip the
  legacy path dropped.
- **Reference behavior:** OCHRE routes every ground-coupled wall through its
  static construction table: a `Soil-12in` layer that carries a real
  `235.143 kJ/(m^2*K)` capacitor plus `FBaseWall-FicR` / `UFBaseWall-FicR`
  fictitious ground resistance, and it scales the whole wall by
  `depth_below_grade / height`, dropping the above-grade strip. The
  pre-change HARES path inherited that table and additionally scaled every
  `FoundationWall` without checking the ground adjacency, so it also shrank
  non-ground interzonal walls and left basement windows and doors attached
  to a ground boundary, where the natural-ventilation opening builder drops
  them.
- **HARES behavior (since this change):** **Superseded in the live
  production path by D-069**, which couples HPXML below-grade foundation
  walls to a compact 2D Kiva domain; the ISO wall model and its
  `RValueSource::FoundationWallIso13370` label remain the analytical oracle
  and the label for a wall boundary without a Kiva driver. In the former
  production assembly, the HPXML parser resolves each
  `<FoundationWall>` into a typed pure-SI construction (all eight
  OpenStudio-HPXML v1.12.0 `<Type>` structures, the interior finish, and the
  exterior/interior insulation intervals intersected with the strip), splits
  only a ground-coupled wall into a below-grade boundary and an outdoor
  above-grade sibling, preserves the exposed net opaque area after the
  connected slab's perimeter apportionment, subtracts
  attached windows and doors from the above-grade strip first, and
  reattaches the apertures to the sibling. `iso13370_foundation_wall_steady_state`
  forms `U_bw` with `R_si_wall = 0.13 m^2*K/W`, `d_eff = min(d_t, d_w)`, and
  a massless `R_fictitious = 1 / U_bw - R_si_wall - R_wall` with no separate
  exterior film. Each member's own burial depth drives its steady-state
  `U_bw`; `iso13370_foundation_wall_group_periodic` computes the Annex H
  periodic term once per connected slab/basement group from the resolved
  slab depth and distributes it by steady-state conductance, so a multi-wall
  basement does not receive one perimeter term per wall. The dwelling reports the wall
  under `RValueSource::FoundationWallIso13370` and excludes the below-grade
  strip from `EnvelopeScales`; production Kiva-coupled walls report
  `RValueSource::KivaFoundationWall` with their real layers.
- **Justification:** class (a) with a class (b) component. OCHRE's static
  soil table is simpler and consistent with its controls-first design goal;
  HARES follows ISO 13370:2017, the standard ASHRAE 90.1 and EnergyPlus
  Kiva rest on, and the pre-change path's dropped above-grade strip,
  unguarded non-ground scaling, and detached apertures were HARES defects.
- **Measured impact:** nine of the eleven default golden manifests
  re-capture against `55c902333` and the DST `full_year_900s_dst`
  re-captures. The ground-coupled walls exchange less heat, so the winter
  heating draw falls and the summer cooling draw rises toward the physical
  value: `full_year_hourly` heating `8001.56` to `7955.35 kWh` and cooling
  `549.62` to `566.28 kWh` (`opaque_conduction_kwh` `-4222.79` to
  `-3113.38 kWh`); `consumer_shape_900s` heating `1470.77` to
  `1431.60 kWh` and cooling `4469.10` to `4506.13 kWh`;
  `full_year_900s_dst` heating `10034.29` to `9984.69 kWh` and cooling
  `363.45` to `384.70 kWh`; `economizer_shoulder_season` heating `222.31`
  to `219.53 kWh`; `month_boundary_billing_3600s` heating `652.02` to
  `648.93 kWh`; `weather_wrap_900s` heating `283.60` to `282.72 kWh`; and
  `leap_year_february_900s` heating `192.60` to `191.97 kWh`. The short
  `der_pv_battery_900s` window now delivers `2.39 kWh` of cooling where
  the base delivered `0.00 kWh` (its cooling COP and seasonal EER move
  from null to `2.5315` and `8.6380`), `der_pv_battery_ev_900s` heating
  `8.01` to `7.94 kWh` and cooling `17.81` to `18.59 kWh`, and
  `fleet_mixed_offset` home 1 heating `70.75` to `69.18 kWh` and home 2
  heating `50.24` to `45.99 kWh`. `fleet_same_offset_300s` (a building
  with neither a slab nor a ground-coupled wall) and `resstock_2025_fleet`
  (three crawlspace homes with no conditioned slab) stay bitwise
  identical. The OCHRE parity corpus holds at 63 passed and 6 declared
  xfails, unchanged from the pre-change baseline; no global tolerance was
  widened and the remaining residuals stay on the existing two-sided
  divergence entries.
- **Pinning tests:** `crates/hares-physics/tests/ground_slab.rs` (the ISO
  wall steady-state shallow/deep and R-10 oracles, the `d_eff` branch, the
  single-perimeter multi-wall group, and group additivity with
  `iso13370_slab_ground`), `crates/hares-input/src/hpxml/building.rs` (the
  ground-only split, net-area conservation, the walkout and full-burial
  limits, the fail-closed subsurface-without-host case, aperture
  reattachment, non-ground preservation, and the sibling-ID collision),
  `crates/hares-input/src/hpxml/foundation_wall_thermal.rs` (the eight
  structure types, the assembly-R strip, and the insulation interval
  intersection), `crates/hares-core/tests/envelope_assembly_r.rs`
  (`slab_resolves_through_kiva_ground_model`,
  `ground_foundation_wall_resolves_through_kiva_ground_model`,
  `unrelated_conditioned_slab_does_not_change_the_basement_ground_model`,
  and `foundation_groups_assemble_kiva_domains`),
  `crates/hares-core/src/dwelling/envelope_lut.rs`
  (`connected_walls_keep_their_own_material_layers`),
  `frame_golden compare-all` (default and `-F dst`), and the OCHRE parity
  suite.

## D-049: The StarMesh surface injection is exact and interior convection is a conservative projection

- **Quantity:** how a slab's absorbed solar and radiant gain reach the
  reduced zone network, and the interior convection on a floor warmer than
  the zone air.
- **Reference behavior:** OCHRE's slab is a two-path convection/conduction
  divider that omits the surface-to-star radiation path, and it freezes the
  interior floor convection at the winter downward `0.948 W/(m^2*K)` film
  regardless of the surface-air sign. The pre-change HARES path inherited
  both; its exact StarMesh surface node carries a surface-to-star
  radiative conductance `G_rad = h_rad(e) * A` (about `5.143 * A` at the
  default 0.9 emissivity) that the divider ignored, and its upward floor
  convection never engaged.
- **HARES behavior (original slab projection):** an eligible
  `BoundaryType::Slab` surface with interior wiring in StarMesh mode receives the exact
  Schur/Norton injection of its floating surface node
  (`BuildingRC::surface_schur_maps`): one `G_FF` LU factorization per
  component and one solve per mapped surface at assembly yield
  `W_I`, `M_FE`, and the Thevenin terms, the slab's existing input column is
  filled with `W_I[:, s] / C_i`, and its interior radiant fraction is one so
  the solar and radiant ports deposit once. The zone-air balance accounting
  includes every input column with a nonzero `B_d` row, so the direct Norton
  surface columns add no spurious `zone_air_balance_residual_w`. The
  inside-face floor heat-gain diagnostic uses the same corrected Schur
  surface, so it includes the projected transfer. When the reconstructed
  surface temperature (including the `R_th_ss Q_s` lift) exceeds the zone
  air, a conservative backward-Euler TARP upward projection (`h_up = c_up
  dT^(1/3)`, `c_up = 9.482 / (7.238 - |cos(tilt)|)`) transfers equal and
  opposite watts between the surface and zone-air columns, contracting the
  surface-air difference. The static film, the ZOH/LU reuse, and winter
  stratification are untouched; `ScriptF`, every non-slab surface, dirt and
  unconditioned slabs, and the synthetic BESTEST `Floor` boundaries keep the
  established divider. Design-day window solar follows the same prepared
  interior distribution, and design-day sizing applies the projection and
  ideal-capacity fold against a scratch solver. The current implementation
  generalizes that projection to every conditioned interior RC surface and
  both signs of `delta_h` through the unified two-sided StarMesh TARP decision
  recorded in `docs/PHYSICS_DECISIONS.md`. The default `accurate` profile
  generalizes the exact Schur/Norton injection to every eligible conditioned
  interior RC surface and both adjacent indoor partition faces; the
  provisional `fast` profile keeps slab-only primary-interior Schur/Norton
  injection and the base-style two-path divider and omits outer partition-face
  maps (see D-072). Neither profile runs the retired slab floor-buoyancy
  projection, so Fast makes no pre-exact bitwise compatibility promise on slab
  homes.
- **Justification:** class (b) with a class (a) component. The omitted
  radiation path and the never-engaged upward convection were HARES defects;
  the deeper upstream reference is EnergyPlus's full surface convection
  correlation, and the exact reduced-network injection is the algebra the
  StarMesh assembly already implies.
- **Measured impact:** the exact slab injection and upward buoyancy move the
  slab-bearing manifests with the same re-capture set as D-048. The
  under-slab insulation ordering alone is steady-state neutral, so the
  slab-side contribution comes from the surface injection and sunlit-floor
  convection; the manifest totals also include D-048's wall changes. The
  BESTEST drift baselines are unchanged (their synthetic `Floor` boundaries
  are not slab surfaces), and `fleet_same_offset_300s` stays bitwise
  identical.
- **Pinning tests:** `crates/hares-core/src/dwelling/envelope_lut.rs`
  (`whole_slab_insulation_sits_outside_the_concrete_capacitor`),
  `crates/hares-envelope/src/boundary_rc.rs` and `rc_network.rs` (the Schur
  map KCL, `sum(W_I) + sum(W_E) = 1`, and isolated-star handling),
  `crates/hares-core/src/dwelling/solver_builder.rs`
  (`star_mesh_slab_wires_exact_schur_injection_and_interior_convection`,
  `two_conditioned_slabs_carry_cross_surface_coupling`,
  `exact_schur_and_interior_convection_cover_conditioned_rc_surfaces`),
  `crates/hares-envelope/tests/thermal_pathway_physics.rs` (the First-Law
  identity, warm/cold regimes, `floor_heat_gain_includes_the_projected_upward_flux`,
  and `cooling_design_day_applies_solar_driven_floor_buoyancy`),
  `crates/hares-core/tests/whole_step_allocation.rs`
  (zero hot-loop allocation), and `frame_golden compare-all` (default and
  `-F dst`).

## D-050: Conditioned attic and garage locations and declarations merge into the conditioned space

- **Quantity:** how HPXML conditioned attic and conditioned garage locations
  classify, how attic and garage declarations' `<Conditioned>` flags are read
  and merged, and how those locations feed the heat pump water heater wall
  share, the infiltration geometry, appliance sites and garage lighting's zone
  assignment.
- **Reference behavior:** OpenStudio-HPXML v1.12.0 merges conditioned
  foundation locations into the one conditioned space
  (`conditioned_locations`, hpxml.rb:12311-12316; `get_space_from_location`,
  geometry.rb:1704-1716), and reads an attic's vented state `<Vented>` first
  (hpxml.rb:3515-3522), so an attic with `<Conditioned>true</Conditioned>`
  and no `<Vented>` is conditioned space and builds no attic zone. HPXML v4
  also permits `attic - conditioned` and `garage - conditioned` adjacency
  labels and `<GarageType><Conditioned>`; HARES aligns those raw labels and
  the garage declaration with the same conditioned zone as a consistency
  extension. OCHRE keeps a finished basement a separate, unheated Foundation
  zone (hpxml.py:673-684).
- **HARES behavior (since this change):** `parse_zone_label` checks the
  conditioned spellings (excluding `unconditioned`, `non-conditioned` and
  `not conditioned`) before the attic, garage, foundation, basement and crawl
  tests, so a conditioned attic or garage location is `ZoneType::Conditioned`.
  `build_zone_map` reads both `<Vented>` and `<Conditioned>` unconditionally
  (a malformed boolean fails the parse) and, following `<Vented>` first,
  skips the attic zone when `<Vented>` is absent and `<Conditioned>` is true;
  a conditioned attic therefore neither builds a phantom unconditioned attic
  zone nor poisons a sibling attic's `Vented` flag. It also reads
  `<GarageType><Conditioned>` through `xs_boolean` and skips the separate
  garage zone when that flag is true. `is_living_space_label`
  is the exact allowlist `living space`, `conditioned space`, `conditioned`,
  so the heat pump water heater's interior-wall share stays `0.5` only in the
  living zone and `0.0` in a conditioned attic, garage, basement or
  crawlspace. `infiltration_geometry::canonical` normalizes ASCII case and
  whitespace and reads `attic - conditioned` and `garage - conditioned` as
  the conditioned space, and `appliance_site` accepts `garage - conditioned`
  (the HPXML v4.0/v4.2 XSD permits it for laundry and refrigerator locations)
  while keeping `attic - conditioned` rejected.
  `Building::conditioned_garage_merged` records whether a conditioned garage
  merged into the conditioned space from either a
  `<GarageType><Conditioned>true</Conditioned>` declaration or a
  `garage - conditioned` surface adjacency. When the merge leaves no separate
  Garage zone, garage lighting keeps its garage schedule and annual energy
  and carries an explicit conditioned `zone_id`; when a separate unconditioned
  Garage zone coexists it keeps Garage-zone routing, and a building with no
  garage still skips that lighting as before.
- **Justification:** class (a) against OCHRE with a class (b) component. HARES
  follows OpenStudio-HPXML's conditioned-foundation merge and attic
  `<Vented>`-first precedence, and extends the same merge to the schema's
  conditioned attic and garage labels and garage declarations. The previous
  `<Vented>`-only attic read, unconditional garage insertion and substring
  living-space test were HARES defects that misclassified conditioned spaces
  and let one attic declaration overwrite another's vented state through the
  zone map's first-insertion rule.
- **Measured impact:** no golden manifest moves. No committed non-vendor
  HPXML document carries an `attic - conditioned` or `garage - conditioned`
  location, and none declares a `<Conditioned>` flag under `<AtticType>` or
  `<GarageType>`, so the parsed zones and physics outputs of the
  `frame_golden` manifests and the OCHRE parity corpus are unchanged. On the
  vendored `base-atticroof-conditioned.xml` the conditioned `Attic1` no longer
  merges its default `vented = true` into the unvented `Attic2`.
- **Pinning tests:** `crates/hares-input/src/hpxml/building.rs`
  (`conditioned_zone_labels_resolve_to_the_conditioned_zone`,
  `only_the_living_space_takes_the_hpwh_wall_share`,
  `conditioned_attic_without_a_vented_flag_builds_no_attic_zone`,
  `a_conditioned_attic_does_not_poison_an_unvented_sibling`,
  `conditioned_garage_declaration_merges_into_the_conditioned_zone`,
  `unconditioned_attic_declaration_preserves_the_attic_zone`,
  `unconditioned_garage_declaration_preserves_the_garage_zone`,
  `wall_referenced_conditioned_garage_records_merged_state`,
  `a_present_vented_flag_wins_over_a_conditioned_flag`,
  `malformed_attic_vented_or_conditioned_fails_closed`,
  `attic_conditioned_is_an_xs_boolean`,
  `garage_conditioned_is_an_xs_boolean`),
  `crates/hares-input/src/hpxml/infiltration_geometry.rs`
  (`conditioned_locations_canonicalize_to_the_conditioned_space`),
  `crates/hares-input/src/hpxml/resolve_loads.rs`
  (`appliance_sites_follow_openstudio_hpxml_locations`), and
  `crates/hares-input/tests/hpxml_parsing_tests.rs`
  (`conditioned_garage_lighting_is_preserved_in_the_conditioned_zone`,
  `garage_lighting_routing_respects_unconditioned_and_absent_garages`,
  `conditioned_attic_declaration_does_not_poison_an_unvented_sibling`,
  `conditioned_attic_and_garage_floors_are_thermal_boundaries`,
  `infiltration_height_treats_a_conditioned_garage_as_conditioned_space`,
  `conditioned_attic_roof_does_not_inflate_infiltration_attic_height`,
  `conditioned_surface_labels_preserve_compartmentalization`,
  `parse_hpwh_wall_heat_fraction_is_explicit_per_location`).

## D-051: An inter-zone boundary's exterior face carries the combined convection-plus-longwave film

- **Quantity:** the exterior-side film of a non-same-zone inter-zone
  boundary (a foundation ceiling, an attic floor, a garage ceiling, or a
  garage wall facing another enclosed zone), and which zones the enclosed
  ScriptF wiring treats as a radiation enclosure.
- **Reference behavior:** in its optional `internal_radiation_method="linear"`
  mode, OCHRE connects every surface to its zone's `-rad` star node with
  `radiation_res = 1 / (4 * e_factor * t_ref^3)` at `t_ref = 20 C` and
  removes the star node by the star-mesh transform
  (`vendors/OCHRE/ochre/Models/Envelope.py:522-523, 1056-1059`), and it
  resolves the exterior emissivity to `0.05` for an attic radiant barrier
  and `0.90` otherwise (`Envelope.py:220-228`). OCHRE's default mode (and
  the mode used to generate the parity corpus) is
  `internal_radiation_method="full"` (full `T^4` interior radiation).
  EnergyPlus forms the surface-to-star longwave exchange in
  `InitInteriorRadExchange`.
- **HARES behavior (since this change):** the StarMesh loop connected only
  the boundaries whose interior side sits in the zone, so a non-same-zone
  inter-zone boundary's exterior face kept the convection-only film
  `1 / h_conv` with no longwave term. The crawlspace floor's reduced
  A-matrix resistance read `1.888 m^2*K/W` where the combined film reads
  `0.997 m^2*K/W`; the garage walls were over-insulating and the
  roof-to-attic-floor path was severed. The exterior face now connects its
  `outer_surface_node` to the adjacent zone's `star_node` with
  `G_rad = linearised_h_rad(e, T_REF_K) * A` at the resolved emissivity
  (`0.90` opaque, `0.84` fenestration, `0.05` radiant-barrier attic). Both
  nodes are capacitance-free floating nodes reduced out by
  `reduce_floating_nodes()`, so no RC state variable is added. The
  enclosed-zone predicate now also includes `Garage`: in the experimental
  `ScriptF` path its material nodes and inter-zone exterior faces are
  wired and its radiant and solar gain distributes area-weighted to its
  surfaces. Production `StarMesh` wires every indoor zone, conditioned or
  floating unconditioned, and both faces of an indoor-to-indoor partition;
  enclosed non-indoor zones keep their internal gain on the zone air input
  (their surfaces share the zone sensible input), so their production
  `last_u` layout is unchanged.
- **Justification:** class (b). The missing exterior-side longwave edge was
  a HARES defect; the deeper upstream reference is EnergyPlus's
  `InitInteriorRadExchange` and OCHRE's per-surface star-node resistances,
  and the same-zone interior face already carried the edge, so the omission
  was an asymmetry rather than a modelling choice.
- **Measured impact:** the inter-zone coupling re-captures nine of the
  eleven default manifests and the DST `full_year_900s_dst`. The restored
  coupling raises the effective conductance across every inter-zone
  boundary, so a conditioned zone loses more heat to its unconditioned
  neighbour in winter and gains more in summer:
  `consumer_shape_900s` heating `1442.20` to `2226.78 kWh`
  and cooling `4451.14` to `3336.12 kWh`; `full_year_hourly` heating
  `7955.35` to `8010.31 kWh` and cooling `566.28` to `587.60 kWh`;
  `full_year_900s_dst` heating `9984.69` to `10029.81 kWh` and cooling
  `384.70` to `409.40 kWh`; `economizer_shoulder_season` heating `219.53`
  to `220.76 kWh`; `month_boundary_billing_3600s` heating `648.93` to
  `653.99 kWh`; `weather_wrap_900s` heating `282.72` to `283.39 kWh`;
  `leap_year_february_900s` heating `191.97` to `192.84 kWh`;
  `der_pv_battery_ev_900s` heating `7.94` to `7.82 kWh` and cooling `18.59`
  to `19.64 kWh`; `der_pv_battery_900s` cooling `2.39` to `2.46 kWh`; and
  `fleet_mixed_offset` home 2 heating `46.28` to `82.44 kWh`.
  `fleet_same_offset_300s` and `resstock_2025_fleet` stay bitwise
  identical. The OCHRE parity corpus stays at 64 passed and 7 declared
  xfails, with the 24 h HARES records and the BEopt thermal-trace records
  re-captured to their measured values and the Python comparison tolerances
  unchanged. The Rust `cz4a_ashp_hpwh_active` unconditioned-attic metric
  used a fixture-specific `1.2 C` band for the measured linearization
  residual rather than the default `0.5 C` band; D-065 replaces that with a
  two-sided `RecordedAbsoluteMae` lock within 2 percent of the measured
  residual. The `cz4a_ashp_hpwh`
  pinned diagnostics snapshot re-captures with the coupling (its zone
  temperatures and `opaque_solar_lwr_w` shift).
- **Pinning tests:** `crates/hares-envelope/src/boundary_rc.rs`
  (`inter_zone_exterior_face_conducts_through_combined_convection_and_lwr`,
  `inter_zone_fenestration_exterior_face_conducts_through_combined_convection_and_lwr`,
  `inter_zone_star_mesh_reports_exact_rc_nodes_and_outer_half`,
  `inter_zone_star_mesh_adds_no_rc_state_variables`,
  `inter_zone_boundary_composes_with_slab_schur_maps`,
  `inter_zone_radiant_barrier_emissivity_suppresses_the_adjacent_zone_star_edge`),
  `crates/hares-core/src/dwelling/solver_builder.rs`
  (`scriptf_wires_unconditioned_and_inter_zone_faces_without_column_collisions`,
  `scriptf_registers_the_radiant_barrier_attic_face_with_the_barrier_emissivity`,
  `garage_interior_surfaces_participate_in_lwr`,
  `scriptf_garage_radiant_gain_reaches_material_surface_inputs`,
  `non_enclosed_interior_zones_are_excluded_from_lwr`),
  `crates/hares-core/tests/wiring_properties.rs` (the assembled ScriptF and
  StarMesh multi-zone run), `tests/parity/mod.rs` (the 13
  OCHRE fixtures), `tests/python/test_ochre_parity.py` and
  `tests/python/test_thermal_trace.py` (the measured records), and
  `frame_golden compare-all` (default and `-F dst`).

---

## D-052: An inverted thermostat setpoint pair reconciles to the exact midpoint, not OCHRE's fixed 1 C gap

- **Quantity:** how a thermostat setpoint pair whose cooling setpoint sits
  below its heating setpoint in the same hour is validated, separated, and
  reconciled, across HPXML resolution, equipment initialization, the
  switching-band minimum, and the initial indoor temperature.
- **Reference behavior:** OCHRE separates any pair whose
  `HVAC Cooling Setpoint (C)` minus `HVAC Heating Setpoint (C)` falls below
  `1 C` by clipping both axes to the profile midpoint `+/- 0.5 C`
  (`schedule.py:620-629`), and runs its thermostat on a fixed
  `Deadband Temperature (C)` default of `1` (`HVAC.py:218`). The fixed
  `1 C` gap applies to every close or inverted pair, inverted or not.
- **HARES behavior (since this change):** HARES follows OpenStudio-HPXML,
  whose minimum cooling-minus-heating gap is `0 C` and whose validator
  reconciles a strictly inverted pair to the exact midpoint
  `0.5 * (heating + cooling)` (`HPXMLtoOpenStudio/resources/hvac.rb:1652-1773`).
  `ThermalSetpoints::reconcile_inverted_to_midpoint` moves a pair to the
  midpoint only when `cooling < heating` in that hour, across the weekday
  and weekend profiles and for the hour-0 pair in
  `determine_initial_indoor_temp_c`. At HPXML resolution, equal and
  non-inverted pairs pass through verbatim. Equipment initialization
  validates every pair against the analytical minimum (an explicit
  configured `deadband_c` honored) and widens a pair below that minimum
  to the required separation, symmetrically around the midpoint when no
  axis is a named constant and on the unnamed axis alone otherwise. The
  switching-band minimum every validation and diagnostic requires is the
  analytical `ThermostatConfig::min_setpoint_gap_c()`:
  `0` for `deadband_offset <= 0.5` and `(2 * offset - 1) * hysteresis`
  above, replacing the previous hardcoded `2 * hysteresis` floor that
  silently lowered heating setpoints on valid non-inverted homes and
  counted false `cross_tier_deadband_events` on them. OpenStudio-HPXML's
  `apply_setpoints` also branches on the calendar season
  (`HeatingSeason` / `CoolingSeason`), one-sidedly clamping the off-season
  axis on heating-only and cooling-only days. HARES does not currently
  model those calendar-season branches: it applies the overlapping-season
  midpoint rule uniformly across the resolved 24-hour weekday and weekend
  profiles, so a strictly inverted pair reconciles to the midpoint on
  every day of the year rather than clamping one axis during a heating-only
  or cooling-only season.
- **Justification:** class (a). OpenStudio-HPXML is the authoritative
  input-semantics reference for HPXML setpoints: an inverted pair is
  accepted and reconciled to the midpoint, and no fixed-gap widening
  exists. OCHRE's `1 C` separation is a controls-side guard for its own
  fixed-deadband thermostat, not a statement about the HPXML input.
  The previous HARES `2 C` floor was class (b) on top: it matched neither
  reference, and it degraded valid homes at resolution time.
- **Measured impact:** the golden manifests attributed to this change are
  `fleet_mixed_offset`, `fleet_same_offset_300s`, and
  `economizer_shoulder_season` (recorded with their deltas against
  `6640aec77` in `docs/python.md` under "Numeric changes"); the other nine
  (default and DST) are bitwise unchanged. On the
  `resstock_bldg0112631_24h` parity fixture (inverted `72 F / 68 F`),
  HARES reconciles to the midpoint `21.111 / 21.111 C` while OCHRE
  separates to `20.611 / 21.611 C`, so the two sides' 24-hour HVAC energy
  and peak HVAC power genuinely diverge: HARES `59.23717834884073` kWh
  against OCHRE `44.64926103842584` kWh (`+32.7 %` of the reference) and
  HARES `0.9209748183961054` kW against OCHRE `0.5146640625000001` kW
  (`+78.9 %` of the reference; the cubic blower affinity law of D-056
  moves the HARES side from 59.3228 kWh and 1.0702 kW with the OCHRE side
  unchanged). Zone temperatures stay inside the fixture's `0.63 C` MAE
  band (`0.528 C`). The divergence is locked two-sided
  (`ToleranceBand::RecordedDivergence`, `2 %` drift on each side
  independently) rather than tuned away.
- **Pinning tests:** `tests/parity/metrics.rs`
  (`fixture_rule` locks for
  `resstock_bldg0112631_24h` `ShortWindowHvacEnergy` and `PeakHvacPower`
  on the `RESSTOCK_HVAC_RECORDED_*` anchors) and `tests/parity/mod.rs`
  (`inverted_setpoint_fixture_avoids_spurious_and_simultaneous_cooling`,
  the assembled end-to-end parity run),
  `crates/hares-equipment/src/hvac/thermostat.rs`
  (`min_setpoint_gap_c_is_zero_at_or_below_a_half_offset`,
  `reconcile_inverted_to_midpoint_moves_only_strict_inversions`),
  `crates/hares-input/src/hpxml/resolve_hvac.rs`
  (`parse_hvac_setpoint_params_reconciles_inverted_setpoints_to_midpoint`,
  `parse_hvac_setpoint_params_preserves_narrow_non_inverted_setpoints`,
  `reconcile_setpoint_pair_inverted_emits_reconciliation_record`),
  `crates/hares-core/tests/setpoint_override.rs`
  (`both_named_constant_deadband_violation_is_a_construction_error`,
  `resstock_non_inverted_setpoints_pass_through_verbatim`), and
  `crates/hares-core/src/environment.rs`
  (`inverted_hour_zero_pair_initializes_at_the_midpoint`).

---

## D-053: HARES honors `<HeatingCapacityRetention>` and the HPXML timed defrost policy; OCHRE ignores both

- **Quantity:** the cold-weather heating capacity curve a declared HPXML
  `<HeatingCapacityRetention>` fraction/temperature pair implies, the unified
  reverse-cycle defrost EIR and power-conservation model for both `Timed` and
  `OnDemand` control, and the HPXML `<DefrostModelType>` policy.
- **Reference behavior:** OpenStudio-HPXML v1.8.1 `calc_heat_cap_ft_spec`
  (`HPXMLtoOpenStudio/resources/hvac.rb:2348-2370`) builds the capacity
  curve from the retention pair with a slope linear in outdoor temperature
  and zero outdoor-quadratic and indoor-outdoor cross terms, anchored so the
  curve holds the 47 F rated capacity exactly and hits the declared fraction
  at the declared temperature. EnergyPlus (`Energy+.idd.in:57479, 57635` and
  `OpenStudio.idd`, whose default is `0.058333`) defaults the
  `Coil:Heating:DX` timed defrost fraction to `0.058333` (3.5 min/hr), and
  `DXCoils.cc:11338, 11354, 11484, 11501` applies
  `0.954 * (1 - FractionalDefrostTime)` to the pre-defrost compressor power
  while metering the reverse-cycle defrost draw as
  `DefrostEIRFT * (RatedCap / 1.01667) * FractionalDefrostTime * RTF`, where
  `DefrostEIRFT` is a standard `Curve:Biquadratic` in `(wb, db)` floored at
  `15.555 C` (`c0 + c1*wb + c2*wb^2 + c3*db + c4*db^2 + c5*wb*db`).
  OpenStudio-HPXML sets `Defrosteir = 0.1528` (`hvac.rb:3401`) when no curve
  is declared. ResStock 2025.1 single-speed heat pump IDFs emit `0.166667`
  solely because OpenStudio `v3.9.0` `CoilHeatingDXSingleSpeed.cpp:711`
  hardcodes that value in contradiction of both `Energy+.idd.in` and
  `OpenStudio.idd` (default `0.058333`), while `CoilHeatingDXMultiSpeed`
  emits `0.058333`; HARES follows the EnergyPlus/OpenStudio IDD default and
  callers matching those single-speed IDFs can set
  `defrost_time_fraction = 0.166667` explicitly. OCHRE 0.9.2 reads neither
  `<HeatingCapacityRetention>` nor `<HeatingCapacity17F>`: its own shipped
  `defaults/Input Files/bldg0112631-up11.xml:1310` declares a retention pair
  the parser never reads, its defrost path applies the cycling ratio
  `0.954 / 0.875` to the post-defrost capacity rather than the EnergyPlus
  input-power multiplier (`Equipment/HVAC.py:1150, 1172`), and it has no
  `<DefrostModelType>` policy.
- **HARES behavior (since this change):** both retention forms narrow to one
  anchor and re-anchor the heating capacity biquadratic to the
  OpenStudio-HPXML line (a multi-stage ladder as a whole, so the runtime's
  strictly ascending stage invariant survives). Reverse-cycle defrost uses
  one `eval_reverse_cycle_defrost_eir` for both `Timed` and `OnDemand`: no
  configured curve uses the `0.1528` `Defrosteir` scalar (never `1.0`), a
  configured curve is always evaluated with standard Curve:Biquadratic term
  ordering and `15.555 C` floors and clamped non-negative, and the inlet
  wet-bulb is solved only when the curve reads it (including a continuing
  discrete event that crosses above `max_oat_defrost_c`). The `OnDemand`
  continuous power multiplier is `0.954 * (1 - FractionalDefrostTime)`, and
  a single mode-independent `defrost_power_multiplier` applies to both ideal
  and non-ideal commit and preview paths: continuous runs use
  `defrost.power_multiplier`, discrete `OnDemand` uses the bare `0.954`,
  discrete `Timed` uses `power_multiplier / (1 - time_fraction)` with no
  upper clamp to `1.0` (and `0.0` at `time_fraction = 1.0`), and `Disabled`
  uses `1.0`; discrete `Timed` accumulating capacity keeps the physical
  `(capacity_multiplier / (1 - time_fraction)).clamp(0.0, 1.0)` ceiling so a
  frosted coil never exceeds 100% of frost-free steady capacity (never engaging
  for `time_fraction <= 0.091`, including the `0.058333` IDD default, and
  bounding average discrete capacity at `1 - time_fraction` when
  `capacity_multiplier > 1 - time_fraction` at elevated `time_fraction`).
  `DefrostConfig::validate` rejects negative or non-finite `defrost_power_w`.
  HPXML resolution maps an absent or `standard`
  `<DefrostModelType>` on `air-to-air` and `mini-split` heat pumps to
  `Timed + ReverseCycle + 0.058333` with `defrost_eir_coeffs = None`
  (`0.1528`), fails closed on `advanced` for air-source heat pumps
  (`air-to-air` and `mini-split`) naming the XML path, `heat pump`, and system
  id, leaves ground- and water-source heat pumps at `DefrostConfig::default()`
  (`OnDemand`, for which runtime construction supplies `Disabled` while
  preserving explicit non-`OnDemand` overrides such as `Timed`),
  and keeps the typed/programmatic `DefrostConfig::default()` at `OnDemand`.
- **Justification:** class (a). OpenStudio-HPXML and EnergyPlus are the
  authoritative upstream references for the HPXML extension, the DX coil
  defrost power conservation, and the timed policy; OCHRE's controls-first
  scope leaves the element unread and keeps its older cycling equations, and
  HARES follows the deeper reference. The discrete cycle's high-duty
  `0.166667` tests pin both regimes: below the capacity clamp (`-5 C`,
  `w = 0.0021`, `M_pwr_acc = 1.043081`) where both heat and power converge to
  the continuous model, and above the capacity clamp (`-5 C`, `w = 0.0016`,
  `M_pwr_acc = 1.064951`) where accumulating capacity caps at `1.0` (bounding
  discrete heat at `1 - time_fraction`) while power still converges.
- **Measured impact:** the retention-declaring ResStock 2025.1 fixtures
  (`2025.1/bldg0000004/home.xml`, exercised by the committed
  `fleet_mixed_offset` golden manifest and the `resolve_hvac.rs` parser test,
  and `2025.1/bldg0442669/home.xml`, which declares the pair without a
  committed golden manifest) resolve a pivoted cold capacity HARES would
  otherwise miss. The ASHP-bearing goldens re-captured with `git_dirty=false`
  (`full_year_900s_dst` under `-F dst`, `weather_wrap_900s`,
  `leap_year_february_900s`, `fleet_mixed_offset`); the other eight manifests
  stay bitwise identical. Gross consumption moves `fleet_mixed_offset` home 1
  189.14 to 188.34 kWh (heating COP 1.7362 to 1.7717),
  `leap_year_february_900s` 162.85 to 162.60 kWh (heating COP 2.0435 to
  2.0490), `weather_wrap_900s` 232.38 to 229.37 kWh (heating COP 1.7132 to
  1.7487), and `full_year_900s_dst` 11159.10 to 11090.55 kWh (heating COP
  1.9764 to 2.0021). The 24 h OCHRE parity HARES heating record moved 24.3788
  to 22.8496 kWh and the total 45.7862 to 44.2570 kWh; the 48 h thermal-trace
  HARES heating record moved 23.3257 to 22.4363 kWh (the OCHRE sides are the
  vendor's own, unmoved). The cz4a per-step diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is re-captured
  with the same physics: zone 1 temperature moves by up to 0.0315 C, zone 1
  thermal gain rises by up to 829.9 W at step 7, and net electrical draw falls
  by up to 623.1 W at step 8. All 13 Rust parity fixtures pass without a
  `RecordedDivergence` change and both Python OCHRE suites pass with zero
  hidden `OnDemand` overrides. `CHECKPOINT_VERSION` stays `36`,
  `HEATER_CHECKPOINT_VERSION` stays `8`, `AC_CHECKPOINT_VERSION` stays `7`,
  and no telemetry key is added.
- **Pinning tests:**
  `crates/hares-equipment/src/hvac/heat_pump/capacity_retention.rs` (the
  pivot, ladder, and domain tests),
  `crates/hares-input/src/hpxml/resolve_hvac.rs` (`<HeatingCapacityRetention>`
  parse and fail-closed tests),
  `crates/hares-equipment/src/hvac/heat_pump/defrost.rs` (unified curve
  evaluation, curve ordering and floors, validation, mode truth tables, scalar
  component breakdown),
  `crates/hares-equipment/src/hvac/heat_pump/heater/tests/defrost_power_tests.rs`
  (fine vs coarse convergence, high-duty unclamped de-averaging, preview and
  commit equality),
  `crates/hares-input/src/hpxml/resolve_hvac/tests/defrost_tests.rs` (policy,
  fail-closed advanced, autosize rebuild, parameter round trips),
  `crates/hares-core/tests/hvac_continuous_resolution.rs`
  (`ashp_ideal_defrost_derates_capacity_and_fires_backup_with_energyplus_power`,
  `autosized_hpxml_ashp_resolves_timed_reverse_cycle_defrost_and_resumes_from_checkpoint`),
  `tests/python/test_ochre_parity.py` and
  `tests/python/test_thermal_trace.py` (the measured records), and
  `frame_golden compare-all` (default and `-F dst`).
---

## D-054: Ideal-mode discrete multi-stage DX blends stages extensively; OCHRE forbids discrete selectors in ideal mode

- **Quantity:** how a discrete multi-stage DX unit (`TwoSpeedSetpoint`,
  `TwoSpeedTime`, `TwoSpeedAlternating`, or `MultiSpeedInterpolated`)
  stages on the ideal-capacity path, and which stage the resolved
  `rated_capacity_w` and `rated_eir` report.
- **Reference behavior:** EnergyPlus (`DXCoils.cc:13300-13364`
  `CalcMultiSpeedDXCoilCooling` and `DXCoils.cc:14153-14175`
  `CalcMultiSpeedDXCoilHeating`) blends discrete multi-stage total,
  sensible, and latent thermal rates and full-on compressor powers
  extensively by `SpeedRatio` between adjacent stages,
  `(1 - f) X_k + f X_{k+1}`, with `PLF = 1.0` under the default
  `PLRImpact = false` (`Energy+.idd.in:54700-54709, 57646-57650`).
  OCHRE (`Equipment/HVAC.py:859-928, 990-1054`) forbids discrete
  thermostat selectors in ideal mode, so its ideal path does not expose
  extensive stage blending for multi-stage unitary equipment.
- **HARES behavior (since this change):** all discrete multi-stage modes
  on the ideal path bracket the current-condition curve-corrected ladder,
  blend capacity, capacity-weighted EIR and SHR, and full-on stage fan
  power extensively, hold PLR, PLF, and RTF at 1.0 at the exact Stage-0
  ceiling (`Q == C_0`) and mid-bracket, and cap at the top stage. Heating
  brackets against the post-defrost ladder with a pre-defrost fallback
  for discrete defrost events, nets a continuous resistive defrost
  element before sizing the coil, evaluates emergency resistance against
  available heat at the selected operating point (post-defrost,
  startup-degraded, externally capped compressor delivery plus defrost
  zone heat, and for discrete multi-stage ideal heating also delivering
  fan heat) with strict `>` when the compressor is available, allows
  backup for a positive request when it is unavailable, and preserves the
  residual backup equation. Non-mini-split heater initialization honors
  an explicit `speed_control_mode` and re-resolves no-curve PLF `Cd` for
  the final mode (preserving explicit `plf_cd` overrides), and the
  resolved rated parameters report the full-load top stage of the ladder.
  For a heat-pump cooler with no scalar cooling EIR and no explicit PLF
  curve, the top-stage fallback also supplies the SEER-derived PLF
  cycling coefficient used by `MultiSpeedInterpolated` fine-cycling and
  below-Stage-0 ideal-discrete cycling.
- **Justification:** class (a). EnergyPlus is the authoritative
  multi-speed DX reference and its default `PLRImpact = false` produces
  exactly the extensive stage sums; OCHRE keeps discrete selectors out
  of its controls-first ideal path. HARES follows the deeper reference
  while otherwise preserving single-speed, `VariableSpeedIdeal`, and
  fine-cycling arithmetic outside that omitted-scalar coefficient
  derivation. The shared zero-capacity correction releases the compressor
  and suppresses discrete defrost delivery when no positive pre-defrost
  power basis remains.
- **Measured impact:** no committed golden manifest or OCHRE parity
  fixture carries multi-stage DX, so all 12 golden manifests and 13 OCHRE
  parity fixtures remain bitwise identical with zero recaptures.
  `CHECKPOINT_VERSION` stays at `35` and `AC_CHECKPOINT_VERSION` stays
  at `7`, while `HEATER_CHECKPOINT_VERSION` bumps from `7` to `8` to
  persist `plf_state` on `HeaterState`. No committed golden or parity fixture
  exercises the omitted-scalar multi-stage fallback, so existing single-stage,
  `VariableSpeedIdeal`, and fine-cycling snapshots are 0-ULP unchanged.
- **Pinning tests:** `crates/hares-equipment/src/hvac/staging.rs` (the
  blending helpers),
  `crates/hares-equipment/src/hvac/air_conditioner/ideal_capacity_tests/discrete_cooling_staging_tests.rs`,
  `crates/hares-equipment/src/hvac/heat_pump/heater/ideal_capacity_tests/discrete_heating_staging_tests.rs`,
  `crates/hares-core/tests/hvac_mini_split_staging.rs`
  (`two_stage_heat_pump_heating_stages_without_premature_backup_across_resolutions`,
  `two_stage_heat_pump_cooling_blends_the_top_stage_across_resolutions`),
  `crates/hares-core/tests/hot_loop_checkpoint_equivalence.rs`
  (`mid_bracket_two_stage_ideal_checkpoint_restores_bit_identically`),
  `crates/hares-core/tests/whole_step_allocation.rs` (the discrete
  ideal heating and cooling allocation witnesses),
  `tests/python/test_py_hvac_curves.py`, and
  `tests/python/test_checkpoint_resume.py`.

---

## D-055: Air-source heat pump crankcase heating is owned by the heating side and activates at the EnergyPlus threshold

- **Quantity:** which end-use bills an air-source heat pump's crankcase
  heater and the outdoor temperature at which it activates.
- **Reference behavior:** OCHRE 0.9.2 attaches the crankcase heater to the
  cooling class (`Equipment/HVAC.py:1057-1109`), bills the draw under the
  cooling end-use, and activates it at the central-AC 12.78 C threshold for
  air-source heat pumps. Its mini-split class reads its own 0 C threshold,
  but still on the cooling side.
- **HARES behavior (since this change):** HARES follows EnergyPlus and
  OpenStudio-HPXML (`DXCoils.cc:5753-5769, 6906-6954, 11181-11189`,
  `hvac.rb:1857-1883`): paired and heating-only ASHP units own 50 W at
  10.0 C on `HeatPumpHeater` (`EndUse::HVAC_HEATING`), paired and
  heating-only MSHP units own 15 W at 0.0 C on the heater, and cooling-only
  ASHP/MSHP units own the heater on `HpCooler` (`EndUse::HVAC_COOLING`).
  The shared-compressor runtime fraction is the final post-`PowerLimit`
  heating or cooling runtime fraction, from an overlap-only companion
  interlock keyed by explicit `compressor_pair_id`. Standalone central AC
  keeps its 50 W / 12.78 C HPXML default on the cooling side, room AC
  defaults to 0 W, and ground- and water-source heat pumps disable the
  heater and reject explicit positive watts fail-closed.
- **Justification:** class (a). EnergyPlus and OpenStudio-HPXML are the
  authoritative DX and HPXML references and treat the crankcase heater as a
  compressor sump load on the heating side with the 50 F / 10 C air-source
  threshold; OCHRE's class layout puts the resistance on its cooling class
  for convenience. The physical compressor is shared, so the heater must be
  billed once on the owning heating axis and suppressed whenever that
  compressor runs in either mode.
- **Measured impact:** the air-source heat pump golden manifests
  re-captured (`consumer_shape_900s`, `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `fleet_mixed_offset`, `full_year_hourly`, `leap_year_february_900s`,
  `weather_wrap_900s`, and `full_year_900s_dst` under `-F dst`; the
  movements combine this change with D-056 and are recorded in
  `docs/python.md` under "Numeric changes"). On the OCHRE parity fixtures
  the 1 h cooling end-use moves 0.025 kWh (OCHRE) to 0.0 kWh (HARES) and
  the 24 h cooling end-use moves 0.950 kWh (OCHRE) to 0.0 kWh (HARES),
  while the 24 h heating and total HARES records move 24.4770 to 24.3841
  kWh and 46.8344 to 45.7915 kWh. The dedicated cold-weather smoke test
  still pins the 50 W standby draw on the standalone central-AC fixture.
  The three unaffected golden manifests (`fleet_same_offset_300s`,
  `month_boundary_billing_3600s`, `resstock_2025_fleet`) stay bitwise
  identical.
- **Pinning tests:** `crates/hares-equipment/src/hvac/crankcase.rs` (the
  equation and threshold tests),
  `crates/hares-equipment/src/hvac/heat_pump/heater/tests/crankcase_tests.rs`,
  `crates/hares-equipment/src/hvac/heat_pump/cooler/tests/crankcase_tests.rs`,
  `crates/hares-equipment/src/hvac/air_conditioner.rs` (the standalone and
  cooling-only battery),
  `crates/hares-input/src/hpxml/resolve_hvac/tests/crankcase_tests.rs`,
  `crates/hares-core/tests/common/companion_interlock.rs` (the assembled
  Dwelling interlock and fail-closed planning cases),
  `tests/resstock_smoke.rs` (`winter_cooling_energy_is_the_crankcase_heater`),
  `tests/python/test_py_hvac_curves.py`,
  `tests/python/test_ochre_parity.py`, and `frame_golden compare-all`
  (default and `-F dst`).

---

## D-056: HVAC blowers follow the cubic affinity law with a shared design airflow; OCHRE scales fan power linearly

- **Quantity:** how forced-air indoor blower electric power scales below a
  unit's design airflow, which design airflow a paired heating and cooling
  unit shares, and how much airflow an ER-only heat pump blower uses.
- **Reference behavior:** OCHRE's HVAC fan power scales linearly with the
  delivered airflow fraction (`vendors/OCHRE/ochre/Equipment/HVAC.py`,
  the same linear specific fan power HARES previously applied), and its
  cooling-side ER/backup airflow sizing does not share a design point
  between heating and cooling modes. EnergyPlus scales fan power by the
  fan affinity law (`Fans.cc:2628-2675, 3017-3056`) and sizes a unitary
  system's shared air handler from the larger heating or cooling design
  airflow (`UnitarySystem.cc:2244-2251, 6782-6788`), with ER-only operation
  delivered at the full primary heating design airflow.
- **HARES behavior (since this change):** `HvacEquipment::fan_power_w`
  evaluates `(q / q_design)^2 * fan_power_w_per_m3_s * q` with explicit
  multiplication and a 0-ULP linear short-circuit at `q == q_design`.
  `Dwelling` resolves one shared `Q_design = max(Q_heat_max, Q_cool_max)`
  across primary heating and cooling stages after autosizing and overrides,
  pairing only explicit heat-pump system identifiers (or their deterministic
  element token), programmatic `compressor_pair_id` values, and one-to-one
  furnace plus central AC pairs sharing `DistributionSystem/@idref`; backup
  capacity, backup furnaces and economizer OA flow are excluded, and
  ambiguous or unpaired
  identities fall back to each unit's own maximum. An explicit
  `design_airflow_m3_s` override wins and is validated fail-closed against
  the unit's own maximum primary airflow. An absolute `fan_power_w` is
  normalized at that maximum primary-stage airflow as
  `fan_power_w_per_m3_s = P_abs / Q_own_max`; on a shared air handler with
  `Q_design > Q_own_max`, `P(Q_own_max) = P_abs * (Q_own_max / Q_design)^2`
  (for example, 400 W on a 10 kW top-stage furnace with an 8 kW rated
  stage draws 400 W at 10 kW and 204.8 W at 8 kW; with
  `Q_design = 2 * Q_own_max` it draws 100 W at `Q_own_max`). ER-only heating
  uses the full primary heating design airflow (`max(heating_capacities_w)`
  across the step and both delivery previews), while `HeatingHPAndER` keeps
  the selected compressor stage airflow. The economizer OA damper penalty
  keeps its linear incremental form, the cooling coil's entering-air shaft
  heat uses the cubic law, and ideal discrete multi-stage
  (`is_ideal_discrete`) fan blending evaluates each stage through the cubic
  law before blending.
- **Justification:** class (a). EnergyPlus and OpenStudio-HPXML are the
  authoritative fan and unitary-system references: a centrifugal blower's
  shaft power falls with the cube of flow at fixed system geometry, paired
  heating and cooling modes share one blower design point, and ER-only
  mode still moves full heating design airflow. OCHRE keeps a linear fan
  factor for its controls-first scope.
- **Measured impact:** the nine empirically re-captured golden manifests
  from this change and D-055 are `consumer_shape_900s`,
  `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`, `full_year_hourly`,
  `leap_year_february_900s`, `weather_wrap_900s`, and
  `full_year_900s_dst`; `fleet_same_offset_300s`,
  `month_boundary_billing_3600s`, and `resstock_2025_fleet` stay bitwise
  identical. The standalone central-AC `der_pv_battery_900s` manifest moves
  cooling energy 1.0146 to 0.9372 kWh, cooling COP 2.5419 to 2.7609, and
  peak cooling 1.5955 to 1.4935 kW from cubic part-load fan scaling. On the
  Rust OCHRE parity corpus all 13 fixtures pass; the paired electric
  furnace and central-AC `cz6b_resistance_res_wh` fixture carries the
  1050/800 CFM fan shift inside its recorded bands, and
  `resstock_bldg0112631_24h` re-captures its recorded actual peak HVAC
  power from 1.0702 to 0.9210 kW and actual HVAC energy from 59.3228 to
  59.2372 kWh against the unchanged OCHRE reference. On the Python OCHRE
  parity run the 24 h HARES heating record moves 24.4770 to 24.3841 kWh.
  The economizer post-DX runtime-fraction fix re-captured
  `economizer_shoulder_season` again (gross 344.82 kWh, cooling COP
  1.530, cooling seasonal EER 5.221), leaving the other manifests
  identical.
- **Pinning tests:** `crates/hares-equipment/src/hvac/staging.rs` (cubic
  scaling, 0-ULP design identity, zero guards, discrete blending),
  `crates/hares-equipment/src/hvac/air_conditioner.rs` (fail-closed
  `design_airflow_m3_s`, cubic coil entering air, linear economizer
  penalty), `crates/hares-equipment/src/hvac/furnace.rs`,
  `crates/hares-equipment/src/hvac/heat_pump/heater.rs` (ER-only full
  airflow step and previews), `crates/hares-equipment/src/hvac/heat_pump/cooler.rs`,
  `crates/hares-core/src/dwelling/design_airflow.rs` (pairing, ambiguity,
  explicit overrides, backup and economizer exclusion),
  `crates/hares-input/src/hpxml/resolve_hvac.rs` (`DistributionSystem/@idref`
  propagation), `crates/hares-equipment/src/hvac/air_conditioner/ideal_capacity_tests/discrete_cooling_staging_tests.rs`,
  `crates/hares-equipment/src/hvac/heat_pump/heater/ideal_capacity_tests/discrete_heating_staging_tests.rs`,
  `crates/hares-core/tests/ducted_ideal_capacity.rs` and the assembled
  design-airflow integration tests, `tests/parity`, and
  `frame_golden compare-all` (default and `-F dst`).

---

---

## D-057: Ceiling fan energy is scaled by the climate cooling-month duty factor

- **Quantity:** how a ceiling fan's annual energy and design level respond to
  climate, and which HPXML ceiling fan inputs set its nominal draw.
- **Reference behavior:** OpenStudio-HPXML resolves a ceiling fan's annual
  energy from its count and either `<LabelEnergyUse>` or `<Airflow><Efficiency>`
  (`hvac.rb` ceiling fan defaults), emits a zero-energy fan when the home has
  no residents, defaults an omitted count to raw bedrooms plus one, and scales
  the fan's monthly schedule by the weather's cooling months (monthly mean
  dry-bulb strictly above 63.0 F) with the unweighted annual duty factor
  `sum(months) / 12.0`. OCHRE reads a scheduled load's month multipliers only
  to zero a month (`ScheduledLoad.py`), the behavior recorded in D-013.
- **HARES behavior (since this change):** `WeatherTimeSeries::monthly_avg_dry_bulb_c`
  returns the twelve calendar-month mean dry-bulb temperatures from the
  dwelling's full-year weather series. Unstamped full-year native-step series
  use the shared monthly aggregator; stamped series group each record by the
  calendar month of the interval it covers, handling leap years, sub-hourly
  records, and interval-end stamps. An incomplete series returns `None` rather
  than substituting an annual mean. `ceiling_fan_months_from_monthly_dry_bulb`
  maps each month through `temperature_c_to_f(t_c) > 63.0` to a 12-element
  `1.0`/`0.0` mask, and the unweighted duty factor is `sum(months) / 12.0`.
  Dwelling assembly passes the mask through a schedule-injection context
  without mutating the shared `Arc<ParsedDefaults>`, and the duty factor is
  applied once across all three schedule tiers: the CSV column, the HPXML
  simple profile (explicit twelve month multipliers otherwise the climate
  mask), and a cloned default profile carrying the climate mask. Explicit
  `max_electric_power_w` stays authoritative, `UsageMultiplier` stays
  runtime-only, and the `ScheduledLoad` runtime month controls of D-013 are
  unchanged. A climate-dependent ceiling fan without full-year monthly
  averages fails closed with an equipment error naming `Ceiling Fan`.
  HPXML resolution honors `<LabelEnergyUse>` ahead of `<Airflow><Efficiency>`
  (default 42.6 W, or 3000.0 / 42.6 cfm/W), emits a zero-energy spec when
  `NumberofResidents == 0`, defaults an omitted `<Count>` to raw
  `NumberofBedrooms + 1.0`, and inserts `month_multipliers` only when the
  extension array is non-empty.
- **Justification:** class (a). OpenStudio-HPXML's cooling-month rule is the
  upstream residential load default and keeps the fan on in the cooling season
  instead of charging full annual energy in every month; OCHRE keeps the
  zero-only multiplier reading captured in D-013. HARES follows the deeper
  upstream climate rule while preserving its existing explicit-power and
  runtime month-control semantics.
- **Measured impact:** the 2/12, 5/12, and 9/12 cooling-month regimes
  reproduce the OpenStudio-HPXML design levels (27.22, 68.05, and 122.49
  kWh/yr at 70.4 cfm/W), and a 0/12 climate emits a clean 0.0 W design level.
  Two golden manifests move: `fleet_mixed_offset` home 0 ceiling fan
  2.5193 to 0.8398 kWh and home 1 2.4260 to 1.0109 kWh (with second-order
  heating, internal-gain, comfort, and unmet-hour coupling); and
  `fleet_same_offset_300s` ceiling fan 0.7384 to 0.3692, 0.3077, and 0.1231
  kWh on homes 0, 1, and 2 respectively (with cooling, heating, and peak
  coupling). `resstock_2025_fleet` stays bitwise identical and untouched: the
  affected home's pre-existing attic-geometry warning marks it degraded, so
  the fleet excludes the whole home from the aggregate fold. The other
  unchanged manifests remain bitwise identical, including
  `full_year_900s_dst` under the `dst` feature. All 13 Rust OCHRE parity
  fixtures and the Python OCHRE parity suite pass with zero regressions and
  no tolerance widening; `CHECKPOINT_VERSION` stays at `36`.
- **Pinning tests:** `crates/hares-input/src/weather.rs`
  (`monthly_average_dry_bulb_unstamped_native_steps_cover_standard_and_leap_years`,
  `monthly_average_dry_bulb_stamped_series_reads_the_covered_interval_month`,
  `monthly_average_dry_bulb_incomplete_or_non_native_series_is_none`,
  `monthly_average_dry_bulb_rejects_a_truncated_final_month`,
  `monthly_average_dry_bulb_reads_epw_minute_sixty_as_the_hour_end`,
  `monthly_average_dry_bulb_reads_epw_subhourly_closing_minutes`,
  `ceiling_fan_months_use_the_strict_63f_threshold`),
  `crates/hares-input/src/hpxml/resolve_loads.rs`
  (`ceiling_fan_label_energy_use_precedes_efficiency_and_defaults_to_42_6_w`,
  `ceiling_fan_omitted_count_uses_raw_bedrooms_plus_one`,
  `ceiling_fan_with_zero_residents_emits_a_zero_energy_spec`,
  `ceiling_fan_omits_month_multipliers_when_no_extension_array_is_declared`,
  `ceiling_fan_reads_its_extension_and_rejects_invalid_multipliers`),
  `crates/hares-input/src/schedule_resolve.rs`
  (`ceiling_fan_tier1_reproduces_the_cooling_month_design_levels`,
  `ceiling_fan_tier2_uses_explicit_months_then_the_climate_mask`,
  `ceiling_fan_tier3_default_profile_takes_the_climate_mask_without_mutating_it`,
  `ceiling_fan_explicit_power_override_stays_authoritative_without_weather`,
  `ceiling_fan_missing_weather_fails_closed_on_the_column_tier`,
  `non_fan_loads_ignore_the_ceiling_fan_climate_context`),
  `crates/hares-core/src/dwelling/mod.rs`
  (`dwelling_assembly_scales_the_ceiling_fan_by_the_weather_cooling_months`),
  `crates/hares-core/tests/unavailable_periods.rs`
  (`power_outage_stops_the_ceiling_fan`), and
  `crates/hares-input/tests/unavailable_period_rows.rs`
  (`ceiling_fan_design_level_keeps_pre_period_mean_and_climate_duty`).

---

## D-058: HPXML PV systems default to roof/ground NOCT, physical IAM, and the PVWatts inverter

- **Quantity:** the optical, thermal, and inverter defaults an HPXML
  `<PVSystem>` resolves to when optional fields are omitted.
- **Reference behavior:** OpenStudio-HPXML / EnergyPlus PVWatts defaults a
  roof array to `RoofMounted` (NOCT 49 C) and a ground array to `OpenRack`
  (NOCT 45 C), applies incidence-angle attenuation to beam, sky-diffuse, and
  ground-reflected irradiance, and converts DC to AC through the NREL PVWatts
  part-load efficiency curve with a 1.10 DC:AC ratio when no inverter rating
  is declared. OCHRE's `PV` model uses a flat 0.96 scalar efficiency and a
  1:1 DC/AC default.
- **HARES behavior (since this change):** HPXML `Roof` or omitted `<Location>`
  resolves to `array_type: "RoofMounted"` and `Ground` or `Other` to
  `array_type: "OpenRack"`, with `noct_c: None` so the array type derives the
  NOCT (49 C and 45 C). `Other` maps to open rack because OpenStudio-HPXML
  branches only on roof versus ground. Every HPXML array resolves to the
  existing `PvIamConfig::Physical` with `n = 1.526` for `Standard`,
  `ThinFilm`, or omitted `<ModuleType>` and `n = 1.3` for `Premium`,
  `k_per_m = 4.0`, `thickness_m = 0.002`. That De Soto Fresnel beam curve
  paired with the Brandemuehl-Beckman effective diffuse and ground angles
  follows the PVWatts v7/v8 optical approach; its diffuse and ground IAM is
  about 0.5 % below the 2014 PVWatts v5 diffuse modifier. The cell
  temperature remains the steady-state SAM-NOCT model rather than PVWatts's
  transient cell-temperature filter, which is a documented residual. A
  resolved inverter efficiency at or below 0.995 (including the omitted
  default 0.96) resolves to `inverter_model: PvWatts { nominal_efficiency,
  dc_ac_ratio: 1.10 }` with `inverter_efficiency: None`; the 0.995 bound
  keeps the curve's peak efficiency at or below unity (First Law). The
  inverter AC rating stays the explicit `<MaxPowerOutput>` when present and
  otherwise derives `total_dc / dc_ac_ratio` through
  `PvConfig::effective_inverter_capacity_w`, keeping dwelling overrides safe.
  An explicit HPXML efficiency in `(0.995, 1.0]` falls back to the flat scalar
  `inverter_efficiency` with a structured warning naming the PV system and
  the First-Law bound; non-finite, non-positive, above-one, or unparseable
  values fail closed. Direct `PvConfig`, `DcPvConfig`, and Python `PV(...)`
  defaults stay 0-ULP unchanged. Where one HPXML `<Inverter>` is shared by
  multiple `<PVSystem>` entries (`base-pv-battery.xml`), HARES resolves each
  system as its own typed PV equipment with its own derived inverter rating,
  so a shared multi-PV-system inverter residual remains.
- **Justification:** class (a). OpenStudio-HPXML / EnergyPlus PVWatts is the
  authoritative residential PV reference and its roof/ground NOCT, physical
  incidence-angle attenuation, and part-load inverter curve are physically
  deeper than OCHRE's flat scalar path. HARES reuses its existing physical
  IAM and lowers the PVWatts curve algebraically into the existing Sandia
  quadratic, so no new runtime curve variant or hot-loop branch is added.
- **Measured impact:** `consumer_shape_900s` PV generation 10492.8616 to
  9938.3143 kWh, net energy 1665.9524 to 2220.4996 kWh, peak export 4.8326
  to 4.7676 kW, and renewable fraction 0.8630 to 0.8174.
  `der_pv_battery_900s` PV generation 214.8801 to 206.8020 kWh, net energy
  -55.6711 to -47.4386 kWh, net battery end-use energy (positive net charging,
  `total_energy_kwh.per_end_use.battery`) 2.4544 to 2.6089 kWh, and round-trip
  efficiency 0.94984 to 0.94855. `der_pv_battery_ev_900s` PV generation
  155.0391 to 148.7685 kWh, net energy 76.3125 to 82.7286 kWh, and net battery
  end-use energy 2.4677 to 2.6132 kWh. `fleet_mixed_offset` home 2
  PV generation 63.7838 to 56.9125 kWh and net energy 173.6220 to 180.4933
  kWh. `resstock_2025_fleet` stays bitwise identical and untouched: its
  affected home is excluded from the aggregate fold because a pre-existing
  attic-geometry warning marks it degraded. Five moved manifests
  (`consumer_shape_900s`, `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `fleet_mixed_offset`, and `fleet_same_offset_300s`) are re-captured with
  `git_dirty: false`; the other seven, including `resstock_2025_fleet` and
  `full_year_900s_dst` under the `dst` feature, are 0-ULP unchanged. All 13
  Rust OCHRE parity fixtures and the Python OCHRE parity suite pass with zero
  regressions and no tolerance widening; `CHECKPOINT_VERSION` stays at `36`.
- **Pinning tests:** `crates/hares-input/src/hpxml/resolve_der.rs`
  (`pv_location_maps_to_hpxml_array_type_and_noct`,
  `pv_module_type_selects_physical_iam_refractive_index`,
  `pv_inverter_defaults_to_pvwatts_with_derived_capacity`,
  `pv_explicit_inverter_capacity_and_efficiency_use_pvwatts`,
  `pv_idealized_inverter_efficiency_falls_back_to_scalar_with_warning`,
  `pv_invalid_inverter_efficiency_fails_closed`),
  `crates/hares-equipment/src/pv/inverter.rs`
  (`pvwatts_matches_the_energyplus_inverter_equation_on_delivered_ac`,
  `pvwatts_dc_from_ac_round_trips_across_the_curve`,
  `pvwatts_rejects_out_of_range_parameters`,
  `pvwatts_serde_defaults_round_trip_and_reject_unknown_fields`,
  `resolved_models_evaluate_without_allocating`),
  `crates/hares-equipment/src/pv/config.rs`
  (`the_effective_active_rating_uses_the_pvwatts_dc_ac_ratio_when_capacity_is_omitted`,
  `pvwatts_derives_the_active_rating_from_the_summed_array_capacity`,
  `validate_enforces_the_pvwatts_va_floor_for_derived_and_explicit_ratings`,
  `validate_rejects_invalid_pvwatts_parameters`,
  `pv_config_round_trips_a_pvwatts_inverter_model`),
  `crates/hares-equipment/src/pv/tests/electrical_pipeline.rs`
  (`pvwatts_rating_unifies_ac_curve_va_and_droop_base`,
  `pvwatts_omitted_apparent_rating_follows_the_effective_active_rating`,
  `pvwatts_checkpoint_restore_keeps_the_derived_rating`), and
  `crates/hares-core/tests/pv_optics.rs`
  (`hpxml_pv_defaults_attenuate_a_nine_kw_horizontal_array_end_to_end`,
  `hpxml_idealized_inverter_efficiency_falls_back_with_a_dwelling_warning`).

---

## D-059: Declared assembly R-values strip the OpenStudio-HPXML standard AirFilm sum, not OCHRE's two-constant convention

- **Quantity:** the combined standard air-film resistance subtracted from a
  declared HPXML `AssemblyEffectiveRValue` for envelope LUT row selection
  and layer scaling, and for `RCPath::FallbackR` material-R stripping.
- **Reference behavior:** OCHRE reduces every boundary to two coarse
  constants: 0.1585 m²·K/W for walls and roofs (the catch-all), and 0.2642
  m²·K/W for a hardcoded floor/ceiling boundary-name list, ignoring actual
  boundary type, tilt and roof pitch, `FloorOrCeiling`, and exterior versus
  inter-zone adjacency. HARES previously inherited those two constants on
  the LUT path, while the `FallbackR` path subtracted runtime
  convection-only films (`r_film_int + r_film_ext`) from the
  film-inclusive declared R and silently clamped non-positive remainders
  to `1e-6`.
- **HARES behavior (since this change):** a single-source OpenStudio-HPXML
  v1.9 (`materials.rb`) combined standard `AirFilm` helper in
  `crates/hares-physics/src/film_coefficients.rs` is keyed by boundary
  type, tilt, `FloorOrCeiling`, and exterior adjacency. It uses
  `Outside` 0.197, `Vertical` 0.68, `FlatEnhanced` 0.61, `FlatReduced`
  0.92, and the exact exponential sloped-roof correlations
  `0.002 * exp(0.0398 * pitch_deg) + 0.608` and
  `0.32 * exp(-0.0154 * pitch_deg) + 0.6` averaged by `AirFilmRoof`, with
  `libm::exp` and per-face conversion to SI before summing. Production
  boundary assembly computes the sum once per boundary and, for a declared
  assembly R, passes it into both LUT row selection and layer scaling
  (`k = (declared R - standard films) / sum(row layer resistances)`), and
  `RCPath::FallbackR` strips the
  same sum (`declared - standard_films`). A `NominalRValue` layer sum is
  already material-only and selects against the row's material R with no
  film adjustment. A non-finite declared R fails
  closed naming the boundary and value; a non-positive remainder fails
  closed with an error that also names the film sum. The legacy LUT
  `lookup`, `lookup_with_policy`, and `convention_films` wrappers keep the old
  two-constant convention for existing callers only. Usable explicit material
  layers, fenestration Step 1, ISO 13370 slabs, and typed or ground-coupled
  foundation walls remain untouched; the stale `boundary_rc.rs` comment now
  states `fallback_r_m2_k_w` is material-only with runtime films added
  once.
- **Justification:** class (a) against OCHRE with a class (b) component.
  OpenStudio-HPXML is the authoritative HPXML assembly-R convention, and
  OCHRE's two constants ignore the boundary geometry and adjacency that the
  declared assembly R includes; HARES's `FallbackR` convention also
  subtracted the wrong film basis and clamped a physically impossible
  remainder instead of rejecting it. HARES follows the deeper reference.
- **Measured impact:** all 12 committed golden manifests moved against
  `11f7344a2` and were re-captured with `git_dirty: false` and no unchanged
  manifest: the 11 default-selected
  `consumer_shape_900s`, `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`,
  `fleet_same_offset_300s`, `full_year_hourly`,
  `leap_year_february_900s`, `month_boundary_billing_3600s`,
  `resstock_2025_fleet`, and `weather_wrap_900s`, plus the `-F dst`
  `full_year_900s_dst`. Representative movements: `full_year_hourly`
  heating `8340.5386` to `8336.6529 kWh`, cooling `624.7902` to `624.3959
  kWh`, opaque conduction `-3269.4690` to `-3266.6695 kWh`, and gross
  consumption `9225.4731` to `9225.1502 kWh`; `full_year_900s_dst` heating
  `10173.1431` to `10160.3584 kWh`, cooling `422.6149` to `411.7567 kWh`,
  gross consumption `11165.6299` to `11159.1019 kWh`, cooling COP
  `2.6779` to `2.6868`, comfort hours `8674.5` to `8671.5`, and unmet
  load hours `85.5` to `88.5`; `consumer_shape_900s` heating `2245.4728`
  to `2352.2412 kWh`, cooling `3358.0484` to `3299.0977 kWh`, gross
  consumption `12158.8139` to `12140.6761 kWh`, comfort hours `8670.0` to
  `8680.5`, and unmet load hours `90.0` to `79.5`;
  `fleet_mixed_offset` home heating `925.5424` to `924.5449` (home 0),
  `69.0156` to `69.2354` (home 1), and `84.5400` to `88.8350 kWh` (home 2);
  `fleet_same_offset_300s` heating moved on all three homes (`49.2433` to
  `49.1648`, `43.0216` to `42.9610`, `38.0917` to `38.0261 kWh`);
  `economizer_shoulder_season` heating `226.5990` to `226.4815 kWh` and
  cooling `21.8243` to `21.8329 kWh`; `der_pv_battery_900s` cooling
  `2.5876` to `2.5873 kWh`; `der_pv_battery_ev_900s` heating `8.0770` to
  `8.0734 kWh` and cooling `20.1884` to `20.1643 kWh`;
  `leap_year_february_900s` heating `195.3672` to `195.2981 kWh`;
  `month_boundary_billing_3600s` heating `679.6496` to `679.3453 kWh`;
  `weather_wrap_900s` heating `287.7305` to `287.6099 kWh` and gross
  consumption `232.4428` to `232.3767 kWh`; and `resstock_2025_fleet`
  moved its aggregate product columns (indoor temperature, electric and
  reactive power, cooling, water heating, and unmet load). All 13 Rust parity
  fixtures pass their 70 derived checks with no tolerance or reference change;
  the `resstock_bldg0112631_24h` recorded checks stay within their unchanged
  2% records (`59.2372` to `59.3380 kWh` HVAC energy, `13.3640` to `13.5399
  kWh` annual water-heater energy, peak HVAC power unchanged at `0.9210
  kW`). Python OCHRE parity passes with 62 passed and the 10 existing
  declared xfails; its 24 h HARES records stay within the unchanged 2%
  bound (heating `24.3841` to `24.3788 kWh`, total `45.7915` to `45.7862
  kWh`, water heating `11.3668` unchanged). All 10 active BESTEST cases
  are 0-ULP bitwise unchanged (explicit material layers) and pinned in
  `tests/bestest/mod.rs`; `CHECKPOINT_VERSION` stays at `36`. The
  `cz4a_ashp_hpwh` pinned diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) re-captures
  with the same declared-R movement (60 of 60 data rows move; first step
  `zone1_temp_c` 17.9885 to 17.9886, `zone2_temp_c` -4.0957 to -4.0977,
  last step `electrical_net_w` 3194.8876 to 3194.0698 W).
- **Pinning tests:** `crates/hares-physics/src/film_coefficients.rs`
  (`openstudio_hpxml_standard_air_film_oracles`,
  `standard_air_film_dispatches_by_boundary_type_and_exterior_adjacency`,
  `standard_air_film_dispatches_by_tilt_floor_or_ceiling_and_adjacency`),
  `crates/hares-input/tests/envelope_lut_tests.rs`
  (`standard_film_sum_drives_nearest_row_selection_and_wrappers_keep_the_legacy_convention`,
  `standard_film_sum_drives_high_r_minimal_fallback`),
  `crates/hares-core/src/dwelling/envelope_lut.rs`
  (`standard_air_film_mapping_reaches_fallback_material_r`,
  `declared_r_at_or_below_standard_films_fails_closed_on_both_paths`,
  `fallback_r_with_unusable_material_layers_uses_standard_film_contract`,
  `declared_r_below_standard_films_leaves_ground_foundation_wall_untouched`,
  `non_finite_r_value_fails_closed_before_name_fallbacks`),
  `crates/hares-core/src/dwelling/conversions.rs`
  (`declared_r_below_standard_films_leaves_other_paths_untouched`,
  `valid_assembly_r_value_produces_correct_fallback_r`),
  `crates/hares-core/tests/envelope_assembly_r.rs` (the LUT scaling and
  film-sum rejection tests), `tests/bestest/mod.rs` (`zero_ulp_pin`), and
  `frame_golden compare-all` (default and `-F dst`).

---

## D-060: Residual ideal cooling condenses against the 10 C ideal supply air

- **Quantity:** whether the virtual residual that serves an unserved cooling load removes latent moisture or is sensible-only.
- **Reference behavior:** OpenStudio-HPXML's ideal air system supplies air at 10 C (`hvac.rb:1445-1464`) and EnergyPlus suppresses ideal cooling flow when the zone is within `HVAC::SmallTempDiff` (`DataHVACGlobals.hh:86-89`, 1e-5 K) of it; OCHRE has no residual ideal load path and scales only its results by `space_fraction`.
- **HARES behavior (since this change):** `residual_ideal_cooling_delivery` (`crates/hares-core/src/dwelling/sequential_hvac.rs`) derives the supply mass flow from the served sensible residual and the zone-to-10-C difference with HARES's canonical moist-air constants, then condenses the excess of the zone humidity ratio over the 10 C saturated humidity ratio at `LATENT_HEAT_VAPORISATION_0C_J_KG`. The step pipeline writes the latent share to the thermal port and, when a matching declared humidity accumulator is present, the matching moisture mass flow to the zone humidity port before advancing the observer snapshot. Heating and dry air deliver no latent; a zone at or below `10 C + 1e-5 K` receives neither sensible nor latent residual cooling, and non-finite or invalid cooling-zone state fails closed to zero delivery.
- **Justification:** class (a). EnergyPlus and OpenStudio-HPXML are the authoritative ideal-supply references; a partial-fraction cooling residual that is sensible-only leaves the served moisture balance short and collapses the assembled Room AC's effective SHR.
- **Measured impact:** the eight cooling-active golden manifests re-capture and the four zero-cooling manifests stay bitwise identical in the default `frame_golden compare-all` run; `-F dst` selects only `full_year_900s_dst`. The exact movements are in `docs/python.md` under "Numeric changes". `DefaultsDigest` is unchanged and `CHECKPOINT_VERSION` stays `36`.
- **Pinning tests:** the `sequential_hvac` unit tests (`residual_ideal_cooling_delivery` exact 10 C formula, dry and cutoff guards, fail-closed inputs), `crates/hares-core/tests/hvac_load_fraction_assembly.rs` (`partial_fraction_room_ac_conserves_served_cooling_and_moisture`, `partial_cooling_residual_conserves_moisture_in_both_humidity_solver_branches`, `cooling_residual_uses_served_zone_state_across_port_and_environment_ordering`, `cooling_residual_is_not_attributed_to_the_next_equipment_observation`, and `committed_resstock_2025_partial_fraction_room_ac_homes_restore_shr_sensible_and_moisture`), and `frame_golden compare-all`.

---

## D-061: Cooling `IdealCapacity` is inverted as signed net sensible demand across every DX class and `IdealHvac`

- **Quantity:** what `ControlSignal::IdealCapacity` means for cooling and how equipment converts it to coil capacity when coil SHR is below one or fan heat is nonzero.
- **Reference behavior:** OCHRE solves ideal capacity across the duct split and inverts the served-zone demand with `shr - eir * fan_power_ratio` for cooling (`vendors/OCHRE/ochre/Equipment/HVAC.py:411-429`), reporting `delivered_heat = capacity * shr + fan_power` (`HVAC.py:543`). HARES's previous cooling ideal path treated the request as total coil capacity, so it over-sized latent and under-delivered net sensible whenever SHR was below one or fan heat was nonzero.
- **HARES behavior (since this change):** `ControlSignal::IdealCapacity` remains signed post-DSE served-zone net sensible watts. `crates/hares-equipment/src/hvac/ideal_cooling.rs` solves the exact piecewise inverse of `D(T, s, E, H) = s * max(T - E, 0) + min(T, E) - H` across single-speed and below-low cycling, variable-speed ideal (the exact bracket root of `N(f) = request` with `T = b(f)` clamped to the capacity ceiling, covering free-cooling, capped, and DX-plus-economizer pieces and selecting the lowest-stage root on a non-monotonic bracket), and discrete multi-stage ideal modes (including economizer free-cooling and DX crossings and the distinct single-speed and multi-stage cap-versus-startup order) for all six DX cooling classes (`AirConditioner`, `RoomAC`, `ASHP Cooler`, `MSHP Cooler`, `GSHP Cooler`, `WSHP Cooler`), using stack-bounded stage `CoilResult`s, the cubic blower affinity law, a non-mutating startup preview, and the post-economizer compressor runtime fraction. `IdealHvac` applies the same `shr - rated_eir * fan_power_ratio` inversion in `step_inner` for ideal-capacity cooling, giving 0-ULP parity at the default `shr = 1.0, fan_power_ratio = 0.0`; its `THERMAL_OUTPUT_W` is fan-inclusive (`coil_w + fan_heat_w`). `save_state` persists the current signed band-resolved request directly, including across an immediate restore and re-save, and checkpoints persist the source step's delivered capacity, fan heat, operating mode, and runtime ideal-capacity mode so restore reproduces the sensible and latent split and fan-heat accounting for ideal and curve-corrected non-ideal steps alike. `IdealHvac` checkpoints advance from version `2` to `3` to refuse earlier gross-capacity payloads rather than reinterpret them.
- **Justification:** class (b). HARES's cooling ideal-capacity path was defective relative to the net-sensible dispatch contract and the OCHRE and EnergyPlus delivery identity; the exact inversion restores served-zone closure without changing the signed `IdealCapacity` contract or any non-ideal cycling path.
- **Measured impact:** the eight cooling-active golden manifests re-capture and the four zero-cooling manifests stay bitwise identical in the default `frame_golden compare-all` run; `-F dst` selects only `full_year_900s_dst`. The exact movements are in `docs/python.md` under "Numeric changes". `AC_CHECKPOINT_VERSION` stays `7`, `IDEAL_HVAC_CHECKPOINT_VERSION` advances from `2` to `3`, all 13 Rust OCHRE parity fixtures and the Python 48 h trace are unchanged, and `whole_step_allocation` stays at zero hot-step allocations.
- **Pinning tests:** `crates/hares-equipment/src/hvac/ideal_cooling.rs` algebraic proofs, `crates/hares-equipment/src/hvac/air_conditioner.rs` and `ideal_hvac.rs` ideal-capacity and checkpoint-restore tests, `crates/hares-equipment/tests/hvac_tests.rs` six-class wrapper test, `crates/hares-core/tests/hvac_load_fraction_assembly.rs` committed ResStock Room AC run, `crates/hares-core/tests/whole_step_allocation.rs`, `cargo nextest run -p hares-core --test parity --locked`, and `frame_golden compare-all`.

---

## D-062: Room AC carries no separate blower draw by default

- **Quantity:** whether a Room AC's electric input carries a separate blower draw in addition to the fans already included in its whole-unit EER/CEER rating.
- **Reference behavior:** OCHRE's air-conditioner class reads `Rated Auxiliary Power (W)` into `fan_power_per_flow_rate` and reports a separate `fan_power` beside the compressor draw (`vendors/OCHRE/ochre/Equipment/HVAC.py:148-153`, `:514-520`, `:543-560`), including for `RoomAC` (`HVAC.py:1080-1089`).
- **HARES behavior (since this change):** `RoomAcConfig.fan_power_w_per_m3_s` is optional; an absent value resolves to `0.0` in `CoolingCore::init_from_typed`, so the whole-unit EER/CEER rating carries the fans and `FAN_KW` and `FAN_HEAT_W` are zero. An explicit finite non-negative SI value is validated by the config and honored, and initialization assigns it unconditionally so re-initialization clears any prior override. Central air conditioners and heat pumps keep their configured fan power and design airflow.
- **Justification:** class (b). The previous generic forced-air blower default double-counted fan power already included in the Room AC nameplate rating; the zero default matches the rating boundary while keeping an explicit SI override for callers that want a separate draw.
- **Measured impact:** the eight cooling-active golden manifests re-capture and the four zero-cooling manifests stay bitwise identical in the default `frame_golden compare-all` run; `-F dst` selects only `full_year_900s_dst`. The exact movements are in `docs/python.md` under "Numeric changes". No Python API or `.pyi` stub changes, `DefaultsDigest` is unchanged, and the 13 Rust OCHRE parity fixtures remain green.
- **Pinning tests:** `crates/hares-equipment/src/hvac/cooling_config.rs` round-trip, schema, and validation tests, `crates/hares-equipment/src/hvac/air_conditioner.rs` default-zero and explicit-override tests, `crates/hares-equipment/tests/hvac_tests.rs` Room AC reactive-power and zero-fan invariant tests, `crates/hares-input/src/hpxml/resolve_hvac.rs` and `crates/hares-python/src/py_hvac.rs` producer tests, `crates/hares-core/tests/hvac_load_fraction_assembly.rs` committed ResStock run, and `frame_golden compare-all`.

---

## D-063: HPXML `ConnectedDevice` metadata gates remote demand response; the references ignore it

- **Quantity:** whether a dwelling's thermostat connectivity and remote demand-response addressability are modeled and whether they gate active demand-response dispatch.
- **Reference behavior:** HPXML 4.x defines optional `HVACControl/ConnectedDevice` with required `IsConnected` and optional `DemandResponseCapability`, but OCHRE does not read those elements and has no per-unit controller connectivity, wiring or remote addressability state; its demand-response signals apply to every served HVAC unit. HARES previously ignored the elements as well and had no persistent controller metadata.
- **HARES behavior (since this change):** `resolve_hvac` parses `<ConnectedDevice>` once under `find_hvac_control` and propagates `HvacControllerMetadata` through `EquipmentConfig.hvac_controller` to every thermostat-owning unit. Missing `ConnectedDevice` resolves to unspecified connectivity; `IsConnected=false` resolves to `Conventional` (always effectively not addressable); `IsConnected=true` resolves to `Smart` with `Addressable`, `NotAddressable` or `Unspecified` from `DemandResponseCapability`, and malformed or contradictory declarations fail closed as HPXML parse errors. `ControlType` is ignored and line voltage is never inferred. Persistent controller metadata, with `Conventional + Addressable` unrepresentable by construction, is queryable and mutable through `Dwelling.hvac_controller`, `Dwelling.update_hvac_controller` and `Dwelling.update_all_hvac_controllers`, which validate every target read-only before mutating and never perturb physics, setpoints, timers or active demand-response state. Only an active `DemandResponse` signal is gated: an explicit `NotAddressable` unit rejects named validation and dispatch, while a statically supported, numerically valid broadcast `ByEndUse` active demand-response signal skips it as structured expected non-delivery without a warning, rejection or priority-ledger entry, recording the transient `dr_non_addressable_signals` count and per-equipment `remote_dr_addressable` telemetry and observation channels. On equipment that otherwise supports the signal, `DRLevel::Normal` and zero duration always pass the addressability gate as releases, and legacy unspecified controllers keep accepting demand response.
- **Justification:** class (c). HPXML 4.x is the authoritative input contract for the input fields, and OCHRE's control layer has no notion of per-unit remote enrollment or its broadcast partial-delivery semantics. Treating an explicitly not-addressable unit as an expected non-participant instead of a recurring equipment fault follows the OpenADR partial-delivery model, while legacy unspecified metadata keeps existing homes bitwise unchanged.
- **Measured impact:** no physics changes: every pre-existing fixture used by the golden manifests lacks `<ConnectedDevice>` and resolves to unspecified metadata, all golden manifests remain 0-ULP identical in the default and `-F dst` runs, and all pre-existing parity fixtures are unchanged. Global `CHECKPOINT_VERSION` stays `36`, while the six per-equipment HVAC checkpoint versions advance for the persisted controller and band fields (`BASEBOARD` `3 -> 4`, `FURNACE` `4 -> 5`, `BOILER` `5 -> 6`, `AC` `7 -> 8`, `HEATER` `8 -> 9`, `IDEAL_HVAC` `3 -> 4`). Python exposes the live controller read-back, mutation methods, broadcast `queue_end_use_control`, strict TypedDicts and telemetry readers.
- **Pinning tests:** `crates/hares-input/src/hpxml/resolve_hvac/tests/connected_device_tests.rs`, `crates/hares-types/src/hvac_controller.rs`, `crates/hares-core/src/dwelling/controller.rs`, `crates/hares-core/tests/{resolved_model,blueprint_validate,checkpoint_resume,thermostat_band,dr_event_compliance,dispatch_ordering_regressions,observation_alloc,named_control_wiring_regressions,replay}.rs`, `crates/hares-equipment/src/hvac/` controller and checkpoint tests, and `tests/python/{test_py_equipment_mutation,test_resolved_model,test_blueprint_validate,test_py_control,test_py_dwelling,test_checkpoint_resume,test_py_public_api}.py`.

---

## D-064: Exterior opaque surfaces use terrain- and height-corrected dynamic DOE-2 convection with a certified skin solve

- **Quantity:** the exterior convective film and exterior skin temperature of
  outdoor-facing opaque surfaces, and the resulting envelope and HVAC loads.
- **Reference behavior:** OCHRE freezes the exterior film from its construction
  table and uses a clamped iterative skin solve; the terrain and surface centroid
  height do not enter its exterior convection. EnergyPlus resolves the exterior
  film per timestep from terrain-corrected local wind, windward/leeward MoWITT
  forced convection, TARP buoyancy, and surface roughness, and closes the outside
  face heat balance with a bounded root solve.
- **HARES behavior (since this change):** the site terrain class is resolved
  before boundary conversion (`D-008`), each surface's exterior centroid height
  follows OpenStudio-HPXML geometry and EnergyPlus `DataSurfaces.cc` semantics,
  and the static baseline exterior film uses the terrain- and height-corrected
  annual-average local wind with DOE-2 MoWITT/TARP composition and the ASHRAE
  2005 material roughness mapping (`D-010`). Per step the solver evaluates
  live DOE-2 convection (`3.26 * V^0.89` windward/horizontal, `3.55 * V^0.617`
  leeward, with EnergyPlus's inclusive 90.001 degree windward-incidence
  boundary, dynamic TARP buoyancy from signed `cos(tilt)` and live
  surface-to-air difference, and the roughness multiplier). Eliminated-skin
  surfaces solve the exact solar, longwave, and convection balance with the
  allocation-free `safeguarded_newton_with_stats_early_certification` kernel in
  the signed cube-root coordinate `y = cbrt(T_s - T_air)` via pinned
  deterministic `libm::cbrt`, with `DeltaQ_conv(T_s)` in both the residual and
  the injected flux, zero A-matrix rebuilds, and zero hot-loop allocations;
  eliminated-skin damping above the 0.15 dimensionless feedback-gain threshold
  (evaluated in `build_coupling` against the active flow model's `B_eff`)
  enters the semi-implicit diagonal as a zero-at-fixed-point coupling so steady
  injection is unchanged while high-wind light nodes stay linearly stable;
  direct-node surfaces evaluate full `T^4` LWR diagnostics, linearised
  radiative coupling, and live convection via `libm::cbrt` (with exact-bit
  memoization on `(t_ext, t_sky, wind_speed, wind_dir, t_node)`), inject
  `DeltaG * (T_air - T_node)` explicitly, and keep only positive radiative
  damping in the semi-implicit coupling. Per-step infiltration coupling spreads
  over the full zone-input `B_eff` column (`stepping.rs`), removing the `O(dt)`
  bias on small-capacitance zones. Outdoor fenestration now shares the live
  exterior balance with the site-average combined film baseline and the
  Woodbury conductance residual (D-023, D-026); design-day sizing uses that
  site-average baseline `u_base` instead of the NFRC 5.5 m/s rated `U`
  because the sizing API takes no design-day wind speed. The `T_sky`
  estimation, the opaque-surface default exterior LWR emissivity 0.9, and the
  checkpoint, snapshot, and
  fleet envelope versions (`40`, `9`, `3`) are unchanged. The ground models
  (`D-018`, `D-043`, `D-048`) and the declared assembly-R film convention
  (`D-059`) are unchanged.
- **Justification:** class (a). EnergyPlus and OpenStudio-HPXML are the
  authoritative residential envelope references for the exterior face heat
  balance, while OCHRE's frozen film ignores live wind direction, height, and
  surface temperature; HARES follows the live reference and keeps the static
  baseline consistent with the same composition.
- **Measured impact:** all 12 committed golden manifests moved relative to
  `dd5cd4c8a` and were re-captured from a clean detached worktree at
  `59c7892db` (`git_dirty: false`, with all 12 identical under default and
  `-F dst` `compare-all`): the 11 default-selected `consumer_shape_900s`,
  `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`,
  `fleet_same_offset_300s`, `full_year_hourly`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, `resstock_2025_fleet`, and
  `weather_wrap_900s`, plus the `-F dst` `full_year_900s_dst`. Representative
  movements from `dd5cd4c8a`: `full_year_hourly` gross consumption `9233.0695`
  to `9332.7577 kWh` and cooling COP `1.3234` to `1.4565` (comfort `8552.0`
  and unmet `208.0 h` unchanged); `full_year_900s_dst` gross consumption
  `11097.4653` to `11281.3761 kWh`, cooling COP `2.6820` to `2.6960`, heating
  COP `2.0020` to `2.0024`, comfort `8677.0` to `8665.5 h`, and unmet `83.0`
  to `94.5 h`; `consumer_shape_900s` gross consumption `12153.7531` to
  `12291.6335 kWh`, cooling COP `2.3863` to `2.4299`, comfort `8680.5` to
  `8671.0 h`, and unmet `79.5` to `89.0 h`; `fleet_same_offset_300s` home net
  energy `36.6002` to `38.3815`, `47.4467` to `48.4733`, and `39.7078` to
  `41.5391 kWh`; and `resstock_2025_fleet` moved its 8 aggregate product
  columns. All 13 Rust parity fixtures pass; `cz4a_ashp_hpwh_active`
  unconditioned attic residual moved `1.017` to `1.251 C`, inside the fixture's
  `1.4 C` measured-residual band for the calm-wind TARP natural branch at 0.0
  m/s first-hour wind versus the static wind-averaged film (D-064), and the
  `resstock_bldg0112631_24h` recorded HVAC actual moved `59.2372` to `57.1752
  kWh` with peak HVAC power moving `0.9210` to `0.9207 kW` and water heating
  unchanged. The conditioned comparison against OCHRE is diagnostic for the
  attic: OCHRE freezes the attic-roof exterior film at `0.067285 m^2*K/W`
  (`h_ext = 14.8622 W/(m^2*K)`), so the warm-season attic MAE against that
  reference moved from 1.62 to 3.73 C in spring and from 2.07 to 4.57 C in
  summer; the remaining baseline residual also carries the deliberate
  divergences recorded in D-008, D-009, D-010, D-025, and D-031.
  `tests/conditioned_oracle.rs` no longer gates on an OCHRE attic MAE: it
  enforces ideal-mode scheduled comfort-band and setpoint tracking,
  dynamic-mode setpoint telemetry, seasonal HVAC activation, and physical attic
  coupling invariants, while the attic equations are pinned against an
  independent EnergyPlus/ASHRAE steady-state balance in
  `attic_steady_state_matches_energyplus_surface_and_zone_balances`. That check
  claims equation-level fidelity to EnergyPlus and OpenStudio-HPXML
  correlations plus independent balance closure; no whole-house EnergyPlus
  simulation was run for comparison. All 10 active BESTEST cases are re-pinned
  exactly; the ASHRAE 140 Annex B8 bands are unchanged. Out-of-band metrics
  carry measured drift baselines: case 195 heating `3806.9` against floor
  `3951`, case 395 heating `4521.7` against floor `4565`, case 600 heating
  `4862.9` against ceiling `4504`, case 640 heating energy `3104.3` against
  ceiling `2682`, case 900 heating `1937.7` against ceiling `1814`, case 920
  heating `4001.1` against ceiling `3607`, case 950 cooling `784.7` against
  ceiling `707`, case 600FF peak `72.52` against ceiling `68.4`, and case 900FF
  minimum `-0.267` against floor `0.6`; cases 600, 640, and 920 cooling, 650
  cooling, 900 cooling, and 900FF peak are in band. Python OCHRE parity passes
  (62 passed, 10 strict xfails across `-m ochre`): the 24 h HARES records move
  `22.8496` to `21.8109 kWh` heating and `44.2570` to `43.2183 kWh` total with
  water heating `11.3668 kWh` unchanged, and the 48 h thermal trace moves
  `22.4363` to `20.4142 kWh` heating. The cz4a diagnostics snapshot moves first
  step `zone1_temp_c` `17.9886` to `17.9895`, `zone2_temp_c` `-4.0977` to
  `-4.0088`, and `opaque_solar_lwr_w` `-10145.9` to `-10195.6 W`, with last
  step `electrical_net_w` `2820.0071` to `2810.4949 W`. The paired release
  benchmark against `dd5cd4c8a` (three interleaved rounds, median head/base
  ratios) measures `thermal_step/full_step_6_surfaces_15min` `1.1528` (`406.9`
  to `469.1 ns`), `prepare_solve_integrate/six_surfaces_15min` `1.1629`
  (`406.6` to `471.0 ns`), `window_distribution/four_window_zone_15min`
  `0.9900` (`452.4` to `447.0 ns`), `single_building/30_day` `1.1289` (`388.6`
  to `435.8 ms`), and `single_building/1_year` `1.1380` (`4.332` to `4.926 s`),
  all within the 20 percent release ceiling. `CHECKPOINT_VERSION` stays at `36`
  and the thermal snapshot and fleet envelope versions are unchanged.
- **Pinning tests:** `crates/hares-physics/src/film_coefficients.rs`
  (`live_exterior_convection_matches_finite_difference_derivative`,
  `live_exterior_convection_uses_signed_cos_tilt_for_buoyancy_branch`,
  `live_exterior_convection_zero_delta_handles_derivative_singularity`,
  `live_forced_convection_switches_between_windward_and_leeward`,
  `grazing_wind_at_the_windward_boundary_uses_the_windward_branch`),
  `crates/hares-envelope/tests/exterior_skin_balance.rs` (the real-wall
  balance, wind sensitivity, crossover, transient, window-live-film
  diagnostics, and fail-closed tests),
  `crates/hares-core/src/dwelling/solver_builder.rs`
  (`exterior_surface_info_carries_terrain_wind_roughness_and_baseline_film`),
  `crates/hares-core/src/dwelling/envelope_lut.rs` (terrain/height baseline
  tests), `crates/hares-envelope/src/thermal_solver/longwave.rs` (skin solver,
  direct-node exact-bit memo, and observe diagnostics tests),
  `crates/hares-envelope/tests/multi_zone_coupling.rs`
  (`attic_steady_state_matches_energyplus_surface_and_zone_balances`,
  `attic_infiltration_balance_is_timestep_independent`,
  `multi_zone_infiltration_balance_is_timestep_independent`),
  `crates/hares-envelope/src/thermal_solver/mod.rs`
  (`infiltration_coupling_spreads_the_input_column_response_and_snapshots`),
  `tests/structural_envelope_oracle.rs`
  (`beopt_attic_roofs_wire_suburban_centroid_wind_and_roughness`),
  `tests/bestest/mod.rs` (`zero_ulp_pin` and `drift_baseline`), and
  `frame_golden compare-all` (default and `-F dst`).

---

## D-065: HARES credits duct thermal regain once, while OCHRE credits it in both the served fraction and the duct zone

- **Quantity:** how a static ASHRAE 152 duct distribution split treats thermal regain, and how duct-zone conduction and leakage heat reaches the served and unconditioned zones when a duct zone is modeled.
- **Reference behavior:** OCHRE's `calculate_duct_dse` (`vendors/OCHRE/ochre/utils/equipment.py:358-404`) adds supply and return thermal regain to the seasonal delivery effectiveness and system efficiency, then `HVAC` routes the seasonal DSE to the served zone and `1 - DSE` to the duct zone (`vendors/OCHRE/ochre/Equipment/HVAC.py:188-197`, `:565`). The duct zone also couples back to the served zone through the envelope, so the regain credit is counted once in the served fraction and again as heat returned from the duct zone.
- **HARES behavior (since this change):** one modeled unconditioned duct zone with complete geometry and a known mechanical-flow direction runs the live coupled duct model (`crates/hares-physics/src/duct_model.rs`), which resolves return-plenum, airstream, duct-zone conduction, leakage, and envelope infiltration from the actual geometry and airflow. Static ASHRAE 152 fallback uses `ThermalRegainPolicy::AlreadyModeled` when one duct zone is modeled (served share is `DSE_no_regain` capped at the clamped `DE`, `duct_fraction = 1 - DE`, and any remaining share is discarded outdoors; return-dominant outcomes whose empirical DSE exceeds `DE` are capped conservatively rather than rejected), and `ThermalRegainPolicy::Credit` with `duct_zone_id: None` when the duct zone is unmodeled or spans multiple locations. The `1 - DE` duct share is placed in the modeled duct zone once under `ThermalCategory::DuctLoss`. There is no hidden compatibility toggle.
- **Justification:** class (a) against OCHRE, with class (b) correction of HARES's previous static credit. OCHRE's static DSE counts regain twice, while the dynamic model and the corrected static fallback place each physical loss and regain path once.
- **Measured impact:** relative to `c1e766e54` (live DOE-2 exterior convection, D-064), the 24 h OCHRE heating record moves `21.8109` to `22.0459 kWh` and the total `43.2183` to `43.4534 kWh`; the 48 h thermal trace heating record moves `20.4142` to `20.6495 kWh`, with zone-temperature records at `2.1901 C` worst 6 h, `0.4450 C` mean 48 h, `1.0564 C` overnight worst, and `0.4232 C` overnight mean. The `resstock_bldg0112631_24h` recorded HVAC energy moves `57.1752` to `55.3275 kWh` (with peak HVAC power `0.9207 kW` and water heating `13.3640 kWh` unchanged), and the `cz4a_ashp_hpwh_active` attic MAE moves from `1.251 C` (under D-064 alone) to `1.541979 C` once the corrected static fallback uses the fixture's resolved Denver site station, locked two-sided within 2 percent via `RecordedAbsoluteMae` rather than widening a one-sided ceiling; generic parity bands are unchanged. Exact golden movements and provenance are in `docs/python.md` under "Numeric changes".
- **Pinning tests:** `crates/hares-physics/src/ashrae152.rs` (`credit_policy_matches_calculate_dse_bitwise`, `already_modeled_splits_served_duct_and_outdoor_without_regain_credit`, `already_modeled_caps_served_share_when_empirical_dse_exceeds_de`, `already_modeled_accepts_return_dominant_heating_and_cooling_splits`), `crates/hares-equipment/src/hvac/duct_distribution.rs` (the four-tier precedence and dynamic-duct tests), `tests/parity/metrics.rs` (`resstock_hvac_uses_two_sided_recorded_divergences`, `active_hpwh_attic_mae_uses_a_two_sided_residual_record`, and the `fixture_rule` two-sided records), `tests/python/test_ochre_parity.py` (the 24 h records), `tests/python/test_thermal_trace.py` (the 48 h trace records), and `frame_golden compare-all` in the default and `-F dst` feature sets.

---

## D-066: HARES applies direction-aware First-Law duct-zone exfiltration, while the EnergyPlus EMS `@Abs(Qducts)` shortcut admits makeup air regardless of flow direction

- **Quantity:** whether outdoor makeup air is admitted to an unconditioned duct zone when duct leakage pressurizes it.
- **Reference behavior:** OpenStudio-HPXML's EnergyPlus EMS duct-loss model uses `@Abs(Qducts)` in the duct-zone heat and moisture balance (`in.idf:7546-7552`), so the outdoor makeup term is applied with the same sign for a pressurized duct zone (`f_s > f_r`) as for a depressurized one (`f_r > f_s`).
- **HARES behavior (since this change):** `crates/hares-physics/src/duct_model.rs` is direction-aware. A depressurized duct zone (`FracOutsideToDZ > 0`, `f_r > f_s`) receives outdoor makeup sensible heat and moisture at the outdoor state, while a pressurized duct zone (`FracDZToOutside > 0`, `f_s > f_r`) sets `dq_out_to_dz = 0.0` and `dw_out_to_dz = 0.0`; exfiltration leaves at the duct-zone state `(T_dz, W_dz)` with zero zone-relative enthalpy shift. The forward model closes the First Law exactly (`A_on + DZ_on = Q_on + (f_r - f_s) * m_on * cp * (T_dz - T_in)` before latent and imbalance composition), and the inverse solver calls the same committing forward function. There is no hidden compatibility toggle.
- **Justification:** class (b). Applying outdoor makeup on a pressurized duct zone is non-conservative and double-counts outdoor air in the zone heat balance; the direction-aware form follows the physical flow sign and preserves the First Law at both signs.
- **Measured impact:** the direction-aware behavior is pinned by the symmetric pressurized and depressurized duct-model cases (`direction_aware_makeup_is_zero_when_pressurized_and_exact_when_depressurized`); its energy effect is folded into the dynamic-duct movement and the re-captured golden manifests listed in `docs/python.md` under "Numeric changes". No schema or checkpoint format changes.
- **Pinning tests:** `crates/hares-physics/src/duct_model.rs` (the First-Law closure, pressurized zero-makeup, depressurized exact-makeup, PLR/RTF composition, general mechanical imbalance, inverse round-trip, and negative-delivery cold-snap tests), `crates/hares-core/tests/duct_step_context_plumbing.rs`, and the assembled dynamic-duct integration tests in `crates/hares-core/tests/duct_leakage_percent.rs` and `crates/hares-core/tests/ducted_ideal_capacity.rs`.

---

## D-067: Zone airflow and exterior longwave conductances couple exactly through the step operator

- **Quantity:** how the state-dependent airflow conductances (infiltration,
  natural ventilation, the scheduled-ventilation residual) and the
  linearized exterior longwave conductance of `rad_frac == 0` surfaces enter
  the discrete thermal step.
- **Reference behavior:** OCHRE evaluates infiltration and ventilation heat
  gain from the zone's pre-step temperature and injects it as an explicit
  gain (`Envelope.py update_infiltration`, called with `zone.temperature` at
  `Envelope.py:1231-1235` and summed into the zone's inputs at `:1236`),
  with an opt-in `linearize_infiltration` mode that folds a linearized
  EXT-to-zone resistor into the RC network before discretization
  (`Envelope.py add_infiltration_resistances`); exterior longwave uses the
  previous step's surface temperature (option 1, `Envelope.py:287`).
- **HARES behavior (since this change):** the same conductances ride
  `ColumnCoupling` records applied through the full-column Woodbury
  exponential-backward-Euler operator (exact DC fixed point, first-order
  dynamic order, pivoted-LU factorization without a Cholesky assumption, exact
  zone-air balance closure), see `docs/PHYSICS_DECISIONS.md`, "Zone airflow
  and exterior longwave conductances couple through the full-column Woodbury
  exponential-backward-Euler operator". Eliminated-skin damping above the
  0.15 dimensionless feedback-gain threshold is routed through the same
  column operator with the current node temperature as its driving
  temperature, so it remains zero at its fixed point. The explicit
  per-step TARP diagonal path is retired; every state-dependent conductance
  coupling rides the column operator, while interior TARP convection uses its
  conservative surface-to-zone input transfer.
- **Justification:** class (b) at the root: HARES's previous per-step blend
  rode the zone air row's post-step diagonal, left every surface row
  integrating against a partially coupled air node within the step, and
  produced the coarse-timestep load contraction documented in
  `docs/PHYSICS_DECISIONS.md`, "The scheduled ventilation flow's
  conductance joins the discretized RC model"; class (a) against OCHRE, whose explicit pre-step
  gain carries the same within-step splitting error the deeper coupling
  removes.
- **Measured impact:** on the committed `bldg0112631-up00.xml` fixture the
  combined tree's 3600 s versus 300 s drift measures `+0.1324` percent winter
  heating and `+0.8718` percent summer cooling, within the 2 percent bound
  (`tests/bestest/timestep_sweep.rs`). All twelve golden manifests are clean
  (`git_dirty: false`) under default and `-F dst` `compare-all`; the eleven
  moved frame and fleet manifests are re-captured cleanly from the committed
  tree while `resstock_2025_fleet` stays bitwise identical (movements in
  `docs/python.md` under "Numeric changes"). `solve_ideal_capacity_for_target` nets the current
  step's non-port environmental zone-column injection (window solar,
  exterior-skin share, and interior ScriptF longwave) alongside the prepare
  build's full non-HVAC port input vector (convective, radiant, and shortwave
  port contributions across every input column, less the HVAC categories) and
  the previous integrate's full-column late-arrival delta; interior-convection
  capacity folds read the prepared-plus-late background. The dwelling
  pipeline refreshes the prepared non-HVAC port background to the current
  ports before thermal equipment runs; the legacy pipeline retains the
  previous thermal-stage late-arrival estimate while the coordinated
  pipeline clears the stale late delta (direct solver callers retain the
  delta path), and the ideal controller resolves both comfort bounds through
  the dual-bound band solve. Legacy Step 1e solves only when the predictive
  interlock already closed the windows; open-window steps defer the capacity
  solve to the refresh, which owns the open-window delivery latch that closes
  the windows and re-solves once when ideal delivery is available, and
  same-step repeated solves reuse target-independent scalar-tail gain and
  single-surface interior-convection response/fold coefficients by exact cache. The heater staging refresh advances compressor
  availability hysteresis before staging a late ideal request.
  The ten active BESTEST cases are re-measured on the combined tree after
  the gross 21.6 m2 south wall and rural terrain fixture corrections: Case
  600 heating `5410.42` and cooling `6064.25` kWh, Case 640 heating energy
  `3460.41` kWh, Case 650 cooling `5134.54` kWh, Case 900 heating `2349.66`
  and cooling `2332.23` kWh, Case 920 heating `4236.72` and cooling
  `2843.15` kWh, Case 950 cooling `756.98` kWh, Case 195 heating `4359.94`
  and cooling `706.59` kWh, Case 395 heating `4935.94` and cooling `15.76`
  kWh, Case 600FF peak `67.15` C and minimum `-13.56` C, and Case 900FF peak
  `43.10` C and minimum `-0.12` C. Cases 195 and 395 remain structural
  zero-column-coupling controls, and no ASHRAE 140 band was widened. The prepare non-HVAC port input vector, the full-column
  late-arrival delta (including late radiant and shortwave surface
  injections), the per-zone non-port environmental zone-column injection, and
  the explicit three-phase input state (unprepared, prepared, or integrated)
  travel in `ThermalSnapshot` schema `9`, advancing `CHECKPOINT_VERSION` from
  `36` to `40` and `THERMAL_SNAPSHOT_SCHEMA_VERSION` from `5` to `9`; only
  an integrate immediately after prepare differences against that baseline, a
  standalone integrate does not reuse an older prepared baseline, and a
  restored prepared or integrated snapshot solves bit-identically without a
  fresh prepare. Checkpoints written by v36 and older builds are rejected at
  load with a version-mismatch error and no migration path. The 13 Rust OCHRE
  parity fixtures and the rebuilt-release Python OCHRE suite pass without
  tolerance changes.
- **Pinning tests:** `crates/hares-envelope/tests/state_space_tests.rs`
  (exact DC fixed point, 30-day benchmark, stiff vented attic, coalescing
  guard) and the inline `crates/hares-envelope/src/state_space.rs` test
  module (singular fail-closed, committed-buffer isolation, scalar tail
  validation), `crates/hares-envelope/tests/solver_energy_conservation.rs`,
  `crates/hares-envelope/tests/ideal_capacity_netting.rs` (ideal-capacity
  target landing under solar, interior longwave, current-prepare, and
  late-arrival port injections including radiant and shortwave surface
  shares, and sunlit-zone snapshot restore),
  `crates/hares-envelope/tests/design_day_autosizing.rs`,
  `crates/hares-equipment/src/hvac/ideal_hvac.rs` (dual-bound comfort-band
  landing), `crates/hares-core/tests/dr_recovery_metering.rs`,
  `tests/bestest/timestep_sweep.rs`, `tests/bestest/mod.rs`, and
  `frame_golden compare-all` (default and `-F dst`).

---

## D-068: HARES models plug-in portable resistance heaters as standalone plug loads, while OCHRE has no portable-heater operating model

- **Quantity:** how an electric plug-in portable space heater is represented and controlled.
- **Reference behavior:** OCHRE's HPXML sample corpus includes a `<PortableHeater/>` fixture element, but OCHRE's equipment stack defines no portable-heater equipment class, ZIP row, control precedence, or thermal accounting for it; the reference has no equivalent operating model to align with.
- **HARES behavior (since this change):** the dedicated `"Portable Heater"` class is registered as a `PLUG_LOADS` `InternalGain` in the `Independent` execution stage with a pure-resistance `V^2` ZIP row and unity Joule heating split by `radiant_fraction`. It accepts local thermostat, one-shot power-setpoint, sticky mode, load-fraction, and immediate power-limit control in a deterministic precedence order (with a dead bus or space-heating unavailable period forcing zero output), books electric input under plug loads, has a version 1 checkpoint, and never enters `SequentialHvacPlan`, the operable-window interlock, central heating setpoints, or seasonal HVAC COP and HSPF denominators. There is no compatibility toggle.
- **Justification:** class (c), architecture and input-scope convention. HPXML supplies no electric portable-heater performance parameters, so a typed class with explicit rated power and siting represents the physical plug load directly without pretending it is central space-conditioning equipment.
- **Measured impact:** no golden manifest payload moves; all twelve keep bitwise-identical payloads and are re-captured only for defaults provenance and git head metadata. The behavior is pinned by the dedicated equipment, physics, interlock, end-use, allocation, and Python tests listed in the Portable Heater physics decision in [PHYSICS_DECISIONS.md](../PHYSICS_DECISIONS.md).
- **Pinning tests:** `crates/hares-equipment/src/portable_heater.rs`, `crates/hares-physics/src/zip.rs`, `tests/live_equipment_continuity/{portable_heater,cross_domain}.rs`, `crates/hares-core/tests/companion_interlock.rs`, `crates/hares-core/tests/natural_ventilation_stack.rs`, `crates/hares-core/tests/end_use_rollup.rs`, `crates/hares-core/tests/whole_step_allocation.rs`, `tests/python/test_equipment_zip_voltage_response.py`, `tests/python/test_py_equipment_continuity.py`, `tests/python/test_py_equipment_mutation.py`, and `tests/python/test_py_dwelling_integration.py`.

---

## D-069: A foundation group's ground coupling is a compact two-dimensional Kiva ADI domain

- **Quantity:** how a slab floor and a below-grade foundation wall exchange
  heat with the soil, and which soil properties and exterior grade conditions
  drive that exchange.
- **Reference behavior:** OCHRE routes every foundation floor and
  ground-coupled wall through its static construction table: a `Soil-12in`
  layer with a real `235.143 kJ/(m^2*K)` capacitor plus `FBaseWall-FicR` /
  `UFBaseWall-FicR` fictitious ground resistance, and it applies a
  geometry-independent floor material resistance (`Foundation Floor,
  Uninsulated`, `R_mat = 0.970132 m2*K/W`) with no below-grade wall split.
  The pre-change HARES path resolved HPXML slabs through an ISO 13370 reduced
  annual-harmonic soil resistance and `z_eq` virtual depth (D-043) and
  ground-coupled walls through the ISO 13370 below-grade wall equations
  (D-048), with the EPW shallow ground table seeding the Kusuda ground
  temperature cache (D-018). OpenStudio-HPXML and EnergyPlus resolve a
  foundation through a two-dimensional Kiva ground domain driven by the
  HPXML `<Soil>` conductivity and diffusivity, and their cached `in.idf`
  `Foundation:Kiva:Settings` carries the OpenStudio-HPXML
  `BaseMaterial.Soil` density and specific heat values.
- **HARES behavior (since this change):** `crates/hares-physics/src/kiva_2d.rs`
  implements a compact 2D finite-volume ground domain with Peaceman-Rachford
  ADI. One deterministic `GroundDomain2D` is built per connected foundation
  group in boundary construction order. Connected walls must agree on one
  burial depth and connected slabs without walls must agree on one burial
  depth, both within a machine round-off envelope; wall-wall and slab-slab
  conflicts fail closed. A connected slab whose resolved burial depth matches
  the uniform wall depth times `min(1, wall length / exposed perimeter)`,
  equivalently `min(wall_depth, total_below_grade_wall_area /
  slab_exposed_perimeter)`, is accepted as the parser's walkout dilution; any
  other wall-slab depth mismatch fails closed naming the wall, slab, both
  depths, and the expected depth. When walls are present the single domain
  uses the maximum of the uniform wall depth and all slab depths; explicit
  per-member-depth domains are deferred. The domain uses characteristic length
  `L_p = A / P_exposed`, a 40 m adiabatic far field, a 40 m adiabatic deep
  boundary, a graded mesh from 0.2 m with growth ratios capped at 3.0, and
  preallocated normalized ADI factors cached on the exact timestep and
  boundary bits within 8 KiB per domain; step solves use temperature
  differences so a uniform neutral field stays bit for bit unchanged, and
  initialization uses a banded Cholesky factorization that reuses one
  call-local scratch across all five solves, evaluates the residual with the
  five-point stencil and reciprocal pivot scaling, and runs a damped Newton
  grade linearisation whose outer-iteration count is reported on
  `InitializationReport`. JSON encodes the ground-domain temperature vectors
  as packed little-endian `f64` bit patterns in padded standard base64 while
  postcard and the schema-reflection trace keep plain `Vec<f64>`. Grade
  convection uses the shared HARES DOE-2 correlation at 0.03 m with `Rough`
  roughness, solar absorptance 0.9, emissivity 0.9, absorbed horizontal solar
  `0.9 * GHI`, and sky longwave exchange. Soil defaults to the physical HPXML
  `<Soil>` conductivity and diffusivity (`rho * cp = k / alpha`) and never to
  OpenStudio's 0.1 Btu/(lb*F) default; the optional
  `soil_volumetric_heat_capacity_j_m3_k` override threads through `Building`,
  `DwellingConfig`, the reserved `envelope` override namespace, and the
  Python stub, failing closed on invalid values. The reserved `envelope`
  override's `soil_capacity_mode` defaults to `physical_hpxml` and accepts
  `energyplus_parity`, an explicit fail-closed parity preset that resolves
  only the volumetric heat capacity to the pinned OpenStudio-HPXML
  `BaseMaterial.Soil` values written into ResStock/EnergyPlus
  `Foundation:Kiva:Settings` inputs (`1842.3 * 418.7 = 771,371.01 J/(m^3*K)`,
  not the EnergyPlus IDD object defaults) while retaining the HPXML
  conductivity; it cannot be combined with an explicit capacity and is not a
  default physics change. Each domain
  initializes from
  daily weather history with an annual-mean dry-bulb deep-ground steady
  baseline and four 30-day block-averaged lead-in steps (zero solar and a
  seasonal indoor boundary) covering `start_day - 120` through `start_day`;
  non-annual histories use the explicitly labeled approximate harmonic
  fallback. Slabs keep their real
  concrete, carpet, and whole-slab insulation layers and below-grade walls
  keep their typed structure, insulation, and finish layers, with no ISO
  `r_fictitious` or `z_eq`; programmatic `Floor` boundaries stay on
  `GroundDriver::LegacyKusuda` unless their exterior zone is explicitly
  `Outdoor`, while the BESTEST raised floor is an `Outdoor` surface (Section 7
  conformance, `docs/PHYSICS_DECISIONS.md`), and the ISO 13370 functions remain
  analytical oracles. Per-step coupling advances HARES against the
  start-of-step interface temperature, applies the exact equal-and-opposite
  exterior-face flux to the mapped soil face, and advances the domain by
  exact `dt_s` only during a committed integrate, with bitwise rollback on a
  failed step. `ThermalSnapshot` persists soil temperatures and pending
  interface state in construction order under `THERMAL_SNAPSHOT_SCHEMA_VERSION`
  11 and `CHECKPOINT_VERSION` 45, rejecting older checkpoints (the Kiva state
  was introduced at snapshot 10 and checkpoint 41); the
  air-conditioner and heat-pump-heater checkpoints advance from versions 9 and
  10 to 10 and 11 to persist `startup_reset_count`. The resolved
  read-back reports `RValueSource::KivaSlab` and
  `RValueSource::KivaFoundationWall` with the real layer stacks. There is no
  hidden compatibility toggle.
- **Justification:** class (a) with a class (b) component. OCHRE's static
  soil table and reduced ISO annual-harmonic path are simpler and consistent
  with OCHRE's controls-first design goal; HARES follows the deeper
  two-dimensional Kiva formulation EnergyPlus itself uses and the physical
  HPXML soil properties rather than a fixed soil default. D-018, D-043, and
  D-048 remain the record of the ground-temperature-seeding and ISO
  reduced-model decisions they superseded in the production path, and their
  ISO 13370 functions stay as analytical oracles the 2D kernel is verified
  against.
- **Measured impact:** all twelve golden manifests pass `frame_golden
  compare-all` in the default and `-F dst` lanes; ten manifests moved and were
  recaptured from a clean committed tree with `git_dirty=false`
  (`consumer_shape_900s`, `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`, `full_year_900s_dst`,
  `full_year_hourly`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, and `weather_wrap_900s`), while
  `fleet_same_offset_300s` and `resstock_2025_fleet` stay bitwise identical.
  Full movements are in `docs/python.md` under "Numeric changes". The
  annual-mean deep-ground baseline and four-block seasonal lead-in repair the
  former spring/summer start cooling collapse; all 13 Rust parity fixtures and
  BESTEST (later re-measured for the Section 7 raised-floor and typical-year
  conformance corrections) pass, with the recorded 2 percent two-sided parity
  anchors
  re-anchored to the measurements with the 2D Kiva ground domains. On the
  external 42-home `DSE = 1.0` EnergyPlus comparison recorded for the
  pre-repair full-year
  runs all 42 homes scored `ok`: the pre-DSE cooling-load median residual is
  +0.53 percent for all 19 Slab homes (-0.36 percent over the 4 natural
  `DSE = 1.0` Slab homes) and -7.76 percent for all 7 Heated Basement homes.
  The post-repair 42-home `DSE = 1.0` EnergyPlus Tier 1B comparison scores 38
  of 42 homes `ok`, matching the base count, with the same 4 pre-existing
  adapter failures remaining unscored; `bldg0005659` is restored to `ok`, all
  37 previously scored homes are unchanged from the prior branch head, and
  research findings fall from 40 to 11 across all 42 homes (36 to 9 on the 37
  previously scored). Delivered cooling residual versus EnergyPlus moves from
  -17.19 to -1.60 percent, net electric from -6.71 to -2.61 percent, full
  RMSE mean from 0.545640 to 0.505634 kW (31 improved, 7 worse), and mean
  absolute NMBE from 7.96 to 3.40 percent. Delivered heating aggregate bias
  moves from +0.41 to -4.84 percent (+0.28 to -4.87 percent on the 37
  previously scored homes) while per-home heating mean absolute error
  improves from 36.05 to 22.88 percent; the heating median abs error moves
  from 9.60 to 10.91 percent, and 7 homes have higher full RMSE. Both
  canonical NIST NZERTF Year 1 and Year 2 fixtures initialize and run with
  converged warmups and zero health counters: Year 1 HVAC moves from 3227.253
  to 3289.066 kWh (+1.92 percent), Year 2 HVAC from 3643.761 to 3583.448 kWh
  (-1.66 percent), and Year 2 dehumidifier from 589.686 to 403.030 kWh
  (-31.65 percent). Indoor 20-probe RMSE rises from 0.8286 to 0.9462 C
  (Year 1) and from 1.0335 to 1.1217 C (Year 2), increasing the pre-existing
  warm bias by about 0.11 and 0.10 C. The cz4a diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) re-captures from
  the live run for the Kiva initialization repair: all 60 of 60 data rows
  move, with the first step's zone 1 thermal gain moving from `11842.3` to
  `11817.1` W. The Python 48 h BEopt
  OCHRE trace records re-pin under the unchanged 2 percent two-sided margin
  (48 h heating 22.7712 to 24.8884 kWh, worst 6 h 2.2492 to 2.1208 C, 48 h
  mean 0.4836 to 0.4492 C, overnight worst 1.1470 to 1.1403 C, overnight mean
  0.4600 to 0.4315 C). The observe-build conditioned oracle's compact-Kiva
  floor-coupling difference measures 489 W (total heating-mean delta 543 W).
  The unified two-sided StarMesh TARP interior convection and the exact-T^4
  interior longwave with dynamic ISO 15099 window interior convection now
  move the ideal winter heating mean to 1807.45 W against OCHRE's 2543.78 W
  (a 736.3 W named model difference; floor heat gain -278.4 W against
  -724.8 W, a 446.4 W component). The comparison isolates that documented
  named model difference per scenario and season and holds the residual to
  the 600 W gross-regression bound.
  Factorial attribution comparing physical HPXML
  soil with the cached `in.idf` soil density times specific heat
  (771371.0 J/(m^3*K)) moves `bldg0000644` from -21.06 to +6.65 percent
  (delta +27.70 percentage points), `bldg0008423` from -12.09 to -6.19
  percent (delta +5.90 points), and `bldg0049018` from -2.92 to +5.28 percent
  (delta +8.21 points). The measured intrinsic Kiva cost is 0.72 microseconds
  per `kiva_2d/adi_step` on the slab geometry, 0.92 microseconds per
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
  The 1D zero-solar analytical amplitude and phase, 2D steady cross-check
  against ISO `U_bf` and `U_bw`, steady fixed-point residual, cached-factor
  rebuild parity, boundary energy closure across timestep and boundary
  modes, insulation monotonicity, mesh and time-step refinement bounds,
  start-date deep-mean and seasonal upper-layer regression coverage, and
  bounded initialization outer iterations are pinned in the physics and
  initialization suites.
- **Pinning tests:** `crates/hares-physics/tests/kiva_2d_physics.rs`,
  `crates/hares-physics/tests/kiva_2d_contracts.rs`,
  `crates/hares-physics/tests/kiva_2d_initialization.rs`,
  `crates/hares-physics/tests/kiva_2d_zero_alloc.rs`,
  `crates/hares-envelope/tests/kiva_ground_coupling.rs`,
  `crates/hares-envelope/tests/kiva_ground_zero_alloc.rs`,
  `crates/hares-core/tests/checkpoint_resume.rs`,
  `crates/hares-core/tests/whole_step_allocation.rs`,
  `crates/hares-core/tests/checkpoint_restore_alloc.rs`,
  `crates/hares-core/tests/envelope_assembly_r.rs`,
  `crates/hares-core/tests/blueprint_validate.rs`,
  `tests/python/test_kiva_soil_override.py`, and `frame_golden compare-all`
  in the default and `-F dst` lanes.

---

## D-070: Multi-head mini-split systems are a HARES composite with explicit residential extensions where EnergyPlus VRF and OCHRE have no equivalent

- **Quantity:** how a shared variable-speed outdoor condenser serving multiple
  independent indoor heads is represented, metered and controlled, and which
  parts of the multi-head physics follow EnergyPlus VRF versus HARES's own
  residential conventions.
- **Reference behavior:** OCHRE has no multi-head mini-split or VRF equipment
  class: every HPXML mini-split is modeled as an independent single-head
  `MSHP Cooler`/`MSHP Heater` pair, with no shared outdoor capacity, mode
  arbitration, piping correction, or per-head allocation. EnergyPlus models
  VRF systems through `HVACVariableRefrigerantFlow` with one outdoor condenser
  and multiple terminals, system VRF curves and `SizeVRF` terminal-sum
  autosizing, but its VRF condenser returns early with zero compressor and
  parasitic draw when terminal load is zero. Its Engineering Reference
  specifies a combination-ratio correction floor of `max(1.0, cubic(CR))` for
  `CR >= 1.0`, while the vendored `SizeVRF` implementation evaluates the raw
  curve without that inline floor and relies on optional curve output limits.
- **HARES behavior:** the canonical `"Multi Head Mini Split"` class is one
  composite equipment instance with `N >= 2` canonically ordered indoor heads,
  dual declared end uses (`HVAC_HEATING` and `HVAC_COOLING`), the
  `VrfSysCurve` and `MultispeedStages` outdoor models, `WaterFilling`
  (default), `PriorityOrder` and `ProRata` allocation, load- or zone-count- or
  master-zone mode arbitration, a `300 s` reversal lock, and an atomic
  equipment-local checkpoint blob. For `VrfSysCurve` HARES applies the
  EnergyPlus `CalcVRFCondenser` ordering (pre-cap raw PLR, multiplicative
  heating defrost load, `eir_fplr_high` selected strictly above raw PLR 1.0,
  `PLF` and `RTF` from `min_plr`, compressor power without an `f_cr` factor,
  and defrost power scaled once by `RTF`).
  The deliberate differences and input boundaries are:
  - **Combination-ratio envelope:** HARES validates the actual post-capacity
    `CR = sum(head rated) / outdoor_rated` fail-closed in the residential
    envelope `[0.50, 1.50]` and warns in `(1.30, 1.50]`. This envelope is a
    HARES engineering bound, not a universal EnergyPlus limit. With a
    supplied correction curve and `CR >= 1.0`, HARES requires the declared
    input domain to contain `CR`, applies the curve's optional declared
    output limits (no universal `1.2` cap), then applies the Raustad /
    Engineering Reference `max(1.0, value)` floor and emits one bounded
    diagnostic on lower clamping or a unity-point deviation larger than
    `0.05`. The named cooling and heating presets carry their own source
    limits and reproduce the reference witnesses `1.1145835` and `1.011898`.
    `SizeVRF` outdoor autosizing uses `sum(head rated) / CR_design` with
    `CR_design` default `1.0` in `[0.50, 1.50]`, never divides by piping, and
    validates actual `CR` only after final capacities.
  - **Cold-standby parasitics:** HARES keeps one `15 W` outdoor crankcase
    heater (below `0 C`, scaled by `(1 - RTF)` and optional temperature curve)
    and one `150 W` condensate pan heater (below `0 C`, configurable to `0 W`
    for EnergyPlus parity, not `RTF`- or head-count-scaled) running when the
    bus is energized, even at zero active terminal load. This is a HARES/OCHRE
    extension where EnergyPlus VRF returns early with zero draw. The composite
    publishes `Standby`, not `Off`, when parasitics are its only draw.
  - **`space_fraction` residual attribution:** HARES preserves its
    `space_fraction` metering convention and attributes shared components to
    heads with component-specific weights (delivered coil share for active
    power, rated share over all heads including mode-suppressed heads for
    standby power, direct ownership for per-head fans). In each shared group
    the last canonical positive-weight head receives the residual so inactive
    heads are exactly `0.0 W`, the real residual never goes negative, the
    electrical port and `CoreOutput` carry identical meter bits, and the
    sum of per-head electric powers closes on the system meter within
    `1e-12 W`.
  - **`MultispeedStages` single-split proxy:** the rating/HPXML path resolves
    the residential multi-speed mini-split stage ladder, and HARES treats
    those single-split curves as a multi-head inverter proxy rather than
    manufacturer VRF system curves (emitting one consolidated warning per
    outdoor axis). The stage model requires at least three stages and a
    continuous speed mode, clamps the operating request at the top-stage
    capacity, bounds `min_plr` (explicit, else the lowest/top stage ratio when
    below `1.0`, else `0.25` as a documented HARES MSHP policy default), and
    cycles Stage 0 below the minimum. The continuous `VrfEnergyPlus` defrost
    multipliers follow EnergyPlus VRF; HARES's optional discrete defrost
    tracker advances on the coarse simulation step as an explicitly named
    extension rather than event-level EnergyPlus parity, as is the `300 s`
    reversal lock with its `Off`-step hold semantics.
  - **Legacy and input boundaries:** single-head mini-split classes remain
    bitwise unchanged. The v1 composite requires `N >= 2` unique conditioned
    indoor head zones, exclusive head zones, full `1.0` service fractions on
    both axes, one air-cooled compressor, no heat recovery, no integrated
    electric backup, no continuous-fan contract, and fails closed on unscoped
    controls, ambiguous or missing zone signals, live add/replace, and all
    invalid HPXML/manifest combinations. Only the composite's own classes and
    output surfaces change.
- **Justification:** class (c) with a class (a) component. OCHRE has no
  multi-head system to align with, and EnergyPlus's VRF implementation targets
  commercial equipment and performance curves unavailable in residential
  HPXML. HARES keeps the EnergyPlus VRF evaluation ordering where the physics
  applies, while its residential combination-ratio envelope, cold-standby
  parasitics, single-split stage proxy, discrete defrost option, reversal
  lock, and residual-based metering are explicit, documented extensions needed
  for residential mini-split behavior and internal meter closure.
- **Measured impact:** no committed golden manifest or OCHRE parity fixture
  declares a multi-head composite, so all twelve golden payloads and the
  legacy single-head paths remain bitwise unchanged. The composite's plant,
  conservation, permutation, checkpoint and zero-allocation behavior are
  pinned by the multi-head equipment and integration suites; the full-dwelling
  verification runs mid-reversal and mid-defrost restores bitwise and a
  three-head steady-state step allocates nothing after step 1 in debug and
  release builds.
- **Pinning tests:** `crates/hares-equipment/src/hvac/multi_head/tests.rs`,
  `crates/hares-equipment/src/hvac/multi_head/physics.rs`,
  `crates/hares-equipment/src/hvac/multi_head/allocation.rs`,
  `crates/hares-equipment/src/hvac/multi_head/controls.rs`,
  `crates/hares-equipment/src/hvac/multi_head/checkpoint.rs`,
  `crates/hares-core/tests/multi_head_inputs.rs`,
  `crates/hares-core/tests/multi_head_runtime.rs`,
  `crates/hares-core/tests/whole_step_allocation.rs`, and
  `crates/hares-core/src/dwelling/autosize.rs`.

---

## D-071: Interior longwave radiation is exact-T^4 on the StarMesh enclosure and window interior convection is dynamic ISO 15099

- **Quantity:** how interior surface longwave exchange and conditioned
  exterior window interior convection are evaluated per step.
- **Reference behavior:** OCHRE uses an area-weighted linearised interior
  radiation conductance and a frozen interior window film; the pre-change
  HARES StarMesh baked its interior radiation conductances at 293.15 K and
  its simple-window decomposition baked a static interior film into each
  glass node. EnergyPlus uses the full surface T^4 radiosity balance and
  selects the ISO 15099 section 8.3.2.2 interior natural-convection
  correlation for glazing under TARP.
- **HARES behavior (since this change):** each conditioned StarMesh zone
  reconstructs its radiating surface temperatures from the existing
  floating-surface Schur maps, evaluates the exact area-weighted T^4
  radiosity flux, and injects the delta from the baked 293.15 K
  linearised flux. Each conditioned exterior window glass node has one
  dedicated Norton input column and evaluates the dynamic ISO 15099
  interior coefficient from the solved glass and zone-air temperatures,
  site pressure, solved zone humidity ratio, moist-air density helper,
  and dry-air/water-vapour `cp` mixture, using the general window height
  default (`1.2192 m`) unless the fixture declares one. The unified 0.84
  window emissivity is kept on both the decomposition film and the
  StarMesh edge. The combined nonlinear response is folded into the ideal
  capacity solve; all scratch is construction-sized and the pipeline
  defers projection from prepare to integrate. No BESTEST-only branch,
  fixture U/SHGC change, schema change, or mixed-emissivity path exists. This
  exact-T^4 and dynamic ISO 15099 path is the default `accurate` profile;
  the provisional `fast` profile leaves the baked 293.15 K linearized
  StarMesh conductances and static U-factor window interior film as its full
  interior longwave/window model with no dedicated glass-node columns (see
  D-072). Accurate is EnergyPlus-aligned interior exchange, not complete
  EnergyPlus parity: the detailed double-pane cavity, glass-absorbed
  shortwave warming, and absorbed-zone shortwave split remain named limits.
- **Justification:** class (b) physics fidelity with a class (a) modelling
  choice. The exact T^4 radiosity and ISO 15099 glazing correlation are
  the EnergyPlus-side formulations, and the StarMesh Schur topology
  already supplies the exact surface temperature reconstruction they
  need; the detailed double-pane cavity and glass-absorbed shortwave
  warming remain a named limitation of the current glazing model.
- **Measured impact:** Case 900FF minimum moves from 0.427186 C to
  0.773108 C (inside [0.6, 2.2] C with 0.173108 K margin), peak 44.826769
  to 44.823550 C, 600FF peak 67.322688 to 67.018784 C; Case 600 heating
  4514.683196 to 4434.271977 kWh, Case 900 heating 1824.971037 to
  1768.077123 kWh, Case 920 heating 3500.492378 to 3411.801428 kWh, Case
  640 heating energy 2814.554242 to 2747.273725 kWh (still over 2682,
  the heating disposition remains open), Case 950 cooling 704.184762 to 696.616237 kWh. All
  evaluated A3 rows stay WITHIN and the default timestep sweep stays
  within 5 percent. All non-golden BESTEST pins, strict residual controls,
  and checkpoint capacity tiers are re-measured with the measured cause.
- **Follow-up:** the Case 640 heating-energy residual named above was
  subsequently resolved by the ASHRAE 140 Section 7.2.2.1.4 linear
  07:00-08:00 setback recovery ramp at subhourly 900 s stepping (Case 640
  annual heating energy 2676.354 kWh, inside the unchanged [2403, 2682] kWh
  band), and the out-of-band `drift_baseline` bypass was retired; the
  commit-time measurement above stays as recorded.
- **Pinning tests:** `crates/hares-physics/src/window_convection.rs`
  (ISO 15099 branches, humidity/pressure response, low-limit clamps),
  `crates/hares-envelope/src/thermal_solver/interior_exchange/`
  (T^4 correction reference, isothermal zero, energy conservation,
  monotonicity, exact hand calculation, window film closure),
  `crates/hares-envelope/tests/interior_exchange.rs` (isothermal,
  humidity sensitivity, determinism, checkpoint bitwise, free-float
  balance closure, capacity target landing),
  `crates/hares-envelope/tests/radiant_gain_weights_zero_alloc.rs`
  (zero-allocation steady state),
  `tests/bestest/material_check.rs` (assembled fixture wiring, unified
  0.84 window emissivity, default/explicit window height),
  `tests/bestest/mod.rs`, `tests/bestest_strict_b8.rs`,
  `tests/bestest_strict_b8/residual_arms.rs`,
  `crates/hares-core/tests/checkpoint_restore_alloc.rs`, and
  `crates/hares-core/tests/whole_step_allocation.rs`.

## D-072: Explicit physics profiles: Accurate is the exact default and Fast is a provisional simplified opt-in

- **Quantity:** which interior-exchange model runs, and whether the user can
  choose the legacy simplified wiring without a hidden downgrade or a second
  solver.
- **Reference behavior:** OCHRE freezes its interior films in the A-matrix and
  linearizes interior radiation at a fixed reference temperature; the
  pre-profile HARES wiring used the same classes of simplification while
  retaining slab-only Schur injection and a slab floor-buoyancy projection.
  EnergyPlus evolves TARP convection, full T^4 interior radiation, and ISO
  15099 window convection per step.
- **HARES behavior:** `SimulationConfig.physics_profile` is a closed
  two-value enum (`accurate` default, `fast` explicit opt-in), persisted in
  config, provenance, replay, checkpoint, fleet snapshot, and golden
  manifest/header identity, with no environment/CLI/feature/override selector
  and one homogeneous profile per aggregating fleet. `accurate` runs the
  unified two-sided StarMesh TARP projection, exact-minus-linear T^4 StarMesh
  longwave, dynamic ISO 15099 window convection, and the exact
  Schur/Norton/injection wiring; `fast` runs the legacy simplified wiring in
  the same solver: frozen ASHRAE Simple orientation films, baked 293.15 K
  linearized StarMesh longwave, static U-factor window film with no glass-node
  columns, slab-only primary-interior Schur/Norton injection with base-style
  two-path divider, no per-step projection, and the retired slab floor-
  buoyancy projection omitted. A single private `PhysicsPlan` maps profile to
  metadata and fails closed on missing or unexpected wiring; the hot path
  branches only on metadata emptiness/active flags. Effective built models are
  read back through `ResolvedModel.physics` (and the Python `physics` dict),
  with zero-eligible categories reporting their effective fallback model.
- **Justification:** class (c), an explicit user-facing fidelity contract,
  with a class (a) physical-fidelity component for Accurate. Accurate is the
  first-class correctness default aligned with EnergyPlus interior exchange
  (not complete EnergyPlus parity); Fast is a coherent simplified profile for
  callers who explicitly accept its documented approximations, with no silent
  reduced physics and no hidden cost paid by either profile. The Fast slab floor-buoyancy omission
  is deliberate: the retired projection is not restored, and no pre-exact
  bitwise compatibility promise is made.
- **Class:** (c) architecture/product contract with (a) physical fidelity.
- **Measured impact:** Accurate is the default; all twelve committed golden
  manifests and headers explicitly declare `accurate`, and three committed Fast
  manifests and headers explicitly declare `fast`; all fifteen compare bitwise
  identical under `frame_golden compare-all` (fourteen in the default lane and
  `full_year_900s_dst` in the `-F dst` lane). Existing benchmark criterion
  IDs stay byte-for-byte stable on the Fast arm, with final-segment `/accurate`
  variants only for the bounded profile-sensitive workloads; the benchmark
  threshold (`1.20`) and accepted-ratio list are unchanged. The committed
  measured validation envelope
  (`tests/fixtures/profile-validation/fast-envelope.json`) records legitimate
  Fast cases above the pre-registered ceilings (Case 195, 395, and 950 cooling
  hourly load MBE and delivered-energy ratio, and the delivered-energy active median),
  so Fast remains provisional and unadvertised and makes no BESTEST, A3,
  EnergyPlus-parity, or performance claim. The paired release campaign does
  not pass every affected wall/RSS comparison (15 of 26 affected comparisons
  pass both ratios and 11 fail, including `checkpoint/save/large` wall ratio
  1.0164 and several peak-RSS ratios above 1.00); the retention-review trigger
  did not fire, and the external EnergyPlus comparison is pending with no
  parity or speed claim. The full measured summary is in `docs/validation.md`.
  `CHECKPOINT_VERSION` advances from `44` to `45` for the required checkpoint
  profile identity with same-profile restore bitwise and cross-profile restore
  failing before mutation; raw schema-11 snapshot migration remains
  asymmetric and is not a bidirectional raw cross-profile rejection.
- **Pinning tests:** `crates/hares-input/src/config.rs`,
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
  `tests/profile_validation.rs`, `tests/bestest/fast_pins.rs`,
  `scripts/nzertf_measured_baseline.py`,
  `scripts/bench_physics_profiles.py`, `tools/frame_golden/tests/` and
  `tests/python/test_physics_profile_e2e.py`.
