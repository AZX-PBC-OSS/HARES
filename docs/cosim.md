# The co-simulation contract

HARES's coupling surface for grid co-simulation: the HELICS value
federates (`python/hares/helics/`), the direct Python surface
(`hares.Dwelling`, `hares.SteppableFleet`), and the boundary rules both
paths share. This document is the contract the federate sources
implement; where the code and this document disagree, the code is the
defect and one of them changes.

## The time base and the stepping semantics

- **The time base is the dwelling's own local standard time** (naive
  wall-clock at the site's fixed UTC offset; daylight saving shifts
  schedules, not the weather or the clock). A federate's timesteps are
  the dwelling's configured run: `start_time + n * period`.
- **The period** is the dwelling's `time_res` (fixed for the run). The
  federate infers it from the first two timesteps and warns while doing
  so; a caller can pin it by configuring the run and reading the warning
  once. The floor is 1 s: no sub-second coupling is offered, and no
  event-driven re-stepping exists. The coupling is **fixed-cadence**:
  every federate steps on the same period, and a slower federate's
  intermediate grants publish without stepping (below).
- **The step's semantics:** a timestep's state is the state *before* the
  step advances it. The federate requests the step's *exit* time
  (`(n+1) * period`): a federate is already at time 0 immediately after
  entering execution mode, and HELICS never re-grants a time at or
  before the federate's current time, so requesting the entry time would
  silently shift every subsequent request one period late.
- **Intermediate grants (publish-without-step):** when HELICS grants a
  time *before* the requested exit time, the federate publishes its
  current state and requests the exit time again. The published values
  at an intermediate grant are the LAST COMPLETED STEP's values - the
  stale-value semantics: a subscriber reading between steps sees the
  last stepped state, never a partial step.
- **Drift:** the federate accumulates the absolute difference between
  requested and granted times; a cumulative-drift tolerance can be set
  (`max_time_drift_tolerance_s`), and exceeding it raises rather than
  silently skewing the federation.
- **Completion:** a federate with no further steps signals completion
  with `request_time(HELICS_TIME_MAXTIME)` so the broker can coordinate
  shutdown without every peer stalling through the disconnect timeout.
  The requests feeding the termination sentinel are horizon-bounded:
  every stepping request is a step's exit time (the run's horizon bounds
  them at seconds to days), and the only request above the horizon is the
  completion handshake's exact `HELICS_TIME_MAXTIME`. HELICS 3.7.0 clamps
  every grant at or above its termination-time threshold
  (`HELICS_TIME_MAXTIME / 2`) up to `HELICS_TIME_MAXTIME`, so a bare
  large request inside that clamping window would have a legitimate
  grant returned as the termination sentinel; the federates never make
  one.

## External weather ticks

Through the direct Python surface, a co-simulator can drive a dwelling or
fleet without a weather file by building it from `ExternalWeatherConfig`
(`SiteLocation`, `AnnualClimateSummary`,
and an optional assembly-only `initial_weather` tick) or a `ParsedWeather`
handle from `ParsedWeather.from_external(config)`. Every step then supplies a
fresh `WeatherTick`, or a fleet supplies a broadcast `WeatherTick`, per-premise
`WeatherTick` values, or a `WeatherBatch` whose channels are copied allocation-free
per step. External weather
supports disabled warm-up only; `Fleet.simulate` and `resample_weather` refuse
it fail-closed.

- **Exact UTC epoch, no DST skew:** `Dwelling.current_timestamp_unix_s()`,
  `SteppableFleet.current_timestamp_unix_s(index)` and
  `SteppableFleet.aligned_current_timestamp_unix_s()` report the exact UTC epoch
  second of the current step start, independent of the civil daylight-saving
  display offset. A tick's scalar `timestamp_unix_s` must equal its premise's
  current UTC epoch; `bool` timestamps are rejected with `TypeError`.
- **Authoritative fields:** the seven required fields are the UTC timestamp,
  dry bulb, RH, GHI, DNI, DHI, and wind speed; the four optional fields are
  pressure, dew point, sky temperature, and opaque sky cover (tenths, `0..=10`;
omitted means clear sky (`0`)). Supplied `dew_point_c` is the
  authoritative moisture input (humidity ratio derives from it, it is
  preserved verbatim, and observed RH is not reconciled); omitted pressure,
  dew point, and sky temperature derive from the site ISA pressure, RH, and
  configured sky model. Validation is fail-closed against the weather
  parsers' bounds. Exact file-row parity requires the row's dew point plus the
  effective pressure and sky temperature where applicable; non-tick channels
  remain external climate models.
