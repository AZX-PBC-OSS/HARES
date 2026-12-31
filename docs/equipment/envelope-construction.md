# Building Envelope Construction Pipeline

[Back to Architecture](../architecture.md)

This document traces the complete path from HPXML input to a discretized state-space thermal model, covering material/R-value identification, RC network node construction, matrix assembly, and steady-state initialization. It also compares the approach to OCHRE's reference implementation.

## End-to-End Pipeline

```mermaid
graph TD
    HPXML["HPXML File"] --> PARSE["hpxml::parse()<br/>(hares-input)"]
    PARSE --> BLDG["Building"]
    BLDG --> BOUND["Vec&lt;Boundary&gt;<br/>(material layers, R-values,<br/>construction type)"]
    BLDG --> WIN["Vec&lt;Window&gt;<br/>(U-factor, SHGC, shading)"]
    BLDG --> ZONES["Vec&lt;Zone&gt;<br/>(volume, floor area, infiltration)"]

    subgraph "Conversion (hares-core)"
        BOUND --> CONV["building_to_boundary_inputs()"]
        LUT["Envelope LUT<br/>(OCHRE material DB)"] --> CONV
        CONV --> BI["Vec&lt;BoundaryInput&gt;<br/>(precomputed_rc OR material_layers)"]
    end

    subgraph "RC Assembly (hares-envelope)"
        BI --> RCBUILD["assemble_building_rc()"]
        ZONES --> ZCAP["derive_zone_capacitances()"]
        ZCAP --> RCBUILD
        RCBUILD --> RCNET["RCNetwork<br/>(nodes, resistances, capacitances)"]
        RCNET --> MATRICES["build_matrices()<br/>→ (A_c, B_c)"]
    end

    subgraph "State-Space (hares-envelope)"
        MATRICES --> DISC["discretize_auto()<br/>→ (A_d, B_d)"]
        DISC --> AUGMENT["B_c augmentation<br/>(solar, zone sensible inputs)"]
        AUGMENT --> SSM["StateSpaceModel<br/>(A_d, B_d, C, D)"]
        SSM --> INIT["initialize_steady_state()<br/>→ x(0)"]
    end

    subgraph "Window Path (separate)"
        WIN --> WCONV["Window → WindowSolarProperties<br/>(transmittance, radiation_frac)"]
        WCONV --> TCFG["ThermalSolverConfig<br/>(window_properties map)"]
    end

    INIT --> TS["ThermalSolver<br/>(ready for simulation)"]
    TCFG --> TS
```

---

## 1. HPXML Parsing: Boundary & Material Identification

**Source**: `crates/hares-input/src/hpxml/building.rs`

### Boundary Struct

Each HPXML boundary element is parsed into:

```rust
pub struct Boundary {
    pub id: String,
    pub boundary_type: BoundaryType,           // Wall, Roof, Floor, Door, FoundationWall, RimJoist, Slab, Window
    pub area_m2: f64,
    pub azimuth_deg: Option<f64>,
    pub assembly_r_value_m2_k_w: Option<f64>,  // Total assembly R-value (m2*K/W)
    pub r_value_layers_m2_k_w: Vec<f64>,       // Per-layer nominal R-values
    pub interior: ZoneRef,
    pub exterior: ZoneRef,
    pub material_layers: Vec<MaterialLayer>,
    pub construction_type: Option<String>,      // "WoodStud", "ConcreteMasonryUnit", etc.
    pub finish_type: Option<String>,            // "vinyl siding", "asphalt shingles", etc.
    pub insulation_details: Option<String>,     // "R-13", "Uninsulated" (for LUT matching)
    pub has_radiant_barrier: bool,
    pub solar_absorptance: Option<f64>,
    pub emittance: Option<f64>,
    pub tilt_deg: Option<f64>,
    pub exterior_override: Option<BoundaryExteriorOverride>,
}
```

