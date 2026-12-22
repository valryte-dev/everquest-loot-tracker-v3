import type {DamageEncounter} from "../../shared/contracts";
import {getDamageDirectSpellSnapshot} from "../../shared/backend";
import {useLiveEncounterQuery} from "./useLiveEncounterQuery";

// A confirmed cast may rename a previously recorded hit without changing
// total damage. Include the latest tracked spell and correction target, not
// lastDamageAt/hitCount (which change even for ordinary raid melee).
export const directSpellRevision=(row:DamageEncounter)=>[
 row.spellDamage,row.dotDamage||0,row.directProcDamage||0,row.procCount||0,
 row.trackedSpells?.[0]?.id||0,row.mobName,row.character,row.outcome,
].join(":");

export function useDirectSpellSnapshot(row:DamageEncounter,visible:boolean){
 return useLiveEncounterQuery(row.id,directSpellRevision(row),visible&&row.spellDamage>0,500,getDamageDirectSpellSnapshot);
}
