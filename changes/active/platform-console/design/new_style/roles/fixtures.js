// Illustrative subset of the approved catalog contract for the offline design study.
const catalogR=[
 ['Cards & verification','shield-check',[
  ['cards:read','Read Card definitions','View registered versions and their configuration. Execution evidence is separate.','card'],
  ['executions:read','Read execution evidence','Inspect results, findings and retained evidence for the parent Card.','card'],
  ['verifier:run','Run Verifiers','Start a verification using the selected Verifier.','verifier'],
  ['verifier:approve','Approve verification','Decide pending approvals. Requires access to the parent.','verifier'],
  ['executions:write','Record finding feedback','Write your own assessment of a finding. Requires execution read access.','card']]],
 ['Gateway','waypoints',[
  ['gateway:invoke','Invoke models','Make calls through a Gateway deployment or model.','gateway'],
  ['gateway:read','Read Gateway settings','Inspect workspace routing and controls.','all'],
  ['gateway_payload:read','Read captured content','View captured request and response content.','all']]],
 ['Notifications','link-2',[
  ['destinations:read','Read destinations','Inspect notification destinations.','destination'],
  ['destinations:invoke','Send notifications','Use a configured destination without accessing its credentials.','destination'],
  ['destinations:write','Manage destinations','Configure routing and templates. Attaching a connection also requires use access.','destination'],
  ['connections:read','Read connection metadata','View redacted provider and connection details.','connection'],
  ['connections:use','Use a connection','Attach this shared connection to a destination.','connection'],
  ['connections:write','Manage connections','Rotate or disable a connection. Creation requires workspace scope.','connection']]],
 ['Registry','boxes',[
  ['cards:write','Write Cards','Author Card versions, bindings and inline activation rules.','card'],
  ['cards:delete','Delete Cards','Delete a Card within the assigned scope.','card'],
  ['artifacts:read','Read artifacts','Read artifact metadata and bytes.','card'],
  ['artifacts:write','Write artifacts','Store artifact data for a Card.','card']]],
 ['Bifrost','database',[
  ['bifrost_table:read','Read table metadata','Inspect table definitions in the workspace.','all'],
  ['bifrost_query:read','Query data','Query authorized tables and schemas.','bifrost'],
  ['bifrost_record:write','Append records','Ingest records into authorized tables.','bifrost']]],
 ['Administration','settings',[
  ['audit:read','Read audit history','Inspect administrative events in the workspace.','all'],
  ['users:write','Manage people','Administer workspace users and invitations.','all'],
  ['service_accounts:write','Manage service accounts','Administer service accounts and their credentials.','all']]]
]
const exampleR=['cards:read','executions:read','verifier:run','gateway:invoke']
const builtinsR=[
 ['admin','Administer the workspace',['*']],
 ['approver','Read Cards and decide Verifier approvals',['cards:read','verifier:approve']],
 ['analytics_reader','Read shared queries, charts and dashboards',['analytics:read']],
 ['analytics_editor','Read and save shared analytics',['analytics:read','analytics:write']],
 ['auditor','Read administrative audit history',['audit:read']]]