- **One-shot and atomic:** there is no sticky setter; each tick drives only the
  step it is passed to. An external-weather premise requires a tick every step,
  while a file-backed premise treats a tick as a one-step override and reverts
  to the file on the next step. Every accepted tick records the external-input
  replay blocker. `SteppableFleet` validates per-premise length, every supplied
  tick's bounds, missing ticks for active external premises, and exact UTC
  epoch equality across every active premise before any dwelling, clock,
  output buffer, voltage, or action mutates; one invalid tick rejects the whole
  call atomically without latching `terminal_error`, and a retry succeeds.
  Mixed-offset fleets require per-premise ticks; a broadcast tick at different
  active UTC instants fails closed.
- **`WeatherBatch` transfers with the GIL held:** one scalar UTC epoch plus
  aligned C-contiguous `float64` channels of shape `[N]`. The batch validates
  channel dtypes, shapes, alignment, internal overlap, and physical bounds (and
  in `step_into_buffers` overlap against output, voltage, and action buffers)
  before copying current values into a reusable Rust `Vec<WeatherTick>`
  scratch while the GIL is held; no raw buffer pointer is dereferenced with
  the GIL released. Each batch is bound to its one scalar UTC epoch, so a
  successive step needs a fresh batch carrying that step's epoch; the same
  backing arrays may be reused or mutated to build it, while same-object
  mutation is for a same-epoch retry or restore.
- **Continuity:** a checkpoint or fleet snapshot taken after a tick-driven step
  records the committed historical tick (`last_external_weather`,
  `CHECKPOINT_VERSION` 43) so restore rebuilds the prior environment bitwise,
  yet the next external step still requires a fresh tick; `restore_building_state`
  resets to the step-0 baseline and clears it. Counterfactual snapshot/restore
  reproduces the subsequent trajectory bitwise with fresh ticks or file-backed
  overrides.

## Checkpoint and restore across a time barrier

Both federates expose a byte-oriented checkpoint surface for capturing state
at a HELICS step barrier and restoring it into a fresh federate process:

- `save_checkpoint() -> bytes` captures the wrapped federate's full resume
  state. For a dwelling it returns a versioned HELICS envelope carrying both
  the model checkpoint (`Dwelling.save_checkpoint()`) and its runtime sidecar
  (`Dwelling.save_runtime_state()`). The model checkpoint carries the thermal
  solver state (including the ground-coupled slab and foundation surfaces),
  equipment timers and thermostat timestamps, humidity/fluid/electrical state,
  RNG streams, reports and the model clock; the runtime sidecar carries the
  external inputs and between-steps views a fresh process cannot reconstruct:
  grid voltage and frequency overrides, the stored price signal, queued
  controls, interest history and warn-once state. For a fleet it returns the
  `HARESFS\0` snapshot frame (`SteppableFleet.snapshot_state()`), which
  already frames each dwelling's checkpoint beside its runtime sidecar and the
  fleet clock. Both forms survive a process boundary.
- `restore_checkpoint(state: bytes) -> None` restores that full state into an
  orchestrator over a fresh model built from the same inputs and equipment
  roster. The restoring model's reports must use memory destinations. For a
  dwelling the restore adopts the sidecar's external inputs and views (the
  model's standalone `load_state` deliberately keeps the restoring run's own
  sidecar), so a publisher that emits only on change does not lose its last
  grid voltage, frequency or price across the barrier. The prior-segment
  `Dwelling.restore_building_state` contract is not a resume contract: it
  keeps live equipment state and resets the clock to step 0, so it cannot
  reproduce a continuous trajectory.
- `run(on_step_boundary=...)` accepts an optional callback invoked at every
  completed step boundary after the model stepped and its results were
  published, receiving the absolute 1-based completed step index. A caller
  saves its checkpoint inside this callback; intermediate grants that publish
  without stepping do not invoke it. The callback does not suspend `run()`:
  after it returns, the current process continues. Coordinating a live pause,
  peer federates, and process replacement remains the caller's responsibility.
