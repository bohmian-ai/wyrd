// Service composition study. Only declaration data contributes to the graph and inventory.
window.serviceStudy=(()=>{
 const names=['support-desk'],versions=['3.2.0','3.1.0','3.0.0'],indices=[[38,37,36]]
 const kinds=['Agent','Prompt','Model','Data'],icons=['bot','message-square','box','database']
 const glyph=k=>icon(icons[kinds.indexOf(k)],15)
 const list=[
 ['returns','Agent','returns-agent','2.4.0',['follows-policy','refund-window','order-ownership','no-refund-promise','refund-amount-limit','policy-citation']],
 ['returns_es','Agent','returns-agent','2.4.0',['follows-policy','spanish-response']],
 ['router','Agent','case-router','1.0.0',['valid-destination','handoff-complete']],
 ['escalation','Agent','resolution-assistant','1.3.0',['customer-data-redaction']],
 ['policy','Prompt','refund-policy','1.2.0',['policy-citation']],
 ['triage','Prompt','return-triage','2.3.0',[]],
 ['summary','Prompt','summarize-ticket','1.0.0',['summary-grounded']],
 ['handoff','Prompt','handoff-notes','1.1.0',[]],
 ['intent','Model','intent-classifier','1.1.0',['intent-drift','intent-confidence']],
 ['ranker','Model','policy-ranker','2.2.0',['ranking-drift']],
 ['embeddings','Model','policy-embeddings','1.4.0',[]],
 ['cases','Data','refund-cases','1.1.0',['required-fields']],
 ['policies','Data','policy-library','3.0.0',[]],
 ['examples','Data','routing-examples','1.2.0',[]]
 ]
 const owner=['response-contract','support-latency','customer-data-redaction']
 const rows=list.map(([alias,kind,name,version,checks])=>({alias,kind,name,version,checks}))
 const exact=(kind,name,version)=>({kind,name,version})
 const rule=name=>({verifier:exact('Verifier',name,name=='refund-window'?'2.1.0':'1.0.0')})
 const b=(l,f,c='btn',h='')=>action(l,'serviceStudy.'+f,c,h)
 let v=0,layout='c',kind='',query='',scope='',mode='components',last=-1
 const components=()=>rows.slice(0,[14,8,2][v])
 const allBindings=()=>[{alias:'',checks:owner.slice(0,3-v)},...components()].flatMap(r=>r.checks.map(n=>({...rule(n),alias:r.alias})))
 const count=k=>components().filter(r=>!k||r.kind==k).length
 const caption=k=>k=='Data'?'Data':k+'s'
 const link=r=>r.name=='returns-agent'?'../agents/index.html?layout=c':r.name=='return-triage'?'../prompts/index.html?layout=c':null
 const textRef=r=>`<span class="sRef">${r.name}<code>v${r.version}</code></span>`
 const label=r=>link(r)?`<a class="sLink" href="${link(r)}${dark?'&dark':''}">${r.name} ${icon('arrow-up-right',13)}</a>`:`<span class="sName">${r.name}</span>`
 const byKind=()=>kinds.filter(k=>count(k))
 const controls=(l,button,{v:i})=>'<b>Service</b>'+space+button(i?'Full example':'Small example',i?'reset()':'switchTo(2)','choice')+button(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const entry='northstar.support.app:app'
 const refYaml=r=>`{ kind: ${r.kind}, name: ${r.name}, version: ${r.version} }`
 function yaml(){
 const binding=(n,indent)=>indent+'- verifier: '+refYaml(rule(n).verifier)
 return `apiVersion: wyrd/v1
kind: Service
metadata:
  name: support-desk
  version: ${versions[v]}
  labels:
    team: support
spec:
  service_type: agent
  entry_point: ${entry}
  components:
${components().map(r=>'    - alias: '+r.alias+'\n      ref: '+refYaml(r)+(r.checks.length?'\n      verified_by:\n'+r.checks.map(n=>binding(n,'        ')).join('\n'):'')).join('\n')}
  verified_by:
${owner.slice(0,3-v).map(n=>binding(n,'    ')).join('\n')}`
 }
 const iconBox=k=>`<i class="aIcon tone${kinds.indexOf(k)}">${glyph(k)}</i>`
 const summary=()=>`<div class="sSummary"><span>${icon('corner-down-right',15)} Entry point <code>${entry}</code></span>${space}${b(icon('shield-check',15)+(3-v)+' Service binding'+(v==2?'':'s'),`bindings('')`,'sJump') }<span>${allBindings().length-(3-v)} component bindings</span></div>`
 function graph(){
 const full=false,groups=byKind()
 return `<div class="sGraph ${full?'fullGraph':''}"><div class="sGraphTitle">${icon('git-branch',15)} Declared components</div>
 ${b(icon('server',20)+'<span>support-desk <small>v'+versions[v]+' · '+components().length+' components</small></span>',"selectKind('')",'sRoot','Show all components')}
 <div class="sGroups" style="--groups:${groups.length}">${groups.map(k=>{
 const rs=components().filter(r=>r.kind==k)
 return `<div class="sGroup">${b(iconBox(k)+'<strong>'+caption(k)+'</strong><b>'+rs.length+'</b>'+space+icon(kind==k?'x':'chevron-down',14),`selectKind('${k}')`,'sGroupBtn '+(kind==k?'selected':''),'Filter '+caption(k))}
 ${full?'<div class="sLeaves">'+rs.map(r=>`<div class="sLeaf"><span>${r.alias}${space}${r.checks.length?b(icon('shield-check',13)+r.checks.length,`bindings('${r.alias}')`,'sLeafCount','Bindings on '+r.alias):''}</span>${label(r)}<code>v${r.version}</code></div>`).join('')+'</div>':''}</div>`
 }).join('')}</div></div>`
 }
 function inventory(){
 const matched=components().filter(r=>(!kind||r.kind==kind)&&[r.alias,r.name,r.version].join(' ').includes(query.trim().toLowerCase()))
 return `<table class="sTable"><thead><tr><th>Alias</th><th>Kind</th><th>Card</th><th>Version</th><th>Bindings</th></tr></thead><tbody>${matched.map(r=>`<tr><td><code>${r.alias}</code></td><td><span class="sType tone${kinds.indexOf(r.kind)}">${glyph(r.kind)}${r.kind}</span></td><td>${label(r)}</td><td><code>${r.version}</code></td><td>${r.checks.length?b(icon('shield-check',14)+r.checks.length+right,`bindings('${r.alias}')`,'sBind','Bindings on '+r.alias):'<span class="muted">—</span>'}</td></tr>`).join('')}</tbody></table>`+(matched.length?'':empty())
 }
 const empty=()=>'<div class="sEmpty">No matches. '+b('Clear filters','clear()','mini')+'</div>'
 function verification(){
 const matches=allBindings().filter(x=>(scope=='*'||x.alias==scope)&&[x.verifier.name,x.verifier.version,x.alias||'Service',x.runs_on,...(x.on_failure||[])].join(' ').includes(query.trim().toLowerCase()))
 return `<table class="sTable sBound"><thead><tr><th>Verifier</th><th>Bound on</th><th>Runs on</th><th>On failure</th></tr></thead><tbody>${matches.map(x=>`<tr><td>${textRef(x.verifier)}</td><td>${x.alias?'<code>'+x.alias+'</code>':'<span class="sType">'+icon('server',14)+'Service</span>'}</td><td>${x.runs_on?x.runs_on:'<span class="muted">Explicit only</span>'}</td><td>${x.on_failure?x.on_failure.join(', '):'—'}</td></tr>`).join('')}</tbody></table>`+(matches.length?'':empty())
 }
 function content(){
 const isList=mode=='components'
 const options=isList?[['','All kinds'],...byKind().map(k=>[k,k])]:[['*','All subjects'],['','Service only'],...components().filter(r=>r.checks.length).map(r=>[r.alias,r.alias])]
 const current=components().find(r=>r.alias==scope)
 return `<div class="sToolbar"><div class="sTabs">${b('Components <b>'+components().length+'</b>',"selectKind('')",isList?'on':'') }${b('Verification <b>'+allBindings().length+'</b>',"bindings('*')",!isList?'on':'')}</div>
 <label class="findDashboard">${icon('search',15)}<input type="search" id="serviceFilter" aria-label="Search declaration" placeholder="${isList?'Search alias, Card or version…':'Search Verifier, alias, activation or destination…'}" oninput="serviceStudy.search(this.value)"></label>
 <select aria-label="${isList?'Kind':'Bound on'}" onchange="serviceStudy.filter(this.value)">${options.map(([val,label])=>`<option value="${val}" ${(isList?kind:scope)==val?'selected':''}>${label}</option>`).join('')}</select></div>
 ${!isList&&current?`<div class="sContext">${glyph(current.kind)}<code>${current.alias}</code>${right}${textRef(current)}${space}${b('All bindings '+icon('x',13),"bindings('*')",'mini')}</div>`:''}
 <div class="sResults">${isList?inventory():verification()}</div>`
 }
 function update(){const host=$('#sWorkspace');host.innerHTML=workspace();$('#serviceFilter').value=query}
 function workspace(){return ((graph()))+summary()+content()}
 function selectKind(k){kind=mode=='components'&&k==kind?'':k;mode='components';query='';update()}
 function bindings(alias){mode='bindings';scope=alias;query=kind='';update();if(innerWidth<760)$('.sToolbar').scrollIntoView({block:'start'})}
 function body({view,layout:l,meta,identityBlock,section,b:shared}){
 v=view.v;layout=l
 if(v!=last){kind=query='';mode='components';scope='*';last=v}
 if(view.tab=='YAML')return '<div class="pSource">'+promptStudy.source(yaml())+'</div>'
 if(view.tab=='Versions')return section('Versions','<div class="versionList">'+versions.map((s,i)=>'<div>'+shared('v'+s,'switchTo('+i+')','versionName')+'<span>'+meta(0,i).registered+'</span>'+space+(i==v?'<strong>Current</strong>':'')+'</div>').join('')+'</div>')
 if(view.tab=='Files')return section('Files','No files registered for this version.')
 if(view.tab=='Charts')return section('Charts','The Service Charts workspace is outside this Overview study.')
 const other=`<div class="sMore"><details><summary>Deployment</summary><p>Service type　<code>agent</code></p><p>Entry point　<code>${entry}</code></p></details><details><summary>Telemetry correlation</summary><p>Authenticate with this Service version’s credential to record <code>workload_card_uid</code>. Set <code>wyrd.card_uid</code> for the exact subject of each record.</p><code>${meta().uid}</code></details><details><summary>Relationships</summary><p>Referenced by · No incoming references to show.</p><p>References</p>${[...new Set([...components().map(r=>r.kind+' / '+r.name+' @ '+r.version),...allBindings().flatMap(x=>[x.verifier].filter(Boolean).map(r=>r.kind+' / '+r.name+' @ '+r.version))])].map(x=>'<p><code>'+x+'</code></p>').join('')}</details></div>`
 return `<div class="servicePage"><div id="sWorkspace">${workspace()}</div>${other}${identityBlock()}</div>`
 }
 return {kinds:['Service'],parent:'Services',names,glyph:'server',tabs:['Overview','Charts','Versions','Files','YAML'],versions,indices,controls,body,bindings,selectKind,clear:()=>{query=kind='';scope='*';update()},search:s=>{query=s;$('.sResults').innerHTML=mode=='components'?inventory():verification()},filter:s=>{if(mode=='components')kind=s;else scope=s;update()}}
})()
