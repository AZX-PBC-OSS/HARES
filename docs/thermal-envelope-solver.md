# Thermal Envelope Solver

Implementation details of the RC thermal network, state-space integration,
and per-timestep heat balance resolution in `hares-envelope`.

---

## Module Layout

```
hares-envelope/src/
├── thermal_solver/
│   ├── mod.rs           ThermalSolver struct, DomainSolver impl, resolve() dispatch,
│   │                    build_input_vector() (environment and port input passes)
|   +-- config.rs        Config types, DoorwayConfig, EnvelopeComponentGains, wiring indices
│   ├── initialization.rs Steady-state initialization from outdoor conditions
│   ├── stepping.rs      resolve_internal() ZOH step, full-column Woodbury coupling
|   +-- doorway.rs       Step-start doorway mixing operator and InterzoneExchange publication
|   +-- ideal_multi_zone.rs  Coupled K x K ideal-HVAC back-solve over the step operator
|   +-- interior_convection.rs Two-sided StarMesh interior TARP projection and precomputed R_port
│   ├── longwave.rs      Exterior iterative + interior linearized LWR application
│   ├── ports.rs         Thermal-port convective, radiant, and shortwave inputs
│   ├── solar.rs         Window SHGC + IAM, opaque solar injection
│   └── infiltration.rs  InfiltrationCoupling: conductance + forcing for per-step coupling
+-- interzone_mixing.rs  Brown-Solvason doorway flow, flat SPD/LU solvers, mixing Laplacian
├── boundary_rc.rs       Building geometry → RC network assembly
├── rc_network.rs        RCNetwork graph → Kirchhoff A_c/B_ext matrices
├── state_space.rs       ZOH discretization, full-column Woodbury coupling, matrix exponential, stepping
└── longwave_radiation.rs  4-component exterior LWR, interior linearized matrix plus Accurate exact-T^4 correction/Jacobian row-factor kernels

hares-physics/src/
├── infiltration.rs      ASHRAE wind-stack, ELA, ACH
├── natural_ventilation.rs EnergyPlus AFN aperture flow and zone mass balance
├── solar.rs             EnergyPlus glazing curves, IAM modifier
├── film_coefficients.rs TARP interior + DOE-2 exterior convection
├── air_properties.rs    Moist air density (kg_da/m³), psychrometrics
└── psychrometrics.rs    Humidity ratio, latent heat
```

---

## RC Network Construction

**Entry point**: `assemble_building_rc(boundaries, n_zones, zone_capacitances)`

The building envelope is modeled as a lumped-parameter RC network where each
material layer becomes a resistance-capacitance node, and zones are air nodes
with thermal mass.

### Node Types

| Node             | ID range         | Capacitance                           |
|------------------|------------------|---------------------------------------|
| Zone air         | 1..n_zones       | ρ·V·c_p × 7 (interior mass mult)     |
| Material layer   | 1000+            | ρ_mat·c_p_mat·thickness·area          |
| Outdoor (ext)    | u32::MAX − 1     | External driving node (no capacitance)|
| Ground (ext)     | u32::MAX         | External driving node (no capacitance)|

Minimum capacitance floor: 1000 J/K (prevents near-singularity).

### Boundary Processing

Each boundary connects two zones (or a zone to exterior) through its material
layers:

```
Zone air ──[R_film_int]── Layer 1 ──[R_12]── Layer 2 ──[R_23]── Layer 3 ──[R_film_ext]── Outdoor
             C_zone         C_1                C_2                C_3
```

- **Precomputed RC** (OCHRE LUT): Used when available; bypasses raw material
  properties
- **Material layers**: Layer resistance `R = thickness / (k · area)`, capacitance
  `C = ρ·c_p·thickness·area`
- **Same-zone boundaries** (party walls): Cut the stack at the EnergyPlus
  `Adiabatic` zero-flux plane and resolve each kept layer into the ISO 13786
  diurnal sub-layer count (the shared cut and subdivision rule)
- **Inter-zone partitions**: A boundary between two distinct modelled indoor
  zones resolves as `BoundaryCategory::InterzonePartition` and keeps its full
  reduced multi-layer RC chain. Both faces receive their own orientation-aware
  still-air film, surface registration, interior longwave and solar
  distribution wiring, TARP metadata, and per-zone diagnostics. Only
  `ZoneRef::Adiabatic` and same-key modelled boundaries take the adiabatic
  zero-flux cut above; different-key partitions never do. A linked conductive
  door scales its effective area by `1 - open_fraction` for a constant
  opening fraction and fails closed when its fraction is scheduled.
- **Fallback**: No layers → material resistance plus runtime films:
  `R = (fallback_r + r_film_int + r_film_ext) / area`; `fallback_r` is
  material-only

Every zone air node is guaranteed at least one resistance connection (falls back
to outdoor if isolated).

### Matrix Assembly

`RCNetwork::build_matrices()` performs Kirchhoff nodal analysis:

For each internal node *i* with capacitance C_i connected to neighbors via
resistances R_ij:

- **A_c[i,i]** = −Σ(1 / (R_ij · C_i)) for all neighbors j
- **A_c[i,j]** = 1 / (R_ij · C_i) for internal neighbor j
- **B_ext[i,k]** = 1 / (R_ij · C_i) for external neighbor j at column k

Output: continuous-time `(A_c, B_ext)` matrices plus index maps:
- `zone_state_rows`: ZoneId → state vector row
- `layer_info`: boundary → outermost layer node (for solar/LWR injection)
- `outdoor_col`: B_ext column for outdoor temperature

---

## State-Space Model (ZOH Discretization)

**Entry point**: `StateSpaceModel::from_continuous(a_c, b_c, dt, output_mapping)`

The continuous-time RC system `dx/dt = A_c·x + B_c·u` is discretized using the
ZOH (zero-order hold) method:

```
A_d = exp(A_c*dt)                    : matrix exponential (13th-order Pade)
B_d = A_c^-1*(A_d - I)*B_c           : solved via LU factorization
```

ZOH is the same approach used by OCHRE and is unconditionally stable: every
stable continuous-time pole maps to a discrete-time pole inside the unit
circle. Unlike Crank-Nicolson, ZOH is first-order accurate but introduces
zero numerical oscillation, with no overshoot from fast modes.

### Pre-Computed Matrices

For the ZOH-discretized model the implicit-half matrix is **M = I** (identity),
so the base step is a pure explicit multiplication:

```
x[k+1] = A_d·x[k] + B_d·u[k]
```

with:

- **M** = I (identity matrix, so no implicit solve is needed for the base step)
- **N** = A_d (ZOH discrete state matrix)
- **B_eff** = B_d (ZOH discrete input matrix)

Because M = I, the base step is a pure explicit multiplication. Per-step
state-dependent conductances are carried through the full-column Woodbury
correction instead: with `H = diag(h)` over the active couplings, `I` their
coupled state indices, `C` their input columns, and `U = B_d[:, C]`, the step
solves `M_c q = H (T_drive − x_raw[I])` with `M_c = I_m + H B_d[I, C]` and
forms `x_next = x_raw + U q`, where `x_raw = A_d x + B_d u`. The scratch
factors `M_c` through closed forms for zero, one, and two couplings and
deterministic partial-pivoting LU otherwise.

