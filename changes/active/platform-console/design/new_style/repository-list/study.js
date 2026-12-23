// Offline examples in server listing order. Only the selected version supplies bindings.
const repoShell=draw
page='execution';variant='c';
const directory=(()=>{
const data=[
 ['agent-evals','1.3.0',5,4],
 ['checkout-web','2.1.0',8,2,'Removed'],
 ['docs-site','1.0.0',1,0],
 ['event-router','1.4.2',6,3],
 ['inference-gateway','3.0.1',9,6],
 ['model-serving',null,2,null],
 ['search-index','1.2.0',3,2],
 ['support-api','1.0.0',2,3],
 ['training-pipeline','2.0.0',4,5],
 ['billing-worker'],['mobile-sdk'],['prompt-lab']
].map(([name,version,versions,n,access='Granted'])=>{
 const path=access==='Granted'?'northstar/'+name:''
 const state=!versions?'No Card':!version?'Not selected':!path?'Inactive':!n?'Not configured':'Ready'
 const reason={'No Card':'No Repository Card has been declared.','Not selected':'No Card version is selected.',Inactive:'GitHub access was removed. Bindings are retained.','Not configured':'The selected version has no Verifiers.',Ready:n+' Verifiers run on pull requests.'}[state]
 return {name,version,versions,n,access,path,state,reason}
})
let layout='c',tab=0,term=''
const filters=['All','Ready','Not verifying','No Card']
const button=(text,cmd,cls)=>action(text,'directory.'+cmd,cls)
const access=r=>'<span class="access '+(r.path?'':'warn')+'">'+icon(r.path?'check':'circle-x',15)+r.access+'</span>'
const status=r=>'<span class="state '+(r.state==='Ready'?'ok':r.state==='Inactive'?'warn':'dim')+'">'+icon(r.state==='Ready'?'circle-check':r.state==='Inactive'?'triangle-alert':'circle',15)+(r.state==='No Card'?'Not declared':r.state)+'</span>'
function row(r){
 const name='<div class="identity">'+icon(r.versions?'git-branch':'folder',17)+'<div><strong>'+(r.versions?r.name:r.path)+'</strong><small>'+(r.versions?r.path||'Repository Card':'GitHub only')+'</small></div></div>'
 const version=r.versions?'<div class="version">'+(r.version?'<code>'+r.version+'</code>':'None selected')+'<small>'+r.versions+' version'+(r.versions===1?'':'s')+'</small></div>':'<span class="dim">No Card</span>'
 const count='<span class="amount">'+(r.n??'—')+'</span>'
 const end=r.versions?right:'<span class="declare">Declare '+icon('arrow-right',14)+'</span>'
 const why={Inactive:'Bindings retained','Not configured':'No Verifiers'}
 const c=name+'<div class="readiness">'+status(r)+(why[r.state]?'<small class="why">'+why[r.state]+'</small>':'')+'</div>'+access(r)+version+count
 return '<button class="repoRow" onclick="directory.open('+data.indexOf(r)+')">'+c+end+'</button>'
}
function results(){
 const shown=data.filter(r=>(!tab||[false,r.state==='Ready',!['Ready','No Card'].includes(r.state),r.state==='No Card'][tab])&&(r.name+' '+r.path).includes(term.trim().toLowerCase()))
 const labels=['Repository','Auto-verification','GitHub access','Selected version','Bindings']
 $('#repoRows').innerHTML=shown.length?'<div class="repoRow headings">'+labels.map(x=>'<span class="'+(x==='Bindings'?'amount':'')+'">'+x+'</span>').join('')+'<span></span></div>'+shown.map(row).join(''):'<div class="emptyR">No matching repositories. '+button('Clear filters','reset()','btn')+'</div>'
 $('#repoCount').textContent=shown.length+' of '+data.length+' shown'
}
function render(){
 repoShell()
 document.querySelectorAll('nav .product').forEach(el=>el.classList.toggle('on',el.title==='Review'))
 $('#study').innerHTML='<b>Repositories</b>'+space+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 $('aside').innerHTML=$('aside .org').outerHTML+'<a href="../pull-list/index.html" class="link">'+icon('git-pull-request',16)+'Pull requests</a><div class="link active">'+icon('git-branch',16)+'Repositories</div>'
 $('main').className='pullList repo-'+layout
 $('main').innerHTML='<div class="barM">'+action(icon('panel-left',17),'fold()','sq','Toggle sidebar')+'<span>Review</span>'+right+'<b>Repositories</b>'+space+button(icon('settings',16)+'GitHub connection','open(-1)','btn')+'</div><div class="filtersR"><label>'+icon('search',16)+'<input type="search" aria-label="Search repositories" placeholder="Search by Card or GitHub repository" oninput="directory.search(this.value)"></label><div class="tabsR">'+filters.map((f,i)=>button(f,'filter('+i+')',tab===i?'chosen':'normal')).join('')+'</div>'+space+'<span id="repoCount"></span></div><div id="repoRows"></div><dialog id="routeR"></dialog>'
 $('.filtersR input').value=term
 results()
 $('footer').innerHTML='<span class="pair">'+icon('eye',14)+' Sample repositories</span>Northstar / Review'+space+'<span>Repositories</span>'
}
function open(i){
 if(i===-1){location.href='../github-integration/index.html'+(dark?'?dark':'');return}
 const r=data[i],d=$('#routeR')
 if(r?.name==='billing-worker'){location.href='../repository-onboarding/index.html'+(dark?'?dark':'');return}
 d.innerHTML='<small>Design preview · destination</small><h2>'+(!r?'Settings / GitHub connection':r.versions?r.name+' · Repository Card':'Declare '+r.path)+'</h2><p>'+(!r?'Manage the workspace installation and repository access in Settings.':r.reason)+'</p>'+(r?.name==='support-api'?'<a href="../review-repository/index.html">Open the repository detail study →</a>':'')+'<form method="dialog"><button class="btn">Back to repositories</button></form>'
 d.showModal()
}
return {render,open,search:s=>{term=s;results()},reset:()=>{term='';tab=0;render()},filter:i=>{tab=i;render()},layout:l=>{layout=l;render()}}
})()
draw=directory.render;change=directory.layout;draw()
