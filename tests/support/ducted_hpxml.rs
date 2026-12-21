//! Self-contained synthetic HPXML fixtures for the dynamic duct geometries.
//!
//! The two geometries match the summed supply/return duct conductances used
//! by the HPXML dynamic-duct integration cases, with effective R-values in
//! the `(1.7, 2.2438)` hr-ft2-F/Btu band of the bare-duct reference homes.
//! The module is shared by the input resolver's unit tests and the assembled
//! dwelling integration tests so both derive the same geometry from one
//! source.
#![allow(dead_code)]

use hares_physics::units::r_value_ip_to_si;

/// One synthetic duct geometry's declared inputs and exact summed UA.
#[derive(Clone, Copy, Debug)]
pub struct DuctGeometry {
    pub name: &'static str,
    pub supply_ua_w_k: f64,
    pub return_ua_w_k: f64,
    pub supply_r_eff_ip: f64,
    pub return_r_eff_ip: f64,
    pub supply_area_m2: f64,
    pub return_area_m2: f64,
}

impl DuctGeometry {
    const fn new(
        name: &'static str,
        supply_ua_w_k: f64,
        return_ua_w_k: f64,
        supply_r_eff_ip: f64,
        return_r_eff_ip: f64,
    ) -> Self {
        Self {
            name,
            supply_ua_w_k,
            return_ua_w_k,
            supply_r_eff_ip,
            return_r_eff_ip,
            supply_area_m2: 0.0,
            return_area_m2: 0.0,
        }
    }

    fn with_areas(mut self) -> Self {
        self.supply_area_m2 = self.supply_ua_w_k * r_value_ip_to_si(self.supply_r_eff_ip);
        self.return_area_m2 = self.return_ua_w_k * r_value_ip_to_si(self.return_r_eff_ip);
        self
    }

    pub fn first() -> Self {
        Self::new("bldg0013289", 102.881, 19.052, 1.9, 2.1).with_areas()
    }

    pub fn second() -> Self {
        Self::new("bldg0008423", 70.855, 11.494, 2.2, 1.8).with_areas()
    }

    pub fn all() -> [Self; 2] {
        [Self::first(), Self::second()]
    }

    pub fn supply_r_eff_si(&self) -> f64 {
        r_value_ip_to_si(self.supply_r_eff_ip)
    }

    pub fn return_r_eff_si(&self) -> f64 {
        r_value_ip_to_si(self.return_r_eff_ip)
    }

    /// The `<HVACDistribution>` element for this geometry, with optional
    /// explicit supply and return leakage fractions. `None` omits that side's
    /// `<DuctLeakageMeasurement>` so the absence stays absent.
    pub fn hvac_distribution_xml(
        &self,
        supply_leakage_frac: Option<f64>,
        return_leakage_frac: Option<f64>,
    ) -> String {
        let measurement = |side: &str, frac: Option<f64>| match frac {
            Some(value) => format!(
                r#"<DuctLeakageMeasurement>
                  <DuctType>{side}</DuctType>
                  <DuctLeakage>
                    <Units>Percent</Units>
                    <Value>{value}</Value>
                    <TotalOrToOutside>to outside</TotalOrToOutside>
                  </DuctLeakage>
                </DuctLeakageMeasurement>"#
            ),
            None => String::new(),
        };
        format!(
            r#"<HVACDistribution>
                <SystemIdentifier id="HVACDistribution1"/>
                <DistributionSystemType>
                  <AirDistribution>
                    <AirDistributionType>regular velocity</AirDistributionType>
                    {supply_measurement}
                    {return_measurement}
                    <Ducts>
                      <SystemIdentifier id="Ducts1"/>
                      <DuctType>supply</DuctType>
                      <DuctInsulationRValue>1.5</DuctInsulationRValue>
                      <DuctEffectiveRValue>{supply_r}</DuctEffectiveRValue>
                      <DuctLocation>attic - unvented</DuctLocation>
                      <DuctSurfaceArea units="m2">{supply_area:.12}</DuctSurfaceArea>
                    </Ducts>
                    <Ducts>
                      <SystemIdentifier id="Ducts2"/>
                      <DuctType>return</DuctType>
                      <DuctInsulationRValue>1.5</DuctInsulationRValue>
                      <DuctEffectiveRValue>{return_r}</DuctEffectiveRValue>
                      <DuctLocation>attic - unvented</DuctLocation>
                      <DuctSurfaceArea units="m2">{return_area:.12}</DuctSurfaceArea>
                    </Ducts>
                  </AirDistribution>
                </DistributionSystemType>
              </HVACDistribution>"#,
            supply_measurement = measurement("supply", supply_leakage_frac),
            return_measurement = measurement("return", return_leakage_frac),
            supply_r = self.supply_r_eff_ip,
            return_r = self.return_r_eff_ip,
            supply_area = self.supply_area_m2,
            return_area = self.return_area_m2,
        )
    }

