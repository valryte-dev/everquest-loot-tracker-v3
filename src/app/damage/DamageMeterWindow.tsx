import {useCallback,useEffect,useMemo,useRef,useState} from "react";
import {emit,listen} from "@tauri-apps/api/event";
import {getCurrentWindow} from "@tauri-apps/api/window";
import {WebviewWindow} from "@tauri-apps/api/webviewWindow";
import type {DamageEncounter,GlobalStatusSnapshot} from "../../shared/contracts";
import {getDamageMeterSnapshot,getGlobalStatus} from "../../shared/backend";
import {formatCombatClock,groupPlayerSpellMetrics,participantCombatSeconds,rankIncomingTargets,rankMeterPlayers,summarizeMeterPlayerEffects,summarizePlayerEffects} from "./meterModel";
import {useLiveEncounterQuery} from "./useLiveEncounterQuery";
import {useDirectSpellSnapshot} from "./useDirectSpellSnapshot";
import {focusedDamageEncounter,sortLiveEncountersByPlayerTarget} from "./model";
import {calculateProcDps,DamageFighterBars,spellEffectTitle,type DamageFighterBarRow} from "./DamageFighterBars";
import {DamageIncomingBars,IncomingDamageTotal} from "./DamageIncomingBars";
import {DamageProcSpellStack} from "./DamageProcSpellStack";
import {DamageTrendCharts} from "./DamageTrendCharts";
import {DamageUltraCompactMeter} from "./DamageUltraCompactMeter";
import {useChartFrameTelemetry} from "./chartTelemetry";

const isDesktop=()=>"__TAURI_INTERNALS__" in window;
const stamp=(value:string)=>Date.parse(value.includes("T")?value:value.replace(" ","T"));
const formatNumber=(value:number)=>Math.round(value).toLocaleString();
const LIVE_REFRESH_DEBOUNCE_MS=750;
type DamagePopoutView="ultra"|"full";
const currentFightView=():DamagePopoutView=>localStorage.getItem("current-fight-window-view")==="full"?"full":"ultra";
const currentFightWindowSize=(view:DamagePopoutView)=>{
 const compact=view==="ultra",prefix=compact?"current-fight-ultra":"current-fight-full";
 const width=Math.max(compact?360:560,Math.min(2400,Number(localStorage.getItem(`${prefix}-width`))||(compact?440:960)));
 const height=Math.max(compact?240:360,Math.min(1600,Number(localStorage.getItem(`${prefix}-height`))||(compact?520:760)));
 return{width,height};
};

export async function openDamageMeterWidget(){
 if(!isDesktop()){window.open("?widget=damage-meter","damage-meter","width=860,height=720");return}
 const existing=await WebviewWindow.getByLabel("damage-meter");
 if(existing){await existing.show();await existing.setFocus();return}
 const widget=new WebviewWindow("damage-meter",{
  url:"?widget=damage-meter",title:"EQ Damage Meter",width:860,height:720,
  minWidth:680,minHeight:420,resizable:true,alwaysOnTop:true,center:true,
 });
 await new Promise<void>((resolve,reject)=>{
  void widget.once("tauri://created",()=>resolve());
  void widget.once("tauri://error",event=>reject(new Error(String(event.payload))));
 });
}

export async function openCurrentFightWindow(){
 const view=currentFightView(),size=currentFightWindowSize(view);
 if(!isDesktop()){window.open("?widget=current-fight","current-fight",`width=${size.width},height=${size.height},resizable=yes`);return}
 const existing=await WebviewWindow.getByLabel("current-fight");
 if(existing){await existing.show();await existing.setFocus();return}
 const widget=new WebviewWindow("current-fight",{
  url:"?widget=current-fight",title:"EQ Current Fight",width:size.width,height:size.height,
  minWidth:360,minHeight:240,resizable:true,alwaysOnTop:true,center:true,
 });
 await new Promise<void>((resolve,reject)=>{
  void widget.once("tauri://created",()=>resolve());
  void widget.once("tauri://error",event=>reject(new Error(String(event.payload))));
 });
}

