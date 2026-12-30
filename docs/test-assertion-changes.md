# Test assertion changes

## Playwright expectations

- OLD: the app-host parity test gave the WASM module 30 seconds to report
  `Ready`.
- NEW: it waits for `Ready`; the test's own limit is the outer emergency
  backstop.
- WHY: readiness is the state the page shows, never an elapsed time.

## MCP sessions

- NEW (no earlier assertion): a session ends when the last connection carrying
  it ends, and lasts while one does.
- WHY: the five-minute idle limit and the sixty-second initialize limit are
  gone, so the connection is what says a client is still there.
