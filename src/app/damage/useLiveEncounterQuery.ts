import {useEffect,useRef,useState} from "react";
import {createLiveEncounterQuery} from "./liveEncounterQuery";

/** Coalesced requests for one visible fight; changing fights invalidates pending
 * responses, and unmounting a collapsed or undocked panel stops future work. */
export function useLiveEncounterQuery<T>(id:number,revision:string,enabled:boolean,interval:number,load:(id:number)=>Promise<T>):T|undefined{
 const currentLoad=useRef(load),currentInterval=useRef(interval);
 currentLoad.current=load;currentInterval.current=interval;
 const [result,setResult]=useState<{id:number;value:T}>();
 const scheduler=useRef<ReturnType<typeof createLiveEncounterQuery<T>>|undefined>(undefined);
 useEffect(()=>{
  if(!enabled){setResult(undefined);return}
  const query=createLiveEncounterQuery(()=>currentLoad.current(id),value=>setResult({id,value}),()=>currentInterval.current);
  scheduler.current=query;
  query.request();
  return()=>{query.dispose();if(scheduler.current===query)scheduler.current=undefined};
 },[id,enabled]);
 useEffect(()=>{scheduler.current?.request()},[id,revision,enabled]);
 return enabled&&result?.id===id?result.value:undefined;
}
