# Input Vector (`u`) Anatomy

The state-space step is `x_next = A_d·x + B_d·u` plus full-column Woodbury
couplings. `u` is assembled fresh every timestep in
`thermal_solver/mod.rs::build_input_vector`; its column layout is fixed at
construction in `hares-core::dwelling::solver_builder`:

```
[ 0 .. n_ext )                        environmental driving inputs
                                      (ground-node temps…, outdoor air temp)
[ n_ext .. +n_ext_surface_inputs )    one column per outdoor boundary with
                                      RC layers, plus each non-same-zone
                                      inter-zone boundary in ScriptF mode and
                                      each indoor-to-indoor partition in
                                      StarMesh mode (outer_wiring),
                                      gain 1/C_outer_node
[ ... .. +n_int_surface_inputs )      StarMesh: one column per indoor-interior
                                      boundary with RC layers, conditioned or
                                      floating unconditioned.
                                      ScriptF: every enclosed-zone interior
                                      boundary with RC layers (inner_wiring),
                                      gain 1/C_inner_node
[ zone_input_offset .. +n_zones )     per-zone sensible heat: HVAC/ports,
                                      window solar air share and sky-LWR
                                      correction, opaque exterior-skin share,
                                      interior-LWR air residual, gain
                                      1/C_zone_air
```

Writers per column class (all in `thermal_solver/`):

| Columns | Writer | Contents |
|---|---|---|
| environmental | `apply_outdoor_inputs` | driving temperatures (outdoor, and each ground driver's legacy Kusuda depth temperature or coupled 2D Kiva interface temperature) |
| ext-surface | Outdoor columns: `apply_exterior_solar_inputs` (rad_frac==0 surfaces), `apply_exterior_longwave_inputs_iterative` (rad_frac>0 surfaces: `(solar+q_lwr+DeltaQ_conv)*rad_frac`; rad_frac==0 surfaces: explicit `DeltaQ_conv`). Inter-zone columns: solar distribution, interior LWR, and radiant port distribution | Outdoor skin fluxes, or adjacent-zone interior flux splits via `radiation_frac`; see `docs/physics/exterior-surface-balance.md` |
| int-surface | solar distribution deposits (`solar.rs`), interior LWR (ScriptF mode), radiant port distribution | interior flux splits via `radiation_frac` |
| zone sensible | port accumulators (convective, radiant, shortwave), window solar air share, window sky-LWR correction, opaque iterative skin share, interior-LWR air residual, no-node boundary fallbacks | direct zone-air watts |

**Sharing rule:** a column belongs to a *node*, not a surface. Multiple
surfaces injecting into the same node legitimately share its column —
injections are additive (`u[col] += q`), so the sum is the correct total
flux into that node. Surfaces without RC layers (windows, fallback-R
boundaries) have no dedicated column and share the zone sensible column.
`ThermalSolverConfig::validate` checks the structure at construction;
duplicate *dedicated* columns are the hard-error class (double
registration), shared zone columns are legal.

**Do not measure fluxes by differencing `u.iter().sum()`.** That pattern
(four full-vector sums per step, removed 2026-09-11) could not see
coupling-routed fluxes and produced misattributed diagnostics. Every
`apply_*` function returns the exact watts it injected; use the return
values.

**State-dependent thermal couplings bypass `u` but inject through their
typed input column.** Infiltration, mechanical and natural ventilation, the
scheduled-ventilation residual, and the linearized exterior LWR branch
(rad_frac==0) travel as `ColumnCoupling` records through the full-column
Woodbury operator rather than through the `u` vector; each record carries its
`input_col` and the coupled step injects `q_k` through that column of `B_d`
(`x_next = x_raw + sum_k q_k B_d[:, input_col_k]`). Doorway mixing similarly
bypasses `u`: its step-start frozen sensible conductance is solved through the
`E x E` doorway operator composed with the active fixed coupling operator and
injects equal-and-opposite heat into the two zones' sensible columns
(`doorway.rs`, `interzone_mixing.rs`). Nonempty experimental per-step TARP
records in `diag_coupling_buf` select the combined legacy diagonal operator
for all state-dependent couplings (infiltration, mechanical and natural
ventilation, scheduled residuals, and `rad_frac == 0` exterior LWR), not only
convection. See `stepping.rs::build_coupling` and
`state_space.rs::finish_column_coupled_step_into`.
