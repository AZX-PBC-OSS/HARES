# Example Data

Example inputs and weather used by tests and documentation.

## Files

- `USA_CO_Denver.epw`: the canonical hourly Denver weather file, NREL
  TMY3 for Denver Intl Ap (WMO station 725650), copied through OCHRE's
  defaults. This is the shared weather source for the parity fixtures.
- `USA_CO_Denver.Intl.AP.725650_TMY3.epw`: symlink to `USA_CO_Denver.epw`
  so OCHRE's default file name keeps resolving to the same bytes.
- `703165TY.csv`: NREL TMY3 hourly CSV for station 703165
  (Sand Point, AK).
- `BEopt_example.xml`, `BEopt_example_schedule.csv`: example HPXML input
  and schedule copied or adapted from OCHRE's
  `ochre/defaults/Input Files/`.
- `bldg0112631-up00.xml`, `bldg0112631_schedule.csv`: example input and
  schedule generated with ResStock 3.2.0, then copied or adapted through the
  same OCHRE directory.
- `pv_battery_example.xml`: locally derived variant of OCHRE's
  OpenStudio-HPXML `base-pv-battery.xml` sample with a Denver site location
  added.

## Terms

The OCHRE-derived files carry OCHRE's BSD-3-Clause notice. The
OpenStudio-HPXML sample also carries that project's BSD-3-Clause license
with its trademark clause. The NREL weather carries NREL TMY3/NSRDB
attribution under
[CC BY 3.0 US](https://creativecommons.org/licenses/by/3.0/us/) or
[CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).

The ResStock-derived files carry
[CC-BY-4.0](https://creativecommons.org/licenses/by/4.0/) terms and this
attribution:

> Data includes information from the ResStock(TM) dataset developed by
> the National Renewable Energy Laboratory (NREL) with funding from the
> U.S. Department of Energy (DOE).

Repository-wide third-party notices and license texts are collected in
[THIRD_PARTY_NOTICES.md](../../THIRD_PARTY_NOTICES.md).
