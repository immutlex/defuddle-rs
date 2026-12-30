const { defineConfig } = require('@playwright/test');
const path = require('path');

module.exports = defineConfig({
  testDir: '.',
  testMatch: ['wasm.spec.js', 'app-host-parity.spec.js'],
  reporter: 'list',
  // Outer emergency backstop for a hung test; nothing passes or advances on it.
  timeout: 120000,
  // An expectation waits for the state itself.
  expect: { timeout: 0 },
  use: {
    baseURL: 'http://127.0.0.1:4173',
    browserName: 'chromium',
    headless: true,
  },
  webServer: {
    command: 'node static-server.cjs 4173 ../..',
    cwd: path.resolve(__dirname),
    url: 'http://127.0.0.1:4173/tests/wasm-smoke/',
    reuseExistingServer: true,
    // Outer emergency backstop for a server that never answers.
    timeout: 120000,
  },
});
