import {useEffect,useId,useRef,useState,type ReactNode} from "react";
import {createPortal} from "react-dom";
import {getWardrobeCatalogItem} from "../../shared/backend";
import type {QuestUsage,WardrobeCatalogItem} from "../../shared/contracts";

type LoadState={kind:"idle"}|{kind:"loading"}|{kind:"ready";item:WardrobeCatalogItem|null}|{kind:"error"};
type Stat={label:string;value:number;signed?:boolean};

const cache=new Map<string,Promise<WardrobeCatalogItem|null>>();
const SLOT_LABELS:[number,string][]=[
 [2,"EAR"],[4,"HEAD"],[8,"FACE"],[16,"EAR"],[32,"NECK"],[64,"SHOULDERS"],[128,"ARMS"],[256,"BACK"],
 [512,"WRIST"],[1024,"WRIST"],[2048,"RANGE"],[4096,"HANDS"],[8192,"PRIMARY"],[16384,"SECONDARY"],
 [32768,"FINGER"],[65536,"FINGER"],[131072,"CHEST"],[262144,"LEGS"],[524288,"FEET"],[1048576,"WAIST"],[2097152,"AMMO"],
];
const CLASS_LABELS:[number,string][]=[[1,"WAR"],[2,"CLR"],[4,"PAL"],[8,"RNG"],[16,"SHD"],[32,"DRU"],[64,"MNK"],[128,"BRD"],[256,"ROG"],[512,"SHM"],[1024,"NEC"],[2048,"WIZ"],[4096,"MAG"],[8192,"ENC"]];
const RACE_LABELS:[number,string][]=[[1,"HUM"],[2,"BAR"],[4,"ERU"],[8,"ELF"],[16,"HIE"],[32,"DEF"],[64,"HEF"],[128,"DWF"],[256,"TRL"],[512,"OGR"],[1024,"HFL"],[2048,"GNM"],[4096,"IKS"]];

const labelsForMask=(mask:number,labels:[number,string][],allMask:number)=>mask===allMask?"ALL":labels.filter(([bit])=>(mask&bit)!==0).map(([,label])=>label).join(" ")||"None";
export const itemSlots=(mask:number)=>[...new Set(SLOT_LABELS.filter(([bit])=>(mask&bit)!==0).map(([,label])=>label))].join(" ")||"UNKNOWN";
export const itemClasses=(mask:number)=>labelsForMask(mask,CLASS_LABELS,16383);
export const itemRaces=(mask:number)=>labelsForMask(mask,RACE_LABELS,8191);
export function itemStats(item:WardrobeCatalogItem):{core:Stat[];attributes:Stat[];resists:Stat[];special:Stat[]}{
 const present=(rows:Stat[])=>rows.filter(row=>row.value!==0);
 return{
  core:present([{label:"AC",value:item.ac},{label:"HP",value:item.hp,signed:true},{label:"MANA",value:item.mana,signed:true}]),
  attributes:present([{label:"STR",value:item.strength,signed:true},{label:"STA",value:item.stamina,signed:true},{label:"AGI",value:item.agility,signed:true},{label:"DEX",value:item.dexterity,signed:true},{label:"INT",value:item.intelligence,signed:true},{label:"WIS",value:item.wisdom,signed:true},{label:"CHA",value:item.charisma,signed:true}]),
  resists:present([{label:"SV MAGIC",value:item.magicResist,signed:true},{label:"SV FIRE",value:item.fireResist,signed:true},{label:"SV COLD",value:item.coldResist,signed:true},{label:"SV DISEASE",value:item.diseaseResist,signed:true},{label:"SV POISON",value:item.poisonResist,signed:true}]),
  special:present([{label:"ATK",value:item.attack,signed:true},{label:"HASTE",value:item.haste,signed:true},{label:"MANA REGEN",value:item.manaRegen,signed:true},{label:"DAMAGE SHIELD",value:item.damageShield,signed:true}]),
 };
}