    /// A complete single-zone building with a modeled unconditioned attic and
    /// the given `<HVAC>` body spliced under `<Systems>`.
    pub fn building_hpxml(&self, hvac_inner: &str) -> String {
        format!(
            r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building><BuildingDetails>
    <BuildingSummary>
      <Site>
        <SiteType>suburban</SiteType>
        <ShieldingofHome>normal</ShieldingofHome>
        <Latitude>39.74</Latitude>
        <Longitude>-104.99</Longitude>
      </Site>
      <BuildingConstruction>
        <NumberofBedrooms>3</NumberofBedrooms>
        <ConditionedFloorArea units="ft2">2000</ConditionedFloorArea>
        <ConditionedBuildingVolume units="ft3">16000</ConditionedBuildingVolume>
        <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
      </BuildingConstruction>
    </BuildingSummary>
    <Enclosure>
      <AirInfiltration>
        <AirInfiltrationMeasurement>
          <SystemIdentifier id="AirInfiltrationMeasurement1"/>
          <BuildingAirLeakage>
            <UnitofMeasure>ACH</UnitofMeasure>
            <AirLeakage>3.0</AirLeakage>
          </BuildingAirLeakage>
        </AirInfiltrationMeasurement>
      </AirInfiltration>
      <Attics>
        <Attic>
          <SystemIdentifier id="Attic1"/>
          <AtticType><Attic><Vented>false</Vented></Attic></AtticType>
          <WithinInfiltrationVolume>false</WithinInfiltrationVolume>
          <AttachedToRoof idref="Roof1"/>
          <AttachedToFloor idref="Floor1"/>
        </Attic>
      </Attics>
      <Roofs>
        <Roof>
          <SystemIdentifier id="Roof1"/>
          <InteriorAdjacentTo>attic - unvented</InteriorAdjacentTo>
          <Area units="ft2">2000.0</Area>
          <RoofType>asphalt or fiberglass shingles</RoofType>
          <SolarAbsorptance>0.7</SolarAbsorptance>
          <Emittance>0.92</Emittance>
          <Pitch>6.0</Pitch>
          <RadiantBarrier>false</RadiantBarrier>
          <Insulation><AssemblyEffectiveRValue>30.0</AssemblyEffectiveRValue></Insulation>
        </Roof>
      </Roofs>
      <Walls>
        <Wall>
          <SystemIdentifier id="Wall1"/>
          <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
          <InteriorAdjacentTo>living space</InteriorAdjacentTo>
          <WallType><WoodStud/></WallType>
          <Area units="ft2">1200.0</Area>
          <Azimuth>180</Azimuth>
          <Siding>wood siding</Siding>
          <SolarAbsorptance>0.7</SolarAbsorptance>
          <Emittance>0.92</Emittance>
          <Insulation><AssemblyEffectiveRValue>13.0</AssemblyEffectiveRValue></Insulation>
        </Wall>
      </Walls>
      <Floors>
        <Floor>
          <SystemIdentifier id="Floor1"/>
          <ExteriorAdjacentTo>attic - unvented</ExteriorAdjacentTo>
          <InteriorAdjacentTo>living space</InteriorAdjacentTo>
          <FloorOrCeiling>ceiling</FloorOrCeiling>
          <FloorType><WoodFrame/></FloorType>
          <Area units="ft2">2000.0</Area>
          <Insulation><AssemblyEffectiveRValue>30.0</AssemblyEffectiveRValue></Insulation>
        </Floor>
      </Floors>
      <Windows>
        <Window>
          <SystemIdentifier id="Win1"/>
          <Area units="ft2">40.0</Area>
          <Azimuth>180</Azimuth>
          <UFactor units="Btu/(h-ft2-F)">0.30</UFactor>
          <SHGC>0.40</SHGC>
          <InteriorShading>
            <SummerShadingCoefficient>0.70</SummerShadingCoefficient>
            <WinterShadingCoefficient>0.85</WinterShadingCoefficient>
          </InteriorShading>
          <AttachedToWall idref="Wall1"/>
        </Window>
      </Windows>
    </Enclosure>
    <Systems><HVAC>{hvac_inner}</HVAC></Systems>
  </BuildingDetails></Building>
</HPXML>"#
        )
    }
}

