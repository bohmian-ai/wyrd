/**
 * The `ui://wyrd/view` MCP App: receives a view document as a tool result,
 * loads every panel through the host's `tools/call` as the same caller, and
 * follows the host's theme. Built into one self-contained HTML file.
 */
import '@fontsource/dm-sans/latin-400.css';
import '@fontsource/dm-sans/latin-600.css';
import '@fontsource/dm-sans/latin-700.css';
import '@fontsource/jetbrains-mono/latin-400.css';
import '@fontsource/jetbrains-mono/latin-500.css';
import '@fontsource/jetbrains-mono/latin-600.css';
import { App } from '@modelcontextprotocol/ext-apps';
import { mcpExecutor } from '../lib/mcp.js';
import { mountView } from '../lib/view.js';

const app = new App({ name: 'Wyrd view', version: '0.1.0' }, { availableDisplayModes: ['inline', 'fullscreen'] });
const executor = mcpExecutor(app);
let view: { destroy(): void } | undefined;

function theme() {
  const dark = app.getHostContext()?.theme === 'dark';
  document.documentElement.dataset.mode = dark ? 'dark' : 'light';
  document.documentElement.classList.toggle('dark', dark);
}

app.onhostcontextchanged = theme;
app.ontoolresult = (result) => {
  view?.destroy();
  // Layout edits stay on screen for this render only; nothing is saved.
  view = mountView(document.body, { doc: result.structuredContent, executor, onlayout: () => {} });
};
void app.connect().then(theme);
