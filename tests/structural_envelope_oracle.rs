//! Structural envelope tests: verify the *structure* of the RC model built
//! from BEopt_example.xml. UA parity is checked against the ASHRAE/EnergyPlus
//! reference fixture at `tests/fixtures/parity/ashrae_rc_reference.json`
//! (above-grade assemblies from published formulas; the Floor slab row is the
//! production Kiva-coupled concrete/carpet RC stack; see its `_provenance`
//! block). OCHRE values are quoted alongside for ballpark
//! comparison only -- OCHRE is NOT a correctness oracle for HARES.
//!
//! Unlike `envelope_oracle.rs` (which runs a dynamic simulation and compares
//! thermal output), this test validates the *static* construction: zone count,
//! boundary areas, zone-to-zone connections, RC topology, and capacitances.

#[path = "support/beopt_config.rs"]
mod beopt_config;

mod tests {
    use std::path::PathBuf;

    use hares_core::{building_to_boundary_inputs, building_to_zone_inputs};
    use hares_envelope::{
        BuildingRC, ExteriorTarget, InteriorLwrMethod, RCPath, assemble_building_rc,
        derive_zone_capacitances,
    };
    use hares_input::envelope_lut::resolve_boundary_name;
    use hares_input::hpxml::building::FloorOrCeiling;
    use hares_input::hpxml::{BoundaryType, ZoneType};
    use hares_input::{DefaultsStore, parse_hpxml};
    use hares_physics::air_properties::standard_pressure_pa;

    /// Compute site pressure from building elevation, falling back to sea level.
    fn site_pressure_for_building(building: &hares_input::Building) -> f64 {
        standard_pressure_pa(building.site.elevation_m.unwrap_or(0.0))
    }

    /// The declared assembly R's standard films, calculated independently
    /// from the boundary geometry rather than read back from the conversion
    /// whose RC output this suite checks.
    fn declared_assembly_standard_films(bd: &hares_input::hpxml::Boundary) -> f64 {
        use hares_physics::film_coefficients::{
            AirFilmBoundaryType, AirFilmFloorOrCeiling, StandardAirFilmBoundary,
            standard_combined_air_film_r,
        };

        let boundary_type = match &bd.boundary_type {
            BoundaryType::Wall
            | BoundaryType::Door
            | BoundaryType::FoundationWall
            | BoundaryType::RimJoist => AirFilmBoundaryType::Wall,
            BoundaryType::Roof => AirFilmBoundaryType::Roof,
            BoundaryType::Floor => AirFilmBoundaryType::Floor,
            other => panic!("declared-R oracle does not cover {other:?}"),
        };
        let floor_or_ceiling = bd.floor_or_ceiling.map(|orientation| match orientation {
            FloorOrCeiling::Floor => AirFilmFloorOrCeiling::Floor,
            FloorOrCeiling::Ceiling => AirFilmFloorOrCeiling::Ceiling,
        });
        let tilt_deg = bd.tilt_deg.unwrap_or(match &bd.boundary_type {
            BoundaryType::Roof => 0.0,
            BoundaryType::Floor => 180.0,
            _ => 90.0,
        });
        standard_combined_air_film_r(StandardAirFilmBoundary {
            boundary_type,
            tilt_deg,
            floor_or_ceiling,
            exterior_adjacent: bd.exterior == hares_types::ZoneRef::Outdoor,
        })
    }

    fn project_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn beopt_xml_path() -> PathBuf {
        project_root().join("data/examples/BEopt_example.xml")
    }

    // ── OCHRE reference constants (from extract_structure.py) ─────────────

    // Zone volumes [m³]
    const OCHRE_INDOOR_VOLUME_M3: f64 = 271.841727;
    // OCHRE attic volume: 0.5 * floor_area * sqrt(gable_area * tan(pitch))
    // Ref: ochre/utils/hpxml.py parse_hpxml_zones(), gable_area=13.42 m², pitch=6/12
    const OCHRE_ATTIC_VOLUME_M3: f64 = 144.415918;

    /// The gable attic's geometric volume: half the footprint under the 6/12
    /// roofs (roof area / sqrt(1 + slope^2)) times the ridge rise over the
    /// house's 30 ft span, (span / 2) x slope. OCHRE's rise comes from the
    /// gable wall area, which includes the eaves, and is 13 % higher.
    fn gable_attic_volume_m3() -> f64 {
        let slope: f64 = 6.0 / 12.0;
        let footprint_m2 = ATTIC_ROOF_TOTAL_M2 / (1.0 + slope * slope).sqrt();
        let rise_m = ATTIC_SPAN_M / 2.0 * slope;
        footprint_m2 * rise_m / 2.0
    }

    /// The span under the gable: the 30 ft side of the 30 x 40 ft house.
    const ATTIC_SPAN_M: f64 = 30.0 * 0.3048;

    /// OS-HPXML's zone temperature capacitance multiplier, one for every zone
    /// (simcontrols.rb:27-28, default 7 at defaults.rb:219-221).
    const OS_HPXML_TCM: f64 = 7.0;

    // Zone capacitances [J/K]: C = rho * cp * V * TCM
    // OCHRE uses rho=1.2041 kg/m³; HARES uses 1.2 kg/m³ → ~0.3% difference
    const OCHRE_INDOOR_CAPACITANCE_JK: f64 = 1.2041 * 1006.0 * OCHRE_INDOOR_VOLUME_M3 * 7.0;
    const OCHRE_ATTIC_CAPACITANCE_JK: f64 = 1.2041 * 1006.0 * OCHRE_ATTIC_VOLUME_M3 * 7.0;

    // Boundary surface areas from HPXML [m²]
    const EXTERIOR_WALL_TOTAL_M2: f64 = 104.051405;
    const ATTIC_WALL_TOTAL_M2: f64 = 26.849;
    const ATTIC_ROOF_TOTAL_M2: f64 = 124.6425;
    const ATTIC_FLOOR_M2: f64 = 111.483648;
    const SLAB_M2: f64 = 111.483648;
    const DOOR_M2: f64 = 1.8581;
    const WINDOW_TOTAL_M2: f64 = 15.607711;
    const WINDOW_COUNT: usize = 6;
    const WINDOW_U_FACTOR_SI: f64 = 2.100957; // 0.37 Btu/(h·ft²·°F) → W/(m²·K)
    const WINDOW_SHGC: f64 = 0.3;

    // Solar absorptance from HPXML <SolarAbsorptance> elements
    const WALL_ABSORPTANCE: f64 = 0.75;
    const ROOF_ABSORPTANCE: f64 = 0.85;

    // OCHRE per-surface UA constants removed (ticket 071). The validation baseline
    // is tests/fixtures/parity/ashrae_rc_reference.json — derived from ASHRAE/E+
    // first principles: ASHRAE Simple convection-only film coefficients, TARP model
    // at design conditions, explicit interior LWR via StarMesh. OCHRE R_film differs
    // because it uses TARP-at-actual-ΔT plus a max(12.9, |ΔT|) clamp; HARES uses
    // orientation-dependent fixed h_conv from ASHRAE HoF 1985 Table 1 (as implemented
    // in EnergyPlus's CalcASHRAESimpleIntConvCoeff). HARES is closer to ASHRAE/E+
    // practice. See also: EnergyPlus Engineering Reference "Inside Surface Heat Balance".

    // ── Helpers ───────────────────────────────────────────────────────────

    /// Assert `actual` is within `pct`% of `expected`.
    /// Requires `expected.abs() > 1e-9`; panics otherwise to avoid meaningless comparisons.
    fn assert_within_pct(actual: f64, expected: f64, pct: f64, label: &str) {
        assert!(
            expected.abs() > 1e-9,
            "{label}: expected value {expected} is too close to zero for relative comparison"
        );
        let diff = ((actual - expected) / expected * 100.0).abs();
        assert!(
            diff <= pct,
            "{label}: actual={actual:.4} expected={expected:.4} diff={diff:.2}% (tolerance={pct}%)"
        );
    }

    /// Steady-state conductance from the zone-air nodes, held at 0 K, to one
    /// ground driving node, held at 1 K, with every other external node at 0 K.
    /// This measures the assembled matrices rather than diagnostic bookkeeping.
    fn dc_zone_air_to_ground_conductance_w_per_k(rc: &BuildingRC, ground_col: usize) -> f64 {
        use nalgebra::{DMatrix, DVector};

        let n = rc.a_c.nrows();
        let unknowns: Vec<usize> = (0..n)
            .filter(|row| !rc.zone_state_rows.contains(row))
            .collect();
        let k = unknowns.len();
        let mut matrix = DMatrix::<f64>::zeros(k, k);
        let mut rhs = DVector::<f64>::zeros(k);
        for (r, &i) in unknowns.iter().enumerate() {
            for (c, &j) in unknowns.iter().enumerate() {
                matrix[(r, c)] = rc.a_c[(i, j)];
            }
            rhs[r] = -rc.b_ext[(i, ground_col)];
        }
        let solved = if k == 0 {
            DVector::<f64>::zeros(0)
        } else {
            matrix
                .lu()
                .solve(&rhs)
                .expect("the controlled-DC system is nonsingular")
        };
        let mut temperatures = DVector::<f64>::zeros(n);
        for (r, &i) in unknowns.iter().enumerate() {
            temperatures[i] = solved[r];
        }

        let mut heat_into_ground = 0.0;
        for (i, node) in rc.internal_node_order.iter().enumerate() {
            let capacitance = rc.node_capacitances[node];
            let conductance = rc.b_ext[(i, ground_col)] * capacitance;
            heat_into_ground += conductance * (temperatures[i] - 1.0);
        }
        -heat_into_ground
    }

