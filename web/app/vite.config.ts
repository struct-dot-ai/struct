import tailwindcss from '@tailwindcss/vite';
import react from '@vitejs/plugin-react';
import { defineConfig } from 'vitest/config';

/**
 * The Struct server the dev server and the preview send `/api` to, so the app and the API share
 * one origin. A server listens on 8080 unless `STRUCT_PORT` says otherwise.
 */
const api = process.env.STRUCT_API_URL ?? 'http://127.0.0.1:8080';

export default defineConfig({
  plugins: [react(), tailwindcss()],
  // One copy of each, even when another install linked ui's own: a second React breaks hooks.
  resolve: {
    dedupe: [
      '@fontsource-variable/geist-mono',
      '@fontsource-variable/inter',
      'react',
      'react-dom',
      'react-router-dom',
      '@radix-ui/react-alert-dialog',
      '@radix-ui/react-checkbox',
      '@radix-ui/react-dialog',
      '@radix-ui/react-dropdown-menu',
      '@radix-ui/react-label',
      '@radix-ui/react-popover',
      '@radix-ui/react-radio-group',
      '@radix-ui/react-select',
      '@radix-ui/react-slot',
      '@radix-ui/react-tooltip',
      '@tanstack/react-query',
      '@tanstack/react-virtual',
      'cmdk',
      'lucide-react',
      'next-themes',
      'recharts',
      'sonner',
    ],
  },
  server: { host: '127.0.0.1', proxy: { '/api': { target: api } } },
  preview: { host: '127.0.0.1', proxy: { '/api': { target: api } } },
  test: {
    globals: true,
    pool: 'forks',
    isolate: true,
    environment: 'happy-dom',
    setupFiles: './src/test/setup.ts',
    include: ['src/**/*.test.{ts,tsx}'],
  },
});
