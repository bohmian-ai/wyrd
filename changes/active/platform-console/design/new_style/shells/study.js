// Shared console shell.
const baseDraw=draw
let variant='c',folded=false
const widths={c:208}
const navItems=[['house','Home'],['boxes','Registry'],['shield-check','Verify'],['git-pull-request','Review'],['activity','Observe'],['waypoints','Gateway'],['database','Bifrost']]
const recent=[['circle-x','refund-window','execution'],['activity','support-desk.request','trace'],['history','All executions','verify']]
const brand=rail().match(/<svg.*?<\/svg>/)[0]
const activeGroup=()=>page=='trace'?'Observe':'Verify'
function product([glyph,name]){
 const current=name===activeGroup(), target=name=='Verify'?'verify':name=='Observe'?'trace':''
 const label=icon(glyph,(20))+((''))
 const cls='product '+(current?'on':'')
 return target?action(label,`go('${target}')`,cls,name):`<div class="${cls}" title="${name}">${label}</div>`
}
function sections(){
 return page=='trace'?['Overview','Traces','Logs','Metrics','Browser','Dashboards'].map((n,i)=>`<div class="link ${i==1?'active':''}">${icon(['layout-grid','waypoints','scroll-text','chart-line','panel-left','chart-column'][i])}${n}</div>`).join(''):
 link(icon('list-checks')+' Executions','verify','link active')+'<div class="link">'+icon('shield-check')+' Verifiers</div>'
}
function navigation(){
 const integrated=false
 const shortcuts=`<div class="bottom">${product(['circle-help','Help'])}${product(['settings','Settings'])}<div class="who"><span class="avatar">JD</span>${integrated?'Jane Doe':''}</div></div>`
 return (integrated?'':`<nav>${brand}${navItems.map(product).join('')}${space}${shortcuts}</nav>`)+
 `<aside><div class="org line">${integrated?brand:''}<strong>Wyrd</strong><span class="muted">/</span>Northstar ${space}${down}</div>
 ${action(icon('search')+' Jump to…'+space+'<kbd>⌘ K</kbd>',"palette()","link finder")}
 ${integrated?'<div class="products">'+navItems.map(x=>product(x)+(x[1]==activeGroup()?'<div class="nested">'+sections()+'</div>':'')).join('')+'</div>':'<h3>'+activeGroup()+'</h3>'+sections()}
 <h3>Recent</h3>${recent.map(([i,name,p])=>link(icon(i)+'<span>'+name+'</span>',p)).join('')}
 ${integrated?space+shortcuts:`<div class="separator"></div><h3>${page=='verify'?'Filters':'Related'}</h3>${page=='verify'?$('aside > .filter:last-child')?.innerHTML?.replace('<h3>Verdict</h3>', '<div class="link subheading">Verdict</div>')||'':link(icon('list-checks')+' Executions','verify')+link(icon('activity')+' Trace','trace')}`}
 </aside><div id="resize" title="Resize navigation"></div>`
}
function change(v){variant=v;folded=false;draw()}
function fold(){folded=!folded;draw()}
function navigate(p){document.querySelectorAll('dialog[open]').forEach(d=>d.close());go(p)}
function palette(){
 const d=$('#jump')
 d.innerHTML=`<div class="line">${icon('search')}<input placeholder="Jump to a page or recent item" aria-label="Search destinations"></div>${[['list-checks','Verify / Executions','verify'],['circle-x','Judgment / refund-window','execution'],['activity','Trace / support-desk.request','trace']].map(([i,t,p])=>action(icon(i)+t,`navigate('${p}')`,'link')).join('')}`
 d.showModal();d.querySelector('input').oninput=e=>d.querySelectorAll('button').forEach(b=>b.hidden=!b.textContent.toLowerCase().includes(e.target.value.toLowerCase()))
}
function facets(){
 const d=$('#facets')
 d.innerHTML='<h2>Verdict</h2>'+['All',...verdicts].map((v,i)=>action(v+space+fmt(i?counts[i-1]:total),`filter='${i?v:''}';this.closest('dialog').close();draw()`,'link')).join('')
 d.showModal()
}
document.querySelectorAll('dialog').forEach(d=>d.onclick=e=>{if(e.target===d)d.close()})
function syncWidth(){document.documentElement.style.setProperty('--sidebar',widths[variant]+'px')}
draw=function(){
 baseDraw()
 document.body.dataset.variant=variant
 document.body.classList.toggle('fold',folded)
 document.body.classList.toggle('clean',q.has('clean'))
 syncWidth()
 $('#study').innerHTML='<b>Shell study</b>'+space+`<span class="hint">${folded?0:widths[variant]} + ${56} px</span>`+action(icon('sun')+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 const previousScroll=$('aside').scrollTop
 const nodes=navigation()
 $('aside').remove();$('nav').remove();$('#app').insertAdjacentHTML('afterbegin',nodes)
 $('aside').scrollTop=previousScroll
 const crumb=$('.crumb').outerHTML
 $('.top').innerHTML=action(icon('panel-left',17),'fold()','sq','Toggle sidebar (⌘B)')+crumb+space+action(icon('search',17),'palette()','sq','Jump to (⌘K)')+`<span class="pair optional">${icon('share-2')} Share</span>${icon('ellipsis',18)}`
 if(page=='verify'){
 $('.tools').insertAdjacentHTML('afterbegin',action(icon('funnel')+(filter||'Filters')+down,'facets()','btn'))
 $('.tools .primary').onclick=()=>rows()
 $('.group').innerHTML=`<span id="count"></span>${space}<span class="pair">${icon('columns-2')} Columns</span>　<span class="pair">${icon('arrow-down')} Newest first ${down}</span>`
 rows()
 }
 $('footer').innerHTML=`<span class="pair"><i></i>Connected</span><span>Northstar</span> / <span>Production</span>${space}<span>support-desk @ 1.8.0</span>${icon('clock',13)} 14:00 – 15:00 UTC`
 $('#resize').onpointerdown=e=>{
 const left=$('aside').getBoundingClientRect().left,grip=e.target
 grip.setPointerCapture(e.pointerId)
 grip.onpointermove=ev=>{widths[variant]=Math.max(190,Math.min(340,Math.round(ev.clientX-left)));syncWidth();$('.hint').textContent=widths[variant]+' + '+left+' px'}
 grip.onlostpointercapture=()=>grip.onpointermove=null
 }
}
document.addEventListener('keydown',e=>{
 if($('dialog[open]'))return
 if(e.metaKey||e.ctrlKey){if(['k','b'].includes(e.key)){e.preventDefault();e.key=='k'?palette():fold()}return}
 if(e.target.tagName=='INPUT')return
 if(e.key=='d'){dark=!dark;draw()}
 if(e.key=='Escape'&&folded)fold()
})
draw()
