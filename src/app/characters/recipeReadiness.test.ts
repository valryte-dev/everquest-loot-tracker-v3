import {describe,expect,it} from "vitest";
import type {InventoryItem} from "../../shared/contracts";
import {buildRecipeCatalog,buildRecipeReadiness} from "./recipeReadiness";

const item=(character:string,itemName:string,count=1):InventoryItem=>({id:1,character,itemName,count,location:"Bank",importedAt:"2026-10-28T00:00:00Z"});

describe("character recipe readiness",()=>{
 it("identifies a toon that personally holds every recipe material",()=>{
  const result=buildRecipeReadiness(["Part A","Part B"],[item("Complete","Part A"),item("Complete","Part B"),item("Partial","Part A")]);
  expect(result.completeToons).toEqual([{character:"Complete",craftableCopies:1}]);
  expect(result).toMatchObject({missing:[],craftableCopies:1});
 });
 it("does not claim one toon has all mats when readiness is split across toons",()=>{
  const result=buildRecipeReadiness(["Part A","Part B"],[item("Alpha","Part A"),item("Beta","Part B")]);
  expect(result.completeToons).toEqual([]);
  expect(result).toMatchObject({missing:[],craftableCopies:1});
 });
 it("respects repeated recipe materials and reports multiple combines",()=>{
  const result=buildRecipeReadiness(["Silk","Silk","Rune"],[item("Crafter","Silk",4),item("Crafter","Rune",2)]);
  expect(result.completeToons).toEqual([{character:"Crafter",craftableCopies:2}]);
  expect(result.craftableCopies).toBe(2);
 });
 it("reads modern saved compound templates alongside legacy string recipes and bundled recipes",()=>{
  const catalog=buildRecipeCatalog([
   {id:"modern",name:"Full Flower Set",components:[
    {itemId:101,itemName:"A Blue Throne",required:2,valuePp:10000},
    {itemId:null,itemName:"A Black Squire",required:1,valuePp:0},
   ]},
   {id:"legacy",name:"Old recipe",components:["A Blue Throne","A Black Squire"]},
   {id:"invalid",name:"Invalid recipe",components:[null,{},42]},
  ],[]);
  expect(catalog["Blue Flower of Functionality"]).toHaveLength(4);
  expect(catalog["Old recipe"].map(part=>part.itemName)).toEqual(["A Blue Throne","A Black Squire"]);
  expect(catalog["Invalid recipe"]).toBeUndefined();
  const result=buildRecipeReadiness(catalog["Full Flower Set"],[
   {...item("Complete","Blue throne captured alias",2),itemId:101},
   item("Complete","A Black Squire"),
   {...item("Other","A Blue Throne",10),itemId:999},
  ]);
  expect(result.completeToons).toEqual([{character:"Complete",craftableCopies:1}]);
  expect(result.requirements[0]).toEqual({itemId:101,itemName:"A Blue Throne",quantity:2,available:2});
  expect(result.craftableCopies).toBe(1);
  expect(buildRecipeReadiness(catalog["Full Flower Set"],[item("Partial","A Blue Throne"),item("Partial","A Black Squire")]).missing).toEqual(["A Blue Throne"]);
 });
});
