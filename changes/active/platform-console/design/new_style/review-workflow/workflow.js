// Linked static design study. All navigation stays in the offline review fixture.
const baseReview=draw
page='execution';variant='c'
const flow=(()=>{
const steps=['pr','sweeps','critic','consensus','report','acceptable-review']
const titles=['Pull request extraction','Independent sweeps','Critic review','Consensus','Final report','Requirement judgment']
const kinds=['Extract','Agent × 8','Agent','Code','Code','Requirement']
const glyph=['git-pull-request','layers','bot','terminal','file-text','scale']
const files=demo.files, finding=demo.sweep.findings[0], group=demo.critic.groups[0]
const decision={primary:group.primary,supporting_sweeps:group.support.map(x=>x.sweep),accepted:true,reason:group.reason}
const analysis={summary:demo.critic.summary,coverage:demo.critic.coverage,findings:[finding],decisions:[decision]}
const report={format:'code_review',version:1,summary:analysis.summary,coverage:analysis.coverage,findings:[finding]}
const urls=['extract','sweeps','critic','consensus','render','judgment']
let node=1,file=2,item=0,mode='Changes',side='Patch',yaml='code-review.yaml',zoom=1,screen='overview',assessment='',note='',saved=false,sel=0,pan=0,access=true,generic=false
const esc=x=>String(x).replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;')
const b=(l,f,c='subBtn',tip='')=>action(l,'flow.'+f,c,tip)
const link=(text,to,c='textLink')=>'<a class="'+c+'" href="#'+to+'">'+text+'</a>'
const arrow=icon('arrow-right',14), ok=icon('circle-check',15), bad=icon('circle-x',15)
const tag=(text,c='')=>'<span class="pill '+c+'">'+text+'</span>'
const code=s=>'<code>'+esc(s)+'</code>'
const title=(i,t,two='')=>'<div class="wh">'+icon(i,16)+'<b>'+t+'</b>'+space+two+'</div>'
const facts=rows=>'<dl class="data">'+rows.map(([k,v])=>'<dt>'+k+'</dt><dd>'+v+'</dd>').join('')+'</dl>'
const language=path=>({py:'python',md:'markdown',toml:'toml',yaml:'yaml'})[path.split('.').pop()]||'text'
function styled(line,lang){
 const spans=roles[lang+'|'+line]||[]
 let text='',last=0
 for(const [start,length,role] of spans){
  text+=esc(line.slice(last,start))+'<span data-role="'+role+'">'+esc(line.slice(start,start+length))+'</span>'
  last=start+length
 }
 return text+esc(line.slice(last))
}
const snippet=(line,lang)=>'<code>'+styled(line,lang)+'</code>'
const raw=(label,o)=>'<details class="raw"><summary>'+icon('braces',14)+label+'</summary><pre>'+JSON.stringify(o,null,2).split('\n').map(l=>styled(l,'json')).join('\n')+'</pre></details>'
const sub=(arr,v,fn)=>'<div class="subtabs">'+arr.map((s,i)=>b(s,fn+'('+i+')',v===s?'current':'')).join('')+'</div>'
const excerpt=(text,start=1,highlight=[],lang="json")=>'<div class="lines">'+text.replace(/\n$/,'').split('\n').map((s,i)=>'<div class="'+(highlight.includes(i+start)?'marked':'')+'"><span>'+(start+i)+'</span><code>'+styled(s,lang==='yaml'&&/^ {12}/.test(s)&&yaml==='code-review.yaml'?'python':lang)+'</code></div>').join('')+'</div>'
const status=(failed=false)=>'<span class="rv '+(failed?'fail':'pass')+'">'+(failed?bad+'Failed':ok+'Completed')+'</span>'
const paths=['overview','extract','sweeps','critic','consensus','render','judgment','report','delivery','definition']
function route(){
 const [name,params]=location.hash.slice(1).split('?')
 const selection=new URLSearchParams(params)
 if(name==='extract'){mode=subViews[Number(selection.get('tab'))]||'Changes';file=selection.has('file')?Number(selection.get('file')):2;sel=Number(selection.get('span'));side=sides[Number(selection.get('side'))]||'Patch'}
 if(name==='sweeps')item=Number(selection.get('item'))
 generic=selection.has('value')
 screen=paths.includes(name)?name:'overview';if(name==='definition'&&selection.has('step')){node=Number(selection.get('step'));yaml='code-review.yaml'}
 if(urls.includes(screen))node=urls.indexOf(screen)
 render();if(name==='definition'&&selection.has('step'))$('.marked')?.scrollIntoView({block:'center'})
}
function top(){
 const tab=urls.includes(screen)?'graph':screen
 return '<div class="rTop">'+action(icon('panel-left',17),'fold()','sq','Toggle navigation')+link('Pull requests','overview')+right+'wyrd-example-py'+right+link('#1','overview')+right+'<b>code-review</b>'+code('v1.1.0')+space+tag('Fresh review')+'<span class="muted">Set</span>'+code('01JF…E8C2')+'</div>'+
 '<div class="rTitle"><div><h1>'+icon('git-pull-request',20)+'[wyrd-demo-fail] Review pull requests with the canonical eight-sweep pipeline</h1><div class="subline">bohmian-ai/wyrd-example-py<i>·</i>'+code('review-pipeline')+arrow+code('main')+'<i>·</i>'+icon('git-commit-horizontal',15)+code('c2af97c')+'<i>·</i>Execution '+code('01JF…024E')+'</div></div>'+space+'<div class="states"><strong>Review completed · 1 finding</strong>'+tag('▲ 1 high','high')+'</div></div>'+
 '<div class="topTabs">'+[['overview','Review set'],['graph','Execution graph'],['report','Report'],['delivery','GitHub delivery'],['definition','Verifier definition']].map(([k,n])=>link(n,k==='graph'?urls[node]:k,k===tab?'current':'')).join('')+'</div>'
}
function overview(){
 return '<div class="reviewOverview">'+title('git-pull-request','Review set',tag('1 Verifier'))+
 '<div class="ovMeta">'+facts([['Repository','wyrd-example-py'],['Policy',code('v1.0.0')+' · Example'],['Admission','Fresh review']])+facts([['Base',code('main · a0763ff')],['Head',code('review-pipeline · c2af97c')],['Review mode','Full · First review']])+'</div>'+
 '<div class="memberR">'+icon('shield-check',18)+'<b>code-review</b>'+code('v1.1.0')+tag('Queue only')+space+link('1 failed requirement','judgment')+link('Inspect execution '+arrow,'judgment','btn primary')+'</div>'+
 '<div class="ovGrid"><div>'+title('list-checks','Execution details',link('Open graph '+arrow,'sweeps'))+steps.map((s,i)=>link(icon(glyph[i],16)+'<b>'+s+'</b><small>'+kinds[i]+'</small>'+space+(i===5?status(true):status())+right,urls[i],'ovRow')).join('')+'</div>'+
 '<div>'+title('scale','Verification requirement',status(true))+'<div class="textPad"><h2>acceptable-review</h2><p>The review found critical or high issues.</p>'+link('Inspect judgment '+arrow,'judgment')+'</div>'+title('file-text','Code review report',tag('▲ 1 high','high'))+'<div class="textPad"><b>'+finding.title+'</b><p>'+report.summary+'</p>'+link('Open report '+arrow,'report')+'</div></div></div></div>'
}
function graph(def=false){
 const w=1120
 const coords=[18,197,376,555,734,913]
 const edge=(d,label,x,y)=>'<path d="'+d+'" marker-end="url(#tip)"/>'+(label?'<text x="'+x+'" y="'+y+'">'+label+'</text>':'')
 return '<div class="graphBar">'+icon('waypoints',17)+'<strong>'+(def?'Declared dependencies':'Execution graph')+'</strong><span class="muted">5 steps · 1 requirement</span>'+space+
 '<span class="legendR"><i></i>Depends on<i class="dashed"></i>Reads output</span>'+b(icon('minus',13),'zoom(-1)','tool','Zoom out')+b(Math.round(zoom*100)+'%','zoom(0)','tool','Reset zoom')+b(icon('plus',13),'zoom(1)','tool','Zoom in')+'</div>'+
 '<div class="graphView" tabindex="0"><div class="graphStage" style="width:'+zoom*100+'%;min-width:'+zoom*960+'px"><svg viewBox="0 0 '+w+' 212" preserveAspectRatio="none" aria-hidden="true"><defs><marker id="tip" orient="auto" markerWidth="6" markerHeight="6" refX="5" refY="3"><path d="M0 0L6 3L0 6Z" fill="var(--bar)"/></marker></defs><g class="edges">'+coords.slice(0,4).map(x=>edge('M'+(x+144)+' 106h33')).join('')+
 '<g class="dataEdge">'+edge('M878 106h33')+edge('M100 70V54Q100 46 108 46H440Q448 46 448 54V69','pr · changes · context',275,38)+edge('M60 70V24Q60 16 68 16H998Q1006 16 1006 24V69','pr',687,11)+edge('M269 142V171Q269 179 277 179H619Q627 179 627 171V143','sweep outputs',447,196)+'</g></g></svg>'+
 steps.map((s,i)=>'<button class="graphNode '+(i===node?'active ':'')+(i===5?'judge':'')+'" style="left:'+coords[i]/w*100+'%;width:'+(i===5?188:144)/w*100+'%" onclick="flow.node('+i+')" aria-pressed="'+(i===node)+'"><span>'+icon(glyph[i],15)+kinds[i]+space+(def?'':i===5?'<i class="fail">'+bad+'</i>':'<i class="pass">'+ok+'</i>')+'</span><b>'+s+'</b></button>').join('')+'</div></div>'
}
const toStep=i=>link(steps[i]+' '+arrow,urls[i])
function pane(name,body,extra=''){return '<div class="pane">'+title(glyph[node],name,extra)+body+'</div>'}
function pipeline(){
 const current=urls[node]
 const content=(generic||!access)&&node>0&&node<5?recorded():[extraction,sweeps,critic,consensus,renderer,judgment][node]()
 const strip='<div class="stepTitle">'+icon(glyph[node],18)+'<h2>'+titles[node]+'</h2>'+code(steps[node])+status(node===5)+space+(access&&node>0&&node<5?b(generic?'Example summary':'Recorded value','generic()','tool'):'')+(node?link(icon('arrow-left',14)+' '+steps[node-1],urls[node-1],'prev'):'')+(node<5?link(steps[node+1]+' '+arrow,urls[node+1],'next'):'')+'</div>'
 return (access?graph():'<div class="noGraph"><b>Definition unavailable</b> Recorded invocations and judgment '+steps.map((s,i)=>link(s,urls[i],i===node?'current':'')).join('')+'</div>')+strip+content
}
function recorded(){
 const value=[null,demo.sweep,demo.critic,analysis,report][node]
 const invocations=node===1?Array.from({length:8},(_,i)=>b('Item '+i+space+code('Attempt 1'),'item('+i+')','fileRow '+(item===i?'on':''))).join(''):''
 return '<div class="splitR"><div>'+title('clock','Recorded invocation')+facts([['Step',code(steps[node])],['Attempt','1'],['Status','Completed'],['Publications','None recorded']])+invocations+'</div><div>'+title('braces','Captured return value',code('steps.'+steps[node]+'.output'+(node===1?'['+item+']':'')))+excerpt(JSON.stringify(value,null,2))+'</div></div>'
}
const subViews=['Changes','Context','Omissions','Agent inputs']
const sides=['Patch','Before','After']
const spans=[['customers','scripts/experiments.py',31,48,210],['run_sweep','scripts/experiments.py',51,74,304],['eventually','test/test_experiments.py',25,31,82]]
function extraction(){
 const f=files[file],span=spans[sel]
 let inner=''
 if(mode==='Changes'){
 const list=files.map((x,i)=>b(icon('file-text',15)+'<span>'+x.path+'</span>'+space+'<small class="pass">+'+x.added+'</small>'+(x.removed?'<small class="fail">−'+x.removed+'</small>':''),'file('+i+')','fileRow '+(i===file?'on':''))).join('')
 const patch='<div class="patch">'+('@@'+f.patch).trimEnd().split('\n').map(x=>'<code class="'+(x.startsWith('+')?'added':x.startsWith('-')?'removed':x.startsWith('@@')?'hunk':'')+'">'+(x.startsWith('@@')?esc(x):esc(x[0]||'')+styled(x.slice(1),language(f.path)))+'</code>').join('')+'</div>'
 inner='<div class="splitR"><div>'+title('file-code','Active changes',tag('4 files'))+list+'<div class="textPad muted">Full PR and active changes share the same baseline for this first review.</div></div><div>'+title('file-text',f.path,sub(sides,side,'side'))+(side==='Patch'?patch:side==='Before'&&!f.before?'<p class="textPad">Added file. There is no earlier source.</p>':excerpt(side==='Before'?f.before:f.after,1,[],language(f.path)))+'</div></div>'
 }else if(mode==='Context'){
 inner='<div class="splitR"><div>'+title('layers','Selected spans',tag('Illustrative'))+spans.map(([n,p,a,z,t],i)=>b('<span><b>'+n+'</b><small>'+p.split('/')[1]+':'+a+'–'+z+'</small></span>'+space+code(t+' tok'),'span('+i+')','spanRow '+(sel===i?'on':''))).join('')+
 '<div class="meterR"><b>Context budget</b><div><i></i></div>596 of 1,024 tokens</div>'+facts([['Scope','Repository'],['Snapshot','Complete'],['Overlay','Complete']])+'</div><div>'+title('file-code',span[1]+':'+span[2]+'–'+span[3],code('c2af97c'))+excerpt(files.find(x=>x.path===span[1]).after.split('\n').slice(span[2]-1,span[3]).join('\n'),span[2],[],language(span[1]))+'</div></div>'
 }else if(mode==='Omissions'){
 inner='<div class="splitEven">'+pane('Omitted spans',facts([['Path',code('test/test_experiments.py')],['Range','Lines 34–118'],['Reason','Token limit']])+'<p class="textPad">A candidate span exceeded the remaining context allowance. Its changed file is still visible in Changes.</p>',tag('Illustrative'))+pane('Files not analyzed',facts([['README.md','Not eligible'],['pyproject.toml','Not eligible']])+'<p class="textPad">Extraction coverage and the report’s own coverage are separate records.</p>',tag('Illustrative'))+'</div>'
 }else inner='<div class="splitEven">'+pane('Inputs shared by both Agents',facts([['pr',code('steps.pr.output.pr')],['changes',code('steps.pr.output.changes')],['context',code('steps.pr.output.context')],['/inputs/pr.json',code('steps.pr.output')]]))+pane('Additional inputs',facts([['sweeps',code('sweep ← item_index')],['critic',code('sweeps ← steps.sweeps.output')],['Tool',code('fs.read')]])+'<p class="textPad">Both Agents can read the mounted JSON file. The workspace does not contain a repository checkout.</p>')+'</div>'
 return '<div class="metaR">'+tag('Full review')+'First review '+space+'Comparison base '+code('a0763ff')+arrow+code('c2af97c')+' · '+code('steps.pr.output')+'</div>'+sub(subViews,mode,'mode')+inner
}
function sweeps(){
 return '<div class="splitR"><div>'+title('layers','Invocations',tag('8 of 8'))+Array.from({length:8},(_,i)=>b(icon('bot',16)+'<b>Item '+i+'</b>'+space+'<small>Attempt 1</small><i class="pass">'+ok+'</i>','item('+i+')','fileRow '+(i===item?'on':''))).join('')+'</div><div>'+title('bot','code-reviewer',code('v1.1.0'))+'<div class="metaR">'+code('sweeps['+item+']')+' · Attempt 1 · '+code('gpt-4o')+space+link('Inspect shared inputs '+arrow,'extract?tab=3')+'</div>'+
 '<div class="textPad"><div class="eyebrow">'+tag('▲ High','high')+code('findings[0]')+space+'Coverage complete</div><h2>'+finding.title+'</h2><p>'+finding.explanation+'</p>'+
 '<div class="traceR">'+code('Item '+item)+arrow+code('Candidate 0')+arrow+toStep(2)+'</div></div>'+raw('Captured item output',demo.sweep)+raw('Declared input bindings',{sweep:'item_index',pr:'steps.pr.output.pr',changes:'steps.pr.output.changes',context:'steps.pr.output.context',workspace:{'/inputs/pr.json':'steps.pr.output'}})+'</div></div>'
}
const support=()=>'<div class="supports">'+group.support.map(x=>b(icon('layers',13)+'Item '+x.sweep,'toItem('+x.sweep+')','support')).join('')+'</div>'
function critic(){return '<div class="splitEven">'+pane('code-review-critic',facts([['Agent version',code('1.0.0')],['Model',code('gpt-4o')],['Inputs','PR, changes, context and eight sweep outputs'],['Mounted file',code('/inputs/pr.json')],['Coverage','Complete']])+raw('Captured critic output',demo.critic),tag('Agent'))+pane('Group 0', '<div class="textPad"><b>'+finding.title+'</b><p>'+group.reason+'</p><strong>Supporting items</strong>'+support()+'<div class="traceR">Primary '+code('sweeps[0].findings[0]')+'</div></div>',tag('Accepted','green'))+'</div>'}
function consensus(){return '<div class="splitEven">'+pane('consolidate', '<div class="textPad"><h2>Eight distinct sweeps support this group</h2><p>The authored function requires critic acceptance and at least three distinct sweeps. It keeps the primary finding.</p>'+support()+'</div>'+raw('Captured consensus output',analysis),tag('Code'))+pane('Decision 0',facts([['Primary',code('sweep 0 · index 0')],['Supporting sweeps',code('[0, 1, 2, 3, 4, 5, 6, 7]')],['Accepted','True'],['Reason',decision.reason]])+'<div class="textPad">'+link('Inspect the authored function '+arrow,'definition?step=3')+'</div>',tag('Accepted','green'))+'</div>'}
function renderer(){return '<div class="splitEven">'+pane('render','<div class="textPad"><h2>One retained report</h2><p>'+report.summary+'</p>'+link('Read report '+arrow,'report','btn primary')+'</div>'+raw('Final step output',report),tag('Code'))+pane('Report envelope',facts([['Format',code('code_review')],['Version','1'],['Coverage','Complete'],['Findings','1 high'],['Producer',code('steps.report.output')],['Consumed by',toStep(5)]]))+'</div>'}
function judgment(){return '<div class="splitEven">'+pane('acceptable-review','<div class="textPad"><h2>The review is complete with no critical or high findings</h2><p class="fail">'+bad+' The review found critical or high issues.</p>'+link('Inspect the high finding '+arrow,'report')+'</div>'+facts([['Check',code('judge')],['Scope','Whole Verifier'],['Inputs',code('steps.report.output')+' · '+code('steps.pr.output.pr')]]),tag('Failed','red'))+pane('Citations','<div class="textPad"><b>pull_request</b><p>These citations identify the source judged by the requirement.</p>'+['/pr/head/sha','/review/comparison_base'].map((p,i)=>link(code(p)+space+code(i?'a0763ff':'c2af97c')+arrow,'extract','citation')).join('')+'</div>')+'</div>'}
function feedback(){
 return '<div class="feedbackR"><h3>'+icon('message-square',15)+'Your feedback</h3><div class="question">Your assessment</div><div class="optionsR">'+['Correct','Incorrect','Not actionable'].map((s,i)=>b(icon(['check','x','minus'][i],14)+s,"rate('"+s+"')",'rating '+(s===assessment?'pickedR':''))).join('')+'</div><label for="note">Note <small>Optional</small></label><textarea id="note" placeholder="Explain your assessment…" oninput="flow.note(this)">'+esc(note)+'</textarea><div class="saveRow"><span id="saved">'+(saved?'Saved in mock':'')+'</span>'+space+'<button class="btn primary" '+(assessment?'':'disabled')+' onclick="flow.save()">Save feedback</button></div><div class="othersR"><b>Other assessments</b><p class="muted">No other assessments in this example.</p></div></div>'
}
function reportPage(){
 return '<div class="reportIntro"><b>1 finding</b><span class="separatorR"></span>'+code('steps.report.output')+space+link('Inspect producer '+arrow,'render')+'</div><div class="textPad summaryR">'+esc(report.summary)+'</div><div class="rBody"><div class="fNav"><h3>'+icon('list-checks',16)+'Findings</h3><div class="issue on"><span>'+tag('▲ High','high')+code('code-review.yaml:12–14')+'</span><b>'+finding.title+'</b></div><div class="textPad"><b>Report coverage</b><p>Complete</p>'+link('Judgment '+arrow,'judgment')+'</div></div><div class="rDetail"><div class="eyebrow">'+tag('▲ High','high')+'High confidence '+space+code(finding.id)+'</div><h2>'+finding.title+'</h2><p>'+finding.explanation+'</p>'+
 '<div class="codeBox"><div class="codeHead">'+icon('file-code',16)+code('review/code-review.yaml')+space+code('a0763ff')+'</div><div class="textPad">Location 12–14 · Evidence 11–16<p>This file is outside the four changed files. No validated excerpt is shown in this study.</p>'+link('Inspect extracted changes '+arrow,'extract')+'</div></div>'+
 '<div class="suggest"><h3>'+icon('file-code',15)+'Suggested replacement · Line 13</h3><p>'+finding.remediation.explanation+'</p><div class="codeBox"><div class="codeLine add"><span>+</span>'+snippet(finding.remediation.suggested_edit.replacement,'yaml')+'</div></div></div><p class="muted">The example’s consolidation function still requires eight sweeps. This scripted suggestion would break that contract.</p>'+raw('Report JSON',report)+'</div>'+feedback()+'</div>'
}
function delivery(){return '<div class="metaR">'+tag('Illustrative delivery')+'Local GitHub App · PR #1'+space+code('c2af97c')+'</div><div class="splitEven">'+pane('GitHub delivery',facts([['Status','Delivered'],['Check',code('wyrd/code-review')],['Conclusion','Failure'],['Review type',code('COMMENT')],['Execution verdict','Failed']]),tag('Example'))+pane('Finding placement','<div class="textPad"><h2>Check summary</h2><p>The scripted location is on the base commit, outside the head-side change. It cannot be posted inline on this diff.</p>'+link('Review the finding '+arrow,'report')+'</div>')+'</div>'}
function definition(){
 const names=Object.keys(demo.yaml)
 return graph(true)+'<div class="metaR">'+icon('shield-check',16)+'<b>code-review</b>'+code('v1.1.0')+tag('Queue only')+space+'Example source · Read only</div>'+
 '<div class="splitR"><div>'+title('file-text','Authoring files')+names.map((s,i)=>b(icon('file-code',15)+s,'yaml('+i+')','fileRow '+(s===yaml?'on':''))).join('')+
 '<div class="textPad"><b>Repository binding</b><p>'+snippet('runs_on: {kind: pull_request}','yaml')+'</p><p>Declared separately on the Repository. The Verifier defines the review steps and judgment.</p><a class="textLink" href="../verifiers/index.html?name=code-review&layout=c">View Verifier Card '+arrow+'</a></div></div><div>'+title('file-code','review/'+yaml,link('Inspect execution '+arrow,urls[node]))+excerpt(demo.yaml[yaml],1,yaml==='code-review.yaml'?[[9,10],[11,12,13],[19,20],[26,27],[73,74],[83,84]][node]:[],'yaml')+'</div></div>'
}
function render(){
 baseReview()
 document.querySelectorAll('nav .product').forEach(el=>el.classList.toggle('on',el.title==='Review'))
 $('aside').innerHTML=$('aside .org').outerHTML.replace('Northstar','dev')+'<a class="link active" href="#overview">'+icon('git-pull-request',15)+'Pull requests</a><a class="link" href="../repositories/index.html">'+icon('git-branch',15)+'Repositories</a><div class="separator"></div><h3>Pull request #1</h3>'+link(icon('git-commit-horizontal')+'c2af97c '+space+'Latest','overview','link')+'<h3>Execution</h3>'+steps.map((s,i)=>link(icon(glyph[i],15)+s+space+'<i class="'+(i===5?'fail':'pass')+'">'+(i===5?bad:ok)+'</i>',urls[i],'link '+(screen===urls[i]?'active':''))).join('')+'<div class="separator"></div>'+link(icon('file-text',15)+'Report','report','link')+link(icon('git-branch',15)+'GitHub delivery','delivery','link')
 $('#study').innerHTML='<b>dev:full · PR #1</b>'+space+'<span class="hint">Design fixture · Example runtime values</span>'+b(access?'Hide definition':'Restore definition','access()','choice')+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 $('main').className='reviewPage workflow'
 $('main').innerHTML=top()+'<div class="rScroll">'+(screen==='overview'?overview():screen==='report'?reportPage():screen==='delivery'?delivery():screen==='definition'?(access?definition():'<div class="textPad">Definition unavailable. '+link('Inspect recorded execution','sweeps')+'</div>'):pipeline())+'</div>'
 $('footer').innerHTML='<span class="pair">'+icon('eye',14)+' Design fixture</span><span>dev / wyrd-example-py</span>'+space+'<span>Scripted output · Illustrative runtime values</span>'
 const graphEl=$('.graphView')
 if(graphEl){graphEl.scrollLeft=pan;graphEl.onpointerdown=e=>{if(e.target.closest('button'))return;let x=e.clientX,orig=graphEl.scrollLeft;graphEl.setPointerCapture(e.pointerId);graphEl.onpointermove=z=>graphEl.scrollLeft=orig+x-z.clientX;graphEl.onlostpointercapture=()=>graphEl.onpointermove=null};graphEl.onscroll=()=>pan=graphEl.scrollLeft}
 $('#resize').onpointerdown=e=>{const el=e.currentTarget;el.setPointerCapture(e.pointerId);el.onpointermove=ev=>{widths.c=Math.max(190,Math.min(340,ev.clientX-56));syncWidth()};el.onlostpointercapture=()=>el.onpointermove=null}
}
function update(){
 const parts=new URLSearchParams()
 if(screen==='sweeps')parts.set('item',item)
 if(screen==='extract'){parts.set('tab',subViews.indexOf(mode));parts.set('file',file);parts.set('span',sel);parts.set('side',sides.indexOf(side))}
 if(generic)parts.set('value','1')
 const hash='#'+screen+(parts.size?'?'+parts:'')
 if(location.hash===hash)render();else location.hash=hash
}
function go(i){if(screen==='definition'){node=i;yaml='code-review.yaml';render();const cell=$('.marked');cell?.scrollIntoView({block:'center'});return}location.hash=urls[i]}
window.addEventListener('hashchange',route)
return {route,render,node:go,zoom:n=>{zoom=n?Math.max(.8,Math.min(1.8,zoom+n*.1)):1;render()},access:()=>{access=!access;render()},generic:()=>{generic=!generic;update()},file:i=>{file=i;update()},span:i=>{sel=i;update()},mode:i=>{mode=subViews[i];update()},side:i=>{side=sides[i];update()},item:i=>{item=i;update()},toItem:i=>{location.hash='sweeps?item='+i},yaml:i=>{yaml=Object.keys(demo.yaml)[i];render()},rate:s=>{assessment=s;saved=false;$('.feedbackR').outerHTML=feedback()},note:el=>{note=Array.from(el.value).slice(0,2000).join('');el.value=note;saved=false;$('#saved').textContent=''},save:()=>{saved=true;$('#saved').textContent='Saved in mock'}}
})()
draw=flow.render
document.addEventListener('keydown',e=>{if(e.target.tagName==='TEXTAREA')e.stopImmediatePropagation()},true)
flow.route()
