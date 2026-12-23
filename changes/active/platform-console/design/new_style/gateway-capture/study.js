// Local comparison within the approved Controls layout. No real bodies or credentials.
window.capturePreview=(()=>{
 const names=['Metadata only','Request only','Response only','Request and response']
 const hints=['Keep call details without message content.','Include the input sent to the model.','Include the output returned by the model.','Include both inputs and outputs.']
 const bits=c=>c.mode==='Payload'?Number(c.request)+2*Number(c.response):0
 const summary=c=>names[bits(c)]
 let design='c',current=0
 const pick=n=>controlsStudy.captureState({mode:n?'Payload':'Metadata',request:!!(n&1),response:!!(n&2)})
 const btn=(s,f,c='btn')=>action(s,'capturePreview.'+f,c)
 function header(){
  $('#study').innerHTML='<b>Gateway capture</b>'+space+btn('Reset sample','reset()','choice')+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
  $('.hintK').innerHTML=icon('circle-alert',15)+'Changes apply only after you save each section.'
  $('footer').innerHTML='<span class="pair">'+icon('eye',14)+' Local preview</span>Northstar / Gateway'+space+'<span>Sample policies</span>'
 }
 function fields(){
  const rows=[['activity','Call metadata','Model, timing, outcome, token usage and known cost.'],['arrow-up','Request content','Inputs sent to the model, including prompts.'],['arrow-down','Response content','Outputs returned by the model, including generated text.']]
  return '<div class="fieldsP">'+rows.map(([glyph,title,desc],i)=>{
   const enabled=!!(current&i),tag=i?'label':'div'
   return '<'+tag+' class="fieldP '+(enabled?'selectedP':'')+'"><span class="glyphP">'+icon(glyph,17)+'</span><span><b>'+title+'</b><small>'+desc+'</small></span>'+space+(i?'<span class="selectP"><input aria-label="'+title+'" type="checkbox" '+(enabled?'checked':'')+' onchange="capturePreview.toggle('+i+')">Include</span>':'<span class="fixedP">'+icon('lock',14)+'Always enabled</span>')+'</'+tag+'>'
  }).join('')+'</div>'
 }
 function body(c,saved,message,dirty){
  current=bits(c)
  const disabled=dirty?'':' disabled'
  const context='<div class="contextP"><div><h3>Gateway call recording</h3><p>Applies to future calls across this workspace. Metadata recording stays enabled.</p></div>'+space+'<span>Saved policy <b>'+summary(saved)+'</b></span></div>'
  const impact=current?'<div class="warningP">'+icon('triangle-alert',17)+'<div><b>'+['','Request content may include sensitive data','Response content may include sensitive data','Request and response content may include sensitive data'][current]+'</b><p>Wyrd redacts recognized secret fields. Sensitive information in free text can remain.</p><p>If the recording queue fills, calls continue. Gateway Overview shows how many recordings were dropped.</p></div></div>':'<div class="neutralP">'+icon('shield-check',17)+'<div><b>Metadata only</b><p>Wyrd skips request and response content for new calls. Previously recorded content is unchanged.</p></div></div>'
  const info='<div class="factsP"><div>'+icon('database',15)+'<span>Captured content counts toward stored usage.</span>'+btn('Usage '+icon('arrow-up-right',13),"preview(0)",'targetP')+'</div><div>'+icon('lock',15)+'<span>Reading content requires <code>gateway_payload:read</code>.</span>'+btn('Roles '+icon('arrow-up-right',13),"preview(1)",'targetP')+'</div></div>'
  return '<div class="captureP '+design+'">'+context+fields()+impact+info+'<div class="saveK"><span role="status">'+(message||(dirty?'Unsaved changes':'No changes'))+'</span>'+space+'<button class="btn" onclick="controlsStudy.discard(3)"'+disabled+'>Discard</button><button class="btn primary" onclick="controlsStudy.save(3)"'+disabled+'>Save capture</button></div></div>'
 }
 function preview(i){
  const d=$('#formK')
  d.innerHTML='<h2>Settings / '+(i?'Roles':'Usage')+'</h2><p>'+(i?'Manage permission to read captured content in Roles.':'Review stored ingress attributed to Gateway capture in Usage.')+'</p><form method="dialog" class="actionsK"><button class="btn">Back to Capture</button></form>'
  d.showModal()
 }
 function start(){pick(({metadata:0,request:1,response:2,both:3})[q.get('state')]??1)}
 return {body,header,summary,preview,start,pick,mode:i=>pick(i?current||1:0),toggle:i=>pick(current^i),reset:()=>{controlsStudy.reset();pick(0)}}
})()
