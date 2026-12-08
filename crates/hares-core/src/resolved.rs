//! The resolved-parameter read-back: the model the physics actually uses,
//! computed at assembly, after defaults, autosizing and overrides and
//! before warm-up, and read back through [`crate::Dwelling::resolved_model`]
//! and `DwellingBlueprint::validate` (the runtime-memory ledger's read-back
//! entry). SI units throughout the parameter values.

use chrono::NaiveDateTime;
use hares_envelope::boundary_rc::{
    BoundaryDiagnostic, BoundaryInput, ExteriorTarget, cut_same_zone_fin,
};
use hares_input::hpxml::BoundaryType;
use hares_input::{SetpointSource, SiteLocation};
use hares_types::{EndUse, EquipmentId, HaresError, ResolvedParameter, Warning};

/// The envelope half of the read-back, computed where the RC network is
/// assembled (`build_default_solvers`) and carried to the dwelling's
/// assembly, which adds the equipment's half.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedEnvelope {
    pub boundaries: Vec<ResolvedBoundary>,
    pub windows: Vec<ResolvedWindow>,
}

/// The parameters the physics actually uses, per equipment (the built
/// equipment's own resolved values, the active setpoint sources the
/// schedule resolution stamped on its spec, and the end use the equipment
/// declares), the assembled envelope, the resolved site and clock, and the
/// assembly's construction-time warnings as caller-readable values.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedModel {
    pub equipment: Vec<ResolvedEquipment>,
    pub boundaries: Vec<ResolvedBoundary>,
    pub windows: Vec<ResolvedWindow>,
    pub infiltration: ResolvedInfiltration,
    pub site: SiteLocation,
    /// The run's horizon and clock, so a caller can check a table's row
    /// count against the engine.
    pub clock: ResolvedClock,
    /// The construction- and assembly-time warnings collected up through
    /// actor registration, in report order: the caller-readable channel
    /// `DwellingBlueprint::validate` and `Dwelling::resolved_model` carry,
    /// as `hares_types`' warning contract requires (a log line is never
    /// the only signal). Immutable after assembly: the dwelling's own
    /// drain ([`crate::Dwelling::take_warnings`]) and run record each retain up to
    /// [`crate::dwelling::WarningLog::CAPACITY`] entries (further warnings
    /// are counted, not stored), and warm-up and stepping never touch this
    /// snapshot.
    pub warnings: Vec<Warning>,
}

/// The run's clock at assembly: the first step's local standard time, the
/// site offset it is labelled at, the step, and the simulated step count
/// of the configured horizon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedClock {
    /// The first step's local standard time (the fixed-offset clock's own
    /// wall clock; DST never moves it).
    pub start: NaiveDateTime,
    /// The site's standard-time offset from UTC, in seconds.
    pub utc_offset_s: i32,
    /// The step, in seconds.
    pub time_res_s: u32,
    /// The simulated step count: the configured duration's whole steps.
    pub steps: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedEquipment {
    pub name: String,
    pub id: EquipmentId,
    pub end_use: EndUse,
    pub parameters: Vec<ResolvedParameter>,
    /// The active heating-side setpoint source, copied from the spec the
    /// schedule resolution stamped (`SetpointSource`, the inputs ledger's
    /// setpoint-source rule).
    pub heating_setpoint: Option<SetpointSource>,
    /// The active cooling-side setpoint source.
    pub cooling_setpoint: Option<SetpointSource>,
}

/// Where a boundary's resistance came from: the winner of the opaque-R
/// precedence (the numeric-fixes ledger's opaque-R precedence entry). A
/// declared assembly R-value (`AssemblyEffectiveRValue` or `RValue`) sets
/// the matched LUT row's layer resistances when the boundary takes the
/// LUT path, or the fallback's single resistor when it does not; the LUT
/// row's own construction R wins only where nothing is declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RValueSource {
    /// The declared assembly R-value set the resistance: over the matched
    /// LUT row's layer distribution (scaled by `k`, the row's capacitances
    /// kept), or as the fallback's single resistor on a LUT miss.
    DeclaredAssemblyR,
    /// The matched LUT row's own construction R: nothing declared, the
    /// row's layers as they stand (OCHRE's behavior).
    LutRowR,
    /// The boundary's explicit material layers.
    MaterialLayers,
    /// The single-resistor fallback with nothing declared: the
    /// `NominalRValue` layer sum, else the default R, after a LUT miss.
    FallbackR,
    /// The F-factor perimeter method (a slab): no declared R drives it.
    SlabFfactor,
}

