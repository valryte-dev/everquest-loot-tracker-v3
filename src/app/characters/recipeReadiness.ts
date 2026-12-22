import type {CompoundTemplateComponent,InventoryItem,MasterItem} from "../../shared/contracts";
import {normalizeTemplate} from "../compounds/model";
import {BUILTIN_COMPOUND_TEMPLATES} from "../compounds/recipes";

export interface RecipeReadyToon{character:string;craftableCopies:number}
export interface RecipeRequirement{itemName:string;itemId:number|null;quantity:number;available:number}
export interface RecipeReadinessResult{missing:string[];craftableCopies:number;completeToons:RecipeReadyToon[];requirements:RecipeRequirement[]}

const normalized=(value:string)=>value.trim().toLocaleLowerCase().replace(/[\x60\u2018\u2019]/g,"'").replace(/\s+/g," ");

// Saved template JSON has both legacy string components and modern structured
// components. Use the same compatibility normalizer as the compound editor.
export function buildRecipeCatalog(saved:unknown,items:MasterItem[]):Record<string,CompoundTemplateComponent[]>{
 const templates=Array.isArray(saved)?saved.map(value=>normalizeTemplate(value,items)).filter(template=>template.name&&template.components.length):[];
 return Object.fromEntries([...BUILTIN_COMPOUND_TEMPLATES,...templates].map(template=>[template.name,template.components]));
}

export function buildRecipeReadiness(parts:readonly (string|CompoundTemplateComponent)[],inventory:InventoryItem[]):RecipeReadinessResult{
 const requirements=new Map<string,Omit<RecipeRequirement,"available">>();
 for(const part of parts){
  const itemName=typeof part==="string"?part:part.itemName;
  const itemId=typeof part==="string"?null:part.itemId;
  const quantity=typeof part==="string"?1:Math.max(1,Math.floor(part.required));
  const nameKey=normalized(itemName);
  if(!nameKey)continue;
  const key=itemId==null?`name:${nameKey}`:`id:${itemId}`,current=requirements.get(key);
  requirements.set(key,{itemName:current?.itemName||itemName,itemId,quantity:(current?.quantity||0)+quantity});
 }
 const byName=new Map<string,string[]>();
 for(const [key,part] of requirements){
  const name=normalized(part.itemName);
  byName.set(name,[...(byName.get(name)||[]),key]);
 }
 const rosterCounts=new Map<string,number>(),toonCounts=new Map<string,Map<string,number>>();
 for(const item of inventory){
  const idKey=item.itemId!=null?`id:${item.itemId}`:null;
  const nameMatches=byName.get(normalized(item.itemName))||[];
  const key=idKey&&requirements.has(idKey)?idKey:nameMatches.length===1&&(item.itemId==null||requirements.get(nameMatches[0])?.itemId==null)?nameMatches[0]:null;
  if(!key)continue;
  rosterCounts.set(key,(rosterCounts.get(key)||0)+item.count);
  const counts=toonCounts.get(item.character)||new Map<string,number>();
  counts.set(key,(counts.get(key)||0)+item.count);
  toonCounts.set(item.character,counts);
 }
 const required=[...requirements.entries()];
 const missing=required.filter(([key,value])=>(rosterCounts.get(key)||0)<value.quantity).map(([,value])=>value.itemName);
 const craftableCopies=required.length?Math.min(...required.map(([key,value])=>Math.floor((rosterCounts.get(key)||0)/value.quantity))):0;
 const completeToons=[...toonCounts].map(([character,counts])=>({
  character,
  craftableCopies:required.length?Math.min(...required.map(([key,value])=>Math.floor((counts.get(key)||0)/value.quantity))):0,
 })).filter(toon=>toon.craftableCopies>0).sort((a,b)=>b.craftableCopies-a.craftableCopies||a.character.localeCompare(b.character));
 return{missing,craftableCopies,completeToons,requirements:required.map(([key,part])=>({...part,available:rosterCounts.get(key)||0}))};
}
