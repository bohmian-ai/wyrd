// Offline inventory study. Every row represents one exact, fictional Card version.
const registry=(()=>{
 page='trace';variant='c'
 const b=(label,fn,cls='btn',hint='')=>action(label,'registry.'+fn,cls,hint)
 const kinds=['Data','Model','Artifact','Experiment','Prompt','Agent','Mcp','Service','Verifier','Repository']
 const glyph=['database','box','package','flask-conical','message-square','bot','network','server','shield-check','git-branch']
 const symbol=k=>icon(glyph[kinds.indexOf(k)]||'boxes',15)
 const rows=`Data|refund-cases|1.0.0|deprecated|support
Artifact|intent-weights|1.0.0|active|ml
Model|intent-classifier|1.0.0|deprecated|ml
Experiment|intent-evaluation|1.0.0|active|ml
Prompt|refund-policy|1.0.0|deprecated|support
Agent|refund-assistant|1.0.0|active|support
Mcp|order-tools|1.0.0|active|commerce
Service|support-desk|1.0.0|active|support
Verifier|follows-policy|1.0.0|active|support
Repository|support-api|1.0.0|active|support
Data|refund-cases|1.1.0|active|support
Prompt|refund-policy|1.1.0|active|support
Model|intent-classifier|1.1.0|active|ml
Agent|refund-assistant|1.1.0|active|support
Service|support-desk|1.1.0|active|support
Experiment|refund-evaluation|1.0.0|active|support
Prompt|refund-policy|1.2.0-rc.1|active|support
Prompt|summarize-ticket|1.0.0|active|support
Agent|case-router|1.0.0|active|support
Data|checkout-fixtures|2.0.0|active|commerce
Model|checkout-ranker|2.0.0|active|commerce
Experiment|ranking-baseline|1.0.0|active|commerce
Service|checkout|2.0.0|active|commerce
Verifier|valid-currency|1.0.0|active|commerce
Prompt|refund-policy|1.2.0|active|support
Agent|refund-assistant|1.2.0-rc.1|active|support
Service|support-desk|1.2.0-rc.1|active|support`.split('\n').map((line,i)=>{
 const [kind,name,version,status,team]=line.split('|')
 const stamp=(Date.UTC(2026,10,1)+i*119280000).toString(16).padStart(12,'0')
 const suffix=(BigInt(i+7)*931763919191n).toString(16).padStart(12,'0')
 return {kind,name,version,status,team,i,uid:stamp.slice(0,8)+'-'+stamp.slice(8)+'-7b10-893c-'+suffix,updated:['Dec 12','Nov 4','Dec 11','Nov 8','Dec 12','Nov 10','Nov 11','Nov 13','Nov 14','Nov 15','Nov 17','Nov 18','Nov 19','Nov 21','Nov 22','Nov 24','Nov 25','Nov 27','Nov 28','Nov 29','Dec 1','Dec 2','Dec 4','Dec 5','Dec 6','Dec 8','Dec 10','Dec 12','Dec 13','Dec 15'][i]}
 })
 let layout='c',kind=kinds.includes(q.get('kind'))?q.get('kind'):'',status='',pre=false,query='',selected=null,scroll=0,typed='',picker=false
 const cap=s=>s[0].toUpperCase()+s.slice(1)
 const state=r=>`<span class="cardState ${r.status}">${icon(r.status=='active'?'circle-check':'circle-dashed',14)}${cap(r.status)}</span>`
 const uid=r=>`<span class="cardUid" title="${r.uid}">${r.uid.slice(0,8)}…${r.uid.slice(-5)}${b(icon('copy',13),'copy('+r.i+')','mini','Copy UID for '+r.name+' '+r.version)}</span>`
 const nav=(k,label=k||'All kinds',cls='link')=>b((cls=='kindTab'?'':symbol(k))+label,`choose('${k}')`,cls+' '+(k==kind?'active':''))
 const hidden=()=>innerWidth<=1030?!folded:folded
 function sidebar(){
 const a=$('aside')
 const special=kind=='Verifier'
 const shortcuts=nav('Service','Services')+nav('','Cards', 'link')+nav('Experiment','Experiments')
 a.innerHTML=a.querySelector('.org').outerHTML+(special?'<div class="link">'+icon('list-checks',15)+'Executions</div>'+nav('Verifier','Verifiers')+'<div class="separator"></div>'+nav('','All Cards'):((nav('Service','Services')+nav('','All Cards')+nav('Experiment','Experiments')+'<div class="separator"></div><h3>Card kind</h3>'+kinds.filter(k=>!['Service','Experiment'].includes(k)).map(k=>nav(k)).join(''))))
 if(false&&!special&&!['Service','Experiment'].includes(kind))a.querySelectorAll('button.link')[1]?.classList.add('active')
 document.querySelectorAll('nav .product').forEach((el,i)=>el.classList.toggle('on',i==(special?2:1)))
 }
 function list(){
 const label=query.match(/^labels\.team\s*=\s*"([^"]+)"$/)
 const unsupported=query&&!label&&/[\s"'=!<>~()[\],]/.test(query)
 const items=rows.filter(r=>(!kind||kind==r.kind)&&(!status||status==r.status)&&(pre||!r.version.includes('-'))&&(label?r.team==label[1]:r.name.includes(query.toLowerCase())))
 $('#regCount').textContent=unsupported?'':items.length+' shown'
 $('#regResults').innerHTML=unsupported?'<div class="regEmpty">This mock supports plain names and labels.team = "support".</div>':!items.length?'<div class="regEmpty"><strong>No Cards match</strong>'+b('Clear filters','clear()')+'</div>':`<table><thead><tr>${['Kind','Name','Version','Status','UID','Updated'].map(h=>'<th>'+h+'</th>').join('')}</tr></thead><tbody>${items.map(r=>`<tr onclick="if(!event.target.closest('button')&&!window.getSelection().toString()) registry.open(${r.i})"><td><span class="regKind">${symbol(r.kind)}${r.kind}</span></td><td>${b(r.name,'open('+r.i+')','regName','Open '+r.kind+' '+r.name+' '+r.version)}</td><td><code>${r.version}</code></td><td>${state(r)}</td><td>${uid(r)}</td><td>${r.updated}</td></tr>`).join('')}</tbody></table>`
 $('#regResults').scrollTop=scroll
 }
 function choices(){
 const matches=['',...kinds].filter(k=>(k||'All kinds').toLowerCase().includes(typed.toLowerCase()))
 $('#kindOptions').innerHTML=matches.map(k=>nav(k,k||'All kinds','kindOption')).join('')||'<p>No matching kinds</p>'
 }
 function detail(r){
 const family=rows.filter(x=>x.kind==r.kind&&x.name==r.name).reverse()
 return `<div class="regRecord"><div class="regHeading">${symbol(r.kind)}${r.kind} <strong>${r.name}</strong><select class="btn" aria-label="Exact version" onchange="registry.open(+this.value)">${family.map(x=>`<option value="${x.i}" ${r==x?'selected':''}>${x.version}</option>`).join('')}</select>${state(r)}</div>
 <div class="regFacts"><h3>Metadata</h3><dl><dt>UID</dt><dd><code>${r.uid}</code> ${b(icon('copy',14),'copy('+r.i+')','mini','Copy UID')}</dd><dt>Updated</dt><dd>${r.updated}, 2026</dd><dt>labels.team</dt><dd>${r.team}</dd></dl></div></div>`
 }
 function render(){
 shellDraw()
 $('#study').innerHTML='<b>Registry</b>'+space+b('Reset','reset()','choice')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const grip=$('#resize');grip.onpointerdown=e=>{grip.setPointerCapture(e.pointerId);grip.onpointermove=m=>{widths.c=Math.max(190,Math.min(340,m.clientX-56));syncWidth()};grip.onlostpointercapture=()=>grip.onpointermove=null}
 sidebar()
 const main=$('main'),title=kind=='Service'?'Services':kind=='Experiment'?'Experiments':kind=='Verifier'?'Verifiers':'Cards'
 main.className='explore discovery registryStudy'
 const header=`<div class="top">${action(icon('panel-left',17),'fold()','sq','Toggle sidebar')}<span class="muted">${kind=='Verifier'?'Verify':'Registry'}</span>${right}<strong>${title}</strong>${space}${selected?b(icon('arrow-left',14)+' Back to list','back()'):'<span id="regCount"></span>'}</div>`
 const pop=hidden()
 main.innerHTML=header+(selected?detail(selected):`${('')}
 <section class="toolbar b"><form class="controls" onsubmit="event.preventDefault();registry.apply()">
 ${pop?b(symbol(kind)+(kind||'All kinds')+down,'toggle()','btn kindSelect','Choose Card kind').replace('<button ','<button type="button" '):kind?'<span class="activeKind">'+symbol(kind)+kind+'<button type="button" aria-label="Clear kind" onclick="registry.choose(\'\')">'+icon('x',13)+'</button></span>':''}
 <label class="findDashboard">${icon('search',15)}<input type="search" id="regQuery" aria-label="Filter Cards" placeholder='Filter by name or labels.team = "support"'><kbd>/</kbd></label>
 <select class="btn" id="regStatus" aria-label="Status" onchange="registry.status(this.value)"><option value="">All statuses</option>${['active','pending','deprecated','failed','expired'].map(s=>`<option ${status==s?'selected':''} value="${s}">${cap(s)}</option>`).join('')}</select>
 <label class="preToggle"><input type="checkbox" ${pre?'checked':''} onchange="registry.pre(this.checked)">Include prereleases</label>
 </form></section><div class="resultTable" id="regResults"></div>
 ${pop&&picker?`<div id="regPicker"><label class="findDashboard">${icon('search',15)}<input id="kindSearch" placeholder="Find a kind…" aria-label="Find a kind"></label><div id="kindOptions"></div></div>`:''}`)
 if(!selected){
 $('#regQuery').value=query;list()
 $('.kindTab.active')?.scrollIntoView({block:'nearest',inline:'nearest'})
 if($('#kindSearch')){const input=$('#kindSearch');input.value=typed;input.oninput=()=>{typed=input.value;choices()};input.onkeydown=e=>{if(e.key=='Enter')$('#kindOptions button')?.click()};choices();input.focus()}
 }
 $('footer').innerHTML=`<span class="pair">${icon('eye',14)} Sample Cards</span><span id="regMsg">${selected?'Exact version · navigation study':'Northstar / '+title}</span>${space}${selected?'Metadata excerpt':'Registration order · Oldest first'}`
 }
 function reset(){kind=status=query=typed='';selected=null;pre=picker=false;scroll=0;render()}
 function open(i){if(!selected)scroll=$('#regResults').scrollTop;selected=rows[i];picker=false;render()}
 window.addEventListener('keydown',e=>{if(e.key=='Escape'&&picker){e.stopImmediatePropagation();picker=false;render();$('.kindSelect')?.focus()}if(e.key=='/'&&!e.target.closest('input,select')&&$('#regQuery')){e.preventDefault();$('#regQuery').focus()}},true)
 document.addEventListener('pointerdown',e=>{if($('#regPicker')&&!e.target.closest('#regPicker,.kindSelect')){picker=false;$('#regPicker').remove()}})
 window.addEventListener('resize',()=>{if(!!$('.kindSelect')!=(hidden())&&!selected)render()})
 return {draw:render,open,reset,clear:reset,layout:v=>{layout=v;picker=false;folded=false;render()},theme:()=>{dark=!dark;render()},choose:k=>{kind=k;scroll=0;selected=null;picker=false;if(innerWidth<=1030)folded=false;render()},back:()=>{selected=null;render()},apply:()=>{query=$('#regQuery').value.trim();scroll=0;list()},status:v=>{status=v;scroll=0;list()},pre:v=>{pre=v;scroll=0;list()},toggle:()=>{picker=!picker;typed='';render()},copy:async i=>{await navigator.clipboard.writeText(rows[i].uid);$('#regMsg').textContent='Copied '+rows[i].name+' '+rows[i].version+' UID'}}
})()
draw=registry.draw;change=registry.layout;change('c')