impl RValueSource {
    /// The provenance label: the winning source, in the form the Python
    /// read-back records.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::DeclaredAssemblyR => "declared assembly R",
            Self::LutRowR => "LUT row",
            Self::MaterialLayers => "material layers",
            Self::FallbackR => "fallback R",
            Self::SlabFfactor => "F-factor slab",
        }
    }
}

/// One assembled boundary: the physical layer-series resistance plus films,
/// the films that make up part of it, the network's full-stack capacitance,
/// and the kept layers' own resistances and capacitances (per area), outside
/// to inside. A same-zone fin's series runs from its zero-flux plane to its
/// inside face; its node-centred wiring omits the cut surface's opening stub.
/// Layers are empty for slab (F-factor) boundaries: the F-factor perimeter
/// conductance is not a layer stack.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedBoundary {
    pub id: String,
    pub kind: BoundaryType,
    pub area_m2: f64,
    /// Assembly R, films included: the physical kept-layer series. For a
    /// same-zone fin this runs from the zero-flux plane to the inside face.
    pub r_effective_m2k_w: f64,
    /// Interior plus exterior film resistance (the exterior film zero
    /// where the assembly applies none).
    pub films_m2k_w: f64,
    /// The boundary's assembled thermal capacitance.
    pub c_j_k: f64,
    /// Whether the boundary faces no outside: the parser's same-zone
    /// surfaces (the interior partition wall, the furniture mass), whose
    /// construction the network keeps as a dead-end fin from the adiabatic
    /// zero-flux plane to the inside face. The effective R follows that cut.
    pub same_zone: bool,
    /// The winning source of the boundary's resistance (the opaque-R
    /// precedence): the declared assembly R-value, the LUT row's own
    /// construction R, the explicit material layers, the fallback, or
    /// the F-factor slab method.
    pub r_source: RValueSource,
    pub layers: Vec<ResolvedLayer>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedLayer {
    pub r_m2k_w: f64,
    /// Per-area capacitance.
    pub c_j_m2k: f64,
}

/// One window's resolved glazing properties: the effective SHGC and
/// U-factor the solar and conduction models use (the shading coefficients
/// applied), not the raw HPXML declarations.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedWindow {
    pub id: String,
    pub area_m2: f64,
    pub u_w_m2k: f64,
    pub shgc: f64,
}

/// The dwelling's infiltration inputs as the assembly resolved them: the
/// blower-door ACH50, the effective leakage area (SI), or the constant
/// rate the synthetic inputs fix.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedInfiltration {
    pub ach50: Option<f64>,
    pub ela_m2: Option<f64>,
    pub constant_ach: Option<f64>,
    /// The infiltration height the AIM-2 model runs at, in metres, when the
    /// model runs: the declared `<InfiltrationHeight>`, else the
    /// OpenStudio-HPXML estimate (the defaults code the infiltration
    /// default entry ports). `None` when the run takes no AIM-2 path (a
    /// constant ACH, or no infiltration measurement).
    pub height_m: Option<f64>,
    /// The flue-or-chimney flag the AIM-2 model runs at: the declared
    /// `<HasFlueOrChimneyInConditionedSpace>`, else the OpenStudio-HPXML
    /// rule over the resolved heating systems and water heaters. `None`
    /// when the run takes no AIM-2 path.
    pub has_flue: Option<bool>,
    /// The shielding class the infiltration methods read: the declared
    /// `<ShieldingofHome>`, else the facility type's default; `None` when
    /// the resolution never had what it needs (no method read one).
    pub shielding: Option<hares_physics::infiltration::ShieldingClass>,
}

/// The AIM-2 model's evaluated defaults, recorded as the solver built them:
/// the height the coefficients ran at and the flue flag they ran with, the
/// declared inputs when given and the OpenStudio-HPXML rules' outcomes
/// otherwise, with the shielding class every infiltration method read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Aim2Defaults {
    pub height_m: f64,
    pub has_flue: bool,
    pub shielding: hares_physics::infiltration::ShieldingClass,
}

