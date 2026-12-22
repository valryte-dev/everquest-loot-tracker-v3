import type {DamageEncounter,MeterDirectSpellBreakdown} from "../../shared/contracts";
import {DamageProcEvidence} from "./DamageProcEvidence";
import {TrackedSpellsPanel} from "./DamageSpellActivity";
import {DamageDirectSpellBars} from "./DamageDirectSpellBars";
import {useDirectSpellSnapshot} from "./useDirectSpellSnapshot";

export function DamageProcSpellStack({row,directSpells,loadDirect=false}:{row:DamageEncounter;directSpells?:MeterDirectSpellBreakdown[];loadDirect?:boolean}){
 const loaded=useDirectSpellSnapshot(row,loadDirect);
 const breakdown=directSpells??loaded?.directSpellBreakdown;
 return <div className="damage-proc-spell-stack">
  <DamageProcEvidence encounterId={row.id} metrics={row.spellMetrics||[]}/>
  {breakdown&&<DamageDirectSpellBars key={row.id} spells={breakdown}/>}
  <TrackedSpellsPanel row={row}/>
 </div>;
}
