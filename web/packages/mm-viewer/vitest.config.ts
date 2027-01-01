import { defineConfig } from 'vitest/config';
import react from '@vitejs/plugin-react';

export default defineConfig({
  plugins: [react()],
  // RecordingPage.test.tsx reads the generated API contract at the top of the repository, and
  // frameAddress.test.ts the rule of the proxy.
  server: { fs: { allow: ['../..', '../../../contracts', '../../../deploy/templates'] } },
  test: {
    environment: 'jsdom',
    include: ['src/**/*.test.{ts,tsx}'],
  },
});
