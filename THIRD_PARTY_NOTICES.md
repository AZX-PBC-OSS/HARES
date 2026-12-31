# Third-party notices

HARES is BSD-3-Clause; see [LICENSE](LICENSE). This file collects the
attributions and license texts for third-party data and code that HARES
redistributes. Each license text appears here exactly once. Optional Python
extras are not redistributed with HARES; see "Optional Python extras" below.

## OCHRE (BSD-3-Clause)

Portions of this repository are derived from NREL's OCHRE:

- the non-EV default tables under `python/hares/defaults/`,
- `crates/hares-physics/data/ASHRAE152_climate_data.csv`,
- the example inputs and weather under `data/examples/`,
- the HPXML sample documents in `tests/fixtures/hpxml/ochre_samples/`, and
- the reference outputs and weather in `tests/fixtures/parity/`.

```text
BSD 3-Clause License

Copyright (c) 2020 Alliance for Sustainable Energy, LLC
All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this
   list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.

3. Neither the name of the copyright holder nor the names of its
   contributors may be used to endorse or promote products derived from
   this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

## OpenStudio-HPXML (BSD-3-Clause with trademark clause)

Portions of this repository are derived from OpenStudio-HPXML v1.12.0:

- `crates/hares-input/data/wmo_iecc_zones.csv` and
  `crates/hares-input/data/ashrae622_wsf.csv` (regenerated from the pinned
  upstream release by `scripts/check_os_hpxml_tables.sh`),
- the unavailable-periods input handling and end-use table in
  `crates/hares-input/src/unavailable_periods.rs`, and
- the HPXML sample documents in `tests/fixtures/hpxml/ochre_samples/`.

The HPXML sample documents pass through OCHRE's test suite and are covered by
both this license and the OCHRE license above.

```text
OpenStudio(R) HPXML, Copyright (c) 2008-2026, Alliance for Energy Innovation, LLC, and other contributors. All rights reserved.

Redistribution and use in source and binary forms, with or without modification, are permitted provided that the
following conditions are met:

(1) Redistributions of source code must retain the above copyright notice, this list of conditions and the following
disclaimer.

(2) Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following
disclaimer in the documentation and/or other materials provided with the distribution.

(3) Neither the name of the copyright holder nor the names of any contributors may be used to endorse or promote products
derived from this software without specific prior written permission from the respective party.

(4) Other than as required in clauses (1) and (2), distributions in any form of modifications or other derivative works
may not use the "OpenStudio" trademark, "OS", "os", or any other confusingly similar designation without specific prior
written permission from Alliance for Energy Innovation, LLC.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDER(S) AND ANY CONTRIBUTORS "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES,
INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER(S), ANY CONTRIBUTORS, THE UNITED STATES GOVERNMENT, OR THE UNITED
STATES DEPARTMENT OF ENERGY, NOR ANY OF THEIR EMPLOYEES, BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL,
EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF
USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT,
STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF
ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

## PyBaMM and battery parameter sets (BSD-3-Clause)

The open-circuit-voltage tables in `python/hares/defaults/ocv_tables/` and the
hardcoded battery defaults in `crates/hares-equipment/src/battery/ocv.rs` were
generated with PyBaMM's parameter sets.

