// Single-grant preview using the same illustrative role as the three editors.
const baseGrant=peopleStudy.show
const scopeExamples=[
 ['agent','Agent / support-agent',['card'],'All existing and future versions of this Agent.'],
 ['verifier','Verifier / response-quality',['card','verifier'],'All existing and future versions of this Verifier.'],
 ['gateway','Gateway deployment / agent-prod',['gateway'],'Calls through this deployment only.'],
 ['destination','Destination / engineering-slack',['destination'],'Only this notification destination.'],
 ['all','Whole workspace',['all'],'All applicable resources in Northstar.']]
const samplePermissions=catalogR.flatMap(g=>g[2]).filter(o=>exampleR.includes(o[0]))
const reasons={card:'Requires a Card scope.',gateway:'Requires a Gateway deployment or model.',verifier:'Requires a Verifier Card.'}
function previewGrant(){
 const [,name,types,description]=scopeExamples[$('#scopeP').selectedIndex]
 const granted=samplePermissions.filter(o=>types.includes('all')||types.includes(o[3]))
 const skipped=samplePermissions.filter(o=>!granted.includes(o))
 const row=([id,title,,type],on)=>'<div class="grantRow">'+icon(on?'circle-check':'circle-x',16)+'<div><b>'+title+'</b>'+(on?'':'<small>'+reasons[type]+'</small>')+'</div>'+space+'<code>'+id+'</code></div>'
 $('#scopeHint').textContent=description
 $('#resultGrant').innerHTML='<h3>Granted by this assignment · '+granted.length+'</h3>'+(granted.map(o=>row(o,true)).join('')||'<p class="noneGrant">No permissions apply here. Choose a different role or scope.</p>')+(skipped.length?'<h3>Excluded at this scope · '+skipped.length+'</h3>'+skipped.map(o=>row(o,false)).join(''):'')
 $('#submitGrant').disabled=!granted.length
}
peopleStudy.show=k=>{
 baseGrant(k)
 if(k!=='grant')return
 const d=$('#modalP')
 d.classList.add('previewGrant')
 const label=d.querySelector('h2').textContent
 d.innerHTML='<form onsubmit="event.preventDefault();peopleStudy.apply()"><h2></h2><div class="fieldsP"><label>Role<select id="roleP"><option>verification_engineer</option></select></label><label>Applies to<select id="scopeP" onchange="previewGrant()">'+scopeExamples.map(([id,name])=>'<option '+(q.get('scope')===id?'selected':'')+'>'+name+'</option>').join('')+'</select></label></div><p id="scopeHint"></p><div id="resultGrant"></div><p>Other assignments and key restrictions can affect access.</p><div class="endP"><a href="index.html">View role</a>'+space+'<button class="btn" type="button" onclick="peopleStudy.close()">Cancel</button><button id="submitGrant" class="btn primary">Add role</button></div></form>'
 d.querySelector('h2').textContent=label
 previewGrant()
}
window.addEventListener('load',()=>peopleStudy.show('grant'))
