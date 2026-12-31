# Envelope / Thermal Physics

  ┌────────────────────────────────────────┬───────┬─────────┬──────────────────────────────────────────────────────────────────────────────────────────────────────────┐
  │               Phenomenon               │ OCHRE │  HARES  │                                                  Notes                                                   │
  ├────────────────────────────────────────┼───────┼─────────┼──────────────────────────────────────────────────────────────────────────────────────────────────────────┤
  │ Solar through windows (transmitted)    │ Yes   │ Yes     │ HARES adds EnergyPlus IAM + Perez anisotropic diffuse model                                              │
  ├────────────────────────────────────────┼───────┼─────────┼──────────────────────────────────────────────────────────────────────────────────────────────────────────┤
  │ Solar on opaque surfaces (absorbed)    │ Yes   │ Yes     │ Both use absorptance × POA; HARES has iterative exterior surface temp                                    │
  ├────────────────────────────────────────┼───────┼─────────┼──────────────────────────────────────────────────────────────────────────────────────────────────────────┤
  │ Exterior longwave radiation (sky)      │ Yes   │ Yes     │ HARES uses EnergyPlus sky view factor formula                                                            │
  ├────────────────────────────────────────┼───────┼─────────┼──────────────────────────────────────────────────────────────────────────────────────────────────────────┤
  │ Interior longwave radiation (surfaces) │ Yes   │ Yes     │ HARES adds exact-T^4 correction/Jacobian row factors over the baked linearised state-space mode          │
  ├────────────────────────────────────────┼───────┼─────────┼──────────────────────────────────────────────────────────────────────────────────────────────────────────┤
  │ Wall/roof conduction (RC network)      │ Yes   │ Yes     │ Both use multi-layer RC; HARES supports up to 12 layers                                                  │
  ├────────────────────────────────────────┼───────┼─────────┼──────────────────────────────────────────────────────────────────────────────────────────────────────────┤
  │ Interior thermal mass (furniture)      │ Yes   │ Yes     │ Both use 7.0× air capacitance multiplier                                                                 │
  ├────────────────────────────────────────┼───────┼─────────┼──────────────────────────────────────────────────────────────────────────────────────────────────────────┤
  │ Ground coupling (slab/foundation)      │ Yes   │ Yes     │ Separate ground node with EPW ground temps                                                               │
  ├────────────────────────────────────────┼───────┼─────────┼──────────────────────────────────────────────────────────────────────────────────────────────────────────┤
  │ Infiltration (stack + wind)            │ Yes   │ Yes     │ Both have ASHRAE WindStack + ELA methods                                                                 │
  ├────────────────────────────────────────┼───────┼─────────┼──────────────────────────────────────────────────────────────────────────────────────────────────────────┤
  │ Natural ventilation (open windows)     │ Yes   │ Yes     │ Same stack/wind model with humidity gating                                                               │
  ├────────────────────────────────────────┼───────┼─────────┼──────────────────────────────────────────────────────────────────────────────────────────────────────────┤
  │ Forced ventilation (ERV/HRV)           │ Yes   │ Yes     │ Both model sensible + latent recovery efficiency                                                         │
  ├────────────────────────────────────────┼───────┼─────────┼──────────────────────────────────────────────────────────────────────────────────────────────────────────┤
  │ Attic zone                             │ Yes   │ Yes     │ Radiant barrier support in both                                                                          │
  ├────────────────────────────────────────┼───────┼─────────┼──────────────────────────────────────────────────────────────────────────────────────────────────────────┤
  │ Garage zone                            │ Yes   │ Yes     │ Separate unconditioned zone                                                                              │
  ├────────────────────────────────────────┼───────┼─────────┼──────────────────────────────────────────────────────────────────────────────────────────────────────────┤
  │ Adjacent space heat transfer           │ Yes   │ Yes     │ Inter-zone boundaries carry combined convection and longwave to the adjacent enclosed zone's star node   │
  └────────────────────────────────────────┴───────┴─────────┴──────────────────────────────────────────────────────────────────────────────────────────────────────────┘

  Internal Gains

  ┌──────────────────────────────────┬───────┬─────────┬────────────────────────────────────────────────────────────────────┐
  │            Phenomenon            │ OCHRE │  HARES  │                               Notes                                │
  ├──────────────────────────────────┼───────┼─────────┼────────────────────────────────────────────────────────────────────┤
  │ Occupancy (sensible + latent)    │ Yes   │ Yes     │ 75 W sensible / 55 W latent per occupant                           │
  ├──────────────────────────────────┼───────┼─────────┼────────────────────────────────────────────────────────────────────┤
  │ Lighting                         │ Yes   │ Yes     │ Schedule-driven; no daylight harvesting in either                  │
  ├──────────────────────────────────┼───────┼─────────┼────────────────────────────────────────────────────────────────────┤
  │ Plug loads / MELs                │ Yes   │ Yes     │ HARES adds ZIP voltage model                                       │
  ├──────────────────────────────────┼───────┼─────────┼────────────────────────────────────────────────────────────────────┤
  │ Cooking                          │ Yes   │ Partial │ Bundled in event loads, not separately characterized               │
  ├──────────────────────────────────┼───────┼─────────┼────────────────────────────────────────────────────────────────────┤
  │ Wet appliances (washer/dryer/DW) │ Yes   │ Partial │ Modeled as event loads with configurable sensible/latent fractions │
  └──────────────────────────────────┴───────┴─────────┴────────────────────────────────────────────────────────────────────┘

  Equipment Waste Heat to Zone

  ┌──────────────────────────┬────────────┬───────┬──────────────────────────────────────────────────────────┐
  │        Phenomenon        │   OCHRE    │ HARES │                          Notes                           │
  ├──────────────────────────┼────────────┼───────┼──────────────────────────────────────────────────────────┤
  │ Water heater skin losses │ Yes        │ Yes   │ Stratified tank model with per-node UA                   │
  ├──────────────────────────┼────────────┼───────┼──────────────────────────────────────────────────────────┤
  │ Generator waste heat     │ Stubbed    │ Yes   │ HARES exceeds: full CHP with fluid loop                 │
  ├──────────────────────────┼────────────┼───────┼──────────────────────────────────────────────────────────┤
  │ Battery waste heat       │ Simplified │ Yes   │ HARES exceeds: OCV electrochemical + thermal mass model │
  ├──────────────────────────┼────────────┼───────┼──────────────────────────────────────────────────────────┤
  │ EV charger losses        │ Yes        │ Yes   │ AC-DC conversion loss to zone                            │
  └──────────────────────────┴────────────┴───────┴──────────────────────────────────────────────────────────┘

  HVAC Equipment

  ┌──────────────────────────┬─────────┬───────┬────────────────────────────────────────────────────────────────────────────┐
  │        Phenomenon        │  OCHRE  │ HARES │                                   Notes                                    │
  ├──────────────────────────┼─────────┼───────┼────────────────────────────────────────────────────────────────────────────┤
  │ Furnace (gas + electric) │ Yes     │ Yes   │ AFUE curves, flue loss                                                     │
  ├──────────────────────────┼─────────┼───────┼────────────────────────────────────────────────────────────────────────────┤
  │ Heat pump heating        │ Yes     │ Yes   │ HARES adds OnDemand + Timed defrost with ReverseCycle/Resistive strategies │
  ├──────────────────────────┼─────────┼───────┼────────────────────────────────────────────────────────────────────────────┤
  │ Baseboard (electric)     │ Yes     │ Yes   │ Direct zone delivery, no duct losses                                       │
  ├──────────────────────────┼─────────┼───────┼────────────────────────────────────────────────────────────────────────────┤
  │ Boiler (gas + electric)  │ Stubbed │ Yes   │ HARES exceeds: condensing efficiency curve                                │
  ├──────────────────────────┼─────────┼───────┼────────────────────────────────────────────────────────────────────────────┤
  │ Air conditioner          │ Yes     │ Yes   │ Biquadratic EER/SEER curves, SHR                                           │
  ├──────────────────────────┼─────────┼───────┼────────────────────────────────────────────────────────────────────────────┤
  │ Heat pump cooling        │ Yes     │ Yes   │ Shared compressor model                                                    │
  ├──────────────────────────┼─────────┼───────┼────────────────────────────────────────────────────────────────────────────┤
  │ Dehumidifier             │ Yes     │ Yes   │ Latent removal + condenser waste heat to zone                              │
  └──────────────────────────┴─────────┴───────┴────────────────────────────────────────────────────────────────────────────┘

  Humidity

  ┌─────────────────────────────────┬───────┬───────┬──────────────────────────────────────────┐
  │           Phenomenon            │ OCHRE │ HARES │                  Notes                   │
  ├─────────────────────────────────┼───────┼───────┼──────────────────────────────────────────┤
  │ Latent gains from all equipment │ Yes   │ Yes   │ Configurable sensible/latent splits      │
  ├─────────────────────────────────┼───────┼───────┼──────────────────────────────────────────┤
  │ Zone humidity solver            │ Yes   │ Yes   │ Moisture balance → RH via psychrometrics │
  └─────────────────────────────────┴───────┴───────┴──────────────────────────────────────────┘

  Summary

  - 29 of 31 phenomena fully implemented in HARES
  - 2 partial: cooking gains and wet appliances (both bundled in event loads)
  - 0 missing entirely
  - HARES exceeds OCHRE in: generator CHP, boiler condensing, battery thermal modeling, heat pump defrost, interior LWR linearisation, and solar (Perez diffuse + IAM)