    fn zone_index(building: &hares_input::Building, zone_type: ZoneType) -> usize {
        building
            .zones
            .iter()
            .position(|z| match zone_type {
                ZoneType::Conditioned => {
                    z.kind == hares_types::SpaceKind::Indoor && z.is_conditioned()
                }
                ZoneType::Attic => z.kind == hares_types::SpaceKind::Attic,
                ZoneType::Garage => z.kind == hares_types::SpaceKind::Garage,
                ZoneType::Foundation => z.kind == hares_types::SpaceKind::Foundation,
                _ => false,
            })
            .unwrap_or_else(|| panic!("zone type {zone_type:?} not found in building"))
    }

    fn legacy_zone_type(zone_ref: &hares_types::ZoneRef) -> Option<ZoneType> {
        match zone_ref {
            hares_types::ZoneRef::Modelled(key) => match key.0.as_str() {
                "conditioned" => Some(ZoneType::Conditioned),
                "attic" => Some(ZoneType::Attic),
                "garage" => Some(ZoneType::Garage),
                "foundation" => Some(ZoneType::Foundation),
                _ => None,
            },
            hares_types::ZoneRef::Outdoor => Some(ZoneType::Outdoor),
            hares_types::ZoneRef::Ground => Some(ZoneType::Ground),
            hares_types::ZoneRef::Adiabatic => Some(ZoneType::Adjacent),
            hares_types::ZoneRef::Other(raw) => Some(ZoneType::Other(raw.clone())),
        }
    }

    // ── Test 1: HPXML parse correctness ──────────────────────────────────

    #[test]
    fn beopt_building_structure() {
        let building = parse_hpxml(&beopt_xml_path()).expect("parse BEopt HPXML");

        // Zone count: Conditioned + Attic + Outdoor
        assert!(
            building.zones.len() >= 2,
            "expected at least 2 zones, got {}",
            building.zones.len()
        );
        let conditioned = building
            .zones
            .iter()
            .find(|z| z.kind == hares_types::SpaceKind::Indoor && z.is_conditioned())
            .expect("conditioned zone must exist");
        let attic = building
            .zones
            .iter()
            .find(|z| z.kind == hares_types::SpaceKind::Attic)
            .expect("attic zone must exist");

        // Zone volumes
        let cond_vol = conditioned
            .volume_m3
            .expect("conditioned volume must be set");
        assert_within_pct(cond_vol, OCHRE_INDOOR_VOLUME_M3, 1.0, "conditioned volume");

        let attic_vol = attic
            .volume_m3
            .expect("attic volume must be computed from its roofs");
        assert_within_pct(attic_vol, gable_attic_volume_m3(), 0.01, "attic volume");

        // Floor area
        let cond_area = conditioned.floor_area_m2.expect("conditioned floor area");
        assert_within_pct(cond_area, ATTIC_FLOOR_M2, 1.0, "conditioned floor area");

        // Boundary counts by type
        let walls: Vec<_> = building
            .boundaries
            .iter()
            .filter(|b| b.boundary_type == BoundaryType::Wall)
            .collect();
        let roofs: Vec<_> = building
            .boundaries
            .iter()
            .filter(|b| b.boundary_type == BoundaryType::Roof)
            .collect();
        let floors: Vec<_> = building
            .boundaries
            .iter()
            .filter(|b| b.boundary_type == BoundaryType::Floor)
            .collect();
        let slabs: Vec<_> = building
            .boundaries
            .iter()
            .filter(|b| b.boundary_type == BoundaryType::Slab)
            .collect();
        let doors: Vec<_> = building
            .boundaries
            .iter()
            .filter(|b| b.boundary_type == BoundaryType::Door)
            .collect();
        let windows: Vec<_> = building
            .boundaries
            .iter()
            .filter(|b| b.boundary_type == BoundaryType::Window)
            .collect();

        // HPXML-parsed walls: 4 exterior + 2 attic gable = 6.
        // Auto-generated: interior_wall, conditioned_furniture, garage_furniture, foundation_furniture.
        let hpxml_walls: Vec<_> = walls
            .iter()
            .filter(|b| !b.id.contains("furniture") && b.id != "interior_wall")
            .collect();
        assert_eq!(
            hpxml_walls.len(),
            6,
            "expected 6 HPXML walls (4 exterior + 2 attic gable)"
        );
        assert_eq!(roofs.len(), 2, "expected 2 roof surfaces");
        assert_eq!(floors.len(), 1, "expected 1 floor (attic floor / ceiling)");
        assert_eq!(slabs.len(), 1, "expected 1 slab");
        assert_eq!(doors.len(), 1, "expected 1 door");
        assert_eq!(
            windows.len(),
            WINDOW_COUNT,
            "expected {WINDOW_COUNT} windows"
        );

        // HPXML wall areas (net of window/door subtraction).
        let wall_area: f64 = hpxml_walls.iter().map(|b| b.area_m2).sum();
        let expected_net_wall_area =
            EXTERIOR_WALL_TOTAL_M2 + ATTIC_WALL_TOTAL_M2 - WINDOW_TOTAL_M2 - DOOR_M2;
        assert_within_pct(
            wall_area,
            expected_net_wall_area,
            1.0,
            "total wall area (net of openings)",
        );

        let roof_area: f64 = roofs.iter().map(|b| b.area_m2).sum();
        assert_within_pct(roof_area, ATTIC_ROOF_TOTAL_M2, 1.0, "roof area");

        let floor_area: f64 = floors.iter().map(|b| b.area_m2).sum();
        assert_within_pct(floor_area, ATTIC_FLOOR_M2, 1.0, "attic floor area");

        let slab_area: f64 = slabs.iter().map(|b| b.area_m2).sum();
        assert_within_pct(slab_area, SLAB_M2, 1.0, "slab area");

        let door_area: f64 = doors.iter().map(|b| b.area_m2).sum();
        assert_within_pct(door_area, DOOR_M2, 1.0, "door area");

        let window_area: f64 = windows.iter().map(|b| b.area_m2).sum();
        assert_within_pct(window_area, WINDOW_TOTAL_M2, 1.0, "window area");

        // Solar absorptance -- must be present on HPXML-parsed exterior walls.
        let living_walls: Vec<_> = hpxml_walls
            .iter()
            .filter(|b| b.interior.is_modelled("conditioned"))
            .collect();
        for w in &living_walls {
            let abs = w.solar_absorptance.unwrap_or_else(|| {
                panic!(
                    "wall {} must have solar_absorptance parsed from HPXML",
                    w.id
                )
            });
            assert!(
                (abs - WALL_ABSORPTANCE).abs() < 0.01,
                "wall {} absorptance: got {abs}, expected {WALL_ABSORPTANCE}",
                w.id
            );
        }
        for r in &roofs {
            let abs = r.solar_absorptance.unwrap_or_else(|| {
                panic!(
                    "roof {} must have solar_absorptance parsed from HPXML",
                    r.id
                )
            });
            assert!(
                (abs - ROOF_ABSORPTANCE).abs() < 0.01,
                "roof {} absorptance: got {abs}, expected {ROOF_ABSORPTANCE}",
                r.id
            );
        }

        // Window properties -- must be present and match HPXML values
        for win in &building.windows {
            let u = win
                .u_factor_w_m2_k
                .unwrap_or_else(|| panic!("window {} must have u_factor_w_m2_k parsed", win.id));
            assert_within_pct(
                u,
                WINDOW_U_FACTOR_SI,
                2.0,
                &format!("window {} U-factor", win.id),
            );

            let shgc = win
                .shgc
                .unwrap_or_else(|| panic!("window {} must have SHGC parsed", win.id));
            assert!(
                (shgc - WINDOW_SHGC).abs() < 0.01,
                "window {} SHGC: got {shgc}, expected {WINDOW_SHGC}",
                win.id
            );
        }

        eprintln!("[structural] beopt_building_structure: all assertions passed");
    }

    // ── Test 2: Conversion correctness ───────────────────────────────────

