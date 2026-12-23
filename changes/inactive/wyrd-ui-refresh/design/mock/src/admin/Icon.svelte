<script module>
  // Stand-ins for PR 244's `$lib/icons`, which this branch does not have yet: 24-unit stroke paths.
  export const ICONS = {
    people: 'M9 11a4 4 0 1 0 0-8 4 4 0 0 0 0 8zM2 21c0-4 3-6 7-6s7 2 7 6M17 11a3 3 0 1 0 0-6M22 21c0-3-2-5-5-5.5',
    service: 'M4 6h16v12H4zM8 10h3M8 14h8',
    roles: 'M12 3l8 4v5c0 5-3.5 8-8 9-4.5-1-8-4-8-9V7z',
    signin: 'M10 17l5-5-5-5M15 12H3M14 3h6v18h-6',
    secrets: 'M7 11V8a5 5 0 0 1 10 0v3M5 11h14v10H5zM12 15v2',
    integrations: 'M9 3v6M15 3v6M6 9h12v4a6 6 0 0 1-12 0zM12 19v2',
    gateway: 'M4 12h4l2-6 4 12 2-6h4',
    usage: 'M4 20V10M10 20V4M16 20v-7M22 20H2',
    billing: 'M3 6h18v12H3zM3 10h18M7 15h4',
    overview: 'M4 4h7v7H4zM13 4h7v7h-7zM4 13h7v7H4zM13 13h7v7h-7z',
    workspaces: 'M3 7h18v13H3zM8 7V4h8v3',
    providers: 'M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18zM3 12h18M12 3c3 3 3 15 0 18M12 3c-3 3-3 15 0 18',
    mail: 'M3 5h18v14H3zM3 6l9 7 9-7',
    admins: 'M12 3l8 4v5c0 5-3.5 8-8 9-4.5-1-8-4-8-9V7zM9 12l2 2 4-4',
    performance: 'M3 12h4l3-7 4 14 3-7h4',
    settings: 'M12 9a3 3 0 1 0 0 6 3 3 0 0 0 0-6zM12 2v3M12 19v3M2 12h3M19 12h3M4.9 4.9L7 7M17 17l2.1 2.1M4.9 19.1L7 17M17 7l2.1-2.1',
    sun: 'M12 8a4 4 0 1 0 0 8 4 4 0 0 0 0-8zM12 2v2M12 20v2M2 12h2M20 12h2M5 5l1.4 1.4M17.6 17.6L19 19M5 19l1.4-1.4M17.6 6.4L19 5',
    moon: 'M20 14.5A8 8 0 1 1 9.5 4a6.5 6.5 0 0 0 10.5 10.5z',
    home: 'M3 11l9-7 9 7v9h-6v-6H9v6H3z',
    cards: 'M4 4h16v16H4zM4 9h16',
    repos: 'M6 4a2 2 0 1 0 0 4 2 2 0 0 0 0-4zM6 16a2 2 0 1 0 0 4 2 2 0 0 0 0-4zM6 8v8M18 8v8M8 6h6a4 4 0 0 1 4 4',
    observe: 'M3 12h4l3-7 4 14 3-7h4',
    verify: 'M5 12l5 5L20 7',
    query: 'M4 6c0-1.7 3.6-3 8-3s8 1.3 8 3-3.6 3-8 3-8-1.3-8-3zM4 6v12c0 1.7 3.6 3 8 3s8-1.3 8-3V6',
    changes: 'M6 4a2 2 0 1 0 0 4 2 2 0 0 0 0-4zM6 16a2 2 0 1 0 0 4 2 2 0 0 0 0-4zM18 10a2 2 0 1 0 0 4 2 2 0 0 0 0-4zM6 8v8M8 6h3a5 5 0 0 1 5 5',
  };
</script>

<script>
  let { d } = $props();
</script>

<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path {d} /></svg>
