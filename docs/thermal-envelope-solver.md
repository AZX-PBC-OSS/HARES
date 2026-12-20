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
│   ├── config.rs        Config types, EnvelopeComponentGains, wiring indices
│   ├── initialization.rs Steady-state initialization from outdoor conditions
│   ├── stepping.rs      resolve_internal() ZOH step, semi-implicit infiltration coupling
│   ├── longwave.rs      Exterior iterative + interior linearized LWR application
│   ├── ports.rs         Port input passes: convective, radiant, and shortwave
│   ├── solar.rs         Window SHGC + IAM, opaque solar injection
│   └── infiltration.rs  InfiltrationCoupling: conductance + forcing for semi-implicit
├── boundary_rc.rs       Building geometry → RC network assembly
├── rc_network.rs        RCNetwork graph → Kirchhoff A_c/B_ext matrices
├── state_space.rs       ZOH discretization, implicit coupling, matrix exponential, stepping
└── longwave_radiation.rs  4-component EnergyPlus exterior LWR, interior linearized LWR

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
A_d = exp(A_c·dt)                   — matrix exponential (13th-order Padé)
B_d = A_c⁻¹·(A_d − I)·B_c           — solved via LU factorization
```

ZOH is the same approach used by OCHRE and is unconditionally stable: every
stable continuous-time pole maps to a discrete-time pole inside the unit
circle. Unlike Crank-Nicolson, ZOH is first-order accurate but introduces
zero numerical oscillation — no overshoot from fast modes.

### Pre-Computed Matrices

For the ZOH-discretized model the implicit-half matrix is **M = I** (identity),
so the base step is a pure explicit multiplication:

```
x[k+1] = A_d·x[k] + B_d·u[k]
```

with:

- **M** = I (identity matrix — no implicit solve needed for the base step)
- **N** = A_d (ZOH discrete state matrix)
- **B_eff** = B_d (ZOH discrete input matrix)

Because M = I, the `m_is_identity` flag is set and the coupled solver takes an
O(n) closed-form diagonal-scaling path (`x[i] = b[i] / (1 + d_i)` for coupled
rows) instead of an O(n³) LU factorization. For non-identity M (future CN
path), per-step coupled LU would be computed — the infrastructure exists but
is never exercised, since both constructors set `m_is_identity = true`.

### Zero-Allocation Stepping

`step_into(x, u, buf)` uses a caller-owned buffer:
```rust
buf = A_d·x[k]      // gemv, zero-alloc (N = A_d)
buf += B_d·u[k]     // gemv accumulate (B_eff = B_d)
M_lu.solve_mut(buf) // identity solve (M = I), or coupled LU solve
```

`ThermalSolver` owns `rhs_buf` and swaps it with `x` after each step.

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
matrices. Both constructors set M = I and `m_is_identity = true`.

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
Returns `Result` — does not panic. Used by both ZOH discretization and the
Van Loan fallback.

### Planned Improvement: Crank-Nicolson

Crank-Nicolson (trapezoidal) is a second-order accurate, A-stable implicit
scheme used by EnergyPlus:

```
(I − dt/2·A_c)·x[k+1] = (I + dt/2·A_c)·x[k] + dt·B_c·u[k]
       M                          N                     B_eff
