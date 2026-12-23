// Shared frame for the approved Card and Run studies.
const detailStudy=(()=>{
page='trace';variant='c'
const b=(l,f,c='btn',h='')=>action(l,'detailStudy.'+f,c,h)
const study=window.verifierStudy||window.mcpStudy||window.artifactCardStudy||window.plotStudy||window.parameterStudy||window.artifactStudy||window.hardwareStudy||window.lineageStudy||window.comparisonStudy||window.metricStudy||window.runStudy||window.experimentStudy||window.dataStudy||window.modelStudy||window.serviceStudy||window.agentStudy||window.promptStudy
const versions=study?.versions||['1.2.0','1.2.0-rc.1','1.1.0','1.0.0']
const indices=study?.indices||[[27,19,14,4],[null,28,16,5]]
const kinds=study?.kinds||['Prompt','Agent'],names=study?.names||['refund-policy','refund-assistant']
const defaults=()=>({agent:study?.initialAgent||0,v:Math.max(0,versions.indexOf(q.get("version"))),tab:study?.initialTab||study?.tabs?.[0]||'Overview',compare:-1})
let view=defaults(),layout='c',chooser=false
const available=()=>versions.map((v,i)=>i).filter(i=>indices[view.agent][i]!=null)
const ref=(a=view.agent,i=view.v)=>kinds[a]+'/'+names[a]+'@'+versions[i]
function meta(a=view.agent,i=view.v){
 const id=indices[a][i],date=new Date(Date.UTC(2026,10,1)+(id>=35?34*119280000+3600000+(id-35)*60000:id*119280000)),stamp=date.getTime().toString(16).padStart(12,'0')
 const uid=stamp.slice(0,8)+'-'+stamp.slice(8)+'-7b10-893c-'+(BigInt(id+7)*931763919191n).toString(16).padStart(12,'0')
 return {uid,registered:date.toLocaleDateString('en-US',{month:'short',day:'numeric',year:'numeric',timeZone:'UTC'}),deprecated:!a&&i==3}
}
const badge=i=>meta(view.agent,i).deprecated?`<span class="cardState deprecated">${icon('circle-dashed',14)}Deprecated</span>`:`<span class="cardState active">${icon('circle-check',14)}Active</span>`
const cardLink=(a,i)=>b(icon(a?'bot':'message-square',15)+names[a]+'<code>v'+versions[i]+'</code>'+icon('arrow-up-right',14),`visit(${a},${i})`,'refLink')
function sidebar(){
 const aside=$('aside')
 const nav=(title,glyph,kind)=>`<a class="link ${kind==kinds[view.agent]?'active':''}" href="../registry/index.html?layout=c&kind=${kind}${dark?'&dark':''}">${icon(glyph,15)}${title}</a>`
 aside.innerHTML=aside.querySelector('.org').outerHTML+nav('Services','server','Service')+nav('All Cards','boxes','')+nav('Experiments','flask-conical','Experiment')+'<div class="separator"></div><h3>Card kind</h3>'+['Data','Model','Artifact','Prompt','Agent','Mcp','Verifier','Repository'].map((s,i)=>nav(s,['database','box','package','message-square','bot','network','shield-check','git-branch'][i],s)).join('')
 document.querySelectorAll('nav .product').forEach((x,i)=>x.classList.toggle('on',i==1))
 if(study?.sidebar)study.sidebar(aside)
 const grip=$('#resize');grip.onpointerdown=e=>{grip.setPointerCapture(e.pointerId);grip.onpointermove=m=>{widths.c=Math.max(190,Math.min(340,m.clientX-56));syncWidth()};grip.onlostpointercapture=()=>grip.onpointermove=null}
}
function header(){
 if(study?.runHeader)return study.runHeader(view,b)
 const {agent:a,v,tab}=view,{uid,registered}=meta()
 const key=`<span class="identity">${icon(study?.glyph||(a?'bot':'message-square'),17)}<span>${kinds[a]}</span><strong>${names[a]}</strong>${b('v'+versions[v]+down,'choose()','btn versionBtn','Choose version')}${badge(v)}</span>`
 const facts=`<span class="headerFacts"><span title="${uid}">UID <code>${uid.slice(0,8)}…${uid.slice(-5)}</code>${b(icon('copy',13),"copy('uid')",'mini','Copy UID')}</span><span>Registered ${registered}</span></span>`
 const actions=`<span class="headActions">${b(icon('copy',14)+' Copy ref',"copy('ref')",'btn','Copy Card reference')}${!a&&!window.verifierStudy&&indices[1]?.[v]!=null?b('Open '+names[1]+' '+icon('arrow-up-right',14),'visit(1,'+v+')','btn primary'):''}</span>`
 const foldBtn=action(icon('panel-left',17),'fold()','sq','Toggle sidebar')
 const cards=`<a class="toCards" href="../registry/index.html?layout=c&kind=${kinds[a]}${dark?'&dark':''}">${study?.parent||"Cards"}</a>`
 const tabs=`<div class="cardTabs">${(study?.tabs||(a?['Overview','Files','YAML']:['Overview','Versions','Files','YAML'])).map(t=>b(t,`tab('${t}')`,tab==t?'current':'')).join('')}</div>`
 const row=(s,cls='')=>'<div class="cardBar '+cls+'">'+s+'</div>'
 return row(foldBtn+cards+right+key+space+actions,'first')+row(tabs+space+facts,'tabBar')
}
const section=(title,body,cls='')=>`<section class="detailSection ${cls}"><h2>${title}</h2><div>${body}</div></section>`
const facts=items=>'<dl class="keyValues">'+items.map(([label,value])=>'<dt>'+label+'</dt><dd>'+value+'</dd>').join('')+'</dl>'
const identityBlock=()=>section('Metadata',facts([['UID','<code>'+meta().uid+'</code>'+b(icon('copy',14),"copy('uid')",'mini','Copy full UID')],['Registered',meta().registered],['labels.team','<code>support</code>']]))
function render(){
 shellDraw();sidebar()
 $('#study').innerHTML=study.controls(layout,b,view)
 const main=$('main');main.className='detailStudy layout-c promptStudy mode-'+layout
 const content=study.body({view,layout,meta,cardLink,b,badge,identityBlock,section,facts,available})
 main.innerHTML=`<div class="persistent">${header()}</div><div class="reading">${content}</div>`
 $('footer').innerHTML=`<span class="pair">${icon('eye',14)} Sample Card</span><span id="detailMsg">Northstar / Registry</span>${space}<span class="pair">${ref()}</span>`
 if(chooser){
 const anchor=$('.versionBtn').getBoundingClientRect()
 const pop=document.createElement('div');pop.id='versionChoices';pop.style.top=anchor.bottom+5+'px';pop.style.left=Math.min(innerWidth-255,anchor.left)+'px'
 pop.innerHTML='<div>Choose version</div>'+available().map(i=>b('v'+versions[i]+space+(i==view.v?icon('check',15):''),'switchTo('+i+')','versionOption '+(i==view.v?'current':''))).join('')
 main.append(pop);pop.querySelector('.current').focus({preventScroll:true})
 }
}
function navigateTo(patch){view={...view,...patch};chooser=false;history.pushState({cardView:view},'');render()}
window.addEventListener('popstate',e=>{view=e.state?.cardView||defaults();chooser=false;render()})
document.addEventListener('pointerdown',e=>{if(chooser&&!e.target.closest('#versionChoices,.versionBtn')){chooser=false;$('#versionChoices')?.remove()}})
document.addEventListener('keydown',e=>{if(e.key=='Escape'&&chooser){e.stopImmediatePropagation();chooser=false;$('#versionChoices')?.remove();$('.versionBtn')?.focus()}},true)
return {draw:render,layout:v=>{layout=v;chooser=false;render()},theme:()=>{dark=!dark;chooser=false;render()},choose:()=>{const top=$('.reading').scrollTop;chooser=!chooser;render();$('.reading').scrollTop=top},visit:(agent,v)=>navigateTo({agent,v,tab:'Overview',compare:-1}),switchTo:v=>navigateTo({v,compare:-1}),tab:tab=>navigateTo({tab,compare:-1}),compare:compare=>navigateTo({compare}),reset:()=>navigateTo(defaults()),copy:async kind=>{await navigator.clipboard.writeText(kind=='uid'?meta().uid:ref());$('#detailMsg').textContent=kind=='uid'?'UID copied':'Copied '+ref()}}
})()
draw=detailStudy.draw;change=detailStudy.layout;change('c')
