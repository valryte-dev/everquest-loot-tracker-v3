import {useEffect} from "react";
import {getIngestionDiagnostics} from "../../shared/backend";

const roles=["damage-page","damage-meter","current-fight"] as const;
export type ChartTelemetryRole=typeof roles[number];
const KEY_PREFIX="elt.chart-frame-telemetry.v1.";
const SIGNAL=KEY_PREFIX+"signal";
const GAP_BINS=[8,16,20,25,33,50,75,100,150,250,500,1000,2000];
const UPDATE_BINS=[50,100,200,300,500,750,1000,1500,2000,3000,5000];

export interface ChartFrameTelemetry {
 role:ChartTelemetryRole;
 capturedAt:number;
 frames:number;
 gapP95UpperMs:number|null;
 maxGapMs:number;
 gapsOver50Ms:number;
 longTasks:number;
 longestTaskMs:number;
 chartUpdates:number;
 updateP95UpperMs:number|null;
 maxUpdateMs:number;
}

/** Fixed-size, session-local histogram. No React state or unbounded samples
 * are created on an animation frame. */
export function createChartFrameTelemetry(){
 const counts=new Array<number>(GAP_BINS.length+1).fill(0);
 const updateCounts=new Array<number>(UPDATE_BINS.length+1).fill(0);
 let frames=0,maxGapMs=0,gapsOver50Ms=0,longTasks=0,longestTaskMs=0;
 let chartUpdates=0,maxUpdateMs=0;
 return {
  frame(gap:number){
   if(!Number.isFinite(gap)||gap<=0)return;
   frames++;maxGapMs=Math.max(maxGapMs,gap);if(gap>50)gapsOver50Ms++;
   const bin=GAP_BINS.findIndex(value=>gap<=value);counts[bin<0?GAP_BINS.length:bin]++;
  },
  longTask(duration:number){if(Number.isFinite(duration)&&duration>0){longTasks++;longestTaskMs=Math.max(longestTaskMs,duration)}},
  update(duration:number){
   if(!Number.isFinite(duration)||duration<0)return;
   chartUpdates++;maxUpdateMs=Math.max(maxUpdateMs,duration);
   const bin=UPDATE_BINS.findIndex(value=>duration<=value);updateCounts[bin<0?UPDATE_BINS.length:bin]++;
  },
  snapshot(role:ChartTelemetryRole,capturedAt:number):ChartFrameTelemetry{
   let total=0,bin=0;const threshold=Math.ceil(frames*.95);
   while(bin<counts.length){total+=counts[bin];if(total>=threshold)break;bin++}
   let updateTotal=0,updateBin=0;
   while(updateBin<updateCounts.length){updateTotal+=updateCounts[updateBin];if(updateTotal>=Math.ceil(chartUpdates*.95))break;updateBin++}
   return{role,capturedAt,frames,gapP95UpperMs:frames?(GAP_BINS[bin]??Math.ceil(maxGapMs)):null,maxGapMs,gapsOver50Ms,longTasks,longestTaskMs,chartUpdates,updateP95UpperMs:chartUpdates?(UPDATE_BINS[updateBin]??Math.ceil(maxUpdateMs)):null,maxUpdateMs};
  },
 };
}

// One mounted combat surface owns the collector in each WebView. The
// query hook only schedules a frame callback while telemetry is enabled.
let activeCollector:ReturnType<typeof createChartFrameTelemetry>|undefined;
export function measureChartUpdateOnNextFrame(requestedAt:number):(()=>void)|undefined{
 const collector=activeCollector;
 if(!collector||document.visibilityState!=="visible")return;
 const id=window.requestAnimationFrame(()=>{
  if(activeCollector===collector&&document.visibilityState==="visible")collector.update(Date.now()-requestedAt);
 });
 return()=>window.cancelAnimationFrame(id);
}

export function signalChartTelemetryChange(enabled:boolean){
 try{
  if(enabled)for(const role of roles)localStorage.removeItem(KEY_PREFIX+role);
  localStorage.setItem(SIGNAL,`${enabled}:${Date.now()}`);
 }catch{/* Diagnostics are optional. */}
}

