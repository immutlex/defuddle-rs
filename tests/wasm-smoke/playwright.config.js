const { defineConfig } = require('@playwright/test');

module.exports = defineConfig({
  testDir: '.',
  testMatch: ['wasm.spec.js', 'app-host-parity.spec.js'],
  reporter: 'list',
  // No duration ends a test or an expectation: each waits for a page event.
  // The CI job's limit is the outer backstop.
  timeout: 0,
  expect: { timeout: 0 },
  use: {
    baseURL: 'http://127.0.0.1:4173',
    browserName: 'chromium',
    headless: true,
  },
  // Not `webServer`: there a timeout of 0 means Playwright's 60 seconds.
  globalSetup: './global-setup.js',
});