### Zero-Allocation Stepping

`step_into(x, u, buf)` uses a caller-owned buffer:
```rust
buf = A_d·x[k]      // gemv, zero-alloc (N = A_d)
buf += B_d·u[k]     // gemv accumulate (B_eff = B_d)
// coupled step: x_next = buf + U q with M_c q = H (T_drive − buf[I])
```

`ThermalSolver` owns `rhs_buf` and swaps it with `x` after each step.

### Two-Sided StarMesh Interior TARP Convection

Every conditioned interior RC surface in StarMesh mode carries an exact
Schur-complement (Norton/Thevenin) reduction of its floating interior surface
node (`BuildingRC::surface_schur_maps`). The reduced weights fill the surface
input column (`W_I[:, s] / C_i`), the surface's interior radiant fraction is
one so absorbed solar and radiant gain lands at the surface node once, and
the solver registers an `InteriorConvectionSurface` with the reconstruction
weights, area, tilt, static film, and self Thevenin resistance. ScriptF,
unconditioned-zone, and massless non-ground boundaries keep the two-path
convection divider.

The projection evaluates the EnergyPlus `CalcASHRAEDetailedIntConvCoeff`
interior TARP coefficient for both signs of the surface-to-air difference
(`InteriorConvectionPrepared` holds the enhanced/reduced slopes and clamps
below at `TARP_LOW_H_CONV_LIMIT_W_M2_K = 0.1`), then applies
`delta_h = h_live - h_static` as an equal-and-opposite surface-to-zone input
transfer. The monotone backward-Euler balance

```
x + r_eff * A * (h_live(x) - h_static) * x = x0
```

is solved in `solve_interior_tarp_convection` with a safeguarded Newton solve
on the cube-root coordinate plus an explicit residual check. The Thevenin
condition `1 - r_eff * A * h_static > 0` guarantees a positive coefficient for
every positive `h_live`, so both `h_live > h_static` and `h_live < h_static`
are unconditionally stable at any timestep and the root preserves the sign of
`x0`.

This projection is the `accurate` profile's interior convection. The
provisional, unadvertised `fast` profile leaves `interior_convection_surfaces`
empty and keeps the frozen ASHRAE Simple orientation films as its full
interior convection model; see "PhysicsPlan and profile wiring" below.

For zero-allocation uncoupled solves, the per-model-variant
`N_surf x N_surf` port interaction response `R_port` (the reconstructed
surface-air response of each surface to each unit surface-to-zone transfer)
and the unit transfer vectors are precomputed at construction for the base
model and every scheduled-flow variant. When column couplings are active, the
same matrix is assembled from the active Woodbury transfer responses. A
deterministic damped Newton solve converges the coupled multi-surface system
against an explicit flux residual, with the bounded Gauss-Seidel solve
retained as a fallback. Both paths fail closed with a typed error on invalid
resistance, Thevenin violation, or non-convergence. The projection adds zero
Woodbury columns; Cases 195 and 395 remain zero-column-coupling controls.

The pre-projection input vector travels in
`ThermalSnapshot::floor_buoyancy_pre_u` (field name retained for schema
compatibility) so checkpoint restore matches the continuous run bitwise. The
ideal-capacity solve folds the nonlinear transfer into its target zone input
with a fused block-ordered Newton solve and the nested safeguarded capacity
root as a fail-closed fallback. The inside-face boundary diagnostic
reconstructs the same Schur surface and evaluates the same prepared TARP
coefficient.

### Exact Interior Longwave and Window Convection

`InteriorExchangeConfig` groups each conditioned zone's opaque StarMesh
surfaces and exterior window glass into radiation enclosures. The solver
reconstructs their temperatures from the same Schur maps and injects the
difference between the exact area/emissivity-weighted T^4 radiosity flux and
the baked 293.15 K linearised flux. Each conditioned outdoor window has a
dedicated glass-node input column and evaluates ISO 15099 interior natural
convection at the solved glass and zone-air temperatures, site pressure, and
solved zone humidity, applying the difference from the static film as an
equal-and-opposite glass-to-zone transfer. Glazing uses this ISO correlation
rather than the opaque TARP correlation.

The combined correction uses a bounded fixed-point solve with guarded
Anderson(1) acceleration. Ideal-capacity results replay only on an exact
input/operator/environment key match; a miss solves cold. Restore
resets those runtime caches, failed prepare/integrate rolls back the captured
window environment, and `restore_state_with_environment` supplies the
checkpoint pressure and humidity for an immediate post-restore capacity
solve. All scratch is construction-sized, so the runtime projection remains
allocation-free. This exact-longwave and dynamic-window path is the
`accurate` profile's: `fast` leaves `interior_exchange` empty, adds no
glass-node input columns, keeps the baked 293.15 K linearized StarMesh
conductances, and applies the static U-factor window interior film.

The explicit `PerStepTarp` diagonal runtime path is retired: there is no
`FilmCoefficientModel`, no diagonal convection injection, and the production
runtime has no legacy identity-coupled stepping branch. The low-level public
API `state_space.rs::solve_for_scalar_input_identity_coupled` remains
available for direct state-space callers, but the production interior-exchange
projection does not use it. `ThermalSnapshot::last_diag_coupling`
remains in the v11 snapshot wire layout as an always-`None` field; a restored snapshot
supplying `Some(_)` fails closed with a clear validation error.

### PhysicsPlan and profile wiring

A private `PhysicsPlan` in `hares-core` (`dwelling/physics_plan.rs`, beside
`SolverInputs`/`build_default_solvers`) is the single profile-to-metadata seam.
It resolves once at assembly from `SimulationConfig.physics_profile` and the
experimental `InteriorLwrMethod`. The solver hot path stays profile-agnostic:
it branches only on whether metadata is empty or active
(`config.has_nonlinear_interior_exchange()`, `config.interior_exchange.is_active()`),
never on `PhysicsProfile`.

| Wiring choice | `accurate` (default) | `fast` (provisional, unadvertised opt-in) |
|---------------|----------------------|-----------------------|
| Primary interior Schur targets | Every eligible area-positive indoor (including floating unconditioned indoor), ground, slab, and fenestration surface, plus adjacent indoor partition faces | `Slab` surfaces only (plus massless ground-coupled foundation walls for Kiva reconstruction); `outer_schur_boundary_indices = None` |
| Window glass-node columns | One dedicated input column and Schur map per eligible conditioned exterior window | Forced empty: no glass-node columns, maps, or exchange metadata |
| Exact interior metadata | `interior_convection_surfaces` and `interior_exchange` (`radiation_surfaces`, `radiation_enclosures`, `window_surfaces`) populated for eligible surfaces/windows; `interior_lwr_zones` stays empty | All empty/inactive; fails closed if any exact metadata, enclosure, or extra window column appears |
| Surface injection | Exact Schur/Norton injection with `radiation_frac = 1.0` on every eligible conditioned interior RC surface | Slab-linear Schur/Norton injection with `radiation_frac = 1.0` on slabs only; all other surfaces keep the two-path convection/radiation divider |
| Per-step projection | Unified two-sided TARP `delta_h` projection, exact-minus-linear T^4 longwave, dynamic ISO 15099 window film, and fused ideal-capacity fold | None; frozen ASHRAE Simple films, baked 293.15 K linearized StarMesh, and static U-factor window film |

