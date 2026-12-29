const { test, expect } = require('@playwright/test');

const APP_PATH = '/dist/index.html';
const STORAGE_PREFIX = 'defuddle_rs_browser_state';

function createDeferred() {
  let resolve;
  const promise = new Promise((r) => { resolve = r; });
  return { promise, resolve };
}

async function mountHosted(page, baseURL, appPath = APP_PATH) {
  await page.goto(`${baseURL}/tests/wasm-smoke/index.html`, { waitUntil: 'domcontentloaded' });
  await page.setContent(`<!DOCTYPE html>
<html lang="en">
  <head><meta charset="utf-8" /><title>Host Harness</title></head>
  <body><iframe id="app" title="Defuddle browser parser" src="${appPath}" style="width:1280px;height:900px;border:0"></iframe></body>
</html>`);
  const frame = page.frameLocator('#app');
  await expect(frame.locator('#wasm-state')).toHaveText('Ready', { timeout: 30000 });
  return {
    frame,
    sendCommand: (command, scope, requestId = `req-${Date.now()}-${Math.random()}`) =>
      page.evaluate(
        ({ cmd, sc, reqId }) => {
          const iframe = document.querySelector('#app');
          return new Promise((resolve) => {
            const onMessage = (event) => {
              if (
                event.origin === window.location.origin &&
                event.source === iframe.contentWindow &&
                event.data &&
                event.data.source === 'defuddle-rs' &&
                event.data.type === 'ack' &&
                event.data.requestId === reqId
              ) {
                window.removeEventListener('message', onMessage);
                resolve(event.data);
              }
            };
            window.addEventListener('message', onMessage);
            iframe.contentWindow.postMessage(
              { source: 'aiworkcell-digestive', requestId: reqId, command: cmd, scope: sc },
              window.location.origin,
            );
          });
        },
        { cmd: command, sc: scope, reqId: requestId },
      ),
  };
}

test('standalone mode persists drafts under defuddle_rs_browser_state across reload', async ({ page, baseURL }) => {
  const errors = [];
  page.on('pageerror', (err) => errors.push(err.message));

  await page.goto(`${baseURL}${APP_PATH}`, { waitUntil: 'domcontentloaded' });
  await expect(page.locator('#wasm-state')).toHaveText('Ready', { timeout: 30000 });

  await page.evaluate(() => localStorage.clear());
  await page.reload({ waitUntil: 'domcontentloaded' });
  await expect(page.locator('#wasm-state')).toHaveText('Ready', { timeout: 30000 });

  await expect(page.locator('#html-input')).toHaveValue('');
  await page.locator('#mode-html').click();
  await page.locator('#html-input').fill('<p>Standalone persisted draft</p>');
  await page.reload({ waitUntil: 'domcontentloaded' });
  await expect(page.locator('#wasm-state')).toHaveText('Ready', { timeout: 30000 });
  await expect(page.locator('#html-input')).toHaveValue('<p>Standalone persisted draft</p>');

  await page.locator('#load-sample').click();
  await expect(page.locator('#html-input')).toHaveValue(/Clean-Room Porting Notes/);
  await page.locator('#parse-html-button').click();
  await expect(page.locator('#summary-title')).toHaveText('Clean-Room Porting Notes');

  const keys = await page.evaluate(() => Object.keys(localStorage).sort());
  expect(keys).toEqual([STORAGE_PREFIX]);
  expect(errors).toEqual([]);
});

