# Weather Fixtures

Small weather files used by focused parser and simulation tests. The
canonical hourly Denver file shared across the parity suite is
`data/examples/USA_CO_Denver.epw`.

## Files

- `cz4a_january.epw`, `cz4a_with_feb29.epw`: local derivatives of the
  Denver (WMO station 725650) TMY3 EPW in OCHRE's defaults;
  `cz4a_january.epw` is a January slice, and `cz4a_with_feb29.epw`
  enables daylight saving and covers a leap-day window.
- `psm3_15min_2019.csv`: a synthetic HARES-authored PSM3-format fixture
  (placeholder location ID 0, not NSRDB data). It exercises PSM3 parsing
  and subhourly weather handling.
- `G0600770_restamped_2020.csv`: a timestamp-restamped derivative of the
  ResStock 2025.1 AMY 2018 weather for county G0600770; see the
  [ResStock attribution and terms](../resstock/README.md).

## Terms

NREL [NSRDB](https://data.openei.org/submissions/1)/TMY3 data: cite
Sengupta et al. (2018), "The National Solar Radiation Data Base (NSRDB)",
Renewable and Sustainable Energy Reviews 89, 51-60. NSRDB terms are
[CC BY 3.0 US](https://creativecommons.org/licenses/by/3.0/us/) per the
[AWS Open Data registry](https://registry.opendata.aws/nrel-pds-nsrdb/)
and [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/) per OEDI;
both require attribution. The Denver derivatives are also covered by OCHRE's
BSD-3-Clause notice. Repository-wide third-party notices are collected in
[THIRD_PARTY_NOTICES.md](../../../THIRD_PARTY_NOTICES.md).
