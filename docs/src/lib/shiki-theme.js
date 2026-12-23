// Wyrd code theme. It carries no colors: Shiki emits `var(--shiki-*)`
// references that styles/app.css maps to the generated `--code-*` tokens
// (brand/palette.json), which already differ between light and dark. The same
// theme therefore serves as both halves of the light/dark pair the MDX
// pipeline asks for, and no syntax color is authored here.
import { createCssVariablesTheme } from 'shiki';

export const WYRD_THEME = 'wyrd-code';

export const wyrdCode = createCssVariablesTheme({
  name: WYRD_THEME,
  variablePrefix: '--shiki-',
  variableDefaults: {},
  fontStyle: true
});