Fast remains provisional and unadvertised: the committed measured validation
envelope records legitimate cases above the pre-registered ceilings (Case 195,
395, and 950 cooling hourly load MBE and delivered-energy ratio, and the
delivered-energy active median), and the paired resource campaign does not
pass every affected wall/RSS comparison. Fast therefore makes no BESTEST, A3,
EnergyPlus-parity, or performance claim; see `docs/validation.md`.

Accurate post-build validation fails closed with a typed construction error
naming the profile and broken wiring if an eligible surface or window is
missing its metadata, input column, Schur map, or enclosure coverage. Fast
post-build validation rejects any exact metadata or window glass-node column
that appears under its plan. Neither profile falls back to the other.

Fast construction trims exact-only work: exact-only `ThermalSolver::new`
vectors and response bases are zero-length/skipped when
`!has_nonlinear_interior_exchange()`, `InteriorExchangeState::new` returns
before allocating row/needed-row tables when inactive, and the dynamic-window
diagnostic, restore, design-day, and ideal-capacity call sites gate on active
metadata, so Fast performs no per-step exact work and no steady-state
allocation beyond the base plumbing. Both profiles remain bitwise
deterministic, allocation-free in steady state, and covered by the same
closure and invariant checks.

### Effective physics read-back and raw snapshot policy

After plan validation, `PhysicsPlan::resolved_physics` populates
`ResolvedModel.physics` from the built solver metadata rather than the
requested flag alone: `profile` is `accurate`, `fast`, or the readback-only
`experimental_script_f`; `interior_longwave` is `star_mesh_exact_t4`,
`star_mesh_linearized_293k`, or `script_f_experimental`;
`interior_convection` is `tarp_per_step` or `ashrae_simple_frozen`; and
`window_interior_convection` is `iso_15099` or `static_u_factor_film`. A
zero-eligible category reports its effective fallback model while retaining
the requested profile token, so a dwelling with no eligible exterior windows
reports `static_u_factor_film` under both profiles. The experimental ScriptF
construction reports `experimental_script_f` / `script_f_experimental` with
truthful effective convection/window fields; it refuses checkpoint
save/load/prepare/restore with a typed `InvalidState` before serialization or
mutation because it has no persisted profile identity.

The raw `ThermalSnapshot` schema-11 migration in
`thermal_solver/snapshot.rs::migrate_legacy_window_inputs` is deliberately
narrow and asymmetric. A raw snapshot carries no profile identity, and the
migration only knows the pre-window-column legacy layout:

- A **Fast** raw snapshot (no window columns) restored directly into an
  **Accurate** solver is zero-filled at the new window input columns, shifts
  later zone-coupling indices, and is accepted as legacy.
- An **Accurate** raw snapshot (with window columns) restored directly into a
  **Fast** solver does not migrate (`window_count == 0`) and fails validation
  on the input-vector length.

This is not bidirectional raw cross-profile rejection. Profile compatibility
belongs to the dwelling-checkpoint boundary, where the required top-level
`physics_profile` gate rejects a cross-profile checkpoint (including a Fast
checkpoint into an Accurate dwelling) immediately after the format-version
check, before thermal validation or mutation, and there is no checkpoint-level
legacy compatibility claim across profile layouts. `THERMAL_SNAPSHOT_SCHEMA_VERSION`
stays `11`; the dwelling checkpoint version is `45`.

### Discretization Fallback: Van Loan

For singular A_c or severely ill-conditioned A_c (reciprocal condition estimate
< 1e-12), the direct LU solve for B_d fails. The Van Loan augmented-matrix
method avoids explicit inversion:

```
Block = [[A_c, B_c],
         [ 0 ,  0 ]]
exp(dt·Block) ⇒ A_d = top-left n×n, B_d = top-right n×m
```

### Discrete-Path Compatibility

`StateSpaceModel::from_discrete(A_d, B_d, C, D)` accepts pre-discretized
matrices. Both constructors produce an explicit zero-order-hold base operator
`(N, B_eff)` with no separate base `M` matrix; a coupled step forms its
`m x m` Woodbury system `M = I_m + H B_d[I, C]` and factors it in
`WoodburyScratch`.

### Stability Verification

A tiered approach avoids full eigenvalue decomposition on every construction:

1. **Gershgorin pass** (O(n²)): Fast spectral bound on the discrete A_d. If
   the bound is within the unit circle, the system is accepted.
2. **Singular A_c exemption**: ZOH discretization produces a pole at |λ| = 1
   for singular A_c; this is permitted when the Gershgorin bound is tolerated.
3. **Full eigenvalue fallback**: When Gershgorin flags potential instability
   (false-positive from strong off-diagonal coupling), eigenvalue
   decomposition is attempted. If that panics (Schur QR), the conservative
   Gershgorin bound is used.

- Continuous: all Re(λ) < 0
- Discrete: all |λ| ≤ 1 + 1e-10
- Near-unity eigenvalues (|λ| > 0.99) trigger a `warn!` for slow convergence

### Steady State

`steady_state(u)` solves for the equilibrium state under constant input:
- Continuous path: `x_ss = −A_c⁻¹·B_c·u`
- Discrete path: `x_ss = (I − A_d)⁻¹·B_d·u`

Used for initialization (computing initial state from outdoor conditions).

### Matrix Exponential (Utility)

`matrix_exp()` uses 13th-order Padé scaling-and-squaring (θ₁₃ ≈ 5.37192).
Returns `Result` and does not panic. Used by both ZOH discretization and the
Van Loan fallback.

### Planned Improvement: Crank-Nicolson

Crank-Nicolson (trapezoidal) is a second-order accurate, A-stable implicit
scheme used by EnergyPlus:

```
(I − dt/2·A_c)·x[k+1] = (I + dt/2·A_c)·x[k] + dt·B_c·u[k]
       M                          N                     B_eff
```

Benefits over ZOH: second-order temporal accuracy and zero numerical
dissipation for oscillatory modes. The base operator today is explicit ZOH
(`N`, `B_eff`), and the only per-step LU factorization is the `m x m`
Woodbury system in `WoodburyScratch`. A migration would require (1) carrying
an implicit base `M = I - dt/2 * A_c` and solving it every step, (2) defining
how full-column state-dependent coupling composes with that non-identity base
operator, (3) validation against the ZOH reference for all BESTEST and OCHRE
parity cases, and (4) performance assessment of the implicit base solve and
coupling factorization.

