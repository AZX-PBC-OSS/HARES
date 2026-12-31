# HPXML Fixtures

Curated HPXML fixtures for parser development and tests.

## Source

These files are copied or adapted from the vendored OCHRE sample corpus:
`vendors/OCHRE/test/OS-HPXML Sample Files`.

Primary upstream project: <https://github.com/NREL/OpenStudio-HPXML>

The copied samples carry OCHRE's BSD-3-Clause notice and the
OpenStudio-HPXML BSD-3-Clause license with its trademark clause. License
texts are collected in
[THIRD_PARTY_NOTICES.md](../../../THIRD_PARTY_NOTICES.md).

## Curated Set

- `ochre_samples/base.xml`: baseline single-family building.
- `ochre_samples/base-hvac-connected-device.xml`: locally derived variant of
  `ochre_samples/base.xml` adding `<HVACControl><ConnectedDevice>` metadata for
  HPXML 4.x controller-capability tests (not copied from `vendors/OCHRE`).
- `ochre_samples/base-bldgtype-multifamily.xml`: multifamily building topology.
- `ochre_samples/base-bldgtype-multifamily-shared-boiler-only-baseboard.xml`:
  multifamily building with a shared boiler and baseboard heating.
- `ochre_samples/base-enclosure-garage.xml`: garage/enclosure topology.
- `ochre_samples/base-enclosure-windows-physical-properties.xml`: detailed window properties.
- `ochre_samples/base-foundation-basement-garage.xml`: foundation + garage zones.
- `ochre_samples/base-dhw-multiple.xml`: multiple domestic hot-water systems.
- `ochre_samples/base-hvac-multiple.xml`: multiple HVAC systems and partial
  load fractions, adapted with a Denver site and conditioned-space ducts.
- `ochre_samples/base-water-heater-autosize.xml`: locally derived variant of
  `ochre_samples/base.xml` with the water-heater heating capacity omitted.
- `ochre_samples/base-pv.xml`: PV system representation.
- `ochre_samples/base-battery.xml`: battery representation.
- `ochre_samples/base-pv-battery.xml`: combined PV + battery.
- `ochre_samples/base-lighting-mixed.xml`: lighting groups/types.
- `ochre_samples/base-appliances-dehumidifier.xml`: appliances + wet loads + misc loads.
- `ochre_samples/base-misc-loads-large-uncommon.xml`: misc/plug loads including EV charging.

## Local Files

The documents at this directory's root are not copied from OCHRE:

- `base-all-north.xml`: locally derived HPXML 4.0 document, BEopt-generated,
  not copied from OCHRE, with building orientations facing north.
- `multizone_multi_head_minisplit.xml`: locally authored HPXML 4.2
  multi-zone building with a multi-head mini-split.
- `zones_spaces_v42.xml`: locally authored HPXML 4.2 zoning exercise.

## Intent

Use this curated set to validate:

- HPXML structure ingestion.
- SI unit normalization.
- Supported model mapping for building/zones/surfaces.
- Supported end-use/equipment mapping (PV, Battery, EV, plug/light/wet loads).