test('session-scoped storage isolates spaces, caps imported files at 256 KB, and handles corrupt/quota/read errors', async ({ page, baseURL }) => {
  await page.goto(`${baseURL}${APP_PATH}`, { waitUntil: 'domcontentloaded' });
  await page.evaluate(() => localStorage.clear());

  const { frame, sendCommand } = await mountHosted(page, baseURL);

  // Invalid scope is rejected without crashing.
  const invalidAck = await sendCommand('scope', { sessionId: '' }, 'invalid-1');
  expect(invalidAck).toMatchObject({ ok: false, error: 'invalid-scope', requestId: 'invalid-1' });

  // Unknown command replies ok:false with unknown-command instead of staying silent.
  const unknownAck = await sendCommand('bogus-op', { sessionId: 'sess-a', space: 'space-1' }, 'unknown-1');
  expect(unknownAck).toMatchObject({ ok: false, error: 'unknown-command', requestId: 'unknown-1' });

  // Ignore unrelated postMessage sources.
  await page.evaluate(() => {
    document.querySelector('#app').contentWindow.postMessage(
      { source: 'unrelated-sender', requestId: 'ignored-1', command: 'scope', scope: { sessionId: 'bad', space: 'bad' } },
      window.location.origin,
    );
  });

  // Scope to sess-a:space-1 and persist draft strictly under scoped key.
  expect(await sendCommand('scope', { sessionId: 'sess-a', space: 'space-1' }, 's1')).toMatchObject({ ok: true });
  await frame.locator('#mode-html').click();
  await frame.locator('#html-input').fill('<html><body><article><h1>Space One</h1><p>Draft one body text.</p></article></body></html>');

  const keysAfterS1 = await page.evaluate((prefix) =>
    Object.keys(localStorage).filter((k) => k.startsWith(prefix)).sort(), STORAGE_PREFIX);
  expect(keysAfterS1).toEqual([`${STORAGE_PREFIX}:sess-a:space-1`]);

  // 256 KB cap: importedFileContent > 256 KB is kept in memory only, not stored in localStorage.
  const largePadding = 'x'.repeat(256 * 1024 + 512);
  const largeHtml = `<html><head><title>Large File</title></head><body><article><h1>Large File</h1><p>${largePadding}</p></article></body></html>`;
  await frame.locator('#mode-file').click();
  await frame.locator('#file-input').setInputFiles({
    name: 'huge.html',
    mimeType: 'text/html',
    buffer: Buffer.from(largeHtml),
  });
  await expect(frame.locator('#file-name')).toHaveText('huge.html');
  const storedLarge = await page.evaluate((key) => JSON.parse(localStorage.getItem(key)), `${STORAGE_PREFIX}:sess-a:space-1`);
  expect(storedLarge.importedFileName).toBe('huge.html');
  expect(storedLarge.importedFileContent).toBe('');

  // Switching to space-2 resets draft state cleanly; switching back restores space-1.
  expect(await sendCommand('scope', { sessionId: 'sess-a', space: 'space-2' }, 's2')).toMatchObject({ ok: true });
  await expect(frame.locator('#html-input')).toHaveValue('');
  await expect(frame.locator('#file-name')).toHaveText('No file loaded');
  await expect(frame.locator('#summary-panel')).toBeHidden();

  expect(await sendCommand('scope', { sessionId: 'sess-a', space: 'space-1' }, 's1-back')).toMatchObject({ ok: true });
  await expect(frame.locator('#html-input')).toHaveValue(/Space One/);
  await expect(frame.locator('#file-name')).toHaveText('huge.html');

  // Corrupt storage reports storage-restore-corrupt, blocks autosave, and repeats on duplicate scope.
  const corruptKey = `${STORAGE_PREFIX}:sess-a:corrupt`;
  await page.evaluate((key) => localStorage.setItem(key, '{not-valid-json'), corruptKey);
  expect(await sendCommand('scope', { sessionId: 'sess-a', space: 'corrupt' }, 'c1')).toMatchObject({
    ok: false,
    error: 'storage-restore-corrupt',
  });
  await expect(frame.locator('#status-banner')).toContainText('corrupt browser storage');
  await frame.locator('#mode-html').click();
  await frame.locator('#html-input').fill('<p>Unsaved edit</p>');
  expect(await page.evaluate((key) => localStorage.getItem(key), corruptKey)).toBe('{not-valid-json');
  expect(await sendCommand('scope', { sessionId: 'sess-a', space: 'corrupt' }, 'c2')).toMatchObject({
    ok: false,
    error: 'storage-restore-corrupt',
  });
  expect(await page.evaluate((key) => localStorage.getItem(key), corruptKey)).toBe('{not-valid-json');

  // QuotaExceededError during saveState surfaces warning banner without crashing.
  expect(await sendCommand('scope', { sessionId: 'sess-a', space: 'quota' }, 'q1')).toMatchObject({ ok: true });
  await frame.locator('body').evaluate(() => {
    window.__origSetItem = Storage.prototype.setItem;
    Storage.prototype.setItem = () => {
      const err = new Error('Storage full');
      err.name = 'QuotaExceededError';
      throw err;
    };
  });
  await frame.locator('#mode-html').click();
  await frame.locator('#html-input').fill('<p>Quota edit</p>');
  await expect(frame.locator('#status-banner')).toContainText('quota exceeded');
  await frame.locator('body').evaluate(() => {
    Storage.prototype.setItem = window.__origSetItem;
  });

  // getItem throwing during restore surfaces storage-restore-failed and blocks autosave.
  await frame.locator('body').evaluate(() => {
    window.__origGetItem = Storage.prototype.getItem;
    window.__origSetItemForRestore = Storage.prototype.setItem;
    window.__setItemCallsAfterRestoreFail = 0;
    Storage.prototype.getItem = () => {
      throw new Error('denied');
    };
    Storage.prototype.setItem = () => {
      window.__setItemCallsAfterRestoreFail += 1;
    };
  });
  expect(await sendCommand('scope', { sessionId: 'sess-a', space: 'unreadable' }, 'r1')).toMatchObject({
    ok: false,
    error: 'storage-restore-failed',
  });
  await expect(frame.locator('#status-banner')).toContainText('Browser storage is unavailable');
  await frame.locator('#mode-html').click();
  await frame.locator('#html-input').fill('<p>Edit after restore failure</p>');
  expect(await frame.locator('body').evaluate(() => window.__setItemCallsAfterRestoreFail)).toBe(0);
  await frame.locator('body').evaluate(() => {
    Storage.prototype.getItem = window.__origGetItem;
    Storage.prototype.setItem = window.__origSetItemForRestore;
  });
});