    #[test]
    fn beopt_boundary_inputs() {
        let building = parse_hpxml(&beopt_xml_path()).expect("parse BEopt HPXML");
        let defaults_path = project_root().join("python/hares/defaults");
        let defaults = DefaultsStore::load(&defaults_path).expect("load defaults");

        let n_zones = building.zones.len();
        let zone_inputs = building_to_zone_inputs(&building, n_zones);
        let boundary_inputs =
            building_to_boundary_inputs(&building, n_zones, &defaults, 2.0, 10.0, 10.0)
                .expect("building_to_boundary_inputs");

        assert_eq!(
            zone_inputs.len(),
            n_zones,
            "zone_inputs length must match n_zones"
        );
        assert!(
            !boundary_inputs.is_empty(),
            "boundary_inputs must not be empty"
        );

        // All interior_zone_idx must be in range
        for (i, bi) in boundary_inputs.iter().enumerate() {
            assert!(
                bi.interior_zone_idx < n_zones,
                "boundary {i} interior_zone_idx={} out of range (n_zones={n_zones})",
                bi.interior_zone_idx
            );
        }

        // Exterior walls → ExteriorTarget::Outdoor
        let outdoor_walls: Vec<_> = boundary_inputs
            .iter()
            .enumerate()
            .filter(|(_, bi)| bi.exterior == ExteriorTarget::Outdoor && bi.area_m2 > 10.0)
            .collect();
        assert!(
            !outdoor_walls.is_empty(),
            "must have at least one outdoor-facing wall boundary"
        );

        // Attic floor → ExteriorTarget::Zone (attic zone index)
        let attic_zone_idx = zone_index(&building, ZoneType::Attic);
        let zone_coupled: Vec<_> = boundary_inputs
            .iter()
            .filter(|bi| bi.exterior == ExteriorTarget::Zone(attic_zone_idx))
            .collect();
        assert!(
            !zone_coupled.is_empty(),
            "must have at least one boundary coupled to attic zone (idx={attic_zone_idx})"
        );

        // At least some boundaries should have precomputed RC layers (LUT hit)
        let lut_hits: usize = boundary_inputs
            .iter()
            .filter(|bi| !bi.precomputed_rc.is_empty())
            .count();
        eprintln!(
            "[structural] LUT hits: {lut_hits}/{} boundaries",
            boundary_inputs.len()
        );
        assert!(
            lut_hits > 0,
            "at least one boundary must resolve to precomputed RC layers from envelope LUT"
        );

        // Exterior target distribution
        let mut outdoor_count = 0;
        let mut ground_count = 0;
        let mut zone_count = 0;
        for bi in &boundary_inputs {
            match bi.exterior {
                ExteriorTarget::Outdoor => outdoor_count += 1,
                ExteriorTarget::Ground => ground_count += 1,
                ExteriorTarget::Zone(_) => zone_count += 1,
            }
        }
        eprintln!(
            "[structural] boundary targets: outdoor={outdoor_count}, ground={ground_count}, zone={zone_count}"
        );

        assert!(
            ground_count >= 1,
            "slab must connect to ExteriorTarget::Ground, got ground_count={ground_count}"
        );

        // Verify slab (ground-contact) boundary has r_film_exterior == 0.0.
        // ASHRAE HoF 2021 Ch. 17: ground is a fixed-temperature node; no
        // convective exterior film applies. The zeroing happens in
        // conversions.rs building_to_boundary_inputs (r_film_ext set to 0.0
        // for BoundaryType::Slab), not in film_resistances itself.
        for bi in &boundary_inputs {
            if bi.exterior == ExteriorTarget::Ground {
                assert_eq!(
                    bi.r_film_exterior_m2_k_w, 0.0,
                    "slab boundary r_film_exterior_m2_k_w must be zero for ground-contact"
                );
            }
        }
    }

    // ── Test 3: RC network topology ──────────────────────────────────────

    #[test]
    fn beopt_rc_network_topology() {
        let building = parse_hpxml(&beopt_xml_path()).expect("parse BEopt HPXML");
        let defaults_path = project_root().join("python/hares/defaults");
        let defaults = DefaultsStore::load(&defaults_path).expect("load defaults");

        let n_zones = building.zones.len();
        let zone_inputs = building_to_zone_inputs(&building, n_zones);
        let boundary_inputs =
            building_to_boundary_inputs(&building, n_zones, &defaults, 2.0, 10.0, 10.0)
                .expect("building_to_boundary_inputs");
        let zone_caps =
            derive_zone_capacitances(&zone_inputs, site_pressure_for_building(&building)).unwrap();

        assert_eq!(zone_caps.len(), n_zones, "zone capacitances length");

        // Look up zone indices by type, not hardcoded position
        let cond_idx = zone_index(&building, ZoneType::Conditioned);
        let attic_idx = zone_index(&building, ZoneType::Attic);

        // Zone capacitance: C = rho_air * cp_air * V * TCM, with OS-HPXML's one
        // TCM for every zone, furniture mass or not.
        let hares_indoor_cap = 1.2 * 1006.0 * OCHRE_INDOOR_VOLUME_M3 * OS_HPXML_TCM;
        assert_within_pct(
            zone_caps[cond_idx],
            hares_indoor_cap,
            5.0,
            "indoor zone capacitance",
        );

        let hares_attic_cap = 1.2 * 1006.0 * gable_attic_volume_m3() * OS_HPXML_TCM;
        assert_within_pct(
            zone_caps[attic_idx],
            hares_attic_cap,
            5.0,
            "attic zone capacitance",
        );

        // Assemble the RC network
        let (rc, _diag) = assemble_building_rc(
            &boundary_inputs,
            n_zones,
            &zone_caps,
            InteriorLwrMethod::StarMesh,
        )
        .expect("assemble_building_rc must succeed");

        // Zone state rows
        assert_eq!(
            rc.zone_state_rows.len(),
            n_zones,
            "zone_state_rows.len() must equal n_zones"
        );

        // Outdoor column present
        assert!(
            rc.outdoor_col.is_some(),
            "outdoor_col must be Some -- building has outdoor-facing boundaries"
        );

        // State matrix must be square
        assert_eq!(
            rc.a_c.nrows(),
            rc.a_c.ncols(),
            "A_c must be square: {}x{}",
            rc.a_c.nrows(),
            rc.a_c.ncols()
        );

        let n_states = rc.a_c.nrows();

        // Must have more states than just zones (layer nodes exist)
        assert!(
            n_states > n_zones,
            "n_states ({n_states}) must exceed n_zones ({n_zones}) -- layer nodes should exist"
        );

        // All diagonal entries of A_c must be negative (stable dissipative system)
        for i in 0..n_states {
            assert!(
                rc.a_c[(i, i)] <= 0.0,
                "A_c diagonal [{i},{i}] = {} must be <= 0 for stability",
                rc.a_c[(i, i)]
            );
        }

        // layer_info non-empty (exterior surfaces have outer nodes)
        assert!(
            !rc.layer_info.is_empty(),
            "layer_info must be non-empty -- exterior surfaces need outer material nodes"
        );

        // B_ext rows must match state count
        assert_eq!(
            rc.b_ext.nrows(),
            n_states,
            "B_ext row count must match state count"
        );

        // External input columns: outdoor temp is a single driving signal shared across
        // all outdoor-facing boundaries, so n_ext=1 is expected even with many boundaries.
        assert!(
            rc.n_ext > 0,
            "n_ext must be > 0 -- building has external boundary conditions"
        );

        // Print topology summary
        eprintln!("\n=== RC Network Topology ===");
        eprintln!("  zones: {n_zones}");
        eprintln!("  total states: {n_states}");
        eprintln!("  layer nodes: {}", n_states - n_zones);
        eprintln!("  external inputs (n_ext): {}", rc.n_ext);
        eprintln!("  outdoor_col: {:?}", rc.outdoor_col);
        eprintln!("  layer_info entries: {}", rc.layer_info.len());
        eprintln!(
            "  zone capacitances [kJ/K]: {:?}",
            zone_caps.iter().map(|c| c / 1000.0).collect::<Vec<_>>()
        );
        eprintln!(
            "  OCHRE reference indoor cap: {:.0} J/K (HARES: {:.0})",
            OCHRE_INDOOR_CAPACITANCE_JK, zone_caps[cond_idx]
        );
        eprintln!(
            "  OCHRE reference attic cap:  {:.0} J/K (HARES: {:.0})",
            OCHRE_ATTIC_CAPACITANCE_JK, zone_caps[attic_idx]
        );

        eprintln!("[structural] beopt_rc_network_topology: all assertions passed");
    }

    // ── Test 4: Boundary-by-boundary UA diagnostics ────────────────────