export async function closeCurrentFightWindow(){
 if(!isDesktop())return;
 const existing=await WebviewWindow.getByLabel("current-fight");
 if(existing)await existing.close();
}

type Activity={signature:string;seenAt:number};

export function DamageMeterWindow({focusCurrent=false}:{focusCurrent?:boolean}){
 const[data,setData]=useState<GlobalStatusSnapshot|null>(null);
 const[error,setError]=useState("");
 const[now,setNow]=useState(Date.now());
 const[onTop,setOnTop]=useState(true),[retainedFightId,setRetainedFightId]=useState<number>();
 const[popoutView,setPopoutView]=useState<DamagePopoutView>(()=>focusCurrent?currentFightView():"full");
 const[activity,setActivity]=useState<Map<number,Activity>>(()=>new Map());
 const refreshing=useRef(false),refreshQueued=useRef(false),refreshTimer=useRef<number|undefined>(undefined),fastSummary=useRef(false);
 const refresh=useCallback(async()=>{
  refreshQueued.current=true;
  if(refreshing.current)return;
  refreshing.current=true;
  try{
   while(refreshQueued.current){
    refreshQueued.current=false;
    const next=await getGlobalStatus();
    fastSummary.current=next.damageEncounters.some(row=>row.outcome==="active"&&row.liveChartCached);
    const current=Date.now();
    setData(next);
    setActivity(previous=>{
     const updated=new Map<number,Activity>();
     next.damageEncounters.forEach(row=>{
      const signature=[row.hitCount,row.totalDamage,row.incomingHitCount||0,row.incomingDamage||0,row.lastDamageAt,row.trackedSpells?.[0]?.id||0].join(":");
      const prior=previous.get(row.id);
      if(!prior||prior.signature!==signature){
       const recent=Math.abs(current-stamp(row.lastDamageAt))<=30000;
       updated.set(row.id,{signature,seenAt:prior||recent?current:0});
      }else updated.set(row.id,prior);
     });
     return updated;
    });
    document.documentElement.dataset.theme=next.theme||"midnight";
    setError("");
   }
  }catch(reason){setError(String(reason))}
  finally{refreshing.current=false;if(refreshQueued.current)void refresh()}
 },[]);
 useEffect(()=>{
  void refresh();
  const clock=window.setInterval(()=>setNow(Date.now()),1000);
  const fallback=window.setInterval(()=>void refresh(),10000);
  let stopLive:(()=>void)|undefined,stopData:(()=>void)|undefined;
  const schedule=()=>{if(refreshTimer.current!==undefined)return;refreshTimer.current=window.setTimeout(()=>{refreshTimer.current=undefined;void refresh()},fastSummary.current?250:LIVE_REFRESH_DEBOUNCE_MS)};
  if(isDesktop()){
   void listen<string[]>("live-log-changed",event=>{if(event.payload.includes("damage")||event.payload.includes("shell"))schedule()}).then(unlisten=>stopLive=unlisten);
   void listen<string>("data-changed",event=>{if(event.payload==="damage.summary"||event.payload==="damage.dot-tick"||event.payload.startsWith("damageTracker."))schedule()}).then(unlisten=>stopData=unlisten);
  }
  return()=>{window.clearTimeout(refreshTimer.current);refreshTimer.current=undefined;window.clearInterval(clock);window.clearInterval(fallback);stopLive?.();stopData?.()}
 },[refresh]);
 const liveFights=useMemo(()=>{
  if(!data)return[];
  const character=data.activeCharacter?.toLowerCase();
  const filtered=data.damageEncounters.filter(row=>{
   const seenAt=activity.get(row.id)?.seenAt||0;
   return seenAt>0&&now-seenAt<=30000&&(!character||row.character.toLowerCase()===character);
  });
  const preferred=data.preferredTargetCharacter?.toLowerCase()===character?data.preferredTargetEncounterId:undefined;
  return sortLiveEncountersByPlayerTarget(filtered,character,preferred);
 },[activity,data,now]);
 useEffect(()=>{if(focusCurrent&&liveFights[0])setRetainedFightId(liveFights[0].id)},[focusCurrent,liveFights]);
 useEffect(()=>{if(!focusCurrent)return;const closing=()=>{if(isDesktop())void emit("current-fight-window-closed")},rememberSize=()=>{const prefix=popoutView==="ultra"?"current-fight-ultra":"current-fight-full";localStorage.setItem(`${prefix}-width`,String(window.outerWidth));localStorage.setItem(`${prefix}-height`,String(window.outerHeight))};window.addEventListener("beforeunload",closing);window.addEventListener("resize",rememberSize);return()=>{window.removeEventListener("beforeunload",closing);window.removeEventListener("resize",rememberSize)}},[focusCurrent,popoutView]);
 const focused=focusCurrent?focusedDamageEncounter(liveFights,data?.damageEncounters||[],retainedFightId):undefined;
 const fights=focusCurrent?(focused?[focused]:[]):liveFights;
 useChartFrameTelemetry(focusCurrent?"current-fight":"damage-meter",fights.length>0);
 const toggleTop=async()=>{
  const next=!onTop;
  if(isDesktop())await getCurrentWindow().setAlwaysOnTop(next);
  setOnTop(next);
 };
 const selectPopoutView=(view:DamagePopoutView)=>{localStorage.setItem("current-fight-window-view",view);setPopoutView(view)};
 return <main className={"damage-meter-window"+(focusCurrent&&popoutView==="ultra"?" is-ultra":"")}>
  <header className="damage-meter-toolbar">
   <div><span>{focusCurrent?"Undocked current fight":"Live widget"}</span><strong>{focusCurrent?"EQ Current Fight":"EQ Damage Meter"}</strong><small>{fights[0]?`${fights[0].character} vs. ${fights[0].mobName}`:data?.activeCharacter||"Waiting for a character"}</small></div>
   <div className="damage-meter-toolbar-actions">{focusCurrent&&<div className="damage-popout-view-toggle" aria-label="Popout density"><button type="button" className={popoutView==="ultra"?"active":""} onClick={()=>selectPopoutView("ultra")}>Ultra</button><button type="button" className={popoutView==="full"?"active":""} onClick={()=>selectPopoutView("full")}>Full</button></div>}<label className="meter-top-toggle"><input type="checkbox" checked={onTop} onChange={()=>void toggleTop()}/><span>On top</span></label></div>
  </header>
  {error&&<div className="meter-error">{error}</div>}
  {fights.length?<section className="damage-meter-fights">{fights.map(row=><DamageMeterPanel key={row.id} row={row} now={now} ultraCompact={focusCurrent&&popoutView==="ultra"}/>)}</section>:<section className="meter-waiting"><div><i/><strong>Listening for combat</strong><small>The window will stay open and follow the preferred or active fight.</small></div></section>}
 </main>;
}

