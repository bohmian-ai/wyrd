import type { BrowserSession } from '$lib/server/auth/browser-sessions';

declare global {
  namespace App {
    /**
     * The request locals the shared `$lib/server` modules name, after
     * `wyrd-ui/src/app.d.ts`. Only the tenant session is typed: it is the one
     * local those modules read through `App.Locals`.
     */
    interface Locals {
      browserSession?: BrowserSession;
      [key: string]: unknown;
    }
  }
}

export {};