    #[test]
    fn beopt_boundary_ua_diagnostics() {
        let building = parse_hpxml(&beopt_xml_path()).expect("parse BEopt HPXML");
        let defaults_path = project_root().join("python/hares/defaults");
        let defaults = DefaultsStore::load(&defaults_path).expect("load defaults");

        let n_zones = building.zones.len();
        let zone_inputs = building_to_zone_inputs(&building, n_zones);
        let boundary_inputs =
            building_to_boundary_inputs(&building, n_zones, &defaults, 2.0, 10.0, 10.0)
                .expect("building_to_boundary_inputs");
        let zone_caps =
            derive_zone_capacitances(&zone_inputs, site_pressure_for_building(&building)).unwrap();

        let (_rc, diag) = assemble_building_rc(
            &boundary_inputs,
            n_zones,
            &zone_caps,
            InteriorLwrMethod::StarMesh,
        )
        .expect("assemble_building_rc must succeed");

        eprintln!("\n=== Boundary-by-Boundary UA Diagnostics ===");
        eprintln!(
            "{:<4} {:<8} {:>10} {:>10} {:>10} {:>6} {:>6} {:<12} {:<10}",
            "idx", "path", "area_m2", "R_total", "UA_W/K", "nodes", "zone", "exterior", "C_kJ/K"
        );
        eprintln!("{}", "-".repeat(90));

        for d in &diag.boundaries {
            let path_str = match d.path {
                RCPath::Precomputed => "LUT",
                RCPath::MaterialLayer => "layers",
                RCPath::FallbackR => "fallbk",
            };
            let ext_str = match d.exterior_target {
                ExteriorTarget::Outdoor => "Outdoor".to_string(),
                ExteriorTarget::Ground => "Ground".to_string(),
                ExteriorTarget::Zone(i) => format!("Zone({i})"),
            };
            eprintln!(
                "{:<4} {:<8} {:>10.2} {:>10.4} {:>10.2} {:>6} {:>6} {:<12} {:>10.2}",
                d.boundary_idx,
                path_str,
                d.area_m2,
                d.r_total_m2_k_w,
                d.ua_w_per_k,
                d.n_rc_nodes,
                d.interior_zone_idx,
                ext_str,
                d.capacitance_j_k / 1000.0,
            );
        }

        eprintln!("{}", "-".repeat(90));
        eprintln!("Total UA: {:.2} W/K", diag.total_ua_w_per_k);
        eprintln!(
            "Zone capacitances [kJ/K]: {:?}",
            diag.zone_capacitances_j_k
                .iter()
                .map(|c| c / 1000.0)
                .collect::<Vec<_>>()
        );
        eprintln!("OCHRE effective total UA: ~559 W/K (with film + halving)");

        // LUT resolution per boundary
        let lut = defaults
            .envelope_lut()
            .expect("envelope LUT must be loaded");
        eprintln!("\n=== LUT Resolution per Boundary ===");
        for bd in &building.boundaries {
            let interior = legacy_zone_type(&bd.interior);
            let exterior = legacy_zone_type(&bd.exterior);
            let name = bd.lut_boundary_name.as_deref().or_else(|| {
                resolve_boundary_name(
                    &bd.boundary_type,
                    interior.as_ref(),
                    exterior.as_ref(),
                    bd.floor_or_ceiling,
                )
            });
            let r_value = bd.assembly_r_value_m2_k_w.or_else(|| {
                let sum: f64 = bd.r_value_layers_m2_k_w.iter().sum();
                if sum > 0.0 { Some(sum) } else { None }
            });
            let result = name.and_then(|n| {
                lut.lookup(
                    n,
                    bd.construction_type.as_deref(),
                    bd.finish_type.as_deref(),
                    bd.insulation_details.as_deref(),
                    r_value,
                )
                .ok()
            });
            let (matched_type, matched_r) = match &result {
                Some(r) => (
                    r.provenance.row.boundary_type.as_str(),
                    r.provenance.row.assembly_r_value_m2_k_w,
                ),
                None => ("MISS", 0.0),
            };
            eprintln!(
                "  {} ({:?}) → name={:?} ct={:?} ft={:?} ins={:?} r={:?} → {} R={:.4}",
                bd.id,
                bd.boundary_type,
                name,
                bd.construction_type,
                bd.finish_type,
                bd.insulation_details,
                r_value,
                matched_type,
                matched_r,
            );
        }
        eprintln!(
            "Boundaries: {} total, {} LUT, {} layers, {} fallback",
            diag.boundaries.len(),
            diag.boundaries
                .iter()
                .filter(|d| d.path == RCPath::Precomputed)
                .count(),
            diag.boundaries
                .iter()
                .filter(|d| d.path == RCPath::MaterialLayer)
                .count(),
            diag.boundaries
                .iter()
                .filter(|d| d.path == RCPath::FallbackR)
                .count(),
        );

        assert!(
            !diag.boundaries.is_empty(),
            "diagnostics must contain at least one boundary"
        );
        assert!(
            diag.total_ua_w_per_k > 0.0,
            "total UA must be positive, got {}",
            diag.total_ua_w_per_k
        );
        for d in &diag.boundaries {
            assert!(
                d.area_m2 > 0.0,
                "boundary {} area must be > 0",
                d.boundary_idx
            );
            assert!(
                d.r_total_m2_k_w > 0.0,
                "boundary {} R_total must be > 0, got {}",
                d.boundary_idx,
                d.r_total_m2_k_w
            );
            assert!(
                d.ua_w_per_k > 0.0,
                "boundary {} UA must be > 0, got {}",
                d.boundary_idx,
                d.ua_w_per_k
            );
        }
    }

    // ── Test 5: UA parity with OCHRE ────────────────────────────────────

    #[test]
    fn beopt_ua_parity() {
        let building = parse_hpxml(&beopt_xml_path()).expect("parse BEopt HPXML");
        let defaults_path = project_root().join("python/hares/defaults");
        let defaults = DefaultsStore::load(&defaults_path).expect("load defaults");

        let n_zones = building.zones.len();
        let zone_inputs = building_to_zone_inputs(&building, n_zones);
        let conversion = hares_core::dwelling::convert_building_boundaries(
            &building,
            n_zones,
            &defaults,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("convert_building_boundaries");
        let boundary_inputs = conversion.inputs;
        let exterior_conditions = conversion.exterior_conditions;
        let zone_caps =
            derive_zone_capacitances(&zone_inputs, site_pressure_for_building(&building)).unwrap();

        let (_rc, diag) = assemble_building_rc(
            &boundary_inputs,
            n_zones,
            &zone_caps,
            InteriorLwrMethod::StarMesh,
        )
        .expect("assemble_building_rc must succeed");

        // Load ASHRAE-correct RC reference. Interior film R is convection-only
        // (TARP h_conv, no h_rad). Longwave radiation is handled by the
        // explicit interior LWR exchange module (ScriptF surface-to-surface).
        // Window U-factor converts IP BTU/(hr*ft2*F) -> SI via x5.678 per
        // ASHRAE 90.1-2022.
        let ref_json_path = project_root().join("tests/fixtures/parity/ashrae_rc_reference.json");
        let ref_json: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&ref_json_path)
                .unwrap_or_else(|e| panic!("read {}: {e}", ref_json_path.display())),
        )
        .expect("parse ashrae_rc_reference.json");
        let ref_boundaries = ref_json["boundaries"].as_array().expect("boundaries array");
        let ref_total_ua = ref_json["total_ua_w_k"].as_f64().unwrap_or(0.0);

        // Aggregate HARES boundary diagnostics by LUT name
        // (OCHRE consolidates walls by type; HARES keeps per-orientation).
        struct AggregatedBoundary {
            ua_w_k: f64,
            area_m2: f64,
            r_film_int_sum: f64,
            r_film_ext_sum: f64,
            capacitance_j_k: f64,
            n_rc_nodes: usize,
            count: usize,
            // The opaque-R precedence (the numeric-fixes ledger's
            // opaque-R precedence entry):
            // whether any member declares an assembly R-value, and the
            // group's expected UA under it: the declared members' R_total
            // is declared R minus the independently computed standard films,
            // plus the boundary's runtime films; undeclared members use the row's.
            any_declared_r: bool,
            expected_ua_w_k: f64,
        }
        // Every outdoor boundary's static baseline evaluates the terrain- and
        // height-corrected annual-average local wind with its construction
        // roughness; outdoor fenestration combines that convective film with
        // glass radiation at the site mean ambient. Verify boundary by boundary.
        for ((bd, conditions), input) in building
            .boundaries
            .iter()
            .zip(&exterior_conditions)
            .zip(&boundary_inputs)
        {
            if bd.exterior != hares_types::ZoneRef::Outdoor {
                continue;
            }
            let is_fenestration = matches!(
                bd.boundary_type,
                BoundaryType::Window | BoundaryType::Skylight
            );
            use hares_physics::film_coefficients::{ZoneLabel, film_resistances};
            let interior = match &bd.interior {
                hares_types::ZoneRef::Modelled(key) if key.0 == "attic" => ZoneLabel::Attic,
                hares_types::ZoneRef::Modelled(key) if key.0 == "garage" => ZoneLabel::Garage,
                hares_types::ZoneRef::Modelled(key) if key.0 == "foundation" => {
                    ZoneLabel::Foundation
                }
                hares_types::ZoneRef::Ground => ZoneLabel::Ground,
                hares_types::ZoneRef::Modelled(_)
                | hares_types::ZoneRef::Outdoor
                | hares_types::ZoneRef::Adiabatic
                | hares_types::ZoneRef::Other(_) => ZoneLabel::Conditioned,
            };
            let tilt_deg = bd.tilt_deg.unwrap_or(90.0);
            let local_wind_m_s = 2.0 * conditions.local_wind_factor;
            let (_, expected_r_ext) = film_resistances(
                tilt_deg,
                interior,
                ZoneLabel::Outdoor,
                local_wind_m_s,
                10.0,
                10.0,
                conditions.roughness,
            );
            let expected_r_ext = if is_fenestration {
                let h_rad = hares_physics::constants::linearised_h_rad(
                    bd.emittance.unwrap_or(hares_envelope::EMISSIVITY_WINDOW),
                    10.0 + hares_physics::constants::CELSIUS_TO_KELVIN,
                );
                1.0 / (1.0 / expected_r_ext + h_rad)
            } else {
                expected_r_ext
            };
            assert_eq!(
                input.r_film_exterior_m2_k_w.to_bits(),
                expected_r_ext.to_bits(),
                "{}: static baseline film uses the terrain/height-corrected local wind",
                bd.id
            );
        }

