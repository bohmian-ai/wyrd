// Standalone discovery study. No saved dashboard or panel query is executed.
const directory=(()=>{
page='trace';variant='c'
const button=(text,call,cls='',hint='')=>action(text,'directory.'+call,cls,hint)
const fixtures=[
 ['Checkout health','checkout',24,'2 min ago','Manage','Request volume, errors and p95 latency'],
 ['Agent quality','support-agent',16,'14 min ago','Edit','Verification outcomes by release'],
 ['Inference latency','wyrd-gateway',31,'28 min ago','Read','Time to first token and request duration'],
 ['Production overview','',12,'47 min ago','Manage','Service health across production'],
 ['Payment retries','billing',8,'1 hr ago','Edit','Attempts, timeouts and recovery'],
 ['Browser performance','storefront',19,'2 hr ago','Read','Web Vitals and slow checkout pages'],
 ['Checkout migration','checkout',6,'3 hr ago','Read','Release comparison before cutover',true],
 ['Token usage','wyrd-gateway',7,'3 hr ago','Manage','Input and output tokens by model'],
 ['Order fulfillment','orders',14,'4 hr ago','Edit','Order creation through delivery'],
 ['Tool reliability','support-agent',11,'6 hr ago','Read','Tool errors and response times'],
 ['API traffic','',4,'9 hr ago','Read','Traffic by service and environment'],
 ['Checkout releases','checkout',18,'Yesterday','Edit','Latency before and after deployment'],
 ['Provider errors','wyrd-gateway',9,'Yesterday','Read','Errors by provider and model'],
 ['Session failures','storefront',5,'Yesterday','Manage','Browser exceptions by release'],
 ['Inventory freshness','inventory',13,'Dec 15','Edit','Stock updates and cache age'],
 ['Queue consumption','events',6,'Dec 15','Read','Worker throughput and lag'],
 ['Legacy payment flow','billing',9,'Dec 14','Read','Pre-migration payment requests',true],
 ['Refund verification','support-agent',22,'Dec 13','Manage','Refund outcomes by policy version'],
 ['Billing reconciliation','billing',10,'Dec 11','Read','Charge and settlement counts'],
 ['Service objectives','',21,'Dec 10','Edit','Request success and tail latency'],
 ['Checkout conversion','checkout',3,'Dec 9','Read','Cart completion by release'],
 ['Evaluation duration','support-agent',8,'Dec 7','Edit','Verification duration by task'],
 ['Model routing','wyrd-gateway',15,'Dec 6','Manage','Calls by deployment and provider'],
 ['Order search','orders',6,'Dec 5','Read','Search latency and results'],
 ['Cart inventory','inventory',7,'Dec 4','Read','Stock reservations and expirations'],
 ['Incident review','',2,'Dec 3','Read','Incident investigation template']]
const records=fixtures.map(([title,service,revision,updated,access,description,archived],id)=>({id,title,service,revision,updated,access,description,archived}))
const familyNames=[...new Set(records.map(d=>d.service).filter(Boolean))].sort()
let layout='c',term='',family='',archived=false,historyIds=[4,10,0],earlier=false
const dialog=()=>$('#facets')
const safe=s=>escapeText(s).replaceAll('"','&quot;')
const access=d=>`<span class="access">${icon({Read:'eye',Edit:'file-text',Manage:'settings'}[d.access],14)} ${d.access}</span>`
const association=d=>`<span class="assoc ${!d.service?'unbound':''}">${icon(d.service?'server':'library',14)} ${d.service||'Library'}</span>`
const archive=d=>d.archived?'<span class="archflag">Archived</span>':''
function preview(id){
 const plot=(x,y,w,h,k,type)=>{
 let body='',color=['var(--bar)','var(--s2)','var(--s1)','var(--s3)'][k%4]
 const val=j=>.15+.36*(1+Math.sin(j*.36+id+k))/2+.26*Math.abs(Math.sin((id+5)*47+j*14.2))+.17*Math.cos(j*.52+k)**2
 if(type==0){
 const line=Array.from({length:31},(_,j)=>(j?'L':'M')+(w*j/30).toFixed(1)+' '+(h*(1-val(j))).toFixed(1)).join(' ')
 body=`<path d="${line} L${w} ${h} H0 Z" fill="${color}" opacity=".11"/><path d="${line}" stroke="${color}" stroke-width="1.6" stroke-linejoin="round" fill="none"/>`
 }else if(type==1){
 body=Array.from({length:18},(_,j)=>`<rect x="${j*w/18}" y="${h*(1-val(j))}" width="${w/18-2}" height="${h*val(j)}" rx=".9" fill="${color}" opacity=".8"/>`).join('')
 }else body=Array.from({length:5},(_,j)=>`<rect x="0" y="${h*j/5}" width="${w*(.94-j*.153)}" height="${h/8}" fill="${color}" opacity=".75" rx="1"/>`).join('')
 return `<g transform="translate(${x},${y})"><rect x="-6" y="-6" width="${w+12}" height="${h+12}" rx="3" fill="var(--bg)" stroke="var(--edge)"/>${body}</g>`
 }
 const k=id%4
 const panels=[()=>plot(8,8,174,72,0,0)+plot(203,8,88,26,1,1)+plot(203,54,88,26,2,2),()=>plot(8,8,282,26,1,0)+plot(8,54,132,26,0,1)+plot(160,54,130,26,2,0),()=>plot(8,8,131,72,2,1)+plot(159,8,131,72,0,0),()=>plot(8,8,80,72,0,2)+plot(109,8,181,72,1,0)]
 return `<div class="thumbnail" aria-hidden="true"><svg viewBox="0 0 299 88" preserveAspectRatio="xMidYMid meet">${panels[k]()}</svg></div>`
}
function recentLinks(){
 return `<h3>Recently opened</h3>${historyIds.map(id=>button(icon('history',14)+'<span>'+safe(records[id].title)+'</span>',`open(${id})`,'link recentItem')).join('')}`
}
function side(){
 const a=$('aside')
 a.innerHTML=a.innerHTML.split('<h3>Recent</h3>')[0].split('<div class="separator"></div>')[0]
 a.querySelector('.active')?.classList.remove('active')
 ;[...a.querySelectorAll('.link')].find(el=>el.textContent.trim()=='Dashboards')?.classList.add('active')
 a.insertAdjacentHTML('beforeend',(`<div class="separator"></div><h3>Service family</h3><label class="familySearch">${icon('search',14)}<input aria-label="Find a service" placeholder="Find a service…"></label><div id="familyList">${['',...familyNames].map((name,i)=>button(icon(name?'server':'layers',14)+'<span>'+(name||'All dashboards')+'</span>'+(family==name?space+icon('check',14):''),`choose('${name}')`,'link familyOption '+(family==name?'active':''))).join('')}</div><div class="separator"></div>${recentLinks()}`))
 const input=a.querySelector('.familySearch input')
 if(input)input.oninput=()=>a.querySelectorAll('.familyOption').forEach((el,i)=>el.hidden=!!i&&!el.textContent.toLowerCase().includes(input.value.trim().toLowerCase()))
 const grip=$('#resize');grip.onpointerdown=e=>{grip.setPointerCapture(e.pointerId);grip.onpointermove=m=>{widths.c=Math.max(190,Math.min(340,m.clientX-56));syncWidth()};grip.onlostpointercapture=()=>grip.onpointermove=null}
}
function list(){
 const filtered=records.filter(d=>(archived||!d.archived)&&(!family||d.service==family)&&d.title.toLowerCase().includes(term.trim().toLowerCase()))
 filtered.sort((a,b)=>(b.id>=fixtures.length?b.id+1:0)-(a.id>=fixtures.length?a.id+1:0));const rows=filtered.slice(earlier?20:0,earlier?40:20),gallery=false
 const top=$('#directoryHeading')
 top.innerHTML=`<strong>${term.trim()?'Search results':family||'Dashboards'}</strong><span class="amount">${rows.length} shown</span>${space}${gallery?'<span class="caption">Illustrative previews</span>':''}<span class="sortnote">${icon('arrow-down',14)} Last saved</span>${earlier?button(icon('arrow-left',15)+' Newer','older(false)','mini'):filtered.length>20?button('Older '+icon('arrow-right',15),'older(true)','mini'):''}`
 const out=$('#dashResults')
 out.className=gallery?'gallery':'resultTable dashTable'
 if(!rows.length){
 out.innerHTML=`<div class="emptyDash">${icon('search',22)}<b>No matching dashboards</b><span>Try another name or clear your filters.</span>${button('Clear filters','clear()','btn')}</div>`
 }else if(gallery){
 out.innerHTML=rows.map(d=>button(`${preview(d.id)}<div class="tilebody"><div class="tiletitle"><b>${safe(d.title)}</b>${archive(d)}${space}<code>r${d.revision}</code></div><div class="description">${d.description}</div><div class="tilemeta">${association(d)}${space}${access(d)}<span>${d.updated}</span></div></div>`,`open(${d.id})`,'tile')).join('')
 }else{
 out.innerHTML=`<table><thead><tr><th>Name</th><th>Association</th><th>Revision</th><th>Last saved ${icon('arrow-down',13)}</th><th>Your access</th></tr></thead><tbody>${rows.map(d=>`<tr class="${d.archived?'archivedRow':''}" onclick="directory.open(${d.id})"><td><button class="boardlink">${icon('layout-grid',15)}<b>${safe(d.title)}</b>${archive(d)}<span class="description">${d.description}</span></button></td><td>${association(d)}</td><td><code>r${d.revision}</code></td><td>${d.updated}</td><td>${access(d)}</td></tr>`).join('')}</tbody></table>`
 }
 out.scrollTop=0
 $('#erase').hidden=!term
}
function render(){
 shellDraw();side()
 $('#study').innerHTML='<b>Dashboard discovery</b>'+space+button('Reset','reset()','choice')+button(icon('sun')+(dark?'Light':'Dark'),'theme()','choice')
 const main=$('main')
 main.className='explore discovery mode'+layout
 main.innerHTML=`<div class="top">${action(icon('panel-left',17),'fold()','sq','Toggle sidebar')}<span class="muted">Observe</span>${right}Dashboards${space}${button(icon('plus',15)+' New dashboard','create()','btn primary')}</div>
 <section class="toolbar b"><div class="controls"><label class="findDashboard">${icon('search',16)}<input type="text" placeholder="Search dashboards by name…" aria-label="Search dashboards by name" maxlength="200">${button(icon('x',14),'erase()','mini','Clear search').replace('<button ','<button id="erase" ')}</label>
 ${folded||innerWidth<=740?button(icon('server',14)+(family||'All services')+down,'services()','btn scope'):family?button(family+icon('x',13),"choose('')",'tag','Clear service family'):''}
 <div class="segments">${['Active','With archived'].map((t,i)=>button(t,'archive('+!!i+')',archived==!!i?'on':'')).join('')}</div></div></section>
 <div id="directoryHeading"></div><div id="dashResults"></div>`
 const input=$('.findDashboard input');input.value=term
 input.oninput=()=>{term=input.value;earlier=false;list()}
 input.onkeydown=e=>{if(e.key=='Escape'){input.value='';input.oninput()}if(e.key=='Enter')$('#dashResults .boardlink,#dashResults .tile')?.click()}
 list()
 $('footer').innerHTML=`<span class="pair">${icon('eye',14)} Sample dashboards</span>Northstar ${space}${family||'All associations'}　·　${archived?'With archived':'Active'}`
}
function services(){
 const d=dialog()
 d.innerHTML=`<div class="line"><b>Service family</b>${space}${button(icon('x'),'close()','mini','Close')}</div>${['',...familyNames].map(n=>button(icon(n?'server':'layers',15)+(n||'All dashboards')+space+(family==n?icon('check',14):''),`choose('${n}')`,'link')).join('')}`
 d.showModal()
}
function open(id){
 const row=records[id],d=dialog()
 historyIds=[id,...historyIds.filter(j=>j!=id)].slice(0,3)
 side()
 d.innerHTML=`<div class="line"><b>${safe(row.title)}</b>${space}${button(icon('x'),'close()','mini','Close')}</div><p>${row.description||'Private dashboard draft'}</p><div class="tilemeta">${association(row)}${space}<code>r${row.revision}</code>${access(row)}</div><p class="boundary">This study ends at dashboard selection. The workspace opens here in the console.</p>${button('Back to dashboards','close()','btn')}`
 d.showModal()
}
function create(){
 const d=dialog()
 d.innerHTML=`<div class="line"><b>New dashboard</b>${space}${button(icon('x'),'close()','mini','Close')}</div><form id="draft"><label>Name<input required maxlength="200" placeholder="Dashboard name" autocomplete="off"></label><p>Private to you until you share it.</p><div class="line">${space}${button('Cancel','close()','btn').replace('<button ','<button type="button" ')}<button class="btn primary">Create</button></div></form>`
 d.showModal()
 const form=$('#draft'),input=form.querySelector('input');input.focus()
 form.onsubmit=e=>{e.preventDefault();if(!input.value.trim())return
 const id=records.length
 records.push({id,title:input.value.trim(),service:'',revision:1,updated:'Just now',access:'Manage',description:'Private dashboard draft'})
 d.close();term=family='';archived=earlier=false;render();open(id)}
}
function close(){dialog().close()}
function choose(n){close();family=n;earlier=false;render()}
function clear(){term=family='';archived=earlier=false;render()}
return {draw:render,layout:v=>{layout=v;render()},theme:()=>{dark=!dark;render()},create,open,close,choose,clear,services,reset:()=>{historyIds=[4,10,0];records.splice(fixtures.length);clear()},archive:v=>{archived=v;earlier=false;list();$('footer').lastChild.textContent='　'+(family||'All associations')+'　·　'+(archived?'With archived':'Active');document.querySelectorAll('.segments button').forEach((el,i)=>el.classList.toggle('on',!!i==v))},older:v=>{earlier=v;list()},erase:()=>{term='';$('.findDashboard input').value='';earlier=false;list();$('.findDashboard input').focus()}}
})()
draw=directory.draw
change=directory.layout
draw()