test('clear command wipes only active session and unscoped keys, and reports removeItem failures', async ({ page, baseURL }) => {
  await page.goto(`${baseURL}${APP_PATH}`, { waitUntil: 'domcontentloaded' });
  await page.evaluate((prefix) => {
    localStorage.clear();
    localStorage.setItem(prefix, '{"mode":"html"}');
    localStorage.setItem(`${prefix}:sess-a:space-1`, '{"mode":"html","htmlDraft":"<p>A1</p>"}');
    localStorage.setItem(`${prefix}:sess-a:space-2`, '{"mode":"html","htmlDraft":"<p>A2</p>"}');
    localStorage.setItem(`${prefix}:sess-b:shared`, '{"mode":"html","htmlDraft":"<p>B</p>"}');
  }, STORAGE_PREFIX);

  const { frame, sendCommand } = await mountHosted(page, baseURL);
  expect(await sendCommand('scope', { sessionId: 'sess-a', space: 'space-1' }, 'open-a')).toMatchObject({ ok: true });
  await expect(frame.locator('#html-input')).toHaveValue(/A1/);

  expect(await sendCommand('clear', { sessionId: 'sess-a', space: 'space-1' }, 'clear-a')).toMatchObject({ ok: true });
  await expect(frame.locator('#html-input')).toHaveValue('');
  await expect(frame.locator('#summary-panel')).toBeHidden();
  await expect(frame.locator('#status-banner')).toHaveText('Cleared session draft.');

  const remaining = await page.evaluate((prefix) =>
    Object.keys(localStorage).filter((k) => k.startsWith(prefix)).sort(), STORAGE_PREFIX);
  expect(remaining).toEqual([`${STORAGE_PREFIX}:sess-b:shared`]);

  // Simulate removeItem failure on sess-b clear.
  await page.evaluate((prefix) => {
    localStorage.setItem(`${prefix}:sess-b:extra`, '{"mode":"html"}');
  }, STORAGE_PREFIX);
  await frame.locator('body').evaluate(() => {
    window.__origRemoveItem = Storage.prototype.removeItem;
    Storage.prototype.removeItem = () => {
      throw new Error('blocked remove');
    };
  });
  expect(await sendCommand('clear', { sessionId: 'sess-b', space: 'shared' }, 'clear-b-fail')).toMatchObject({
    ok: false,
    error: 'storage-clear-failed',
  });
  await expect(frame.locator('#status-banner')).toContainText('Draft view cleared, but stored draft may still remain');
  await frame.locator('body').evaluate(() => {
    Storage.prototype.removeItem = window.__origRemoveItem;
  });
});

