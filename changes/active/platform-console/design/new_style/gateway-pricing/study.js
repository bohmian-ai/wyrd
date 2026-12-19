// Offline design fixture. Each model belongs to a deployment.
const priceShell=draw
page='execution';variant='c';
const priceStudy=(()=>{
const models=[
 ['agent-prod','gpt-4.1','OpenAI',[2,8,.5]],
 ['agent-prod','gpt-4.1-mini','OpenAI',[.4,1.6,.1]],
 ['code-review','claude-sonnet-4','Anthropic',[3,15,.3]],
 ['embeddings','text-embedding-3-small','OpenAI',[.02,null,null]],
 ['eval-judge','gpt-4.1','OpenAI',[2,8,.5]],
 ['internal-chat','llama-3.3-70b','OpenAI compatible',null],
 ['support','claude-haiku-4-5','Anthropic',[1,5,.1]],
 ['support','gpt-4.1-mini','OpenAI',[.4,1.6,.1]]
].map(([deployment,name,provider,base])=>({deployment,name,provider,base,history:[]}))
models[2].history=[['2026-12-12',[2.4,12,.24],'neg-003'],['2026-10-01',[2.7,13.5,.27],'neg-002'],['2026-04-01',[2.85,14.25,.285],'neg-001']]
models[2].budget='neg-002'
let layout='c',selected=q.has('unknown')?5:2
const btn=(label,cmd,cls='btn')=>action(label,'priceStudy.'+cmd,cls)
const active=m=>m.history.find(h=>!h[3]&&h[0]<='2026-12-17')
const rates=m=>active(m)?.[1]||m.base
const version=m=>active(m)?.[2]||(m.base?'cat-8f31':null)
const different=m=>m.budget&&m.budget!==version(m)
const labels=['Input','Output','Cached input']
const rate=(m,i)=>!rates(m)?'<span class="warnP">Unknown</span>':rates(m)[i]===null?'—':rates(m)[i].toLocaleString('en-US',{minimumFractionDigits:2,maximumFractionDigits:6})
const source=m=>active(m)?'Negotiated':m.base?'Catalog':'Unpriced'
function details(m){
 const v=version(m)
 const rows=m.history.map(([date,_,id,removed])=>[id,date,removed?'Removed':'Negotiated'])
 if(m.base&&!active(m))rows.push(['cat-8f31','—','Catalog'])
 return '<section class="detailP"><div class="flexP"><h2>'+m.name+'</h2><code>'+m.deployment+'</code>'+space+'</div>'+
 ('<div class="ratesP">'+labels.map((l,i)=>'<div>'+l+'<strong>'+rate(m,i)+'</strong></div>').join('')+'</div>')+
 (different(m)?'<div class="noticeP">'+icon('triangle-alert',16)+'<div><b>Budgets still use '+m.budget+'</b><p>New calls use '+v+' for reporting. Save the budget policy again to update enforcement.</p></div><a href="../gateway-controls/index.html?section=Budgets">Review budgets →</a></div>':'')+
 (!v?'<p class="warnP">No catalog price. Earlier calls will keep an unknown cost when you add a price.</p>':'')+
 '<div class="flexP"><h3>Price history</h3>'+space+'<small>Effective dates in UTC</small></div>'+
 rows.map(([id,date,kind])=>'<div class="versionP"><code>'+id+'</code><span>'+date+'</span><span>'+kind+'</span><b>'+(id===v?'New calls':id===m.budget?'Budgets':date>'2026-12-17'&&kind!=='Removed'?'Scheduled':'')+'</b></div>').join('')+
 '<div class="flexP actionsP">'+btn(icon('plus',14)+(m.history.some(h=>!h[3])?'Add price version':'Set negotiated price'),'edit()','btn primary')+(m.history.some(h=>!h[3])?btn('Remove override','edit(true)'):'')+space+'<small>Earlier calls keep their original price.</small></div></section>'
}
function inventory(){
 const compact=false
 return '<div class="listP"><div class="lineP headP"><span>Model / deployment</span><span>Source</span>'+(compact?'':labels.map(l=>'<span>'+l+'</span>').join('')+'<span>Budget rate</span>')+'</div>'+
 models.map((m,i)=>btn('<span><b>'+m.name+'</b><small>'+m.provider+' · '+m.deployment+'</small></span><span class="'+(!rates(m)?'warnP':active(m)?'negP':'')+'">'+source(m)+'</span>'+(compact?'':labels.map((_,j)=>'<code>'+rate(m,j)+'</code>').join('')+'<span class="'+(different(m)?'warnP':'')+'">'+(different(m)?'Earlier version':rates(m)?'Same':'—')+'</span>')+(i===selected&&true?down:right),'pick('+i+')','lineP '+(i===selected?'selP':''))+(i===selected?details(m):'')).join('')+'</div>'
}
function render(){
 priceShell()
 document.querySelectorAll('nav .product').forEach(el=>el.classList.toggle('on',el.title==='Gateway'))
 $('#study').innerHTML='<b>Gateway pricing</b>'+space+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 $('aside').innerHTML=$('aside .org').outerHTML+[['layout-grid','Overview'],['server','Deployments'],['sliders-horizontal','Controls'],['wallet','Pricing']].map(([ic,n],i)=>i===3?'<div class="link active">'+icon(ic,16)+n+'</div>':'<a class="link" href="../gateway-'+n.toLowerCase()+'/index.html">'+icon(ic,16)+n+'</a>').join('')
 $('main').className='pullList priceP price-'+layout
 $('main').innerHTML='<div class="barM">'+action(icon('panel-left',17),'fold()','sq','Toggle sidebar')+'Gateway'+right+'<b>Pricing</b></div><div class="bodyP"><div class="flexP titleP"><h2>Model prices</h2><small>USD per million tokens</small>'+space+'<details><summary>Catalog · Current　⌄</summary>Public list prices · cat-8f31<br>Fetched at 14:00 UTC · Hourly refresh<br>Your provider’s invoice is final.</details></div><div class="deskP">'+inventory()+(false&&selected>=0?details(models[selected]):'')+'</div><p class="keyP">—　Not billed　　 Unknown　No usable price</p></div><dialog id="formP"></dialog>'
 $('footer').innerHTML='<span class="pair">'+icon('eye',14)+' Sample prices</span>Northstar / Gateway'+space+'<span>Dec 17, 2026 · UTC</span>'
}
function edit(remove=false){
 const d=$('#formP'),m=models[selected],r=rates(m)||[]
 d.innerHTML='<form><h2>'+(remove?'Remove negotiated prices?':'New negotiated price')+'</h2><p>'+m.deployment+' / '+m.name+'</p>'+(remove?'<p>Retire all override versions for this model. New calls '+(m.base?'return to catalog pricing.':'will have unknown cost.')+'</p>':'<label>Applies from (UTC)<input type="date" required value="2026-12-17"></label><p>USD per million tokens · Leave unbilled fields blank.</p><div class="fieldsP">'+labels.map((s,i)=>'<label>'+s+'<input type="number" min="0" step="0.000001" placeholder="Not billed" value="'+(r[i]??'')+'"></label>').join('')+'</div>')+'<p>Earlier calls keep their original price.</p><div class="flexP">'+space+'<button type="button" class="btn" onclick="this.closest(&quot;dialog&quot;).close()">Cancel</button><button class="btn primary">'+(remove?'Remove override':'Save version')+'</button></div></form>'
 d.querySelector('form').onsubmit=e=>{
  e.preventDefault()
  if(remove)m.history.forEach(h=>h[3]=true)
  else{
   const [date,...inputs]=d.querySelectorAll('input')
   if(!inputs[0].value&&!inputs[1].value)return alert('Enter an input or output rate.')
   if(m.history.some(h=>h[0]===date.value))return alert('A version already starts on this date.')
   m.history.push([date.value,inputs.map(i=>i.value===''?null:Number(i.value)),'neg-'+String(m.history.length+1).padStart(3,'0')])
   m.history.sort((a,b)=>b[0].localeCompare(a[0]))
  }
  d.close();render()
 }
 d.showModal()
}
return {render,edit,layout:l=>{layout=l;if(selected<0)selected=2;render()},pick:i=>{selected=selected===i&&true?-1:i;render();if(selected>=0)document.querySelector('.detailP').scrollIntoView({block:'nearest'})}}
})()
draw=priceStudy.render;change=priceStudy.layout;draw()
if(q.has('edit'))priceStudy.edit()
