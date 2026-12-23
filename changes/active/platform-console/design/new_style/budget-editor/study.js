// Offline budget editor over the approved Controls draft. All identity labels are fictional.
window.budgetPreview=(()=>{
 const types=['Workspace','Role','Service account','User']
 const subjects=[['Whole workspace'],['Role · Engineering','Role · Research'],['support-agent-prod','review-bot','support-api','eval-runner'],['Mira Chen','Alex Reed']]
 const icons=['building-2','shield-check','server','user']
 const targets=['All deployments','Deployment','Model']
 const deployments=['agent-prod','code-review','embeddings','eval-judge','internal-chat','sandbox','support','training-dev']
 const models=['support/gpt-4.1-mini','support/claude-haiku-4-5','agent-prod/gpt-4.1','agent-prod/gpt-4.1-mini','code-review/claude-sonnet-4','eval-judge/gpt-4.1','embeddings/text-embedding-3-small','training-dev/gemini-2.5-flash']
 const periods=['UTC day','UTC month'],actions=['Report only','Reject']
 let layout='c',step=1,first=true,row,group,index,apply,remove,kind,scope
 const modal=()=>$('#formK')
 const btn=(name,cmd,cls='btn',title='')=>action(name,'budgetPreview.'+cmd,cls,title)
 const select=(label,items,value,cmd)=>'<label>'+label+'<select onchange="budgetPreview.'+cmd+'">'+items.map(x=>'<option '+(x===value?'selected':'')+'>'+x+'</option>').join('')+'</select></label>'
 const segments=(label,items,value,fn,images=[])=>'<div class="fieldE"><b>'+label+'</b><div class="segmentsE">'+items.map((x,i)=>btn((images[i]?icon(images[i],15):'')+x,fn+'('+i+')',value===i?'pickedE':'plainE')).join('')+'</div></div>'
 const price=()=>'<label>Amount<div class="priceE"><span>$</span><input aria-label="Budget amount in USD" type="text" inputmode="decimal" autocomplete="off" value="'+row[2].replaceAll('&','&amp;').replaceAll('"','&quot;')+'" oninput="budgetPreview.amount(this)"><span>USD</span></div></label>'
 const scopeChoices=()=>scope===0?'':select(scope===1?'Deployment':'Deployment / model',scope===1?deployments:models,row[3],'set(3,this.value)')
 const subjectChoice=()=>kind===0?'':select(types[kind],subjects[kind],row[0],'set(0,this.value)')
 const who=()=>segments('Budget applies to',types,kind,'kind',icons)+subjectChoice()
 const target=()=>segments('Target',targets,scope,'scope')+scopeChoices()
 const period=()=>select('Reset period',periods,row[1],'set(1,this.value)')
 const money=()=>'<div class="pairE">'+price()+period()+'</div>'
 function choices(){
  return '<div class="fieldE"><b>When the budget is exhausted</b><div class="optionsE">'+actions.map((a,i)=>'<label class="'+(a===row[4]?'selectedE':'')+'"><input type="radio" name="exhaustion" '+(a===row[4]?'checked':'')+' onchange="budgetPreview.set(4,\''+a+'\')"><span>'+a+'<small>'+(i?'Block covered attempts.':'Keep allowing calls.')+'</small></span></label>').join('')+'</div></div>'
 }
 function summary(){
  const reject=row[4]==='Reject'
  const subject=kind===0?'Northstar':row[0]
  const reset=row[1]==='UTC month'?'Jan 1, 00:00 UTC':'Dec 18, 00:00 UTC'
  const amount=validAmount()?Number(row[2]).toLocaleString('en-US',{style:'currency',currency:'USD'}):'—'
  return '<div class="recapE"><span>'+icon('wallet',17)+'</span><div><strong>'+subject+' · '+amount+' / '+(row[1]==='UTC month'?'month':'day')+'</strong><p>'+row[3]+' · Resets '+reset+'</p></div></div><p class="effectE">'+(reject?(scope?'Unpriced attempts are blocked for this target. Other eligible fallbacks can still run.':'Unpriced attempts are blocked even before this budget runs out.'):'Only known costs count. Other budgets and the workspace policy still apply.')+'</p>'
 }
 function validAmount(){return /^\d+(\.\d{1,2})?$/.test(row[2])&&Number(row[2])>0&&Number.isFinite(Number(row[2]))}
 function render(){
  const d=modal()
  const study=q.has('clean')?'':'<div class="studyE"><b>Compare</b>'+space+btn(icon('sun',15),'theme()','sq','Switch theme')+'</div>'
  const head='<div class="headingE">'+icon('wallet',18)+'<h2 id="budgetTitleE">'+(index<0?'Add budget':'Edit budget')+'</h2>'+space+btn(icon('x',17),'close()','sq','Close budget editor')+'</div>'
  const hybrid=who()+target()+money()+choices()+'<div id="impactE">'+summary()+'</div>'
  const next=false&&step<2
  const bar='<div class="actionsE">'+(index>=0?btn('Remove','remove()','removeK'):'')+space+(false&&step?btn('Back','back()'):btn('Cancel','close()'))+btn(next?'Continue '+icon('arrow-right',14):'Apply to draft','submit()','btn primary')+'</div>'
  d.className='editorE editor-'+layout
  d.setAttribute('aria-labelledby','budgetTitleE')
  d.innerHTML=study+head+'<div class="bodyE">'+hybrid+'<div class="errorE" role="alert"></div></div>'+bar
  if(!d.open)d.showModal()
  d.querySelector('h2').tabIndex=-1;d.querySelector('h2').focus({preventScroll:true})
 }
 function open(g,j,onApply,onRemove){
  group=g;index=j;apply=onApply;remove=onRemove
  row=j>=0?[...g.rows[j]]:first?['support-agent-prod','UTC month','1000',q.has('model')?models[0]:'All deployments',q.has('report')?'Report only':'Reject']:['Whole workspace','UTC month','','All deployments','Report only']
  if(first&&q.has('duplicate'))row=[...g.rows[0]]
  kind=subjects.findIndex(list=>list.includes(row[0]));scope=targets[0]===row[3]?0:row[3].includes('/')?2:1
  step=first&&false?(q.has('scope')?0:q.has('spending')?1:2):0;first=false;render()
  if(q.has('duplicate')&&j<0)submit()
 }
 function submit(){
  const alert=modal().querySelector('.errorE')
  if(false&&step===0){step=1;render();return}
  if(!validAmount())return alert.textContent='Enter a positive USD amount with up to two decimal places.'
  if(group.rows.some((r,k)=>k!==index&&r[0]===row[0]&&r[1]===row[1]&&r[3]===row[3]))return alert.textContent='A budget already covers this identity, target and period. Edit the existing budget or change the scope.'
  if(false&&step===1){step=2;render();return}
  group.rows[index<0?group.rows.length:index]=[...row]
  modal().close();apply()
 }
 return {open,submit,close:()=>modal().close(),remove:()=>{modal().close();remove()},back:()=>{step--;render()},theme:()=>{dark=!dark;document.body.classList.toggle('dark',dark)},layout:l=>{layout=l;step=0;render()},kind:i=>{if(kind!==i){kind=i;row[0]=subjects[i][0];render()}},scope:i=>{if(scope!==i){scope=i;row[3]=[targets[0],'support',models[0]][i];render()}},set:(i,v)=>{row[i]=v;render()},amount:el=>{row[2]=el.value;$('.errorE').textContent='';if($('#impactE'))$('#impactE').innerHTML=summary()}}
})()
