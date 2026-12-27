# Defuddle RS Browser Extension

This extension captures the full HTML of the active browser tab, opens it in the Defuddle RS extension UI, and sends it to a user-named AI Workcell console origin only when the user clicks **Send to Console**.

## Browser compatibility

- **Chromium-based browsers** (Chrome, Edge, Brave, Arc): supported (Manifest V3 `side_panel` and `background.service_worker`).
- **Firefox**: not supported by this manifest as packaged, because it uses Chromium's MV3 `side_panel` and `background.service_worker` without `browser_specific_settings.gecko` or `background.scripts`.

## Install unpacked in Chromium

1. Unzip the downloaded extension archive to a local folder.
2. Open `chrome://extensions`.
3. Enable **Developer mode**.
4. Click **Load unpacked**.
5. Select the extracted folder containing `manifest.json`.

## Capture and send to AI Workcell

1. In AI Workcell, open **Digestive system** and click **Pair extension**.
2. Open the webpage tab you want to capture.
3. Open the `Defuddle RS Capture` side panel (or `chrome-extension://<id>/panel.html`) and click **Capture Active Tab**.
4. Enter the exact **Console origin** (for example `https://console.example.com`) and paste the session **Pairing code**.
5. Click **Send to Console**. Nothing is sent automatically; delivery targets only the origin you named and only succeeds in the matching signed-in session and space.

## Local development

After rebuilding the Rust WASM package, refresh the extension bundle with:

```bash
npm run build:extension
```
