window.findings=(()=>{
const files=[...new Set(reportData.map(r=>r[0]))],levels=['High','Medium','Low']
const rows=reportData.map(([path,line,severity,name,why,original,edit],id)=>({path,line,severity,name,why,original,edit,id}))
const feedback={},collapsed=new Set(),folders=new Set()
let selected=0,level='',term='',variantF='c',mobileList=false
const b=(label,fn,cls='',tip='')=>action(label,'findings.'+fn,cls,tip)
const esc=s=>s.replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;')
const code=s=>'<code>'+syntaxTokens[s].map(([t,role])=>'<span data-role="'+role+'">'+esc(t)+'</span>').join('')+'</code>'
const label=r=>'<span class="sev '+r.severity+'">'+['▲','◆','○'][levels.indexOf(r.severity)]+' '+r.severity+'</span>'
const fid=r=>'F-'+String(r.id+1).padStart(3,'0')
const inScope=()=>rows.filter(r=>(!level||level===r.severity)&&[r.path,r.name,fid(r)].join(' ').toLowerCase().includes(term.trim().toLowerCase()))
const order=()=>{const hits=inScope();return (files.flatMap(p=>hits.filter(r=>r.path===p)))}
const controls=()=>'<b>24 findings · 8 files</b>'+space+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
function toolbar(){
 const all=order(),i=all.findIndex(x=>x.id===selected)
 return '<div class="filtersF"><div class="segmentsF">'+['',...levels].map(v=>b((v||'All')+' <span>'+rows.filter(r=>!v||r.severity===v).length+'</span>',"level('"+v+"')",level===v?'sel':'')).join('')+'</div><label class="mFind">'+icon('search',14)+'<input id="searchF" type="search" aria-label="Find by file, title or ID" placeholder="Find by file, title or ID…" value="'+esc(term).replaceAll('"','&quot;')+'" oninput="findings.search(this.value)"></label>'+space+'<span class="counterF">'+(all.length?(i+1)+' of '+all.length:'0 results')+'</span>'+b(icon('chevron-up',15),'move(-1)','squareF','Previous finding')+b(icon('chevron-down',15),'move(1)','squareF','Next finding')+'</div>'
}
function assessment(r){
 const st=feedback[r.id]??={choice:'',note:'',saved:false}
 return '<div class="rateF"><div class="rateLine">'+icon('message-square',15)+'<b>Your feedback</b>'+space+['Correct','Incorrect','Not actionable'].map((s,i)=>b(icon(['check','x','minus'][i],13)+s,"rate('"+s+"')",st.choice===s?'rated':'')).join('')+'</div>'+(st.choice?'<div class="noteLine"><textarea placeholder="Optional note" aria-label="Feedback note" oninput="findings.note(this)">'+esc(st.note)+'</textarea>'+b(st.saved?'Saved in mock':'Save feedback','save()','btn primary')+'</div>':'')+'</div>'
}
function detail(r){
 const lines=r.id<=1?firstSource:[r.original],start=r.id<=1?46:r.line
 const source='<div class="sourceF"><div class="fileLabel">'+icon('file-code',15)+'<code>'+r.path+':'+r.line+'</code>'+space+'Head · e2a49fc</div>'+lines.map((s,i)=>'<div class="srcLine '+(start+i===r.line?'hitF':'')+'"><i>'+(start+i)+'</i>'+code(s)+'</div>').join('')+'</div>'
 const explanation='<div class="fTitle">'+label(r)+'<span>High confidence</span>'+space+'<code>'+fid(r)+'</code></div><h2>'+r.name+'</h2><p>'+r.why+'</p>'
 return '<article class="readerF">'+((explanation+source))+'<h3>'+icon('file-code',15)+'Suggested change</h3><div class="editF"><div class="srcLine removedF"><i>−</i>'+code(r.original)+'</div><div class="srcLine addedF"><i>+</i>'+code(r.edit)+'</div></div>'+assessment(r)+'</article>'
}
function flat(list){
 return '<div class="flatF">'+list.map(r=>b((selected===r.id?down:right)+label(r)+'<b>'+r.name+'</b>'+space+'<code>'+r.path+':'+r.line+'</code>','pick('+r.id+')','flatRow '+(r.id===selected?'sel':''))+(selected===r.id?detail(r):'')).join('')+'</div>'
}
function tree(list,r){
 const hits=list.filter(x=>x.path===r.path)
 let groups=[...new Set(files.map(p=>p.split('/')[0]))]
 return '<div class="fileTreeF">'+groups.map(folder=>{
 const subset=files.filter(p=>p.startsWith(folder+'/')&&list.some(row=>row.path===p))
 if(!subset.length)return ''
 return b((folders.has(folder)?right:down)+icon('folder',15)+folder,"folder('"+folder+"')",'folderF')+(folders.has(folder)?'':subset.map(path=>{
 const matches=list.filter(row=>row.path===path)
 return b(icon('file-text',14)+'<span>'+path.slice(folder.length+1)+'</span>'+space+'<small>'+matches.length+'</small>','pick('+matches[0].id+')','pathF '+(path===r.path?'sel':''))
 }).join(''))
 }).join('')+'</div><div class="byFileF">'+hits.map(t=>b((t.id===selected?down:right)+label(t)+'<b>'+t.name+'</b>'+space+'<code>L'+t.line+'</code>','pick('+t.id+')','flatRow '+(t.id===selected?'sel':''))+(t.id===selected?detail(t):'')).join('')+'</div>'
}
function hybrid(list,r){
 const groups=files.map((path,i)=>{
 const members=list.filter(row=>row.path===path)
 if(!members.length)return ''
 return b((collapsed.has(i)?right:down)+icon('file-text',14)+'<span>'+path+'</span>'+space+'<small>'+members.length+'</small>','toggle('+i+')','fileF')+(collapsed.has(i)?'':members.map(x=>b('<span class="fMeta">'+label(x)+'<code>L'+x.line+'</code></span><span class="fText">'+x.name+'</span>','pick('+x.id+')','resultF '+(x.id===r.id?'sel':''))).join(''))
 }).join('')
 return '<div class="navF">'+groups+'</div>'+detail(r)
}
function display(){
 const list=order()
 if(!list.some(x=>x.id===selected)&&list.length)selected=list[0].id
 const r=rows[selected]
 return toolbar()+(list.length?'<div class="fSpace '+variantF+(mobileList?' showList':'')+'">'+(((hybrid(list,r))))+'</div>':'<div class="emptyF">No matching findings. '+b('Clear filters','clear()','textLink')+'</div>')
}
function panel(exec){
 return '<section class="mDetail findingStudy"><div class="mName">'+icon('shield-check',18)+'<strong>api-compatibility</strong><code>v2.0.1</code><span class="mSep"></span>Execution <code>'+exec+'</code>'+space+'<span>Review completed · 24 findings</span></div><div class="subtabs">'+action('Execution graph','multi.view(0)','')+'<button class="current">Report</button>'+action('GitHub delivery','multi.view(2)','')+space+b(icon('list-checks',14)+' Findings','mobile()','mobF')+'</div><div class="summaryF"><b>8 files</b>Response fields, client retries and examples differ from the published refund contract.'+space+'<span>'+icon('circle-check',14)+'Complete coverage</span></div><div id="reportF">'+display()+'</div></section>'
}
function refresh(scroll=true,focus=false){
 const pos=focus?$('#searchF').selectionStart:0
 const old=$('.navF')?.scrollTop||0
 $('#reportF').innerHTML=display()
 const input=$('#searchF');input.value=term
 if(focus){input.focus({preventScroll:true});input.setSelectionRange(pos,pos)}
 if($('.navF'))$('.navF').scrollTop=old
 if(scroll){
 const el=$('.resultF.sel')||$('.flatRow.sel')
 if(el){const parent=el.parentElement;const a=el.getBoundingClientRect(),p=parent.getBoundingClientRect();if(a.top<p.top+38)parent.scrollTop+=a.top-p.top-38;else if(a.bottom>p.bottom)parent.scrollTop+=a.bottom-p.bottom}
 }
}
function pick(id){selected=id;mobileList=false;collapsed.delete(files.indexOf(rows[id].path));folders.delete(rows[id].path.split('/')[0]);refresh()}
function move(dir){const list=order(),i=list.findIndex(x=>x.id===selected);if(list.length)pick(list[(i+dir+list.length)%list.length].id)}
function filter(v){level=v;collapsed.clear();folders.clear();refresh()}
return {panel,controls,pick,move,level:filter,clear:()=>{term='';filter('')},search:v=>{term=v;folders.clear();collapsed.clear();refresh(true,true)},layout:l=>{variantF=l;mobileList=false;if(!$('#reportF')){multi.generation(0);multi.view(1)}$('#study').innerHTML=controls();refresh()},folder:p=>{folders.has(p)?folders.delete(p):folders.add(p);refresh(false)},toggle:i=>{collapsed.has(i)?collapsed.delete(i):collapsed.add(i);refresh(false)},mobile:()=>{mobileList=!mobileList;refresh(false)},rate:v=>{feedback[selected].choice=v;feedback[selected].saved=false;$('.rateF').outerHTML=assessment(rows[selected])},note:el=>{const st=feedback[selected];st.note=Array.from(el.value).slice(0,2000).join('');el.value=st.note;st.saved=false;$('.noteLine button').textContent='Save feedback'},save:()=>{feedback[selected].saved=true;$('.noteLine button').textContent='Saved in mock'}}
})()
document.addEventListener('keydown',e=>{if(e.target.tagName==='TEXTAREA')e.stopImmediatePropagation()},true)
