import { initDefuddleWasm, parse } from "./wasm/index.js";

const UNSCOPED_STORAGE_KEY = "defuddle_rs_browser_state";
const STORAGE_KEY_PREFIX = "defuddle_rs_browser_state:";
const MAX_STORED_FILE_BYTES = 256 * 1024;
let activeStorageKey = null;
let lastRestoreError = null;
let storageRestoreBlocked = false;
let scopeGeneration = 0;
const SAMPLE_URL = "https://example.com/articles/clean-room-port";
const SAMPLE_HTML = `<!DOCTYPE html>
<html lang="en">
  <head>
    <title>Clean-Room Porting Notes</title>
    <meta name="author" content="Ada Rivers" />
    <meta name="description" content="What changes when a parser moves from TypeScript into Rust and WebAssembly." />
  </head>
  <body>
    <header>
      <nav><a href="/">Home</a> <a href="/archive">Archive</a></nav>
    </header>
    <main>
      <article>
        <h1>Clean-Room Porting Notes</h1>
        <p>Browser delivery changes the shape of a parser. The code still needs strong heuristics, but the user experience changes once the parser can run locally, without a server round-trip.</p>
        <p>The best browser tools stay honest about what static hosting can and cannot do. CORS limits cross-origin fetches, so the product needs both direct URL reads and source-based fallback paths such as file import and pasted HTML.</p>
        <p>This sample exists so the app can be exercised end to end even before you point it at a real document.</p>
      </article>
      <aside>Newsletter signup</aside>
      <footer>Footer links</footer>
    </main>
  </body>
</html>`;

const state = {
  mode: "url",
  wasmReady: false,
  htmlDraft: "",
  htmlUrl: "",
  fetchUrl: "",
  importedFileName: "",
  importedFileContent: "",
  activeTab: "markdown",
  result: null,
  pendingExtensionCapture: null,
};

const elements = {
  statusBanner: document.querySelector("#status-banner"),
  wasmState: document.querySelector("#wasm-state"),
  lastRun: document.querySelector("#last-run"),
  draftBytes: document.querySelector("#draft-bytes"),
  htmlInput: document.querySelector("#html-input"),
  htmlUrlInput: document.querySelector("#html-url-input"),
  urlInput: document.querySelector("#url-input"),
  fileInput: document.querySelector("#file-input"),
  fileName: document.querySelector("#file-name"),
  summaryEmpty: document.querySelector("#summary-empty"),
  summaryPanel: document.querySelector("#summary-panel"),
  markdownOutput: document.querySelector("#markdown-output"),
  htmlOutput: document.querySelector("#html-output"),
  jsonOutput: document.querySelector("#json-output"),
  previewFrame: document.querySelector("#preview-frame"),
  summaryTitle: document.querySelector("#summary-title"),
  summarySite: document.querySelector("#summary-site"),
  summaryAuthor: document.querySelector("#summary-author"),
  summaryPublished: document.querySelector("#summary-published"),
  summaryLanguage: document.querySelector("#summary-language"),
  summaryWordCount: document.querySelector("#summary-word-count"),
};

function resetDraftState() {
  state.mode = "url";
  state.htmlDraft = "";
  state.htmlUrl = "";
  state.fetchUrl = "";
  state.importedFileName = "";
  state.importedFileContent = "";
  state.activeTab = "markdown";
  state.result = null;
  state.pendingExtensionCapture = null;
}

function saveState() {
  if (!activeStorageKey || storageRestoreBlocked) {
    return;
  }
  const fileBytes = new TextEncoder().encode(state.importedFileContent || "").length;
  const snapshot = {
    mode: state.mode,
    htmlDraft: state.htmlDraft,
    htmlUrl: state.htmlUrl,
    fetchUrl: state.fetchUrl,
    importedFileName: state.importedFileName,
    importedFileContent: fileBytes > MAX_STORED_FILE_BYTES ? "" : state.importedFileContent,
    activeTab: state.activeTab,
  };
  try {
    localStorage.setItem(activeStorageKey, JSON.stringify(snapshot));
  } catch (err) {
    const isQuota = Boolean(err && (err.name === "QuotaExceededError" || err.code === 22));
    setBanner(
      isQuota
        ? "Browser storage quota exceeded; draft is kept in memory for this tab only."
        : "Browser storage unavailable; draft is kept in memory for this tab only.",
      "warning",
    );
  }
}

