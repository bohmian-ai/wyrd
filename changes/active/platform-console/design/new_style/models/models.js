// Offline Model Card comparison. Both examples use the shared Registry frame.
window.modelStudy=(()=>{
 const names=['return-risk','reply-generator'],versions=['2.1.0','2.0.0','1.3.0','1.2.0']
 const indices=[[41,39,null,null],[null,null,42,40]]
 const initialAgent=Number(q.has('generation'))
 if(initialAgent&&!q.has('version'))q.set('version',versions[2])
 const features='order_total item_count customer_age_days return_rate_90d days_since_delivery discount_amount account_order_count shipping_cost prior_refunds_30d item_price_max item_price_min item_price_mean delivery_delay_days product_age_days customer_spend_90d customer_spend_365d orders_30d orders_90d returns_30d returns_90d category_return_rate merchant_return_rate refund_amount_90d first_order delivery_distance_km package_weight_kg items_discounted promotion_count weekend_order gift_order prior_claims_365d days_since_last_return'.split(' ')
 const field=(name,dtype,nullable=false,shape=[])=>({name,dtype,nullable,shape})
 let a,v,layout,inputs,outputs,framework,task,sample,artifact,meta,filter=''
 function example(view){
  if(a!==view.agent||v!==view.v)filter=''
  a=view.agent;v=view.v
  framework=a?'Huggingface':'Xgboost'
  task=a?'Generation':'BinaryClassification'
  sample=a?'Torch':'Pandas'
  artifact=a?'reply-weights':'return-risk-weights'
  meta=a?{framework_version:'4.48.0',model_subtype:'AutoModelForCausalLM',hf_task:'TextGeneration'}:{framework_version:'2.1.3',model_subtype:'XGBClassifier'}
  inputs=a?['input_ids','attention_mask'].map(n=>field(n,'Int64',false,['batch','sequence'])):
    features.slice(0,v?28:32).map((n,i)=>field(n,[23,28,29].includes(i)?'Boolean':[1,2,4,6,8,12,13,16,17,18,19,26,27,30,31].includes(i)?'Int64':'Float32',[3,12,21,24,31].includes(i)))
  outputs=a?[field('generated_ids','Int64',false,['batch','generated_length'])]:[field('will_return','Boolean'),field('return_probability','Float32')]
 }
 const controls=(l,b,view)=>'<b>Model</b>'+space+
 ['Classification','Generation'].map((s,i)=>b(s,`visit(${i},${2*i})`,'choice '+(view.agent==i?'picked':''))).join('')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const label=()=>a?'Generation':'Binary classification'
 const kind=()=>a?'Hugging Face':'XGBoost'
 const shape=f=>f.shape.length?'['+f.shape.join(', ')+']':'Scalar'
 const title=(s,n='')=>`<h3>${s}${n!==''?'<b>'+n+'</b>':''}</h3>`
 const search=()=>inputs.length>5?`<label class="mFind">${icon('search',15)}<input aria-label="Search inputs" placeholder="Search inputs…" oninput="modelStudy.search(this.value)"></label>`:''
 const matches=()=>inputs.filter(f=>(f.name+' '+f.dtype).toLowerCase().includes(filter.toLowerCase().trim()))
 const rows=fs=>fs.map(f=>`<tr><td><code>${f.name}</code></td><td><code class="mDtype">${f.dtype}</code></td><td>${shape(f)}</td><td>${f.nullable?'Yes':'No'}</td></tr>`).join('')||'<tr><td colspan="4">No matching inputs</td></tr>'
 const table=out=>`<div class="mData ${out?'mOut':'mIn'}"><div class="mHead">${title(out?'Outputs':'Inputs',out?outputs.length:inputs.length)}${space}${out?'':search()}</div><div class="mScroll"><table><thead><tr><th>Name</th><th>Type</th><th>Shape</th><th>Nullable</th></tr></thead><tbody>${rows(out?outputs:matches())}</tbody></table></div></div>`
 const core=()=>`<div class="mCore">${icon('box',25)}<div><strong>${names[a]}</strong><small>${kind()} · ${label()}</small></div></div>`
 const arrow='<span class="mArrow"></span>'
 const compact=(fs,out)=>`<button class="mNode ${out?'mo':'mi'}" onclick="modelStudy.jump(${out})"><i>${icon(out?'arrow-up-right':'arrow-right',19)}</i><span>${title(out?'Outputs':'Inputs',fs.length)}<small>${fs.length<=2?fs.map(f=>f.name).join(' · '):[...new Set(fs.map(f=>f.dtype))].map(t=>fs.filter(f=>f.dtype===t).length+' '+t).join(' · ')}</small></span>${space}${down}</button>`
 const leaves=fs=>fs.map(f=>`<div class="mLeaf"><span><code>${f.name}</code><small>${shape(f)} · ${f.nullable?'Nullable':'Non-null'}</small></span>${space}<code class="mDtype">${f.dtype}</code></div>`).join('')||'<p>No matching inputs</p>'
 const branch=(fs,out)=>`<div class="mBranch ${out?'mo':'mi'}"><div class="mHead">${title(out?'Outputs':'Inputs',fs.length)}${space}${out?'':search()}</div><div class="mLeaves">${leaves(out?fs:matches())}</div></div>`
 function diagram(){
  const node=(compact)
  return `<div class="mGraph">${node(inputs,false)}${arrow}${core()}${arrow}${node(outputs,true)}</div>`
 }
 const facts=()=>`<div class="mFacts">${('')}<span>Interface <strong>${kind()} ${meta.framework_version}</strong></span><span>Subtype <code>${meta.model_subtype}</code></span>${a?'<span>Task ID <code>TextGeneration</code></span>':''}<span>Sample input format <strong>${sample}</strong></span></div>`
 const refs=()=>`<div class="mRefs"><div class="mHead">${title('Artifact references',1)}</div><div class="mRef">${icon('package',17)}${artifact} <code>v${versions[v]}</code></div><details><summary>Relationships</summary><div class="mRef">References　 Artifact/${artifact}@${versions[v]}</div></details></div>`
 function yaml(){
  const fields=fs=>fs.map(f=>`      - name: ${f.name}
        dtype: ${f.dtype}
        nullable: ${f.nullable}${f.shape.length?'\n        shape:\n'+f.shape.map(d=>'          - {kind: Dynamic, value: '+d+'}').join('\n'):''}`).join('\n')
  return `apiVersion: wyrd/v1
kind: Model
metadata:
  name: ${names[a]}
  version: ${versions[v]}
  labels:
    team: support
spec:
  interface:
    kind: ${framework}
    meta:
${Object.entries(meta).map(([k,val])=>'      '+k+': '+val).join('\n')}
  task_type: ${task}
  signature:
    inputs:
${fields(inputs)}
    outputs:
${fields(outputs)}
  sample_input:
    kind: ${sample}
  card_refs:
    - {kind: Artifact, name: ${artifact}, version: ${versions[v]}}`
 }
 function body({view,layout:l,identityBlock,section,available,b,meta:record}){
  example(view);layout=l;filter=''
  if(view.tab=='YAML')return '<div class="pSource">'+promptStudy.source(yaml())+'</div>'
  if(view.tab=='Versions')return section('Versions','<div class="versionList">'+available().map(i=>'<div>'+b('v'+versions[i],'switchTo('+i+')','versionName')+'<span>'+record(a,i).registered+'</span>'+space+(v==i?'<strong>Current</strong>':'')+'</div>').join('')+'</div>')
  if(view.tab=='Files')return section('Files','No files registered directly on this Model version.')
  return `<div class="mPage ${a?'mGen':''}">${(diagram())}${facts()}${(`<div class="mSchemas">${table(false)}<div>${table(true)}${refs()}</div></div>`)}${identityBlock()}</div>`
 }
 return {initialAgent,kinds:['Model','Model'],names,versions,indices,glyph:'box',tabs:['Overview','Versions','Files','YAML'],controls,body,
 search:s=>{filter=s;$(('.mIn tbody')).innerHTML=(rows(matches()))},
 jump:out=>{const el=$(out?'.mOut':'.mIn');el.scrollIntoView({block:'nearest'});el.querySelector('input')?.focus({preventScroll:true});el.animate([{background:'var(--soft)'},{background:'transparent'}],650)}}
})()
