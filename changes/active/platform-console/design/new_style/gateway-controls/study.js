// Local interaction study. Save affects only this page's sample state.
const controlsShell=draw
page='execution';variant='c';
const controlsStudy=(()=>{
const sections=['Limits','Budgets','Fallback','Capture'],icons=['gauge','wallet','route','database']
const people=['Whole workspace','review-bot','support-api','eval-runner','Mira Chen']
const models=['agent-prod/gpt-4.1','agent-prod/gpt-4.1-mini','code-review/claude-sonnet-4','eval-judge/gpt-4.1','support/gpt-4.1-mini','support/claude-haiku-4-5']
const targets=['All deployments','agent-prod','code-review','support','eval-judge',...models]
const scopes=['All other calls','Chat Completions','Responses','Embeddings','Batches',...models]
const original=[
 [['Whole workspace','All deployments','2500','4000000','120'],['review-bot','code-review','60','240000','8'],['support-api','support','450','800000','30'],['eval-runner','eval-judge/gpt-4.1','100','320000','12']],
 {rows:[['Whole workspace','UTC month','5000','All deployments','Report only'],['Role · Engineering','UTC month','1800','All deployments','Report only'],['review-bot','UTC day','80','code-review','Reject'],['support-api','UTC day','150','All deployments','Report only']],policy:'allow'},
 [['code-review/claude-sonnet-4',['agent-prod/gpt-4.1','support/gpt-4.1-mini']],['eval-judge/gpt-4.1',['agent-prod/gpt-4.1']]],
 {mode:'Metadata',request:false,response:false}]
const cost=[3216.48,1042.18,74.35,48.20]
let draft=structuredClone(original),saved=structuredClone(original),layout='c'
let at=sections.indexOf(q.get('section'));if(at<0)at=1
let messages=['','','','']
const btn=(s,fn,cls='btn',title='')=>action(s,'controlsStudy.'+fn,cls,title)
const dirty=i=>JSON.stringify(saved[i])!==JSON.stringify(draft[i])
const money=n=>Number(n).toLocaleString('en-US',{style:'currency',currency:'USD'})
const select=(choices,value,fn,label)=>'<select aria-label="'+label+'" onchange="controlsStudy.'+fn+'">'+choices.map(c=>'<option '+(c===value?'selected':'')+'>'+c+'</option>').join('')+'</select>'
const radio=(group,value,checked,label,hint='')=>'<label class="choiceK"><input type="radio" name="'+group+'" '+(checked?'checked':'')+' onchange="controlsStudy.radio(\''+group+'\',\''+value+'\')"><span>'+label+(hint?'<small>'+hint+'</small>':'')+'</span></label>'
const cashKey=r=>[r[0],r[1],r[3]].join('|')
function summary(i){
 if(i===3&&window.capturePreview)return capturePreview.summary(draft[3])
 return [draft[0].length+' limits',draft[1].rows.length+' budgets · '+(draft[1].policy==='allow'?'Allow unpriced unless budget blocks':'Refuse unpriced'),draft[2].length+' rules',draft[3].mode==='Payload'?'Redacted content':draft[3].mode][i]
}
function controlsTable(i){
 const limits=i===0,rows=limits?draft[0]:draft[1].rows
 const titles=limits?['Caller','Applies to','Requests / min','Tokens / min','Concurrent','']:['Who and scope','Period','Budget · USD','Known cost','On exhaustion','']
 const body=rows.map((r,j)=>{
  let cells
  if(limits)cells=[r[0],r[1],...r.slice(2).map(n=>n?Number(n).toLocaleString('en-US'):'—')]
  else{
   const k=original[1].rows.findIndex(row=>cashKey(row)===cashKey(r)),spent=cost[k]
   const ratio=spent===undefined?null:spent/Number(r[2])
   cells=['<b>'+r[0]+'</b><small>'+r[3]+'</small>',r[1]+'<small>'+(r[1]==='UTC day'?'Resets Dec 18':'Resets Jan 1')+'</small>',money(r[2]),ratio===null?'Unavailable':'<div class="moneyK" title="'+money(Math.max(0,Number(r[2])-spent))+' remaining"><div>'+money(spent)+'<small>'+Math.round(100*ratio)+'%</small></div><div class="trackK"><i style="width:'+Math.min(100,ratio*100)+'%"></i></div></div>','<span class="modeK">'+icon(r[4]==='Reject'?'shield-check':'activity',14)+r[4]+'</span>']
  }
  return '<tr>'+cells.map(c=>'<td>'+c+'</td>').join('')+'<td>'+btn('Edit','editor('+i+','+j+')','editK')+'</td></tr>'
 }).join('')
 return '<div class="tableK"><table class="'+(limits?'limitsK':'budgetK')+'"><thead><tr>'+titles.map(c=>'<th>'+c+'</th>').join('')+'</tr></thead><tbody>'+body+'</tbody></table></div>'+(!rows.length?'<p class="emptyK">No '+sections[i].toLowerCase()+' configured.</p>':'')+(limits?'':'<div class="costK"><h3>Calls with unknown cost</h3><p>4,216 calls this month had no usable price. Their cost is excluded from known spend.</p>'+radio('policy','allow',draft[1].policy==='allow','Allow unless a rejecting budget applies')+radio('policy','reject',draft[1].policy==='reject','Refuse unpriced calls')+'</div>')
}
function fallback(){
 return draft[2].map(([scope,candidates],j)=>'<div class="ruleK"><div><h3>When a call is for</h3>'+select(scopes,scope,'field('+j+',-1,this.value)','Rule scope')+btn('Remove rule','remove(2,'+j+')','removeK')+'</div><div><h3>Try in this order</h3>'+candidates.map((m,k)=>'<div class="candidateK"><span>'+(k+1)+'</span>'+select(models,m,'field('+j+','+k+',this.value)','Candidate '+(k+1))+(k?btn(icon('arrow-up',15),'up('+j+','+k+')','sq','Move candidate up'):'<i></i>')+btn(icon('x',15),'drop('+j+','+k+')','sq','Remove candidate')+'</div>').join('')+btn(icon('plus',14)+'Add candidate','candidate('+j+')','editK')+'</div></div>').join('')||'<p class="emptyK">No fallback rules.</p>'
}
function capture(){
 const c=draft[3]
 return '<div class="captureK"><h3>Content published to Observe</h3><p>Wyrd records call metadata in every mode.</p>'+radio('mode','Disabled',c.mode==='Disabled','Content capture disabled','No request or response content.')+radio('mode','Metadata',c.mode==='Metadata','Metadata only','No request or response content.')+radio('mode','Payload',c.mode==='Payload','Metadata and redacted content','Choose which fields to include.')+(c.mode==='Payload'?'<div class="flagsK">'+['request','response'].map(k=>'<label><input type="checkbox" '+(c[k]?'checked':'')+' onchange="controlsStudy.flag(\''+k+'\')">'+(k==='request'?'Request':'Response')+'</label>').join('')+'</div>':'')+'<p class="privacyK">'+icon('lock',15)+'Captured content counts toward stored usage. Reading it requires Gateway payload permission.</p></div>'
}
function body(i){
 if(i===3&&window.capturePreview)return capturePreview.body(draft[3],saved[3],messages[3],dirty(3))
 const caption=['Set at least one limit per caller and target. Blank values add no limit for that dimension.','Known spend in USD · UTC periods · Refreshed at 14:32 UTC','Each rule tries its candidates in order. A model cannot fall back to itself.','Select which redacted fields may be retained.'][i]
 const add=i===3?'':btn(icon('plus',15)+'Add '+['limit','budget','rule'][i],i===2?'addRule()':'editor('+i+',-1)')
 const disabled=dirty(i)?'':' disabled'
 return '<div class="contentK"><div class="introK"><span>'+caption+'</span>'+space+add+'</div>'+(i<2?controlsTable(i):i===2?fallback():capture())+'<div class="saveK"><span role="status">'+(messages[i]||(dirty(i)?'Unsaved changes':'No changes'))+'</span>'+space+'<button class="btn" onclick="controlsStudy.discard('+i+')"'+disabled+'>Discard</button><button class="btn primary" onclick="controlsStudy.save('+i+')"'+disabled+'>Save '+sections[i].toLowerCase()+'</button></div></div>'
}
function panel(i){
 const show=at===i
 const head=icon(icons[i],17)+'<strong>'+sections[i]+'</strong>'+(dirty(i)?'<em>Unsaved</em>':'')+space+'<span>'+summary(i)+'</span>'
 return '<section class="panelK '+(show?'showK':'')+'">'+((btn(head+(show?down:right),'open('+i+')','sectionK')))+(show?body(i):'')+'</section>'
}
function render(reset=false){
 const scroll=reset?0:$('.bodyK')?.scrollTop||0
 controlsShell()
 document.querySelectorAll('nav .product').forEach(el=>el.classList.toggle('on',el.title==='Gateway'))
 $('#study').innerHTML='<b>Gateway controls</b>'+space+'<span class="hint">Local edits only</span>'+btn('Reset sample','reset()','choice')+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 $('aside').innerHTML=$('aside .org').outerHTML+'<a class="link" href="../gateway-overview/index.html">'+icon('layout-grid',16)+'Overview</a><a class="link" href="../gateway-deployments/index.html">'+icon('server',16)+'Deployments</a><div class="link active">'+icon('sliders-horizontal',16)+'Controls</div><div class="link">'+icon('wallet',16)+'Pricing</div>'
 $('main').className='pullList controlK variantK-'+layout
 const nav=('')
 $('main').innerHTML='<div class="barM">'+action(icon('panel-left',17),'fold()','sq','Toggle sidebar')+'Gateway'+right+'<b>Controls</b></div>'+nav+'<div class="bodyK"><div class="hintK">'+icon('circle-alert',15)+'Save each section separately. Enforcement across servers is approximate and can briefly exceed a limit.</div>'+((sections.map((_,i)=>panel(i)).join('')))+'</div><dialog id="formK"></dialog>'
 $('.bodyK').scrollTop=scroll
 $('footer').innerHTML='<span class="pair">'+icon('eye',14)+' Sample policies</span>Northstar / Gateway'+space+'<span>Dec 17, 2026 · UTC</span>'
 if(window.capturePreview)capturePreview.header()
}
function editor(i,j){
 if(i===1&&window.budgetPreview)return budgetPreview.open(draft[1],j,()=>changeDraft(1),()=>controlsStudy.remove(1,j))
 const rows=i?draft[1].rows:draft[0],row=rows[j]||(i?[people[0],'UTC month','','All deployments','Report only']:[people[0],targets[0],'','',''])
 const choices=i?[...people,'Role · Engineering','Role · Research']:people
 const fields=i?['Budget amount · USD']:['Requests / min','Tokens / min','Concurrent calls']
 const modal=$('#formK')
 modal.innerHTML='<form><h2>'+(j<0?'Add':'Edit')+(i?' budget':' limit')+'</h2><label>'+(i?'Who':'Caller')+select(choices,row[0],'','Caller')+'</label><label>'+(i?'Period':'Applies to')+select(i?['UTC day','UTC month']:targets,row[1],'','Scope')+'</label>'+fields.map((name,k)=>'<label>'+name+'<input type="number" step="'+(i?'0.01':'1')+'" min="'+(i?'0.01':'1')+'" value="'+row[k+2]+'" '+(i?'required':'')+'></label>').join('')+(i?'<p>Scope · '+row[3]+'　On exhaustion · '+row[4]+'</p>':'')+'<div id="errorK" role="alert"></div><div class="actionsK">'+(j>=0?'<button type="button" class="removeK" onclick="controlsStudy.remove('+i+','+j+')">Remove</button>':'')+space+'<button type="button" class="btn" onclick="this.closest(\'dialog\').close()">Cancel</button><button class="btn primary">Apply to draft</button></div></form>'
 modal.querySelector('form').onsubmit=e=>{
  e.preventDefault()
  const next=[...modal.querySelectorAll('select,input')].map(x=>x.value)
  if(i)next.push(row[3],row[4])
  if(!i&&!next.slice(2).some(Boolean))return $('#errorK').textContent='Set at least one limit.'
  if(rows.some((r,k)=>j!==k&&r[0]===next[0]&&r[1]===next[1]&&(!i||r[3]===next[3])))return $('#errorK').textContent='A rule already covers this selection.'
  rows[j<0?rows.length:j]=next
  modal.close();changeDraft(i)
 }
 modal.showModal()
}
function changeDraft(i){messages[i]='';render()}
function save(i){
 let error=''
 if(i===3&&draft[3].mode==='Payload'&&!draft[3].request&&!draft[3].response)error='Choose at least one field.'
 if(i===2){
  if(new Set(draft[2].map(r=>r[0])).size!==draft[2].length)error='Each rule needs a distinct scope.'
  for(const [scope,items] of draft[2]){
   if(!items.length)error='Add a candidate or remove the rule.'
   if(items.includes(scope)||new Set(items).size!==items.length)error='Remove repeated or self-referencing candidates.'
  }
 }
 if(!error)saved[i]=structuredClone(draft[i])
 messages[i]=error||'Saved in this preview'
 render()
}
return {render,editor,save,captureState:c=>{draft[3]=c;at=3;layout='c';changeDraft(3)},layout:l=>{layout=l;if(at<0)at=1;render(true)},open:i=>{at=at===i?-1:i;render(true)},discard:i=>{draft[i]=structuredClone(saved[i]);changeDraft(i)},reset:()=>{saved=structuredClone(original);draft=structuredClone(original);messages.fill('');render(true)},
 remove:(i,j)=>{(i===1?draft[1].rows:draft[i]).splice(j,1);changeDraft(i)},
 radio:(key,value)=>{const i=key==='mode'?3:1;draft[i][key]=value;changeDraft(i)},
 flag:k=>{draft[3][k]=!draft[3][k];changeDraft(3)},
 field:(j,k,v)=>{if(k===-1)draft[2][j][0]=v;else draft[2][j][1][k]=v;changeDraft(2)},
 drop:(j,k)=>{draft[2][j][1].splice(k,1);changeDraft(2)},
 up:(j,k)=>{const row=draft[2][j][1];[row[k-1],row[k]]=[row[k],row[k-1]];changeDraft(2)},
 candidate:j=>{const [s,c]=draft[2][j];const next=models.find(m=>m!==s&&!c.includes(m));if(next)c.push(next);changeDraft(2)},
 addRule:()=>{const scope=scopes.find(s=>!draft[2].some(r=>r[0]===s));if(scope)draft[2].push([scope,[models.find(m=>m!==scope)]]);changeDraft(2)}}
})()
draw=controlsStudy.render;change=controlsStudy.layout;draw()
if(q.has('edit'))controlsStudy.editor(1,2)
if(q.has('payload')){controlsStudy.radio('mode','Payload');controlsStudy.flag('request')}
