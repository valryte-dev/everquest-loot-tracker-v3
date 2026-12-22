import {afterEach,describe,expect,it,vi} from "vitest";
import {createLiveEncounterQuery} from "./liveEncounterQuery";

afterEach(()=>vi.useRealTimers());

describe("live combat query scheduling",()=>{
 it("coalesces continuous changes and never overlaps a slow request",async()=>{
  vi.useFakeTimers();
  let complete!:(value:number)=>void;
  const load=vi.fn(()=>new Promise<number>(resolve=>{complete=resolve})),apply=vi.fn();
  const scheduler=createLiveEncounterQuery(load,apply,()=>500);
  scheduler.request();await vi.advanceTimersByTimeAsync(1);
  for(let i=0;i<20;i++){scheduler.request();await vi.advanceTimersByTimeAsync(100)}
  expect(load).toHaveBeenCalledTimes(1);
  complete(1);await vi.advanceTimersByTimeAsync(1);
  expect(apply).toHaveBeenCalledWith(1,expect.any(Number));
  expect(load).toHaveBeenCalledTimes(2);
  scheduler.dispose();complete(2);await vi.advanceTimersByTimeAsync(1000);
  expect(apply).toHaveBeenCalledTimes(1);
 });
 it("updates while notifications arrive faster than the refresh interval",async()=>{
  vi.useFakeTimers();
  const load=vi.fn(async()=>1),apply=vi.fn();
  const scheduler=createLiveEncounterQuery(load,apply,()=>500);
  for(let i=0;i<20;i++){scheduler.request();await vi.advanceTimersByTimeAsync(100)}
  expect(apply.mock.calls.length).toBeGreaterThanOrEqual(4);
  expect(apply.mock.calls.length).toBeLessThanOrEqual(5);
  scheduler.dispose();
 });
 it("keeps a busy chart current from committed notifications without waiting for the page",async()=>{
  vi.useFakeTimers();
  const start=Date.now(),samples:Array<{version:number;at:number}>=[];
  let committed=0,running=0,maxRunning=0;
  const query=createLiveEncounterQuery(async()=>{
   running++;maxRunning=Math.max(maxRunning,running);
   const snapshot=committed;
   await new Promise<void>(resolve=>setTimeout(resolve,90));
   running--;
   return snapshot;
  },version=>samples.push({version,at:Date.now()-start}),()=>750);
  for(let index=1;index<=40;index++){
   committed=index;query.request();
   await vi.advanceTimersByTimeAsync(250);
  }
  await vi.advanceTimersByTimeAsync(1000);
  expect(maxRunning).toBe(1);
  expect(samples.at(-1)?.version).toBe(40);
  // Every 250ms committed version must be represented by a subsequent
  // applied snapshot; skipped intermediate versions are safely coalesced.
  for(let index=1;index<=40;index++){
   const visible=samples.find(sample=>sample.version>=index)!;
   expect(visible.at-(index-1)*250).toBeLessThan(1000);
  }
  query.dispose();
 });
});
