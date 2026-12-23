// Offline study. All rows represent review occurrences, including repeated heads.
const shellList=draw
page='execution';variant='c'

const pulls=(()=>{
const examples=[
 ['support-api',482,'Update the refund response schema','e2a49fc','Fresh review',12,0,'E8C2'],
 ['checkout-web',216,'Keep the cart open after a declined payment','c106cb9','Opened',5,1],
 ['support-api',482,'Update the refund response schema','e2a49fc','Synchronize',12,0,'C3A1'],
 ['model-serving',94,'Batch embedding requests by model','f951e63','Ready for review',4,0],
 ['support-api',481,'Include partial refunds in order history','7be402a','Opened',12,0],
 ['event-router',318,'Retry delivery after a temporary provider error','f7298e0','Synchronize',3,0],
 ['support-api',482,'Update the refund response schema','9ca103b','Opened',11,1],
 ['agent-evals',157,'Expand policy checks for international returns','ff8a2b1','Fresh review',8,0],
 ['search-index',73,'Preserve document order during reindexing','35a4c0e','Reopened',2,0],
 ['checkout-web',215,'Add a receipt link to the order confirmation','ba07c51','Opened',6,0],
 ['model-serving',93,'Update the default inference timeout','5c86920','Synchronize',4,0],
 ['event-router',316,'Record the source of a retry request','941eb07','Opened',3,0],
 ['support-api',479,'Expose settlement time in refund events','a8591d4','Ready for review',2,0],
 ['agent-evals',156,'Check citations against the return policy','56cfdbd','Opened',7,1],
 ['search-index',72,'Skip empty documents during ingestion','1535ab3','Opened',2,0]
]
const subjects=['Validate currency codes','Keep request IDs in logs','Handle empty responses','Refresh example payloads','Document retry limits','Reduce duplicate events','Pin evaluation inputs','Check timestamp precision','Restore pagination order','Track missing attachments','Align response fixtures','Preserve source references']
const now=Date.UTC(2026,11,17,15)
const ages=[28,42,55,79,111,205,272,343,422,952,1016,1180,1218,1530,1712]
const rows=Array.from({length:63},(_,i)=>{
 let [repo,num,name,sha,cause,admitted,refused,id]=examples[i%examples.length]
 if(i>=examples.length){
  num-=i;name=subjects[i%subjects.length]+' in '+['the API','the worker','the SDK','the importer','the client'][Math.floor(i/12)-1]
  sha=(0x1000000+((i*1731133)%0xeffffff)).toString(16)
 }
 const time=new Date(now-(ages[i]??(1800+(i-14)*815))*60000)
 return {repo,num,name,sha,cause,admitted,refused,id:id&&i<15?id:'R'+(952-i),time}
})
let layout='c',days=30,offset=0
const btn=(s,f,c='btn',tip='')=>action(s,'pulls.'+f,c,tip)
const fmt=d=>d.toLocaleDateString('en-US',{month:'short',day:'numeric',timeZone:'UTC'})
const hm=d=>d.toISOString().slice(11,16)
const when=d=>fmt(d)+' · '+hm(d)
const date=d=>fmt(d)===fmt(new Date(now))?'Today':fmt(d)==='Dec 16'?'Yesterday':fmt(d)
const groupIcon=r=>icon(r.cause==='Fresh review'?'refresh-cw':r.cause==='Synchronize'?'git-commit-horizontal':'git-pull-request',15)
const details='Admitted means a Verifier execution was accepted. Refused means it could not start. Neither count is a verdict.'
const counts=r=>'<span class="nM">'+r.admitted+'</span><span class="nM '+(r.refused?'warningM':'noM')+'">'+(r.refused?icon('triangle-alert',14):'')+r.refused+'</span>'
const commit=r=>'<code>'+icon('git-commit-horizontal',15)+r.sha+'</code>'
const pr=r=>'<span class="numM">#'+r.num+'</span>'
const name=r=>'<strong title="'+r.name+'">'+r.name+'</strong>'
const trigger=r=>'<span class="triggerM">'+groupIcon(r)+r.cause+'</span>'
const target=r=>['E8C2','C3A1'].includes(r.id)?'../review-navigation/index.html?layout=c&set='+r.id+(dark?'&dark':'')+(q.has('clean')?'&clean':''):'#review-'+r.id
function row(r){
 const t='<time>'+when(r.time)+'</time>'
 const hybrid='<div class="topicM">'+icon('git-pull-request',17)+'<div>'+name(r)+'<span class="byM">'+r.repo+' '+pr(r)+'</span></div></div>'+commit(r)+trigger(r)+counts(r)+t
 return '<a href="'+target(r)+'" class="reviewM" aria-label="'+r.repo+' #'+r.num+', '+r.name+', '+when(r.time)+' UTC, '+r.admitted+' admitted, '+r.refused+' refused">'+hybrid+right+'</a>'
}
function list(){
 const visible=rows.filter(r=>r.time>=now-days*86400000)
 const shown=visible.slice(offset,offset+50)
 let previous=''
 const head='<div class="reviewM labelsM">'+((''))+'<span>Pull request</span><span>Commit</span><span>Started by</span><span class="nM">Admitted</span><span class="nM" title="'+details+'">Refused '+icon('circle-help',13)+'</span><span class="timeM">Reviewed · UTC '+icon('arrow-down',13)+'</span><span></span></div>'
 const body=shown.map(r=>{
  let label=''
  if(false&&previous!==fmt(r.time)){
   previous=fmt(r.time)
   label='<div class="dateM"><b>'+date(r.time)+'</b>'+(previous!==date(r.time)?'<span>'+previous+'</span>':'')+space+'UTC</div>'
  }
  return label+row(r)
 }).join('')
 return '<div class="listM">'+((head))+body+'</div><div class="pagingM"><span title="'+details+'">'+icon('circle-help',14)+'Refused executions did not start</span>'+space+'<span>Reviews '+(offset+1)+'–'+(offset+shown.length)+'</span><button class="btn" onclick="pulls.page(-50)" '+(!offset?'disabled':'')+'>'+icon('arrow-left',14)+' Newer</button><button class="btn" onclick="pulls.page(50)" '+(offset+50>=visible.length?'disabled':'')+'>Older '+icon('arrow-right',14)+'</button></div>'
}
function receipt(r){
 return '<div class="pinnedM"><a href="#">'+icon('arrow-left',15)+' Pull requests</a><h2>'+r.name+'</h2><p>'+r.repo+' #'+r.num+' · '+when(r.time)+' UTC</p><div class="factsM">'+[['Review set',r.id],['Head commit',r.sha],['Started by',r.cause],['Admitted',r.admitted],['Refused',r.refused]].map(([k,v])=>'<div><small>'+k+'</small><b>'+v+'</b></div>').join('')+'</div><p class="muted">This sample stops at the pinned review. The two latest reviews of support-api #482 open the full execution workspace.</p></div>'
}
function render(){
 shellList()
 document.querySelectorAll('nav .product').forEach(el=>el.classList.toggle('on',el.title==='Review'))
 $('#study').innerHTML='<b>Review landing page</b>'+space+'<span class="hint">Sample workspace</span>'+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 $('aside').innerHTML=$('aside .org').outerHTML+'<a href="#" class="link active">'+icon('git-pull-request',16)+'Pull requests</a><div class="link">'+icon('git-branch',16)+'Repositories</div>'
 const pinned=rows.find(r=>'#review-'+r.id===location.hash)
 $('main').className='pullList list-'+layout
 $('main').innerHTML='<div class="barM">'+action(icon('panel-left',17),'fold()','sq','Toggle sidebar')+'<span>Review</span>'+right+'<b>Pull requests</b>'+space+(pinned?'':'<label>'+icon('clock',15)+'<select aria-label="Review time range" onchange="pulls.range(+this.value)">'+[1,7,30].map(d=>'<option value="'+d+'" '+(days===d?'selected':'')+'>Last '+(d===1?'24 hours':d+' days')+'</option>').join('')+'</select></label>')+'</div>'+(pinned?receipt(pinned):list())
 $('footer').innerHTML='<span class="pair">'+icon('eye',14)+' Sample reviews</span>Northstar / Review'+space+'<span>Dec 17, 2026</span> · UTC'
 $('#resize').onpointerdown=e=>{const el=e.currentTarget;el.setPointerCapture(e.pointerId);el.onpointermove=ev=>{widths.c=Math.max(190,Math.min(340,ev.clientX-56));syncWidth()};el.onlostpointercapture=()=>el.onpointermove=null}
}
window.addEventListener('hashchange',render)
return {render,range:d=>{days=d;offset=0;render()},page:n=>{offset+=n;render()},layout:l=>{layout=l;render()}}
})()
draw=pulls.render;change=pulls.layout;draw()
