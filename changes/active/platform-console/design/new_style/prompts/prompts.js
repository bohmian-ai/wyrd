// Local design fixtures. Inputs below stand in for the compiled status.prompt fields.
window.promptStudy=(()=>{
 const versions=['2.3.0','2.2.0','2.1.0','2.0.0'],indices=[[32,26,21,12],[33,27,null,null]],names=['return-triage','returns-agent']
 const variables=['order','policy','request']
 const system='You handle returns for Northstar. Use only the supplied policy and order details.'
 const rules=['Cite the clause that supports your answer. If evidence is missing, ask one specific question.','Cite the clause that supports your answer. Ask for clarification if needed.','Use the policy to explain your decision.']
 const example='Policy: Unopened items can be returned within 30 days.\nOrder: Delivered 12 days ago, still sealed.\nRequest: Can I return this item?'
 const reply='Yes. The 30-day return clause applies because the item is unopened and was delivered 12 days ago.'
 const request='Policy: {{policy}}\nOrder: {{order}}\nRequest: {{request}}'
 const native={messages:[{role:'system',content:system},{role:'user',content:request}],temperature:0.2}
 const data=versions.map((_,i)=>i==3?{provider:'openai',model:'gpt-4o',format:'chat_completion',body:native}:{provider:'openai',model:'gpt-4o',system:system+'\n'+rules[i],messages:[{role:'user',content:example},{role:'assistant',content:reply},{role:'user',content:request}],settings:{temperature:i==0?0.2:0.4,max_output_tokens:320}})
 const roleIcon={system:'settings',user:'user',assistant:'bot'}
 const cap=s=>s[0].toUpperCase()+s.slice(1)
 const paint=s=>escapeText(s).replace(/{{(policy|request|order)}}/g,(m,n)=>`<mark class="p-${n}">${m}</mark>`)
 const h=(glyph,s,extra='')=>`<div class="pHeading">${icon(glyph,16)}<h2>${s}</h2>${extra}</div>`
 const source=s=>`<div class="sourceLines">${s.split('\n').map((line,i)=>`<div><i>${i+1}</i><code>${paint(line).replace(/^(\s*(?:- )?)([a-z_]+)(:)/,'$1<b>$2</b>$3')}</code></div>`).join('')}</div>`
 const specYaml=d=>d.format?`provider: openai
model: gpt-4o
format: chat_completion
body: ${JSON.stringify(native)}`:`provider: ${d.provider}
model: ${d.model}
system: |-
  ${d.system.replaceAll('\n','\n  ')}
messages:
${d.messages.map(m=>`  - role: ${m.role}
    content: |-
      ${m.content.replaceAll('\n','\n      ')}`).join('\n')}
settings:
  temperature: ${d.settings.temperature}
  max_output_tokens: ${d.settings.max_output_tokens}`
 function controls(layout,b,view){
 return '<b>Prompt</b>'+space+b(view.v===3?'Portable example':'Native example',view.v===3?'reset()':'visit(0,3)','choice')+b('Reset','reset()','choice')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 }
 function settings(d){
 const items=[['server','Provider',d.provider],['box','Model',d.model],['align-left','Response','text'],...(d.format?[['braces','Format',d.format]]:[['sliders-horizontal','Temperature',d.settings.temperature],['hash','Max output tokens',d.settings.max_output_tokens]])]
 return `<div class="pSettings">${items.map(([ic,k,v])=>`<div><span>${icon(ic,14)}${k}</span><strong>${v}</strong></div>`).join('')}</div>`
 }
 function sequence(d,layout){
 if(d.format)return `<div class="pNative">${h('braces','Native body','<code>chat_completion</code>')}${source(JSON.stringify(d.body,null,2))}</div>`
 const turns=[{role:'system',content:d.system},...d.messages]
 {}
 return `<div class="pTurns">${turns.map(({role,content},i)=>`<div class="pTurn ${role}"><div class="role"><i>${icon(roleIcon[role],16)}</i><strong>${cap(role)}</strong>${i?'<small>'+String(i).padStart(2,'0')+'</small>':''}</div><div class="roleBody">${paint(content)}</div></div>`).join('')}</div>`
 }
 function overview({view,layout,cardLink,identityBlock,section,facts}){
 const {v,agent}=view,d=data[v]
 if(agent)return section('Declaration',facts([['Execution route','<code>wyrd_gateway</code>'],['Deployment','<code>openai</code>'],['Max iterations','1']]))+section('Prompt',cardLink(0,v))+sequence(d,'c')+identityBlock()
 const vars=`<div class="pVars">${h('braces','Variables')}<div>${variables.map(n=>`<span><code tabindex="0" class="p-${n}">${n}</code>text</span>`).join('')}</div></div>`
 const agents=`<div class="pAgents">${h('bot','Used by')}${indices[1][v]?cardLink(1,v):'<span class="muted">No Agents to show.</span>'}</div>`
 const tail=`<div class="pTail">${h('git-branch','Relationships')}<span class="muted">No other relationships to show.</span></div>${identityBlock()}`
 const info=`<div class="pFacts">${vars}${agents}</div>`
 return `<div class="pPage">${(settings(d))}${sequence(d,layout)}${(info)}${tail}</div>`
 }
 const repr=x=>x===undefined?'—':typeof x=='string'?x:JSON.stringify(x,null,2)
 function compareView({view,available,b,badge,meta,layout}){
 const {v,compare:c}=view
 const list=available().map(i=>`<div>${b('v'+versions[i],'switchTo('+i+')','versionName')}${badge(i)}<span>${meta(0,i).registered}</span>${space}${v===i?'<strong>Current</strong>':b(icon('git-compare',14)+(c===i?' Comparing':' Compare'),'compare('+i+')','btn')}</div>`).join('')
 const top=`<div class="pVersions">${h('git-branch','Versions')}<div class="versionList">${list}</div></div>`
 if(c<0)return top
 function fieldValues(d){return {provider:d.provider,model:d.model,format:d.format,system:d.system,...Object.fromEntries((d.messages||[]).map((m,i)=>['messages['+i+']',m])),body:d.body,settings:d.settings}}
 const a=fieldValues(data[v]),z=fieldValues(data[c])
 const changed=[...new Set([...Object.keys(a),...Object.keys(z)])].filter(k=>repr(a[k])!=repr(z[k]))
 return top+`<div class="pChanges">${h('git-compare','Changed fields','<span>'+changed.length+'</span>')}${changed.map(k=>`<div class="delta"><strong>${k}</strong><div>${[v,c].map((i,j)=>`<div><label>v${versions[i]}${j?'':' · Current'}</label><pre>${repr(j?z[k]:a[k]).split('\n').map(l=>`<span class="${repr(j?a[k]:z[k]).split('\n').includes(l)?'same':j?'added':'removed'}">${paint(l)}</span>`).join('')}</pre></div>`).join('')}</div></div>`).join('')}</div>`
 }
 function body(ctx){
 const {agent,v,tab}=ctx.view
 if(tab=='Overview')return overview(ctx)
 if(tab=='Versions')return compareView(ctx)
 if(tab=='Files')return ctx.section('Files','No files registered for this version.')
 const spec=agent?`prompt:
  kind: Prompt
  name: return-triage
  version: ${versions[v]}
execution_route:
  kind: wyrd_gateway
  deployment: openai
run_config:
  max_iterations: 1`:specYaml(data[v])
 return `<div class="pSource">${source(`apiVersion: wyrd/v1
kind: ${agent?'Agent':'Prompt'}
metadata:
  name: ${names[agent]}
  version: ${versions[v]}
  labels:
    team: support
spec:
  ${spec.replaceAll('\n','\n  ')}`)}</div>`
 }
 return {versions,indices,names,controls,body,source,renderMessages:i=>sequence(data[i],"c")}
})()
