// The shell and all sample rows come from the approved Settings navigation study.
window.overviewStudy=(()=>{
 let style='c',quiet=q.has('quiet')
 function toolbar(restricted){
  $('#study').innerHTML='<b>Workspace overview</b>'+space+action(quiet?'Show issues':'No issues','overviewStudy.toggle()','choice')+action(restricted?'Restore reads':'Restricted view','settingsStudy.restrict()','choice')+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 }
 function content({link,access,security,usageRows,expiry,github,gateway,deployments,rows,section,unavailable,restricted}){
  const issues=[['user','1 invitation was not delivered','People',2],['server','eval-judge is refusing calls','Deployments','gateway-deployments'],['clock','code-review is cooling down','Deployments','gateway-deployments']]
  const attention='<div class="attentionS">'+section(quiet?'circle-check':'triangle-alert','Needs attention',quiet?'<p class="emptyS">No issues found in the available sections.</p>':issues.map(([ic,reason,target,id])=>link(icon(ic,15)+'<span>'+reason+'</span>'+space+'<small>'+target+'</small>'+right,id,'rowS')).join(''))+'</div>'
  const people=section('network','Access',rows(access.map(([k,v,d])=>[k,quiet&&k==='Invitations'?'3 pending · 0 not delivered':v,d])))
  const signIn=section('shield-check','Security',rows(security))
  const connections=section('link-2','Integrations',restricted?unavailable('GitHub status unavailable','circle-alert'):rows(github))
  const policies=section('clock','Data expiration',rows(expiry),'First page')
  const storage=section('activity','Usage',usageRows(),'UTC calendar month')
  const states=deployments.map(([k,v,d])=>[k,quiet?'Admitting calls':v,d])
  const numbers='<div class="totalsW">'+gateway.map(([k,v,d])=>link('<small>'+k+'</small><strong>'+v+'</strong>',d,'figureW')).join('')+'</div>'
  const deploymentList='<div class="titlesS">Deployments · First page</div><div class="deployW">'+rows(states)+'</div>'
  const calls=section('waypoints','LLM Gateway',((numbers))+deploymentList,'Last 7 days')
  const sections='<div class="gridW"><div>'+people+signIn+connections+'</div><div>'+storage+policies+'</div></div>'+calls
  return '<div class="overviewW choice-'+style+'">'+attention+sections+'</div>'
 }
 return {toolbar,content,toggle:()=>{quiet=!quiet;settingsStudy.go(1)}}
})()
