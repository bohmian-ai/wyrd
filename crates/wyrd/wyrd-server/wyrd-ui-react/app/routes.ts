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
  ]),
] satisfies RouteConfig;
