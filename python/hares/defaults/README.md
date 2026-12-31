# Defaults Data

Default tables loaded by the Python defaults store.

- The remaining tables (the CSVs at this level, the equipment
  subdirectories, and `zip_parameters.toml`) are copied or derived from
  NREL OCHRE's defaults.
- `ocv_tables/` holds open-circuit-voltage tables generated with PyBaMM's
  parameter sets.
- `ev/vehicle_mapping.csv` is derived from NREL EVI-Pro data; see
  `ev/README.md`.

License texts and attributions are included in the distribution's project
notices (`THIRD_PARTY_NOTICES.md` at the source tree root and in the wheel's
`dist-info/licenses/` metadata).
