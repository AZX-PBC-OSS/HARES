#   Thermal Loss & Cooling Phenomena: OCHRE vs HARES

  Envelope Conduction

  +---------------------------------+---------------------------------------------+---------------------------------------------------------+
  |           Phenomenon            |                    OCHRE                    |                          HARES                          |
  +---------------------------------+---------------------------------------------+---------------------------------------------------------+
  | RC network (walls/roof/floor)   | Yes - state-space model                     | Yes - state-space model                                 |
  +---------------------------------+---------------------------------------------+---------------------------------------------------------+
  | Multi-layer material properties | Yes                                         | Yes                                                     |
  +---------------------------------+---------------------------------------------+---------------------------------------------------------+
  | Exterior film resistance        | Frozen at init (annual avg wind, r_f=1.67)  | Live per-step terrain/height DOE-2 MoWITT/TARP + r_f    |
  +---------------------------------+---------------------------------------------+---------------------------------------------------------+
  | Interior film resistance        | Frozen at init (tilt-dependent TARP)        | Static ASHRAE Simple + live two-sided StarMesh TARP     |
  +---------------------------------+---------------------------------------------+---------------------------------------------------------+

  Status: HARES evaluates live per-step terrain- and height-corrected DOE-2 exterior convection (MoWITT windward/leeward forced + dynamic TARP buoyancy + ASHRAE 2005 roughness) on outdoor opaque surfaces via a safeguarded-Newton skin balance and on outdoor fenestration via a bracketed safeguarded-Newton exterior-skin balance with combined convection and longwave, while OCHRE freezes exterior films at initialization (see `docs/alignment/DIVERGENCES.md`, D-026 and D-064). HARES also evaluates live two-sided TARP convection on every conditioned interior StarMesh RC surface; OCHRE freezes interior films at initialization.

  Radiation

  ┌─────────────────────────────────────┬────────────────────────────────┬───────────────────────────────────────┐
  │             Phenomenon              │             OCHRE              │                 HARES                 │
  ├─────────────────────────────────────┼────────────────────────────────┼───────────────────────────────────────┤
  │ Exterior LWR to sky                 │ Yes - ε×σ×A×(T⁴_sky - T⁴_surf) │ Yes - same model with sky view factor │
  ├─────────────────────────────────────┼────────────────────────────────┼───────────────────────────────────────┤
  │ Exterior LWR to ground surroundings │ Yes                            │ Yes - (1-F_sky) ground fraction       │
  ├─────────────────────────────────────┼────────────────────────────────┼───────────────────────────────────────┤
  │ Interior surface-to-surface LWR     │ Yes - iterative view factors   │ Yes - linearised MRT approach         │
  ├─────────────────────────────────────┼────────────────────────────────┼───────────────────────────────────────┤
  │ Linearized radiation option         │ Yes (for reduced models)       │ Yes (4×ε×σ×T³)                        │
  ├─────────────────────────────────────┼────────────────────────────────┼───────────────────────────────────────┤
  │ Radiant barrier (attic)             │ Yes                            │ Yes (ε=0.05)                          │
  └─────────────────────────────────────┴────────────────────────────────┴───────────────────────────────────────┘

  Status: Well matched. The linearised MRT entry is the baked StarMesh
  baseline; HARES now corrects it each step to the exact T^4
  area/emissivity-weighted enclosure flux.

  Infiltration & Ventilation

  ┌────────────────────────────────────────┬──────────────────────────────────┬─────────────────────────────────┐
  │               Phenomenon               │              OCHRE               │              HARES              │
  ├────────────────────────────────────────┼──────────────────────────────────┼─────────────────────────────────┤
  │ ASHRAE AIM-2 (wind+stack)              │ Yes                              │ Yes                             │
  ├────────────────────────────────────────┼──────────────────────────────────┼─────────────────────────────────┤
  │ ELA method                             │ Yes                              │ Yes                             │
  ├────────────────────────────────────────┼──────────────────────────────────┼─────────────────────────────────┤
  │ ACH method                             │ Yes                              │ Yes                             │
  ├────────────────────────────────────────┼──────────────────────────────────┼─────────────────────────────────┤
  │ Natural ventilation (operable windows) │ Yes - stack+wind driven          │ Yes - stack+wind driven         │
  ├────────────────────────────────────────┼──────────────────────────────────┼─────────────────────────────────┤
  │ Mechanical ventilation                 │ Yes                              │ Yes                             │
  ├────────────────────────────────────────┼──────────────────────────────────┼─────────────────────────────────┤
  │ ERV/HRV recovery (sensible+latent)     │ Yes                              │ Yes                             │
  ├────────────────────────────────────────┼──────────────────────────────────┼─────────────────────────────────┤
  │ Balanced vs unbalanced combination     │ Yes (quadrature for unbalanced)  │ Yes (quadrature for unbalanced) │
  ├────────────────────────────────────────┼──────────────────────────────────┼─────────────────────────────────┤
  │ Humidity gating for nat vent           │ Yes (max outdoor humidity ratio) │ Yes (0.0115 kg/kg threshold)    │
  └────────────────────────────────────────┴──────────────────────────────────┴─────────────────────────────────┘

  Status: Well matched. HARES also supports the opt-in additive combination
  (`[ventilation] combination = "additive"`) for unbalanced scheduled
  ventilation; the default remains quadrature.

  HVAC Cooling

  ┌─────────────────────────────────────────┬──────────────────┬────────────────────────┐
  │               Phenomenon                │      OCHRE       │         HARES          │
  ├─────────────────────────────────────────┼──────────────────┼────────────────────────┤
  │ Central AC (biquadratic curves)         │ Yes              │ Yes                    │
  ├─────────────────────────────────────────┼──────────────────┼────────────────────────┤
  │ Room AC                                 │ Yes              │ Yes                    │
  ├─────────────────────────────────────────┼──────────────────┼────────────────────────┤
  │ ASHP cooler                             │ Yes              │ Yes                    │
  ├─────────────────────────────────────────┼──────────────────┼────────────────────────┤
  │ Minisplit ASHP cooler                   │ Yes              │ Yes                    │
  ├─────────────────────────────────────────┼──────────────────┼────────────────────────┤
  │ SHR / latent cooling                    │ Yes              │ Yes                    │
  ├─────────────────────────────────────────┼──────────────────┼────────────────────────┤
  │ Crankcase heater                        │ Yes              │ Yes                    │
  ├─────────────────────────────────────────┼──────────────────┼────────────────────────┤
  │ Duct DSE losses                         │ Yes (ASHRAE 152) │ Yes (dynamic/static)  │
  └─────────────────────────────────────────┴──────────────────┴────────────────────────┘

  Status: HARES resolves the live coupled duct model when one modeled duct zone has complete geometry and a known mechanical direction, and falls back to the corrected static ASHRAE 152 split otherwise (DIVERGENCES D-065 and D-066).

  Ground Coupling

  ┌────────────────────────────────┬─────────────────────────┬───────────────────────────────────┐
  │           Phenomenon           │          OCHRE          │               HARES               │
  ├────────────────────────────────┼─────────────────────────┼───────────────────────────────────┤
  │ Foundation/slab to ground temp │ Yes - ground node in RC │ Yes - GROUND_NODE_ID driving node │
  ├────────────────────────────────┼─────────────────────────┼───────────────────────────────────┤
  │ Ground temperature schedule    │ Yes                     │ Yes (from weather)                │
  └────────────────────────────────┴─────────────────────────┴───────────────────────────────────┘

  Status: Matched.

  Solar

  ┌─────────────────────────────────────┬───────┬─────────────────────────────────┐
  │             Phenomenon              │ OCHRE │              HARES              │
  ├─────────────────────────────────────┼───────┼─────────────────────────────────┤
  │ Window SHGC / transmittance         │ Yes   │ Yes                             │
  ├─────────────────────────────────────┼───────┼─────────────────────────────────┤
  │ IAM correction (angle of incidence) │ Yes   │ Yes (EnergyPlus glazing curves) │
  ├─────────────────────────────────────┼───────┼─────────────────────────────────┤
  │ Opaque surface solar absorptance    │ Yes   │ Yes (default 0.60)              │
  ├─────────────────────────────────────┼───────┼─────────────────────────────────┤
  │ Perez anisotropic diffuse model     │ Yes   │ Yes (8 clearness bins)          │
  └─────────────────────────────────────┴───────┴─────────────────────────────────┘

  Status: Well matched. The current HARES default opaque solar absorptance
  is 0.70; the BESTEST fixtures explicitly declare 0.60.

  Water Heater Losses

  ┌──────────────────────────────┬───────┬───────────────────┐
  │          Phenomenon          │ OCHRE │       HARES       │
  ├──────────────────────────────┼───────┼───────────────────┤
  │ Stratified tank standby UA   │ Yes   │ Yes               │
  ├──────────────────────────────┼───────┼───────────────────┤
  │ Inter-node conduction        │ Yes   │ Yes               │
  ├──────────────────────────────┼───────┼───────────────────┤
  │ Water draw heat removal      │ Yes   │ Yes               │
  ├──────────────────────────────┼───────┼───────────────────┤
  │ Inversion mixing             │ Yes   │ ? (not confirmed) │
  ├──────────────────────────────┼───────┼───────────────────┤
  │ HPWH evaporator zone cooling │ Yes   │ Yes (SHR=0.88)    │
  └──────────────────────────────┴───────┴───────────────────┘

  Gap: Inversion mixing (preventing unphysical temperature inversions in tank): present in OCHRE, not confirmed in HARES.

  Humidity / Latent

  ┌─────────────────────────────────┬───────┬──────────────────────────┐
  │           Phenomenon            │ OCHRE │          HARES           │
  ├─────────────────────────────────┼───────┼──────────────────────────┤
  │ Zone moisture balance           │ Yes   │ Yes                      │
  ├─────────────────────────────────┼───────┼──────────────────────────┤
  │ Moisture buffering multiplier   │ Yes   │ Yes (15×)                │
  ├─────────────────────────────────┼───────┼──────────────────────────┤
  │ Dehumidifier                    │ Yes   │ Yes (biquadratic curves) │
  ├─────────────────────────────────┼───────┼──────────────────────────┤
  │ Latent ventilation/infiltration │ Yes   │ Yes (ṁ × H_fg × Δw)      │
  └─────────────────────────────────┴───────┴──────────────────────────┘

  Status: Matched.

  Key Gaps Summary

  1. Duct regain accounting: OCHRE credits ASHRAE 152 thermal regain in both the served fraction and the duct zone; HARES credits it once through the dynamic coupled duct model or the corrected static fallback (DIVERGENCES D-065)
  2. Tank inversion mixing: confirmed in OCHRE, needs verification in HARES