```

Benefits over ZOH: second-order temporal accuracy and zero numerical
dissipation for oscillatory modes. The `StateSpaceModel` API already supports
non-identity M matrices (`m_is_identity = false`) and per-step LU
factorization — the mechanical foundation is in place. A migration would
require (1) per-step factorization of M when infiltration coupling modifies
the diagonal, (2) validation against the ZOH reference for all BESTEST and
OCHRE parity cases, and (3) performance assessment since per-step
factorization replaces the O(n) diagonal-scaling path.

---

## Per-Timestep Resolve Flow

`ThermalSolver::resolve(ports, env, dt)` delegates to `resolve_internal()` in
`stepping.rs`. The resolve is split into two stages: input vector construction
(`build_input_vector()` in `mod.rs`) and ZOH stepping with semi-implicit
infiltration coupling (`resolve_internal()` in `stepping.rs`). All buffers are
pre-allocated — zero per-step heap allocation.

A fixture declaring a scheduled ventilation flow
(`[ventilation] flow_schedule_m3_s`) additionally gets one discretized model
variant per distinct non-zero rate in the schedule's table, built with that
rate's sensible conductance folded into the continuous matrices on the zone
air row (and its outdoor driving column) before discretization. The step
selects the variant by the schedule's per-step read and the semi-implicit
coupling carries only the residual (the operating density's ratio and the
infiltration and natural-ventilation shares); without the variant the
surface nodes' within-step dynamics would integrate against a fan-free air
node and the mass's night-purge discharge would be lost (BESTEST 950's
documented failure mode). See `docs/PHYSICS_DECISIONS.md`, "The scheduled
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
apply_port_sensible_inputs    Equipment sensible gains from PortSlots
 ↓
apply_infiltration_and_ventilation
                              Returns InfiltrationCoupling per zone (h_inf, T_forcing)
                              Latent loads → separate HashMap
 ↓                            ┌─────────────────────────────────────────────┐
resolve_internal()            │ Build semi-implicit coupling tuples         │
                              │ Build coupled LU (M + D) if infiltration    │
                              │ Ideal HVAC solve (coupled or uncoupled)     │
                              │ ZOH step: M⁻¹(N·x + B_eff·u + forcing)      │
                              │ Cache coupled LU + couplings for next step  │
                              └─────────────────────────────────────────────┘
 ↓
y_next = C·x_next + D·u      Output extraction (zone temperatures)
```

### Outdoor Inputs

For each boundary connected to outdoor: `u[idx] = env.weather.outdoor_temp_c`.
Ground-connected boundaries use `env.weather.ground_temp_c`.

### Window Solar Gains

For each window surface in `env.weather.solar_irradiance`:

1. Select EnergyPlus glazing curve from U-factor and SHGC via
   `GlazingCurve::from_u_shgc()` (6 variants: A, Bdcd, D, E, F, J — curves
   B/C/D are collapsed)
2. Compute angle-of-incidence modifier:
   - Beam: `iam_beam = window_iam(θ, curve)` — degree-4 polynomial (Horner's
     method), normalized by normal-incidence transmittance. Returns 0 for
     θ ≥ π/2.
   - Diffuse: `iam_diffuse = curve.diffuse_iam()` — hemispherical average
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

**Simple** (rad_frac ≤ 0): Single call to `exterior_longwave_w()` using the
EnergyPlus 4-component model (Engineering Reference — Outside Surface Heat Balance: External Longwave
Radiation):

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
   roots with tolerance-width brackets of exact Kelvin width `<= 1e-10 K`;
   when they cannot certify promptly, the allocation-free
   `safeguarded_newton_with_stats_early_certification` kernel solves the
   `[-100, 200] C` bracket
   with `x_tol = 1e-10 K` and `max_iter = 64`, analytic residual and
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
coefficient at the current node temperature with a deterministic
polynomial-seeded signed cube root and add `DeltaG * (T_air - T_node)`
explicitly to `u[input_index]`; their semi-implicit coupling carries only
positive radiative damping. Window `U`-factor sky correction and the Step-1
`r_glass + Ri + Ro = 1 / U`
decomposition are unchanged.

### Interior Longwave Radiation

For each zone with ≥2 interior surfaces:

1. Estimate surface temps: `T_surf_i = rad_frac_i·T_node_i + (1−rad_frac_i)·T_zone`
2. Emissivity-area weighted mean radiant temperature:
   `T_mrt = Σ(ε_i·A_i·T_i) / Σ(ε_i·A_i)`
3. Linearized radiative coefficient: `h_r = 4·ε·σ·T_zone³` (linearized at zone
   air temperature)
4. Per-surface net flux: `Q_i = h_r·A_i·(T_mrt − T_i)`
5. Inject each Q_i to u at the surface's input index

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
| ACH | Q = ach · volume / 3600 | Simplest; 0.3–0.7 typical |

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

