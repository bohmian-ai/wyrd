// Local design study. The only actions are navigation and copying text.
const onboardingShell=draw
variant='c';page='execution';
const onboarding=(()=>{
let layout='c'
const command='wyrd declare wyrd.toml'
const source=tomlLines.map(line=>line.map(t=>t.text).join('')).join('\n')
const button=(name,what,cls='')=>action(icon('copy',15)+name,"onboarding.copy('"+what+"',this)",'btn copyD '+cls)
const root='<code>wyrd.toml</code>',path='<code>./review/pr-review.yaml</code>'
const listing=tomlLines.map((line,i)=>'<div class="lineD '+(i===4?'pointD':'')+'"><span aria-hidden="true">'+(i+1)+'</span><code>'+line.map(t=>'<span class="'+t.role+'">'+t.text+'</span>').join('')+'</code></div>').join('')
const file=()=>'<section class="snippetD"><div class="fileD">'+icon('file-code',16)+'<b>wyrd.toml</b>'+space+button('Copy file','file','primary')+'</div><div class="sourceD" tabindex="0">'+listing+'</div></section>'
const shell=()=>'<div class="cliD">'+icon('terminal',17)+'<code><b>wyrd</b> declare <span class="string">wyrd.toml</span></code>'+space+button('Copy command','command')+'</div>'
const step=(i,title,info,body='')=>'<section class="stepD"><span class="numberD">'+i+'</span><div><h2>'+title+'</h2><p>'+info+'</p>'+body+'</div></section>'
const fileInfo='Save '+root+' at the root of your local checkout.'
const pathInfo='Replace '+path+' with the path to your Verifier definition, relative to '+root+'.'
const cliInfo='Run this command from the repository root.'
const after='Wyrd verifies the Git origin against the GitHub connection, registers the Repository Card and selects that version for new pull request reviews.'
const summary='<div class="summaryD"><div class="logoD">'+icon('git-branch',23)+'</div><div><h1>northstar <span>/</span> billing-worker</h1><p>github.com <i>·</i> Repository ID <code>836214761</code></p></div>'+space+'<div class="factsD"><span>'+icon('circle-check',15)+'GitHub access granted</span><span>'+icon('circle',14)+'No Repository Card</span></div></div>'
const tree='<div class="treeD"><strong>'+icon('folder',16)+'billing-worker</strong><div>'+icon('file-code',15)+'wyrd.toml</div><div>'+icon('folder',15)+'review</div><div class="nestedD">'+icon('file-code',15)+'pr-review.yaml</div></div>'
const hint='<section class="asideD"><h3>Example checkout</h3>'+tree+'<p>The highlighted path is an example. Supply your own Verifier file.</p></section>'
const next='<section class="asideD"><h3>After declaration</h3><p>'+after+'</p><a href="../repository-list/index.html">'+icon('git-branch',15)+'Back to repositories '+icon('arrow-right',14)+'</a></section>'
function content(){
 const c='<div class="splitD"><div>'+step(1,'Add wyrd.toml',fileInfo,file())+step(2,'Set the Verifier path',pathInfo)+step(3,'Declare the repository',cliInfo,shell())+'</div><div class="contextD">'+hint+next+'</div></div>'
 return summary+'<div class="scrollD">'+c+'</div>'
}
function render(){
 onboardingShell()
 document.querySelectorAll('nav .product').forEach(el=>el.classList.toggle('on',el.title==='Review'))
 $('#study').innerHTML='<b>Declare repository</b>'+space+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 $('aside').innerHTML=$('aside .org').outerHTML+'<a class="link" href="../pull-list/index.html">'+icon('git-pull-request',16)+'Pull requests</a><a class="link active" href="../repository-list/index.html">'+icon('git-branch',16)+'Repositories</a>'
 $('main').className='pullList declareD layoutD-'+layout
 $('main').innerHTML='<div class="barM">'+action(icon('panel-left',17),'fold()','sq','Toggle sidebar')+'<a href="../repository-list/index.html">Repositories</a>'+right+'<b>Declare repository</b>'+space+'<a class="btn externalD" aria-disabled="true" title="Fictional repository in this study">View on GitHub '+icon('arrow-up-right',15)+'</a></div>'+content()
 $('footer').innerHTML='<span class="pair">'+icon('eye',14)+' Example repository</span>Northstar / Review'+space+'<span id="announceD" role="status">Setup instructions</span>'
}
async function copy(what,el){
 const text=what==='file'?source:command
 try{
  await navigator.clipboard.writeText(text)
  const label=el.innerHTML
  el.disabled=true;el.innerHTML=icon('check',15)+'Copied'
  $('#announceD').textContent=what==='file'?'File contents copied':'Command copied'
  setTimeout(()=>{el.innerHTML=label;el.disabled=false},1500)
 }catch{
  const range=document.createRange()
  const snippet=what==='file'?$('.sourceD'):$('.cliD code')
  range.selectNodeContents(snippet)
  getSelection().removeAllRanges();getSelection().addRange(range)
  $('#announceD').textContent='Selection ready. Use your system copy shortcut.'
 }
}
return {render,copy,layout:l=>{layout=l;render()}}
})()
draw=onboarding.render;change=onboarding.layout;draw()
