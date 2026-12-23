// Reuse the Registry fixture, policy, execution rows, version chooser and Card tabs.

;(()=>{
const card=window.verifierStudy,base=card.body
card.body=ctx=>{
 const {view,layout}=ctx
 const sample=document.createElement('div')
 sample.innerHTML=base({...ctx,layout:('c')})
 const root=sample.firstElementChild
 const policy=root.querySelector('.rPolicy'),reviews=root.querySelector('.rReviews')
 const overview=view.tab==='Overview'
 const sidebar=$('aside')
 sidebar.innerHTML=sidebar.querySelector('.org').outerHTML+'<a class="link" href="../pull-list/index.html">'+icon('git-pull-request',16)+'Pull requests</a><a class="link active" href="../repository-list/index.html">'+icon('git-branch',16)+'Repositories</a>'
 document.querySelectorAll('nav .product').forEach(el=>el.classList.toggle('on',el.title==='Review'))
 if(overview&&false)sample.querySelector('.rRoute').remove()
 if(overview&&true)root.insertBefore(reviews,policy)
 if(overview&&true)sample.querySelector('.rMeta').insertAdjacentHTML('beforeend','<i>·</i><span class="repoAccess">'+icon('check',14)+' GitHub access granted</span>')
 const scope=sample.querySelector('.rScope')
 if(scope)scope.textContent='All policy versions · Last 30 days'
 const more=sample.querySelector('.rReviews .rJump')
 if(more)more.innerHTML='View activity '+icon('arrow-up-right',14)
 queueMicrotask(()=>{
  const link=$('.toCards')
  link.href='../repository-list/index.html'+(dark?'?dark':'')
  link.textContent='Repositories'
  $('#detailMsg').textContent='Northstar / Review'
  if(overview){
   const previous=document.activeElement
   card.expand(view.v?1:0)
   $('.bindLine:focus')?.blur()
   previous?.focus({preventScroll:true})
   if(q.has('expanded')){card.inspect(0); document.activeElement.blur()}
  }
  if(!$(".rPin a"))decorate()
 })
 return sample.innerHTML
}
function decorate(){
 document.querySelectorAll('.rPin').forEach(pin=>{
  const pr=pin.previousElementSibling.firstElementChild.textContent.trim()
  const key={'#482':'E8C2','#481':'A942','#479':'D206'}[pr]
  pin.querySelector('code').textContent='…'+key
  if(pr==='#482')pin.insertAdjacentHTML('beforeend','<a href="../review-navigation/index.html?layout=c&set=E8C2'+(dark?'&dark':'')+'">Open PR review '+icon('arrow-up-right',14)+'</a>')
 })
}
const expand=card.expand
card.expand=i=>{
 expand(i)
 const label=$('.rPolicy h2')
 if(label)label.textContent='Review policy · '+$('.versionBtn').textContent.trim()
}
const inspect=card.inspect
card.inspect=i=>{inspect(i);decorate()}
})()