**Scheduled mechanical ventilation**: the forced flow is a runtime
schedule input when the configuration declares
`MechanicalVentilationParams::flow_schedule_col` (the synthetic
fixture's `[ventilation] flow_schedule_m3_s` table, expanded to per-step
schedule values): the schedule column's value for the step's schedule
row IS the indoor zone's forced ventilation flow that step, so an
hour-declared fan is the hour's value held across the hour's steps. The
constants (`ventilation_flow_m3_s`, `zone_flow_m3_s`) remain the
default when no column is declared.

**Load calculation** (dry-air basis):
- Density: `ρ = moist_air_density_kg_m3(P, T_out, w_out)` — inverts ASHRAE HOF
  2021 Ch.1 Eq.28 specific volume `v = R_da·T·(1+W/ε)/p`, yielding kg_da/m³
  (dry air mass per unit volume, not total moist air mass)
- Mass flow: `ṁ = ρ · q` [kg_da/s]
- Sensible: `Q_s = ṁ · c_p_da · (T_out − T_zone)` [W]
- Latent: `Q_l = ṁ · H_fg · (w_out − w_zone)` → returned separately for
  humidity solver

**Semi-implicit treatment**: Infiltration is not injected directly into the u
vector. Instead, `apply_infiltration_and_ventilation()` returns per-zone
`InfiltrationCoupling` structs containing `h_inf_w_k` (sensible conductance
[W/K]) and `t_forcing_c` (outdoor driving temperature). In `resolve_internal()`,
the zone-air row keeps the semi-implicit damping following EnergyPlus ERM
26.1 (Basis for the Zone and Air System Integration), guaranteeing
monotonic, oscillation-free convergence even when the infiltration time
constant is much smaller than the timestep.

The heat transfer is injected through the zone-air input column, so every
coupled state receives that column's full zero-order-hold response, not only
the zone-air row:
```
d = h_inf × B_eff[(state, input)]
row state:     forcing = h_inf × T_out × B_eff[(state, input)] + d × x[state]
row k != state: forcing_k = h_inf × B_eff[k, input] × (T_out − x[state])
```
The zone row enters the diagonal solve as before
(`x[state] = (rhs[state] + d × T_out)/(1 + d)`); the other rows carry the
explicit zero-damping forcing entries. The fixed point therefore injects
`h_inf · (T_out − T_zone)` through the whole `B_eff` column at every timestep,
matching the continuous steady-state heat balance; the diagonal-only form
left the coupled mass with an O(dt) steady-state bias. The eliminated-skin
damping (`rad_frac > 0`) remains a zero-at-fixed-point diagonal relaxation,
so its steady state is unchanged; the legacy linearised `rad_frac == 0`
branch still carries its diagonal-only forcing.

With M = I (the current ZOH path), the coupled step uses an O(n)
closed-form diagonal solve instead of LU factorization:
`(I + D)·x = b` ⇒ `x[i] = b[i] / (1 + d_i)` for coupled rows,
`x[i] = b[i]` for uncoupled rows (the input-column forcing entries carry
`d = 0`). When the M matrix is non-identity (future CN migration), a
per-step `CoupledState::LU` would be built from `M + diag(d)` and reused for
both the ideal HVAC solve and the ZOH step.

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
             + Σ_col scale·B_eff[zone, col]·u[col]
