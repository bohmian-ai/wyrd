// Presentation study.
const chartDraw=draw, chartHover=hoverAt
let layout='b'
let chosenRow=null,offset=0,sortKey='time',ascending=false,prevScope='',restoreY=0,detailRow=null
const widthsByField={time:112,verdict:143,verifier:194,card:185,run:110,status:117,duration:105,execution:138}
const captions={time:'Time',verdict:'Verdict',verifier:'Verifier',card:'Card',run:'Run',status:'Status',duration:'Duration',execution:'Execution'}
const columns=['verdict','verifier','card','time','duration','status','run','execution']
const disabledCols=new Set(['execution'])
const sizes={...widthsByField}
const outcomes=['circle-check','circle-x','circle-alert','circle-dashed']
const timeWindow=()=>[start,end,filter].join('-')
const viewTime=(s)=>stamp(s)
const toneClass=['good','bad','warn','muted']
const execId=i=>'01JFE'+(0x917d40+i*7877).toString(16).toUpperCase()
original.forEach((r,i)=>{
 r.idx=i
 r.exec=execId(i)
 r.version=['1.3.0','2.0.1','1.5.2','1.1.0','3.2.0'][[...new Set(names)].indexOf(r.name)]
 r.cardVersion=i%5==1?'2.3.9':'2.4.0'
 r.duration=r.j==3?null:(r.j==1?2830:150)+(i*319%2190)
 r.status=r.j==3?'Running':'Completed'
 r.run='01J'+(0xf38000+i*0x32d).toString(16).toUpperCase()
})
draft=applied="subject_kind = 'Agent'"
function fieldSet(){return columns.filter(k=>!disabledCols.has(k))}
function matching(){
 const list=records.filter(r=>(!filter||r.j==verdicts.indexOf(filter)))
 return list.sort((a,b)=>{
   if(sortKey=='duration'&&(a.duration==null)!=(b.duration==null))return a.duration==null?1:-1
   const key=sortKey=='duration'?'duration':'sec'
   return ((a[key]-b[key])||a.exec.localeCompare(b.exec))*(ascending?1:-1)
 })
}
function outcome(r){
 return `<span class="outcome ${toneClass[r.j]}">${icon(outcomes[r.j],16)}${verdicts[r.j]}</span>`
}
function ms(r){return r.duration===null?'—':r.duration<1000?r.duration+' ms':(r.duration/1000).toFixed(2)+' s'}
function value(r,k){
 const sub=false
 switch(k){
 case 'time':return `<span class="digits">${r.t}</span>${sub?'<small>UTC</small>':''}`
 case 'verdict':return outcome(r)
 case 'status':return `<span class="state">${r.j==3?icon('clock',14):''}${r.status}</span>`
 case 'duration':return `<span class="digits">${ms(r)}</span>`
 case 'card':return `<span>support-agent</span>${sub?`<small>Agent · v${r.cardVersion}</small>`:`<span class="vers">v${r.cardVersion}</span>`}`
 case 'run':return `<code>${r.run}</code>`
 case 'execution':return `<code>${r.exec}</code>`
 case 'verifier':return `<a href="#execution-${r.idx}" aria-label="Open ${r.name} at ${r.t}, ${verdicts[r.j]}">${r.name}</a>${sub?`<small>v${r.version} · <code>${r.exec}</code></small>`:`<span class="vers">v${r.version}</span>`}`
 }
}
const rowValues=(r,fields)=>fields.map(k=>`<td class="col-${k}"><div>${value(r,k)}</div></td>`).join('')
function sortRows(key){
 ascending=key==sortKey?!ascending:false;sortKey=key;offset=0;chosenRow=null
 paintTable();$('.col-'+key+' button')?.focus()
}
function turn(dir){offset=Math.max(0,offset+dir*50);chosenRow=null;paintTable();$('.paper tbody a')?.focus({preventScroll:true})}
function displayMenu(){
 const d=$('#colDialog')
 d.innerHTML=`<div class="menuTitle"><b>Columns</b>${space}${action(icon('x'),"this.closest('dialog').close()",'mini','Close')}</div>`+columns.map(k=>`<label><input type="checkbox" ${disabledCols.has(k)?'':'checked'} ${['verifier','verdict'].includes(k)?'disabled':''} onchange="setField('${k}',this.checked)">${captions[k]}</label>`).join('')+action('Restore defaults','defaults()','link')
 const rect=$('#showCols').getBoundingClientRect()
 d.style.left=Math.max(8,rect.right-225)+'px';d.style.top=Math.max(8,Math.min(innerHeight-399,rect.bottom+5))+'px'
 d.showModal()
}
function setField(k,v){
 if(v)disabledCols.delete(k);else disabledCols.add(k)
 if(disabledCols.has(sortKey)){sortKey='time';ascending=false;offset=0}
 paintTable()
}
function defaults(){
 disabledCols.clear();disabledCols.add('execution');Object.assign(sizes,widthsByField)
 $('#colDialog').close();paintTable()
}
function resizeField(k,w){
 sizes[k]=Math.max(90,Math.min(410,w))
 const tab=$('.paper table')
 tab.querySelector('col.'+k).style.width=sizes[k]+'px'
 tab.style.minWidth=fieldSet().reduce((n,k)=>n+sizes[k],0)+'px'
 $('.grip[data-key="'+k+'"]').setAttribute('aria-valuenow',sizes[k])
}
function header(k){
 const sortable=k=='time'||k=='duration',isSorted=k==sortKey
 const t=captions[k]+(k=='time'&&true?' (UTC)':'')
 return `<th scope="col" class="col-${k}" ${isSorted?'aria-sort="'+(ascending?'ascending':'descending')+'"':''}>${sortable?action(t+icon(isSorted?ascending?'arrow-up':'arrow-down':'chevrons-up-down',14),`sortRows('${k}')`,isSorted?'sorted':'sortable'):t}<span tabindex="0" role="separator" aria-orientation="vertical" aria-label="Resize ${captions[k]}" aria-valuemin="90" aria-valuemax="410" aria-valuenow="${sizes[k]}" class="grip" data-key="${k}"></span></th>`
}
function paintTable(keep=0){
 if(page!='verify'||!$('.results'))return
 const all=matching(),part=all.slice(offset,offset+50),fields=fieldSet()
 const totalWidth=fields.reduce((n,k)=>n+sizes[k],0)
 const pager=(dir,label)=>`<button class="mini" aria-label="${label} page" title="${label} page" onclick="turn(${dir})" ${(dir<0?offset==0:offset+50>=all.length)?'disabled':''}>${icon(dir<0?'arrow-left':'arrow-right',16)}</button>`
 $('.group').innerHTML=`<strong>Executions</strong><span class="total">${fmt(all.length)}</span>${space}<button id="showCols" onclick="displayMenu()">${icon('columns-2',15)} Columns</button><span class="vline"></span><span class="rangeText">${part.length?offset+1:0}–${offset+part.length} of ${fmt(all.length)}</span>${pager(-1,'Previous')}${pager(1,'Next')}`
 const el=$('.results')
 el.className='results paper style-'+layout
 el.innerHTML=`<table aria-label="Verification executions" style="min-width:${totalWidth}px"><colgroup>${fields.map(k=>`<col class="${k}" style="width:${sizes[k]}px">`).join('')}</colgroup><thead><tr>${fields.map(header).join('')}</tr></thead><tbody>${part.map(r=>`<tr data-idx="${r.idx}" class="${r.j==1?'problem ':''}${r.idx==chosenRow?'selected':''}">${rowValues(r,fields)}</tr>`).join('')}</tbody></table>${part.length?'':'<div class="empty">No matching executions in this window.</div>'}`
 el.scrollTop=keep
 el.querySelectorAll('.grip').forEach(grip=>{
   const k=grip.dataset.key
   grip.onpointerdown=e=>{
     e.preventDefault();grip.setPointerCapture(e.pointerId)
     const x=e.clientX,w=sizes[k]
     grip.onpointermove=m=>resizeField(k,w+m.clientX-x)
     grip.onlostpointercapture=()=>grip.onpointermove=null
   }
   grip.ondblclick=()=>resizeField(k,widthsByField[k])
   grip.onkeydown=e=>{if(['ArrowLeft','ArrowRight'].includes(e.key)){e.preventDefault();resizeField(k,sizes[k]+(e.key=='ArrowRight'?12:-12))}}
 })
 el.querySelectorAll('tbody tr').forEach((tr,i)=>{
   const r=part[i]
   tr.querySelectorAll('td').forEach(td=>td.title=td.innerText)
   tr.onclick=e=>{if(!e.target.closest('a')&&!getSelection().toString())tr.querySelector('a').click()}
   tr.onpointerenter=()=>{if($('.gesture'))hoverAt(Math.floor((r.sec-start)/step))}
   tr.onpointerleave=clearFocus
   tr.onfocusin=()=>{chosenRow=r.idx;el.querySelectorAll('.selected').forEach(t=>t.classList.remove('selected'));tr.classList.add('selected')}
   tr.onkeydown=e=>{
    if(!['ArrowUp','ArrowDown','j','k'].includes(e.key))return
    e.preventDefault();const next=['ArrowUp','k'].includes(e.key)?tr.previousElementSibling:tr.nextElementSibling
    if(next){next.querySelector('a').focus({preventScroll:true});next.scrollIntoView({block:'nearest'})}
   }
   tr.querySelector('a').onclick=e=>{
    if(e.metaKey||e.ctrlKey||e.shiftKey||e.altKey)return
    e.preventDefault();chosenRow=r.idx;restoreY=el.scrollTop
    history.replaceState({y:restoreY,focus:r.idx,from:start,to:end},'',location.href)
    history.pushState({sample:true,from:start,to:end},'','#execution-'+r.idx)
    showExecution(r)
   }
 })
}
function showExecution(r){
 detailRow=r
 $('main').innerHTML=`<div class="top">${action(icon('arrow-left')+' Executions','backToList()','btn')} ${right} <code>${r.exec}</code></div><div class="sampleDetail"><div class="line"><h1>${r.name} v${r.version}</h1>${outcome(r)}</div><div class="muted">Sample execution · ${r.t} UTC</div><dl>${['card','run','status','duration','verdict'].map(k=>`<dt>${captions[k]}</dt><dd>${value(r,k)}</dd>`).join('')}</dl>${action(icon('arrow-left')+' Return to results','backToList()','btn')}</div>`
 $('.top button').focus()
}
function backToList(){if(history.state?.sample)history.back();else{history.replaceState(null,'',location.pathname+location.search);detailRow=null;draw()}}
function resumeList(){
 const match=location.hash.match(/^#execution-(\d+)$/)
 if(match&&original[+match[1]]){showExecution(original[+match[1]]);return}
 detailRow=null
 if(history.state?.focus!=null){
  start=history.state.from;end=history.state.to;chosenRow=history.state.focus;restoreY=history.state.y
  draw();$('.paper').scrollTop=restoreY;$('.selected a')?.focus({preventScroll:true})
 }else if(location.hash)restore()
 else {start=0;end=2700;draw()}
}
function change(v){layout=v;draw()}
hoverAt=function(k){
 chartHover(k)
 if(cursor<0)return
 document.querySelectorAll('tr[data-idx]').forEach(t=>t.classList.toggle('match',Math.floor((original[t.dataset.idx].sec-start)/step)==cursor))
}
draw=function(){
 const oldY=timeWindow()==prevScope?$('.paper')?.scrollTop||0:0
 if(timeWindow()!=prevScope){prevScope=timeWindow();chosenRow=null;offset=0;restoreY=0}
 const old=detailRow
 chartDraw()
 $('#study').innerHTML='<b>Table study</b>'+space+'<span class="hint">↑ ↓ move　 Enter open</span>'+action(icon('sun')+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 if(page=='verify'){
  paintTable(oldY)
  if(old)showExecution(old)
 }
}
const dialog=document.createElement('dialog');dialog.id='colDialog';document.body.append(dialog)
dialog.onclick=e=>{if(e.target===dialog)dialog.close()}
window.onpopstate=resumeList
view='b'
if(!location.hash){start=0;end=2700;draw()}else{draw();resumeList()}
