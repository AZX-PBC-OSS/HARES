use hares_input::hpxml::building::parse_building;
use hares_input::hpxml::validation::validate_building_ranges;
use hares_physics::solar::window_u_factor_decomposition;

/// Minimal HPXML 4.0 document. `systems` is a complete `<Systems>` block, or
/// `""` for a building with no mechanical systems at all.
fn document(window_u_w_m2_k: f64, systems: &str) -> String {
    format!(
        r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <Elevation units="ft">100</Elevation>
          <SiteType>suburban</SiteType>
          <ShieldingofHome>normal</ShieldingofHome>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls>
          <Wall>
            <SystemIdentifier id="Wall1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">100</Area>
          </Wall>
        </Walls>
        <Windows>
          <Window>
            <SystemIdentifier id="Window1"/>
            <InteriorAdjacentTo>conditioned space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">35</Area>
            <UFactor units="w/m2-k">{window_u_w_m2_k}</UFactor>
            <SHGC>0.25</SHGC>
          </Window>
        </Windows>
      </Enclosure>
      <AirInfiltration>
        <AirInfiltrationMeasurement><AirLeakage>35</AirLeakage></AirInfiltrationMeasurement>
      </AirInfiltration>
      {systems}
    </BuildingDetails>
  </Building>
</HPXML>"#
    )
}

fn has_error(report: &hares_input::hpxml::validation::ValidationReport, field: &str) -> bool {
    report.errors.iter().any(|e| e.field == field)
}

#[test]
fn water_heater_capacity_is_not_space_conditioning_capacity() {
    let xml = document(
        2.0,
        r#"<Systems>
             <WaterHeating>
               <WaterHeatingSystem>
                 <SystemIdentifier id="WH1"/>
                 <HeatingCapacity units="Btu/h">250000</HeatingCapacity>
               </WaterHeatingSystem>
             </WaterHeating>
           </Systems>"#,
    );
    let building = parse_building(&xml).expect("water-heater-only HPXML is valid");

    assert_eq!(
        building.hvac_capacity_w, None,
        "no space heater is present, so space-conditioning capacity must be None"
    );
    let report = validate_building_ranges(&building);
    assert!(
        !has_error(&report, "HVACCapacity"),
        "a valid heater-less building must not fail range validation: {report:?}"
    );
}

#[test]
fn water_heater_capacity_units_are_honoured() {
    let xml = document(
        2.0,
        r#"<Systems>
             <WaterHeating>
               <WaterHeatingSystem>
                 <SystemIdentifier id="WH1"/>
                 <HeatingCapacity units="W">18000</HeatingCapacity>
               </WaterHeatingSystem>
             </WaterHeating>
           </Systems>"#,
    );
    let building = parse_building(&xml).expect("water-heater-only HPXML is valid");

    assert_eq!(
        building.hvac_capacity_w, None,
        "an 18 kW water heater is not an 18,000 Btu/h space heater"
    );
}

#[test]
fn annual_cooling_efficiency_is_range_checked() {
    let xml = document(
        2.0,
        r#"<Systems>
             <HVAC>
               <CoolingSystem>
                 <SystemIdentifier id="Cool1"/>
                 <CoolingSystemType>central air conditioner</CoolingSystemType>
                 <AnnualCoolingEfficiency>
                   <Units>SEER2</Units>
                   <Value>55</Value>
                 </AnnualCoolingEfficiency>
               </CoolingSystem>
             </HVAC>
           </Systems>"#,
    );
    let building = parse_building(&xml).expect("valid HPXML");

    assert_eq!(
        building.seer2,
        Some(55.0),
        "standard AnnualCoolingEfficiency must populate the value the range check reads"
    );
    let report = validate_building_ranges(&building);
    assert!(
        has_error(&report, "SEER2"),
        "SEER2 = 55 must be rejected, got: {report:?}"
    );
}

#[test]
fn annual_efficiency_is_not_overwritten_by_legacy_direct_element() {
    let xml = document(
        2.0,
        r#"<Systems>
             <HVAC>
               <CoolingSystem>
                 <SystemIdentifier id="Cool1"/>
                 <CoolingSystemType>central air conditioner</CoolingSystemType>
                 <AnnualCoolingEfficiency>
                   <Units>SEER2</Units>
                   <Value>55</Value>
                 </AnnualCoolingEfficiency>
                 <SEER2>15</SEER2>
               </CoolingSystem>
             </HVAC>
           </Systems>"#,
    );
    let building = parse_building(&xml).expect("valid HPXML");

    assert_eq!(
        building.seer2,
        Some(55.0),
        "the standard efficiency element must take precedence over a legacy direct child"
    );
}

#[test]
fn window_u_above_energyplus_ceiling_is_rejected_by_validation() {
    let xml = document(12.0, "");
    let building = parse_building(&xml).expect("valid HPXML");
    let report = validate_building_ranges(&building);

    assert!(
        has_error(&report, "WindowUFactor"),
        "U = 12 W/m2-K is outside the EnergyPlus correlation and must fail validation: {report:?}"
    );
    assert!(
        window_u_factor_decomposition(12.0).is_err(),
        "physics layer already rejects the same input; validation must not defer to it"
    );
}