test('scopeGeneration drops stale async fetch results and errors after scope change', async ({ page, baseURL }) => {
  await page.goto(`${baseURL}${APP_PATH}`, { waitUntil: 'domcontentloaded' });
  await page.evaluate(() => localStorage.clear());

  const okStarted = createDeferred();
  const okRelease = createDeferred();
  const errStarted = createDeferred();
  const errRelease = createDeferred();

  await page.route(`${baseURL}/__parity/slow-ok.html`, async (route) => {
    okStarted.resolve();
    await okRelease.promise;
    await route.fulfill({
      status: 200,
      contentType: 'text/html',
      body: '<html><head><title>Stale Ok</title></head><body><article><h1>Stale Ok</h1><p>Should never leak into space two.</p><p>Extra paragraph for readability extraction.</p></article></body></html>',
    });
  });

  await page.route(`${baseURL}/__parity/slow-err.html`, async (route) => {
    errStarted.resolve();
    await errRelease.promise;
    await route.fulfill({ status: 500, contentType: 'text/plain', body: 'boom' });
  });

  const { frame, sendCommand } = await mountHosted(page, baseURL);
  expect(await sendCommand('scope', { sessionId: 'sess-race', space: 'space-1' }, 'race-s1')).toMatchObject({ ok: true });

  await frame.locator('#mode-url').click();
  await frame.locator('#url-input').fill(`${baseURL}/__parity/slow-ok.html`);
  await frame.locator('#fetch-parse-button').click();
  await okStarted.promise;

  // Switch scope while fetch is still in flight, then release stale response.
  expect(await sendCommand('scope', { sessionId: 'sess-race', space: 'space-2' }, 'race-s2')).toMatchObject({ ok: true });
  okRelease.resolve();
  await expect(frame.locator('#fetch-parse-button')).toBeEnabled();

  await expect(frame.locator('#summary-panel')).toBeHidden();
  await expect(frame.locator('#html-input')).toHaveValue('');
  expect(await page.evaluate((key) => localStorage.getItem(key), `${STORAGE_PREFIX}:sess-race:space-2`)).toBeNull();

  // Delayed failure must not overwrite space-3 banner either.
  await frame.locator('#url-input').fill(`${baseURL}/__parity/slow-err.html`);
  await frame.locator('#fetch-parse-button').click();
  await errStarted.promise;

  expect(await sendCommand('scope', { sessionId: 'sess-race', space: 'space-3' }, 'race-s3')).toMatchObject({ ok: true });
  errRelease.resolve();
  await expect(frame.locator('#fetch-parse-button')).toBeEnabled();

  await expect(frame.locator('#status-banner')).toBeHidden();
});

test('scopeGeneration drops stale async file import after scope change', async ({ page, baseURL }) => {
  await page.goto(`${baseURL}${APP_PATH}`, { waitUntil: 'domcontentloaded' });
  await page.evaluate(() => localStorage.clear());

  const { frame, sendCommand } = await mountHosted(page, baseURL);
  expect(await sendCommand('scope', { sessionId: 'sess-file-race', space: 'space-1' }, 'fr-1')).toMatchObject({ ok: true });

  // Hold File.prototype.text() deterministically until after scope switches to space-2.
  await frame.locator('body').evaluate(() => {
    window.__fileReadStarted = new Promise((res) => { window.__resolveFileReadStarted = res; });
    window.__releaseFileRead = null;
    const origText = File.prototype.text;
    File.prototype.text = function patchedText() {
      if (this.name === 'stale-import.html') {
        window.__resolveFileReadStarted();
        return new Promise((resolve) => {
          window.__releaseFileRead = () => resolve(origText.call(this));
        });
      }
      return origText.call(this);
    };
    window.__restoreFileText = () => { File.prototype.text = origText; };
  });

  await frame.locator('#mode-file').click();
  await frame.locator('#file-input').setInputFiles({
    name: 'stale-import.html',
    mimeType: 'text/html',
    buffer: Buffer.from('<html><body><article><h1>Stale Import</h1></article></body></html>'),
  });
  await frame.locator('body').evaluate(() => window.__fileReadStarted);

  expect(await sendCommand('scope', { sessionId: 'sess-file-race', space: 'space-2' }, 'fr-2')).toMatchObject({ ok: true });
  await frame.locator('body').evaluate(() => {
    window.__releaseFileRead();
    window.__restoreFileText();
  });

  await frame.locator('body').evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
  await expect(frame.locator('#file-name')).toHaveText('No file loaded');
  expect(await page.evaluate((key) => localStorage.getItem(key), `${STORAGE_PREFIX}:sess-file-race:space-2`)).toBeNull();
});

