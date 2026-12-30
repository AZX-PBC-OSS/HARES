//! Intermediate solver-boundary wiring vocabulary shared by the assembly and
//! profile-wiring modules.

use hares_envelope::BoundaryCategory;
use hares_physics::solar::OverhangGeometry;
use hares_types::ZoneId;

pub(super) struct NodeWiring {
    pub(super) state_row: usize,
    pub(super) b_col: usize,
}

pub(super) struct WindowSolarData {
    pub(super) base_shgc: f64,
    pub(super) shgc_summer: f64,
    pub(super) shgc_winter: f64,
    pub(super) u_factor_w_m2_k: f64,
    pub(super) window_area_m2: f64,
    pub(super) transmittance_summer: f64,
    pub(super) transmittance_winter: f64,
    pub(super) radiation_frac: f64,
    /// The effective geometric overhang shading this window, already gated to
    /// vertical windows. Carried into [`hares_envelope::WindowSolarProperties`] for the
    /// autosizing loops and the resolved read-back, and its sky-dome factor
    /// into [`hares_envelope::ExteriorSurfaceInfo`] for the window exterior LWR correction.
    pub(super) overhang: Option<OverhangGeometry>,
}

pub(super) struct SolverBoundary {
    pub(super) surface_idx: usize,
    pub(super) surface_id: u32,
    pub(super) area_m2: f64,
    pub(super) boundary_category: Option<BoundaryCategory>,
    /// Tilt [°] of the face this boundary presents to its interior zone; it
    /// differs from the boundary's outward convention when the interior
    /// zone lies BELOW the boundary: an attic floor presents a ceiling
    /// (tilt 0) to the conditioned zone beneath it. Drives the cosine
    /// beam-solar distribution and interior TARP convection.
    pub(super) tilt_deg: f64,
    pub(super) azimuth_deg: f64,
    pub(super) zone_id: ZoneId,
    pub(super) zone_idx: usize,
    pub(super) is_exterior: bool,
    /// The interior endpoint is a `SpaceKind::Indoor` zone, conditioned or
    /// floating unconditioned. Interior-face convection, LWR, solar
    /// distribution, TARP metadata, and diagnostics all key on this rather
    /// than on the legacy zone type, so a floating indoor room participates
    /// exactly like a conditioned one.
    pub(super) is_indoor_interior: bool,
    /// The exterior endpoint is a distinct `SpaceKind::Indoor` zone. Such a
    /// boundary is a two-sided inter-zone partition whose adjacent face also
    /// needs interior-face wiring in the adjacent zone.
    pub(super) exterior_is_indoor_zone: bool,
    /// The adjacent zone this boundary faces on its exterior side, when
    /// that side is a non-same-zone interior zone (`ExteriorTarget::Zone`).
    /// `None` for outdoor- and ground-facing boundaries and for same-zone
    /// internal mass. Drives the exterior-face registration.
    pub(super) inter_zone_idx: Option<usize>,
    pub(super) exterior_emissivity: f64,
    pub(super) exterior_solar_absorptance: f64,
    pub(super) attic_emissivity: f64,
    /// Interior solar absorptance for this surface.
    ///
    /// For attic surfaces with radiant barrier: 0.05.
    /// Otherwise: per-surface value from HPXML `SolarAbsorptance`, or
    /// `INTERIOR_SOLAR_ABSORPTANCE_DEFAULT` (0.70, EnergyPlus Material IDD default).
    pub(super) interior_solar_absorptance: f64,
    pub(super) outer_wiring: Option<NodeWiring>,
    pub(super) inner_wiring: Option<NodeWiring>,
    /// Whether the interior face has a floating StarMesh surface node (the
    /// node an exact Schur map requires). A same-zone precomputed fin folds
    /// its interior film without one and is not an exact-metadata face.
    pub(super) has_surface_node: bool,
    /// Whether a non-same-zone interior face has its floating exterior
    /// surface node.
    pub(super) has_outer_surface_node: bool,
    pub(super) exterior_rad_frac: f64,
    pub(super) exterior_rad_res_k_w: f64,
    pub(super) interior_rad_frac: f64,
    pub(super) r_film_int_m2_k_w: f64,
    pub(super) window_solar: Option<WindowSolarData>,
    pub(super) diagnostic_r_zone_to_inner: Option<f64>,
    pub(super) r_film_exterior_m2_k_w: f64,
    pub(super) exterior_local_wind_factor: f64,
    pub(super) exterior_roughness_factor: f64,
}
