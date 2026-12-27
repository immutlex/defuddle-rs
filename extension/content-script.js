chrome.runtime.onMessage.addListener((message, sender, sendResponse) => {
  if (!message || typeof message !== "object" || !sender || sender.id !== chrome.runtime.id) {
    return undefined;
  }

  if (message.type === "DEFUDDLE_CAPTURE_PAGE") {
    sendResponse({
      ok: true,
      payload: {
        html: document.documentElement ? document.documentElement.outerHTML : "",
        url: window.location.href,
        title: document.title || "",
        capturedAt: new Date().toISOString(),
      },
    });
    return true;
  }

  if (message.type === "DEFUDDLE_DELIVER_CAPTURE") {
    if (
      typeof message.consoleOrigin !== "string" ||
      window.location.origin !== message.consoleOrigin
    ) {
      sendResponse({ ok: false, error: "Console origin mismatch." });
      return true;
    }
    if (typeof message.pairingToken !== "string" || !message.pairingToken) {
      sendResponse({ ok: false, error: "Missing pairing token." });
      return true;
    }
    if (
      !message.payload ||
      typeof message.payload !== "object" ||
      typeof message.payload.html !== "string"
    ) {
      sendResponse({ ok: false, error: "Invalid capture payload." });
      return true;
    }
    if (document.documentElement?.dataset?.defuddleCapture !== "ready") {
      sendResponse({
        ok: false,
        error: "Open the Digestive tab in this console before sending a capture.",
      });
      return true;
    }

    const requestId = crypto.randomUUID();
    let settled = false;
    const finish = (response) => {
      if (settled) {
        return;
      }
      settled = true;
      window.removeEventListener("message", onReply);
      window.removeEventListener("pagehide", onLeave);
      sendResponse(response);
    };
    const onReply = (event) => {
      if (event.source !== window || event.origin !== message.consoleOrigin) {
        return;
      }
      const reply = event.data;
      if (
        !reply ||
        typeof reply !== "object" ||
        reply.source !== "aiworkcell-digestive-capture" ||
        reply.type !== "DEFUDDLE_IMPORT_CAPTURE_RESULT" ||
        reply.requestId !== requestId
      ) {
        return;
      }
      if (reply.ok === true) {
        finish({ ok: true });
      } else {
        finish({
          ok: false,
          error:
            typeof reply.error === "string" && reply.error
              ? reply.error
              : "The console refused the capture.",
        });
      }
    };
    const onLeave = () => {
      finish({ ok: false, error: "The console tab closed or navigated before answering." });
    };

    window.addEventListener("message", onReply);
    window.addEventListener("pagehide", onLeave);
    window.postMessage(
      {
        source: "defuddle-rs-extension",
        type: "DEFUDDLE_IMPORT_CAPTURE",
        requestId,
        consoleOrigin: message.consoleOrigin,
        token: message.pairingToken,
        payload: {
          html: message.payload.html,
          url: typeof message.payload.url === "string" ? message.payload.url : "",
          title: typeof message.payload.title === "string" ? message.payload.title : "",
          capturedAt: typeof message.payload.capturedAt === "string" ? message.payload.capturedAt : "",
        },
      },
      message.consoleOrigin,
    );
    return true;
  }

  return undefined;
});
