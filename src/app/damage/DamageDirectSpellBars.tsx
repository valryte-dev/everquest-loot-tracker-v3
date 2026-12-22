import {useMemo,useState,type CSSProperties} from "react";
import type {MeterDirectSpellBreakdown} from "../../shared/contracts";

const colors=["#57c7ff","#7bdfb2","#a878fa","#fb56a3","#f5bd4f","#f37d8d"];
const number=(value:number)=>Math.round(value).toLocaleString();
const visibleLimit=6;

/** Recorded non-proc spell hits only. A failed cast never creates a row;
 * counts are hits rather than casts because a cast can have multiple effects. */
export function DamageDirectSpellBars({spells}:{spells:MeterDirectSpellBreakdown[]}){
 const [showAll,setShowAll]=useState(false);
 const ranked=useMemo(()=>[...spells].sort((a,b)=>b.damage-a.damage||b.count-a.count||a.spellName.localeCompare(b.spellName)||a.attacker.localeCompare(b.attacker)),[spells]);
 if(!ranked.length)return null;
 const total=ranked.reduce((sum,row)=>sum+row.damage,0);
 const hits=ranked.reduce((sum,row)=>sum+row.count,0);
 const maxDamage=Math.max(1,ranked[0].damage);
 const visible=showAll?ranked:ranked.slice(0,visibleLimit);
 return <section className="damage-proc-rankings damage-direct-spell-rankings" aria-label="Direct spell damage totals">
  <header><div><span>Spell leaders</span><strong>Top direct spells</strong></div><small title="Logged spell damage, excluding weapon procs and inferred DoT ticks">{number(hits)} hits / {number(total)} DMG</small></header>
  <div>{visible.map((row,index)=><div className="damage-proc-row" key={JSON.stringify([row.attacker.trim().toLowerCase(),row.spellName.toLowerCase()])} style={{"--proc-color":colors[index%colors.length]} as CSSProperties}>
   <i style={{width:`${row.damage/maxDamage*100}%`}}/>
   <b>#{index+1}</b>
   <strong title={`${row.spellName} · ${row.attacker}`}>{row.spellName}<small className="direct-spell-caster"> · {row.attacker}</small></strong>
   <span>{number(row.count)} hit{row.count===1?"":"s"}</span>
   <small>Avg {number(row.damage/Math.max(1,row.count))}</small>
   <em>{number(row.damage)} DMG</em>
  </div>)}</div>
  {ranked.length>visibleLimit&&<button type="button" className="damage-direct-spell-more" aria-expanded={showAll} onClick={()=>setShowAll(value=>!value)}>{showAll?"Show top spells":`Show all ${ranked.length} spells`}</button>}
 </section>;
}