- A restored federate re-anchors its HELICS time base to the checkpoint's
  step: when steps remain, its first time request is the uninterrupted run's
  next step exit time, not one period from zero. Given the same subsequent
  subscription inputs, resuming reproduces the uninterrupted run's trajectory
  and publications across the barrier. A restore at the final step has no
  further step requests; completion still uses `HELICS_TIME_MAXTIME`.

```python
checkpoint: dict[str, bytes] = {}
continuous = HELICSDwelling(dwelling, fed_name="house_1")
continuous.register_publications()


def save_at_barrier(step_index: int) -> None:
    if step_index == BARRIER_STEP:
        checkpoint["state"] = continuous.save_checkpoint()


# Uninterrupted run: capture the checkpoint at the barrier while continuing.
continuous.run(on_step_boundary=save_at_barrier)

# Fresh federate over an identical fresh dwelling/fleet.
resumed = HELICSDwelling(fresh_dwelling, fed_name="house_1")
resumed.register_publications()
resumed.restore_checkpoint(checkpoint["state"])
resumed.run()
```

## The boundary's variables and their units

Publications (per dwelling; the fleet federate prefixes
`dwelling_{index}/` and adds fleet aggregates):

| Topic | Unit | Meaning |
|---|---|---|
| `total_power_w` | W | The premise balance: the net active power at the meter (import positive, export negative), the aggregate of the premise's own equipment. During an island this is the island's internal imbalance - it is a premise quantity, not a grid quantity. |
| `grid_interchange_w` | W | The grid interchange: the net active power crossing the service connection. Exactly 0.0 whenever the utility is out (the breaker is open); the meter's net flow otherwise. A feeder federate's demand channel reads THIS topic, never `total_power_w`. |
| `reactive_power_var` | var | The premise's net reactive power. |
| `islanded` | flag (0.0/1.0) | 1.0 when the utility is out and an on-site source holds the bus energized. |
| `bus_voltage_pu` | pu | The bus voltage the premise's equipment sees: the utility voltage when up, the island-formed bus voltage during an outage with an island source, 0.0 on a de-energized bus. |
| `island_unserved_w` | W | The island's internal imbalance, load side: the load the island sources failed to cover. 0.0 when not islanded. |
| `island_excess_w` | W | The island's internal imbalance, generation side: the surplus the island could not absorb. 0.0 when not islanded. |
| `zone_{i}/temp_air_c` | degC | Zone air temperature. |
| `equipment_{i}/power_w`, `/soc_pct`, `/operating_mode` | W, pct, enum | Per-equipment power, state of charge (0-100), operating-mode code. Equipment whose core output carries no SOC state publishes 0.0 for `soc_pct` ("no SOC state", not "empty"). |
| `pv_generation_w` | W | PV generation magnitude (positive W). |

The fleet federate's aggregates (its own topics, beside the
`dwelling_{index}/` prefixed per-dwelling ones):

| Topic | Unit | Meaning |
|---|---|---|
| `aggregate_power_w` | W | The sum of the per-dwelling premise balances. A premise quantity, not a grid quantity: during an outage this is the islands' internal imbalance, so a feeder federate's demand channel reads `aggregate_grid_interchange_w`, never this topic. |
| `aggregate_grid_interchange_w` | W | The sum of the per-dwelling grid interchanges: exactly 0.0 when every dwelling is islanded (a sum of the per-breaker zeros). The fleet's demand channel. |
| `aggregate_reactive_var` | var | The sum of the per-dwelling reactive powers. |
| `aggregate_zone_temp_c` | degC | The mean zone air temperature across the fleet. |
| `aggregate_soc_pct` | pct | The mean equipment state of charge across the fleet. Every equipment contributes and a non-storage equipment's SOC reads 0.0, so the mean is diluted by the non-storage roster (one battery at 50 percent beside nine non-storage units publishes 5, not 50). |

Subscriptions:

