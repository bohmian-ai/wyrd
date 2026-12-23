// Agent declaration study. Reuse the Prompt study's exact definitions and role treatment.
window.agentStudy=(()=>{
 const prompts=window.promptStudy, versions=['2.4.0', '2.3.0','2.2.0'],indices=[[],[34,33,27]]
 const many=window.bindingStudy
 if(many){versions[0]='2.5.0';indices[1][0]=35}
 const glyphs=['message-square','route','network','shield-check']
 const labels=['Prompt','Execution route','Tool source','Verification']
 const names=['return-triage','returns-agent']
 const controls=(layout,b,{v})=>many?many.controls(b,v):'<b>Agent</b>'+space+b(v?'Full example':'Minimal example',v?'reset()':'switchTo(1)','choice')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const promptIndex=v=>Math.max(0,v-1)
 const pv=v=>prompts.versions[promptIndex(v)]
 const promptLink=v=>`<a class="linkedPrompt" href="../prompts/index.html?layout=c&version=${pv(v)}${dark?'&dark':''}">return-triage <code>v${pv(v)}</code>${icon('arrow-up-right',14)}</a>`
 function yaml(v){return `apiVersion: wyrd/v1
kind: Agent
metadata:
  name: returns-agent
  version: ${versions[v]}
  labels:
    team: support
spec:
  prompt:
    kind: Prompt
    name: return-triage
    version: ${pv(v)}
  execution_route:
    kind: wyrd_gateway
    deployment: openai
${v?'  run_config:\n    max_iterations: 1':`  tool_sources:
    - kind: mcp
      name: order-tools
      version: 1.0.0
      only: [get_order, get_return_window]
  run_config:
    max_iterations: 6
    tool_concurrency_cap: 2
    timeout_ms: 30000
  verified_by:
${many?many.yaml:`    - verifier:
        kind: Verifier
        name: follows-policy
        version: 1.0.0`}`}`}
 const iconBox=i=>`<i class="aIcon tone${i}">${icon(glyphs[i],17)}</i>`
 function node(i,v){
 const name=many&&!v&&i==3?many.count+' Verifiers':['return-triage','wyrd_gateway','order-tools','follows-policy'][i]
 const sub=many&&!v&&i==3?'Verification':['Prompt · v'+pv(v),'Route · openai','Mcp · v1.0.0','Verifier · v1.0.0'][i]
 return `<button type="button" class="aNode node${i}" aria-controls="part${i}" data-part="${i}" onclick="agentStudy.focusPart(${i})" aria-label="Inspect ${labels[i]}">${iconBox(i)}<span><small>${sub}</small><strong>${name}</strong></span>${icon('chevron-down',14)}</button>`
 }
 const title=(glyph,text)=>`<h2>${icon(glyph,16)}${text}</h2>`
 function diagram(v,layout){
 const compact=true,ids=v?[0,1]:[0,1,2,3]
 const root=`<div class="aRoot">${icon('bot',22)}<span><strong>returns-agent</strong><small>Agent · v${versions[v]}</small></span></div>`
 const links=compact?(v?'M500 0 V16 M250 32 V22 Q250 16 256 16 H744 Q750 16 750 22 V32':'M500 0 V16 M125 32 V22 Q125 16 131 16 H869 Q875 16 875 22 V32 M375 32 V22 Q375 16 381 16 M625 32 V22 Q625 16 619 16'):(v?'M220 120 H780':'M235 56 H276 C330 56 305 120 373 120 H627 C695 120 670 56 724 56 H765 M235 184 H276 C330 184 305 120 373 120 M627 120 C695 120 670 184 724 184 H765')
 return `<section class="composition ${compact?'smallMap':'largeMap'} ${v?'sparse':''}"><div class="mapLabel">${title('git-branch','Declared composition')}</div><div class="aDiagram">${root}<svg class="branches" viewBox="0 0 1000 ${compact?32:240}" preserveAspectRatio="none" aria-hidden="true"><path d="${links}"/></svg><div class="aNodes">${ids.map(i=>node(i,v)).join('')}</div></div></section>`
 }
 const pair=(key,value)=>`<span class="aPair"><span>${key}</span><code>${value}</code></span>`
 function limits(v){
 return `<div class="aLimits">${title('sliders-horizontal','Run configuration')}${pair('Max iterations',v?1:6)}${v?'':pair('Tool concurrency cap',2)+pair('Timeout','30,000 ms')}</div>`
 }
 function specSections(v,layout){
 const route=`<div class="aRow">${pair('Route','wyrd_gateway')}${pair('Deployment','openai')}</div>`
 const tools=v?'No tools declared.':`<div class="aRow"><span class="aExact">${icon('network',15)}order-tools <code>v1.0.0</code></span>${pair('Source','Mcp')}<span class="aTools"><code>get_order</code><code>get_return_window</code></span></div>`
 const binding=many&&!v?many.panel():v?'No verification bindings declared.':`<div class="aRow"><span class="aExact">${icon('shield-check',15)}follows-policy <code>v1.0.0</code></span>${pair('Activation','Explicit only')}</div>`
 const prompt=`<div class="aRow">${promptLink(v)}${pair('Provider','openai')}${pair('Model','gpt-4o')}</div><div class="aMessages">${prompts.renderMessages(promptIndex(v))}</div>`
 const parts=[prompt,route,tools,binding],brief=['return-triage  ·  v'+pv(v),'wyrd_gateway  /  openai',v?'None':'order-tools  ·  v1.0.0   /   2 selected',many&&!v?many.count+' bindings':v?'None':'follows-policy  ·  v1.0.0   /   Explicit only']
 {}
 return `<div class="aParts">${[0,1,2,3].map(i=>`<details id="part${i}" ${i==0?'open':''}><summary>${iconBox(i)}<strong>${labels[i]}</strong><span>${brief[i]}</span>${space}${icon('chevron-down',16)}</summary><div class="aContent">${parts[i]}</div></details>`).join('')}</div>`
 }
 function body({view,layout,section,identityBlock}){
 const {v,tab}=view
 if(many)many.reset()
 if(tab=='Files')return section('Files','No files registered for this version.')
 if(tab=='YAML')return '<div class="pSource">'+prompts.source(yaml(v))+'</div>'
 const rel=many&&!v?many.relationships(promptLink(v)):`<div class="aRel">${title('git-branch','Relationships')}<div><span>References</span>${promptLink(v)}${v?'':'<span class="aExact">Verifier / follows-policy <code>v1.0.0</code></span>'}</div><div><span>Referenced by</span><span class="muted">No incoming references to show.</span></div></div>`
 return `<div class="agentPage a-${layout}">${(diagram(v,layout))}${limits(v)}${specSections(v,layout)}${rel}${identityBlock()}</div>`
 }
 function focusPart(i){
 const current=$('#part'+i)
 document.querySelectorAll('.aParts details').forEach(el=>el.open=el==current)
 current.querySelector('summary').focus({preventScroll:true})
 if(many&&i==3){$('.reading').scrollTop=0;return}
 if(current.getBoundingClientRect().bottom>$('.reading').getBoundingClientRect().bottom)current.scrollIntoView({block:'nearest'})
 }
 return {initialAgent:1,versions,indices,names,controls,body,focusPart}
})()
