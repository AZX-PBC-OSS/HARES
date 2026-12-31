# Exterior Surface Balance — the eliminated skin node

The authoritative derivation for the exterior solar + longwave + convection
coupling.
Code comments point here; if you change the physics, change this document
in the same commit.

## The physical problem

Each opaque exterior surface (wall, roof, floor) exchanges with the
environment through a **skin** — the outer face of the construction:

```
                absorbed solar S = α·A·POA            net LWR q_lwr(T_s)
                        │                                 │
                        ▼                                 ▼
 outdoor air ──[r_film]──● SKIN (T_s) ──[r_outer_half]──● outermost RC node
   T_air                                                T_node
```

- `r_film`: construction-time baseline convection-only exterior film
  resistance per unit area [m²K/W] (TARP/DOE-2; the A-matrix deliberately
  carries **no** h_rad in the film; LWR is handled explicitly, so there is no
  double counting). The live per-step coefficient is `h_live(T_s)` [W/(m²K)].
- `r_outer_half`: half of the outermost material sub-layer resistance per unit
  area [m²K/W].
- `R_f = r_film/A` and `R_h = r_outer_half/A`: the corresponding total
  resistances [K/W].

The skin has no capacitance. Its exact steady balance is:

```
h_live(T_s)·A·(T_s − T_air)  +  (T_s − T_node)/R_h  =  S + q_lwr(T_s)   (1)
```

with `q_lwr = ε·σ·A·[(1−β·F_sky)·T_air⁴ + β·F_sky·T_sky⁴ − T_s⁴]`
(EnergyPlus 4-component exterior longwave model).

## The elimination

The RC network does not materialize the skin node. Define the no-flux
divider temperature

```
t_init = rad_frac·T_node + (1 − rad_frac)·T_air,
rad_frac = R_f / (R_f + R_h)
```

(the exact solution of the baseline form of (1) when
S = q_lwr = DeltaQ_conv = 0). Expanding (1) around `t_init`, every flux Q
injected at the skin satisfies

```
T_s = t_init + Q·R_par,   R_par = (R_f·R_h)/(R_f + R_h)             (2)
Q = S + q_lwr(T_s) + DeltaQ_conv(T_s)
DeltaQ_conv(T_s) = (h_live(T_s)·A − 1/R_f)·(T_air − T_s)
```

The convection delta corrects the baseline film already embedded in the RC
network, so the live coefficient enters without rebuilding that network.

The equivalent per-area **parallel** (Thévenin) resistance is
`r_par = (r_film·r_outer_half)/(r_film + r_outer_half)`, so `R_par = r_par/A`.

And the flux share that reaches the RC node is the current-divider
fraction of Q:

```
Q_into_node = Q · rad_frac                                          (3)
```

(the complement `(1 − rad_frac)·Q` leaves via the film to outdoor air).
With (2) and (3) in the parallel form, the eliminated network algebra is
**exact at every state**, not just steady state: the A-matrix series
conductance `1/(R_f + R_h)` plus the divider injection reproduce the skinned
network identically. Because the solved flux depends on the RC node
temperature, positive damping `H = -d(Q_into_node)/dT_node` above the 0.15
dimensionless feedback-gain threshold is applied through a zero-at-fixed-point
semi-implicit coupling `H·(T_node_old − T_node_new)`. The explicit injection
is unchanged at steady state, while the timestepping linearises that feedback
implicitly so it cannot oscillate on a light outer node at long timesteps.

## The four quantities (do not conflate them)

| Quantity | Face | Meaning |
|---|---|---|
| `opaque_solar_w` | outside | gross absorbed solar `Σα·A·POA` at opaque skins (OCHRE "Ext. Solar Gain") |
| `exterior_lwr_w` | outside | net LWR exchange at opaque skins (OCHRE "Ext. LWR Gain"; typically negative) |
| `opaque_solar_lwr_w` | outside | their sum — a boundary-condition driver, **never** a zone load |
| `wall/floor/roof_heat_gain_w` | inside | net inside-face convection to zone air (E+ "Inside Heat Balance": Interior Convection) |

The zone-air heat balance closes over inside-face and direct-injection
terms only. Summing outside-face quantities into a zone budget was the
earlier reporting defect (~141 MWh/yr phantom gain with physical indoor
temperatures).

## Implementation map

- `hares_envelope::boundary_rc::skin_rad_coupling(r_film, r_beyond, area)`
  → `Option<SkinCoupling { rad_frac, rad_res_k_w }>` — the **single**
  constructor for (2)/(3). `None` when there is no material half-layer.
- Exterior eliminated-skin path (rad_frac > 0):
  `thermal_solver/longwave.rs::apply_exterior_longwave_inputs_iterative` —
  solves (2) in the signed cube-root coordinate `y = cbrt(T_s − T_air)` with a
  deterministic seed from the persisted warm surface temperature, local
  certified Newton attempts (with a second refinement when the first tolerance
  bracket misses), and an allocation-free safeguarded Newton fallback. Exact
  input caching only skips recomputation when all environment, RC node
  temperature, and warm-start bits repeat and cannot change the certified
  result, so checkpoint restore is bitwise. The certified bracket closes within
  `1e-10 K`; unbracketable, non-finite, or unconverged solves fail closed with
  surface context. The live solar + LWR + convection share (3) enters the outer
  RC node without an A-matrix rebuild.
