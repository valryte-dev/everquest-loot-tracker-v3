/** A trailing throttle: continuous combat cannot defer a refresh indefinitely,
 * and a slow request never overlaps another request for the same encounter. */
export function createLiveEncounterQuery<T>(load:()=>Promise<T>,apply:(value:T,requestedAt:number)=>void,interval:()=>number){
 let timer:ReturnType<typeof setTimeout>|undefined,running=false,pending=false,disposed=false,lastStart=-Infinity;
 let requestedAt=0;
 const schedule=()=>{
  if(disposed||running||timer!==undefined||!pending)return;
  timer=setTimeout(()=>{timer=undefined;void run()},Math.max(0,interval()-(Date.now()-lastStart)));
 };
 const run=async()=>{
  if(disposed||running||!pending)return;
  const firstRequestedAt=requestedAt;
  pending=false;running=true;lastStart=Date.now();
  try{const value=await load();if(!disposed)apply(value,firstRequestedAt)}catch{/* The next combat change retries. */}
  finally{running=false;schedule()}
 };
 return {
  request(){if(!pending)requestedAt=Date.now();pending=true;schedule()},
  dispose(){disposed=true;pending=false;if(timer!==undefined)clearTimeout(timer);timer=undefined},
 };
}
