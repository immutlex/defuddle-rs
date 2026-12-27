const PANEL_PATH = "panel.html";
const CAPTURE_KEY = "defuddle_latest_capture";

function extensionPagePrefix() {
  return chrome.runtime.getURL("");
}

function panelUrl() {
  return chrome.runtime.getURL(PANEL_PATH);
}

function isExtensionPage(url) {
  return typeof url === "string" && url.startsWith(extensionPagePrefix());
}

function isExtensionSender(sender) {
  return Boolean(sender && sender.id === chrome.runtime.id && isExtensionPage(sender.url));
}

function isHttpUrl(url) {
  try {
    const parsed = new URL(url);
    return parsed.protocol === "http:" || parsed.protocol === "https:";
  } catch {
    return false;
  }
}

function parseExactOrigin(raw) {
  if (typeof raw !== "string" || !raw.trim()) {
    return null;
  }
  try {
    const parsed = new URL(raw.trim());
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      return null;
    }
    if ((parsed.pathname && parsed.pathname !== "/") || parsed.search || parsed.hash) {
      return null;
    }
    return parsed.origin;
  } catch {
    return null;
  }
}

async function getOrCreatePanelTab() {
  const tabs = await chrome.tabs.query({});
  const existing = tabs.find((tab) => tab.url && tab.url.startsWith(panelUrl()));
  if (existing && existing.id != null) {
    await chrome.tabs.update(existing.id, { active: true });
    if (existing.windowId != null) {
      await chrome.windows.update(existing.windowId, { focused: true });
    }
    return existing.id;
  }

  const created = await chrome.tabs.create({ url: panelUrl(), active: true });
  return created.id;
}

async function storeCapture(payload) {
  await chrome.storage.session.set({
    [CAPTURE_KEY]: payload,
  });
}

async function captureTab(tabId) {
  if (tabId == null) {
    return null;
  }

  try {
    const response = await chrome.tabs.sendMessage(tabId, {
      type: "DEFUDDLE_CAPTURE_PAGE",
    });
    return response && response.ok ? response.payload : null;
  } catch (_error) {
    return null;
  }
}

async function getCurrentPageTab() {
  const focused = await chrome.tabs.query({
    active: true,
    lastFocusedWindow: true,
  });
  const direct = focused.find((tab) => tab.id && tab.url && !isExtensionPage(tab.url) && isHttpUrl(tab.url));
  if (direct) {
    return direct;
  }

  // When panel.html is opened as a standalone tab instead of a side panel, pick the most
  // recently accessed normal browser webpage tab.
  const all = await chrome.tabs.query({ windowType: "normal" });
  const candidates = all
    .filter((tab) => tab.id && tab.url && !isExtensionPage(tab.url) && isHttpUrl(tab.url))
    .sort((a, b) => (b.lastAccessed || 0) - (a.lastAccessed || 0));
  return candidates[0] || null;
}

async function handleCaptureFromTab(tab, { openPanel = true } = {}) {
  if (!tab?.id || !tab.url || isExtensionPage(tab.url)) {
    return;
  }

  const payload = await captureTab(tab.id);
  if (!payload) {
    return;
  }

  await storeCapture(payload);
  if (openPanel) {
    await chrome.sidePanel.open({ windowId: tab.windowId });
  }
}

async function enableSidePanelAction() {
  try {
    await chrome.sidePanel.setPanelBehavior({ openPanelOnActionClick: true });
  } catch (_error) {
    // Ignore when the API is unavailable in older Chromium builds.
  }
}

chrome.runtime.onInstalled.addListener(enableSidePanelAction);
chrome.runtime.onStartup.addListener(enableSidePanelAction);
enableSidePanelAction();

chrome.runtime.onMessage.addListener((message, sender, sendResponse) => {
  if (!message || typeof message !== "object" || !isExtensionSender(sender)) {
    return undefined;
  }

  if (message.type === "DEFUDDLE_SEND_TO_CONSOLE") {
    (async () => {
      const origin = parseExactOrigin(message.consoleOrigin);
      if (!origin) {
        sendResponse({ ok: false, error: "Console origin must be an exact http:// or https:// origin." });
        return;
      }
      if (typeof message.pairingToken !== "string" || !message.pairingToken.trim()) {
        sendResponse({ ok: false, error: "A pairing code from the console is required." });
        return;
      }
      if (!message.payload || typeof message.payload !== "object" || typeof message.payload.html !== "string") {
        sendResponse({ ok: false, error: "No captured HTML payload is ready to send." });
        return;
      }

      const tabs = await chrome.tabs.query({});
      const matches = tabs
        .filter((tab) => {
          if (!tab.id || !tab.url || isExtensionPage(tab.url)) {
            return false;
          }
          try {
            return new URL(tab.url).origin === origin;
          } catch {
            return false;
          }
        })
        .sort((a, b) => {
          if (Boolean(a.active) !== Boolean(b.active)) {
            return a.active ? -1 : 1;
          }
          return (b.lastAccessed || 0) - (a.lastAccessed || 0);
        });

      const target = matches[0];
      if (!target) {
        sendResponse({
          ok: false,
          error: `No open tab matches ${origin}. Open the console tab and try again.`,
        });
        return;
      }

      try {
        const result = await chrome.tabs.sendMessage(target.id, {
          type: "DEFUDDLE_DELIVER_CAPTURE",
          consoleOrigin: origin,
          pairingToken: message.pairingToken.trim(),
          payload: message.payload,
        });
        if (!result?.ok) {
          sendResponse({ ok: false, error: result?.error || `The console tab at ${origin} did not accept the capture.` });
          return;
        }
        sendResponse({ ok: true, origin });
      } catch (error) {
        sendResponse({
          ok: false,
          error: `Failed to reach the console tab at ${origin}: ${error?.message || String(error)}`,
        });
      }
    })();

    return true;
  }

  if (message.type === "DEFUDDLE_CAPTURE_ACTIVE_TAB") {
    (async () => {
      const tab = await getCurrentPageTab();
      if (!tab) {
        sendResponse({ ok: false, error: "No active page tab was available to capture." });
        return;
      }

      const payload = await captureTab(tab.id);
      if (!payload) {
        sendResponse({ ok: false, error: "The extension could not capture the current tab." });
        return;
      }

      await storeCapture(payload);
      sendResponse({ ok: true, payload });
    })();

    return true;
  }

  if (message.type === "DEFUDDLE_OPEN_PANEL_FOR_ACTIVE_TAB") {
    (async () => {
      const tab = await getCurrentPageTab();
      if (!tab) {
        sendResponse({ ok: false, error: "No active page tab was available." });
        return;
      }

      await chrome.sidePanel.open({ windowId: tab.windowId });
      sendResponse({ ok: true });
    })();

    return true;
  }

  return undefined;
});