        let mut hares_by_name: std::collections::HashMap<String, AggregatedBoundary> =
            std::collections::HashMap::new();
        for (bd, diag_bd) in building.boundaries.iter().zip(diag.boundaries.iter()) {
            let interior = legacy_zone_type(&bd.interior);
            let exterior = legacy_zone_type(&bd.exterior);
            let name = bd
                .lut_boundary_name
                .clone()
                .or_else(|| {
                    resolve_boundary_name(
                        &bd.boundary_type,
                        interior.as_ref(),
                        exterior.as_ref(),
                        bd.floor_or_ceiling,
                    )
                    .map(|s| s.to_string())
                })
                .unwrap_or_else(|| format!("Unknown({})", bd.id));
            let entry = hares_by_name
                .entry(name.clone())
                .or_insert(AggregatedBoundary {
                    ua_w_k: 0.0,
                    area_m2: 0.0,
                    r_film_int_sum: 0.0,
                    r_film_ext_sum: 0.0,
                    capacitance_j_k: 0.0,
                    n_rc_nodes: 0,
                    count: 0,
                    any_declared_r: false,
                    expected_ua_w_k: 0.0,
                });
            entry.ua_w_k += diag_bd.ua_w_per_k;
            entry.area_m2 += diag_bd.area_m2;
            entry.r_film_int_sum += diag_bd.r_film_int_m2_k_w * diag_bd.area_m2;
            entry.r_film_ext_sum += diag_bd.r_film_ext_m2_k_w * diag_bd.area_m2;
            entry.capacitance_j_k += diag_bd.capacitance_j_k;
            entry.n_rc_nodes += diag_bd.n_rc_nodes;
            entry.count += 1;
            let declared_ua = bd.assembly_r_value_m2_k_w.map(|declared| {
                let material_r = declared - declared_assembly_standard_films(bd);
                diag_bd.area_m2
                    / (material_r + diag_bd.r_film_int_m2_k_w + diag_bd.r_film_ext_m2_k_w)
            });
            if let Some(ua) = declared_ua {
                entry.any_declared_r = true;
                entry.expected_ua_w_k += ua;
            } else {
                entry.expected_ua_w_k += diag_bd.ua_w_per_k;
            }
        }

        // Compare each OCHRE reference boundary against HARES
        let pct = |h: f64, o: f64| -> f64 {
            if o.abs() > 1e-9 {
                (h - o) / o * 100.0
            } else if h.abs() > 1e-9 {
                f64::INFINITY
            } else {
                0.0
            }
        };

        eprintln!(
            "\n{:=^120}",
            " RC PARITY: HARES vs Reference (per-boundary) "
        );
        eprintln!(
            "{:<20} {:>8} {:>8} {:>6}  {:>8} {:>8} {:>6}  {:>8} {:>8} {:>6}  {:>7} {:>7} {:>6}  {:>3} {:>3}",
            "Boundary",
            "H_UA",
            "R_UA",
            "Δ%",
            "H_Ri",
            "R_Ri",
            "Δ%",
            "H_Re",
            "R_Re",
            "Δ%",
            "H_Cap",
            "R_Cap",
            "Δ%",
            "H_n",
            "R_n"
        );
        eprintln!("{}", "-".repeat(120));

        let mut failures: Vec<String> = Vec::new();
        let mut matched_count = 0usize;

        for ref_bd in ref_boundaries {
            let name = ref_bd["name"].as_str().unwrap_or("?");
            let o_ua = ref_bd["ua_w_k"].as_f64().unwrap_or(0.0);
            let o_area = ref_bd["area_m2"].as_f64().unwrap_or(0.0);
            let o_ri = ref_bd["r_film_int_m2_k_w"].as_f64().unwrap_or(0.0);
            let o_re = ref_bd["r_film_ext_m2_k_w"].as_f64().unwrap_or(0.0);
            let o_cap_kj = ref_bd["capacitance_kj_k"].as_f64().unwrap_or(0.0);
            let o_nodes = ref_bd["n_nodes"].as_u64().unwrap_or(0) as usize;

            // Windows are stored per-window in HARES (Window1 … WindowN) but
            // aggregated under the single "Window" name in the reference.
            // The dedicated aggregate-window comparison below handles them,
            // so skip the direct lookup here.
            if name == "Window" {
                continue;
            }

            let Some(h) = hares_by_name.get(name) else {
                eprintln!("{:<20} -- NO MATCH IN HARES --", name);
                failures.push(format!("{name}: no matching HARES boundary"));
                continue;
            };
            matched_count += 1;

            // Area-weighted average film R for multi-segment boundaries
            let h_ri = if h.area_m2 > 0.0 {
                h.r_film_int_sum / h.area_m2
            } else {
                0.0
            };
            let h_re = if h.area_m2 > 0.0 {
                h.r_film_ext_sum / h.area_m2
            } else {
                0.0
            };
            let h_cap_kj = h.capacitance_j_k / 1000.0;

            let ua_pct = pct(h.ua_w_k, o_ua);
            let ri_pct = pct(h_ri, o_ri);
            let re_pct = pct(h_re, o_re);
            let cap_pct = pct(h_cap_kj, o_cap_kj);

            let flag = |p: f64, tol: f64| -> &str { if p.abs() <= tol { " " } else { "!" } };

            eprintln!(
                "{:<20} {:>8.2} {:>8.2} {:>+5.1}%{} {:>8.4} {:>8.4} {:>+5.1}%{} {:>8.4} {:>8.4} {:>+5.1}%{} {:>7.1} {:>7.1} {:>+5.1}%{} {:>3} {:>3} {}",
                name,
                h.ua_w_k,
                o_ua,
                ua_pct,
                flag(ua_pct, 1.0),
                h_ri,
                o_ri,
                ri_pct,
                flag(ri_pct, 5.0),
                h_re,
                o_re,
                re_pct,
                flag(re_pct, 5.0),
                h_cap_kj,
                o_cap_kj,
                cap_pct,
                flag(cap_pct, 10.0),
                h.n_rc_nodes,
                o_nodes,
                if h.n_rc_nodes == o_nodes { " " } else { "!" },
            );

            // UA: ASHRAE Simple film R values differ from OCHRE's TARP at
            // actual ΔT, so per-boundary UA diverges for non-vertical surfaces.
            // 15% tolerance for individual boundaries.
            //
            // The opaque-R precedence (the numeric-fixes ledger's opaque-R
            // precedence entry) is
            // a deliberate deviation from OCHRE (docs/PHYSICS_DECISIONS.md
            // records it): a boundary group whose members declare an
            // assembly R-value resolves to the declaration, not to the
            // OCHRE row the reference records, so its UA is pinned to the
            // declaration's expectation and the reference's row-as-is UA
            // no longer binds.
            if h.any_declared_r {
                let expected_pct = pct(h.ua_w_k, h.expected_ua_w_k);
                eprintln!(
                    "    the declared-R precedence: group declares assembly R; UA pinned to
                     the declaration's \
                     expectation {:.2} W/K ({:+.1}%)",
                    h.expected_ua_w_k, expected_pct
                );
                if expected_pct.abs() > 0.1 {
                    failures.push(format!(
                        "{name} UA (the declared-R expectation): {:.2} vs {:.2} ({:+.1}%)",
                        h.ua_w_k, h.expected_ua_w_k, expected_pct
                    ));
                }
            } else if o_ua >= 1.0 && ua_pct.abs() > 15.0 {
                failures.push(format!(
                    "{name} UA: {:.2} vs {:.2} ({:+.1}%)",
                    h.ua_w_k, o_ua, ua_pct
                ));
            }
            // Film R_int: ASHRAE Simple (fixed h_conv by orientation) diverges
            // from OCHRE's TARP-at-actual-ΔT. Horizontal surfaces in particular
            // differ substantially: Simple gives 0.948 (reduced) or 4.040
            // (enhanced), while OCHRE's TARP gives intermediate values.
            // Tolerate large R_film divergence as these are expected physics
            // differences between the two linearization approaches.
            if o_ri > 0.01 && ri_pct.abs() > 100.0 && (h_ri - o_ri).abs() > 0.1 {
                failures.push(format!(
                    "{name} R_film_int: {:.4} vs {:.4} ({:+.1}%)",
                    h_ri, o_ri, ri_pct
                ));
            }
            // The reference exterior film evaluates the meteorological wind
            // unadjusted. The static baseline evaluates the terrain- and
            // height-corrected local wind at the surface centroid, which at
            // residential heights is no greater than the meteorological wind,
            // so an outdoor exterior film can only be at least the reference.
            // A film below the reference would mean the correction was dropped;
            // the exact baseline value is pinned by the envelope conversion
            // tests.
            if o_re > 0.01 && o_ri - o_re > 1e-6 && h_re < o_re - 1e-6 {
                failures.push(format!(
                    "{name} R_film_ext: {:.4} is below the unadjusted-wind reference {:.4} ({:+.1}%)",
                    h_re, o_re, re_pct
                ));
            }
            // Capacitance within 10% or 50 kJ/K
            if o_cap_kj > 10.0 && cap_pct.abs() > 10.0 && (h_cap_kj - o_cap_kj).abs() > 50.0 {
                failures.push(format!(
                    "{name} capacitance: {:.1} vs {:.1} kJ/K ({:+.1}%)",
                    h_cap_kj, o_cap_kj, cap_pct
                ));
            }
            // Node count exact
            if h.n_rc_nodes != o_nodes {
                failures.push(format!("{name} n_nodes: {} vs {}", h.n_rc_nodes, o_nodes));
            }
            // Area within 1%
            let area_pct = pct(h.area_m2, o_area);
            if o_area > 0.1 && area_pct.abs() > 1.0 {
                failures.push(format!(
                    "{name} area: {:.2} vs {:.2} m² ({:+.1}%)",
                    h.area_m2, o_area, area_pct
                ));
            }
        }

