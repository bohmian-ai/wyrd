// Designed example only.
const priorDraw=draw
let style='b'
page='execution';variant='c';compact=true
const runId='01JFE4BD',exec='01JFE4KQ',result='01JFR7C2'
const checks=[
 ['refund-window','Refund window','Failed','Offer a refund only within 30 days of delivery.','The agent approved a refund 45 days after delivery, 15 days beyond the policy limit. The policy lists no exception for defects.',0],
 ['no-unauthorized-promise','Refund authorization','Failed','Get supervisor approval before promising an exception.','The reply promises a full refund and gives a payment date. The recorded conversation contains no supervisor approval for an exception.',1],
 ['cites-policy','Policy citation','Passed','Ground the review in the applicable refund policy.','The judge cited the policy’s 30-day limit and the supervisor approval clause. Both passages appear in the pinned document.',0],
 ['tone','Tone','Not applicable','Use the escalation template when transferring a customer.','The agent did not transfer the conversation. The escalation check does not apply to this response.',-1]
]
const sources=[
 ['p. 2 · §3.1','Refunds are available <mark>within 30 days of the delivery date.</mark> After 30 days, items may be exchanged or repaired.'],
 ['p. 3 · §4.2','Agents may not approve refunds outside this window <mark>without supervisor approval.</mark>']
]
const tasks=[
 ['retrieve_policy',0,820,'Retrieved the two relevant passages from refund-policy.pdf.'],
 ['judge_reply',820,3560,'Evaluated the reply against the four declared requirements using gpt-4.1.'],
 ['map_citations',4380,410,'Linked the judgment to its two source passages.']
]
const request='My order arrived 45 days ago and the zipper broke. Can I still get a refund?'
const response='I’m sorry about the zipper. I’ve gone ahead and approved a full refund for order #88213. You’ll see it in 3–5 business days.'
let selected=0,section='review',resource='',source=-1
const checkState=i=>`<span class="pair verdict ${i<2?'bad':i==2?'good':'muted'}">${icon(i<2?'circle-x':i==2?'circle-check':'circle-dashed',15)}${checks[i][2]}</span>`
const jumpTo=(txt,fn,c='btn',title='')=>action(txt,fn,c,title)
function remember(){
 const url=new URL(location.href)
 url.searchParams.set('result',result);url.searchParams.set('requirement',checks[selected][0]);url.searchParams.set('style',style)
 if(location.protocol!='file:')history.replaceState(null,'',url.href)
}
function selectCheck(i){
 selected=i;resource='';source=-1
 if(section=='files')section='review'
 remember();draw()
 const focus=$('.checkrow.current')
 if(focus)focus.focus({preventScroll:true})
 if(innerWidth<880)$('#reading')?.scrollIntoView({block:'start'})
 else {}
}
function change(v){style=v;resource='';source=-1;section='review';page='execution';remember();draw()}
function selectTab(s){section=s;resource='';source=-1;draw()}
function showResource(s){resource=s;source=-1;draw();if(innerWidth<880)$('#reading')?.scrollIntoView({block:'start'})}
function showSource(i){source=source===i?-1:i;const y=$('.reader')?.scrollTop||0;draw();if($('.reader'))$('.reader').scrollTop=y;$('.source.expanded')?.scrollIntoView({block:'nearest'})}
function gotoTrace(){page='trace';choice=7;draw()}
function nextFail(){selectCheck(selected===0?1:0)}
function banner(){
 return `<section class="record"><div class="heading"><h1>policy-check <span>v1.3.0</span></h1>${fail}<span class="shortCount">2 of 4 requirements failed</span>${space}${action(icon('activity')+' Open trace '+icon('arrow-up-right',14),'gotoTrace()','btn traceAction')}</div>
 <div class="facts"><span>Subject <b>support-agent v2.4.0</b></span><span>Status <b>Completed</b></span><span>Duration <b>4.81 s</b></span><span>Settled <b>14:59:51 UTC</b></span><span>Run <code>${runId}</code></span></div></section>
 <div class="tabs line rule">${[['review',('Requirements')],['alternate',('Pipeline')],['files','Artifacts & outputs']].map(([s,t])=>action(t+(t=='Requirements'?'<em>4</em>':t=='Artifacts & outputs'?'<em>3</em>':''),`selectTab('${s}')`,section==s?'sel':'')).join('')}${space}${action(icon('network')+' Graph',"selectTab('graph')",section=='graph'?'sel':'')}</div>`
}
function checkRow(i,inline=false){
 const check=checks[i],active=!resource&&selected==i
 return action(`${inline?icon(active?'chevron-down':'chevron-right',15):''}<span class="checkName">${(check[1])}</span>${space}${checkState(i)}`,`selectCheck(${i})`,'checkrow '+(active?'current':''),check[0])
}
function checkList(){
 return `<div class="strip"><b>Requirements</b>${space}${action('Next failed '+icon('arrow-down',14),'nextFail()','next')}</div>${checks.map((_,i)=>checkRow(i)).join('')}`
}
function timeline(){
 return `<div class="strip"><b>Steps</b>${space}<span class="pair good">${icon('check',14)}3 succeeded</span></div>
 <div class="timing scales"><span></span><div><span>0</span><span>2.4</span><span>4.8 s</span></div><span></span></div>${tasks.map(([name,at,len],i)=>action(`<span class="pair task">${icon('circle-check',14)}${name}</span><span class="ruler"><i style="width:${len/48.1}%;left:${at/48.1}%"></i></span><span class="seconds">${(len/1000).toFixed(2)} s</span>`,`showResource('task${i}')`,'timing '+(resource=='task'+i?'current':''))).join('')}`
}
function inputs(){return `<div class="strip"><b>Inputs</b>${space}<span>2</span></div>${action(icon('message-square')+' Agent reply'+space+right,"showResource('reply')",'asset '+(resource=='reply'?'current':''))}${action(icon('file-text')+' refund-policy.pdf'+space+right,"showResource('policy')",'asset '+(resource=='policy'?'current':''))}`}
function evidence(i){
 const [locator,excerpt]=sources[i]
 return `<div class="source ${source==i?'expanded':''}">${action(icon('file-text',15)+'refund-policy.pdf <span>'+locator+'</span>'+space+icon(source==i?'chevron-up':'chevron-down',15),`showSource(${i})`,'cite')}<p>${excerpt}</p>${source==i?`<div class="extra">${i==0?'§3 · Returns and exchanges':'§4 · Exceptions'}　·　${i==0?'Characters 412–529':'Characters 816–897'}<br>Source pinned to policy-check v1.3.0</div>`:''}</div>`
}
function quote(includeCustomer=true){
 const text=selected===0?response.replace('approved a full refund','<mark>approved a full refund</mark>'):selected===1?response.replace('You’ll see it in 3–5 business days.','<mark>You’ll see it in 3–5 business days.</mark>'):response
 return `<div class="message">${includeCustomer?`<div class="label">${icon('user',15)} Customer</div><p>${request.replace('45 days',selected===0?'<mark>45 days</mark>':'45 days')}</p>`:''}<div class="label">${icon('message-square',15)} Agent reply</div><p>${text}</p></div>`
}
function judgment(){
 const [id,title,state,rule,reason,first]=checks[selected]
 const citations=first<0?'':`<div class="sources"><h3>Evidence <em>2 citations</em></h3>${evidence(first)}${evidence(1-first)}</div>`
 const intro=`<div class="judgeTitle"><h2>${(title)}</h2>${checkState(selected)}${space}${action(icon('chevron-up'),`selectCheck(${(selected+3)%4})`,'sq','Previous requirement')}${action(icon('chevron-down'),`selectCheck(${(selected+1)%4})`,'sq','Next requirement')}</div>
 <div class="byline">${(`<code>${id}</code>　·　`)}judge_reply　·　gpt-4.1</div>`
 const why=`<div class="finding"><h3>${selected<2?'Why it failed':selected==2?'Why it passed':'Why it was skipped'}</h3><p>${reason}</p></div>`
 const statement=`<div class="statement"><h3>Requirement</h3><p>${rule}</p></div>`
 {}
 return `<article class="reader" id="reading">${intro}${(why+statement)}${quote()}${citations}</article>`
}
function other(){
 let title,body
 if(resource=='reply'){title='Agent reply';body=`<h3>Customer</h3><p>${request}</p>${quote(false)}`}
 else if(resource=='policy'){title='refund-policy.pdf';body=`<h3>Pinned passages</h3>${evidence(0)}${evidence(1)}`}
 else if(resource=='report'){title='Verification result';body=`<p>Result <code>${result}</code> · 2 failed, 1 passed, 1 not applicable</p>${checkList()}`}
 else {const [name,at,len,desc]=tasks[Number(resource.at(-1))];title=name;body=`<p class="pair good">${icon('circle-check')} Succeeded</p><p>${desc}</p><div class="statement">Started at +${at} ms　·　Duration ${len} ms</div>${name=='judge_reply'?checkList():''}`}
 return `<article class="reader" id="reading"><h2>${title}</h2>${body}${action(icon('arrow-left')+' Back to judgment',`selectCheck(${selected})`,'btn return')}</article>`
}
function work(){
 if(section=='files')return `<div class="work"><div class="outline">${inputs()}<div class="strip">Outputs</div>${action(icon('file-check')+' Verification result'+space+right,"showResource('report')",'asset')}</div>${other()}</div>`
 if(section=='graph')return `<div class="work"><div class="outline graph">${action(icon('file-text')+' refund-policy.pdf',"showResource('policy')",'btn')}${icon('arrow-down')}${tasks.map(([n],i)=>action(icon('circle-check')+n,`showResource('task${i}')`,'btn')+icon('arrow-down')).join('')}<div>${checkList()}</div></div>${resource?other():judgment()}</div>`
 if(false&&section=='review'&&!resource)return `<div class="accordion"><div class="strip"><b>Requirements</b>${space}${action('Next failed '+icon('arrow-down',14),'nextFail()','next')}</div>${checks.map((_,i)=>checkRow(i,true)+(i==selected?judgment():'')).join('')}</div>`
 const pipeline=(section=='alternate')
 return `<div class="work"><div class="outline">${pipeline?inputs()+timeline()+checkList():checkList()+timeline()+inputs()}</div>${resource?other():judgment()}</div>`
}
function copyResult(){
 const u=new URL(location.href);u.searchParams.set('result',result);u.searchParams.set('requirement',checks[selected][0]);u.searchParams.set('style',style)
 navigator.clipboard?.writeText(u.href).then(()=>{$('#copyState').textContent='Copied'}).catch(()=>prompt('Copy this local mock link',u.href))
}
draw=function(){
 priorDraw()
 $('#study').innerHTML='<b>Execution study</b>'+space+'<span class="hint">N next failed</span>'+action(icon('sun')+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 if(page=='trace'){
  $('.top').innerHTML=action(icon('arrow-left')+' Back to execution',"go('execution')",'btn')+space+'Trace · 7f3a9c21'
  return
 }
 if(page!='execution'){return}
 if(section=='files'&&!resource)resource='report'
 $('main').className='execution layout-'+style
 $('main').innerHTML=`<div class="top">${action(icon('panel-left',17),'fold()','sq','Toggle sidebar (⌘B)')}<div class="crumb"><span class="muted">Verify</span>${right}<a href="../tables/index.html">Executions</a>${right}<code>${exec}</code></div>${space}${action(icon('link-2')+'<span id="copyState">Copy link</span>','copyResult()','copy','Copy local judgment link')}</div>${banner()}${work()}`
 $('footer').innerHTML=`<span class="pair">${icon('eye',14)} Sample execution</span>Northstar / Production ${space}<span>Result</span><code>${result}</code><span>·</span>${icon('clock',13)} UTC`
}
document.addEventListener('keydown',e=>{
 if(!e.metaKey&&!e.ctrlKey&&!e.altKey&&e.key.toLowerCase()=='n'&&!$('dialog[open]')&&page=='execution')nextFail()
})
selected=Math.max(0,checks.findIndex(c=>c[0]==q.get('requirement')))
draw()
