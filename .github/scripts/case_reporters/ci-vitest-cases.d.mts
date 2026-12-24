// Types `ciCases` for the Vitest configurations. It is structural because `vite` does not resolve from here.
export function ciCases(): {
  name: string;
  configureVitest(context: { vitest: { config: { reporters: unknown[] } } }): void;
};