/// The envelope half of the read-back, from the assembled RC network: the
/// boundary inputs (the layers as fed to assembly), the RC diagnostics
/// (the effective R and C the network reports) and the thermal config's
/// resolved window properties keyed by surface id (the boundary index)
/// with the ids in the config's sorted order.
pub(crate) fn resolved_envelope(
    building: &hares_input::hpxml::Building,
    boundary_inputs: &[BoundaryInput],
    diagnostics: &[BoundaryDiagnostic],
    window_properties: &std::collections::HashMap<
        u32,
        hares_envelope::thermal_solver::WindowSolarProperties,
    >,
    window_ids_sorted: &[u32],
) -> Result<ResolvedEnvelope, HaresError> {
    let mut boundaries = Vec::with_capacity(diagnostics.len());
    for diagnostic in diagnostics {
        let idx = diagnostic.boundary_idx;
        let Some(input) = boundary_inputs.get(idx) else {
            continue;
        };
        let Some(bd) = building.boundaries.get(idx) else {
            continue;
        };
        let same_zone = matches!(diagnostic.exterior_target, ExteriorTarget::Zone(zone) if zone == diagnostic.interior_zone_idx);
        let films = diagnostic.r_film_int_m2_k_w
            + if same_zone {
                0.0
            } else {
                diagnostic.r_film_ext_m2_k_w
            };
        let (layers, r_source) = resolved_layers(
            input,
            same_zone,
            &bd.boundary_type,
            bd.assembly_r_value_m2_k_w.is_some(),
        )?;
        // The effective resistance the network conducts through, films
        // included, is the diagnostic's total for every boundary: an
        // outside-facing boundary's full layer series plus both films, a
        // same-zone fin's kept-layer series from the zero-flux plane to the
        // inside face plus the one interior film. The read-back's layers are
        // the same kept layers, so `sum(layers) + films` equals it exactly.
        let r_effective_m2k_w = diagnostic.r_total_m2_k_w;
        boundaries.push(ResolvedBoundary {
            id: bd.id.clone(),
            kind: bd.boundary_type.clone(),
            area_m2: diagnostic.area_m2,
            r_effective_m2k_w,
            films_m2k_w: films,
            c_j_k: diagnostic.capacitance_j_k,
            same_zone,
            r_source,
            layers,
        });
    }
    // The resolved windows, in the thermal config's sorted surface-id
    // order: surface id is the boundary index (the wiring's rule), so the
    // id and area come from the boundary the surface id names.
    let mut resolved_windows = Vec::new();
    for surface_id in window_ids_sorted {
        let Some(properties) = window_properties.get(surface_id) else {
            continue;
        };
        let Some(bd) = building.boundaries.get(*surface_id as usize) else {
            continue;
        };
        resolved_windows.push(ResolvedWindow {
            id: bd.id.clone(),
            area_m2: properties.area_m2,
            u_w_m2k: properties.u_factor_w_m2_k,
            shgc: properties.shgc,
        });
    }
    Ok(ResolvedEnvelope {
        boundaries,
        windows: resolved_windows,
    })
}