        // Total UA
        let hares_total = diag.total_ua_w_per_k;
        let total_pct = pct(hares_total, ref_total_ua);
        eprintln!("{}", "-".repeat(120));
        eprintln!(
            "{:<20} {:>8.2} {:>8.2} {:>+5.1}%",
            "TOTAL UA", hares_total, ref_total_ua, total_pct
        );

        // Aggregate unmatched HARES window boundaries and compare to OCHRE "Window"
        let hares_window_ua: f64 = hares_by_name
            .iter()
            .filter(|(name, _)| name.starts_with("Unknown(Window"))
            .map(|(_, agg)| agg.ua_w_k)
            .sum();
        let hares_window_area: f64 = hares_by_name
            .iter()
            .filter(|(name, _)| name.starts_with("Unknown(Window"))
            .map(|(_, agg)| agg.area_m2)
            .sum();
        // Recompute two independent window UA expectations: the NFRC Step-1
        // rated decomposition that the reference fixture records, and the
        // site-baseline decomposition that the assembled network carries.
        let mut nfrc_window_ua = 0.0;
        let mut site_window_ua = 0.0;
        for (bd, input) in building.boundaries.iter().zip(&boundary_inputs) {
            if !matches!(
                bd.boundary_type,
                BoundaryType::Window | BoundaryType::Skylight
            ) {
                continue;
            }
            let u_factor = building
                .fenestration(&bd.boundary_type, &bd.id)
                .and_then(|window| window.u_factor_w_m2_k)
                .expect("fenestration boundary has a parsed U-factor");
            let (r_glass, r_int, r_ext_nfrc) =
                hares_physics::solar::window_u_factor_decomposition(u_factor)
                    .expect("valid window U-factor");
            nfrc_window_ua += bd.area_m2 / (r_glass + r_int + r_ext_nfrc);
            site_window_ua += bd.area_m2
                / (input.fallback_r_m2_k_w
                    + input.r_film_interior_m2_k_w
                    + input.r_film_exterior_m2_k_w);
        }
        let ref_window = ref_boundaries
            .iter()
            .find(|b| b["name"].as_str() == Some("Window"));
        if let Some(ow) = ref_window {
            let o_win_ua = ow["ua_w_k"].as_f64().unwrap_or(0.0);
            let o_win_area = ow["area_m2"].as_f64().unwrap_or(0.0);
            let hares_u = if hares_window_area > 0.0 {
                hares_window_ua / hares_window_area
            } else {
                0.0
            };
            let ref_u = if o_win_area > 0.0 {
                o_win_ua / o_win_area
            } else {
                0.0
            };
            eprintln!("\n  Window comparison (aggregated):");
            eprintln!(
                "    HARES: UA={:.2} W/K, area={:.2} m², U={:.3} W/(m²·K)",
                hares_window_ua, hares_window_area, hares_u
            );
            eprintln!(
                "    Ref:  UA={:.2} W/K, area={:.2} m², U={:.3} W/(m²·K)",
                o_win_ua, o_win_area, ref_u
            );
            eprintln!(
                "    Delta UA: {:.2} W/K ({:+.1}%)",
                hares_window_ua - o_win_ua,
                pct(hares_window_ua, o_win_ua)
            );
            eprintln!(
                "    NOTE: OCHRE uses raw HPXML UFactor={:.2} as SI W/(m²·K).",
                ref_u
            );
            eprintln!(
                "          HPXML UFactor is in BTU/(hr·ft²·°F). Correct SI = {:.2} × 5.678 = {:.3} W/(m²·K).",
                ref_u,
                ref_u * 5.678
            );
            eprintln!(
                "          HARES correctly converts: U={:.3} W/(m²·K). OCHRE window R is {:.1}× too high.",
                hares_u,
                (1.0 / ref_u) / (1.0 / hares_u)
            );
            // Area should match within 1%
            let area_pct = pct(hares_window_area, o_win_area);
            if o_win_area > 0.1 && area_pct.abs() > 1.0 {
                failures.push(format!(
                    "Window area: {:.2} vs {:.2} m² ({:+.1}%)",
                    hares_window_area, o_win_area, area_pct
                ));
            }
            // The NFRC Step-1 rated decomposition must still match the
            // reference within 1% (the IP-U -> SI conversion and Simple
            // Glazing Model gate); the assembled network carries the site
            // combined exterior film baseline instead.
            let nfrc_ua_pct = pct(nfrc_window_ua, o_win_ua);
            if o_win_ua > 1.0 && nfrc_ua_pct.abs() > 1.0 {
                failures.push(format!(
                    "Window NFRC Step-1 UA: {:.2} vs {:.2} W/K ({:+.1}%)",
                    nfrc_window_ua, o_win_ua, nfrc_ua_pct
                ));
            }
            let site_ua_pct = pct(hares_window_ua, site_window_ua);
            if site_window_ua > 1.0 && site_ua_pct.abs() > 0.1 {
                failures.push(format!(
                    "Window assembled site-baseline UA: {:.2} vs {:.2} W/K ({:+.1}%)",
                    hares_window_ua, site_window_ua, site_ua_pct
                ));
            }
            eprintln!(
                "    NFRC Step-1 UA={:.2} W/K ({:+.1}%), site baseline UA={:.2} W/K",
                nfrc_window_ua, nfrc_ua_pct, site_window_ua
            );
            matched_count += 1;
        }

        // Remaining unmatched HARES boundaries (non-window)
        for (name, agg) in &hares_by_name {
            if name.starts_with("Unknown(Window") {
                continue; // already handled above
            }
            let matched = ref_boundaries
                .iter()
                .any(|b| b["name"].as_str() == Some(name.as_str()));
            if !matched {
                eprintln!(
                    "  WARNING: HARES boundary '{}' (UA={:.2}, area={:.2}) has no reference match",
                    name, agg.ua_w_k, agg.area_m2
                );
            }
        }

        eprintln!(
            "\n  Matched: {}/{} reference boundaries",
            matched_count,
            ref_boundaries.len()
        );

        assert_within_pct(hares_total, ref_total_ua, 8.0, "total building UA");

        // Verify ground-contact (Floor) boundary has r_film_ext == 0.0.
        // ASHRAE HoF 2021 Ch. 17: ground is a fixed-temperature node; no
        // convective exterior film applies. Matches HARES conversions.rs
        // slab r_film_ext = 0.0 convention.
        if let Some(floor) = ref_boundaries
            .iter()
            .find(|b| b["name"].as_str() == Some("Floor"))
        {
            let re = floor["r_film_ext_m2_k_w"]
                .as_f64()
                .expect("Floor r_film_ext_m2_k_w must be a number");
            assert_eq!(
                re, 0.0,
                "Floor r_film_ext_m2_k_w must be zero for ground-contact boundary per ASHRAE HoF 2021 Ch. 17"
            );
        }

