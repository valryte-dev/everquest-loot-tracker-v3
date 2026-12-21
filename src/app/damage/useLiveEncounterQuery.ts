import {useEffect,useRef,useState} from "react";
import {listen} from "@tauri-apps/api/event";
import {createLiveEncounterQuery} from "./liveEncounterQuery";
import {measureChartUpdateOnNextFrame} from "./chartTelemetry";

/** Coalesced requests for one visible fight; changing fights invalidates pending
 * responses, and unmounting a collapsed or undocked panel stops future work. */
export function useLiveEncounterQuery<T>(id:number,revision:string,enabled:boolean,interval:number,load:(id:number)=>Promise<T>,live=false):T|undefined{
 const currentLoad=useRef(load),currentInterval=useRef(interval);
 currentLoad.current=load;currentInterval.current=interval;
 const [result,setResult]=useState<{id:number;value:T;requestedAt:number}>();
 const scheduler=useRef<ReturnType<typeof createLiveEncounterQuery<T>>|undefined>(undefined);
 useEffect(()=>{
  if(!enabled){setResult(undefined);return}
  const query=createLiveEncounterQuery(()=>currentLoad.current(id),(value,requestedAt)=>setResult({id,value,requestedAt}),()=>currentInterval.current);
  scheduler.current=query;
  query.request();
  return()=>{query.dispose();if(scheduler.current===query)scheduler.current=undefined};
 },[id,enabled]);
 useEffect(()=>{scheduler.current?.request()},[id,revision,enabled]);
 useEffect(()=>{
  if(enabled&&result?.id===id)return measureChartUpdateOnNextFrame(result.requestedAt);
 },[result,id,enabled]);
 // A committed combat batch can refresh its visible charts immediately,
 // without waiting for the heavier page/global summary snapshot to arrive.
 // The existing scheduler still enforces one request and a trailing update.
 useEffect(()=>{
  if(!enabled||!live||!("__TAURI_INTERNALS__" in window))return;
  let disposed=false,stopLive:(()=>void)|undefined,stopTick:(()=>void)|undefined;
  const request=()=>{if(!disposed)scheduler.current?.request()};
  void listen<string[]>("live-log-changed",event=>{if(event.payload.includes("damage"))request()})
   .then(stop=>{if(disposed)stop();else stopLive=stop}).catch(()=>{/* Revision-triggered refresh remains available. */});
  void listen<string>("data-changed",event=>{if(event.payload==="damage.dot-tick")request()})
   .then(stop=>{if(disposed)stop();else stopTick=stop}).catch(()=>{/* Revision-triggered refresh remains available. */});
  return()=>{disposed=true;stopLive?.();stopTick?.()};
 },[id,enabled,live]);
 return enabled&&result?.id===id?result.value:undefined;
}
