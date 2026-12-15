import { type RouteConfig, index, layout, route } from '@react-router/dev/routes';

export default [
  index('routes/index.tsx'),
  route('auth/*', 'routes/auth-proxy.tsx'),
  // Signed-out pages: workspace creation, discovery by email, and a tenant's sign-in, invitation, reset and contact proof.
  route('signup', 'routes/signup.tsx'),
  route('signup/verify', 'routes/signup-verify.tsx'),
  route('signup/workspace', 'routes/signup-workspace.tsx'),
  route('workspaces', 'routes/workspaces.tsx'),
  route('workspaces/verify', 'routes/workspaces-verify.tsx'),
  // The platform admin console: its sign-in, the resource routes its pages post to, and the signed-in shell.
  route('platform', 'routes/platform-login.tsx'),
  route('platform/ui/callback', 'routes/platform-callback.tsx'),
  route('platform/ui/logout', 'routes/platform-logout.tsx'),
  route('platform/ui/reauth', 'routes/platform-reauth.tsx'),
  route('platform/ui/reauth/sso', 'routes/platform-reauth-sso.tsx'),
  route('platform/ui', 'routes/platform-layout.tsx', [
    index('routes/platform-overview.tsx'),
    route('workspaces', 'routes/platform-workspaces.tsx'),
    route('admins', 'routes/platform-admins.tsx'),
    route('providers', 'routes/platform-providers.tsx'),
    route('mail', 'routes/platform-mail.tsx'),
    route('secrets', 'routes/platform-secrets.tsx'),
    route('performance', 'routes/platform-performance.tsx'),
    route('traces/:traceId', 'routes/platform-trace-detail.tsx'),
  ]),
  route('t/:tenantKey/login', 'routes/tenant-login.tsx'),
  route('t/:tenantKey/login/api-key', 'routes/tenant-login-api-key.tsx'),
  route('t/:tenantKey/signup', 'routes/tenant-signup.tsx'),
  route('t/:tenantKey/reset', 'routes/tenant-reset.tsx'),
  route('t/:tenantKey/contact/verify', 'routes/tenant-contact-verify.tsx'),
  route('t/:tenantKey/observe/span', 'routes/tenant-observe-span.tsx'),
  route('t/:tenantKey/verify/executions/:executionId/:operation/:approvalId?', 'routes/tenant-verify-execution-api.tsx'),
  layout('routes/tenant-layout.tsx', [
    route('t/:tenantKey', 'routes/tenant-home.tsx'),
    route('t/:tenantKey/observe', 'routes/tenant-observe.tsx'),
    route('t/:tenantKey/observe/overview', 'routes/tenant-observe-overview.tsx'),
    route('t/:tenantKey/observe/dashboards', 'routes/tenant-observe-dashboards.tsx'),
    route('t/:tenantKey/observe/dashboards/:id', 'routes/tenant-observe-dashboard-detail.tsx'),
    route('t/:tenantKey/observe/traces/:traceId', 'routes/tenant-observe-trace.tsx'),
    route('t/:tenantKey/rum', 'routes/tenant-rum.tsx'),
    // Resource routes: the Observe and Browser pages fetch these as JSON, and only their loader or action answers.
    route('t/:tenantKey/observe/support', 'routes/tenant-observe-support.tsx'),
    route('t/:tenantKey/observe/overview/support', 'routes/tenant-observe-overview-support.tsx'),
    route('t/:tenantKey/observe/metrics', 'routes/tenant-observe-metrics.tsx'),
    route('t/:tenantKey/observe/dashboards/charts', 'routes/tenant-observe-dashboards-charts.tsx'),
    route('t/:tenantKey/observe/dashboards/preview', 'routes/tenant-observe-dashboards-preview.tsx'),
    route('t/:tenantKey/observe/dashboards/:id/run', 'routes/tenant-observe-dashboard-run.tsx'),
    route('t/:tenantKey/observe/dashboards/:id/access', 'routes/tenant-observe-dashboard-access.tsx'),
    route('t/:tenantKey/rum/applications', 'routes/tenant-rum-applications.tsx'),
    route('t/:tenantKey/rum/explorer', 'routes/tenant-rum-explorer.tsx'),
    route('t/:tenantKey/verify', 'routes/tenant-verify.tsx'),
    // A resource route: the Verify board reads its charts and facet counts here, and only this loader answers.
    route('t/:tenantKey/verify/support', 'routes/tenant-verify-support.tsx'),
    route('t/:tenantKey/verify/executions/:executionId', 'routes/tenant-verify-execution.tsx'),
    route('t/:tenantKey/query', 'routes/tenant-query.tsx'),
    // A resource route: the workbench posts run, save, tables and describe here, and only this action answers.
    route('t/:tenantKey/query/api/:operation', 'routes/tenant-query-api.tsx'),
    route('t/:tenantKey/cards', 'routes/tenant-cards.tsx'),
    route('t/:tenantKey/cards/detail', 'routes/tenant-cards-detail.tsx'),
    // A resource route: file downloads and previews read here, and only this loader answers.
    route('t/:tenantKey/cards/artifact', 'routes/tenant-cards-artifact.tsx'),
    // A resource route: the Experiment workspace posts its tab's reads here, and only this action answers.
    route('t/:tenantKey/cards/experiment', 'routes/tenant-cards-experiment.tsx'),
    route('t/:tenantKey/repositories', 'routes/tenant-repositories.tsx'),
    route('t/:tenantKey/repositories/github/:repositoryId', 'routes/tenant-repositories-github.tsx'),
    route('t/:tenantKey/repositories/:name', 'routes/tenant-repository-detail.tsx'),
    // The pinned review reads beside the history at the pull request's own URL, so it is the index child.
    route('t/:tenantKey/repositories/:name/pulls/:number', 'routes/tenant-repository-pr.tsx', [index('routes/tenant-repository-pr-review.tsx')]),
    route('t/:tenantKey/settings', 'routes/tenant-settings-layout.tsx', [
      index('routes/tenant-settings-index.tsx'),
      route('account', 'routes/tenant-settings-account.tsx'),
      route('people', 'routes/tenant-settings-people.tsx'),
      route('roles', 'routes/tenant-settings-roles.tsx'),
      // A resource route: every Role picker reads its pages here, and only this loader answers.
      route('roles.json', 'routes/tenant-settings-roles-json.tsx'),
      route('service-accounts', 'routes/tenant-settings-service-accounts.tsx'),
      route('sign-in', 'routes/tenant-settings-sign-in.tsx'),
      route('integrations', 'routes/tenant-settings-integrations.tsx'),
      route('integrations/github', 'routes/tenant-settings-integrations-github.tsx'),
      // A resource route: both Integrations pages send connect and disconnect here, and only this action answers.
      route('integrations/github/connection', 'routes/tenant-settings-github-connection.tsx'),
      route('secrets', 'routes/tenant-settings-secrets.tsx'),
      route('gateway', 'routes/tenant-settings-gateway.tsx'),
      // A resource route: Overview's model table reads its pages here, and only this loader answers.
      route('gateway/models', 'routes/tenant-settings-gateway-models.tsx'),
      route('usage', 'routes/tenant-settings-usage.tsx'),
      route('expiration', 'routes/tenant-settings-expiration.tsx'),
    ]),
  ]),
  // The component gallery and the canvas boards it links exist only in development; a production build never registers them.
  ...(process.env.NODE_ENV === 'production' ? [] : [route('_gallery', 'routes/gallery.tsx'), route('_gallery/board/:name', 'routes/gallery-board.tsx')]),
] satisfies RouteConfig;
