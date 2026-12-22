import {describe,expect,it} from "vitest";
import {renderToStaticMarkup} from "react-dom/server";
import type {MeterSecondDamageBucket,MeterTrendPoint} from "../../shared/contracts";
import {DamageTrendCharts} from "./DamageTrendCharts";

const events:MeterSecondDamageBucket[]=[
 {second:1,attacker:"Valmezz",damage:60},
 {second:2,attacker:"Treasure Chest",damage:30},
];
const cumulative:MeterTrendPoint[]=[{second:0,totals:{Valmezz:0,"Treasure Chest":0}},{second:1,totals:{Valmezz:60,"Treasure Chest":0}},{second:2,totals:{Valmezz:60,"Treasure Chest":30}}];

describe("DamageTrendCharts",()=>{
 it("renders cumulative and rolling DPS lines with stable fighter colors",()=>{
  const html=renderToStaticMarkup(<DamageTrendCharts cumulative={cumulative} recent={events} names={["Valmezz","Treasure Chest"]} durationSeconds={2}/>);
  expect(html).toContain("Cumulative damage");
  expect(html).toContain("Rolling DPS");
  expect(html).toContain("30-second trend");
  expect(html).toContain("#fb56a3");
  expect(html).toContain("#a878fa");
  expect(html).toContain("Valmezz");
  expect(html).toContain("Treasure Chest");
 });
});