function restoreState() {
  resetDraftState();
  if (!activeStorageKey) {
    return { ok: true };
  }
  let raw = null;
  try {
    raw = localStorage.getItem(activeStorageKey);
  } catch (err) {
    const detail = err instanceof Error ? err.message : String(err);
    console.warn("failed to read Defuddle draft from localStorage", err);
    return { ok: false, error: "storage-restore-failed", detail };
  }
  if (!raw) {
    return { ok: true };
  }

  try {
    const saved = JSON.parse(raw);
    state.mode = saved.mode || state.mode;
    state.htmlDraft = saved.htmlDraft || "";
    state.htmlUrl = saved.htmlUrl || "";
    state.fetchUrl = saved.fetchUrl || "";
    state.importedFileName = saved.importedFileName || "";
    state.importedFileContent = saved.importedFileContent || "";
    state.activeTab = saved.activeTab || state.activeTab;
    return { ok: true };
  } catch (error) {
    const detail = error instanceof Error ? error.message : String(error);
    console.warn("failed to restore state", error);
    return { ok: false, error: "storage-restore-corrupt", detail };
  }
}

function setBanner(message, variant = "info") {
  elements.statusBanner.hidden = false;
  elements.statusBanner.dataset.variant = variant;
  elements.statusBanner.textContent = message;
}

function clearBanner() {
  elements.statusBanner.hidden = true;
  elements.statusBanner.textContent = "";
  delete elements.statusBanner.dataset.variant;
}

