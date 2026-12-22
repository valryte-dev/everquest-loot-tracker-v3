import type {ClericHealCall,DamageEncounter,MeterDamageBucket,MomentumDamageBucket} from "../../shared/contracts";

export interface LiveDpsPoint { second:number; group:number; me:number }
export interface DamageBurstPoint { second:number; group:number; me:number }

const timestamp=(value:string)=>Date.parse(value.includes("T")?value:value.replace(" ","T"));
type MomentumInput=MeterDamageBucket|MomentumDamageBucket;
const attributedDamage=(event:MomentumInput,mine:string)=>"groupDamage" in event
 ?{group:event.groupDamage,me:event.personalDamage}
 :{group:event.damage,me:event.attacker.toLowerCase()===mine?event.damage:0};

export function damageEncounterSnapshotChanged(
 pageRows:DamageEncounter[],
 liveRows:DamageEncounter[],
):boolean{
 if(!liveRows.length)return false;
 const current=new Map(pageRows.map(row=>[row.id,row]));
 return liveRows.some(row=>encounterSnapshotChanged(current.get(row.id),row));
}

function encounterSnapshotChanged(page:DamageEncounter|undefined,row:DamageEncounter):boolean{
  return !page
   ||page.lastDamageAt!==row.lastDamageAt
   ||page.totalDamage!==row.totalDamage
   ||page.meleeDamage!==row.meleeDamage
   ||page.spellDamage!==row.spellDamage
   ||page.hitCount!==row.hitCount
   ||(page.incomingDamage||0)!==(row.incomingDamage||0)
   ||(page.incomingHitCount||0)!==(row.incomingHitCount||0)
   ||(page.procCount||0)!==(row.procCount||0)
   ||(page.dotDamage||0)!==(row.dotDamage||0)
   ||(page.totalProcDamage||0)!==(row.totalProcDamage||0)
   ||page.trackedSpells?.[0]?.id!==row.trackedSpells?.[0]?.id
   ||page.mobName!==row.mobName
   ||page.outcome!==row.outcome
   ||Boolean(page.liveChartCached)!==Boolean(row.liveChartCached)
   ||page.weapons.length!==row.weapons.length
   ||row.weapons.some((weapon,index)=>weapon!==page.weapons[index])
   ||(page.damageTargets?.length||0)!==(row.damageTargets?.length||0)
   ||(row.damageTargets||[]).some((target,index)=>{const old=page.damageTargets?.[index];return !old||old.name!==target.name||old.totalDamage!==target.totalDamage||old.hitCount!==target.hitCount||old.maxHit!==target.maxHit})
   ||page.players.length!==row.players.length
   ||row.players.some((player,index)=>{
    const old=page.players[index];
    return !old||old.name!==player.name||old.totalDamage!==player.totalDamage||old.hitCount!==player.hitCount||old.firstDamageAt!==player.firstDamageAt||old.lastDamageAt!==player.lastDamageAt||(old.recentDamage12||0)!==(player.recentDamage12||0);
   })
   ||(page.activeDots?.length||0)!==(row.activeDots?.length||0)
   ||(row.activeDots||[]).some((dot,index)=>{const old=page.activeDots?.[index];return !old||old.id!==dot.id||old.ticksApplied!==dot.ticksApplied||old.expiresAt!==dot.expiresAt});
}

export function mergeLiveDamageEncounters(
 pageRows:DamageEncounter[],
 liveRows:DamageEncounter[],
):DamageEncounter[]{
 if(!liveRows.length)return pageRows;
 const liveById=new Map(liveRows.map(row=>[row.id,row]));
 let changed=false;
 const merged=pageRows.map(row=>{
  const live=liveById.get(row.id);
  if(!live)return row;
  liveById.delete(row.id);
  if(!encounterSnapshotChanged(row,live))return row;
  changed=true;
  return {...row,...live,isProtected:row.isProtected,protectedAt:row.protectedAt};
 });
 return changed||liveById.size?[...liveById.values(),...merged]:pageRows;
}

