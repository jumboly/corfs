import { defineConfig, devices } from '@playwright/test';

// Browser tests drive the real frontend against the in-memory fake backend
// (`--mode mock`); the Tauri side is covered by `cargo test` and the self-test.
export default defineConfig({
  testDir: 'tests',
  timeout: 120_000,
  fullyParallel: false,
  workers: 1,
  reporter: 'list',
  use: {
    ...devices['Desktop Chrome'],
    baseURL: 'http://localhost:1421',
    viewport: { width: 1200, height: 780 },
    deviceScaleFactor: 1,
    locale: 'ja-JP',
  },
  webServer: {
    command: 'npm run dev:mock',
    url: 'http://localhost:1421',
    reuseExistingServer: false,
    timeout: 60_000,
  },
});