function formatBytes(text) {
  const bytes = new TextEncoder().encode(text || "").length;
  if (bytes < 1024) {
    return `${bytes} B`;
  }
  if (bytes < 1024 * 1024) {
    return `${(bytes / 1024).toFixed(1)} KB`;
  }
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function setMode(nextMode, options = {}) {
  const persist = options.persist !== false;
  state.mode = nextMode;
  document.querySelectorAll(".mode-chip").forEach((chip) => {
    chip.classList.toggle("is-active", chip.dataset.mode === nextMode);
  });
  document.querySelectorAll(".mode-pane").forEach((pane) => {
    pane.classList.toggle("is-active", pane.id === `${nextMode}-pane`);
  });
  if (persist) {
    saveState();
  }
}

function setActiveTab(nextTab, options = {}) {
  const persist = options.persist !== false;
  state.activeTab = nextTab;
  document.querySelectorAll(".tab").forEach((tab) => {
    tab.classList.toggle("is-active", tab.dataset.tab === nextTab);
  });
  document.querySelectorAll(".tab-panel").forEach((panel) => {
    panel.classList.toggle("is-active", panel.id === `tab-${nextTab}`);
  });
  if (persist) {
    saveState();
  }
}

function syncInputsFromState(options = {}) {
  const persist = options.persist === true;
  elements.htmlInput.value = state.htmlDraft;
  elements.htmlUrlInput.value = state.htmlUrl;
  elements.urlInput.value = state.fetchUrl;
  elements.fileName.textContent = state.importedFileName || "No file loaded";
  elements.draftBytes.textContent = formatBytes(state.htmlDraft);
  setMode(state.mode, { persist });
  setActiveTab(state.activeTab, { persist });
}

function updateRuntimeCard() {
  elements.draftBytes.textContent = formatBytes(state.htmlDraft);
}

function readCurrentUrl() {
  return (state.htmlUrl || state.fetchUrl || "https://example.com/article").trim();
}

// What an article is made of. Everything else in a parsed page is markup that acts, not content.
const PREVIEW_ELEMENTS = new Set(
  ("a abbr article aside b blockquote br caption cite code col colgroup dd del details dfn div dl dt em " +
    "figcaption figure footer h1 h2 h3 h4 h5 h6 header hr i img ins kbd li main mark ol p picture pre q s " +
    "samp section small span strong sub summary sup table tbody td tfoot th thead time tr u ul var").split(" "),
);
const PREVIEW_ATTRIBUTES = new Set(
  "alt colspan datetime dir height href lang rowspan scope src start title width".split(" "),
);
const PREVIEW_LINKS = new Set(["http:", "https:", "mailto:"]);

function sanitizedArticle(contentHtml) {
  const { body } = new DOMParser().parseFromString(contentHtml, "text/html");
  for (const element of body.querySelectorAll("*")) {
    if (!PREVIEW_ELEMENTS.has(element.localName)) {
      // A site's own element only wraps content; the browser's own ones act on it.
      if (element instanceof HTMLUnknownElement || element.localName.includes("-")) {
        element.replaceWith(...element.childNodes);
      } else {
        element.remove();
      }
      continue;
    }
    for (const { name, value } of [...element.attributes]) {
      const link = name === "href" || name === "src";
      const leads = link && URL.canParse(value, readCurrentUrl()) && new URL(value, readCurrentUrl()).protocol;
      if (!PREVIEW_ATTRIBUTES.has(name) || (link && !PREVIEW_LINKS.has(leads))) {
        element.removeAttribute(name);
      }
    }
  }
  return body.innerHTML;
}

function previewDocument(contentHtml) {
  return `<!DOCTYPE html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <style>
      body {
        margin: 0;
        padding: 24px;
        font-family: "Georgia", "Times New Roman", serif;
        color: #201815;
        line-height: 1.65;
        background: #fffcf8;
      }
      img, video, table { max-width: 100%; }
      pre {
        padding: 16px;
        overflow: auto;
        border-radius: 14px;
        background: #241c19;
        color: #fff7ee;
      }
      code {
        font-family: "SFMono-Regular", Consolas, monospace;
      }
      blockquote {
        margin-left: 0;
        padding-left: 16px;
        border-left: 4px solid #d46b43;
        color: #5f5148;
      }
    </style>
  </head>
  <body>${sanitizedArticle(contentHtml)}</body>
</html>`;
}

function renderResult(result) {
  state.result = result;
  elements.summaryEmpty.hidden = true;
  elements.summaryPanel.hidden = false;
  elements.summaryTitle.textContent = result.title || "-";
  elements.summarySite.textContent = result.site || "-";
  elements.summaryAuthor.textContent = result.author || "-";
  elements.summaryPublished.textContent = result.published || "-";
  elements.summaryLanguage.textContent = result.language || "-";
  elements.summaryWordCount.textContent = String(result.word_count ?? "-");
  elements.markdownOutput.textContent = result.content_markdown || "";
  elements.htmlOutput.textContent = result.content_html || "";
  elements.jsonOutput.textContent = JSON.stringify(result, null, 2);
  elements.previewFrame.srcdoc = previewDocument(result.content_html || "");
  elements.lastRun.textContent = new Date().toLocaleTimeString([], {
    hour: "numeric",
    minute: "2-digit",
    second: "2-digit",
  });
}

function importExtensionCapture(payload) {
  if (!payload || typeof payload.html !== "string") {
    throw new Error("Extension capture payload was missing HTML.");
  }

  state.importedFileName = payload.title || payload.url || "Captured tab";
  state.importedFileContent = payload.html;
  state.htmlDraft = payload.html;
  state.htmlUrl = payload.url || "";
  state.fetchUrl = payload.url || "";
  syncInputsFromState();
  setMode("html");
  parseHtml(payload.html, payload.url || "https://example.com/article");
  setBanner(`Imported ${payload.url || "captured tab"} from the browser extension.`, "success");
}

function resetResult() {
  state.result = null;
  elements.summaryEmpty.hidden = false;
  elements.summaryPanel.hidden = true;
  elements.markdownOutput.textContent = "";
  elements.htmlOutput.textContent = "";
  elements.jsonOutput.textContent = "";
  elements.previewFrame.srcdoc = "";
}

function withBusyState(button, label, task) {
  return async () => {
    if (!state.wasmReady) {
      setBanner("The WASM parser is still loading. Try again in a moment.", "warning");
      return;
    }

    const gen = scopeGeneration;
    const previous = button.textContent;
    button.disabled = true;
    button.textContent = label;

    try {
      await task(gen);
    } catch (error) {
      if (gen === scopeGeneration) {
        setBanner(error.message || String(error), "error");
      }
    } finally {
      button.disabled = false;
      button.textContent = previous;
    }
  };
}

function parseHtml(html, url) {
  const trimmed = (html || "").trim();
  if (!trimmed) {
    throw new Error("No HTML was provided. Paste HTML, import a file, or fetch a page first.");
  }

  state.htmlDraft = trimmed;
  state.htmlUrl = url;
  state.fetchUrl = url;
  syncInputsFromState();

  const result = parse(trimmed, url || "https://example.com/article");
  renderResult(result);
  saveState();
  setBanner("Parse complete.", "success");
}

async function fetchPageHtml(url) {
  try {
    const response = await fetch(url, {
      method: "GET",
      headers: {
        Accept: "text/html,application/xhtml+xml",
      },
    });

    if (!response.ok) {
      throw new Error(`Fetch failed with status ${response.status}.`);
    }

    const html = await response.text();
    if (!html.trim()) {
      throw new Error("Fetch returned an empty response body.");
    }

    return html;
  } catch (error) {
    const message = String(error && error.message ? error.message : error);
    if (message.includes("Failed to fetch") || message.includes("NetworkError")) {
      throw new Error(
        `The browser could not read ${url} because the target does not allow cross-origin fetches from this origin. This app stays fully in-browser and does not proxy around CORS. Use HTML mode or File mode instead.`,
      );
    }

    throw error;
  }
}

async function importFile(file, gen = scopeGeneration) {
  const text = await file.text();
  if (gen !== scopeGeneration) {
    return;
  }
  state.importedFileName = file.name;
  state.importedFileContent = text;
  elements.fileName.textContent = file.name;
  saveState();
  setBanner(`Loaded ${file.name}.`, "success");
}

function activeTabPayload() {
  if (!state.result) {
    throw new Error("There is no parser result to copy or download yet.");
  }

  if (state.activeTab === "markdown") {
    return {
      text: state.result.content_markdown || "",
      filename: "defuddle-output.md",
      type: "text/markdown",
    };
  }

  if (state.activeTab === "html") {
    return {
      text: state.result.content_html || "",
      filename: "defuddle-output.html",
      type: "text/html",
    };
  }

  if (state.activeTab === "preview") {
    return {
      text: state.result.content_html || "",
      filename: "defuddle-preview.html",
      type: "text/html",
    };
  }

  return {
    text: JSON.stringify(state.result, null, 2),
    filename: "defuddle-output.json",
    type: "application/json",
  };
}

async function copyActiveTab() {
  const payload = activeTabPayload();
  await navigator.clipboard.writeText(payload.text);
  setBanner(`Copied ${payload.filename}.`, "success");
}

function downloadActiveTab() {
  const payload = activeTabPayload();
  const blob = new Blob([payload.text], { type: payload.type });
  const url = URL.createObjectURL(blob);
  const anchor = document.createElement("a");
  anchor.href = url;
  anchor.download = payload.filename;
  anchor.click();
  URL.revokeObjectURL(url);
  setBanner(`Downloaded ${payload.filename}.`, "success");
}

function wireEvents() {
  window.addEventListener("message", (event) => {
    if (event.source !== window) {
      return;
    }

    const data = event.data;
    if (!data || data.source !== "defuddle-rs-extension" || data.type !== "DEFUDDLE_IMPORT_CAPTURE") {
      return;
    }

    if (!state.wasmReady) {
      state.pendingExtensionCapture = data.payload;
      setBanner("Received a tab capture from the extension. Waiting for the WASM parser to finish loading…", "info");
      return;
    }

    try {
      importExtensionCapture(data.payload);
    } catch (error) {
      resetResult();
      setBanner(error.message, "error");
    }
  });

  document.querySelectorAll(".mode-chip").forEach((button) => {
    button.addEventListener("click", () => setMode(button.dataset.mode));
  });

  document.querySelectorAll(".tab").forEach((button) => {
    button.addEventListener("click", () => setActiveTab(button.dataset.tab));
  });

  elements.htmlInput.addEventListener("input", (event) => {
    state.htmlDraft = event.target.value;
    updateRuntimeCard();
    saveState();
  });

  elements.htmlUrlInput.addEventListener("input", (event) => {
    state.htmlUrl = event.target.value;
    saveState();
  });

  elements.urlInput.addEventListener("input", (event) => {
    state.fetchUrl = event.target.value;
    saveState();
  });

  document.querySelector("#load-sample").addEventListener("click", () => {
    state.htmlDraft = SAMPLE_HTML;
    state.htmlUrl = SAMPLE_URL;
    state.fetchUrl = SAMPLE_URL;
    syncInputsFromState();
    setMode("html");
    clearBanner();
    setBanner("Sample article loaded into HTML mode.", "info");
    saveState();
  });

  document.querySelector("#clear-html-button").addEventListener("click", () => {
    state.htmlDraft = "";
    syncInputsFromState();
    resetResult();
    saveState();
    clearBanner();
  });

  const fetchParseButton = document.querySelector("#fetch-parse-button");
  fetchParseButton.addEventListener(
    "click",
    withBusyState(fetchParseButton, "Fetching…", async (gen) => {
      clearBanner();
      const url = state.fetchUrl.trim();
      if (!url) {
        throw new Error("Enter a URL before fetching.");
      }

      try {
        const html = await fetchPageHtml(url);
        if (gen !== scopeGeneration) {
          return;
        }
        parseHtml(html, url);
      } catch (error) {
        if (gen !== scopeGeneration) {
          return;
        }
        resetResult();
        setBanner(error.message, "warning");
      }
    }),
  );

  const parseHtmlButton = document.querySelector("#parse-html-button");
  parseHtmlButton.addEventListener(
    "click",
    withBusyState(parseHtmlButton, "Parsing…", async () => {
      clearBanner();
      try {
        parseHtml(state.htmlDraft, readCurrentUrl());
      } catch (error) {
        resetResult();
        setBanner(error.message, "error");
      }
    }),
  );

  const directParseButton = document.querySelector("#direct-parse-button");
  directParseButton.addEventListener(
    "click",
    withBusyState(directParseButton, "Parsing…", async () => {
      clearBanner();
      try {
        parseHtml(state.htmlDraft, readCurrentUrl());
      } catch (error) {
        resetResult();
        setBanner(error.message, "error");
      }
    }),
  );

  const parseFileButton = document.querySelector("#parse-file-button");
  parseFileButton.addEventListener(
    "click",
    withBusyState(parseFileButton, "Parsing…", async () => {
      clearBanner();
      if (!state.importedFileContent) {
        throw new Error("Import an HTML file before parsing.");
      }

      try {
        parseHtml(state.importedFileContent, readCurrentUrl());
      } catch (error) {
        resetResult();
        setBanner(error.message, "error");
      }
    }),
  );

  document.querySelector("#use-file-as-draft-button").addEventListener("click", () => {
    if (!state.importedFileContent) {
      setBanner("Import a file first.", "warning");
      return;
    }

    state.htmlDraft = state.importedFileContent;
    syncInputsFromState();
    setMode("html");
    setBanner("Imported file moved into the HTML draft.", "success");
    saveState();
  });

  document.querySelector("#copy-active-button").addEventListener("click", async () => {
    try {
      await copyActiveTab();
    } catch (error) {
      setBanner(error.message, "error");
    }
  });

  document.querySelector("#download-active-button").addEventListener("click", () => {
    try {
      downloadActiveTab();
    } catch (error) {
      setBanner(error.message, "error");
    }
  });

  elements.fileInput.addEventListener("change", async (event) => {
    const [file] = event.target.files || [];
    if (!file) {
      return;
    }

    const gen = scopeGeneration;
    try {
      await importFile(file, gen);
    } catch (error) {
      if (gen === scopeGeneration) {
        setBanner(error.message, "error");
      }
    }
  });

  const dropzone = document.querySelector("#dropzone");
  ["dragenter", "dragover"].forEach((type) => {
    dropzone.addEventListener(type, (event) => {
      event.preventDefault();
      dropzone.classList.add("is-dragging");
    });
  });
  ["dragleave", "drop"].forEach((type) => {
    dropzone.addEventListener(type, (event) => {
      event.preventDefault();
      dropzone.classList.remove("is-dragging");
    });
  });
  dropzone.addEventListener("drop", async (event) => {
    const [file] = event.dataTransfer?.files || [];
    if (!file) {
      return;
    }

    const gen = scopeGeneration;
    try {
      await importFile(file, gen);
    } catch (error) {
      if (gen === scopeGeneration) {
        setBanner(error.message, "error");
      }
    }
  });
}

function restoreFailureBanner(error, detail) {
  return error === "storage-restore-corrupt"
    ? "Your saved draft could not be read (corrupt browser storage). New edits here will not be saved; copy them before you reload or sign out."
    : `Browser storage is unavailable; saved draft could not be restored (${detail}). New edits here will not be saved; copy them before you reload or sign out.`;
}

async function boot() {
  resetDraftState();
  if (window.parent === window) {
    activeStorageKey = UNSCOPED_STORAGE_KEY;
    const restored = restoreState();
    if (!restored.ok) {
      lastRestoreError = { error: restored.error, detail: restored.detail };
      storageRestoreBlocked = true;
    }
  }
  syncInputsFromState({ persist: false });
  wireEvents();
  resetResult();
  setBanner("Loading the WASM parser…", "info");

  try {
    await initDefuddleWasm();
    state.wasmReady = true;
    elements.wasmState.textContent = "Ready";
    setBanner("WASM parser ready.", "success");
  } catch (error) {
    elements.wasmState.textContent = "Failed";
    setBanner(`Failed to initialize the WASM parser: ${error.message}`, "error");
    return;
  }

  if (lastRestoreError !== null) {
    setBanner(restoreFailureBanner(lastRestoreError.error, lastRestoreError.detail), "warning");
  } else if (state.htmlDraft.trim()) {
    setBanner("Restored your previous HTML draft from local storage.", "info");
  }

  if (state.pendingExtensionCapture) {
    try {
      importExtensionCapture(state.pendingExtensionCapture);
      state.pendingExtensionCapture = null;
    } catch (error) {
      resetResult();
      setBanner(error.message, "error");
    }
  }
}

boot();

window.addEventListener("message", (event) => {
  if (event.origin !== window.location.origin || event.source !== window.parent) return;
  const msg = event.data;
  if (!msg || typeof msg !== "object" || msg.source !== "aiworkcell-digestive") return;
  const reply = (ok, error, detail) => {
    event.source?.postMessage(
      { source: "defuddle-rs", type: "ack", requestId: msg.requestId, command: msg.command, ok, ...(error ? { error, detail } : {}) },
      event.origin,
    );
  };
  try {
    const scope = msg.scope;
    if (!scope || typeof scope.sessionId !== "string" || !scope.sessionId) {
      reply(false, "invalid-scope", "Missing sessionId");
      return;
    }
    const nextKey = `${STORAGE_KEY_PREFIX}${scope.sessionId}:${scope.space ?? "shared"}`;
    if (msg.command === "scope") {
      if (nextKey !== activeStorageKey) {
        scopeGeneration += 1;
        activeStorageKey = nextKey;
        const restored = restoreState();
        syncInputsFromState({ persist: false });
        resetResult();
        if (!restored.ok) {
          lastRestoreError = { error: restored.error, detail: restored.detail };
          storageRestoreBlocked = true;
          setBanner(restoreFailureBanner(restored.error, restored.detail), "warning");
          reply(false, restored.error, restored.detail);
          return;
        }
        lastRestoreError = null;
        storageRestoreBlocked = false;
        if (state.htmlDraft.trim()) {
          setBanner("Restored your previous HTML draft from local storage.", "info");
        } else {
          clearBanner();
        }
      } else if (lastRestoreError !== null) {
        reply(false, lastRestoreError.error, lastRestoreError.detail);
        return;
      }
      reply(true);
    } else if (msg.command === "clear") {
      scopeGeneration += 1;
      const failedKeys = [];
      let clearError = null;
      try {
        const sessionPrefix = `${STORAGE_KEY_PREFIX}${scope.sessionId}:`;
        const keysToRemove = [];
        for (let i = 0; i < localStorage.length; i += 1) {
          const key = localStorage.key(i);
          if (key && (key === nextKey || key === UNSCOPED_STORAGE_KEY || key.startsWith(sessionPrefix))) {
            keysToRemove.push(key);
          }
        }
        for (const key of keysToRemove) {
          try {
            localStorage.removeItem(key);
          } catch (err) {
            failedKeys.push(key);
            clearError = err instanceof Error ? err.message : String(err);
          }
        }
      } catch (err) {
        clearError = err instanceof Error ? err.message : String(err);
      }
      activeStorageKey = null;
      lastRestoreError = null;
      storageRestoreBlocked = false;
      resetDraftState();
      syncInputsFromState({ persist: false });
      resetResult();
      if (clearError !== null || failedKeys.length > 0) {
        const detail = failedKeys.length > 0
          ? `Could not remove ${failedKeys.join(", ")}: ${clearError}`
          : `Storage clear failed: ${clearError}`;
        console.error("Failed to clear Defuddle session storage:", detail);
        setBanner(`Draft view cleared, but stored draft may still remain in browser storage (${detail}).`, "error");
        reply(false, "storage-clear-failed", detail);
      } else {
        setBanner("Cleared session draft.", "info");
        reply(true);
      }
    } else {
      reply(false, "unknown-command", `Unknown command: ${String(msg.command)}`);
    }
  } catch (err) {
    reply(false, "internal-error", err instanceof Error ? err.message : String(err));
  }
});