| Topic | Unit | Meaning |
|---|---|---|
| `grid/voltage` | pu | The utility service voltage. Exactly 0.0 signals a utility outage; otherwise a finite value in [0.5, 1.5] pu. |
| `grid/frequency` | Hz | The grid frequency. A finite value in [40, 80] Hz. |
| `grid/price` | currency/kWh | The real-time import electricity price. A finite value; a negative price is a real scenario and is applied with a warning. |
| `grid/export_price` | currency/kWh | The export (sell-back) electricity price, the field the EV's V2G and price logic reads. A finite value; the same negative-price rule. |
| `grid/ghg_intensity` | kg CO₂e/kWh | The grid's carbon intensity, copied into the dwelling's environment view every step. A finite value; the same negative-price rule. |

An update on ONE price topic applies that field only: the other fields'
last values are preserved, never cleared (the price channels are
per-field sets over the dwelling's stored signal). The applied price
also wins over an attached tariff evaluator's feed for the step it was
applied on; the tariff's signal resumes on the next step with no
applied price (docs/PHYSICS_DECISIONS.md, the price pipeline's
precedence).

## The boundary contract (one behavior, both federates)

Both federates (the single-dwelling federate and the fleet federate)
enforce the SAME rules at the HELICS boundary:

- **Validate once, apply only in-band, count every violation.** An
  out-of-band value is warned, counted in the per-run
  `HELICSDiagnostics` row (`helics_range_violations_total`), and NEVER
  applied: the dwelling keeps its last valid value. This is true for the
  voltage (both federates), the frequency (both federates) and the
  non-finite prices.
- **A negative price warns, counts, and is still applied**: a negative
  tariff is a real scenario; the warning is the diagnostic. Both
  federates do exactly this.
- The per-run diagnostic row carries the per-timestep validity flags
  (`helics_voltage_valid`, `helics_frequency_valid`,
  `helics_price_valid`), the clamped-control count, the stale-subscription
  count and the update mask.

## The island's semantics

- `Dwelling.set_grid_voltage(0.0)` (the `grid/voltage` topic's 0.0) is
  the utility-outage signal and the only way an outage enters the
  engine.
- On an outage the dwelling resolves bus energization each step from the
  equipment state (a battery with usable charge, a generator, a
  discharging V2G/V2L EV): an available source islands the home and
  holds the bus at nominal (1.0 pu); no source means a de-energized bus
  and every load force-offs at the control level. Island formation
  takes effect with a one-step lag: the formation condition reads the
  previous step's outage and the source availability (both
  end-of-previous-step state) beside the step's own utility voltage, so
  an outage's first step is a dead-bus step and the island forms on the
  step after. A formed island collapses one step after its source dies;
  the utility's restoration collapses it on the restoration step itself
  (docs/outage-behavior.md).
- The islanding model is intentionally minimal: the island source
  regulates the bus at nominal; no island power-balance, droop or
  frequency physics is modeled.
- **The interchange is zero at the breaker.** From island formation the
  published `grid_interchange_w` reads exactly 0.0: the service
  connection carries no power. The island's internal imbalance
  (unserved load, unabsorbable surplus) surfaces as the island's
  internal response - `island_unserved_w` / `island_excess_w` and the
  premise balance `total_power_w` - never as a phantom grid load a
  feeder federate would read as demand.
- Restoration (a non-zero in-band voltage after an outage) collapses the
  island; the interchange is the meter's net flow again.

## The federates' obligations

- Register every publication and subscription before entering execution
  mode; after entering, verify the registration completeness against the
  caller's required-key sets and the HELICS-reported counts, and log an
  error naming every missing key.
- Publish every step and at every intermediate grant; subscribe and read
  every declared topic each step (`is_updated()` exactly once per
  subscription per step so the stale tracking and the application agree).
- Track stale subscriptions: a subscription silent for
  `STALE_SUBSCRIPTION_THRESHOLD` consecutive steps warns (once, at the
  threshold) and the count rides the diagnostics row.
- The fleet federate applies fleet-wide signals to every dwelling and
  exposes per-dwelling topics mirroring the per-dwelling voltage
  pattern; its boundary behavior is the single-dwelling federate's
  exactly (the section above).
- Timeouts: every blocking HELICS call runs under a wall-clock timeout
  (`connect_timeout_s`, `grant_timeout_s`); a timeout tears the federate
  down non-blocking and raises. `finalize()` is idempotent.
