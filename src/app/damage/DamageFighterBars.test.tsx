import {renderToStaticMarkup} from "react-dom/server";
import {describe,expect,it} from "vitest";
import {calculateProcDps,DamageFighterBars,formatFighterDuration,type DamageFighterBarRow} from "./DamageFighterBars";

const fighter:DamageFighterBarRow={
 name:"Asquatii",rank:1,totalDamage:750,dps:125,liveDps:62.5,procDps:24.1667,combatSeconds:6,contribution:100,
 incomingDamage:42,mine:true,shareDetail:"3 events",
 effects:{procCount:1,procDirectDamage:20,procDotDamage:125,spellCount:1,spellDirectDamage:0,spellDotDamage:625},
};

describe("shared damage fighter bars",()=>{
 it("calculates proc DPS from direct and proc DoT damage without cast DoT damage",()=>{
  expect(calculateProcDps(fighter.effects,6)).toBeCloseTo((20+125)/6);
  expect(calculateProcDps(fighter.effects,0)).toBe(145);
 });
 it("formats durations with compact units and no leading zero units",()=>{
  expect(formatFighterDuration(0)).toBe("0s");
  expect(formatFighterDuration(10)).toBe("10s");
  expect(formatFighterDuration(310)).toBe("5m 10s");
  expect(formatFighterDuration(3910)).toBe("1h 5m 10s");
  expect(formatFighterDuration(3610)).toBe("1h 0m 10s");
 });
 it("fills rows relative to the total-damage leader",()=>{
  const html=renderToStaticMarkup(<DamageFighterBars fighters={[fighter,{...fighter,name:"Balbazak",rank:2,totalDamage:375,dps:140,mine:false}]}/>);
  expect(html).toContain("is-damage-leader");
  expect(html).toContain("--meter-fill:1");
  expect(html).toContain("--meter-fill:0.5");
  expect(html).toContain("50.0% of the leading total damage");
 });
 it("renders the common live and training metrics from one typed row",()=>{
  const html=renderToStaticMarkup(<DamageFighterBars fighters={[fighter]}/>);
  expect(html).toContain("Asquatii");
  expect(html).toContain("6s");
  expect(html).toContain("42");
  expect(html).toContain("INCOMING DMG");
  expect(html).toContain("PROCS 1");
  expect(html).toContain("62.5");
  expect(html).toContain("12S DPS");
  expect(html).toContain("SPELL 1");
  expect(html).toContain("ME");
 });
 it("preserves every fighter in a 200-person raid while disabling fill transitions",()=>{
  const fighters=Array.from({length:200},(_,index)=>({...fighter,name:`Fighter-${index}`,rank:index+1,mine:index===0,totalDamage:750-index}));
  const html=renderToStaticMarkup(<DamageFighterBars fighters={fighters}/>);
  expect(html).toContain("is-raid-ranking");
  expect(html.match(/class="meter-rank"/g)).toHaveLength(200);
  expect(html).toContain("Fighter-199");
  expect(html.match(/12S DPS/g)).toHaveLength(200);
 });
});