coupled_w  = Σ_{(idx,d,f) at zone} scale·(f − d·(T_z^n + T_z^{n+1}))
residual   = stored_w − (u[zone] + exchange_w + coupled_w)
```

`exchange_w` reads the active model variant's precomputed row
(`scale·(A_d − I)[zone, :]` and the driving-temperature `B_eff` columns),
so a scheduled forced-flow step closes against the variant whose
conductance the step folded into the continuous matrices. `coupled_w`
sums the operator's own semi-implicit coupling entries at the zone node
(airflow, linearised exterior LWR, eliminated-skin damping, and per-step TARP
convection correction), which is exact for every coupling type and carries the
multi-node
`C_zone·B_eff[zone, input]/dt` factor, so it neither double-counts the
folded forced conductance nor re-introduces the pre-step-temperature
error. Airflow-isolated zones close to machine precision
(`|residual| ≤ 1e-8 W`).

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
schedule fraction, the runtime open-fraction override, the recovery
efficiencies, the constant ventilation flow, and the per-zone
temperature/humidity/volume snapshot. While an override is active its
fraction replaces the schedule in the key, so schedule transitions hit but
override transitions miss. An unchanged prepare-to-integrate step reuses the
prepare solve; any interlock or relevant schedule flip misses the cache and
re-solves.

### Ideal HVAC Capacity

For zones configured with ideal HVAC, the solver back-calculates the input
power needed to hold the setpoint after one ZOH step. Three paths based on
the `CoupledState` cached from the previous step:

- **Identity-coupled** (infiltration active, M = I): `solve_for_scalar_input_identity_coupled()`
  uses the O(n) closed-form diagonal solve `x[i] = b[i] / (1 + d_i)`.
- **LU-coupled** (infiltration active, non-identity M): `solve_for_scalar_input_coupled()`
  uses the per-step M_coupled LU factorization — reserved for future CN migration.
- **Uncoupled** (no infiltration): `solve_for_output_input()` uses the base M LU
  (trivially identity for ZOH).

All three paths solve a single linear equation for the HVAC input index that
drives the zone output to the setpoint.

`solve_ideal_capacity()` is called by equipment *before* `resolve()` builds the
current-step inputs, using `last_u`, `last_coupling`, and `last_coupled_lu`
(previous timestep). The estimate is therefore one-step stale — matching OCHRE
behavior. Zero allocation: the coupled LU was cached at the end of the previous
`resolve()` call.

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
| `residual_ideal_hvac_w` | Signed ResidualIdealHvac category from the indoor-zone accumulator, excluded from physical HVAC delivery |
| `internal_gain_w`      | InternalGain category from thermal accumulator: convective, radiant and short-wave |
| `jacket_loss_w`        | JacketLoss category summed across all zone accumulators |
| `indoor_jacket_loss_w` | JacketLoss category from the indoor-zone accumulator |
| `duct_loss_w`          | DuctLoss category summed across all zone accumulators |
| `infiltration_by_zone` | Per-zone infiltration sensible at `T_z^{n+1}` |
| `interior_lwr_by_zone` | Per-zone interior LWR from accumulation       |

Accessible via `solver.component_gains()`.

---

## Source Files

| File | Purpose |
|------|---------|
| `hares-envelope/src/thermal_solver/mod.rs` | ThermalSolver struct, DomainSolver impl, `build_input_vector()` |
| `hares-envelope/src/thermal_solver/config.rs` | Config types, EnvelopeComponentGains, wiring |
| `hares-envelope/src/thermal_solver/stepping.rs` | resolve_internal(), semi-implicit ZOH step |
| `hares-envelope/src/thermal_solver/ports.rs` | Port convective, radiant, and shortwave input passes |
| `hares-envelope/src/thermal_solver/longwave.rs` | Exterior iterative + interior LWR application |
| `hares-envelope/src/thermal_solver/solar.rs` | Window SHGC + IAM, opaque solar |
| `hares-envelope/src/thermal_solver/infiltration.rs` | InfiltrationCoupling computation |
| `hares-envelope/src/thermal_solver/initialization.rs` | Steady-state init from outdoor conditions |
| `hares-envelope/src/boundary_rc.rs` | Building geometry → RC network |
| `hares-envelope/src/rc_network.rs` | Kirchhoff A_c/B_ext matrix assembly |
| `hares-envelope/src/state_space.rs` | ZOH discretization, implicit coupling, matrix_exp, stepping |
| `hares-envelope/src/longwave_radiation.rs` | 4-component exterior LWR, interior linearized |
| `hares-physics/src/infiltration.rs` | ASHRAE wind-stack, ELA, ACH, natural vent |
| `hares-physics/src/solar.rs` | EnergyPlus glazing curves, Perez tilted irradiance |
| `hares-physics/src/air_properties.rs` | Dry air density (ASHRAE HOF 2021) |
