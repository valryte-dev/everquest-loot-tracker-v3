import {describe,expect,it} from "vitest";
import {createChartFrameTelemetry} from "./chartTelemetry";

describe("visible combat frame telemetry",()=>{
 it("keeps a bounded histogram and distinguishes large frame gaps from normal refresh",()=>{
  const samples=createChartFrameTelemetry();
  for(let index=0;index<95;index++)samples.frame(16.6);
  for(let index=0;index<4;index++)samples.frame(60);
  samples.frame(400);samples.frame(NaN);samples.frame(0);
  samples.longTask(85);samples.longTask(130);
  for(let index=0;index<19;index++)samples.update(530);
  samples.update(1800);samples.update(NaN);
  expect(samples.snapshot("damage-page",1000)).toEqual({role:"damage-page",capturedAt:1000,frames:100,gapP95UpperMs:20,maxGapMs:400,gapsOver50Ms:5,longTasks:2,longestTaskMs:130,chartUpdates:20,updateP95UpperMs:750,maxUpdateMs:1800});
 });
 it("reports no percentile until a visible frame pair is available",()=>{
  expect(createChartFrameTelemetry().snapshot("current-fight",2).gapP95UpperMs).toBeNull();
 });
});
