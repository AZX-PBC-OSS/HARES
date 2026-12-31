# EV Defaults Data

`vehicle_mapping.csv` is the only EV data file shipped in this directory. It
maps the 50 anonymous vehicle columns from the NREL EVI-Pro `EV Profiles.csv`
(`Vehicle 1` through `Vehicle 50`) to a BEV or PHEV vehicle type, a driving
profile archetype (`pdf_Veh1` through `pdf_Veh4`), and key parameters: battery
capacity, charger power, and charging efficiency.

`vehicle_mapping.csv` is derived from NREL EVI-Pro data; the exact release and
source URL are not recorded. License and attribution are recorded in
[THIRD_PARTY_NOTICES.md](../../../../THIRD_PARTY_NOTICES.md).

The raw NREL EVI-Pro profile and session CSVs are not shipped here. They remain
in the OCHRE submodule at `vendors/OCHRE/ochre/defaults/EV/`.

Source: NREL EVI-Pro electric vehicle charging projections.