```text
Copyright (c) 2018, the PyBaMM team.
All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this
   list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.

3. Neither the name of the copyright holder nor the names of its
   contributors may be used to endorse or promote products derived from
   this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

PyBaMM asks works that use it to cite the software paper and the papers behind
the parameter sets used:

- Sulzer, V., Marquis, S. G., Timms, R., Robinson, M., Chapman, S. J. (2021).
  Python Battery Mathematical Modelling (PyBaMM). Journal of Open Research
  Software, 9(1):14. doi:10.5334/jors.309
- Chen2020: Chen, C.-H., Brosa Planella, F., O'Regan, K., Gastol, D.,
  Widanage, W. D., Kendrick, E. (2020). Development of Experimental Techniques
  for Parameterization of Multi-scale Lithium-ion Battery Models. Journal of
  The Electrochemical Society, 167(8):080534. doi:10.1149/1945-7111/ab9050
- Prada2013: Prada, E., Di Domenico, D., Creff, Y., Bernard, J.,
  Sauvant-Moynot, V., Huet, F. (2013). A simplified electrochemical and
  thermal aging model of LiFePO4-graphite Li-ion batteries: power and
  capacity fade simulations. Journal of The Electrochemical Society,
  160(4):A616. doi:10.1149/2.053304jes
- NCA_Kim2011: Kim, G.-H., Smith, K., Lee, K.-J., Santhanagopalan, S.,
  Pesaran, A. (2011). Multi-domain modeling of lithium-ion batteries
  encompassing multi-physics in varied length scales. Journal of The
  Electrochemical Society, 158(8):A955. doi:10.1149/1.3597614
- Colclasure2011: Colclasure, A. M., Smith, K. A., Kee, R. J. (2011).
  Modeling detailed chemistry and transport for solid-electrolyte-interface
  (SEI) films in Li-ion batteries. Electrochimica Acta, 58:33-43.
  doi:10.1016/j.electacta.2011.08.067

The citation is a scholarly attribution request, not a license condition.

HARES generated the committed tables with PyBaMM 26.9.0.0, compiled the
hardcoded defaults from PyBaMM 26.3.0, and the optional `pybamm` extra
currently resolves 26.11.0.1; the sources are not all regenerated from one
pinned version.

## NREL Data License (EVI-Pro-derived EV defaults)

`python/hares/defaults/ev/vehicle_mapping.csv` is derived from NREL EVI-Pro
electric vehicle charging projections. The exact source release and URL are
not recorded in the repository history, so this notice covers the data under
NREL's data license terms. Credit for the data belongs to DOE/NREL/ALLIANCE.

The NREL Data License notice, in full:

```text
The National Renewable Energy Laboratory (NREL) is operated for the U.S. Department of Energy (DOE) by Alliance for Sustainable Energy, LLC ("Alliance").
Unless data or software is explicitly made available on this server under separate license terms (in which case such license terms shall apply only to such data or software), access to or use of any data or software made available on this server ("Data") shall impose the following obligations on the user, and use of the Data constitutes user's agreement to these terms. The user is granted the right, without any fee or cost, to use or copy the Data, provided that this entire notice appears in all copies of the Data. Further, the user agrees to credit DOE/NREL/ALLIANCE in any publication that results from the use of the Data. The names DOE/NREL/ALLIANCE, however, may not be used in any advertising or publicity to endorse or promote any products or commercial entities unless specific written permission is obtained from DOE/NREL/ ALLIANCE. The user also understands that DOE/NREL/ALLIANCE are not obligated to provide the user with any support, consulting, training or assistance of any kind with regard to the use of the Data or to provide the user with any updates, revisions or new versions thereof. DOE, NREL, and ALLIANCE do not guarantee or endorse any results generated by use of the Data, and user is entirely responsible for the results and any reliance on the results or the Data in general.
USER AGREES TO INDEMNIFY DOE/NREL/ALLIANCE AND ITS SUBSIDIARIES, AFFILIATES, OFFICERS, AGENTS, AND EMPLOYEES AGAINST ANY CLAIM OR DEMAND, INCLUDING REASONABLE ATTORNEYS' FEES, RELATED TO USER'S USE OF THE DATA. THE DATA ARE PROVIDED BY DOE/NREL/ALLIANCE "AS IS," AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING BUT NOT LIMITED TO THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. DOE/NREL/ALLIANCE ASSUME NO LEGAL LIABILITY OR RESPONSIBILITY FOR THE ACCURACY, COMPLETENESS, OR USEFULNESS OF THE DATA, OR REPRESENT THAT ITS USE WOULD NOT INFRINGE PRIVATELY OWNED RIGHTS. IN NO EVENT SHALL DOE/NREL/ALLIANCE BE LIABLE FOR ANY SPECIAL, INDIRECT OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES WHATSOEVER, INCLUDING BUT NOT LIMITED TO CLAIMS ASSOCIATED WITH THE LOSS OF DATA OR PROFITS, THAT MAY RESULT FROM AN ACTION IN CONTRACT, NEGLIGENCE OR OTHER TORTIOUS CLAIM THAT ARISES OUT OF OR IN CONNECTION WITH THE ACCESS, USE OR PERFORMANCE OF THE DATA.
```

## tzf-rs and the embedded timezone database (MIT, ODbL-1.0)

The site-location resolver uses `tzf-rs`, whose `bundled` feature embeds the
`tzf-dist` timezone polygon database in the compiled extension. The
`tzf-dist` crate code is MIT. The polygon data is derived from the
`evansiroky/timezone-boundary-builder` release set, which is built from
OpenStreetMap data, and is licensed under the Open Database License (ODbL)
1.0.

```text
MIT License

Copyright (c) 2026 Han Xiao

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

ODbL-1.0 attribution notice:

> Contains information from the timezone-boundary-builder/tzf-dist database,
> which is made available here under the Open Database License (ODbL).

The ODbL-1.0 license text is available at
https://opendatacommons.org/licenses/odbl/1-0/ . The database is conveyed
under ODbL-1.0 and is not sublicensed by HARES. HARES ships it unmodified,
so the key obligations are to keep the ODbL notice intact with the database
and in relevant documentation, and not to imply the ODbL extends to the rest
of HARES, whose own code remains under the BSD-3-Clause in the root
`LICENSE`.

## EnergyPlus (citation only)

HARES does not bundle or redistribute EnergyPlus. Documentation and tests cite
EnergyPlus and its Engineering Reference, version-qualified, as a factual
reference for validation comparisons. No endorsement by DOE, NREL, or the
EnergyPlus project is implied.

## Optional Python extras

The optional extras declared in `pyproject.toml` are not bundled in the HARES
wheel or sdist. Installing an extra fetches separate packages from your
package index, each governed by its own license:

- `pybamm`: BSD-3-Clause; its dependency graph includes `casadi`
  (LGPL-3.0-or-later) and `pathspec` and `certifi` (MPL-2.0).
- `resstock`: pulls `certifi` (MPL-2.0) transitively.
- `helics`: BSD-3-Clause.
- `notebook`: `docutils` is dedicated to the public domain where possible
  with BSD terms for the remainder (PyPI metadata also carries a GPL
  classifier). HARES uses the permissive public-domain/BSD terms.

Merely listing an extra does not distribute it; HARES remains
BSD-3-Clause and makes no additional claim on these packages.
