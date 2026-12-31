# Fuzzing Seed Corpus

Seed inputs for the fuzz targets. `parse_weather/tmy3.csv` and
`parse_weather/psm3.csv` are symlinks to `data/examples/703165TY.csv`
(NREL TMY3) and `tests/fixtures/weather/psm3_15min_2019.csv` (synthetic
HARES format fixture), so the weather parser seeds from real format
coverage without copying bytes. The remaining seeds are minimal
HARES-authored inputs: `parse_config_toml/minimal.toml`,
`parse_hpxml/minimal.xml`, `parse_schedule_csv/minimal.csv` and
`parse_schedule_csv/resstock.csv`, `parse_urdb/minimal.json`,
`parse_weather/minimal.csv` and `parse_weather/minimal.epw`, and the
checkpoint-encoding seeds under `checkpoint_decode/`.

See the [example-data provenance](../../data/examples/README.md) and
[weather-fixture provenance](../../tests/fixtures/weather/README.md) for
the symlinked targets. Repository-wide third-party notices are collected
in [THIRD_PARTY_NOTICES.md](../../THIRD_PARTY_NOTICES.md).
