import {useEffect, useMemo, useRef, useState, type ButtonHTMLAttributes, type ReactNode} from "react";
import {open as openDialog} from "@tauri-apps/plugin-dialog";
import {isVeliousArmorGem} from "./gems/catalog";
import {ItemHover,type ItemHoverIdentity} from "./items/ItemHover";

export type Column<T> = {key:string; label:string; value:(row:T)=>unknown; render?:(row:T)=>ReactNode; item?:(row:T)=>ItemHoverIdentity|undefined; decorate?:(row:T,content:ReactNode)=>ReactNode; className?:string};
export type IconName="add"|"bookmark"|"check"|"clipboard"|"close"|"coin"|"download"|"edit"|"external"|"flame"|"pause"|"pin"|"play"|"refresh"|"save"|"split"|"trash";
const ICON_PATHS:Record<IconName,ReactNode>={
  add:<><path d="M12 5v14M5 12h14"/></>,
  bookmark:<path d="M6 4.75A1.75 1.75 0 0 1 7.75 3h8.5A1.75 1.75 0 0 1 18 4.75V21l-6-3.5L6 21Z"/>,
  check:<path d="m5 12 4 4L19 6"/>,
  clipboard:<><rect x="5" y="4" width="14" height="17" rx="2"/><path d="M9 4.5V3h6v1.5M9 9h6M9 13h6M9 17h4"/></>,
  close:<path d="m6 6 12 12M18 6 6 18"/>,
  coin:<><circle cx="12" cy="12" r="9"/><path d="M15.5 8.5c-.8-.7-1.8-1-3-1-1.7 0-3 .8-3 2s1.1 1.8 3 2.2 3 1 3 2.3-1.3 2.5-3.2 2.5c-1.2 0-2.4-.4-3.3-1.2M12 5.5v13"/></>,
  download:<><path d="M12 3v12M7 10l5 5 5-5"/><path d="M5 21h14"/></>,
  edit:<><path d="M4 20h4l11-11-4-4L4 16v4Z"/><path d="m13.5 6.5 4 4"/></>,
  external:<><path d="M14 4h6v6M20 4l-9 9"/><path d="M18 13v6a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h6"/></>,
  flame:<path d="M13 22c4-1 7-4 7-8 0-3-1.5-5.5-4-8 .2 3-1 4.5-2.5 5.5C14 7 11 4 8 2c.3 3-1.5 5.5-3 7.5S3 13 4 16c1.2 3.5 4.4 5.5 9 6Z"/>,
  pause:<><path d="M8 5v14M16 5v14"/></>,
  pin:<><path d="m14 4 6 6-3 1-4 4v5l-2 2-2-7-7-2 2-2h5l4-4 1-3Z"/><path d="m9 15-5 5"/></>,
  play:<path d="m8 5 11 7-11 7Z"/>,
  refresh:<><path d="M20 7v5h-5"/><path d="M19 12a7 7 0 1 0-2 5"/></>,
  save:<><path d="M5 3h12l3 3v15H4V4a1 1 0 0 1 1-1Z"/><path d="M8 3v6h8V3M8 21v-7h8v7"/></>,
  split:<><circle cx="8" cy="8" r="3"/><circle cx="17" cy="9" r="2.5"/><path d="M3 20c.5-4 2-6 5-6s4.5 2 5 6M14 15c3-1 5 .7 6 4"/></>,
  trash:<><path d="M4 7h16M9 7V4h6v3M7 7l1 14h8l1-14M10 11v6M14 11v6"/></>
};

export function IconButton({icon,label,className="",...props}:{icon:IconName;label:string}&ButtonHTMLAttributes<HTMLButtonElement>){return <button {...props} className={`icon-button ${className}`.trim()} aria-label={label} title={label}><svg viewBox="0 0 24 24" aria-hidden="true" focusable="false">{ICON_PATHS[icon]}</svg></button>}