/// The layers the network builds for one boundary, outside to inside, and
/// the winning source of the boundary's resistance: the precomputed LUT
/// layers when the boundary took that path (the declared assembly R's when
/// one is declared, else the row's own), the material layers' effective
/// resistances (the framing correction the parallel-path method applies)
/// when it took the material path, and a single layer carrying the
/// fallback assembly R when no layer stack exists. Slabs report none and
/// the F-factor method as their source: the F-factor perimeter conductance
/// is not a layer stack.
fn resolved_layers(
    input: &BoundaryInput,
    same_zone: bool,
    kind: &BoundaryType,
    has_declared_r: bool,
) -> Result<(Vec<ResolvedLayer>, RValueSource), HaresError> {
    if *kind == BoundaryType::Slab {
        return Ok((Vec::new(), RValueSource::SlabFfactor));
    }
    if !input.precomputed_rc.is_empty() {
        let layers = input
            .precomputed_rc
            .iter()
            .map(|l| ResolvedLayer {
                r_m2k_w: l.resistance_m2_k_w,
                c_j_m2k: l.capacitance_kj_m2_k * 1000.0,
            })
            .collect::<Vec<_>>();
        let kept = same_zone_kept_layers(layers, same_zone)?;
        let source = if has_declared_r {
            RValueSource::DeclaredAssemblyR
        } else {
            RValueSource::LutRowR
        };
        return Ok((kept, source));
    }
    let valid: Vec<_> = input
        .material_layers
        .iter()
        .filter(|l| l.conductivity_w_m_k > 0.0 && l.thickness_m > 0.0)
        .collect();
    if valid.is_empty() {
        // The fallback-R path: the one lumped resistance the network
        // builds, reported as the single layer it is. The declared
        // assembly R is the lump's source when one is declared.
        let source = if has_declared_r {
            RValueSource::DeclaredAssemblyR
        } else {
            RValueSource::FallbackR
        };
        return Ok((
            vec![ResolvedLayer {
                r_m2k_w: input.fallback_r_m2_k_w,
                c_j_m2k: 0.0,
            }],
            source,
        ));
    }
    let layers = valid
        .iter()
        .map(|l| {
            let k = hares_envelope::boundary_rc::parallel_path_conductivity(
                l.conductivity_w_m_k,
                input.framing_factor,
            );
            ResolvedLayer {
                r_m2k_w: l.thickness_m / k,
                c_j_m2k: l.density_kg_m3 * l.specific_heat_j_kg_k * l.thickness_m,
            }
        })
        .collect::<Vec<_>>();
    let kept = if same_zone {
        // Match the material builder's cut inputs exactly: areal pairs for
        // the uniform-area fast path, absolute pairs when layer areas differ.
        let uniform_area = valid.iter().all(|layer| {
            let area = if layer.area_m2 > 0.0 {
                layer.area_m2
            } else {
                input.area_m2
            };
            area == input.area_m2
        });
        let cut_layers = valid
            .iter()
            .zip(&layers)
            .map(|(raw, layer)| {
                if uniform_area {
                    (layer.r_m2k_w, layer.c_j_m2k)
                } else {
                    let area = if raw.area_m2 > 0.0 {
                        raw.area_m2
                    } else {
                        input.area_m2
                    };
                    (layer.r_m2k_w / area, layer.c_j_m2k * area)
                }
            })
            .collect::<Vec<_>>();
        apply_same_zone_cut(layers, &cut_layers)?
    } else {
        layers
    };
    Ok((kept, RValueSource::MaterialLayers))
}

/// The layers a same-zone boundary's network keeps: the EnergyPlus
/// adiabatic zero-flux cut ([`cut_same_zone_fin`]) applied to the stack,
/// each kept layer's resistance and capacitance scaled by its kept
/// fraction. A two-faced boundary keeps every layer. This is the same cut
/// the RC assembly builds from, so the read-back's layer series plus films
/// equals the diagnostic's effective resistance.
fn same_zone_kept_layers(
    layers: Vec<ResolvedLayer>,
    same_zone: bool,
) -> Result<Vec<ResolvedLayer>, HaresError> {
    if !same_zone {
        return Ok(layers);
    }
    let areal: Vec<(f64, f64)> = layers.iter().map(|l| (l.r_m2k_w, l.c_j_m2k)).collect();
    apply_same_zone_cut(layers, &areal)
}

/// Apply a cut planned from either areal or absolute pairs to the same
/// read-back layers, scaling each retained areal layer by its fraction.
fn apply_same_zone_cut(
    layers: Vec<ResolvedLayer>,
    cut_layers: &[(f64, f64)],
) -> Result<Vec<ResolvedLayer>, HaresError> {
    Ok(cut_same_zone_fin(cut_layers)?
        .into_iter()
        .map(|(idx, fraction)| ResolvedLayer {
            r_m2k_w: layers[idx].r_m2k_w * fraction,
            c_j_m2k: layers[idx].c_j_m2k * fraction,
        })
        .collect())
}

/// The infiltration inputs as the assembly resolved them, from the parsed
/// building's values (the ACH50 the leakage conversion produced, the ELA
/// converted from cm², the constant rate the synthetic inputs fix).
pub(crate) fn resolved_infiltration(
    building: &hares_input::hpxml::Building,
    aim2: Option<&Aim2Defaults>,
    shielding: Option<hares_physics::infiltration::ShieldingClass>,
) -> ResolvedInfiltration {
    ResolvedInfiltration {
        ach50: building.infiltration_ach50,
        ela_m2: building.infiltration_ela_cm2.map(|cm2| cm2 / 10_000.0),
        constant_ach: building.infiltration_constant_ach,
        height_m: aim2.map(|defaults| defaults.height_m),
        has_flue: aim2.map(|defaults| defaults.has_flue),
        shielding,
    }
}

