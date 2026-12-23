// Offline Repository study using the shared Card frame.
window.verifierStudy=(()=>{
 const versions=['1.0.0','0.9.0'],names=['support-api']
 const policies=[
  ['code-review','1.1.0','#api-reviews','Slack','Override','Check the review findings for {{subject_ref}}.'],
  ['api-compatibility','2.0.1','api-on-call','PagerDuty','Default','{{verifier_ref}} failed on {{subject_ref}}'],
  ['test-coverage','1.3.0']
 ]
 const records=[
  [482,'e2a49fc',0,1,'Failed','14:32:18'],
  [482,'e2a49fc',0,0,'Passed','14:32:04'],
  [482,'e2a49fc',0,2,'Passed','14:31:42'],
  [481,'7be402a',0,0,'Passed','13:50:22'],
  [481,'7be402a',0,1,'Passed','13:50:19'],
  [481,'7be402a',0,2,'Passed','13:49:54'],
  [479,'a8591d4',1,0,'Passed','11:12:36'],
  [479,'a8591d4',1,1,'Failed','11:12:07']
 ]
 let opened=[],inspect=-1,version=0,layout='c',query=''
 const controls=(l,b)=>'<b>Repository</b>'+space+b('Selected',"switchTo(0)",'choice')+b('Earlier version',"switchTo(1)",'choice')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const go=(label,tab)=>'<button class="rJump" onclick="detailStudy.tab(\''+tab+'\')">'+label+icon('arrow-up-right',14)+'</button>'
 const heading=(glyph,name,extra='',end='')=>'<div class="rHeading">'+icon(glyph,17)+'<h2>'+name+'</h2>'+extra+space+end+'</div>'
 function identity(){
  return '<div class="rIdentity"><div class="rMark">'+icon('git-branch',24)+'</div><div><strong>northstar / support-api</strong><div class="rMeta">github.com <i>·</i> Repository ID <code>836214729</code></div></div>'+space+
   '<div class="rSelection"><div>'+icon(version?'history':'circle-check',15)+(version?'Unselected policy':'Selected policy')+' <code>v'+versions[version]+'</code></div><small>'+(version?'New reviews use v1.0.0':'Used for new pull request reviews')+'</small></div></div>'
 }
 const defs=()=>policies.slice(0,version?2:3)
 function expansion([name,v,target,provider,source,msg]){
  return '<div class="explainer"><div class="timing"><b>'+icon('zap',15)+' Activation</b><strong>Pull request</strong><span>Open, non-draft pull requests</span></div><div class="notify"><b>'+icon('bell',15)+' On failure</b>'+
    (target?'<div class="target"><div class="line1">'+icon(provider==='Slack'?'hash':'bell',15)+'<strong>'+target+'</strong><small>'+provider+'</small><em class="'+source+'">'+source+'</em></div><div class="message">'+msg.replace(/{{[^}]+}}/g,'<code>$&</code>')+'</div></div>':'<span class="muted">No destinations configured</span>')+'</div></div>'
 }
 function policy(full){
  return '<div class="rPolicy bindings">'+heading('shield-check','Review policy','<span class="rCount">'+defs().length+' bindings</span>',full?'':go('View policy','Policy'))+
    '<div class="bindHead"><span>Verifier</span><span>Version</span><span>Activation</span><span>On failure</span></div>'+defs().map((p,i)=>{
    const show=opened.includes(i)
    return '<button class="bindLine" aria-expanded="'+show+'" onclick="verifierStudy.expand('+i+')"><span>'+(show?down:right)+p[0]+'</span><code>v'+p[1]+'</code><span>'+icon('git-pull-request',14)+'Pull request</span><span>'+(p[2]?icon('bell',14)+p[2]:'—')+'</span></button>'+(show?expansion(p):'')
   }).join('')+'</div>'
 }
 function reviews(full){
  const matches=records.map((r,i)=>({r,i})).filter(({r})=>('#'+r[0]+' '+r[1]+' '+policies[r[3]][0]).includes(query.trim().toLowerCase()))
  return '<div class="rReviews">'+heading('history','Review executions','<span class="rScope">All policy versions · Last 24 hours</span>',full?'':go('View all','Reviews'))+
   (full?'<label class="rSearch">'+icon('search',15)+'<input aria-label="Filter displayed executions" placeholder="Filter by PR, commit or Verifier…" oninput="verifierStudy.filter(this)" /></label>':'')+
   '<div id="rRows">'+reviewRows(full?matches:matches.slice(0,4))+'</div></div>'
 }
 function reviewRows(rows){
  return '<div class="rLine rCols"><span>Pull request</span><span>Head</span><span>Policy</span><span>Verifier</span><span>Verdict</span><span>Recorded · UTC</span></div>'+
   (rows.map(({r:[pr,sha,v,k,result,time],i})=>'<button class="rLine" aria-expanded="'+(inspect===i)+'" onclick="verifierStudy.inspect('+i+')"><span>'+icon('git-pull-request',15)+'#'+pr+'</span><code>'+sha+'</code><code>v'+versions[v]+'</code><span>'+policies[k][0]+'</span><span class="'+result+'">'+icon(result==='Failed'?'circle-x':'circle-check',14)+result+'</span><span>'+time+(inspect===i?down:right)+'</span></button>'+
    (i===inspect?'<div class="rPin"><span>Review set <code>…'+sha+'19c</code></span><span>Policy <code>support-api@'+versions[v]+'</code></span><span>Verifier <code>'+policies[k][0]+'@'+policies[k][1]+'</code></span><span>Status <strong>Completed</strong></span></div>':'')).join('')||'<div class="bindEmpty">No matching executions</div>')
 }
 function body({view,layout:l}){
   window.verifierStudy.tabs=((['Overview','Policy','Reviews']))
   if(!window.verifierStudy.tabs.includes(view.tab))view.tab='Overview'
   version=view.v;layout=l;query='';inspect=-1;opened=view.tab==='Policy'?defs().map((_,i)=>i):[version?1:0]
   const fullPolicy=view.tab==='Policy',fullHistory=view.tab==='Reviews'
   let content
   if(fullHistory)content=reviews(true)
   else if(fullPolicy)content=policy(true)
   else content=policy(false)+reviews(false)
   return '<div class="repo">'+identity()+content+'</div>'
 }
 function focus(selector){document.querySelector(selector)?.focus({preventScroll:true})}
 return {names,versions,indices:[[12,2]],kinds:['Repository'],glyph:'git-branch',tabs:['Overview','Policy','Reviews'],controls,body,
  expand(i){opened=opened.includes(i)?opened.filter(k=>k!==i):$('.cardTabs .current').textContent==='Policy'?[...opened,i]:[i];$('.rPolicy').outerHTML=policy($('.cardTabs .current').textContent==='Policy');document.querySelectorAll('.bindLine')[i].focus({preventScroll:true})},
  inspect(i){inspect=inspect===i?-1:i;const full=!!$('.rSearch');$('#rRows').innerHTML=new DOMParser().parseFromString(reviews(full),'text/html').querySelector('#rRows').innerHTML;focus('.rLine[aria-expanded=true]')},
  filter(el){query=el.value;inspect=-1;$('#rRows').innerHTML=new DOMParser().parseFromString(reviews(true),'text/html').querySelector('#rRows').innerHTML}
 }
})()
