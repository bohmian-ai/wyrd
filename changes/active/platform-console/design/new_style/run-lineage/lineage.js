// Offline comparison of Run lineage. Associations carry no data-flow direction.
window.lineageStudy=(()=>{
 const button=(s,f,c='btn',hint='')=>action(s,'lineageStudy.'+f,c,hint)
 const uid=i=>{
  const s=(Date.UTC(2026,10,1)+i*119280000).toString(16).padStart(12,'0')
  return s.slice(0,8)+'-'+s.slice(8)+'-7b10-893c-'+(BigInt(i+7)*931763919191n).toString(16).padStart(12,'0')
 }
 const refs={
  exp:['Experiment','refund-evaluation','1.0.0','flask-conical',18],
  data:['Data','refund-cases','1.1.0','database',13],
  model:['Model','intent-classifier','1.1.0','box',15],
  older:['Model','intent-classifier','1.0.0','box',2],
  repo:['Repository','support-api','1.0.0','git-branch',12]
 }
 const cases=['One Model','Two versions','No Model']
 let scenario=0,picked='model',inspect='',layout,r,expanded=-1
 const controls=(l,b)=>'<b>Lineage</b>'+space+cases.map((s,i)=>button(s,'example('+i+')','choice '+(i==scenario?'picked':''))).join('')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const time=ms=>new Date(ms).toISOString().slice(11,19)
 const short=s=>s.slice(0,8)+'…'+s.slice(-6)
 const cards=()=>scenario==2?['data']:scenario==1?['data','model','older']:['data','model']
 const commit=()=>r.Source.slice(-7)+'a205ecb9a77c87c5f14ab042905986c34'
 const label=k=>k=='run'?['Run',r.name,'','play']:refs[k]
 const identity=k=>k=='run'?r.id:uid(refs[k][4])
 const copy=s=>button(icon('copy',13),`copy('${s}')`,'mini','Copy '+s)
 const idText=s=>`<span class="lnId"><code title="${s}">${short(s)}</code>${copy(s)}</span>`
 const head=(s,rightText='')=>`<div class="lnHead"><h2>${s}</h2>${space}${rightText}</div>`
 const token=k=>`<span class="lnToken ${k}">${icon(label(k)[3],16)}</span>`
 const version=k=>label(k)[2]?'<code>v'+label(k)[2]+'</code>':''
 const ref=k=>`<span class="lnRef">${token(k)}<strong>${label(k)[1]}</strong>${version(k)}</span>`
 const node=k=>button(`${token(k)}<span><small>${label(k)[0]}</small><strong>${label(k)[1]}</strong> ${version(k)}</span>`,`pick('${k}')`,'lnNode '+k+(inspect==k?' selected':''),'Inspect '+label(k).slice(0,3).join(' '))
 const edge=t=>`<div class="lnEdge"><span>${t}</span></div>`
 function diagram(){
  const large=false
  return `<section class="lnMap ${large?'large':''}"><div class="lnMapTitle">${icon('git-branch',15)} Recorded associations</div>
   <div class="lnNetwork"><div class="lnBranch left">${node('exp')}${large?node('repo'):''}</div>${edge(large?'Context':'Membership')}${node('run')}${edge('Recorded with')}<div class="lnBranch">${cards().map(node).join('')}</div></div>
   ${large?'<div class="lnLegend">Experiment membership · Repository from source · Data and Model associations</div>':''}</section>
   ${inspect?`<div class="lnInspect">${ref(inspect)}<span>${inspect=='run'?'Run ID':'Card UID'}</span><code>${identity(inspect)}</code>${copy(identity(inspect))}${space}${button(icon('x',15),"pick('')",'mini','Close details')}</div>`:''}`
 }
 const registry=()=>head('Recorded associations')+`<div class="lnScroll"><table><thead><tr><th>Relationship</th><th>Kind</th><th>Name and version</th><th>Card UID</th></tr></thead><tbody>${['exp',...cards()].map(k=>`<tr><td>${k=='exp'?'Member of':'Recorded with'}</td><td>${label(k)[0]}</td><td>${ref(k)}</td><td>${idText(identity(k))}</td></tr>`).join('')}</tbody></table></div>`
 function source(){
  return head('Source provenance')+`<div class="lnSource"><div><small>Repository</small>${ref('repo')}</div><div><small>Commit</small>${idText(commit())}</div><div><small>Working tree</small><span class="lnClean">${icon('git-branch',14)} Clean</span></div><div><small>URI</small><code>https://example.org/support-api</code></div></div>`
 }
 function records(){
  if(scenario==2||picked=='older'||r.status=='Failed')return []
  const duration=r.ended?r.seconds:90
  return [['Passed',.92,0],['Failed',.73,1],['Inconclusive',.48,2],['Passed',.21,3]].map(([verdict,f,i])=>{
   const stamp=r.started+Math.floor(f*duration)*1000
   const s=stamp.toString(16).padStart(12,'0')
   return {verdict,stamp,verifier:uid(4+i).replace('-7b10-', '-781a-'),execution:s.slice(0,8)+'-'+s.slice(8)+'-74a6-a3d8-123f9003c6b'+i}
  })
 }
 const verdict=v=>`<span class="lnVerdict ${v}">${icon(({Passed:'circle-check',Failed:'circle-x',Inconclusive:'circle-help'})[v],15)}${v}</span>`
 function evidence(){
  const rows=records(),range=`<small>${time(r.started)} – ${time(r.ended||r.started+90000)} UTC</small>`
  if(scenario==2)return head('Model judgments')+'<div class="lnEmpty">This Run recorded no Model. There is no Model version to check.</div>'
  const select=scenario==1?`<select aria-label="Model version" onchange="lineageStudy.choose(this.value)">${['model','older'].map(k=>'<option value="'+k+'" '+(picked==k?'selected':'')+'>intent-classifier v'+refs[k][2]+'</option>').join('')}</select>`:ref('model')
  return head('Model judgments',range)+`<div class="lnScope">${select}${idText(identity(picked))}${space}<small>Verdicts apply only to this Model version.</small></div>`+
   (rows.length?`<div class="lnScroll"><table class="lnEvidence"><thead><tr><th>Verdict</th><th>Verifier UID</th><th>Execution ID</th><th>Recorded (UTC)</th><th></th></tr></thead><tbody>${rows.map((x,i)=>`<tr><td>${verdict(x.verdict)}</td><td>${idText(x.verifier)}</td><td>${idText(x.execution)}</td><td>${new Date(x.stamp).toISOString().slice(0,19).replace('T',' ')}</td><td>${button(icon(expanded==i?'chevron-up':'chevron-down',15),'expand('+i+')','mini','Inspect judgment '+(i+1))}</td></tr>${expanded==i?`<tr><td colspan="5"><div class="lnFull">Verifier UID <code>${x.verifier}</code>Execution ID <code>${x.execution}</code></div></td></tr>`:''}`).join('')}</tbody></table></div>`:'<div class="lnEmpty">No judgments found for this exact Model version in the selected interval.</div>')
 }
 function body(ctx){
  layout=ctx.layout;r=runStudy.current()
  if(ctx.view.tab!='Lineage')return runStudy.body({...ctx,layout:'c'})
  return `<div class="lnPage">${(diagram()+evidence()+source())}</div>`
 }
 const update=()=>{const y=$('.reading').scrollTop;detailStudy.draw();$('.reading').scrollTop=y}
 return {...runStudy,associations:()=>cards().map(k=>[refs[k][3],...refs[k].slice(0,3)]),initialTab:'Lineage',body,controls,example:i=>{scenario=i;picked='model';inspect='';expanded=-1;detailStudy.tab('Lineage')},
 pick:k=>{inspect=inspect==k?'':k;if(k=='model'||k=='older'){picked=k;expanded=-1}update()},
 choose:k=>{picked=k;inspect=k;expanded=-1;update()},expand:i=>{expanded=expanded==i?-1:i;update()},
 copy:async s=>{await navigator.clipboard.writeText(s);$('#detailMsg').textContent='Copied '+short(s)}}
})()