---

## Inter-Zone Doorway Mixing

`DoorwayConfig` connections are evaluated once at step start from the
step-start zone temperatures with the Brown and Solvason (1962) doorway law,
dry-air-basis density from `moist_air_density_kg_m3`, standard gravity, and the
default sharp-edged discharge coefficient `0.60`. The sensible conductance
`h_mix = rho_da * cp * Q_vol` is evaluated directly without dividing by the
temperature difference, so equal zone temperatures yield exact zero flow and
conductance. The frozen conductances and the fixed operator's Green's vectors
form an `E x E` doorway system (`thermal_solver/doorway.rs`) that composes
simultaneously with the full-column Woodbury step. Thermal steps publish typed
`InterzoneExchange`
records with committed sensible flows; `HumiditySolver` consumes those shared
dry-air mass flows in a simultaneous SPD M-matrix moisture solve with
post-solve saturation clamping. Single-zone runs with no doorway connections
keep the untouched scalar paths bit-for-bit.

## Per-Timestep Resolve Flow

`ThermalSolver::resolve(ports, env, dt)` delegates to `resolve_internal()` in
`stepping.rs`. The resolve is split into two stages: input vector construction
(`build_input_vector()` in `mod.rs`) and ZOH stepping with full-column
Woodbury coupling (`resolve_internal()` in `stepping.rs`). All buffers are
pre-allocated: zero per-step heap allocation. The resolve is profile-agnostic:
profile-specific metadata is populated or empty at construction, so the hot
path branches only on active metadata (`has_nonlinear_interior_exchange()` /
`interior_exchange.is_active()`), not on `PhysicsProfile`.

A fixture declaring a scheduled ventilation flow
(`[ventilation] flow_schedule_m3_s`) additionally gets one discretized model
variant per distinct non-zero rate in the schedule's table, built with that
rate's sensible conductance folded into the continuous matrices on the zone
air row (and its outdoor driving column) before discretization. The step
selects the variant by the schedule's per-step read and the full-column
Woodbury coupling carries only the residual (the recovery offset, the
operating density's ratio, and the infiltration and natural-ventilation
shares); without the variant the
surface nodes' within-step dynamics would integrate against a fan-free air
node and the mass's night-purge discharge would be lost (BESTEST 950's
documented failure mode). Every variant is discretized once at the
recovery-independent unrecovered conductance (construction-time operating
density times flow and heat capacity), so construction, live recovery
updates, and snapshot restore share the same variant matrices. Recovery
effectiveness (`-eta * g_vent`) rides the full-column Woodbury coupling,
which a live recovery or balance change updates in place without
re-discretizing the variants or replacing the live state or ground-domain
soil state. See `docs/PHYSICS_DECISIONS.md`, "The scheduled
ventilation flow's conductance joins the discretized RC model".

### Input Application Order

`build_input_vector()` writes to u via pre-computed index maps in
`StateSpaceWiring`:

```
u = 0
 ↓
apply_outdoor_inputs          T_outdoor → boundary driving inputs
 ↓
apply_solar_inputs            Window SHGC × IAM × POA → zone inputs
 ↓
apply_exterior_solar_inputs   Opaque absorptance × irradiance (non-iterative path)
 ↓
apply_exterior_longwave_inputs_iterative
                              Safeguarded-Newton exterior skin solve (cube-root coordinate)
                              Couples live solar + LWR + DOE-2 convection to the RC node
 ↓
apply_interior_longwave_inputs
                              Linearized multi-surface radiation exchange
 ↓
apply_port_convective_inputs  Equipment convective sensible gains from PortSlots
apply_port_radiant_inputs     Equipment radiant gains split between surfaces and air
apply_port_shortwave_inputs   Equipment shortwave gains split between surfaces and air
 ↓
apply_infiltration_and_ventilation
                              Returns InfiltrationCoupling per zone (h_inf, T_forcing)
                              Latent loads → separate HashMap
 ↓                            ┌─────────────────────────────────────────────┐
resolve_internal()            │ Build coalesced column coupling records     │
                              │ Factor M_c = I + H B_d[I, C]                │
                              │ Ideal HVAC solve (Woodbury/legacy/uncoupled)│
                              │ ZOH step: x_next = x_raw + U q              │
                              │ Cache factor + committed step products      │
                              └─────────────────────────────────────────────┘
 ↓
y_next = C·x_next + D·u      Output extraction (zone temperatures)
```

### Outdoor Inputs

For each boundary connected to outdoor: `u[idx] = env.weather.outdoor_temp_c`.
A `GroundDriver::LegacyKusuda` boundary evaluates the Kusuda-Achenbach
temperature at its registered depth from the weather's annual ground harmonic
and the configured soil diffusivity. A Kiva-coupled foundation face reads the
conductance-weighted start-of-step interface temperature between its coupled
HARES state rows and the mapped 2D soil face cell; one deterministic Kiva
domain is planned per connected foundation group under multi-zone routing, so
distinct modelled zones keep separate domains while programmatic `Floor`
boundaries and BESTEST keep the legacy Kusuda path. A massless StarMesh face
uses its floating-surface Schur reconstruction to include the radiation star's
exchange, with sibling solar and radiant source terms included after the
complete source vector is assembled. On a fresh environment-half evaluation,
the coupled driver temperatures are solved once for the complete environment
half (outdoor, solar, and exterior longwave inputs) before the environment
input capture, so the captured vector
carries driver columns consistent with its referenced inputs. After interior
longwave, port application, an interior-exchange projection, an incremental
port refresh, or a late-arrival delta, the coupled drivers are re-solved only
when a changed input column is referenced by an interface's `cross_sources` or
non-Kiva `temp_from_ext` terms, or when a driver input column itself changed;
a non-finite referenced value still forces the solve and its fail-closed
check. Skipped input-build and prepared-port refreshes mirror the
already-solved driver columns into the cached ground-temperature registry.
The equal-and-opposite exterior-face
flux advances the domain by the
exact step `dt_s` only on a committed integrate.

### Window Solar Gains

For each window surface in `env.weather.solar_irradiance`:

1. Select EnergyPlus glazing curve from U-factor and SHGC via
   `GlazingCurve::from_u_shgc()` (6 variants: A, Bdcd, D, E, F, J; curves
   B/C/D are collapsed)
2. Compute angle-of-incidence modifier:
   - Beam: `iam_beam = window_iam(theta, curve)`: degree-4 polynomial (Horner's
     method), normalized by normal-incidence transmittance. Returns 0 for
     θ ≥ π/2.
   - Diffuse: `iam_diffuse = curve.diffuse_iam()`: hemispherical average
3. POA irradiance: `poa = direct·iam_beam + diffuse·iam_diffuse`
   (the diffuse share includes ground-reflected for windows: the
   ground-reflected irradiance rides the diffuse term through the same
   incidence modifier, matching `solar.rs`'s
   `poa_diffuse = (diffuse + reflected) · iam_diffuse`)
