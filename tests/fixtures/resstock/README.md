# ResStock Fixtures

Small representative subsets of the NREL ResStock End-Use Load Profiles
releases `2024/resstock_tmy3_release_2` (TMY3 weather) and
`2025/resstock_amy2018_release_1` (AMY 2018 weather), fetched from the
OEDI data lake by `scripts/download_resstock_fixtures.py`. Each building
directory holds `home.xml` and `in.schedules.csv`, with shared weather
under `weather/`. `2025.1/metadata_fleet3.parquet` is a metadata extract
from the 2025.1 release and carries the same terms.

## Terms

The releases are published on OEDI under
[CC-BY-4.0](https://creativecommons.org/licenses/by/4.0/) (DOI
10.25984/1876417). Required attribution, verbatim from the OEDI release
README:

> Data includes information from the ResStock(TM) dataset developed by
> the National Renewable Energy Laboratory (NREL) with funding from the
> U.S. Department of Energy (DOE).

The [ResStock repository
license](https://github.com/NREL/resstock/blob/main/LICENSE.md) is
BSD-3-style (Copyright (c) 2016-2019, Alliance for Sustainable Energy,
LLC) with notice and naming terms: keep the ResStock(TM) name for
unmodified redistribution and do not imply endorsement by NREL or DOE.
Repository-wide third-party notices are collected in
[THIRD_PARTY_NOTICES.md](../../../THIRD_PARTY_NOTICES.md).

## Notes

- Script-managed building and weather file integrity is pinned by
  `manifest.sha256`; regenerate it with
  `scripts/download_resstock_fixtures.py --regenerate-manifest`.
- These fixtures are repository-only and are not packaged in the HARES
  wheel.