#[cfg(test)]
mod tests {
    use super::{ResolvedLayer, resolved_layers, same_zone_kept_layers};
    use hares_envelope::{BoundaryInput, ExteriorTarget, LayerInput};

    fn layer(r_m2k_w: f64, c_j_m2k: f64) -> ResolvedLayer {
        ResolvedLayer { r_m2k_w, c_j_m2k }
    }

    /// A two-faced boundary keeps every layer untouched.
    #[test]
    fn two_faced_boundary_keeps_every_layer() {
        let layers = vec![layer(0.5, 10.0), layer(0.25, 20.0)];
        let kept = same_zone_kept_layers(layers.clone(), false).expect("the cut succeeds");
        assert_eq!(kept, layers);
    }

    /// A symmetric same-zone stack takes the exact half cut: the middle
    /// layer keeps its interior half, the interior layer whole.
    #[test]
    fn symmetric_same_zone_stack_keeps_the_interior_half() {
        let layers = vec![layer(0.1, 8.0), layer(0.2, 12.0), layer(0.1, 8.0)];
        let kept = same_zone_kept_layers(layers, true).expect("the cut succeeds");
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].r_m2k_w.to_bits(), (0.2_f64 * 0.5).to_bits());
        assert_eq!(kept[0].c_j_m2k.to_bits(), (12.0_f64 * 0.5).to_bits());
        assert_eq!(kept[1].r_m2k_w.to_bits(), 0.1_f64.to_bits());
        assert_eq!(kept[1].c_j_m2k.to_bits(), 8.0_f64.to_bits());
    }

    /// An asymmetric same-zone stack cuts where the interior capacitance
    /// equals the surface's exact inside-face effective capacitance, and
    /// the kept series plus films is the diagnostic's effective resistance.
    #[test]
    fn asymmetric_same_zone_stack_cuts_at_the_zero_flux_plane() {
        let layers = vec![layer(0.5, 15.0), layer(1.5, 8.0)];
        let kept = same_zone_kept_layers(layers, true).expect("the cut succeeds");
        // C_eff = (15 * 0.25 + 8 * (0.5 + 0.75)) / 2 = (3.75 + 10) / 2 = 6.875,
        // so the cut plane sits 6.875 J/(m2*K) inside from the interior
        // face, within the interior layer (8): the cut layer is the
        // interior layer with fraction 6.875 / 8.
        assert_eq!(kept.len(), 1);
        let fraction = 6.875_f64 / 8.0;
        assert_eq!(kept[0].r_m2k_w.to_bits(), (1.5 * fraction).to_bits());
        assert_eq!(kept[0].c_j_m2k.to_bits(), (8.0 * fraction).to_bits());
    }

    #[test]
    fn material_read_back_uses_the_area_weighted_cut() {
        let material = |thickness_m, density, specific_heat, area_m2| LayerInput {
            thickness_m,
            conductivity_w_m_k: 1.0,
            density_kg_m3: density,
            specific_heat_j_kg_k: specific_heat,
            area_m2,
        };
        let input = BoundaryInput {
            area_m2: 20.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Zone(0),
            material_layers: vec![
                material(0.4, 100.0, 250.0, 10.0),
                material(1.0, 100.0, 50.0, 20.0),
            ],
            precomputed_rc: Vec::new(),
            fallback_r_m2_k_w: 2.5,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: 0.03,
            framing_factor: None,
            interior_emissivity: 0.9,
            foundation_depth_m: 0.0,
            #[cfg(feature = "observe")]
            used_default_r: false,
        };

        let (kept, _) =
            resolved_layers(&input, true, &hares_input::hpxml::BoundaryType::Wall, false)
                .expect("the area-weighted cut succeeds");

        assert_eq!(kept.len(), 1);
        assert!((kept[0].r_m2k_w - 17.0 / 18.0).abs() < 1e-12);
        assert!((kept[0].c_j_m2k - 5_000.0 * 17.0 / 18.0).abs() < 1e-9);
    }
}
