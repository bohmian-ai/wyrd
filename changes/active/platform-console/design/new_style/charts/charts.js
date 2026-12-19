// Visual study. The clock and events are local fixtures. No server connection.
const filterDraw=draw
let view='b',hidden=false
let start=0,end=3600,buckets=[],step=30,cursor=-1,anchor=-1
const stamp=s=>[14+Math.floor(s/3600),Math.floor(s/60)%60,s%60].map(n=>('0'+n).slice(-2)).join(':')
const totalOf=a=>a.reduce((n,x)=>n+x,0)
const original=records.map((r,i)=>{
 let sec=Number(r.t.slice(3,5))*60+Number(r.t.slice(-2))
 if (r.j==1&&i)sec=sec-sec%60+(i*17+3)%60
 return {...r,sec,t:stamp(sec)}
}).sort((a,b)=>b.sec-a.sec)
const tone=['positive','negative','uncertain','unscored']
const swatch=i=>`<i class="dot ${tone[i]}"></i>`
function newRange(a,b,push=true){
 if(b<=a)return
 start=a;end=b;live=false
 if(push)history.pushState({a,b},'',location.pathname+location.search+'#'+a+'-'+b)
 draw()
}
function restore(){
 const m=location.hash.match(/^#(\d+)-(\d+)$/)
 if(m&&+m[1]<+m[2]&&+m[2]<=3600){start=+m[1];end=+m[2]}else{start=0;end=3600}
 live=false;draw()
}
window.onpopstate=restore
function prepare(){
 step=[1,2,5,10,15,20,30,60].reduce((p,x)=>Math.abs((end-start)/x-120)<Math.abs((end-start)/p-120)?x:p)
 buckets=Array.from({length:Math.ceil((end-start)/step)},()=>[0,0,0,0])
 counts.fill(0)
 const range=original.filter(r=>r.sec>=start&&r.sec<end)
 records.splice(0,records.length,...range)
 for(const r of range){
   counts[r.j]++
   if(!filter||verdicts[r.j]==filter)buckets[Math.floor((r.sec-start)/step)][r.j]++
 }
 cursor=-1;anchor=-1
}
function change(v){view=v;draw()}
function timeLabel(n){return stamp(n).slice(0,step>=15&&n%60==0?5:8)}
function nice(n){return [2,4,6,8,10,12,16,20,24,30,40,50,60,80,100,120].find(x=>x>=n)||n}
function strip(kind,label){
 const values=buckets.map(b=>kind=='fail'?b[1]:totalOf(b))
 const max=kind=='percent'?100:nice(Math.max(...values))
 const unit=kind=='percent'?'%':''
 const bar=(b,i)=>{
  const n=values[i]
  if(!n)return '<span class="bucket"></span>'
  const fraction=kind=='percent'?1:n/max
  const body=kind=='all'||kind=='fail'?`<i class="${kind=='fail'?'negative':'volume'}" style="height:100%"></i>`:[0,3,2,1].map(j=>b[j]?`<i class="${tone[j]}" style="height:${100*b[j]/n}%"></i>`:'').join('')
  return `<span class="bucket"><span class="stack" style="height:${100*fraction}%">${body}</span></span>`
 }
 return `<div class="lane ${kind}">${label?`<b class="laneTitle">${label}</b>`:''}<div class="yaxis"><span>${max}${unit}</span><span>${max/2}${unit}</span><span>0</span></div><div class="histo">${buckets.map(bar).join('')}</div></div>`
}
function panel(){
 const n=filter?counts[verdicts.indexOf(filter)]:totalOf(counts)
 const period=(start||end!=3600)?action(icon('arrow-left',14)+'Reset zoom','newRange(0,3600)','undo'):''
 const top=`<div class="headline"><h1>${fmt(n)} executions</h1><span class="interval">${step}s · UTC</span>${space}${period}<div class="legendlist">${verdicts.map((v,i)=>`<span class="legendvalue ${filter&&filter!=v?'dim':''}">${swatch(i)}${v} <b>${fmt(filter&&filter!=v?0:counts[i])}</b></span>`).join('')}</div>${action(icon(hidden?'chevron-down':'chevron-up'),"hidden=!hidden;draw()",'sq',hidden?'Show chart':'Hide chart')}</div>`
 if(hidden)return top
 const plots=!filter?strip('all','All executions')+strip('fail','Failed executions'):strip(('count'),'')
 const labels=Array.from({length:Math.min(7,end-start+1)},(_,i)=>`<span>${timeLabel(start+Math.round((end-start)*i/Math.min(6,end-start)))}</span>`).join('')
 const topNames=[...new Set(names)].map(name=>[name,records.filter(r=>r.name==name&&(!filter||verdicts[r.j]==filter)).length]).filter(x=>x[1]).sort((a,b)=>b[1]-a[1]).slice(0,4)
 const ranked=topNames.map(([name,k])=>`<div class="ranking"><span>${name}</span><span>${fmt(k)}</span><div class="ranktrack"><i style="width:${100*k/n}%"></i></div></div>`).join('')
 return top+`<div class="visual"><div class="timeplot"><div class="gesture" tabindex="0" role="group" aria-label="Failure detail. Arrow keys inspect intervals. Press Enter twice to choose a range, Escape to cancel.">${plots}<div class="brush" hidden></div><div class="hair" hidden></div><div class="tip" role="status" hidden></div></div><div class="ticksX">${labels}</div></div><div class="by"><b>By Verifier</b>${ranked||'<span>No matching executions</span>'}</div></div>`
}
function hoverAt(k){
 const g=$('.gesture')
 if(!g)return
 cursor=Math.max(0,Math.min(buckets.length-1,k))
 const lo=start+cursor*step,hi=Math.min(end,lo+step),b=buckets[cursor],n=totalOf(b)
 const hair=$('.hair'),box=$('.tip'),brush=$('.brush')
 hair.hidden=false;hair.style.left=100*(cursor+.5)/buckets.length+'%'
 if(anchor>=0){
  brush.hidden=false;box.hidden=true
  const first=Math.min(cursor,anchor),last=Math.max(cursor,anchor)+1
  brush.style.left=100*first/buckets.length+'%';brush.style.width=100*(last-first)/buckets.length+'%'
  brush.innerHTML=`<span>${stamp(start+first*step)} – ${stamp(Math.min(end,start+last*step))}</span>`
 }else{
  brush.hidden=true;box.hidden=false
  box.innerHTML=`<strong>${stamp(lo)} – ${stamp(hi)} UTC</strong>${verdicts.map((v,i)=>`<div>${swatch(i)}${v} ${space}<b>${b[i]}</b>${false&&n?`<span class="rate">${(100*b[i]/n).toFixed(1)}%</span>`:''}</div>`).join('')}<div class="sum">Executions ${space}<b>${n}</b></div>`
  const x=(cursor+.5)/buckets.length*g.clientWidth
  box.style.left=Math.max(-25,Math.min(g.clientWidth-box.offsetWidth+10,x>g.clientWidth/2?x-box.offsetWidth-13:x+13))+'px'
 }
 document.querySelectorAll('.results .grid:not(.head)').forEach(row=>{
  const t=row.firstElementChild.textContent
  row.classList.toggle('match',t>=stamp(lo)&&t<stamp(hi))
 })
}
function clearFocus(){
 cursor=anchor=-1
 document.querySelectorAll('.hair,.tip,.brush').forEach(el=>el.hidden=true)
 document.querySelectorAll('.match').forEach(el=>el.classList.remove('match'))
}
function zoom(){
 const a=start+Math.min(anchor,cursor)*step,b=Math.min(end,start+(Math.max(anchor,cursor)+1)*step)
 if(b-a<end-start)newRange(a,b);else clearFocus()
}
function listen(){
 const g=$('.gesture')
 if(!g)return
 const at=e=>Math.floor((e.clientX-g.getBoundingClientRect().left)/g.clientWidth*buckets.length)
 g.onpointermove=e=>hoverAt(at(e))
 g.onpointerleave=()=>{if(anchor<0)clearFocus()}
 g.onpointerdown=e=>{if(e.button!==0)return;g.setPointerCapture(e.pointerId);hoverAt(at(e));anchor=cursor}
 g.onpointerup=e=>{if(anchor<0)return;hoverAt(at(e));if(cursor!=anchor)zoom();else{anchor=-1;hoverAt(cursor)}}
 g.onpointercancel=clearFocus
 g.onblur=clearFocus
 g.onkeydown=e=>{
  if(e.key=='Escape'){e.stopPropagation();clearFocus();return}
  if(!['ArrowLeft','ArrowRight','Enter','Home','End'].includes(e.key))return
  e.preventDefault()
  if(e.key=='Enter'&&anchor>=0)return zoom()
  const next=e.key=='Home'?0:e.key=='End'?buckets.length-1:cursor<0?0:cursor+(e.key=='ArrowRight'?1:e.key=='ArrowLeft'?-1:0)
  if(e.key=='Enter')anchor=next
  hoverAt(next)
 }
 document.querySelectorAll('.results .grid:not(.head)').forEach(row=>{
  row.onpointerenter=()=>{const parts=row.firstElementChild.textContent.split(':');hoverAt(Math.floor((+parts[1]*60+Number(parts[2])-start)/step))}
  row.onpointerleave=clearFocus
 })
}
draw=function(){
 prepare();filterDraw()
 $('#study').innerHTML='<b>Chart study</b>'+space+'<span class="hint">Drag to zoom · ← → inspect</span>'+action(icon('sun')+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 if(page!='verify')return
 const chart=$('.chart')
 chart.dataset.view=view;chart.innerHTML=panel()
 document.querySelectorAll('.legendvalue .dot').forEach((d,i)=>d.outerHTML=icon(['circle-check','circle-x','circle-alert','circle-dashed'][i],14))
 const range=$('.controls .scope:nth-child(3)')
 range.innerHTML=icon('clock',15)+(start||end!=3600?timeLabel(start)+' – '+timeLabel(end):'14:00 – 15:00')+' UTC '+down
 range.onclick=()=>{const d=$('#facets');d.innerHTML='<h2>Sample window · UTC</h2>'+[[0,3600],[1800,3600],[2400,3000]].map(([a,b])=>action(timeLabel(a)+' – '+timeLabel(b),`this.closest('dialog').close();newRange(${a},${b})`,'link')).join('');d.showModal()}
 $('footer').lastChild.textContent=' '+timeLabel(start)+' – '+timeLabel(end)+' UTC'
 listen()
}
restore()
