// Offline review only. Displayed effective periods are fixed examples from a fictional workspace.
window.expirationStudy=(()=>{
const rows=[
 ['datasets.agent_events','30 days','30 days','Dec 16'],
 ['datasets.evaluations','Inherit','90 days','—'],
 ['datasets.feedback','Keep indefinitely','Indefinite','Nov 21'],
 ['datasets.model_inputs','180 days','60 days','Dec 12','60 days'],
 ['datasets.predictions','Inherit','90 days','—'],
 ['datasets.training_runs','6 months','6 months','Oct 18'],
 ['rum.events','14 days','14 days','Dec 15'],
 ['system.query_profiles','Deployment','7 days','—'],
 ['system.storage_hourly','Inherit','13 months','—',null,'13 months'],
 ['system.usage_hourly','Inherit','13 months','—',null,'13 months']
].map(([name,rule,effective,date,cap,min],i)=>({name,rule,effective,date,cap,min,i,locked:rule==='Deployment'}))
let mode='c',current=Number(q.get('row')??3),choice='',readonly=q.has('readonly')
const refresh=()=>settingsStudy.go(9)
const btn=(s,f,c='btn')=>action(s,'expirationStudy.'+f,c)
function toolbar(){
 $('#study').innerHTML='<b>Data expiration</b>'+space+btn(readonly?'Editor':'Read only','readOnly()','choice')+(readonly?'':btn('Workspace default','defaults()','choice'))+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
}
const pair=(s,v)=>'<div class="grantP"><small>'+s+'</small>'+space+'<b>'+v+'</b></div>'
const period=(v)=>'<div class="periodE"><input type="number" min="1" aria-label="Amount" value="'+parseInt(v)+'"><select aria-label="Unit"><option>days</option><option '+(v.includes('months')?'selected':'')+'>months</option></select></div>'
const note='<div class="noteE">'+icon('clock',15)+'<p>Saving changes the rule. Background maintenance removes eligible whole partitions later. Older rows can stay longer.</p></div>'
function editor(r){
 const kind=choice||(r.rule==='Inherit'?'inherit':r.rule==='Keep indefinitely'?'keep':'set')
 const intro='<div class="personP"><h2>'+r.name+'</h2>'+space+btn(icon('x',15),'close()','sq')+'</div><div class="metaP">Bifrost table</div>'
 const facts='<div class="secP"><b>In force now</b>'+space+'<b>'+r.effective+'</b></div>'+pair('Table rule',r.rule)+(r.date==='—'?'':pair('Updated',r.date))+(r.locked?'':pair('Workspace default','90 days'))+(r.min?pair('Table minimum',r.min)+pair('Table default',r.min):'')+(r.cap?pair('Deployment maximum',r.cap):'')
 const reason=r.locked?'The deployment controls query history.':r.cap?'The deployment limits retention to 60 days, even if you choose to keep data indefinitely.':r.min?'The table minimum takes precedence over the shorter workspace default.':''
 const explain=reason?'<div class="noteE">'+icon('circle-alert',16)+'<p>'+reason+'</p></div>':''
 const radios=[['inherit','Inherit default'],['set','Set a period'],['keep','Keep indefinitely']].map(([k,s])=>'<label><input type="radio" name="rule" '+(kind===k?'checked':'')+' onchange="expirationStudy.change(\''+k+'\')">'+s+'</label>'+(k==='set'&&kind==='set'?period(r.min||(/^[0-9]/.test(r.rule)?r.rule:'90 days')):'')).join('')
 return intro+facts+explain+(r.locked||readonly?'':'<div class="secP"><b>Edit table rule</b></div><div class="editE">'+radios+'</div>'+(kind==='inherit'?'<p>Remove the table override. The workspace default applies within the table’s limits.</p>':'')+note+'<div class="endP">'+btn('Cancel','close()')+btn(kind==='inherit'?'Use default':'Save rule','review()','btn primary')+'</div>')
}
function line(r){
 const info=r.locked?'Deployment':r.cap?'Maximum '+r.cap:r.min?'Minimum '+r.min:r.rule==='Inherit'?'Workspace default':'Table rule'
 const cells='<span class="nameE">'+icon(r.locked?'lock':'table-2',15)+r.name+'</span><span>'+r.rule+'</span><span class="effectiveE">'+r.effective+'</span><span class="reasonE">'+info+'</span>'
 return (btn(cells+(('')),'select('+r.i+')','rowP '+(current===r.i?'onP':'')))
}
function content(){
 const r=rows[current]
 return '<div class="peopleP expireE '+mode+'"><div class="topP"><h2>Data expiration</h2>'+space+'<small>Workspace default</small><b>90 days</b>'+(readonly?'':btn('Edit default','defaults()'))+'</div><p class="introE">Rules apply to Bifrost tables. Cards and standalone files are unaffected.</p><div class="deskP"><div class="listP"><div class="rowP labelP"><span>Table</span><span>Table rule</span><span>In force</span><span>Determined by</span>'+((''))+'</div>'+rows.map(line).join('')+'</div>'+(r?'<div class="paneP">'+editor(r)+'</div>':'')+'</div><dialog id="modalP"></dialog></div>'
}
function modal(html){
 const d=$('#modalP');d.innerHTML=html;if(!d.open)d.showModal()
}
function select(i){current=i;choice='';refresh();}
function close(){if($('#modalP').open)$('#modalP').close();else{current=-1;refresh()}}
function defaults(){
 modal('<h2>Workspace default</h2><div class="editE"><p>Applies to all workspace-managed tables without a table rule, including tables on other pages.</p><label><input type="radio" name="default" checked>Set a period</label>'+period('90 days')+'<label><input type="radio" name="default">Use each table’s default</label><p>Without a table default, data stays indefinitely unless the deployment sets a maximum. Table minimums still apply.</p></div>'+note+'<div class="endP">'+btn('Cancel','close()')+btn('Save default','review()','btn primary')+'</div>')
}
function review(){modal('<h2>Design preview</h2><p class="introE">No policy was changed. The application will display the effective period returned by Wyrd.</p><div class="endP">'+btn('Done','close()')+'</div>')}
return {content,toolbar,defaults,select,close,review,change:k=>{choice=k;refresh();},readOnly:()=>{readonly=!readonly;refresh()}}
})()
window.addEventListener('load',()=>{if(q.has('default'))expirationStudy.defaults()})
