// Offline entry-point comparison. Render the approved GitHub study for management.
window.integrationsStudy=(()=>{
const states={active:'Connected',start:'Not connected',lost:'Access lost',empty:'No repositories',partial:'Partial list',unknown:'Cards unavailable',denied:'Access denied'}
let mode='c',state=q.get('state')||'active',detail=false
const btn=(label,cmd,cls='btn')=>action(label,'integrationsStudy.'+cmd,cls)
function toolbar(){
 $('#study').innerHTML='<b>Integrations</b>'+space+'<select aria-label="Example state" onchange="integrationsStudy.state(this.value)">'+Object.entries(states).map(([k,n])=>'<option value="'+k+'" '+(state===k?'selected':'')+'>'+n+'</option>').join('')+'</select>'+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
}
function content(){
 const dialog='<dialog id="modalG" aria-labelledby="dialogTitleG"></dialog>'
 if(true||detail)return '<div class="githubG gh-c">'+(detail?btn(icon('arrow-left',14)+'Integrations','back()','backI'):'')+githubStudy.embedded(state)+dialog+'</div>'
 const off=state==='start',lost=state==='lost'
 const status=state==='denied'?'<small>Access restricted</small>':'<span class="'+(lost?'lostG':off?'mutedG':'okG')+'">'+icon(lost?'triangle-alert':off?'circle':'circle-check',15)+(off||lost?states[state]:'Connected')+'</span>'+(off?action('Connect GitHub','githubStudy.external()','btn primary'):btn('Manage '+icon('chevron-right',14),'open()'))
 const related=[['fingerprint','Sign-in','Configure company SSO and review available sign-in methods.','sign-in'],['key-round','Secrets','Replace provider keys and notification credentials.','secrets'],['git-branch','Repositories','Inspect Repository Cards and verification policies.','repository-list']]
 return '<div class="entryI githubG"><h1>Integrations</h1><p>Manage the services Northstar reads from.</p><section><div class="lineI"><span class="brandG">'+icon('git-branch',21)+'</span><div><h2>GitHub</h2><p>Read repositories and report Verifier results on pull requests.</p></div>'+space+status+'</div></section>'+((''))+dialog+'</div>'
}
const refresh=()=>settingsStudy.go(7)
return {toolbar,content,state:s=>{state=s;refresh()},open:()=>{detail=true;refresh()},back:()=>{detail=false;refresh()}}
})()
window.addEventListener('load',()=>{if(q.has('confirm'))githubStudy.confirm()})