4. Decompose SHGC:
   - Transmitted: `T_sol · area · poa`
   - Absorbed inward: `(SHGC − T_sol) · area · poa`
5. Inject total to u vector at zone input index

### Opaque Solar Gains

For each `ExteriorSurfaceInfo` (non-window):
- `q_solar = absorptance · area · (direct + diffuse + reflected)`
- **Non-iterative path** (rad_frac ≤ 0): injected directly to u
- **Iterative path** (rad_frac > 0): fed into LWR iteration below

### Exterior Longwave Radiation

Two paths depending on film resistance coupling:

**Simple** (rad_frac ≤ 0): `exterior_longwave_w()` evaluates the full T⁴
flux for diagnostics, and the solver linearises that flux around the current
node temperature for the full-column Woodbury coupling. The underlying
EnergyPlus 4-component model is (Engineering Reference, Outside Surface Heat
Balance: External Longwave Radiation):

```
Q_lw = ε·σ·A · [F_gnd·(T_air⁴ − T_surf⁴)
              + β·F_sky·(T_sky⁴ − T_surf⁴)
              + (1−β)·F_sky·(T_air⁴ − T_surf⁴)]
```

Three radiation source terms:
- **Ground hemisphere**: F_gnd × (T_air⁴ − T_surf⁴), where T_ground = T_air per E+ standard
- **True sky** (cold): β × F_sky × (T_sky⁴ − T_surf⁴)
- **Near-horizon air** (warm): (1−β) × F_sky × (T_air⁴ − T_surf⁴)

View factors (linear, not raised to 1.5):
- F_sky = 0.5·(1 + cos φ), where φ is surface tilt from horizontal
- F_gnd = 1 − F_sky
- β = √F_sky (splits sky hemisphere into true-sky and near-horizon)

**Iterative** (rad_frac > 0): Closes the exact live solar, longwave, and
dynamic DOE-2 convection skin balance with the allocation-free
`safeguarded_newton_with_stats_early_certification` kernel (the
early-certification companion to `safeguarded_newton`):

1. Hoist construction-derived scalars on `PreparedExteriorSurface`
   (`ExteriorConvectionPrepared` precomputes the natural-convection slopes and
   roughness factor), the per-step `T_air^4`, `T_sky^4`, wind-bits forced
   MoWITT coefficient, and air-temperature-bits y-bracket `cbrt(-100 - T_air)`
   / `cbrt(200 - T_air)`.
2. Solve `f(y) = T_s - t_init - (Q_solar + Q_lwr(T_s) + DeltaQ_conv(T_s)) *
   rad_res = 0` in the signed cube-root coordinate `y = cbrt(T_s - T_air)`,
   seeding from the deterministic signed cube root of the persisted warm
   surface temperature minus the outdoor air temperature. An exact-input skin
   point and outcome memo skips recomputation only when the environment bits,
   node temperature bits, and warm surface temperature bits all repeat; its
   presence cannot change the certified result, so a fresh checkpoint restore
   reproduces the continuous trajectory bitwise. Local Newton attempts, with
   a second refinement when the first tolerance bracket misses, certify nearby
   roots with tolerance-width brackets of exact Kelvin width `<= 1e-10 K`.
   When they cannot certify promptly, an early-certified Newton continuation
   reuses those evaluated points and mirrors the full-bracket iteration
   sequence, evaluating only the lower wide-bracket endpoint to establish
   bracket orientation. If the continuation cannot certify, the allocation-free
   `safeguarded_newton_with_stats_early_certification` kernel solves the
   `[-100, 200] C` bracket
   with `x_tol = 1e-10 K` and `max_iter = 128`, analytic residual and
   derivative with the dynamic-convection derivative, and bisection fallback
   at the zero-difference cube-root derivative singularity. Unbracketable or
   non-converged solves fail closed naming the surface and solve context.
3. Store the solved surface temperature as the persisted warm start (the next
   step derives the signed cube-root seed from it) and certify the bracket
   width and residual diagnostics.
4. Inject: `u[idx] += (solar + q_lw + DeltaQ_conv) * rad_frac` without
   rebuilding any A-matrix or allocating in the hot loop. When the injected
   flux has positive damping `H = -dF_injected/dT_node` and dimensionless
   feedback gain `H * B_eff[state, input] > 0.15`, a zero-at-fixed-point
   coupling entry `H * (T_node_old - T_node_new)` is also added through the
   semi-implicit diagonal, keeping the steady-state injection unchanged while
   stabilising high-wind light outer nodes.

Direct-node surfaces (`rad_frac <= 0`) evaluate the live exterior convection
coefficient at the current node temperature with pinned deterministic
`libm::cbrt` and add `DeltaG * (T_air - T_node)` explicitly to
`u[input_index]`; their semi-implicit coupling carries only positive radiative
damping.

Outdoor window and skylight surfaces solve their exterior glass skin each step
against the zone-side resistance (Step-1 interior film plus glass) and the live
combined exterior film (DOE-2 convection at the live wind plus exact
linearised longwave at the programmatically supplied Boundary emittance,
defaulting to the 0.84 glass value; HPXML and synthetic windows currently
always use the default) with the shared bracketed safeguarded-Newton solver in
`hares_physics::scalar_solver` in the signed cube-root coordinate
`y = cbrt(T_s - T_ext)`, using separate residual-only bracket-endpoint and
derivative-carrying interior hooks with `(t_surface_c, h_out)` context and
certifying a `<= 1e-13 K` temperature bracket with no per-iteration cube root. The exact-input memo keys
on the determining environment and zone bits and caches the derived
conductance residual and `U_live / h_out_live` ratio; construction-time
window constants live in a sidecar table, and the sub-floor film fallback
warns once at construction. The site-average combined film is the RC baseline;
the conductance residual `(U_live - U_base) * A` enters the same full-column
Woodbury coupling on the window's zone column (inert zero-transfer columns are
validated and omitted from the active system), and the sky correction scales
by `U_live / h_out_live`. Window heat-gain diagnostics additionally include
the dynamic ISO 15099 interior convection and exact-T^4 interior longwave
corrections at the committed glass and zone temperatures.
The interior longwave split divides the Step-1 interior film into the
assembled boundary series (glass, interior film, and baseline exterior film)
through the shared skin coupling helper, and design-day sizing uses the
site-average baseline `u_base` because the sizing API carries no design-day
wind speed. The Step-1
`r_glass + Ri + Ro = 1 / U` decomposition still feeds `r_glass`,
`Ri`, solar parameters, and the inter-zone exterior film.

### Interior Longwave Radiation (ScriptF Mode)

This section describes the explicitly selected ScriptF interior-longwave path
only. For each zone with at least two interior surfaces:

1. Estimate surface temps: `T_surf_i = rad_frac_i * T_node_i + (1 - rad_frac_i) * T_zone`
2. Emissivity-area weighted mean radiant temperature:
   `T_mrt = sum(eps_i * A_i * T_i) / sum(eps_i * A_i)`
