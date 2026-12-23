import {readFileSync,writeFileSync} from 'node:fs'
import {tokenize,languageOfPath} from '../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/highlight.ts'
import vm from 'node:vm'
const {reportData,firstSource}=vm.runInNewContext(readFileSync(new URL('data.js',import.meta.url),'utf8')+'\n;({reportData,firstSource})')
const styles={}
function capture(text,lang){
 for(const line of tokenize(text,lang))styles[line.map(t=>t.text).join('')]=line.map(t=>[t.text,t.role])
}
for(const [path,,,,,src,edit] of reportData) for(const line of [src,edit])capture(line,languageOfPath(path))
capture(firstSource.join('\n'),'python')
writeFileSync(new URL('tokens.js',import.meta.url),'const syntaxTokens='+JSON.stringify(styles)+'\n')
