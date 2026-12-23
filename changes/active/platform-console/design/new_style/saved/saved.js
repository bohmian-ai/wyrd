// Offline comparison. A draft and a saved definition never share editor state.
const savedStudy=(()=>{
page='trace';variant='c'
const b=(label,fn,cls='btn',title='')=>action(label,'savedStudy.'+fn,cls,title)
const names=['Gateway latency','Payment retries','Order volume','Agent response time','Search latency','Checkout latency','Cart failures','Inventory lookups','Cache errors','Refund duration','Checkout errors','API requests','Worker throughput','Billing failures','Gateway requests','Order latency','Agent errors','Payment latency','Checkout baseline','Legacy checkout']
const services=['gateway','payments','orders','support-agent','search','checkout','cart','inventory','cache','refunds','checkout','gateway','worker','billing','gateway','orders','support-agent','payments','checkout','checkout']
const assets=[0,1].flatMap(k=>names.map((name,i)=>({id:i+20*k,k,name:k?name:name+' by operation',service:services[i],revision:[8,3,12,5,2,7,4,1,16,9][i%10],access:['Edit','Manage','Read','Edit','Read'][i%5],time:['4 min ago','12 min ago','23 min ago','48 min ago','1 hr ago','2 hr ago','3 hr ago','4 hr ago','6 hr ago','8 hr ago','Yesterday','Yesterday','Dec 15','Dec 15','Dec 14','Dec 13','Dec 12','Dec 11','Dec 9','Dec 3'][i],archived:i==19})))
let layout='c',library=true,kind=1,service='',term='',archive=false,opened=null,recentIds=[25,1,23,4],ran=false,schema=false
const metric=a=>/failures|errors|retries/i.test(a.name)?'errors':/time|latency|duration|baseline/i.test(a.name)?'p95_ms':'spans'
const query=a=>`SELECT name AS operation,
       count(*) AS spans,
       count(*) FILTER (WHERE status_code = 2) AS errors,
       approx_percentile_cont(duration_nano, 0.95) / 1e6 AS p95_ms
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= CAST($1 AS TIMESTAMP)
  AND start_time_unix_nano <  CAST($2 AS TIMESTAMP)
  AND service_name = '${a.service}'
GROUP BY name
ORDER BY ${metric(a)} DESC`
let draft=query(assets[25])+'\nLIMIT 10',source=''
const glyph=a=>icon(a.k?'chart-column':'file-code',15)
const link=(a,cls='')=>b(glyph(a)+'<span>'+a.name+'</span>',`open(${a.id})`,'link recentItem '+cls,a.name)
const tabs=()=>'<div class="segments">'+['Queries','Charts'].map((t,i)=>b(t,'kind('+i+')',kind==i?'on':'')).join('')+'</div>'
const search=()=>`<label class="findDashboard">${icon('search',15)}<input type="search" placeholder="Search ${kind?'charts':'queries'}…" aria-label="Search titles"></label>`
const select=()=>`<select class="btn" aria-label="Service family" onchange="savedStudy.service(this.value)"><option value="">All services</option>${[...new Set(services)].sort().map(s=>`<option ${s==service?'selected':''}>${s}</option>`).join('')}</select>`
const archived=()=>`<label class="wbTime"><input type="checkbox" ${archive?'checked':''} onchange="savedStudy.archive(this.checked)">With archived</label>`
function sidebar(){
 const a=$('aside')
 a.innerHTML=a.querySelector('.org').outerHTML+b(icon('terminal',16)+'SQL Workbench','draft()','link '+(!library?'active':''))+b(icon('bookmark',16)+'Saved','library()','link '+(library?'active':''))+'<div class="separator"></div>'
 if(false&&!schema)a.innerHTML+=`<div class="sideTools">${tabs()}${search()}${select()}${archived()}</div><div id="matches"></div>`
 a.innerHTML+='<h3>Recently opened</h3>'+recentIds.map(i=>link(assets[i],opened?.id==i?'active':'')).join('')
 if(library)a.innerHTML+='<div class="separator"></div><h3>Service family</h3>'+['',...new Set(services)].sort().map(s=>b(icon(s?'server':'layers',14)+(s||'All services'),`service('${s}')`,'link recentItem '+(s==service?'active':''))).join('')
 if(true||schema||!library)a.innerHTML+='<h3>Current draft</h3>'+b(icon('file-code',15)+'<span>Checkout spans</span><i></i>','draft()','link recentItem draftLink','Return to edited SQL')
 if(!library)a.innerHTML+=b((schema?down:right)+icon('database',15)+'Schema','schema()','link schemaToggle')+(schema?'<div class="wbCols">'+['traces.spans','service_name','name','duration_nano','status_code','start_time_unix_nano'].map(s=>'<div>'+s+'</div>').join('')+'</div>':'')
}
function matches(){
 const rows=assets.filter(a=>a.k==kind&&(!service||a.service==service)&&(archive||!a.archived)&&a.name.toLowerCase().includes(term.trim().toLowerCase()))
 const el=$('#matches');if(!el)return
 const none='<p class="noMatch">No matches. '+b('Clear filters','clear()','mini')+'</p>'
 if(!library){el.innerHTML=rows.map(a=>link(a,opened?.id==a.id?'active':'')).join('')||none;return}
 el.innerHTML=`<div id="directoryHeading"><strong>${kind?'Charts':'Queries'}</strong><span class="amount">${rows.length} shown</span>${service?b(service+icon('x',13),"service('')",'tag'):''}${space}<span class="caption">Last saved first</span></div>`+(rows.length?`<div class="resultTable"><table><thead><tr><th>Title</th><th>Service family</th><th>Revision</th><th>Access</th><th>Last saved ${icon('arrow-down',13)}</th></tr></thead><tbody>${rows.map(a=>`<tr onclick="if(!event.target.closest('button')) savedStudy.open(${a.id})"><td>${b(glyph(a)+'<b>'+a.name+'</b>'+(a.archived?'<small>Archived</small>':''),'open('+a.id+')','boardlink')}</td><td><span class="assoc">${icon('server',14)}${a.service}</span></td><td><code>r${a.revision}</code></td><td><span class="access">${icon(({Read:'eye',Edit:'file-code',Manage:'key-round'})[a.access],14)}${a.access}</span></td><td>${a.time}</td></tr>`).join('')}</tbody></table></div>`:none)
}
function editor(){
 const text=opened?source:draft
 const points=[['POST /checkout',810],['validate_cart',534],['authorize',422],['reserve_items',281],['quote_shipping',172],['get_session',102],['read_cache',45]]
 return `<div class="wbSplit wb-c" style="--edit:${text.split('\n').length*20+68}px"><section class="wbEdit"><div class="wbLine">${opened?glyph(opened):icon('file-code',15)}<strong>${opened?opened.name:'Checkout spans'}</strong>${opened?'r'+opened.revision+' · '+opened.access:'Edited'}${space}${opened?b('Return to draft','draft()','btn'):''}</div><div class="wbText"><pre id="numbers"></pre><pre id="source"></pre><textarea aria-label="SQL draft" wrap="off" spellcheck="false" ${opened?'readonly':''}>${escapeText(text)}</textarea></div></section><div id="wbDivider"></div>
 <section class="wbOut"><div class="resultbar"><strong>${opened?.k?'Chart':'Results'}</strong>${opened?.k?'Operation · '+metric(opened):''}${space}<span class="wbTime">${ran?'Sample output':'Ready to run'}</span></div>
 ${!ran?`<div class="standby">${icon(opened?.k?'chart-column':'table-2',28)}<strong>${opened?'Definition loaded':'Query edited'}</strong>Run to view ${opened?.k?'the chart':'results'} for the last hour.</div>`:opened?.k?`<div class="wbChart"><strong>${metric(opened)} by operation</strong>${points.map(([label,v])=>`<div><span>${label}</span><em style="width:${v/13}%"></em>${v}</div>`).join('')}</div>`:`<div class="resultTable"><table><thead><tr><th>operation</th><th>spans</th><th>errors</th><th>p95_ms</th></tr></thead><tbody>${points.map(([l,v],i)=>`<tr><td>${l}</td><td>${v*8}</td><td>${7-i}</td><td>${v}</td></tr>`).join('')}</tbody></table></div>`}</section></div>`
}
function drawPage(){
 shellDraw()
 $('#study').innerHTML='<b>Saved work</b>'+space+b('Reset view','reset()','choice')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 document.querySelectorAll('nav .product').forEach((x,i)=>x.classList.toggle('on',i==6))
 const g=$('#resize');g.onpointerdown=e=>{g.setPointerCapture(e.pointerId);g.onpointermove=m=>{widths.c=Math.max(190,Math.min(340,m.clientX-56));syncWidth()};g.onlostpointercapture=()=>g.onpointermove=null}
 sidebar()
 const main=$('main');main.className='explore savedView '+(library?'discovery':'workbenchStudy')
 main.innerHTML=`<div class="top">${action(icon('panel-left',17),'fold()','sq','Toggle sidebar')}<span class="muted">Bifrost</span>${right}<strong>${library?'Saved':'SQL Workbench'}</strong>${space}${library?b(icon('terminal',15)+' Resume draft','draft()','btn'):b(icon('bookmark',15)+' Saved','library()')+'<span class="wbTime">Last 1h</span>'+b(icon('play',14)+' Run','run()','btn primary')}</div>`+(library?`<section class="toolbar b"><div class="controls">${tabs()}${search()}${folded||innerWidth<=1030?select():''}${archived()}</div></section><div id="matches"></div>`:editor())
 const input=$('.findDashboard input');if(input){input.value=term;input.oninput=()=>{term=input.value;matches()};input.onkeydown=e=>{if(e.key=='Enter')$('#matches button')?.click()};matches()}
 const t=$('.wbText textarea')
 if(t){t.oninput=()=>{if(!opened)draft=t.value;$('#numbers').textContent=t.value.split('\n').map((_,i)=>i+1).join('\n');$('#source').innerHTML=escapeText(t.value).replace(/'[^']*'|\b(SELECT|AS|FROM|WHERE|AND|GROUP BY|ORDER BY|DESC|LIMIT|FILTER|TIMESTAMP|count|approx_percentile_cont|CAST)\b|\$[12]|\b\d+(?:\.\d+|e6)?\b/g,v=>`<span class="${/^[A-Z]/.test(v)?'kw':/^[a-z]/.test(v)?'func':'num'}">${v}</span>`)};t.oninput();t.onscroll=()=>{$('#numbers').style.transform=`translateY(-${t.scrollTop}px)`;$('#source').style.transform=`translate(-${t.scrollLeft}px,-${t.scrollTop}px)`}}
 $('footer').innerHTML=`<span class="pair">${icon('eye',14)} Sample data</span> Northstar / Bifrost ${space}${icon('file-code',14)} Checkout spans · Edited　 UTC`
}
function go(v){layout=v;opened=null;ran=v=='a';schema=false;library=v!='a';folded=false;drawPage()}
window.addEventListener('keydown',e=>{if(e.target.tagName=='TEXTAREA')e.stopImmediatePropagation()},true)
return {draw:drawPage,layout:go,reset:()=>{kind=1;service=term='';archive=false;go(layout)},theme:()=>{dark=!dark;drawPage()},service:v=>{service=v;drawPage()},kind:v=>{kind=v;drawPage()},archive:v=>{archive=v;matches()},clear:()=>{service=term='';archive=false;drawPage()},library:()=>{library=true;schema=false;folded=false&&innerWidth<=1030;drawPage()},draft:()=>{if(innerWidth<=1030)folded=false;opened=null;library=false;ran=false;drawPage()},schema:()=>{schema=!schema;drawPage()},run:()=>{ran=true;drawPage()},open:i=>{if(innerWidth<=1030)folded=false;opened=assets[i];source=query(opened);recentIds=[i,...recentIds.filter(id=>id!=i)].slice(0,4);library=ran=false;drawPage()}}
})()
draw=savedStudy.draw;change=savedStudy.layout;change('c')
