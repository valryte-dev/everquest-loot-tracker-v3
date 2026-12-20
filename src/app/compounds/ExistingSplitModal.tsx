import {useMemo,useState} from "react";
import type {MasterItem,Split} from "../../shared/contracts";
import {DataTable,Modal,money,type Column} from "../ui";
import {existingSplitCandidates,planExistingSplitContributions,type CompoundProject,type CompoundWorkspaceModel,type ExistingSplitCandidate} from "./model";

const columns:Column<ExistingSplitCandidate>[]=[
 {key:"item",label:"Item",value:row=>row.split.itemName,item:row=>({itemName:row.split.itemName,itemId:row.itemId??undefined,valuePp:row.valuePp})},
 {key:"holder",label:"Held by",value:row=>row.split.looterName||"Unassigned"},
 {key:"people",label:"Split toons",value:row=>row.split.attendees.join(", ")},
 {key:"value",label:"Value",value:row=>row.valuePp,render:row=>money(row.valuePp)},
 {key:"basis",label:"Price basis",value:row=>row.valueBasis},
 {key:"time",label:"Added",value:row=>row.split.addedAt},
];

export function ExistingSplitModal({project,workspace,splits,items,close,save}:{project:CompoundProject;workspace:CompoundWorkspaceModel;splits:Split[];items:MasterItem[];close:()=>void;save:(project:CompoundProject)=>Promise<unknown>}){
 const[selected,setSelected]=useState(new Set<string|number>());
 const[saving,setSaving]=useState(false);
 const[error,setError]=useState("");
 const candidates=useMemo(()=>existingSplitCandidates(project,workspace,splits,items),[project,workspace,splits,items]);
 const plan=useMemo(()=>planExistingSplitContributions(project,candidates,selected),[project,candidates,selected]);
 const count=plan.appliedKeys.length;
 const valid=count>0&&count===selected.size;
 const submit=async()=>{
  if(!valid||saving)return;
  setSaving(true);setError("");
  try{
   if(await save(plan.project)===null){setError("Could not save contributions. Your selection has been kept.");return}
   close();
  }catch(reason){setError(String(reason))}
  finally{setSaving(false)}
 };
 const cancel=()=>{if(!saving)close()};
 return <Modal title="Add existing split" onClose={cancel} footer={<>
  <button disabled={saving} onClick={cancel}>Cancel</button>
  <button className="primary" disabled={!valid||saving} onClick={()=>void submit()}>{saving?"Saving…":selected.size?`Add ${selected.size} split${selected.size===1?"":"s"}`:"Add splits"}</button>
 </>}>
  <div className="compound-create">
   <div className="compound-linked-item"><strong>{project.name}</strong><span>{candidates.length} eligible split items</span></div>
   <p className="compound-hint">Choose held splits to fill missing recipe components. Each physical split fills one row and carries over its original participants and value.</p>
   <DataTable rows={candidates} columns={columns} rowKey={row=>row.split.key} selected={selected} onSelected={saving?undefined:setSelected} empty="No unused held split items match a missing component."/>
   <div className="compound-linked-item"><strong>{count} of {selected.size} selected can be added</strong><button disabled={saving||!selected.size} onClick={()=>setSelected(new Set())}>Clear selection</button></div>
   {selected.size>count&&<p role="alert" className="compound-hint">Some selected splits no longer fit the remaining recipe quantities. Clear or reduce your selection before adding.</p>}
   {error&&<p role="alert">{error}</p>}
  </div>
 </Modal>;
}
