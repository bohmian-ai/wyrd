// Local, fictional review sets. Each execution has its own selection and result.
const baseSet=draw
page='execution';variant='c'
const multi=(()=>{
const rows=[
 ['api-compatibility','2.0.1','Failed','public-fields','Preserve the public response fields','The refund response replaces refund_id with id. Existing clients still read refund_id.','High','Refund ID missing from response','src/api/refunds.py:48','Keep refund_id as the public field name.'],
 ['code-review','1.1.0','Passed','review-complete','Review the entire change','The review covered the full change. The author requires complete coverage and allows findings.','Medium','Document the amount unit','src/api/refunds.py:49','State that the amount is returned in cents.'],
 ['test-coverage','1.3.0','Passed','response-tests','Cover the changed response','The added tests cover a completed refund and a partial refund.'],
 ['access-control','1.2.0','Passed','owner-check','Enforce order ownership','The handler checks ownership before loading the refund.'],
 ['docs-review','2.0.0','Failed','route-examples','Document supported routes','The example uses a retired route.','Medium','Outdated refund endpoint','docs/refunds.md:23','Update the example to use /v1/refunds.'],
 ['schema-drift','1.0.2','Inconclusive','schema-match','Compare the response schema','The baseline schema was unavailable. The comparison is incomplete.'],
 ['data-redaction','1.1.2','Passed','private-fields','Exclude private fields','The response contains no private payment fields.'],
 ['error-handling','1.0.0','Passed','typed-errors','Return typed errors','The missing refund case returns the expected error.'],
 ['client-contracts','1.4.1','Running','client-shapes','Check client response types','The Agent is reviewing the affected clients.'],
 ['retry-safety','1.0.1','Passed','idempotency','Keep retries safe','The changed endpoint performs only reads.'],
 ['logging-policy','1.0.0','Passed','log-fields','Check logged fields','The change adds no sensitive fields to logs.'],
 ['release-notes','1.3.2','Passed','changelog-entry','Describe public API changes','The changelog covers the public response changes.']
]
const sets=[['E8C2','Fresh review','14:32 UTC'],['C3A1','Synchronize','14:05 UTC']]
let layout='c',index=0,set=q.get('set')==='C3A1'?1:0,search='',tabScroll=0,expanded=true
const memory={}
const key=()=>set+'-'+index
const choice=()=>memory[key()]??={node:3,view:window.findings&&index===0&&set===0?1:0}
const outcome=i=>set&&i===8?'Passed':rows[i][2]
const exec=i=>'01JF…'+(set?'B':'D')+(562+i*17)
const btn=(label,fn,c='subBtn',tip='')=>action(label,'multi.'+fn,c,tip)
const ico=(i,n=15)=>icon(i,n)
const states={Passed:['circle-check','pass'],Failed:['circle-x','fail'],Inconclusive:['circle-alert','uncertain'],Running:['clock','activeRun']}
const mark=(s,full=true)=>'<span class="mStatus '+states[s][1]+'" title="'+s+'">'+ico(states[s][0])+(full?s:'')+'</span>'
const lbl=(n)=>'<code>v'+rows[n][1]+'</code>'
const items=()=>rows.map((r,i)=>i).filter(i=>(rows[i][0]+' v'+rows[i][1]).includes(search.trim().toLowerCase()))
const find=()=>'<label class="mFind">'+ico('search',14)+'<input placeholder="Filter Verifiers…" type="search" aria-label="Filter Verifiers" oninput="multi.filter(this.value)"></label>'
const navList=()=>items().map(i=>btn(mark(outcome(i),false)+'<span>'+rows[i][0]+'</span>'+space+(i===index?right:''),'pick('+i+')','member '+(i===index?'on':''),rows[i][0]+' · '+outcome(i))).join('')||'<p class="mEmpty">No matches</p>'
function sidebar(){
 const el=$('aside')
 el.innerHTML=el.querySelector('.org').outerHTML+'<div class="link active">'+ico('git-pull-request')+'Pull requests</div><a class="link" href="../repositories/index.html">'+ico('git-branch')+'Repositories</a><div class="separator"></div>'+
 '<h3>Review sets</h3>'+sets.map(([id,cause,time],i)=>btn('<span>'+ico('git-commit-horizontal')+'<code>e2a49fc</code>'+space+(i?'':'Latest')+'</span><small>'+cause+' · '+time+'</small>','generation('+i+')','historyRow '+(i===set?'on':''))).join('')+
 (layout==='c'?'<div class="separator"></div><h3 class="mNavTitle">Verifiers '+space+'<span>12</span></h3>'+find()+'<div class="members">'+navList()+'</div>':'')
}
function head(){
 return '<div class="rTop">'+action(ico('panel-left',17),'fold()','sq','Toggle sidebar')+'Pull requests'+right+'<a href="../repositories/index.html">support-api</a>'+right+'<b>#482</b>'+space+'<span class="wideSet">Review set　<code>…'+sets[set][0]+'</code>　·　'+sets[set][1]+'　·　'+sets[set][2]+'</span>'+'<label class="mSet">Review set <select aria-label="Review set" onchange="multi.generation(+this.value)">'+sets.map(([id,cause,t],i)=>'<option value="'+i+'" '+(i===set?'selected':'')+'>'+cause+' · '+t+' · '+id+'</option>').join('')+'</select></label></div>'+
 '<div class="rTitle"><div><h1>'+ico('git-pull-request',20)+'Update the refund response schema <span>#482</span></h1><div class="subline">northstar/support-api<i>·</i>'+ico('git-commit-horizontal')+'<code>e2a49fc</code><i>·</i>Policy <code>v1.0.0</code><i>·</i>12 Verifiers</div></div>'+space+'<div class="tally">'+['Failed','Inconclusive','Running','Passed'].map(v=>{const n=rows.filter((_,i)=>outcome(i)===v).length;return n?'<span>'+mark(v,false)+n+' '+v.toLowerCase()+'</span>':''}).join('')+'</div></div>'
}
function graph(){
 const r=rows[index],state=outcome(index),running=state==='Running',node=choice().node
 const names=['pr','inspect','report',r[3]]
 const icons=['git-pull-request','bot','file-text','scale']
 const data=['Extract','Agent','Code','Requirement']
 const details=[
  ['Pull request extraction','Full PR comparison against the recorded base. The same head can have several review sets.','review.comparison_base','a0763ff','pr.head.sha','e2a49fc'],
  ['Inspect the change',running?'The review is in progress.':'The Agent inspected the pinned change and returned its analysis to the report step.','Agent',r[0]+'-reviewer','Attempt','1'],
  ['Report output',r[6]?r[7]:state==='Inconclusive'?'Coverage is incomplete.':'The report contains no findings.','Format','code_review','Coverage',state==='Inconclusive'?'Incomplete':'Complete'],
  [r[4],set&&index===8?'The response types match the updated clients.':r[5],'Requirement',r[3],'Scope','Whole Verifier']
 ]
 const d=details[node]
 return '<div class="mGraph"><div class="mFlow">'+names.map((n,i)=>(i?'<span class="joinM">'+ico('arrow-right',16)+'</span>':'')+
 '<button class="mNode '+(node===i?'selected':'')+'" onclick="multi.node('+i+')" '+(running&&i>1?'disabled':'')+'><span>'+ico(icons[i])+data[i]+space+(running&&i>1?'':i===3?mark(state,false):running&&i===1?mark('Running',false):'<i class="pass">'+ico('check')+'</i>')+'</span><b>'+n+'</b></button>').join('')+'</div></div>'+
 '<div class="mWork"><div><div class="mKicker">'+ico(icons[node])+data[node]+space+(node===3?mark(state):running&&node===1?mark('Running'):'Completed')+'</div><h2>'+d[0]+'</h2><p>'+d[1]+'</p><dl>'+[2,4].map(k=>'<dt>'+d[k]+'</dt><dd><code>'+d[k+1]+'</code></dd>').join('')+'</dl></div>'+
 '<div><div class="mKicker">'+ico('file-text')+'Review report'+space+(running?'':r[6]?window.findings&&index===0&&set===0?'24 findings':'1 finding':'0 findings')+'</div>'+reportBody(r,running,state)+'</div></div>'
}
function reportBody(r,running,state){
 if(running)return '<h2>Review in progress</h2><p>No completed report is available yet.</p>'
 if(!r[6])return state==='Inconclusive'?'<h2>Incomplete coverage</h2><p>The baseline schema was unavailable.</p>':'<h2>No findings</h2><p>The report records complete coverage.</p>'
 return '<div class="levelM"><span class="pill '+(r[6]==='High'?'high':'med')+'">'+(r[6]==='High'?'▲ ':'◆ ')+r[6]+'</span><code>'+r[8]+'</code></div><h2>'+r[7]+'</h2><p>'+r[9]+'</p>'+(index===0?'<div class="refCode"><small>Suggested change · Line 48</small><div class="removedM"><code>−   "id": refund.id,</code></div><div class="addedM"><code>+   "refund_id": refund.id,</code></div></div>':'')+btn('Inspect finding '+ico('arrow-right',14),'view(1)','textLink')
}
function member(){
 const r=rows[index],o=outcome(index),v=choice().view
 if(window.findings&&index===0&&set===0&&v===1)return findings.panel(exec(index))
 return '<section class="mDetail"><div class="mName">'+ico('shield-check',18)+(('<strong>'+r[0]+'</strong>'+lbl(index)+'<span class="mSep"></span>'))+'Execution <code>'+exec(index)+'</code>'+space+(o==='Running'?mark(o):'<span>Review completed · '+(r[6]?window.findings&&index===0&&set===0?'24 findings':'1 finding':'0 findings')+'</span>')+'</div>'+
 '<div class="subtabs">'+['Execution graph','Report','GitHub delivery'].map((n,i)=>btn(n,'view('+i+')',v===i?'current':'')).join('')+'</div>'+
 (v===0?graph():v===1?'<div class="mRead">'+titleReport(r,o)+'</div>':'<div class="mRead"><h2>wyrd/'+r[0]+'</h2><p>'+ (o==='Running'?'Delivery pending':'Delivered · Check conclusion <code>'+({Failed:'failure',Passed:'success',Inconclusive:'action_required'}[o])+'</code>')+'</p><p>Head <code>e2a49fc</code> · Execution <code>'+exec(index)+'</code></p></div>')+'</section>'
}
function titleReport(r,o){
 if(!r[6])return reportBody(r,o==='Running',o)
 return '<div class="mKicker">1 finding · Coverage complete</div>'+reportBody(r,false,o).split('<button')[0]+'<h3>Assessment</h3><p>'+r[5]+'</p>'+btn(ico('arrow-left',14)+' Back to execution','view(0)','textLink')
}
function accordion(){
 return '<div class="mList"><div class="mHead"><strong>Verifiers</strong>'+space+find()+'</div><div class="mEntries">'+entries()+'</div></div>'
}
function entries(){
 return items().map(i=>{const on=expanded&&index===i;return btn((on?down:right)+ico('shield-check',15)+'<b>'+rows[i][0]+'</b>'+lbl(i)+space+mark(outcome(i)),'pick('+i+')','mEntry '+(on?'on':''))+(on?member():'')}).join('')||'<div class="mEmpty">No matching Verifiers.</div>'
}
function tabs(){
 return '<div class="tabsM">'+btn(ico('arrow-left'),'slide(-1)','scrollM','Previous Verifiers')+'<div class="trackM">'+rows.map((r,i)=>btn(mark(outcome(i),false)+r[0],'pick('+i+')','tabM '+(i===index?'on':''))).join('')+'</div>'+btn(ico('arrow-right'),'slide(1)','scrollM','More Verifiers')+'</div>'
}
function update(){
 const panel=$('.mScroll')
 panel.innerHTML=((layout==='b'?tabs():'<div class="smallNav">'+tabs()+'</div>')+member())
 if($('.mFind input'))$('.mFind input').value=search
 const track=$('.trackM')
 if(track){track.scrollLeft=tabScroll;const el=track.querySelector('.on');if(el.offsetLeft<track.scrollLeft||el.offsetLeft+el.offsetWidth>track.scrollLeft+track.clientWidth)track.scrollLeft=el.offsetLeft-15}
 if(false&&expanded&&$('.mEntry.on'))panel.scrollTop=Math.max(0,$('.mEntry.on').offsetTop-panel.offsetTop-50)
}
function render(){
 baseSet()
 document.querySelectorAll('nav .product').forEach(el=>el.classList.toggle('on',el.title==='Review'))
 $('#study').innerHTML='<b>One PR · 12 Verifiers</b>'+space+action(ico('sun')+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 if(window.findings)$('#study').innerHTML=findings.controls()
 sidebar()
 $('main').className='reviewPage workflow multiPage option-'+layout
 $('main').innerHTML=head()+'<div class="mScroll"></div>'
 $('footer').innerHTML='<span class="pair">'+ico('eye',14)+' Sample review set</span>Northstar / Review'+space+'Set <code>…'+sets[set][0]+'</code> · Execution <code>'+exec(index)+'</code>'
 update()
 $('#resize').onpointerdown=e=>{const el=e.currentTarget;el.setPointerCapture(e.pointerId);el.onpointermove=ev=>{widths.c=Math.max(190,Math.min(340,ev.clientX-56));syncWidth()};el.onlostpointercapture=()=>el.onpointermove=null}
}
function filter(s){search=s;$('.members').innerHTML=navList()}
function pick(i){
 if(layout==='b')tabScroll=$('.trackM').scrollLeft
 expanded=i!==index||true||!expanded;index=i
 if(outcome(i)==='Running')choice().node=1
 if(innerWidth<=1030)folded=false
 render()
}
return {render,filter,pick,view:i=>{choice().view=i;update()},node:i=>{choice().node=i;update()},slide:dir=>$('.trackM').scrollBy({left:330*dir,behavior:'smooth'}),layout:l=>{layout=l;search='';expanded=true;render()},generation:g=>{set=g;index=0;search='';expanded=true;render()}}
})()
draw=multi.render;change=multi.layout;draw()
