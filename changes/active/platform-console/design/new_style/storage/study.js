// Offline design fixtures. No requests or persistent mutations.
window.storageStudy=(()=>{
const rows=[
 ['model.safetensors',3072,1,'reply-generator · 1.3.0'],
 ['8a14d39c-3dc8-4230-926f-74854aa1d042',2048,0,'application/zip'],
 ['405c6fa1-a8fa-4c39-86cc-6e4739697b15',1792,0,'application/octet-stream'],
 ['model.safetensors',1280,1,'reply-generator · 1.2.0'],
 ['Gateway capture',1024,2,'Gateway'],
 ['65750fd0-e267-4326-8a3a-efd56330fa72',512,0,'application/pdf'],
 ['693dced9-d6f9-4c53-b09b-0bf7de41eca8',384,0,'application/zip'],
 ['model.json',96,1,'return-risk · 2.1.0'],
 ['Browser source map',30,2,'Browser RUM'],
 ['c10ae128-2193-4648-bc91-eb538204b04a',2,0,'text/csv']
]
let mode='c',state=q.get('state')||'full',sel=Number(q.get('row')??1),filter=q.has('filter')
const examples={full:'At capacity',readonly:'No delete grant',summary:'Summary only',conflict:'Ownership changed',pending:'Refresh pending',after:'Capacity updated'}
const refresh=()=>settingsStudy.go(8)
const btn=(s,f,c='btn')=>action(s,'storageStudy.'+f,c)
const link=(url,s)=>'<a href="'+url+'">'+s+'</a>'
const size=n=>n>=1024?n/1024+' GiB':n+' MiB'
const name=i=>rows[i][2]?rows[i][0]:'File '+rows[i][0].slice(0,8)+'…'
const glyph=i=>icon(['file','box','database'][rows[i][2]],16)
const done=()=>['pending','after'].includes(state)
const eligible=i=>rows[i][2]===0&&state!=='readonly'&&!(state==='conflict'&&i===1)
function toolbar(){
 $('#study').innerHTML='<b>Storage</b>'+space+'<select aria-label="Example state" onchange="storageStudy.state(this.value)">'+Object.entries(examples).map(([k,v])=>'<option value="'+k+'" '+(state===k?'selected':'')+'>'+v+'</option>').join('')+'</select>'+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
}
function capacity(){
 const after=state==='after',wait=state==='pending'
 return '<div class="topP">'+link('../usage/index.html?layout=c',icon('arrow-left',14)+' Usage')+'<h2>Manage storage</h2>'+space+btn(icon('refresh-cw',14)+' Refresh','reload()')+'</div>'+
 '<section class="capX"><div><b>Standalone storage</b>'+space+'<strong>'+(+(10-available/1024).toFixed(3))+' GiB</strong> of 10 GiB</div><div class="meterX"><i style="width:'+(100-available/102.4)+'%"></i></div>'+
 '<div><span class="'+(after?'okX':'warnP')+'">'+icon(after?'circle-check':'circle-alert',15)+(after?size(available)+' available':wait?'Deleted · capacity refresh pending':'At capacity · New uploads are blocked')+'</span>'+space+'Measured at '+(available?'14:18':'14:02')+' UTC</div></section>'
}
function detail(i){
 const [id,n,t,owner]=rows[i],changed=i===1&&state==='conflict'
 const actionX=changed?'<b>Ownership changed</b><p>A Card now owns this file. Nothing was deleted. Refresh to check access.</p>'+btn('Refresh inventory','reload()'):
 t===1?'<b>Managed by a Model Card</b><p>Review the owning version before making changes. Individual Card files cannot be deleted here.</p>'+link('../models/index.html?layout=c&version='+owner.split(' · ')[1]+(i===7?'':'&generation'),'Open Model Card '+icon('arrow-up-right',14)):
 t===2?'<b>Managed by '+owner+'</b><p>This object counts toward capacity. Individual deletion is unavailable.</p>':
 eligible(i)?'<b>Delete this file</b><p>Anyone using this upload ID will lose access to the file. Existing references may break.</p>'+btn('Delete file…','confirm()','btn redX'):
 '<b>View only</b><p>Deleting a standalone file requires an explicit <code>storage:delete</code> grant.</p>'
 return '<div class="secP"><b>Object details</b>'+space+btn(icon('x',16),'close()','sq')+'</div><div class="infoX"><h2>'+glyph(i)+name(i)+'</h2><dl><dt>Size</dt><dd>'+size(n)+'</dd><dt>Type</dt><dd>'+['File upload','Card file','Managed object'][t]+'</dd><dt>'+(t?'Owner':'Content type')+'</dt><dd>'+owner+'</dd><dt>Confirmed</dt><dd>Dec 18, '+(state==='after'?'14:18':'14:02')+' UTC</dd></dl>'+(!t?'<small>Upload ID</small><code class="idX">'+id+'</code>':'')+'</div><div class="infoX">'+actionX+'</div>'
}
function row(i){
 const [,n,t,owner]=rows[i],active=sel===i
 return btn('<span class="personP">'+glyph(i)+'<span>'+name(i)+'<small>'+owner+'</small></span></span><span>'+['File upload','Card file','Managed'][t]+'</span><span class="bytesX"><i style="width:'+n/3072*100+'%"></i></span><strong>'+size(n)+'</strong><span class="howX">'+(eligible(i)?'Review':t===1?'Owner':'View')+icon('chevron-right',13)+'</span>','open('+i+')','rowP '+(active?'onP':''))
}
function content(){
 const ids=rows.map((_,i)=>i).filter(i=>!(removed.has(i))&&(!filter||eligible(i)))
 const list=!ids.length?'<div class="infoX">No deletable files remain.</div>':(ids.map(row).join(''))
 return '<div class="peopleP storageX">'+capacity()+(state==='summary'?'<div class="infoX"><b>Storage summary only</b><p>Your workspace access includes capacity totals. File details require inventory access.</p></div>':
 '<div class="tabsP">'+btn('All objects','filter(false)',filter?'':'tabOnP')+(state==='readonly'?'<small>View only</small>':btn('Deletable files','filter(true)',filter?'tabOnP':''))+space+link('../expiration/index.html?layout=c','Data expiration '+icon('arrow-up-right',13))+'</div>'+
 '<div class="deskP"><div class="listP"><div class="rowP labelP"><span>Object</span><span>Type</span><span></span><strong>Size ↓</strong><span></span></div>'+list+'</div>'+(ids.includes(sel)?'<section class="paneP">'+detail(sel)+'</section>':'')+'</div>')+'<dialog id="modalP" aria-label="Storage review"></dialog></div>'
}
function modal(html){const d=$('#modalP');d.innerHTML=html;if(!d.open)d.showModal()}
function confirm(){
 if(!eligible(sel))return
 modal('<h2>Delete '+name(sel)+'?</h2><p>This permanently removes the file. Anyone referencing this upload ID will lose access.</p><div class="targetX"><b>'+size(rows[sel][1])+' · '+rows[sel][3]+'</b><code class="idX">'+rows[sel][0]+'</code></div><p>Available space updates after the next measurement. Past usage and accrued charges stay the same.</p><div class="endP">'+btn('Cancel','cancel()')+btn('Delete file','remove()','btn dangerP')+'</div>')
}
// This fixture contains independent objects. Only Refresh advances the sample measurement.
let removed=new Set(done()?[1]:[]),available=state==='after'?2048:0
function measure(){
 available=[...removed].reduce((total,i)=>total+rows[i][1],0)
 state='after'
}
function reset(v){state=v;sel=done()?-1:1;filter=false;removed=new Set(done()?[1]:[]);available=state==='after'?2048:0;refresh()}
return {content,toolbar,confirm,state:reset,open:i=>{sel=i;refresh();},close:()=>{sel=-1;refresh()},filter:v=>{filter=v;sel=-1;refresh()},cancel:()=>$('#modalP').close(),
 remove:()=>{removed.add(sel);state='pending';sel=-1;refresh()},reload:()=>{if(state==='pending')measure();if(state==='conflict')sel=-1;refresh()}}
})()
window.addEventListener('load',()=>{if(q.has('confirm'))storageStudy.confirm()})
