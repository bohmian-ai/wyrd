// Offline fixtures. Only the example generator synthesizes buckets and charges.
window.usageStudy=(()=>{
const sources=['Traces','Logs','Metrics','Verification evidence','Gateway','Custom data','Other managed data']
const ids=['traces','logs','metrics','verification','gateway','custom_data','other_managed']
const notes=['Accepted spans','Log records','Metric points','Retained run evidence','Gateway records','Rows in custom Bifrost tables','Other managed rows']
let mode='c',month=Number(q.get('month')||0),table=q.has('table'),state=q.get('state')||'priced'
const hidden=new Set(),months=['December','November','October'],short=['Dec','Nov','Oct']
const refresh=()=>settingsStudy.go(8)
const btn=(s,f,c='btn')=>action(s,'usageStudy.'+f,c)
const sum=a=>a.reduce((x,y)=>x+y,0)
const GiB = 2 ** 30
const fmt = n => n >= GiB ? +(n / GiB).toFixed(2) + ' GiB' : +(n / 2 ** 20).toFixed(2) + ' MiB'
const colors=()=>dark?['#cf99e1','#84b8ec','#6bcbb9','#f9a25f','#ee819b','#c8d974','#aba3ad']:['#753e80','#517caf','#389888','#dc812e','#cb5373','#95a642','#928697']
const dot=i=>'<i style="background:'+colors()[i]+'"></i>'
const seg=(labels,current,fn)=>'<div class="segU">'+labels.map((s,i)=>btn(s,fn+'('+i+')',i===current?'selU':'')).join('')+'</div>'
function toolbar(){
 $('#study').innerHTML='<b>Usage</b>'+space+'<select onchange="usageStudy.state(this.value)" aria-label="Report example">'+Object.entries({priced:'With pricing',unpriced:'No pricing',partial:'Partial history',denied:'Access denied',error:'Unavailable'}).map(([k,v])=>'<option value="'+k+'" '+(state===k?'selected':'')+'>'+v+'</option>').join('')+'</select>'+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
}
function fixture(){
 const start=state==='partial'?6:1,days=[18,30,31][month],weights=[84,90,109,118,65,49,112,134,125,183,144,75,61,129,149,167,213,104,79,68,131,145,108,154,149,78,61,117,128,181,127]
 const rows=Array.from({length:days-start+1},(_,i)=>({day:i+start,v:[]}))
 const totals=[12800,6200,1500,840,120,760,180].map(n=>Math.round(n*1e6*[1,1.43,1.24][month]*(start===1?1:0.76)))
 totals.forEach((total,j)=>{
 const w=rows.map(r=>weights[r.day-1]*(1+.23*Math.cos(j*4+r.day*.86+month))),den=sum(w)
 let left=total
 rows.forEach((r,i)=>{const v=i===rows.length-1?left:Math.floor(total*w[i]/den);r.v.push(v);left-=v})
 })
 return {rows,totals,total:sum(totals),start}
}
function daily({rows}){
 if(table)return '<div class="scrollU"><table><thead><tr>'+['Day (UTC)',...sources,'Total'].map(s=>'<th>'+s+'</th>').join('')+'</tr></thead><tbody>'+rows.map(r=>'<tr><td>'+short[month]+' '+r.day+(!month&&r.day===18?' *':'')+'</td>'+[...r.v,sum(r.v)].map(v=>'<td title="'+v.toLocaleString('en-US')+' bytes">'+fmt(v)+'</td>').join('')+'</tr>').join('')+'</tbody></table></div>'
 const ceiling=Math.ceil(Math.max(...rows.map(r=>sum(r.v)))/GiB*2)*.5
 return '<div class="plotU">'+Array.from({length:6},(_,i)=>'<div class="gridU" style="bottom:'+i*20+'%"><span>'+ +(ceiling*i/5).toFixed(2)+'</span></div>').join('')+rows.map((r,i)=>'<div class="dayU" tabindex="0">'+r.v.map((v,j)=>hidden.has(j)?'':'<div style="height:'+v/GiB/ceiling*100+'%;background:'+colors()[j]+'"></div>').join('')+((i%(rows.length>20?4:2)===0||i===rows.length-1)?'<small>'+r.day+(!month&&r.day===18?'*':'')+'</small>':'')+'<div class="tipU '+(i>rows.length/2?'leftU':'')+'"><b>'+short[month]+' '+r.day+' · '+fmt(sum(r.v))+'</b>'+r.v.map((v,j)=>'<span>'+dot(j)+sources[j]+space+fmt(v)+'</span>').join('')+'</div></div>').join('')+'</div><div class="legendU">'+sources.map((s,i)=>btn(dot(i)+s,'toggle('+i+')',hidden.has(i)?'hiddenU':'')).join('')+'</div>'
}
const panel=(title,body,extra='')=>'<section><div class="headingS"><h2>'+title+'</h2>'+space+extra+'</div>'+body+'</section>'
const pair=(s,v)=>'<div class="pairU"><span>'+s+'</span><b>'+v+'</b></div>'
function content(){
 const denied=state==='denied',failed=denied||state==='error',f=fixture(),partial=f.start>1
 const csv=['date_utc,source,accepted_bytes',...f.rows.flatMap(r=>r.v.map((v,i)=>'2026-'+(12-month)+'-'+String(r.day).padStart(2,'0')+','+ids[i]+','+v))].join('\n')
 const header='<div class="topU"><h1>Usage</h1>'+seg(months,month,'month')+space+(failed?'':'<a class="btn" download="northstar-usage-2026-'+(12-month)+'.csv" href="data:text/csv;charset=utf-8,'+encodeURIComponent(csv)+'">'+icon('download',15)+'Export CSV</a>')+'</div>'
 if(failed)return '<div class="usageU">'+header+'<div class="errU">'+(denied?'Usage requires usage:read. Ask a workspace administrator for access.':'Usage is unavailable. Try again later.')+'</div></div>'
 const period=short[month]+' '+f.start+'–'+[18,30,31][month]+', 2026 · UTC'
 const sub='<div class="metaU">'+period+space+(month?'Closed period':'Recording in progress · Totals may change')+'</div>'+(partial?'<div class="errU">Accounting starts '+short[month]+' 6. Earlier usage is unavailable. The full estimate cannot be calculated.</div>':'')
 const chart=panel('Daily ingress · GiB',daily(f)+(!month?'<p>* Today is still being counted.</p>':''),seg(['Chart','Table'],Number(table),'table'))
 const breakdown=panel('Accepted by source','<div class="sourceU labelU"><span>Source</span><span>What counts</span><span>Accepted</span><span>Bytes</span><span>Share</span></div>'+sources.map((s,i)=>'<div class="sourceU"><span>'+dot(i)+s+'</span><small>'+notes[i]+'</small><b>'+fmt(f.totals[i])+'</b><span>'+f.totals[i].toLocaleString('en-US')+'</span><span>'+(f.totals[i]/f.total*100).toFixed(1)+'%</span></div>').join('')+'<p>Retries, compaction and reads do not add to accepted bytes.</p>')
 const accepted=panel('Accepted ingress','<div class="metricU">'+fmt(f.total)+'</div><p>'+period+'<br>Counted once when accepted.</p>',month?'':'<small>Provisional</small>')
 const stored=panel('Storage now','<div class="metricU">116.04 GiB</div><p>All stored objects across all periods, including 7.82 GiB of standalone objects.</p><p>Dec 18 · 14:30 UTC · May change</p>')
 const accrued=panel('Standalone storage time','<div class="metricU">'+[4.14,6.7,6.1][month]+' GiB-months</div><p>Object size × time stored during '+months[month]+'.</p>')
 // Illustrative server estimates for an Individual cycle starting on the first.
 const estimate = [
   ['$0.00', '$15.00'],
   ['$4.83', '$19.83'],
   ['$0.87', '$15.87']
 ][month]
 const cost = state === 'unpriced'
   ? panel('Estimated charges', '<p>No pricing configured</p>')
   : panel('Estimated charges', '<div class="priceU">' +
       pair('Monthly base', '$15.00') +
       pair('Ingress', partial ? 'Unknown' : estimate[0]) +
       pair('Standalone storage', 'Included') +
       pair('Total · USD', partial ? 'Unknown' : estimate[1]) +
       '</div><p>Individual · 25 GiB included<br>' + months[month] +
       ' 2026 · Before tax and model calls</p>', month ? '' : '<small>Provisional</small>')
 const cards='<div class="cardsU">'+accepted+stored+accrued+cost+'</div>'
 return '<div class="usageU '+mode+'">'+header+sub+((('<div class="colsU"><div>'+chart+breakdown+'</div>'+cards+'</div>')))+'</div>'
}
return {toolbar,content,month:i=>{month=i;refresh()},table:i=>{table=!!i;refresh()},state:s=>{state=s;refresh()},toggle:i=>{if(hidden.has(i))hidden.delete(i);else if(hidden.size<6)hidden.add(i);refresh()}}
})()