/// The cold-snap air-source heat pump plant used by the winter synthetic
/// HPXML dwelling: a single-speed heater whose resistance backup engages on
/// the large bare-duct geometry.
pub fn cold_snap_heat_pump_plant() -> &'static str {
    r#"<HVACPlant>
      <PrimarySystems>
        <PrimaryHeatingSystem idref="HeatPump1"/>
        <PrimaryCoolingSystem idref="HeatPump1"/>
      </PrimarySystems>
      <HeatPump>
        <SystemIdentifier id="HeatPump1"/>
        <DistributionSystem idref="HVACDistribution1"/>
        <HeatPumpType>air-to-air</HeatPumpType>
        <HeatPumpFuel>electricity</HeatPumpFuel>
        <HeatingCapacity>36000.0</HeatingCapacity>
        <CoolingCapacity>36000.0</CoolingCapacity>
        <CompressorType>single stage</CompressorType>
        <AnnualHeatingEfficiency><Units>HSPF</Units><Value>9.2</Value></AnnualHeatingEfficiency>
        <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
        <SensibleHeatFraction>0.73</SensibleHeatFraction>
        <BackupType>integrated</BackupType>
        <BackupSystemFuel>electricity</BackupSystemFuel>
        <BackupAnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>
        <BackupHeatingCapacity>36000.0</BackupHeatingCapacity>
      </HeatPump>
    </HVACPlant>"#
}

/// The two-stage air-source heat pump plant used by the summer synthetic
/// HPXML dwelling.
pub fn multi_stage_cooling_plant() -> &'static str {
    r#"<HVACPlant>
      <PrimarySystems>
        <PrimaryHeatingSystem idref="HeatPump1"/>
        <PrimaryCoolingSystem idref="HeatPump1"/>
      </PrimarySystems>
      <HeatPump>
        <SystemIdentifier id="HeatPump1"/>
        <DistributionSystem idref="HVACDistribution1"/>
        <HeatPumpType>air-to-air</HeatPumpType>
        <HeatPumpFuel>electricity</HeatPumpFuel>
        <HeatingCapacity>9000.0</HeatingCapacity>
        <CoolingCapacity>9000.0</CoolingCapacity>
        <CompressorType>two stage</CompressorType>
        <AnnualHeatingEfficiency><Units>HSPF</Units><Value>9.2</Value></AnnualHeatingEfficiency>
        <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
        <SensibleHeatFraction>0.73</SensibleHeatFraction>
        <BackupType>integrated</BackupType>
        <BackupSystemFuel>electricity</BackupSystemFuel>
        <BackupAnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>
        <BackupHeatingCapacity>12000.0</BackupHeatingCapacity>
      </HeatPump>
    </HVACPlant>"#
}

/// Wrap an HPXML plant and distribution with the shared thermostat control.
pub fn hvac_body(plant: &str, distribution: &str) -> String {
    format!(
        r#"{plant}
           <HVACControl>
             <SystemIdentifier id="HVACControl1"/>
             <SetpointTempHeatingSeason>68.0</SetpointTempHeatingSeason>
             <SetpointTempCoolingSeason>75.0</SetpointTempCoolingSeason>
           </HVACControl>
           {distribution}"#
    )
}

/// The complete synthetic HPXML document for `geometry` and `plant`, with
/// the fixture's default explicit leakage fractions.
pub fn synthetic_hpxml(geometry: &DuctGeometry, plant: &str) -> String {
    let distribution = geometry.hvac_distribution_xml(Some(0.10), Some(0.05));
    geometry.building_hpxml(&hvac_body(plant, &distribution))
}
