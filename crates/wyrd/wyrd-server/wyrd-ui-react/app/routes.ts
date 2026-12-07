import { type RouteConfig, index, layout, route } from '@react-router/dev/routes';

export default [
  index('routes/index.tsx'),
  route('auth/*', 'routes/auth-proxy.tsx'),
  route('t/:tenantKey/login', 'routes/tenant-login.tsx'),
  route('t/:tenantKey/observe/span', 'routes/tenant-observe-span.tsx'),
  route('t/:tenantKey/verify/executions/:executionId/:operation/:approvalId?', 'routes/tenant-verify-execution-api.tsx'),
  layout('routes/tenant-layout.tsx', [
    route('t/:tenantKey', 'routes/tenant-home.tsx'),
    route('t/:tenantKey/observe', 'routes/tenant-observe.tsx'),
    route('t/:tenantKey/verify', 'routes/tenant-verify.tsx'),
    route('t/:tenantKey/verify/executions/:executionId', 'routes/tenant-verify-execution.tsx'),
    route('t/:tenantKey/query', 'routes/tenant-query.tsx'),
    // A resource route: the workbench posts run, save, tables and describe here, and only this action answers.
    route('t/:tenantKey/query/api/:operation', 'routes/tenant-query-api.tsx'),
    route('t/:tenantKey/repositories', 'routes/tenant-repositories.tsx'),
    route('t/:tenantKey/repositories/github/:repositoryId', 'routes/tenant-repositories-github.tsx'),
    route('t/:tenantKey/repositories/:name', 'routes/tenant-repository-detail.tsx'),
    // The pinned review reads beside the history at the pull request's own URL, so it is the index child.
    route('t/:tenantKey/repositories/:name/pulls/:number', 'routes/tenant-repository-pr.tsx', [index('routes/tenant-repository-pr-review.tsx')]),
  ]),
] satisfies RouteConfig;