export const itemHoverCacheKey=(itemId:number|undefined,itemName:string)=>`${itemId??"none"}:${itemName.trim().toLocaleLowerCase()}`;
const requestItem=(itemId:number|undefined,itemName:string)=>{
 const key=itemHoverCacheKey(itemId,itemName);
 let request=cache.get(key);
 if(!request){request=getWardrobeCatalogItem(itemId,itemName);cache.set(key,request);request.catch(()=>cache.delete(key))}
 return request;
};
const iconPath=(iconId?:number)=>iconId&&iconId>0?`/item-icons/Item_${iconId}.png`:undefined;
const pp=(value?:number)=>value&&value>0?`${Math.round(value).toLocaleString()} pp`:"No market estimate";

export interface ItemHoverIdentity {itemName:string;itemId?:number;iconId?:number;valuePp?:number;details?:WardrobeCatalogItem;questUses?:QuestUsage[]}
export interface ItemHoverProps extends ItemHoverIdentity {children:ReactNode;focusable?:boolean;className?:string;title?:string;accessibleLabel?:string}

export function ItemHover({itemName,itemId,iconId,valuePp,details,questUses=[],children,focusable=true,className="",title,accessibleLabel}:ItemHoverProps){
 const mounted=useRef(true);
 const[state,setState]=useState<LoadState>(details?{kind:"ready",item:details}:{kind:"idle"});
 useEffect(()=>{mounted.current=true;return()=>{mounted.current=false}},[]);
 useEffect(()=>setState(details?{kind:"ready",item:details}:{kind:"idle"}),[details,itemId,itemName]);
 const load=()=>{
  if(state.kind==="idle"&&!details){setState({kind:"loading"});requestItem(itemId,itemName).then(item=>{if(mounted.current)setState({kind:"ready",item})}).catch(()=>{if(mounted.current)setState({kind:"error"})})}
 };
 return <HoverCard className={className} focusable={focusable} title={title} accessibleLabel={accessibleLabel} onShow={load} content={()=><ItemCard name={itemName} itemId={itemId} iconId={iconId} valuePp={valuePp} questUses={questUses} state={state}/>}>{children}</HoverCard>;
}

function HoverCard({children,content,onShow,focusable=true,className="",title,accessibleLabel}:{children:ReactNode;content:()=>ReactNode;onShow?:()=>void;focusable?:boolean;className?:string;title?:string;accessibleLabel?:string}){
 const anchor=useRef<HTMLSpanElement>(null);
 const[visible,setVisible]=useState(false);
 const[position,setPosition]=useState({top:0,left:0});
 const show=()=>{
  const rect=anchor.current?.getBoundingClientRect();
  if(rect){const below=rect.bottom+8;const top=below+430<=window.innerHeight?below:Math.max(12,rect.top-438);setPosition({top,left:Math.max(12,Math.min(rect.left,window.innerWidth-412))})}
  setVisible(true);
  onShow?.();
 };
 return <span ref={anchor} className={`item-hover-anchor ${className}`.trim()} title={title} aria-label={accessibleLabel} tabIndex={focusable?0:undefined} onMouseEnter={show} onMouseLeave={()=>setVisible(false)} onFocus={show} onBlur={()=>setVisible(false)} onKeyDown={event=>{if(event.key==="Escape")setVisible(false)}}>
  {children}
  {visible&&createPortal(<aside className="item-popover" style={position} role="tooltip">{content()}</aside>,document.body)}
 </span>;
}

const categoryLabel=(category:QuestUsage["category"])=>category==="plane_of_sky"?"Plane of Sky":category==="velious_armor"?"Velious armor":"Epic quest";
const questTitle=(usage:QuestUsage)=>usage.rewardName&&usage.rewardName!==usage.questName?`${usage.questName} → ${usage.rewardName}`:usage.questName;
const hasRewardItem=(usage:QuestUsage)=>!!usage.rewardName&&(usage.category!=="velious_armor"||usage.rewardItemId!=null);

export function QuestItemLabel({children,questUses=[]}:{children:ReactNode;questUses?:QuestUsage[]}){
 if(!questUses.length)return <>{children}</>;
 const [first,...rest]=questUses;
 const label=rest.length?`${first.questName} +${rest.length}`:first.questName;
 const title=questUses.map(usage=>`${usage.className} · ${usage.questName}: ${usage.rewardName||"Reward not listed"}`).join("\n");
 return <span className="quest-item-label">{children}<small><b>Quest piece</b>{!rest.length&&hasRewardItem(first)
  ?<ItemHover itemName={first.rewardName} itemId={first.rewardItemId} iconId={first.rewardIconId} className="quest-reward-trigger" accessibleLabel={title}>{label}</ItemHover>
  :<QuestRewardPicker questUses={questUses} label={label} accessibleLabel={title}/>}</small></span>;
}