export function mergeRecentRows<T extends {id:number}>(
 existing:T[]|undefined,
 recent:T[]|undefined,
):T[]{
 if(!recent?.length)return existing||[];
 const recentIds=new Set(recent.map(row=>row.id));
 return [...recent,...(existing||[]).filter(row=>!recentIds.has(row.id))];
}

export function hasNewRecentRows<T extends {id:number}>(existing:T[]|undefined,recent:T[]|undefined):boolean{
 if(!recent?.length)return false;
 const known=new Set((existing||[]).map(row=>row.id));
 return recent.some(row=>!known.has(row.id));
}

export function stabilizeEncounterArchive(
 previous:DamageEncounter[],
 current:DamageEncounter[],
):DamageEncounter[]{
 const previousById=new Map(previous.map(row=>[row.id,row]));
 const stable=current.map(row=>{
  const prior=previousById.get(row.id);
  return row.outcome==="active"&&prior?.outcome==="active"?prior:row;
 });
 return stable.length===previous.length&&stable.every((row,index)=>row===previous[index])?previous:stable;
}

export function buildLiveDpsSeries(
 events:MomentumInput[],
 character:string,
 startedAt:string,
 endSecond:number,
 horizon=30,
 rollingWindow=5,
):LiveDpsPoint[]{
 const end=Math.max(0,Math.floor(endSecond)),start=Math.max(0,end-horizon),origin=timestamp(startedAt);
 const window=Math.max(1,Math.floor(rollingWindow)),firstNeeded=Math.max(0,start-window+1),mine=character.toLowerCase();
 const buckets=new Map<number,{group:number;me:number}>();
 for(const event of events){
  // A fractional timestamp contributes at the first integer second at or after it.
  const second=Math.ceil(Math.max(0,(timestamp(event.happenedAt)-origin)/1000));
  if(second<firstNeeded||second>end)continue;
  const bucket=buckets.get(second)||{group:0,me:0};
  const damage=attributedDamage(event,mine);
  bucket.group+=damage.group;bucket.me+=damage.me;
  buckets.set(second,bucket);
 }
 let group=0,me=0;
 const add=(second:number,multiplier:number)=>{const bucket=buckets.get(second);if(bucket){group+=bucket.group*multiplier;me+=bucket.me*multiplier}};
 for(let second=firstNeeded;second<start;second++)add(second,1);
 return Array.from({length:end-start+1},(_,index)=>{
  const second=start+index;
  if(index>0)add(second-window,-1);
  add(second,1);
  const divisor=Math.max(1,Math.min(window,second+1));
  return{second,group:group/divisor,me:me/divisor};
 });
}

export function dpsMomentum(points:LiveDpsPoint[],key:"group"|"me"):"rising"|"steady"|"falling"{
 if(points.length<2)return"steady";
 const current=points[points.length-1][key],prior=points[Math.max(0,points.length-6)][key],threshold=Math.max(1,prior*.08);
 return current>prior+threshold?"rising":current<prior-threshold?"falling":"steady";
}

export function buildDamageBurstSeries(
 events:MomentumInput[],
 character:string,
 startedAt:string,
 endSecond:number,
 horizon=30,
):DamageBurstPoint[]{
 const end=Math.max(0,Math.floor(endSecond)),start=Math.max(0,end-horizon+1),origin=timestamp(startedAt);
 const points=Array.from({length:end-start+1},(_,index)=>({second:start+index,group:0,me:0})),mine=character.toLowerCase();
 for(const event of events){
  const second=Math.floor(Math.max(0,(timestamp(event.happenedAt)-origin)/1000));
  if(second<start||second>end)continue;
  const point=points[second-start];
  const damage=attributedDamage(event,mine);
  point.group+=damage.group;point.me+=damage.me;
 }
 return points;
}

export function selectLiveEncounters(
 rows:DamageEncounter[],
 activeCharacter:string|undefined,
 seenAt:ReadonlyMap<number,number>,
 now:number,
 closed:number[],
 ttl=31000,
):DamageEncounter[]{
 return rows
  .filter(row=>(!activeCharacter||row.character.toLowerCase()===activeCharacter.toLowerCase())&&!closed.includes(row.id)&&now-(seenAt.get(row.id)||0)<=ttl)
  .sort((a,b)=>(seenAt.get(b.id)||0)-(seenAt.get(a.id)||0));
}