`BoundaryExteriorOverride` carries optional exterior-face overrides for solar
absorptance, emittance, `Outdoor` convective roughness (`VeryRough`, `Rough`,
`MediumRough`, `MediumSmooth`, `Smooth`, or `VerySmooth`), and local wind
factor; absent fields keep the shared boundary optics, the material-derived
roughness, and the terrain/height-corrected wind factor. The convective
roughness and local wind factor apply only to `Outdoor` exterior films.
Emittance applies to `Outdoor` and inter-zone faces. Solar absorptance applies
to `Outdoor` faces; an inter-zone solar override is rejected at assembly under
the default StarMesh interior-longwave method because its exterior face has
no StarMesh solar enclosure, and is supported only by the experimental
ScriptF path. Synthetic boundary TOML tables expose the same four fields as
`exterior_solar_absorptance`, `exterior_emittance`, `exterior_roughness`, and
`exterior_wind_factor`.

### Material Layer Struct

Individual material layers carry full thermophysical properties:

```rust
pub struct MaterialLayer {
    pub thickness_m: f64,
    pub conductivity_w_m_k: f64,
    pub density_kg_m3: f64,
    pub specific_heat_j_kg_k: f64,
}
```

### R-Value Resolution (Three Sources)

R-values are resolved in priority order during parsing:

| Priority | Source | HPXML Element | Notes |
|----------|--------|---------------|-------|
| 1 | Assembly R-value | `<AssemblyEffectiveRValue>` | Total including framing, insulation, air films |
| 2 | Per-layer nominal R | `<Layer><NominalRValue>` | Summed for total; individual values retained |
| 3 | Derived from conductivity | `thickness / conductivity` | When conductivity is available but R-value is not |

### Material Layer Conductivity Derivation

```rust
let conductivity = match (conductivity_w_m_k, thickness_m, nominal_r) {
    (Some(k), _, _) => Some(k),                          // Direct conductivity preferred
    (None, Some(t), Some(r)) if r > 0.0 => Some(t / r),  // Derive from nominal R
    _ => None,                                             // Skip layer
};
```

Only layers with valid thickness AND conductivity are retained.

### Construction Metadata for LUT Matching

The parser extracts metadata used to match boundaries against the OCHRE material database:
- **Walls**: `WallType` child tag name -> `construction_type` (e.g., "WoodStud")
- **Roofs**: pitch -> "Pitched" vs "Flat"; `RoofType` -> `finish_type`
- **Floors**: `FloorType` child tag name
- **Tilt angle**: computed from roof pitch: `tilt = atan(pitch/12).to_degrees()`

---

## 2. Envelope LUT: OCHRE Material Database Lookup

**Source**: `crates/hares-input/src/envelope_lut.rs`

The envelope LUT maps HPXML boundary descriptions to pre-computed RC parameters from OCHRE's material database, loaded from CSV files in the `defaults/envelope/` directory.

### LUT Data Structure

```rust
pub struct PrecomputedRCLayer {
    pub resistance_m2_k_w: f64,      // Specific resistance [m2*K/W]
    pub capacitance_kj_m2_k: f64,    // Specific capacitance [kJ/(m2*K)]
}
```

### Boundary Name Resolution

HPXML zone-pair adjacency maps to OCHRE boundary names:

| Interior Zone | Exterior Zone | Boundary Type | OCHRE Name |
|---------------|---------------|---------------|------------|
| Conditioned | Outdoor | Wall | "Exterior Wall" |
| Conditioned | Attic | Floor | "Attic Floor" |
| Conditioned | Foundation | Floor | "Foundation Ceiling" |
| Garage | Conditioned | Wall | "Garage Attached Wall" |
| Attic | Outdoor | Roof | "Attic Roof" |
| Foundation | Ground | Wall | "Foundation Wall" |

### Lookup Algorithm

