// Prepare the offline design fixture using the UI's shared grammar and token roles.
import { readFileSync, writeFileSync } from 'node:fs'
import { tokenize, languageOfPath } from '../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/highlight.ts'
const src=readFileSync(new URL('fixture.js',import.meta.url),'utf8')
const demo=JSON.parse(src.slice(src.indexOf('const demo=')+11))
const styles={}
function capture(text,lang){
 if(!text)return
 for(const line of tokenize(text,lang)){
  let pos=0
  const list=[]
  for(const {role,text} of line){
   if(role)list.push([pos,text.length,role])
   pos+=text.length
  }
  if(list.length)styles[lang+'|'+line.map(t=>t.text).join('')]=list
 }
}
for(const f of demo.files)for(const source of [f.before,f.after])capture(source,languageOfPath(f.path))
for(const source of Object.values(demo.yaml)){
 capture(source,'yaml')
 for(const m of source.matchAll(/inline: \|\n((?: {12}[^\n]*\n|\n)+)/g))capture(m[1],'python')
}
capture(demo.sweep.findings[0].remediation.suggested_edit.replacement,'yaml')
capture('runs_on: {kind: pull_request}','yaml')
const g=demo.critic.groups[0]
const report={format:'code_review',version:1,summary:demo.sweep.summary,coverage:demo.sweep.coverage,findings:demo.sweep.findings}
const analysis={...demo.sweep,decisions:[{primary:g.primary,supporting_sweeps:g.support.map(x=>x.sweep),accepted:true,reason:g.reason}]}
for(const obj of [demo.sweep,demo.critic,analysis,report,{sweep:'item_index',pr:'steps.pr.output.pr',changes:'steps.pr.output.changes',context:'steps.pr.output.context',workspace:{'/inputs/pr.json':'steps.pr.output'}}])capture(JSON.stringify(obj,null,2),'json')
writeFileSync(new URL('tokens.js',import.meta.url),'// Offline token ranges from highlight.mjs\nconst roles='+JSON.stringify(styles)+'\n')
