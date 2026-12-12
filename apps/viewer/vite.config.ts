import { defineConfig } from 'vitest/config';
import { svelte } from '@sveltejs/vite-plugin-svelte';
import { fileURLToPath } from 'node:url';

// The backend is chosen at build time: `--mode mock` swaps the Tauri IPC for an
// in-memory fake archive (browser tests), and the fake is not in the real bundle.
export default defineConfig(({ mode }) => ({
  plugins: [svelte()],
  clearScreen: false,
  resolve: {
    alias: {
      $backend: fileURLToPath(
        new URL(mode === 'mock' ? './src/lib/backend/mock.ts' : './src/lib/backend/tauri.ts', import.meta.url),
      ),
    },
  },
  server: { port: 1420, strictPort: true },
  // WKWebView on macOS 13+ (Tauri's own floor) handles this target.
  build: { target: 'safari16' },
  test: { include: ['src/**/*.test.ts'] },
}));