1. **Progressive filtering** by construction_type, finish_type, insulation_details
2. **R-value matching** when multiple candidates remain:
   - For a declared assembly R-value, adjusts each row's material R by adding
     the boundary's single-source OpenStudio-HPXML v1.9 combined standard
     `AirFilm` sum, keyed by boundary type, tilt, `FloorOrCeiling`, and
     exterior adjacency (see `docs/PHYSICS_DECISIONS.md`, "The standard
     AirFilm table is the single source for declared assembly R stripping").
     A `NominalRValue` layer sum is already material-only and selects against
     the row's material R with no film adjustment.
   - Selects closest R-value match (clamped to ~88 m2*K/W for "Minimal" boundaries)
   - For a declared assembly R, production assembly passes the same standard
     film sum into `EnvelopeLookup::lookup_with_standard_films`; the legacy
     `lookup`, `lookup_with_policy`, and `convention_films` wrappers retain OCHRE's
     two-constant films (`0.2642` floor/ceiling, `0.1585` wall/roof) for
     existing callers only
3. **Returns** ordered list of `PrecomputedRCLayer` for the matched assembly

### Fallback Behavior

If LUT loading fails because a CSV is missing or malformed, loading the
defaults tree fails with an error naming the CSV. It does not silently fall
back to raw material-layer computation.

The lookup itself is typed and policy-driven in `hares-input`:
`EnvelopeLookup::lookup` returns
`Result<EnvelopeLookupResult, EnvelopeLookupError>` and carries the selected
row's `EnvelopeLutProvenance` (row identity, selection rule, and each supplied
filter's outcome). `SimulationConfig::strict_envelope_lut` (default `false`)
selects the policy: off, a lookup degradation relaxes to the legacy row
selection or boundary fallback and records a structured `envelope` warning
naming the HPXML boundary, the construction, the filter context and any
selected CSV row; on, an unmatched filter, ambiguity, an unknown or unresolved
name, or a minimal-R clamp that would discard matched filters fails the build
naming the boundary. A missing material stack fails closed in both modes, and on
standard-film-owned LUT and `FallbackR` boundaries (excluding usable explicit
material layers, fenestration, slab boundaries, and typed or ground-coupled
foundation walls) a non-finite declared R-value or a declared assembly R at or
below its standard film sum also fails closed in both modes. On those LUT and
`FallbackR` paths a declared assembly R is material-only after subtracting the
standard film sum; runtime convection-only films are added once by the RC
assembly, so `fallback_r_m2_k_w` never includes a film.
Fenestration (`Window`/`Skylight`) bypasses the table above name resolution,
and the selected provenance reaches `ResolvedBoundary.lut`.

---

## 3. Boundary-to-BoundaryInput Conversion

**Source**: `crates/hares-core/src/dwelling/envelope_lut.rs` and `crates/hares-envelope/src/boundary_rc.rs`

```rust
pub struct BoundaryInput {
    pub area_m2: f64,
    pub interior_zone_idx: usize,
    pub exterior: ExteriorTarget,              // Outdoor, Ground, or Zone(idx)
    pub material_layers: Vec<LayerInput>,       // Raw material properties
    pub precomputed_rc: Vec<PrecomputedRCLayer>, // OCHRE LUT results (takes priority)
    pub fallback_r_m2_k_w: f64,                // Material-only resistance fallback (no films)
    pub r_film_interior_m2_k_w: f64,
    pub r_film_exterior_m2_k_w: f64,
}
```

**Priority logic**:
1. Slabs, fenestration, and boundaries with explicit `material_layers` bypass
   the LUT; explicit layers populate `material_layers` directly. HPXML slabs
   and below-grade foundation walls keep their real layers and couple their
   exterior face to a compact 2D Kiva `GroundDomain2D` through
   `GroundDriver::KivaInterface`; programmatic `BoundaryType::Slab`
   boundaries also route to Kiva, while programmatic `Floor` boundaries stay
   on the legacy Kusuda driver. One `GroundDomain2D` owns a single burial
   depth. Connected walls must agree on one burial depth and connected slabs
   without walls must agree on one burial depth, both within a machine
   round-off envelope; wall-wall and slab-slab conflicts fail closed at
   assembly. A connected slab whose resolved burial depth matches the uniform
   wall depth times `min(1, wall length / exposed perimeter)` is accepted as
   the parser's walkout dilution; any other wall-slab depth mismatch fails
   closed naming the wall, slab, both depths, and the expected depth. When
   walls are present the single domain uses the maximum of the uniform wall
   depth and all slab depths (explicit per-member-depth Kiva domains are
   deferred).
2. Other opaque boundaries attempt a LUT lookup using boundary name +
   construction metadata + assembly R-value
3. If the LUT returns a row: populate `precomputed_rc`
4. Under the relaxed policy, a lookup miss uses `fallback_r_m2_k_w` (the
   declared assembly R minus the standard film sum, nominal-layer R, or
   default 2.5 m2*K/W); under the strict policy, it fails assembly

---

## 4. RC Network Node Identification

**Source**: `crates/hares-envelope/src/boundary_rc.rs`

### NodeId Scheme

```
NodeId(1) .. NodeId(n_zones)     → Zone air nodes (conditioned, attic, garage, etc.)
NodeId(1000) .. NodeId(1000+N)   → Material layer capacitance nodes (allocated sequentially)
NodeId(u32::MAX - 100) ..= NodeId(u32::MAX - 2)
                                  -> Ground driving nodes, one per ordered ground driver (99 maximum)
NodeId(u32::MAX - 1)             → OUTDOOR_NODE (external driving input)
NodeId(u32::MAX)                 -> Legacy single-ground reference ID, outside the per-driver table
```

### Zone Air Node Capacitance

```
C_zone = rho_air * Cp_air * Volume * temperature_capacitance_multiplier
       = 1.2 * 1006 * V * 7.0  [J/K]
```

| Constant | Value | Purpose |
|----------|-------|---------|
| `AIR_DENSITY_KG_M3` | 1.2 | Standard air density |
| `AIR_CP_J_KG_K` | 1006 | Air specific heat |
| `TEMPERATURE_CAPACITANCE_MULTIPLIER_DEFAULT` | 7.0 | OS-HPXML's default zone air temperature capacitance multiplier (`defaults.rb:219-221`), applied to every zone's air node as EnergyPlus's `ZoneCapacitanceMultiplier:ResearchSpecial`; furniture and partition mass are separate nodes |
| `MIN_CAPACITANCE_J_K` | 1000 | Floor to prevent near-singularity |
| `DEFAULT_VOLUME_M3` | 200 | Fallback if zone volume unavailable |
| `DEFAULT_HEIGHT_M` | 2.5 | Derives volume from floor area |

Volume resolution: direct `volume_m3` > `floor_area_m2 * DEFAULT_HEIGHT_M` > `DEFAULT_VOLUME_M3`

### Film Resistances

`BoundaryInput` carries area-specific interior and exterior film resistances
[m2*K/W], computed by `hares_physics::film_coefficients::film_resistances`.
The interior film is convection-only, using the ASHRAE Simple/TARP orientation
and zone-temperature rules. An outdoor exterior face adds DOE-2 forced
convection; an adjacent-zone face uses its interior film, and a ground face has
no air film. Outdoor fenestration combines that site convective film with
linearised radiation at the site mean ambient for the programmatically
supplied Boundary emittance (defaulting to the 0.84 NFRC glass value; HPXML
and synthetic windows currently always use it) as its RC baseline, while
inter-zone fenestration keeps the EnergyPlus Simple Window Model Step 1
exterior film described below; the runtime solver updates outdoor fenestration
to the live film. Each film resistance is divided by boundary area when it is
added to the first (interior) or last (exterior) resistor of the RC chain.
Material layers carry no area of their own: the conversion derives every
`LayerInput.area_m2` from the parent `Boundary.area_m2`, so subsurface
deductions and foundation-wall splits cannot leave a stale layer area.

These runtime convection-only films are distinct from the combined standard
`AirFilm` sum stripped from a declared assembly R-value; they are not fixed
0.12 / 0.03 m2*K/W constants.

---

## 5. RC Network Construction: Two Paths

### Path A: Precomputed RC Layers (OCHRE LUT)

**Function**: `build_precomputed_boundary()`

```mermaid
graph LR
    subgraph "LUT RC Layers"
        L0["Layer 0<br/>R₀, C₀"]
        L1["Layer 1<br/>R₁, C₁"]
        L2["Layer 2<br/>R₂, C₂"]
    end

    subgraph "Processing"
        PAD["Pad R: [0, R₀, R₁, R₂, 0]<br/>Average adjacent pairs"]
        ZERO["Remove zero-C nodes<br/>(merge R forward)"]
        SCALE["Scale to absolute:<br/>C_abs = C_kJ/m2 × 1000 × area<br/>R_abs = R_m2K/W / area"]
        FILM["Add film R to first/last"]
    end

    L0 --> PAD --> ZERO --> SCALE --> FILM

    subgraph "Result"
        IZ["Interior Zone"] --- R0["R_film_int + R[0]"] --- N0["Node 0<br/>(C₀)"] --- R1["R[1]"] --- N1["Node 1<br/>(C₁)"] --- R2["R[2] + R_film_ext"] --- EZ["Exterior"]
    end
```

Algorithm steps:
1. **Same-zone handling**: cut the stack at the EnergyPlus adiabatic zero-flux plane (keep the interior layers from the plane where the interior capacitance equals the surface's exact inside-face effective capacitance), then resolve each kept layer by the ISO 13786 diurnal rule
2. **Resistance splitting**: pad R list with zeros, average adjacent pairs -> N+1 resistors
3. **Zero-capacitance removal**: nodes with C=0 have their resistance merged into the next node
4. **Remove the cut-surface stub for same-zone**: for a same-zone boundary, drop the leading resistor (the adiabatic cut plane's half; no exterior connection)
5. **Scale to absolute**: `C_abs = C_specific * 1000 * area` (kJ->J), `R_abs = R_specific / area`
6. **Add film resistances** to first and last resistors
7. **Wire as series chain**: interior -> R[0] -> C[0] -> R[1] -> ... -> R[n] -> exterior

### Path B: Raw Material Layers

**Function**: `build_layered_boundary()`

For each material layer:
- **Capacitance**: `C = density * Cp * thickness * area` [J/K], clamped to MIN_CAPACITANCE_J_K
- **Inter-layer resistance**: `R = thickness_i/(2*k_i*area) + thickness_j/(2*k_j*area)` (half-thickness from each side)
- **Interior film**: `R = R_film_interior/area + thickness_0/(2*k_0*area)`
- **Exterior film**: `R = thickness_n/(2*k_n*area) + R_film_exterior/area`

### Same-Zone (Interior Wall) Handling

Interior walls (same zone on both sides) represent internal thermal mass:
- Cut the stack at the EnergyPlus `Adiabatic` zero-flux plane, keeping the interior layers from the plane where the interior capacitance equals the surface's exact inside-face effective capacitance
- Resolve each kept layer into the ISO 13786 diurnal sub-layer count (the shared subdivision rule the material path uses)
- No exterior resistance connection (creates a dead-end thermal mass "fin")
- Heat conducts in from the zone, stores in mass, conducts back out

---

## 6. Windows: Separate Path

**Source**: `crates/hares-core/src/dwelling/conversions.rs`,
`crates/hares-core/src/dwelling/solver_builder.rs`, and
`crates/hares-physics/src/solar.rs`

Windows do NOT enter the RC network. They are handled as pure resistive links
with specialized solar properties. The glass resistance is decomposed with the
EnergyPlus Simple Window Model Step 1 correlation, whose interior film has a
single source of truth in `hares_physics::solar::window_interior_film_r`:

```
Ri,w = 1/(0.359073·ln(U) + 6.949915)   for U < 5.85 W/(m²·K)
Ri,w = 1/(1.788041·U - 2.886625)       for U >= 5.85 W/(m²·K)
Ro,w = 1/(0.025342·U + 29.163853)      (standard winter exterior film)
Rl,w = 1/U - Ri,w - Ro,w               (glass-only resistance)
```

`window_u_factor_decomposition` returns `(r_glass, r_film_interior,
r_film_exterior)` from the shared `window_exterior_film_r_nfrc` exterior-film
correlation. `building_to_boundary_inputs` stores `r_glass` and the Step-1
interior film on the fenestration `BoundaryInput`; for an outdoor boundary its
`r_film_exterior_m2_k_w` is the site-average combined film
`1 / (1 / r_film_ext_site_conv + h_rad_site)` where the convective part is
the DOE-2 film at the terrain- and height-corrected annual local wind and
`h_rad_site` is the linearised radiation at the site mean ambient for the
programmatically supplied Boundary emittance (defaulting to the 0.84 NFRC
glass value; HPXML and synthetic windows currently always use that default),
and for an inter-zone boundary it keeps Step-1 `r_film_exterior`. A
missing or non-positive U-factor is a hard `HaresError::Dwelling`; a value above
`MAX_WINDOW_U_W_M2_K` (`9.6616 W/(m²·K)`, the first binary64 value where the
Step 1 residual `1/U - Ri - Ro` is not strictly positive) is rejected as
`HaresError::Physics` because the correlation has no representable glass
resistance there. Domain validation
(`crates/hares-input/src/hpxml/validation.rs`) rejects the same inputs before
the solver is built and warns for U-factors above
`ENERGYPLUS_SIMPLE_WINDOW_MAX_U_W_M2_K` (`7.0 W/(m²·K)`, the EnergyPlus
flat-glazing guideline).

The conversion and solver paths reuse the stored `r_glass` rather than
recomputing it from film resistances. The interior longwave split divides the
Step-1 interior film `res_int` into the assembled boundary series
(`BoundaryDiagnostic::r_total_m2_k_w`, which for a window is glass plus
interior film plus the in-place exterior film) through the shared
`hares_envelope::skin_rad_coupling` helper:

```rust
let res_int = sb.r_film_int_m2_k_w;
let r_total = diag.r_total_m2_k_w;
let coupling = skin_rad_coupling(
    res_int,
    (r_total - res_int).max(0.0),
    sb.area_m2.max(1e-9),
);
let rad_frac = coupling.map_or(1.0, |c| c.rad_frac);
let rad_res = coupling.map_or(res_int / sb.area_m2.max(1e-9), |c| c.rad_res_k_w);
```

At runtime an outdoor window solves its exterior glass skin each step against
the zone-side resistance (interior film plus glass) and the live combined
exterior film (DOE-2 convection at the live wind plus exact linearised
longwave at the programmatically supplied Boundary emittance, defaulting to
the 0.84 glass value; HPXML and synthetic windows currently always use the
default). The conductance residual `(U_live - U_base) * A` enters the
full-column Woodbury coupling on the window zone column against the
site-average baseline, the sky correction scales by `U_live / h_out_live`, and
window exterior conduction diagnostics carry the owning window's
`surface_id` and add only that surface's residual, without folding a sibling
window's residual into a partial diagnostic. The full `window_heat_gain_w`
also includes the dynamic ISO 15099 interior convection and exact-T^4
interior longwave corrections at the committed glass and zone temperatures.
An inter-zone window's steady-state
diagnostic instead uses the adjacent zone's solved air temperature, not
outdoor weather. Design-day sizing
uses the site-average baseline `u_base` because the sizing API takes no
design-day wind speed; DC-gain autosizing still skips windows. See
`docs/physics/exterior-surface-balance.md` and `DIVERGENCES.md` D-023/D-026.

Window solar properties stored in `ThermalSolverConfig::window_properties` (`WindowSolarProperties`, populated from `solver_builder::WindowSolarData`):
- `shgc` / `winter_shgc`: effective SHGC after interior and exterior shading (`base_shgc * interior_shading_fraction * exterior_shading_summer` and `base_shgc * winter_shading_fraction * exterior_shading_winter`)
- `transmittance` / `winter_transmittance`: fraction of solar transmitted through glazing (`calculate_window_parameters`)
- `radiation_frac`: the inward-flowing fraction `N_i` of the true glass absorptance. The incident inward absorbed fraction is `SHGC - transmittance = N_i * alpha_sol`, and the glass absorptance is `alpha_sol = (SHGC - transmittance) / radiation_frac`
- Solar gain routing uses EnergyPlus IAM (incident angle modifier) correction per glazing

---

## 7. RC Network -> State-Space Matrices

**Source**: `crates/hares-envelope/src/rc_network.rs`

### Matrix Assembly (Nodal Analysis)

For each internal node `i` with capacitance `C_i` and resistance `R_ij` to neighbor `j`:

```
If j is internal:  A_c[i,j] = +1/(R_ij * C_i)     (off-diagonal)
                    A_c[i,i] -= 1/(R_ij * C_i)      (diagonal: sum of all connections)

If j is external:  B_c[i,k] = +1/(R_ij * C_i)      (driving input column k)
```

Internal nodes are sorted by NodeId for deterministic matrix ordering.

### Floating Node Elimination

Nodes with zero capacitance (pure resistive junctions) are eliminated to reduce state dimension. Resistances between remaining neighbors are computed via conductance combination:

```
G_new(a,b) = G(a,floating) * G(b,floating) / sum(all G from floating)
```

### B_c Augmentation

The raw B_c from RC assembly is augmented with additional input columns for the thermal solver:

```
Column layout:
[0..n_ext)                            → External driving (outdoor temp, ground temp)
[n_ext..n_ext+n_ext_surface_inputs)   -> Outdoor and inter-zone outer-face injections (gain = 1/C_outer_node)
[n_ext+n_ext_surface_inputs..+n_int_surface_inputs) → Interior-face injections (gain = 1/C_inner_node)
[zone_input_offset..+n_zones)         → Zone sensible heat inputs (gain = 1/C_zone)
```

Note: `n_ext_surface_inputs` counts outdoor boundaries, every non-same-zone inter-zone boundary in ScriptF mode, and every indoor-to-indoor inter-zone partition in StarMesh mode with RC layer nodes. `n_int_surface_inputs` counts indoor-interior boundaries in StarMesh mode and every enclosed-zone interior boundary in ScriptF mode. Boundaries that fell through to the pure-resistor fallback (no material layers, no precomputed RC) do NOT get a dedicated injection column; their solar gains are routed through the zone sensible heat column instead.

### Output Mapping (C Matrix)

Zone temperatures extracted via identity mapping:

```
C[zone_idx, zone_state_row] = 1.0
D = 0  (no direct feed-through)
y = C * x  → zone temperatures
```

---

## 8. Discretization

**Source**: `crates/hares-envelope/src/state_space.rs`

### Primary: Zero-Order Hold (ZOH)

```
A_d = exp(A_c * dt)
B_d = A_c^(-1) * (A_d - I) * B_c
```

Matrix exponential via 13th-order Pade scaling-and-squaring. `A_c` inversion via LU factorization with reciprocal condition number check (threshold 1e-12).

### Fallback: Van Loan Method

For singular `A_c` (e.g., disconnected subnetworks):

```
Augmented = [A_c  B_c]  * dt
            [0    0  ]

exp(Augmented) → extract top-right block for B_d
```

Avoids explicit `A_c^(-1)`.

### Eigenvalue Stability

For networks with n <= 20 states:
- Continuous: all Re(lambda) < 0
- Discrete: all |lambda| < 1
- Near-unity detection: |lambda_d| > 0.99 triggers convergence warning

---

## 9. Steady-State Initialization

**Source**: `crates/hares-envelope/src/thermal_solver/mod.rs`

The initial state `x(0)` is computed so that all material nodes have physically realistic temperature gradients through walls at equilibrium:

### Algorithm

1. **Build initial input vector `u`**:
   - Outdoor temperature at `outdoor_temp_input_indices`
   - Indoor temperature at `indoor_temp_input_indices` (separate from zone sensible heat indices)
   - All other inputs (solar, zone sensible, HVAC) set to zero

2. **Identify zone states to fix as boundary conditions**:
   - Zone air temperatures forced to `indoor_temp_c`
   - These become constraints, not unknowns

3. **Accumulate coupling from fixed zones into RHS** (two-pass approach):
   ```
   b_rhs = B_d * u
   for each fixed zone j at temperature T_j:
       b_rhs += A_d[:, j] * T_j     // accumulate full column (including zone rows)
   ```

4. **Remove zone rows/columns**:
   ```
   A_d_reduced = A_d with zone rows and columns removed
   b_rhs_reduced = b_rhs with zone rows removed
   ```
   Note: coupling is accumulated before row removal, so zone-to-zone coupling terms are computed then discarded (mathematically equivalent to clean partitioning).

5. **Solve reduced steady-state**:
   ```
   (I - A_d_reduced) * x_reduced = b_rhs_reduced
   x_reduced = (I - A_d_reduced)^(-1) * b_rhs_reduced
   ```

6. **Restore full state vector**: re-insert zone temperatures at their constraint values

**Fallback**: if matrix inversion fails, all states set to `indoor_temp_c`.

**Physical meaning**: a wall between 20C indoor and -5C outdoor will have its layers initialized at intermediate temperatures (e.g., 18C, 12C, 5C, -1C from inside to outside), not all at 20C or all at -5C.

---

## 10. Comparison with OCHRE

### Pipeline Comparison

| Stage | OCHRE | HARES |
|-------|-------|-------|
| **HPXML parsing** | Python dict-based, fail-fast | Rust structured types, collected errors |
| **Material source** | Always pre-computed from CSV LUT | Pre-computed LUT (preferred) OR raw material layers (fallback) |
| **Boundary name resolution** | Zone-pair adjacency -> OCHRE name | Same mapping logic |
| **RC assembly** | `create_rc_data()`: pad, average, remove zero-C, scale | `build_precomputed_boundary()`: identical algorithm |
| **Floating node reduction** | Star-mesh transform in `RCModel.py` | Same in `rc_network.rs` |
| **Matrix assembly** | Conductance matrix from node graph | Same nodal analysis approach |
| **Discretization** | `scipy.signal.cont2discrete` (ZOH + Van Loan) | `discretize_auto()` (same two methods) |
| **Steady-state init** | `np.linalg.inv(A)` with zone constraints | `nalgebra` LU solve with zone constraints |

### Node Naming

| | OCHRE | HARES |
|-|-------|-------|
| Zone air | `Zone_LIV`, `Zone_ATT`, etc. | `NodeId(1)`, `NodeId(2)`, etc. |
| Material layers | `BW1_Layer0`, `BW1_Layer1` | `NodeId(1000)`, `NodeId(1001)`, etc. |
| External | `EXT`, `GND` | `NodeId(u32::MAX-1)`, `NodeId(u32::MAX)` |

### Key Architectural Differences

```mermaid
graph LR
    subgraph "OCHRE"
        O1["HPXML"] --> O2["Python dict"]
        O2 --> O3["CSV LUT<br/>(only source)"]
        O3 --> O4["RC layers"]
        O4 --> O5["RCModel"]
        O5 --> O6["scipy discretize"]
    end

    subgraph "HARES"
        H1["HPXML"] --> H2["Rust structs"]
        H2 --> H3{"LUT available?"}
        H3 -->|"yes"| H4["PrecomputedRCLayer"]
        H3 -->|"no"| H5["Raw MaterialLayer<br/>(computed R, C)"]
        H4 --> H6["RCNetwork"]
        H5 --> H6
        H6 --> H7["nalgebra discretize"]
    end
```

**HARES advantage**: dual-path (LUT + raw computation) means it can model novel assemblies not in the OCHRE database, while maintaining OCHRE parity for standard constructions.

**OCHRE advantage**: OCHRE's material database is comprehensive. HARES's raw computation path produces equivalent results for simple assemblies but may diverge for complex constructions with air gaps, framing factors, or non-uniform layers.

### Steady-State Initialization (Identical Approach)

Both systems:
1. Set zone air temperatures to initial setpoint
2. Remove zone states from the system (treat as boundary conditions)
3. Solve `(I - A_d) * x = B_d * u` for remaining material node temperatures
4. Re-insert zone temperatures into the full state vector

This ensures walls start with physically realistic temperature gradients rather than uniform indoor or outdoor temperature.
