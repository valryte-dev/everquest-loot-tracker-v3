import {describe,expect,it} from "vitest";
import type {DamageEncounter} from "../../shared/contracts";
import {directSpellRevision} from "./useDirectSpellSnapshot";

const fight={id:1,character:"Keldros",mobName:"Guard Wisnyw",outcome:"active",spellDamage:206,totalDamage:306,hitCount:2,lastDamageAt:"2026-12-22 00:16:33",trackedSpells:[]} as unknown as DamageEncounter;

describe("direct spell read scheduling",()=>{
 it("does not invalidate direct spell totals for a melee-only burst",()=>{
  expect(directSpellRevision({...fight,totalDamage:2306,hitCount:42,lastDamageAt:"2026-12-22 00:16:40"})).toBe(directSpellRevision(fight));
 });
 it("invalidates on damage, a proc or a confirmed landing that relabels damage",()=>{
  const original=directSpellRevision(fight);
  expect(directSpellRevision({...fight,spellDamage:656})).not.toBe(original);
  expect(directSpellRevision({...fight,procCount:1})).not.toBe(original);
  expect(directSpellRevision({...fight,trackedSpells:[{id:1,spellName:"Calefaction",targetName:"Guard Wisnyw",casterName:"Keldros",sourceKind:"direct",happenedAt:"2026-12-22 00:16:39"}]})).not.toBe(original);
  expect(directSpellRevision({...fight,mobName:"Corrected target"})).not.toBe(original);
 });
});