export interface ObservedFight {signature:string;seenAt:number}

/** Archive imports must not appear as thousands of new live fight cards.
 * Previously observed fights can continue through their kill/idle transition. */
export function observeLiveFightRows(rows:DamageEncounter[],previous:ReadonlyMap<number,ObservedFight>,now:number):Map<number,ObservedFight>{
 const next=new Map<number,ObservedFight>();
 for(const row of rows){
  const prior=previous.get(row.id),age=Math.abs(now-timestamp(row.lastDamageAt));
  // An old, completed encounter discovered by a history scan is not live.
  if(!prior&&row.outcome!=="active"&&age>30000)continue;
  const signature=[row.hitCount,row.totalDamage,row.incomingHitCount||0,row.incomingDamage||0,row.lastDamageAt,row.trackedSpells?.[0]?.id||0,row.outcome].join(":");
  const recentlySeen=Boolean(prior?.seenAt&&now-prior.seenAt<=31000);
  if(prior?.signature===signature){if(recentlySeen||row.outcome==="active")next.set(row.id,prior);continue}
  const seenAt=age<=30000||recentlySeen||(prior&&row.outcome==="active")?now:0;
  if(seenAt||row.outcome==="active")next.set(row.id,{signature,seenAt});
 }
 return next;
}

export function sortLiveEncountersByPlayerTarget(
 rows:DamageEncounter[],
 activeCharacter?:string,
 preferredEncounterId?:number,
):DamageEncounter[]{
 const outgoingAt=(row:DamageEncounter)=>{
  const character=(activeCharacter||row.character).toLowerCase();
  const participant=row.players.find(player=>player.name.toLowerCase()===character);
  return participant?timestamp(participant.lastDamageAt):0;
 };
 return [...rows].sort((a,b)=>{
  if(a.id===preferredEncounterId&&b.id!==preferredEncounterId)return -1;
  if(b.id===preferredEncounterId&&a.id!==preferredEncounterId)return 1;
  const aOutgoing=outgoingAt(a),bOutgoing=outgoingAt(b);
  if(Boolean(aOutgoing)!==Boolean(bOutgoing))return bOutgoing?1:-1;
  return bOutgoing-aOutgoing||timestamp(b.lastDamageAt)-timestamp(a.lastDamageAt)||b.id-a.id;
 });
}

export function focusedDamageEncounter<T extends {id:number}>(liveRows:readonly T[],allRows:readonly T[],retainedId?:number):T|undefined{
 return liveRows[0]??allRows.find(row=>row.id===retainedId);
}
export function preferredDamageTargetId(settings:Record<string,string>,activeCharacter?:string):number|undefined{
 if(!activeCharacter||settings.damage_target_character?.toLowerCase()!==activeCharacter.toLowerCase())return undefined;
 const id=Number(settings.damage_target_encounter_id);
 return Number.isSafeInteger(id)&&id>0?id:undefined;
}

export interface TimedClericHealCall extends ClericHealCall {
 session:number;
 gapSeconds?:number;
 clericGapSeconds?:number;
}