3. Linearized radiative coefficient: `h_r = 4 * eps * sigma * T_zone^3`
   (linearized at zone air temperature)
4. Per-surface net flux: `Q_i = h_r * A_i * (T_mrt - T_i)`
5. Inject each Q_i to u at the surface's input index

The production StarMesh path does not run this per-step ScriptF injection.
Accurate StarMesh bakes the linearized conductances into the A-matrix and
applies the exact-T^4 radiosity correction described in "Exact Interior
Longwave and Window Convection" above (see also `docs/PHYSICS_DECISIONS.md`
D-071); Fast leaves the baked linearized conductances as its full interior
longwave model. The experimental ScriptF construction reports its readback-only
`experimental_script_f` / `script_f_experimental` identity and refuses
checkpoint save/load/prepare/restore before serialization or mutation.

### Equipment Sensible Gains

For each `PortSlots.thermal` entry: `u[zone_idx] += sensible_gain_w`

The `ThermalAccumulator` tracks gains by category in a fixed-size stack array
`[f64; THERMAL_CATEGORY_COUNT]` (`THERMAL_CATEGORY_COUNT = 7`): HvacHeating,
HvacCooling, InternalGain, JacketLoss, DuctLoss, HvacDehumidification,
ResidualIdealHvac. These feed `EnvelopeComponentGains` but are summed for the
u vector.

### Infiltration and Ventilation

**Infiltration models** (per-zone, selected at init):

| Model | Formula | Notes |
|-------|---------|-------|
| ASHRAE wind-stack | Q = √[(c_s·\|ΔT\|^n)² + (c_w·(shelter·v)^(2n))²] | n ∈ [0.5, 0.7]; default 0.65 |
| ELA | Q = ela · √(stack·\|ΔT\| + wind·v²) | Per ASHRAE 62.2; API takes ela in m² (SI) |
| ACH | Q = ach * volume / 3600 | Simplest; 0.3-0.7 typical |

**Natural ventilation** (operable windows, EnergyPlus AirflowNetwork):
- Per-facade, per-storey apertures built from the parsed window and wall
  geometry; each integrates its vertical buoyancy and wind pressure
  (`SimpleOpening`) and the zone reference pressure balances their mass
  flows (see `docs/PHYSICS_DECISIONS.md`, "Natural ventilation is the
  EnergyPlus AirflowNetwork single-zone model")
- `automatic_comfort` gating: suppressed if
  w_out ≥ max_outdoor_humidity_ratio, T_zone ≤ T_out, or T_zone ≤ t_base_c;
  otherwise scaled by `adj = (T_zone − t_base)/(T_zone − T_out)` clamped to
  [0, 1]. `scheduled` and `forced_open` bypass this comfort gate and
  adjustment; every active policy retains its configured outdoor cutoffs and
  `max_ach` cap (default 20 ACH)
- The Warren & Parkins (1985) single-sided floor applies when every active
  aperture lies on one facade, or on opposite facades under parallel wind

**Combination with mechanical ventilation**:
- Balanced (ERV/HRV): `q_sens = (q_inf + q_nat) + q_forced·(1 − SRE)`
- Unbalanced: `q = √[(q_inf + q_nat)² + q_forced²]`
- Unbalanced with `scheduled_combination = Additive` (the synthetic
  `[ventilation] combination = "additive"` option): `q = (q_inf + q_nat) +
  q_forced`, the ASHRAE 140 Section 7.2.2.1.5 night-ventilation rule. The
  component flows stay unscaled so their conductances still partition the
  combined conductance. Balanced ERV/HRV recovery ignores this mode.

**Scheduled mechanical ventilation**: the forced flow is a runtime
schedule input when the configuration declares
`MechanicalVentilationParams::flow_schedule_col` (the synthetic
fixture's `[ventilation] flow_schedule_m3_s` table, expanded to per-step
schedule values) or per-zone entries in `zone_flow_schedule_cols`: a
scheduled column's value for the step's schedule row IS the zone's forced
ventilation flow that step, so an hour-declared fan is the hour's value
held across the hour's steps. The constants (`ventilation_flow_m3_s`,
`zone_flow_m3_s`) remain the default when no column is declared. The
synthetic table's optional `combination` key (`quadrature` default,
`additive` opt-in) reaches
`MechanicalVentilationParams::scheduled_combination`; Cases 650 and 950
declare `additive`.

**Load calculation** (dry-air basis):
- Density: `rho = moist_air_density_kg_m3(P, T_out, w_out)`: inverts ASHRAE HOF
  2021 Ch.1 Eq.28 specific volume `v = R_da·T·(1+W/ε)/p`, yielding kg_da/m³
  (dry air mass per unit volume, not total moist air mass)
- Mass flow: `ṁ = ρ · q` [kg_da/s]
- Sensible: `Q_s = ṁ · c_p_da · (T_out − T_zone)` [W]
- Latent: `Q_l = ṁ · H_fg · (w_out − w_zone)` → returned separately for
  humidity solver

**Per-step coupling treatment**: Infiltration is not injected directly into
the u vector. Instead, `apply_infiltration_and_ventilation()` returns per-zone
`InfiltrationCoupling` structs containing `h_inf_w_k` (sensible conductance
[W/K]) and `t_forcing_c` (outdoor driving temperature), and `build_coupling()`
emits them as `ColumnCoupling` records alongside the linearised exterior LWR
and scheduled-flow residual conductances. The records coalesce per
`(state, input)` site only when their driving temperatures match bitwise.

The step applies the full-column Woodbury correction on top of the ZOH base
step:
```
x_raw = A_d·x + B_d·u
M_c   = I_m + H·B_d[I, C]
M_c·q = H·(T_drive − x_raw[I])
x_next = x_raw + B_d[:, C]·q
```
Here `H = diag(h)` over the active couplings, `I` their coupled state
indices, and `C` their input columns. The factorization is cached and reused
by the step and the ideal-HVAC solve, uses closed forms for zero, one, and
two couplings with deterministic partial-pivoting LU otherwise, and fails
closed on singular or non-finite systems. This closes the discrete zone-air
balance to machine precision and keeps the first-order-in-`dt` dynamic order
of the underlying ZOH step.

### Committed-Temperature Airflow Diagnostics

`apply_infiltration_and_ventilation()` stores each zone's three additive
scaled sensible component conductances on its `InfiltrationCoupling`:
`h_infiltration_w_k` (infiltration, including the duct and
unbalanced-interaction effects), `h_forced_sensible_w_k` (forced
ventilation after balanced heat recovery) and `h_natural_w_k`
(operable-window flow). The three partition `h_inf_w_k`, so each
component's gain is its conductance times the same driving-temperature gap.

`build_input_vector()` reports the component gains against the pre-step
zone temperature. After the state swap in `integrate_inner`, the solver
re-evaluates them against the committed post-step temperature
`T_z^{n+1}`:

```
q_component = h_component · (T_forcing − T_z^{n+1})
```