function QuestRewardPicker({questUses,label,accessibleLabel}:{questUses:QuestUsage[];label:string;accessibleLabel:string}){
 const panelId=useId();
 const trigger=useRef<HTMLButtonElement>(null),panel=useRef<HTMLElement>(null),closeButton=useRef<HTMLButtonElement>(null);
 const suppressFocusPreview=useRef(false);
 const [hovered,setHovered]=useState(false),[pinned,setPinned]=useState(false);
 const [position,setPosition]=useState({top:0,left:0});
 const [selectedId,setSelectedId]=useState<number>();
 const selected=questUses.find(usage=>usage.entryId===selectedId);
 const openAtTrigger=()=>{
  const rect=trigger.current?.getBoundingClientRect();
  if(rect)setPosition({top:Math.max(12,Math.min(rect.bottom+8,window.innerHeight-480)),left:Math.max(12,Math.min(rect.left,window.innerWidth-412))});
 };
 const dismiss=()=>{
  setPinned(false);
  setHovered(false);
  if(document.activeElement!==trigger.current){
   suppressFocusPreview.current=true;
   trigger.current?.focus();
   suppressFocusPreview.current=false;
  }
 };
 useEffect(()=>{
  if(!pinned)return;
  closeButton.current?.focus();
  const outside=(event:PointerEvent)=>{
   const target=event.target;
   if(target instanceof Node&&!panel.current?.contains(target)&&!trigger.current?.contains(target)){
    setPinned(false);
    setHovered(false);
   }
  };
  document.addEventListener("pointerdown",outside);
  return()=>document.removeEventListener("pointerdown",outside);
 },[pinned]);
 return <>
  <button type="button" ref={trigger} className="item-hover-anchor quest-reward-trigger quest-reward-picker-button" aria-label={accessibleLabel}
   aria-haspopup="dialog" aria-expanded={pinned} aria-controls={pinned?panelId:undefined}
   onMouseEnter={()=>{if(!pinned){openAtTrigger();setHovered(true)}}} onMouseLeave={()=>setHovered(false)}
   onFocus={()=>{if(!pinned&&!suppressFocusPreview.current){openAtTrigger();setHovered(true)}}} onBlur={()=>setHovered(false)}
   onKeyDown={event=>{if(event.key==="Escape")dismiss()}}
   onClick={event=>{event.stopPropagation();if(pinned)dismiss();else{openAtTrigger();setHovered(false);setPinned(true)}}}>{label}</button>
  {pinned?createPortal(<section ref={panel} id={panelId} role="dialog" aria-label="Quest rewards" className="item-popover item-card quest-reward-picker" style={position}
   onClick={event=>event.stopPropagation()} onKeyDown={event=>{if(event.key==="Escape"){event.stopPropagation();dismiss()}}}>
   <div className="quest-reward-picker-header"><strong>Quest rewards</strong><button type="button" ref={closeButton} aria-label="Close quest rewards" onClick={dismiss}>×</button></div>
   <div className="quest-reward-options">{questUses.map(usage=><button key={usage.entryId} type="button" aria-pressed={selectedId===usage.entryId} onClick={()=>setSelectedId(usage.entryId)}>
    <small>{usage.questName}</small><strong>{usage.rewardName||"Reward not listed"}</strong>
   </button>)}</div>
   {selected?<QuestRewardDetails key={selected.entryId} usage={selected}/>:<p className="quest-reward-prompt">Select a reward to see its item details.</p>}
  </section>,document.body):hovered&&createPortal(<aside className="item-popover" style={position} role="tooltip">
   <div className="item-card quest-reward-list"><QuestUsageSection questUses={questUses} heading="Quest rewards"/><p className="quest-reward-prompt">Click to keep open and inspect rewards.</p></div>
  </aside>,document.body)}
 </>;
}

