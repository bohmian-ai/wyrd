import '@fontsource/familjen-grotesk/400.css';
import '@fontsource/familjen-grotesk/600.css';
import '@fontsource/familjen-grotesk/700.css';
import '@fontsource/fragment-mono/400.css';
import '../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/dist/theme.css';
import './app.css';
import { mount } from 'svelte';
import App from './App.svelte';

mount(App, { target: document.getElementById('app') });
