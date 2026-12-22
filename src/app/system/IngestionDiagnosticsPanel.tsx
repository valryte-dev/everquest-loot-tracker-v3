import {useEffect,useRef,useState} from "react";
import {getIngestionDiagnostics,setIngestionDiagnostics} from "../../shared/backend";
import type {IngestionDiagnosticsSnapshot} from "../../shared/contracts";
import {readChartFrameTelemetry,signalChartTelemetryChange,type ChartFrameTelemetry} from "../damage/chartTelemetry";

const count=(n:number)=>Math.round(n).toLocaleString();
const size=(n:number|null)=>n===null?"Unknown":n<1024?`${count(n)} B`:n<1024**2?`${(n/1024).toFixed(1)} KiB`:`${(n/1024**2).toFixed(1)} MiB`;
const latency=(value:number|null)=>value===null?"Not measured":`≤ ${value} ms`;
const logName=(value:string|null)=>value?.split(/[\\/]/).pop()||"Waiting for log";

export function IngestionDiagnosticsPanel(){
 const [data,setData]=useState<IngestionDiagnosticsSnapshot>(),[error,setError]=useState(""),[busy,setBusy]=useState(false),[notice,setNotice]=useState("");
 const [chartFrames,setChartFrames]=useState<ChartFrameTelemetry[]>([]);
 const refreshRef=useRef<()=>void>(()=>{});
 useEffect(()=>{
  let running=false,stopped=false;
  const refresh=async()=>{if(running||stopped)return;running=true;try{const value=await getIngestionDiagnostics();if(!stopped){setData(value);setChartFrames(readChartFrameTelemetry());setError("")}}catch(reason){if(!stopped)setError(String(reason))}finally{running=false}};
  refreshRef.current=()=>void refresh();void refresh();
  const timer=window.setInterval(refresh,2000);
  return()=>{stopped=true;window.clearInterval(timer);refreshRef.current=()=>{}};
 },[]);
 const toggle=async()=>{if(!data||busy)return;setBusy(true);try{await setIngestionDiagnostics(!data.enabled);signalChartTelemetryChange(!data.enabled);refreshRef.current()}catch(reason){setError(String(reason))}finally{setBusy(false)}};
 const copy=async()=>{if(!data)return;try{
  await navigator.clipboard.writeText(["**Log ingestion diagnostics**",`Log: ${logName(data.activeLog)}`,`Telemetry: ${data.enabled?"Enabled":"Disabled"}`,`Backlog: ${size(data.backlogBytes)}`,`Recent committed: ${count(data.recentLinesPerSecond)} lines/sec`,`Active transaction capacity: ${count(data.serviceLinesPerSecond)} lines/sec`,`Transaction p95: ${latency(data.transactionP95UpperMs)}; writer wait p95: ${latency(data.writerWaitP95UpperMs)}`,`Maximum writer hold: ${data.maxWriterHoldMs.toFixed(1)} ms`,`Chart priority: ${data.chartReadPriority?"Enabled":"Disabled"}; ${count(data.chartWriterYields)} writer yields (${(data.chartWriterYieldMs/1000).toFixed(2)}s total), ${count(data.chartBacklogPreemptions)} backlog bypasses`,...(data.liveModel?[`In-memory chart model: ${count(data.liveModel.served)} served, ${count(data.liveModel.fallback)} SQL fallbacks, ${count(data.liveModel.seeded)} seeds`]:[]),`Committed batches: ${count(data.committedBatches)}; failed batches: ${count(data.failedBatches)}`,`Database: ${size(data.databaseBytes)}; WAL: ${size(data.walBytes)}`,...readChartFrameTelemetry().map(frame=>`Chart ${frame.role}: ${count(frame.frames)} frame gaps; p95 <= ${frame.gapP95UpperMs} ms; max ${frame.maxGapMs.toFixed(1)} ms; >50 ms ${frame.gapsOver50Ms}; long tasks ${frame.longTasks}; ${frame.chartUpdates} updates, update p95 ${latency(frame.updateP95UpperMs)}, max ${frame.maxUpdateMs.toFixed(1)} ms`)].join("\n"));setNotice("Copied for Discord");
 }catch(reason){setNotice(`Copy failed: ${String(reason)}`)}};
 const rates=data?.recentRates||[],peak=Math.max(1,...rates),points=rates.map((value,index)=>`${index/Math.max(1,rates.length-1)*360},${48-value/peak*44}`).join(" ");
 return <section className="card ingestion-diagnostics"><header><div><h2>Log ingestion diagnostics</h2><p>Session-local measurements: no individual combat lines are written to diagnostics.</p></div><div className="button-row"><button disabled={!data||busy} onClick={()=>void toggle()}>{data?.enabled?"Pause telemetry":"Enable telemetry"}</button><button disabled={!data} onClick={()=>void copy()}>Copy summary</button></div></header>
  {error?<div className="alert" role="alert">{error}</div>:!data?<p role="status">Reading ingestion status...</p>:<>
   <dl className="watcher-details"><div><dt>Active log</dt><dd title={data.activeLog||undefined}>{logName(data.activeLog)}</dd></div><div><dt>Uncommitted file bytes</dt><dd><span className={`pill ${(data.backlogBytes||0)>128*1024?"warn":"success"}`}>{size(data.backlogBytes)}</span></dd></div><div><dt>Committed cursor</dt><dd>{size(data.committedOffset)} / {size(data.fileSize)}</dd></div><div><dt>Database / WAL</dt><dd>{size(data.databaseBytes)} / {size(data.walBytes)}</dd></div></dl>
   <dl className="watcher-details"><div><dt>Live chart priority</dt><dd>{data.chartReadPriority?"Enabled":"Disabled"}</dd></div><div><dt>Writer yields to charts</dt><dd>{count(data.chartWriterYields)} &middot; {(data.chartWriterYieldMs/1000).toFixed(2)}s total</dd></div><div><dt>Backlog catch-up priority</dt><dd>{count(data.chartBacklogPreemptions)} batches</dd></div></dl>
   {data.liveModel&&<dl className="watcher-details"><div><dt>In-memory chart snapshots</dt><dd>{count(data.liveModel.served)} served &middot; {count(data.liveModel.fallback)} SQL fallbacks &middot; {count(data.liveModel.seeded)} seeds</dd></div></dl>}
   {data.enabled?<><dl className="watcher-details"><div><dt>Recent committed rate</dt><dd>{count(data.recentLinesPerSecond)} lines/s</dd></div><div><dt>Active transaction service rate</dt><dd>{count(data.serviceLinesPerSecond)} lines/s</dd></div><div><dt>Batch size</dt><dd>{count(data.lastBatchLines)} lines</dd></div><div><dt>Last successful measured commit</dt><dd>{data.lastCommitAgeSeconds===null?"Waiting":`${count(data.lastCommitAgeSeconds)}s ago`}</dd></div><div><dt>Transaction p95</dt><dd>{latency(data.transactionP95UpperMs)}</dd></div><div><dt>Writer wait p95</dt><dd>{latency(data.writerWaitP95UpperMs)}</dd></div><div><dt>Longest writer hold</dt><dd>{data.maxWriterHoldMs.toFixed(1)} ms</dd></div><div><dt>Complete records / batches</dt><dd>{count(data.completeLines)} / {count(data.committedBatches)}</dd></div><div><dt>Failed batches</dt><dd><span className={`pill ${data.failedBatches?"warn":"success"}`}>{count(data.failedBatches)}</span></dd></div><div><dt>Coalesced wake signals</dt><dd>{count(data.coalescedNotifications)} / {count(data.notifications)}</dd></div></dl>
   {rates.length>1&&<div><strong>Recent committed throughput (10s samples)</strong><svg viewBox="0 0 360 50" role="img" aria-label="Recent committed lines per second" style={{width:"100%",maxWidth:480,height:64,display:"block"}}><title>Peak {count(peak)} lines/sec</title><polyline points={points} fill="none" stroke="currentColor" strokeWidth="1.5"/></svg></div>}
   </>:<small>Enable telemetry during a raid to measure timing, rate and writer contention. File backlog and database sizes remain visible while disabled.</small>}
   {chartFrames.length>0&&<><h3>Last visible combat render samples</h3><p>Frame gaps reflect browser scheduling and rendering. Chart update latency measures a refresh request through the next visible animation frame after the result is applied; it does not include time spent waiting for the log to be parsed.</p><dl className="watcher-details">{chartFrames.map(frame=><div key={frame.role}><dt>{frame.role} ({Math.max(0,Math.round((Date.now()-frame.capturedAt)/1000))}s ago)</dt><dd>{count(frame.frames)} frames &middot; p95 &le; {frame.gapP95UpperMs} ms &middot; max {frame.maxGapMs.toFixed(1)} ms &middot; {count(frame.gapsOver50Ms)} gaps &gt;50ms &middot; {count(frame.longTasks)} long tasks{frame.chartUpdates>0&&<><br/>{count(frame.chartUpdates)} chart updates &middot; update p95 {latency(frame.updateP95UpperMs)} &middot; max {frame.maxUpdateMs.toFixed(1)} ms</>}</dd></div>)}</dl></>}
   <p className="copy-status" role="status">{notice}</p>
  </>}
 </section>;
}
