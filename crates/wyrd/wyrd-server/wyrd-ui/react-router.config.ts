import type { Config } from '@react-router/dev/config';

export default {
  ssr: true,
  // The root route's middleware marks every response private, no-store.
  future: { v8_middleware: true },
} satisfies Config;