export function readChartFrameTelemetry():ChartFrameTelemetry[]{
 const samples:ChartFrameTelemetry[]=[];
 const finite=(value:unknown):value is number=>typeof value==="number"&&Number.isFinite(value)&&value>=0;
 for(const role of roles){try{
  const value=JSON.parse(localStorage.getItem(KEY_PREFIX+role)||"null") as Partial<ChartFrameTelemetry>|null;
  if(value?.role===role&&finite(value.frames)&&value.frames>0&&finite(value.capturedAt)&&finite(value.maxGapMs)&&finite(value.gapsOver50Ms)&&finite(value.longTasks)&&finite(value.longestTaskMs)&&(value.gapP95UpperMs===null||finite(value.gapP95UpperMs)))samples.push({role,frames:value.frames,capturedAt:value.capturedAt,gapP95UpperMs:value.gapP95UpperMs,maxGapMs:value.maxGapMs,gapsOver50Ms:value.gapsOver50Ms,longTasks:value.longTasks,longestTaskMs:value.longestTaskMs,chartUpdates:finite(value.chartUpdates)?value.chartUpdates:0,updateP95UpperMs:finite(value.updateP95UpperMs)?value.updateP95UpperMs:null,maxUpdateMs:finite(value.maxUpdateMs)?value.maxUpdateMs:0});
 }catch{/* Ignore invalid or unavailable local diagnostics. */}}
 return samples;
}

/** Measure actual visible WebView frame gaps only while the user has opted
 * into session telemetry and the combat surface is mounted with a fight. */
export function useChartFrameTelemetry(role:ChartTelemetryRole,active:boolean){
 useEffect(()=>{
  if(!active)return;
  let disposed=false,running=false,frameId=0,previous:number|undefined,flushTimer=0,observer:PerformanceObserver|undefined;
  let meter=createChartFrameTelemetry();
  const flush=()=>{const value=meter.snapshot(role,Date.now());if(value.frames)try{localStorage.setItem(KEY_PREFIX+role,JSON.stringify(value))}catch{/* Optional. */}};
  const frame=(now:number)=>{
   if(!running)return;
   if(document.visibilityState==="visible"){
    if(previous!==undefined)meter.frame(now-previous);
    previous=now;
   }else previous=undefined;
   frameId=window.requestAnimationFrame(frame);
  };
  const stop=()=>{if(!running)return;running=false;if(activeCollector===meter)activeCollector=undefined;window.cancelAnimationFrame(frameId);window.clearInterval(flushTimer);observer?.disconnect();observer=undefined;flush();previous=undefined};
  const start=()=>{
   if(running||disposed)return;running=true;meter=createChartFrameTelemetry();activeCollector=meter;previous=undefined;
   frameId=window.requestAnimationFrame(frame);flushTimer=window.setInterval(flush,2000);
   if(typeof PerformanceObserver!=="undefined"&&PerformanceObserver.supportedEntryTypes?.includes("longtask")){
    try{observer=new PerformanceObserver(list=>{if(running&&document.visibilityState==="visible")for(const entry of list.getEntries())meter.longTask(entry.duration)});observer.observe({entryTypes:["longtask"]})}catch{/* Frame gaps remain available. */}
   }
  };
  let request=0;
  const refresh=async()=>{const token=++request;try{const status=await getIngestionDiagnostics();if(!disposed&&token===request){if(status.enabled)start();else stop()}}catch{/* Optional. */}};
  const storage=(event:StorageEvent)=>{if(event.key===SIGNAL)void refresh()};
  const visibility=()=>{previous=undefined};
  void refresh();window.addEventListener("storage",storage);document.addEventListener("visibilitychange",visibility);
  return()=>{disposed=true;stop();window.removeEventListener("storage",storage);document.removeEventListener("visibilitychange",visibility)};
 },[role,active]);
}