This closes the reported `infiltration_w`, `ventilation_w`,
`natural_ventilation_w`, `combined_airflow_sensible_w` and the per-zone
`infiltration_by_zone` at the committed state without re-running the AFN,
AIM-2, duct-leakage, flow-model selection, or humidity passes. It touches
no committed state vector entry, latent payload, or equipment output, and
updates in place (zero allocation).

### Zone Air Heat-Balance Residual

`zone_air_balance_residual_w` closes the indoor zone air energy balance
from the discrete operator that actually stepped:

```
stored_w   = C_zone · (T_z^{n+1} − T_z^n) / dt
scale      = C_zone / dt
exchange_w = Σ_j scale·(A_d − I)[zone, j]·T_j^n
             + Σ_col scale·B_eff[zone, col]·u_eff[col]
residual   = stored_w − exchange_w
```
The Woodbury path absorbs the committed coupling corrections into the
effective input vector `u_eff`. When doorway mixing is active, the committed
doorway response `G f` is included with it.

`exchange_w` reads the active model variant's precomputed row
(`scale·(A_d − I)[zone, :]` and the driving-temperature `B_eff` columns),
so a scheduled forced-flow step closes against the variant whose
conductance the step folded into the continuous matrices. The balance sums
every coupling operator entry at the zone node (airflow and linearised
exterior LWR), which is exact for every coupling type and carries the
multi-node `C_zone*B_eff[zone, input]/dt` factor, so it neither double-counts
the folded forced conductance nor re-introduces the pre-step-temperature
error. Coupled and uncoupled zones, free-floating and conditioned alike,
close to machine precision (`|residual| <= 1e-10 W`).

### Airflow Control and Cache

The dwelling pipeline passes an `AirflowControl` into the solver's prepare
and integrate phases. `close_windows_for_hvac` is the pipeline's
predictive interlock decision (an indoor space-conditioning unit is
calling or will deliver), `hvac_delivery_call` is the observe-only
delivery-telemetry bit, and `actual_dehumidifier_active` scopes the
aggregate dehumidification port to standalone dehumidifiers. The solver
closes the windows on the predictive bit and on the actual
space-conditioning ports.

The airflow solve is memoized per step in `AirflowCache`, keyed on the
runtime-mutable inputs: pressure, outdoor temperature and humidity ratio,
wind speed and direction, the `UnavailablePeriod` availability, the
scheduled forced flow, the duct-leakage-normalized fan state, the
`close_windows_for_hvac` bit, the evaluated stateless natural-ventilation
schedule fraction, the per-zone scheduled and constant ventilation flows,
the runtime open-fraction override, the balanced flag, the recovery
efficiencies, the constant ventilation flow, and the per-zone
temperature/humidity/volume snapshot.
While an override is active its fraction replaces the schedule in the key,
so schedule transitions hit but override transitions miss. An unchanged
prepare-to-integrate step reuses the prepare solve; any interlock or relevant
schedule flip misses the cache and re-solves. Global and per-zone scheduled
flows must be finite and non-negative; an invalid schedule value fails the
airflow solve rather than creating a negative conductance.

### Ideal HVAC Capacity

For zones configured with ideal HVAC, the solver back-calculates the input
power needed to hold the setpoint after one ZOH step. Two paths based on the
step's active coupling operator:

- **Full-column Woodbury** (`last_coupling` non-empty): `solve_column_coupled_tail()`
  solves the coupled step with the factored Woodbury response, reusing the
  shared prefix and cached factorization.
- **Uncoupled** (no couplings): `solve_uncoupled_tail()` uses the base ZOH
  `B_d` column directly.

All three scalar paths solve a single linear equation for the HVAC input index
that drives the zone output to the setpoint; multi-zone and doorway-coupled
targets instead use `solve_ideal_capacities_for_targets()`, which reuses the
step's fixed-plus-doorway operator to solve all unique zone targets jointly
through a pivoted `K x K` sensitivity matrix, resolving comfort bands and
rejecting conflicting same-zone targets fail-closed. The absolute column value
is then reduced to the HVAC's own share by subtracting the current step's non-port
environmental zone-column injection (window solar, exterior-skin share,
interior ScriptF longwave) and the non-HVAC port input vector: the prepare
build's convective, radiant, and shortwave port contributions across every
input column (less the HVAC categories), plus the previous integrate's
late-arrival delta for gains deposited after prepare, including their late
radiant and shortwave surface injections. Late equipment gains therefore land
on the one-step target as well as prepared gains do. The late delta is added
only to a prepared background; an integrated background already contains it.
The snapshot serializes the prepare port input vector, the late-arrival
delta, the non-port environmental zone-column injection, and the explicit
input phase (unprepared, prepared, or integrated, schema 11) for bitwise
restore; a standalone
integrate without an immediately preceding prepare does not donate its gains
as late arrivals to the next prepare's solve or reuse an older baseline. It
publishes the integrated port vector with a zero late delta, so an ideal solve
before the next prepare nets the gains already present in that background.

`solve_ideal_capacity_for_target()` is called during the step's equipment
phase. With `prepare_inputs()` already run, it reads the current step's
background (`interior_convection_pre_u` when nonlinear interior exchange is
configured, `last_u` otherwise), the step's `last_coupling`, and the cached
Woodbury factorization; without a prepare phase it falls back to the previous
step's inputs. Every solve runs on the preallocated `SolveScratch` and
`WoodburyScratch` buffers, so a steady-state call performs no heap
allocation. The prefix producers and scalar tails behind these paths are
crate-internal; external callers use the public full-solve methods. The
prepare port input vector, late-arrival delta, non-port environmental
zone-column injection, input phase, sorted step-start doorway mixing records,
sorted per-zone mechanical ventilation flows, and the live roster's shared
balance and direction all travel in `ThermalSnapshot` schema `11`, so a restored
`Prepared` or `Integrated` snapshot solves bit-identically to the live run
without a fresh prepare; the doorway operator factorization is rebuilt on
restore rather than serialized.

A failed prepare or integrate does not publish its staged input or coupling
state. Both phases also roll back the checkpointed exterior and interior
radiative warm starts, so correcting the input and retrying does not reuse a
surface state produced by the failed build. `DomainSolver::resolve` wraps its
prepare and integrate phases in one transaction: if either phase fails, it
restores the committed state captured at resolve entry, including the
non-port environmental share, doorway mixing state, and other solve-read
state, so the untouched-state contract holds at the public boundary as well. Per-step
diagnostic and reusable scratch buffers may be rebuilt on that retry; they are
not committed thermal state.

### Design-Day Autosizing