- Exterior direct-node path (rad_frac == 0, no half-layer): same file,
  exact T⁴ factorization `q_lw ≡ h_rad·(T_eff − T_surf)` routed through
  the full-column Woodbury coupling (`build_coupling`), unconditionally stable,
  plus the explicit live convection delta
  `(h_live·A − G_base)·(T_air − T_node)` in `u`. The coupling carries only
  positive radiative damping.
- Interior ScriptF path: same file, `apply_interior_longwave_inputs` —
  same skin algebra against the zone air node.
- Production wiring: `hares-core::dwelling::solver_builder` consumes
  `skin_rad_coupling` for exterior, interior-opaque, and window-interior
  skins.

## Fenestration exterior skin

Outdoor window and skylight boundaries use the same outside-face physics with
a fixed zone-side resistance `r_in_plus_glass = 1/U - Ro,w` (the Step-1
interior film plus glass) and the live combined exterior film
`h_out_live = h_conv(T_so) + h_rad_live(T_so)`:

```
T_so = T_air + (T_zone - T_air) / (1 + r_in_plus_glass * h_out_live)
```

The balance is solved by bracketed safeguarded Newton in
`y = cbrt(T_so - T_air)` to a certified `<= 1e-13 K` temperature bracket,
memoized on the exact `(t_air, wind_speed, wind_dir, t_zone)` bits (sky
temperature does not enter the skin solve; live sky forcing is evaluated
separately from `t_sky`), and uses the same DOE-2 convection correlation and
exact linearised longwave conductance as the opaque skin. Both the live
radiative term and the outdoor site-average baseline use the programmatically
supplied Boundary emittance, defaulting to the 0.84 glass value when absent;
HPXML and synthetic windows currently always leave it unset and take that
default. The site-average combined film is the RC baseline; the live
conductance residual `(U_live - U_base) * A` enters the full-column Woodbury
coupling on
the window zone column, the sky correction scales by `U_live / h_out_live`,
and the per-step diagnostic adds only the residual owned by its configured
`surface_id`. The full `window_heat_gain_w` also includes the dynamic ISO
15099 interior convection and exact-T^4 interior longwave corrections at the
committed glass and zone temperatures.
Design-day sizing keeps the site-average
baseline `u_base` because the sizing API takes no design-day wind speed.

The experimental ScriptF interior split uses that same assembled boundary
series: the Step-1 interior film divided by glass plus interior film plus the
baseline exterior film, rather than the rated `1/U`. The shared
`skin_rad_coupling` helper supplies both `radiation_frac` and the exact
parallel `rad_res_k_w`.

## Deliberate divergences from OCHRE

See `docs/alignment/DIVERGENCES.md` (D-001). OCHRE uses the bare total film
resistance `R_f` for `R_par` with the parallel form commented out in its own
source (Envelope.py, "assumes res_material >> res_film"). The bare form
over-drives the skin by `Q·R_f²/(R_f + R_h)` whenever the outer layer
conducts comparably to the film (wood siding, stucco, metal — the ASHRAE
140 case 600 wall is exactly this regime). Measured delta of the fix:
600 cooling 5946→6071 kWh (toward band), 600FF peak +0.41 K.

## Pinning tests

- `thermal_solver/longwave.rs::tests::iterative_skin_solve_closes_live_balance_and_ignores_warm_start`
  - live-balance closure and warm-start independence.
- `thermal_solver/longwave.rs::tests::unchanged_weather_checkpoint_restore_matches_the_continuous_skin_cache`
  - fresh-process checkpoint restore matches the continuous trajectory bitwise.
- `thermal_solver/longwave.rs::tests::iterative_skin_temperature_satisfies_exact_skin_balance`
  - independent exact-balance comparison across film/layer resistance ratios.
- `tests/exterior_skin_balance.rs` — end-to-end steady state through the
  assembled RC network, conducting and insulated regimes, ratio sweep, wind
  speed and direction sensitivity, zero-delta crossover, extreme transients,
  window live-wind response and conduction diagnostics, and fail-closed
  errors.
- `thermal_solver/longwave.rs` window tests: live sky scaling, Woodbury
  conductance residual, baseline guard fallback, memoized checkpoint restore
  bit identity, and surface-owned diagnostic residuals.
- `dwelling/envelope_lut.rs::tests::outdoor_window_site_baseline_film_uses_programmatic_boundary_emittance`
  - programmatic Boundary contract: exact default and supplied-emittance
    site-baseline films.
- `dwelling/solver_builder.rs::tests::high_u_window_lwr_split_matches_assembled_resistance`
  - assembled-series fraction and, under `experimental-scriptf`, exact
  parallel resistance.
- `skin_rad_coupling_uses_parallel_resistance` — formula + identity
  `rad_res == rad_frac·r_outer_half/A` + routing edge cases.
- Certified bracket and residual diagnostics in the safeguarded-Newton solve,
  plus prepare/integrate cache equivalence and checkpoint-restore controls.