export function DamageMeterPanel({row,now,embedded=false,ultraCompact=false}:{row:DamageEncounter;now:number;embedded?:boolean;ultraCompact?:boolean}){
 const previousShares=useRef(new Map<string,number>());
 const encounterEnd=row.outcome==="active"?now:stamp(row.lastDamageAt);
 const duration=Math.max(1,Math.floor((encounterEnd-stamp(row.startedAt))/1000));
 const players=rankMeterPlayers(row.players,row.totalDamage,encounterEnd);
 const names=players.slice(0,6).map(player=>player.name);
 const meter=useLiveEncounterQuery(row.id,[row.hitCount,row.totalDamage,row.spellDamage,row.lastDamageAt,row.procCount||0,row.outcome,names.join("|")].join(":"),!ultraCompact,row.outcome==="active"&&row.liveChartCached?250:row.players.length>=40||row.hitCount>=2000?750:500,async id=>({...(await getDamageMeterSnapshot(id,names,false)),names}),row.outcome==="active");
 const directSpells=useDirectSpellSnapshot(row,!ultraCompact);
 const incomingTargets=rankIncomingTargets(row.damageTargets||[]);
 const shares=new Map(previousShares.current);
 const effectsByPlayer=useMemo(()=>{const grouped=groupPlayerSpellMetrics(row.spellMetrics||[]),totals=summarizeMeterPlayerEffects(row,directSpells?.directSpells||[],grouped);return new Map(row.players.map(player=>{
  const metrics=grouped.get(player.name.trim().toLowerCase())||[];
  return [player.name.toLowerCase(),{effects:totals.get(player.name.trim().toLowerCase())||summarizePlayerEffects(row,[],player.name),title:spellEffectTitle(metrics)}] as const;
 }))},[row.players,row.spellMetrics,directSpells?.directSpells]);
 useEffect(()=>{previousShares.current=new Map(players.map(player=>[player.name,player.contribution]))},[row.totalDamage,row.hitCount]);
 const incomingByName=useMemo(()=>new Map((row.damageTargets||[]).map(target=>[target.name.toLowerCase(),target.totalDamage])),[row.damageTargets]);
 const fighterRows:DamageFighterBarRow[]=players.map(player=>{
  const mine=player.name.toLowerCase()===row.character.toLowerCase();
  const prior=shares.get(player.name);
  const effects=effectsByPlayer.get(player.name.toLowerCase());
  const fighterEffects=effects?.effects||summarizePlayerEffects(row,[],player.name);
  return {
   name:player.name,rank:player.rank,totalDamage:player.totalDamage,dps:player.dps,liveDps:player.liveDps,
   procDps:calculateProcDps(fighterEffects,Math.max(1,participantCombatSeconds(player,encounterEnd))),
   combatSeconds:participantCombatSeconds(player,encounterEnd),contribution:player.contribution,
   contributionDelta:prior===undefined?0:player.contribution-prior,
   incomingDamage:incomingByName.get(player.name.toLowerCase())||0,
   mine,combatTimeTitle:`DPS clock started with first landed damage at ${player.firstDamageAt}`,
   effects:fighterEffects,effectsTitle:effects?.title,
  };
 });
 if(ultraCompact)return <DamageUltraCompactMeter row={row} durationSeconds={duration} fighters={fighterRows}/>;
 return <article className={"meter-fight"+(embedded?" is-embedded":"")}>
  {!embedded&&<header>
   <div><span className="meter-pulse"><i/>{row.outcome==="active"?"Live":"Recent"}</span><h2 title={row.mobName}>{row.mobName}</h2><small>Combat {formatCombatClock(duration)} | {row.character}{row.weapons.length?" | Last known weapon snapshot: "+row.weapons.join(" / "):""}</small></div>
   <div className="meter-group-totals"><span>{(row.totalDamage/duration).toFixed(1)}</span><small>Group DPS</small><strong>{formatNumber(row.totalDamage)} DMG</strong><em>{row.procCount||0} PROC / {formatNumber(row.dotDamage||0)} DOT</em></div>
  </header>}
  <div className="meter-comparison-grid">
   <section className="meter-ranking-panel outgoing"><header><div><span>Outgoing</span><strong>Damage dealt</strong></div><b>{formatNumber(row.totalDamage)}</b></header><DamageFighterBars fighters={fighterRows}/></section>
   <section className="meter-ranking-panel incoming"><header><div><span>Incoming</span><strong>Damage taken</strong></div><IncomingDamageTotal totalDamage={row.incomingDamage||0} durationSeconds={duration}/></header><DamageIncomingBars targets={incomingTargets} activeCharacter={row.character}/></section>
  </div>
  <DamageProcSpellStack row={row} directSpells={directSpells?.directSpellBreakdown}/>
  {meter&&<DamageTrendCharts cumulative={meter.cumulative} recent={meter.timeline} names={meter.names} durationSeconds={duration}/>}
 </article>;
}