`autosize_design_day_heating` and `autosize_design_day_cooling` run a
two-warmup-day plus one-recording-day simulation on a scratch copy of the
solver. Single-zone dwellings keep the scalar loop and axis-fraction
scaling. Parsed space- and building-level Manual J internal gains now feed
cooling sizing; other single-zone inputs return the same capacity bit-for-bit.
Multi-zone dwellings call
`autosize_design_day_heating_multizone` / `autosize_design_day_cooling_multizone`
with every conditioned zone target: the coupled `K x K` ideal-capacity solve
holds all targets at their design setpoints simultaneously while unrequested
zones float, and each target records its own directional peak load;
opposite-mode demand from a neighboring zone does not become capacity for
the active design day. Doorway mixing uses the assembly-resolved
`DoorwayConfig::sizing_open_fraction` rather than the
runtime schedule, and cooling adds each zone's own sensible internal gain.
Interior exchange follows the same projection paths as the scalar design day.
Each design-day timestep resets every ground input column to the design
outdoor temperature before solving; the coupled Kiva driver refresh after the
design-day interior projection is then that timestep's only coupled solve (not
a duplicate of an earlier refresh), so it runs once per timestep when an
interior projection and cross-surface sources are configured.

### EnvelopeComponentGains

Populated by tracking u-vector sums before/after each application phase:

| Field                  | Source                                        |
|------------------------|-----------------------------------------------|
| `window_solar_w`       | Δu from `apply_solar_inputs()`                |
| `opaque_solar_lwr_w`   | Δu from opaque solar + iterative LWR          |
| `interior_lwr_w`       | Δu from `apply_interior_longwave_inputs()`    |
| `infiltration_w`       | Indoor-zone infiltration sensible at `T_z^{n+1}` |
| `ventilation_w`        | Forced ventilation sensible at `T_z^{n+1}`     |
| `natural_ventilation_w`| Natural ventilation sensible at `T_z^{n+1}`    |
| `combined_airflow_sensible_w` | Combined infiltration+ventilation sensible gain at `T_z^{n+1}` |
| `zone_air_balance_residual_w` | Indoor zone air heat-balance residual (W) |
| `port_convective_w`     | Sum of equipment port convective contributions |
| `port_radiant_w`       | Sum of equipment port long-wave radiant contributions |
| `port_shortwave_w`     | Sum of equipment port short-wave contributions |
| `hvac_heating_w`       | HvacHeating category from thermal accumulator |
| `hvac_cooling_w`       | HvacCooling category from thermal accumulator |
| `residual_ideal_hvac_w` | Signed ResidualIdealHvac category from the indoor-zone accumulator on single-zone, or conditioned-zone accumulators on multi-zone, excluded from physical HVAC delivery |
| `internal_gain_w`      | InternalGain category from thermal accumulator: convective, radiant and short-wave |
| `jacket_loss_w`        | JacketLoss category summed across all zone accumulators |
| `indoor_jacket_loss_w` | JacketLoss category from the indoor-zone accumulator on single-zone, or conditioned-zone accumulators on multi-zone |
| `duct_loss_w`          | Active-direction DuctLoss diagnostic summed per zone, zero when duct-zone exchange assists the active delivery direction (duct heat gain to the airstream in heating, or duct heat removal from the airstream in cooling) |
| `infiltration_by_zone` | Per-zone infiltration sensible at `T_z^{n+1}` |
| `interior_lwr_by_zone` | Per-zone interior LWR from accumulation       |
| `by_zone` | Sorted per-zone wall/floor/roof/window/internal-mass/interzone, infiltration, ventilation, interior-LWR, internal-gain, HVAC, and air-balance-residual records; the legacy fields mirrored by these records are single-zone indoor aliases, or multi-zone sums over the conditioned zones only when the solver was built with a conditioned-zone list |

Accessible via `solver.component_gains()`.

---

## Source Files

| File | Purpose |
|------|---------|
| `hares-envelope/src/thermal_solver/mod.rs` | ThermalSolver struct, DomainSolver impl, `build_input_vector()` |
| `hares-envelope/src/thermal_solver/config.rs` | `ThermalSolverConfig`, `InteriorExchangeConfig::is_active`, `has_nonlinear_interior_exchange`, `EnvelopeComponentGains`, wiring |
| `hares-envelope/src/thermal_solver/stepping.rs` | resolve_internal(), full-column Woodbury ZOH step |
| `hares-envelope/src/thermal_solver/doorway.rs` | Doorway mixing operator, combined balance terms, exchange publication |
| `hares-envelope/src/thermal_solver/ideal_multi_zone.rs` | Coupled K x K ideal-HVAC back-solve and comfort-band active set |
| `hares-envelope/src/thermal_solver/interior_convection.rs` | Two-sided StarMesh interior TARP projection, R_port, bounded coupled solve |
| `hares-envelope/src/interzone_mixing.rs` | Brown-Solvason doorway flow, flat Cholesky/LU solvers, mixing Laplacian |
| `hares-envelope/src/thermal_solver/ports.rs` | Thermal-port convective, radiant, and shortwave input application |
| `hares-envelope/src/thermal_solver/longwave.rs` | Exterior iterative + interior LWR application |
| `hares-envelope/src/thermal_solver/solar.rs` | Window SHGC + IAM, opaque solar |
| `hares-envelope/src/thermal_solver/infiltration.rs` | InfiltrationCoupling computation |
| `hares-envelope/src/thermal_solver/initialization.rs` | Steady-state init from outdoor conditions |
| `hares-envelope/src/thermal_solver/ground.rs` | Solver-owned Kiva domains, exact interface-energy coupling, atomic two-phase prepare/commit stepping, and snapshot restore |
| `hares-envelope/src/thermal_solver/snapshot.rs` | `ThermalSnapshot` schema 11 and `migrate_legacy_window_inputs` |
| `hares-envelope/src/thermal_solver/interior_exchange/` | Exact-T^4 longwave and dynamic ISO 15099 window projection state/scratch |
| `hares-envelope/src/flat_lu.rs` | Shared allocation-free pivoted and unpivoted LU kernels for coupling and interior-exchange solves |
| `hares-core/src/dwelling/physics_plan.rs` | Single profile-to-metadata seam, fail-closed wiring validation, effective physics read-back |
| `hares-core/src/dwelling/physics_wiring.rs` | Profile-selected Schur/window target resolution and exact interior metadata population |
| `hares-core/src/resolved.rs` | `ResolvedModel.physics` and the readback model enums |
| `hares-envelope/src/boundary_rc.rs` | Building geometry → RC network |
| `hares-envelope/src/rc_network.rs` | Kirchhoff A_c/B_ext matrix assembly |
| `hares-envelope/src/state_space.rs` | ZOH discretization, full-column Woodbury coupling, matrix_exp, stepping |
| `hares-envelope/src/longwave_radiation.rs` | 4-component exterior LWR, interior linearized matrix plus Accurate exact-T^4 correction/Jacobian row-factor kernels |
| `hares-physics/src/infiltration.rs` | ASHRAE wind-stack, ELA, ACH, natural vent |
| `hares-physics/src/kiva_2d.rs` | Compact 2D ground geometry, initialization, and Peaceman-Rachford ADI stepping |
| `hares-physics/src/solar.rs` | EnergyPlus glazing curves, Perez tilted irradiance |
| `hares-physics/src/air_properties.rs` | Dry air density (ASHRAE HOF 2021) |