export function buildClericChainTimeline(
 calls:ClericHealCall[],
 sessionGapSeconds=15,
 hardBoundaries:number[]=[],
):TimedClericHealCall[]{
 const ordered=[...calls].sort((a,b)=>timestamp(a.happenedAt)-timestamp(b.happenedAt)||a.id-b.id);
 let session=0,lastOverall:number|undefined,lastCharacter:string|undefined;
 const lastByCleric=new Map<string,number>();
 return ordered.map(call=>{
  const current=timestamp(call.happenedAt),character=call.character.toLowerCase();
  const characterChanged=lastCharacter!==undefined&&lastCharacter!==character;
  const crossedBoundary=lastOverall!==undefined&&hardBoundaries.some(boundary=>boundary>lastOverall!&&boundary<=current);
  const rawGap=lastOverall===undefined||characterChanged?undefined:Math.max(0,(current-lastOverall)/1000);
  if(characterChanged||crossedBoundary||(rawGap!==undefined&&rawGap>sessionGapSeconds)){
   session++;
   lastByCleric.clear();
  }
  const clericKey=call.clericName.toLowerCase(),lastCleric=lastByCleric.get(clericKey);
  const result:TimedClericHealCall={
   ...call,
   session,
   gapSeconds:!crossedBoundary&&rawGap!==undefined&&rawGap<=sessionGapSeconds?rawGap:undefined,
   clericGapSeconds:lastCleric===undefined?undefined:Math.max(0,(current-lastCleric)/1000),
  };
  lastOverall=current;
  lastCharacter=character;
  lastByCleric.set(clericKey,current);
  return result;
 });
}

export function discordHealChainSummary(calls:TimedClericHealCall[],tankName?:string):string{
 if(!calls.length)return "**Complete Heal Chain Summary**\n_No active calls to summarize._";
 const ordered=[...calls].sort((a,b)=>timestamp(a.happenedAt)-timestamp(b.happenedAt)||a.id-b.id);
 const gaps=ordered.flatMap(call=>call.gapSeconds===undefined?[]:[call.gapSeconds]);
 const average=gaps.length?gaps.reduce((sum,gap)=>sum+gap,0)/gaps.length:0;
 const sortedGaps=[...gaps].sort((a,b)=>a-b);
 const median=gaps.length?(sortedGaps[Math.floor((gaps.length-1)/2)]+sortedGaps[Math.floor(gaps.length/2)])/2:0;
 const deviation=gaps.length?Math.sqrt(gaps.reduce((sum,gap)=>sum+(gap-average)**2,0)/gaps.length):0;
 const elapsedSeconds=Math.max(0,(timestamp(ordered.at(-1)!.happenedAt)-timestamp(ordered[0].happenedAt))/1000);
 const duration=elapsedSeconds>=60?`${Math.floor(elapsedSeconds/60)}m ${Math.round(elapsedSeconds%60)}s`:`${Math.round(elapsedSeconds)}s`;
 const healerCount=new Set(ordered.map(call=>call.clericName.toLowerCase())).size;
 const recent=ordered.slice(-12).map((call,index)=>`${index===0&&ordered.length>12?"... -> ":""}#${String(call.callNumber).padStart(3,"0")}${call.gapSeconds===undefined?" (start)":` (+${call.gapSeconds.toFixed(1)}s)`}`).join(" -> ");
 const range=gaps.length?`${Math.min(...gaps).toFixed(1)}s - ${Math.max(...gaps).toFixed(1)}s`:"Awaiting a second call";
 return [
  "**Complete Heal Chain Summary**",
  `**Tank:** ${tankName?.trim()||"Unknown tank"}`,
  `**${ordered.length} calls - ${healerCount} anonymous healer${healerCount===1?"":"s"} - ${duration} elapsed**`,
  `- Average gap: **${average.toFixed(1)}s**`,
  `- Median gap: **${median.toFixed(1)}s**`,
  `- Gap range: **${range}**`,
  `- Consistency: **+/- ${deviation.toFixed(1)}s**`,
  `- Gaps over 12s: **${gaps.filter(gap=>gap>12).length}**`,
  "",
  "**Recent cadence**",
  `\`${recent}\``,
 ].join("\n");
}
export function latestHealChainBoundary(
 _encounters:DamageEncounter[],
 _character:string|undefined,
 manualClearedAt:string|undefined,
):number{
 const manual=manualClearedAt?timestamp(manualClearedAt):Number.NaN;
 // A character can observe many simultaneous fights during a raid. Treating
 // every slain mob as the end of the CH chain hides valid calls whenever
 // unrelated trash dies. The live chain already has a 15-second inactivity
 // boundary, while this value represents only an explicit user clear.
 return Number.isFinite(manual)?manual:0;
}
