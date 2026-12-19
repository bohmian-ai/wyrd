// Offline Data declaration study inside the approved Card frame.
window.dataStudy=(()=>{
 const names=['return-features','return-cohorts'],versions=['2.1.0','2.0.0','1.3.0','1.2.0']
 const indices=[[45,43,null,null],[null,null,46,44]]
 const initialAgent=Number(q.has('sql'))
 if(!indices[initialAgent][versions.indexOf(q.get('version'))])q.set('version',versions[2*initialAgent])
 const controls=(l,b,view)=>'<b>Data</b>'+space+
 ['Parquet','SQL'].map((s,i)=>b(s,`visit(${i},${2*i})`,'choice '+(view.agent==i?'picked':''))).join('')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const fmt=n=>n.toLocaleString('en-US')
 const field=(name,dtype,nullable=false)=>({name,dtype,nullable})
 const base=[field('order_id','Utf8'),field('order_total','Float64'),field('item_count','Int64'),field('will_return','Boolean'),field('customer_age_days','Int64'),field('return_rate_90d','Float64',true),field('days_since_delivery','Int64'),field('discount_amount','Float64',true),field('account_order_count','Int64'),field('shipping_cost','Float64'),field('first_order','Boolean'),field('sales_channel','Utf8')]
 const measures='orders returns exchanges claims units discounts refunds spend shipping_fees mean_price max_price min_price discount_rate refund_rate cancellation_rate'.split(' ')
 const windows=[7,14,28,30,60,90,180,365]
 const features=windows.flatMap(w=>measures.map((m,i)=>field(m+'_'+w+'d',i<5?'Int64':'Float64',i>=9)))
 const cohort=[field('cohort_month','Date32'),field('sales_channel','Utf8'),field('order_count','Int64'),field('return_count','Int64'),field('return_rate','Float64',true)]
 const query=table=>`SELECT cohort_month, sales_channel,
       COUNT(*) AS order_count,
       COUNT(*) FILTER (WHERE will_return) AS return_count,
       AVG(will_return::int)::float8 AS return_rate
FROM ${table}
GROUP BY cohort_month, sales_channel`
 const queries={monthly:query('analytics.orders'),first_orders:query('analytics.first_orders')}
 const splits=[['train',0,960000],['validation',960000,1080000],['test',1080000,1200000]]
 const colors=['#925798','#308874','#cf792c','#607ac0','#9b7f50']
 let sql,v,fields,targets,bytes,hash,filter='',dtype='',only=false
 const pill=n=>`<b class="dCount">${n}</b>`
 const typeColor=t=>['Utf8','Float64','Int64','Boolean','Date32'].indexOf(t)
 const dot=i=>`<i style="--tone:${colors[i]}"></i>`
 const types=()=>[...new Set(fields.map(f=>f.dtype))].sort((x,y)=>typeColor(x)-typeColor(y))
 function load(view){
  sql=view.agent;v=view.v;filter=dtype='';only=false
  fields=(sql?cohort:base.concat(features.slice(0,v?105:120))).map((f,i)=>({...f,index:i+1}))
  targets=sql?[]:['will_return']
  bytes=[286400000,264500000,1840,1690][v]
  hash=['0a972c4f','fe734f3d','e420fb59','6f6dce11'][v]+'91c654adbb580d4776e8d58c2e37a606c6ac84dd44359974e7683449'
 }
 const size=()=>sql?fmt(bytes):(bytes/1000000).toFixed(1)+' MB'
 const summary=()=>`<div class="dStats"><div class="dOrigin">${icon(sql?'file-code':'database',20)}<span>${sql?'SQL':'Parquet'}<small>${sql?'PostgreSQL':'Zstd'}</small></span></div>${(sql?[]:[['Rows','1,200,000']]).concat([['Columns',fields.length],[sql?'Declared bytes':'Size',size()]],sql?[['Queries',2]]:[['Targets',1]]).map(([k,val])=>`<div><small>${k}</small><strong>${val}</strong></div>`).join('')}</div>`
 const strip=items=>`<div class="dStrip">${items.map(([name,n],i)=>`<span title="${name} · ${fmt(n)}" style="flex:${n};background:${colors[typeColor(name)<0?i:typeColor(name)]}"></span>`).join('')}</div>`
 function splitView(detail){
  const parts=splits.map(([n,start,end])=>[n,end-start])
  return `<div class="dSplits"><div class="dSplitTitle">${icon('layers',15)}Splits ${pill(3)}${space}<small>Index ranges</small></div>${strip(parts)}<div class="dKey">${parts.map(([name,n],i)=>`<span>${dot(i)}${name} <strong>${n/12000}%</strong>${detail?'<small>'+fmt(n)+' rows</small>':''}</span>`).join('')}</div></div>`
 }
 function typeView(){
  const parts=types().map(t=>[t,fields.filter(f=>f.dtype==t).length])
  return `<div class="dSplits"><div class="dSplitTitle">${icon('columns-2',15)}Column types ${pill(parts.length)}</div>${strip(parts)}<div class="dKey">${parts.map(([t,n],i)=>`<span>${dot(typeColor(t))}${t} <strong>${n}</strong></span>`).join('')}</div></div>`
 }
 const sqlCode=k=>queries[k].split('\n').map((s,i)=>'<div><i>'+(i+1)+'</i>'+s.replace(/\b(SELECT|FROM|GROUP BY|AS|FILTER|WHERE)\b/g,'<b>$1</b>')+'</div>').join('')
 const sqlView=()=>`<div class="dSql"><div class="dLine">${icon('file-code',16)}<strong>Declared SQL</strong>${pill(2)}${space}<select aria-label="Declared query" onchange="dataStudy.query(this.value)"><option value="monthly">monthly · Default</option><option value="first_orders">first_orders</option></select></div><pre>${sqlCode('monthly')}</pre></div>`
 const ranges=()=>`<details><summary>Split definitions ${pill(3)}</summary><div class="dInfo">${splits.map(([name,start,end],i)=>`<div>${dot(i)}${name} <code>[${fmt(start)}, ${fmt(end)})</code>${space}${fmt(end-start)} rows</div>`).join('')}</div></details>`
 const target=f=>targets.includes(f.name)
 function rows(){
  const shown=fields.filter(f=>f.name.includes(filter.toLowerCase().trim())&&(!dtype||f.dtype==dtype)&&(!only||target(f)))
  return shown.map(f=>`<tr class="${target(f)?'dTarget':''}"><td>${f.index}</td><td><code>${f.name}</code>${target(f)?'<em>Target</em>':''}</td><td>${dot(typeColor(f.dtype))}<code>${f.dtype}</code></td><td>Scalar</td><td>${f.nullable?'Yes':'No'}</td></tr>`).join('')||'<tr><td colspan="5">No matching columns</td></tr>'
 }
 const schema=()=>`<div class="dSchema"><div class="dLine"><strong>Schema</strong>${pill(fields.length)}${space}${targets.length?'<button aria-pressed="false" onclick="dataStudy.toggle(this)">Targets '+pill(1)+'</button>':''}<label>${icon('search',15)}<input placeholder="Search columns…" aria-label="Search columns" oninput="dataStudy.search(this.value)"></label><select aria-label="Filter by type" onchange="dataStudy.type(this.value)"><option value="">All types</option>${types().map(t=>'<option>'+t+'</option>').join('')}</select></div><div class="dScroll"><table><thead><tr><th>#</th><th>Column</th><th>Type</th><th>Shape</th><th>Nullable</th></tr></thead><tbody>${rows()}</tbody></table></div></div>`
 function yaml(){
  const input=sql?'Sql\n    meta: {dialect: postgresql}':'Parquet\n    meta: {compression: Zstd}'
  return `apiVersion: wyrd/v1
kind: Data
metadata:
  name: ${names[sql]}
  version: ${versions[v]}
  labels:
    team: support
spec:
  interface:
    kind: ${input}
  schema:
    columns:
${fields.map(f=>'      - {name: '+f.name+', dtype: '+f.dtype+', nullable: '+f.nullable+'}').join('\n')}
${sql?'  sql:\n    default_query: monthly\n    queries:\n'+Object.entries(queries).map(([k,s])=>'      '+k+': |-\n'+s.split('\n').map(l=>'        '+l).join('\n')).join('\n'):'  target_columns: [will_return]\n  card_refs:\n    - {kind: Artifact, name: return-features-parquet, version: '+versions[v]+'}\n  splits:\n'+splits.map(([n,start,stop])=>`    ${n}:
      label: ${n}
      strategy:
        kind: IndexRange
        value: {start: ${start}, stop: ${stop}}`).join('\n')}
  stats:${sql?'':'\n    row_count: 1200000'}
    col_count: ${fields.length}
    byte_count: ${bytes}
    sha256: ${hash}`
 }
 function body({view,layout,identityBlock,section,available,b,meta}){
  load(view)
  if(view.tab=='YAML')return '<div class="pSource">'+promptStudy.source(yaml())+'</div>'
  if(view.tab=='Versions')return section('Versions','<div class="versionList">'+available().map(i=>'<div>'+b('v'+versions[i],'switchTo('+i+')','versionName')+'<span>'+meta(sql,i).registered+'</span>'+space+(v==i?'<strong>Current</strong>':'')+'</div>').join('')+'</div>')
  if(view.tab=='Files')return section('Files','No files registered directly on this Data version.')
  const intro=(`<div class="dIntro">${summary()}${sql?'':splitView(false)}${('')}</div>`)
  const more=`<details><summary>Declared statistics</summary><div class="dInfo"><div>Bytes <code>${fmt(bytes)}</code></div><div>SHA-256 <code>${hash}</code></div></div></details><details><summary>Relationships</summary><div class="dInfo"><div>${sql?'No references in this example.':'References　Artifact/return-features-parquet@'+versions[v]}</div></div></details>`
  return `<div class="dPage">${intro}${('')}${sql&&true?sqlView():''}${schema()}${sql?(('')):ranges()}${more}${identityBlock()}</div>`
 }
 const update=()=>{$('.dSchema tbody').innerHTML=rows();$('.dScroll').scrollTop=0}
 return {initialAgent,kinds:['Data','Data'],names,versions,indices,glyph:'database',tabs:['Overview','Versions','Files','YAML'],controls,body,search:s=>{filter=s;update()},type:t=>{dtype=t;update()},toggle:btn=>{only=!only;btn.setAttribute('aria-pressed',only);update()},query:k=>$('.dSql pre').innerHTML=sqlCode(k)}
})()
