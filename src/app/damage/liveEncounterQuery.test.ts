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
  expect(apply).toHaveBeenCalledWith(1);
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
});
