import {writeFileSync} from 'node:fs'
import {tokenize} from '../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/highlight.ts'
const template = `# wyrd.toml at the repository root. provider, host and repository_id
# are inferred from origin and verified by the server.
[repository.verified_by]
verifier = [
  "./review/pr-review.yaml",
]
runs_on = { kind = "pull_request" }`
writeFileSync(new URL('tokens.js',import.meta.url),'const tomlLines='+JSON.stringify(tokenize(template,'toml'))+'\n')