type Props<T> = {rows:T[]; columns:Column<T>[]; rowKey:(row:T)=>string|number; actions?:(row:T)=>ReactNode; selected?:Set<string|number>; onSelected?:(next:Set<string|number>)=>void; empty?:string; dimInsteadOfHide?:boolean; rowClass?:(row:T)=>string; hideTools?:boolean; onRowClick?:(row:T)=>void; sortMode?:"columns"|"preserve"};

export function DataTable<T>({rows, columns, rowKey, actions, selected, onSelected, empty="No records yet.", dimInsteadOfHide=false, rowClass, hideTools=false, onRowClick, sortMode="columns"}:Props<T>) {
  const [filter,setFilter]=useState("");
  const [page,setPage]=useState(0);
  const defaultSort=sortMode==="preserve"?"":columns.some(column=>column.key==="time")?"time":columns[0]?.key??"";
  const [sort,setSort]=useState(defaultSort);
  const [desc,setDesc]=useState(defaultSort==="time");
  const columnsRef=useRef(columns);columnsRef.current=columns;
  const columnKeys=columns.map(column=>column.key).join("|");
  const normalizedFilter=filter.trim().toLowerCase();
  const matches=(row:T)=>!normalizedFilter||columnsRef.current.some(column=>String(column.value(row)??"").toLowerCase().includes(normalizedFilter));
  const shown=useMemo(()=>{const activeColumns=columnsRef.current;const column=activeColumns.find(item=>item.key===sort);return rows.filter(row=>dimInsteadOfHide||!normalizedFilter||activeColumns.some(item=>String(item.value(row)??"").toLowerCase().includes(normalizedFilter))).sort((a,b)=>{const av=column?.value(a)??"",bv=column?.value(b)??"";const comparison=typeof av==="number"&&typeof bv==="number"?av-bv:String(av).localeCompare(String(bv),undefined,{numeric:true,sensitivity:"base"});return desc?-comparison:comparison})},[rows,normalizedFilter,sort,desc,columnKeys,dimInsteadOfHide]);
  const toggleSort=(key:string)=>{if(sortMode==="preserve")return;if(sort===key)setDesc(value=>!value);else{setSort(key);setDesc(false)}};
  const selectable=shown.filter(matches);
  const pageSize=100,totalPages=Math.max(1,Math.ceil(shown.length/pageSize)),safePage=Math.min(page,totalPages-1);
  const visible=shown.slice(safePage*pageSize,(safePage+1)*pageSize);
  useEffect(()=>setPage(0),[normalizedFilter,sort,desc,rows.length]);
  const all=selectable.length>0&&selectable.every(row=>selected?.has(rowKey(row)));
  const specialGem=(row:T)=>{const itemName=(row as {itemName?:unknown})?.itemName;return typeof itemName==="string"&&isVeliousArmorGem(itemName)};
  const cell=(row:T,column:Column<T>)=>{
    const content=column.render?column.render(row):String(column.value(row)??"—");
    const item=row as {itemName?:unknown;itemId?:unknown;iconId?:unknown;valuePp?:unknown};
    const identity=column.item?.(row)||(column.key==="item"&&typeof item.itemName==="string"?{
      itemName:item.itemName,itemId:typeof item.itemId==="number"?item.itemId:undefined,
      iconId:typeof item.iconId==="number"?item.iconId:undefined,valuePp:typeof item.valuePp==="number"?item.valuePp:undefined,
    }:undefined);
    const itemContent=identity?<ItemHover {...identity}>{content}</ItemHover>:content;
    return column.decorate?column.decorate(row,itemContent):itemContent;
  };
  return <div className="data-grid">{!hideTools&&<div className="grid-tools"><label className="search"><span>⌕</span><input value={filter} onChange={event=>setFilter(event.target.value)} placeholder="Filter this list…"/><button disabled={!filter} onClick={()=>setFilter("")} aria-label="Clear filter">×</button></label><div className="grid-page"><span>{selectable.length} of {rows.length}{totalPages>1?` · page ${safePage+1} of ${totalPages}`:""}</span>{totalPages>1&&<><button aria-label="Previous page" title="Previous page" disabled={safePage===0} onClick={()=>setPage(value=>Math.max(0,value-1))}>←</button><button aria-label="Next page" title="Next page" disabled={safePage>=totalPages-1} onClick={()=>setPage(value=>Math.min(totalPages-1,value+1))}>→</button></>}</div></div>}<div className="table-scroll"><table><thead><tr>{columns.map(column=><th key={column.key} onClick={sortMode==="columns"?()=>toggleSort(column.key):undefined} className={[column.className,sortMode==="preserve"?"unsortable":""].filter(Boolean).join(" ")}>{column.label}<span className="sort">{sortMode==="columns"&&sort===column.key?(desc?"↓":"↑"):""}</span></th>)}{actions&&<th>Actions</th>}{onSelected&&<th className="select-col">Select <input type="checkbox" checked={all} onChange={()=>onSelected(new Set(all?[]:selectable.map(rowKey)))}/></th>}</tr></thead><tbody>{visible.map(row=><tr key={rowKey(row)} tabIndex={onRowClick?0:undefined} onClick={onRowClick?()=>onRowClick(row):undefined} onKeyDown={onRowClick?event=>{if(event.key==="Enter"||event.key===" "){event.preventDefault();onRowClick(row)}}:undefined} className={[onRowClick?"clickable-row":"",matches(row)?"":"filter-dimmed",specialGem(row)?"special-gem-row":"",rowClass?.(row)||""].filter(Boolean).join(" ")}>{columns.map(column=><td key={column.key} className={column.className}>{cell(row,column)}</td>)}{actions&&<td className="row-actions">{actions(row)}</td>}{onSelected&&<td className="select-col"><input type="checkbox" checked={selected?.has(rowKey(row))??false} onChange={()=>{const next=new Set(selected);const key=rowKey(row);next.has(key)?next.delete(key):next.add(key);onSelected(next)}}/></td>}</tr>)}{!shown.length&&<tr><td className="empty-cell" colSpan={columns.length+(actions?1:0)+(onSelected?1:0)}>{empty}</td></tr>}</tbody></table></div></div>;
}