        // Zone capacitances within 1%, OS-HPXML's one TCM for every zone.
        let cond_idx = zone_index(&building, ZoneType::Conditioned);
        let attic_idx = zone_index(&building, ZoneType::Attic);
        let hares_indoor_cap = 1.2 * 1006.0 * OCHRE_INDOOR_VOLUME_M3 * OS_HPXML_TCM;
        assert_within_pct(
            zone_caps[cond_idx],
            hares_indoor_cap,
            1.0,
            "indoor zone capacitance",
        );
        let hares_attic_cap = 1.2 * 1006.0 * gable_attic_volume_m3() * OS_HPXML_TCM;
        assert_within_pct(
            zone_caps[attic_idx],
            hares_attic_cap,
            1.0,
            "attic zone capacitance",
        );

        // Report all failures at the end for visibility.  The per-boundary
        // checks above accumulate every divergence; any nonzero count means
        // HARES disagrees with the ASHRAE reference fixture beyond the
        // documented tolerance.
        if !failures.is_empty() {
            eprintln!("\n  RC PARITY FAILURES ({}):", failures.len());
            for f in &failures {
                eprintln!("    - {f}");
            }
            panic!("{} RC parity failures", failures.len());
        }
    }

    /// The real BEopt slab's assembled StarMesh network conducts through the
    /// real concrete-and-carpet RC stack and the combined convection-plus-radiation
    /// interior film; the diagnostic reports the same covered series with the
    /// convection-only StarMesh film (the coupled 2D Kiva domain owns soil heat
    /// flow, so no ISO fictitious soil resistance is present).
    #[test]
    fn beopt_slab_star_mesh_conductance_matches_the_combined_interior_film() {
        let building = parse_hpxml(&beopt_xml_path()).expect("parse BEopt HPXML");
        let defaults = DefaultsStore::load(&project_root().join("python/hares/defaults"))
            .expect("load defaults");
        let n_zones = building.zones.len();
        let zone_inputs = building_to_zone_inputs(&building, n_zones);
        let boundary_inputs =
            building_to_boundary_inputs(&building, n_zones, &defaults, 2.0, 10.0, 10.0)
                .expect("building_to_boundary_inputs");
        let zone_caps =
            derive_zone_capacitances(&zone_inputs, site_pressure_for_building(&building)).unwrap();
        let slab_idx = building
            .boundaries
            .iter()
            .position(|boundary| boundary.id == "Slab1")
            .expect("the fixture has Slab1");
        // A large, thin guard surface stays near zone-air temperature, making
        // the enclosure's combined-film approximation exact to the required
        // tolerance. The slab under test still comes from the real HPXML parse
        // and production boundary conversion.
        let mut guard = boundary_inputs[slab_idx].clone();
        guard.area_m2 = 1.0e5;
        guard.exterior = ExteriorTarget::Outdoor;
        guard.precomputed_rc.clear();
        guard.material_layers = vec![hares_envelope::LayerInput {
            thickness_m: 0.001,
            conductivity_w_m_k: 10.0,
            density_kg_m3: 1000.0,
            specific_heat_j_kg_k: 800.0,
            area_m2: guard.area_m2,
        }];
        let mut assembly_inputs = boundary_inputs.clone();
        assembly_inputs.push(guard);
        let (rc, diagnostics) = assemble_building_rc(
            &assembly_inputs,
            n_zones,
            &zone_caps,
            InteriorLwrMethod::StarMesh,
        )
        .expect("assemble_building_rc");

        let slab = &boundary_inputs[slab_idx];
        let diagnostic = &diagnostics.boundaries[slab_idx];
        assert_eq!(diagnostic.exterior_target, ExteriorTarget::Ground);
        assert_eq!(rc.ground_cols.len(), 1, "the fixture has one ground depth");

        let material_r: f64 = slab
            .precomputed_rc
            .iter()
            .map(|layer| layer.resistance_m2_k_w)
            .sum();
        let h_conv = 1.0 / slab.r_film_interior_m2_k_w;
        let h_rad = hares_physics::constants::linearised_h_rad(slab.interior_emissivity, 293.15);
        let combined_film_r = 1.0 / (h_conv + h_rad);
        let expected_ua = slab.area_m2 / (material_r + combined_film_r);
        let actual_ua = dc_zone_air_to_ground_conductance_w_per_k(&rc, rc.ground_cols[0].1);

        assert_within_pct(
            actual_ua,
            expected_ua,
            1.0,
            "assembled slab StarMesh conductance",
        );
        let expected_diagnostic_ua = slab.area_m2 / (material_r + slab.r_film_interior_m2_k_w);
        assert_within_pct(
            diagnostic.ua_w_per_k,
            expected_diagnostic_ua,
            1.0,
            "slab diagnostic conductance with the convection-only StarMesh film",
        );
    }

    // -- Test 6: Floor slab ISO 13370 analytical oracle -----------------
    //
    // The production slab now couples to Kiva, but the ISO 13370 kernel stays
    // available as an analytical oracle. This pins its zone-to-ground
    // resistance, equivalent Kusuda depth, and the distinct convection-only
    // interior-film convention for the BEopt example.
    #[test]
    fn floor_slab_iso13370_total_r_hand_computed() {
        use hares_physics::film_coefficients::{SurfaceRoughness, ZoneLabel, film_resistances};
        use hares_physics::ground::{
            DEFAULT_SOIL_CONDUCTIVITY_W_M_K, DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            ISO13370_DEFAULT_WALL_THICKNESS_M, ISO13370_R_SI_M2_K_W, SlabGroundInput,
            iso13370_slab_ground,
        };

        // BEopt_example slab: area = 111.48 m², perimeter = 42.67 m, 4 in.
        // concrete, 80% R-2 carpet, no perimeter or under-slab insulation.
        let slab_area_m2 = 111.483648;
        let perimeter_m = 42.672;
        let input = SlabGroundInput {
            area_m2: slab_area_m2,
            exposed_perimeter_m: perimeter_m,
            burial_depth_m: 0.0,
            soil_conductivity_w_m_k: DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            wall_thickness_m: ISO13370_DEFAULT_WALL_THICKNESS_M,
            slab_thickness_m: 0.1016,
            carpet_fraction: 0.8,
            carpet_r_m2_k_w: 2.08 * 0.17611018368230488,
            whole_slab_insulation_r_m2_k_w: 0.0,
            vertical_edge_insulation: None,
            horizontal_edge_insulation: None,
        };
        let thermal = iso13370_slab_ground(&input).expect("the BEopt slab input is valid");

        // R_total is the fictitious soil, the floor build-up and the standard
        // downward surface resistance.
        let r_total = thermal.r_fictitious_m2_k_w + thermal.r_floor_m2_k_w + ISO13370_R_SI_M2_K_W;
        assert!(
            (r_total - thermal.r_total_m2_k_w).abs() < 1e-9,
            "R_total must equal R_fictitious + R_floor + R_si"
        );
        // The ISO analytical anchor remains stable independently of the
        // production Kiva-coupled RC read-back.
        assert!(
            (thermal.r_total_m2_k_w - 1.9622790144447055).abs() < 1e-9,
            "the BEopt slab ISO R_total moved: {}",
            thermal.r_total_m2_k_w
        );
        let ua_w_per_k = slab_area_m2 / thermal.r_total_m2_k_w;
        assert!(
            (ua_w_per_k - 56.81335181151501).abs() < 1e-9,
            "the BEopt slab UA moved: {ua_w_per_k}"
        );

        // Interior film resistance for a horizontal downward-facing surface
        // (tilt 180, Conditioned -> Ground, ASHRAE Simple reduced branch).
        // The RC network keeps this convection-only film; the standard's 0.17
        // rides the reported total, not the film.
        let (r_film_int, r_film_ext) = film_resistances(
            180.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Ground,
            2.0,
            10.0,
            10.0,
            SurfaceRoughness::MediumRough,
        );
        assert_eq!(r_film_ext, 0.0, "the ground exterior film must be zero");
        assert!(
            (r_film_int - 1.054_852).abs() < 0.01,
            "the slab interior film must stay the convection-only StarMesh film, got {r_film_int}"
        );
        assert!(
            r_film_int > ISO13370_R_SI_M2_K_W,
            "the reported standard surface resistance must not replace the StarMesh film"
        );

        // The equivalent Kusuda depth is the standard's damped value, not the
        // old 0.5 m slab constant.
        assert!(
            (thermal.effective_ground_depth_m - 1.654_727_431_349_085_6).abs() < 1e-9,
            "the equivalent ground depth moved: {}",
            thermal.effective_ground_depth_m
        );
    }

    // ── Test 7: Interior film resistance regression ─────────────────
    //
    // Locks in the convection-only interior film resistance convention.
    // R_film_int = 1/h_conv (TARP natural convection only). Longwave
    // radiation is handled entirely by the explicit interior LWR exchange
    // module (ScriptF surface-to-surface), not by the linearized h_rad
    // in the film coefficient. This matches EnergyPlus Eng.Ref "Inside
    // Heat Balance" which explicitly separates q''_conv (h_c only) from
    // q''_LWX (surface-to-surface LWR).
    //
    // The ASHRAE "Simple" interior convection algorithm (E+ default,
    // ConvectionCoefficients.cc:1829-1885) returns fixed convection-only
    // h_conv values by surface orientation, derived from ASHRAE 1985
    // Table 1 surface conductances with the radiative component
    // subtracted. For vertical surfaces: h_conv = 3.076 W/(m²·K),
    // R_conv = 0.325 m²·K/W.
    //
    // ASHRAE Handbook of Fundamentals 2021, Ch. 26 Table 1 gives the
    // COMBINED film resistance (convection + radiation) as 0.120 m²·K/W
    // for vertical walls. The convection-only portion is ~0.325 m²·K/W
    // (ASHRAE Simple, matching TARP at ΔT=12.9°C). The radiative portion
    // (h_rad ≈ 5.14 W/(m²·K)) is handled by the interior LWR module,
    // not by R_film_int.
    #[test]
    fn ashrae_interior_film_resistance_regression() {
        use hares_physics::film_coefficients::{SurfaceRoughness, ZoneLabel, film_resistances};

        // Vertical wall, Conditioned interior, Outdoor exterior.
        let (r_int_wall, _) = film_resistances(
            90.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Outdoor,
            2.0,
            10.0,
            10.0,
            SurfaceRoughness::MediumRough,
        );
        let h_conv = 3.076_f64; // ASHRAE Simple vertical
        let r_conv_only = 1.0 / h_conv;
        assert!(
            (r_int_wall - r_conv_only).abs() < 0.01,
            "vertical wall R_i={r_int_wall:.4} must equal 1/h_conv ≈ {r_conv_only:.4} \
             (convection-only from ASHRAE Simple interior algorithm). \
             LWR is handled by the interior exchange module, not R_film."
        );

        // Ceiling from below (Conditioned looking up at Attic boundary).
        // ASHRAE Simple: horizontal, above_hotter determines enhanced/reduced.
        // With attic above and cooler (16.67°C vs 20°C), above_hotter=false
        // → reduced h_conv = 0.948, R = 1.055.
        let (r_int_ceiling, _) = film_resistances(
            0.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Attic,
            2.0,
            10.0,
            10.0,
            SurfaceRoughness::MediumRough,
        );
        assert!(
            r_int_ceiling > 0.1 && r_int_ceiling < 1.2,
            "ceiling R_i={r_int_ceiling:.4} out of convection-only range \
             [0.1, 1.2] m²·K/W."
        );

        // Floor from above (Conditioned looking down at Ground -- heat flow
        // down, stable).  Convection-only R_film for horizontal, above_hotter=false.
        let (r_int_floor, _) = film_resistances(
            0.0,
            ZoneLabel::Conditioned,
            ZoneLabel::Ground,
            2.0,
            10.0,
            10.0,
            SurfaceRoughness::MediumRough,
        );
        assert!(
            r_int_floor > 0.1 && r_int_floor < 0.5,
            "floor (heat flow down) R_i={r_int_floor:.4} out of convection-only range \
             [0.1, 0.5] m²·K/W."
        );

        // Regression guard: R_film_int MUST be convection-only.
        // The old combined R_film ≈ 0.120 violated this by baking h_rad
        // into the film resistance, causing double-counting with the
        // interior LWR module.
        assert!(
            r_int_wall > 0.25,
            "vertical wall R_i={r_int_wall:.4} < 0.25 -- appears to include h_rad \
             (combined film regression). Interior film must be convection-only; \
             LWR is handled by the explicit interior exchange module."
        );
    }

    /// The real BEopt dwelling's two pitched attic roofs reach the thermal
    /// solver's exterior-surface wiring with the terrain- and
    /// height-corrected suburban centroid wind factor, the asphalt-shingle
    /// roughness, and the static baseline film derived from the same weather
    /// file.
    #[test]
    fn beopt_attic_roofs_wire_suburban_centroid_wind_and_roughness() {
        use hares_core::Dwelling;
        use hares_envelope::thermal_solver::BoundaryCategory;
        use hares_physics::film_coefficients::{SurfaceRoughness, ZoneLabel, film_resistances};
        use hares_physics::infiltration::{TerrainClass, terrain_wind_speed_for_class};

        let unused_csv = std::env::temp_dir().join("beopt_roof_wiring_unused.csv");
        let (_held_weather, weather_path) = super::beopt_config::beopt_held_weather();
        let config = super::beopt_config::beopt_config(unused_csv, weather_path.clone());
        let dwelling = Dwelling::from_config(config).expect("the BEopt dwelling builds");
        let solver_config = dwelling.thermal_solver().config();

        let mut roofs: Vec<_> = solver_config
            .exterior_surfaces
            .iter()
            .filter(|surface| surface.boundary_category == Some(BoundaryCategory::Roof))
            .collect();
        roofs.sort_by(|a, b| a.azimuth_deg.total_cmp(&b.azimuth_deg));
        assert_eq!(
            roofs.len(),
            2,
            "BEopt has two pitched attic roofs wired as exterior surfaces"
        );
        assert_eq!(roofs[0].azimuth_deg, 0.0, "Roof1 North azimuth");
        assert_eq!(roofs[1].azimuth_deg, 180.0, "Roof2 South azimuth");

        let weather =
            hares_input::parse_weather(&weather_path).expect("the shared BEopt weather parses");
        let n = weather.len().max(1) as f64;
        let avg_wind_m_s = weather.wind_speed_m_s.iter().sum::<f64>() / n;
        let avg_ambient_c = weather.dry_bulb_c.iter().sum::<f64>() / n;
        let avg_ground_c = weather.ground_temp_c.iter().sum::<f64>() / n;

        let expected_tilt_deg = f64::atan(6.0 / 12.0).to_degrees();
        let roof_area_m2 = 670.8204 * 0.092_903_04;
        // OpenStudio-HPXML `apply_roofs`: wall top plus half the gable rise
        // at the roof's plan centroid.
        let roof_centroid_m =
            2.4384 + 0.5 * f64::sin(expected_tilt_deg.to_radians()) * f64::sqrt(roof_area_m2);
        let expected_local_wind_factor =
            terrain_wind_speed_for_class(1.0, TerrainClass::Suburban, roof_centroid_m);
        assert!(
            (expected_local_wind_factor - 0.592_357_78).abs() < 1e-8,
            "suburban roof centroid wind factor must be 0.59235778, got \
             {expected_local_wind_factor}"
        );

        let expected_r_film_ext = film_resistances(
            expected_tilt_deg,
            ZoneLabel::Attic,
            ZoneLabel::Outdoor,
            avg_wind_m_s * expected_local_wind_factor,
            avg_ground_c,
            avg_ambient_c,
            SurfaceRoughness::VeryRough,
        )
        .1;
        let unadjusted_r_film_ext = film_resistances(
            expected_tilt_deg,
            ZoneLabel::Attic,
            ZoneLabel::Outdoor,
            avg_wind_m_s,
            avg_ground_c,
            avg_ambient_c,
            SurfaceRoughness::VeryRough,
        )
        .1;

        for roof in &roofs {
            assert!(
                (roof.tilt_deg - expected_tilt_deg).abs() < 1e-12,
                "roof tilt {} deg must match the 6:12 pitch {expected_tilt_deg} deg",
                roof.tilt_deg
            );
            assert_eq!(
                roof.local_wind_factor.to_bits(),
                expected_local_wind_factor.to_bits(),
                "roof local wind factor must be the suburban centroid factor on bits"
            );
            assert_eq!(
                roof.roughness_factor, 2.17,
                "asphalt shingles are VeryRough (r_f = 2.17)"
            );
            assert_eq!(roof.emissivity, 0.91, "roof emittance");
            assert_eq!(roof.absorptance, 0.85, "roof solar absorptance");
            assert!(
                roof.rad_frac > 0.0 && roof.rad_res_k_w > 0.0,
                "the attic roof must run the eliminated-skin branch"
            );
            assert_eq!(
                roof.baseline_conductance_w_k.to_bits(),
                (roof.area_m2 / expected_r_film_ext).to_bits(),
                "baseline film conductance must come from the local-wind film on bits"
            );
            assert!(
                roof.baseline_conductance_w_k < roof.area_m2 / unadjusted_r_film_ext,
                "the terrain-corrected baseline conductance must sit below the unadjusted \
                 met-wind conductance"
            );
        }
    }
}