function QuestRewardDetails({usage}:{usage:QuestUsage}){
 const {rewardName,rewardItemId,rewardIconId}=usage;
 const canLoad=hasRewardItem(usage);
 const [state,setState]=useState<LoadState>(canLoad?{kind:"loading"}:{kind:"idle"});
 useEffect(()=>{
  if(!canLoad)return;
  let active=true;
  requestItem(rewardItemId,rewardName).then(item=>{if(active)setState({kind:"ready",item})}).catch(()=>{if(active)setState({kind:"error"})});
  return()=>{active=false};
 },[canLoad,rewardItemId,rewardName]);
 if(!canLoad)return <p className="quest-reward-prompt">{[usage.className,usage.faction,usage.slot].filter(Boolean).join(" / ")}. No exact reward item is listed in the catalog.</p>;
 return <ItemCard name={rewardName} itemId={rewardItemId} iconId={rewardIconId} questUses={[]} state={state}/>;
}

function QuestUsageSection({questUses,heading}:{questUses:QuestUsage[];heading?:string}){
 if(!questUses.length)return null;
 return <section className="item-quest-uses"><strong>{heading??`Used for ${questUses.length} quest${questUses.length===1?"":"s"}`}</strong>{questUses.map(usage=><p key={`${usage.entryId}:${usage.questName}`}><b>{heading?usage.questName:`${categoryLabel(usage.category)} · ${usage.className}`}</b><span>{heading?usage.rewardName||"Reward not listed":questTitle(usage)}</span>{(usage.slot||usage.faction)&&<em>{[usage.faction,usage.slot].filter(Boolean).join(" · ")}</em>}</p>)}</section>;
}

function ItemCard({name,itemId,iconId,valuePp,questUses,state}:{name:string;itemId?:number;iconId?:number;valuePp?:number;questUses:QuestUsage[];state:LoadState}){
 if(state.kind==="loading")return <div className="item-popover-status"><i/><span>Loading item details...</span></div>;
 const item=state.kind==="ready"?state.item:null;
 const icon=iconPath(item?.iconId||iconId);
 if(!item)return <div className="item-card item-card-basic"><header>{icon?<img src={icon} alt=""/>:<i>?</i>}<div><small>EverQuest item</small><strong>{name}</strong></div></header><QuestUsageSection questUses={questUses}/><footer><span>{itemId?`Item ID ${itemId}`:"Catalog details unavailable"}</span><b>{pp(valuePp)}</b></footer></div>;
 const stats=itemStats(item);
 const effects=[["Effect",item.wornName],["Focus",item.focusName],["Click",item.clickName],["Proc",item.procName]].filter((row):row is string[]=>Boolean(row[1]));
 const renderStats=(rows:Stat[])=><div className="item-stat-line">{rows.map(row=><span key={row.label}><b>{row.label}</b> {row.signed&&row.value>0?"+":""}{row.value}</span>)}</div>;
 return <div className="item-card">
  <header>{icon?<img src={icon} alt=""/>:<i>?</i>}<div><small>Project 1999 item</small><strong>{item.name}</strong><span>{item.setNames.length?item.setNames.join(" / "):"Equipment"}</span></div></header>
  <section className="item-primary-stats"><p><b>Slot:</b> {itemSlots(item.slots)}</p>{stats.core.length>0&&renderStats(stats.core)}{item.damage>0&&<div className="item-stat-line"><span><b>DMG</b> {item.damage}</span><span><b>Delay</b> {item.delay}</span><span><b>Ratio</b> {(item.damage/Math.max(1,item.delay)).toFixed(2)}</span></div>}</section>
  {(stats.attributes.length>0||stats.resists.length>0||stats.special.length>0)&&<section className="item-stat-groups">{stats.attributes.length>0&&renderStats(stats.attributes)}{stats.resists.length>0&&renderStats(stats.resists)}{stats.special.length>0&&renderStats(stats.special)}</section>}
  {effects.length>0&&<section className="item-effects">{effects.map(([label,value])=><p key={label}><b>{label}:</b> {value}</p>)}</section>}
  <section className="item-usable"><p><b>Class:</b> {itemClasses(item.classes)}</p><p><b>Race:</b> {itemRaces(item.races)}</p></section>
  <QuestUsageSection questUses={questUses}/>
  <footer><span>ID {item.peqId||item.id} / WT {(item.weight/10).toFixed(1)}</span><b>{pp(valuePp)}</b></footer>
 </div>;
}