test('preview-frame allowlist sanitizer strips active markup and unsafe links while preserving raw parser outputs', async ({ page, baseURL }) => {
  await page.goto(`${baseURL}${APP_PATH}`, { waitUntil: 'domcontentloaded' });
  await expect(page.locator('#wasm-state')).toHaveText('Ready', { timeout: 30000 });
  const frame = page;

  const hostileHtml = `<!DOCTYPE html>
<html lang="en">
  <head><meta charset="utf-8" /><title>Sanitizer Check</title></head>
  <body>
    <main>
      <article>
        <h1>Sanitizer Check</h1>
        <p onclick="window.__preview_xss = 1" style="color:red">Article body with <a href="https://example.com/safe" target="_blank">safe link</a> and <a href="javascript:window.__preview_xss=2">unsafe link</a>.</p>
        <p><img src="https://example.com/pic.png" alt="Diagram" onerror="window.__preview_xss = 3" /></p>
        <p><img src="javascript:alert(1)" alt="BadImg" /></p>
        <custom-wrap><span>Kept custom child text.</span></custom-wrap>
        <iframe src="https://example.com/nested"></iframe>
        <svg onload="window.__preview_xss = 4"><circle r="4"></circle></svg>
        <script>window.__preview_xss = 5;</script>
        <p>Closing paragraph ensures readability retains the article content cleanly.</p>
      </article>
    </main>
  </body>
</html>`;

  await frame.locator('#mode-html').click();
  await frame.locator('#html-url-input').fill('https://example.com/sanitizer-check');
  await frame.locator('#html-input').fill(hostileHtml);
  await frame.locator('#parse-html-button').click();
  await expect(frame.locator('#summary-title')).toHaveText('Sanitizer Check');

  // Markdown, Clean HTML, and JSON tabs remain raw parser output (unmodified by preview sanitizer).
  const rawHtml = (await frame.locator('#html-output').textContent()) || '';
  const parsedJson = JSON.parse((await frame.locator('#json-output').textContent()) || '{}');
  expect(parsedJson.content_html).toBe(rawHtml);
  expect(rawHtml).toContain('Article body with');

  // Switch to Preview tab and inspect the actual sanitized DOM inside #preview-frame.
  await frame.locator('[data-tab="preview"]').click();
  const preview = frame.frameLocator('#preview-frame');
  await expect(preview.locator('body')).toContainText('Article body with');
  await expect(preview.locator('body')).toContainText('Kept custom child text.');
  await expect(preview.locator('custom-wrap')).toHaveCount(0);
  await expect(preview.locator('script')).toHaveCount(0);
  await expect(preview.locator('iframe')).toHaveCount(0);
  await expect(preview.locator('svg')).toHaveCount(0);

  // Event handler and style attributes stripped.
  const firstParagraph = preview.locator('p').filter({ hasText: 'Article body with' });
  expect(await firstParagraph.getAttribute('onclick')).toBeNull();
  expect(await firstParagraph.getAttribute('style')).toBeNull();

  // Safe https link preserved (without target), javascript: link stripped.
  const safeLink = preview.locator('a', { hasText: /^safe link$/ });
  expect(await safeLink.getAttribute('href')).toBe('https://example.com/safe');
  expect(await safeLink.getAttribute('target')).toBeNull();

  const unsafeLink = preview.locator('a', { hasText: /^unsafe link$/ });
  expect(await unsafeLink.getAttribute('href')).toBeNull();

  // Image onerror and javascript: src stripped; safe https src preserved.
  const safeImg = preview.locator('img[alt="Diagram"]');
  if (await safeImg.count() > 0) {
    expect(await safeImg.getAttribute('src')).toBe('https://example.com/pic.png');
    expect(await safeImg.getAttribute('onerror')).toBeNull();
  }
  const badImg = preview.locator('img[alt="BadImg"]');
  if (await badImg.count() > 0) {
    expect(await badImg.getAttribute('src')).toBeNull();
  }
  expect(await frame.locator('#preview-frame').getAttribute('srcdoc')).not.toMatch(/onerror|onclick|onload|javascript:|<script|<iframe|<svg/i);
});

test('the hosted extension loads the host bridge and the site’s parser', async ({ page }) => {
  const paths = [];
  const errors = [];
  page.on('pageerror', (error) => errors.push(error.message));
  page.on('request', (request) => paths.push(new URL(request.url()).pathname));

  const response = await page.goto('/dist/extension/panel.html');
  expect(response.status()).toBe(200);
  await expect(page.locator('#wasm-state')).toHaveText('Ready');
  await expect(page.locator('#capture-active-tab')).toBeDisabled();
  await page.locator('#load-sample').click();
  await page.locator('#parse-html-button').click();
  await expect(page.locator('#markdown-output')).toContainText('Browser delivery changes the shape of a parser.');
  expect(errors).toEqual([]);
  expect(paths).toContain('/dist/extension/host-bridge.js');
  expect(paths).toContain('/dist/wasm/pkg/defuddle_rs_bg.wasm');
  expect(paths.some((path) => path.startsWith('/dist/extension/wasm/pkg/'))).toBe(false);
});
