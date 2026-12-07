import type { CookieJar } from './http';

/** Whether this process is a development one; a production build never honors the local switches below. */
const dev = process.env.NODE_ENV !== 'production';

export function localAuthEnabled(): boolean {
  return dev && process.env.WYRD_UI_LOCAL_AUTH === 'true';
}

export const loginScenarioCookie = 'wyrd_ui_login_scenario';
export function loginScenario(cookies: Pick<CookieJar, 'get'>): 'single' | 'multiple' | 'none' {
  const value = dev ? cookies.get(loginScenarioCookie) : undefined;
  return value === 'multiple' || value === 'none' ? value : 'single';
}