export function Modal({title,children,onClose,footer}:{title:string;children:ReactNode;onClose:()=>void;footer?:ReactNode}){return <div className="modal-backdrop" onMouseDown={event=>event.target===event.currentTarget&&onClose()}><section className="modal" role="dialog" aria-modal="true"><header><h2>{title}</h2><button onClick={onClose} aria-label="Close">×</button></header><div className="modal-body">{children}</div>{footer&&<footer>{footer}</footer>}</section></div>}
export const Field=({label,children}:{label:string;children:ReactNode})=><label className="field"><span>{label}</span>{children}</label>;
export function PathPicker({value,onChange,kind="file",placeholder="",filters}:{value:string;onChange:(value:string)=>void;kind?:"file"|"folder";placeholder?:string;filters?:{name:string;extensions:string[]}[]}){
 const[browsing,setBrowsing]=useState(false);
 const browse=async()=>{setBrowsing(true);try{const selected=await openDialog({directory:kind==="folder",multiple:false,filters:kind==="file"?filters:undefined});if(typeof selected==="string")onChange(selected)}catch(error){console.error("Could not open native path browser",error)}finally{setBrowsing(false)}};
 return <div className="path-picker"><input value={value} onChange={event=>onChange(event.target.value)} placeholder={placeholder}/><button type="button" onClick={browse} disabled={browsing}>{browsing?"Opening...":"Browse..."}</button></div>;
}
export const money=(value?:number|null)=>value==null?"—":`${value.toLocaleString()} pp`;
export const when=(value:string)=>{const date=new Date(value);return Number.isNaN(date.valueOf())?value:date.toLocaleString()};
