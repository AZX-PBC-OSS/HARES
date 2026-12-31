The station tables in this directory are derived from OpenStudio-HPXML
v1.12.0 (`HPXMLtoOpenStudio/resources/data/`); `scripts/check_os_hpxml_tables.sh`
regenerates them from the pinned upstream files.

- `wmo_iecc_zones.csv`: the first `station_wmo,zipcode_iecc_zone` row per
  station of `zipcode_weather_stations.csv`.
- `ashrae622_wsf.csv`: `ashrae622_wsf.csv`, unchanged.

OpenStudio-HPXML is a third-party work redistributed with HARES; its license
text lives once in the repository root `THIRD_PARTY_NOTICES.md` and is not
reproduced here.
