PRIEXO Download Manager v1.0.0 — Offline Windows 11 Browser Extension
=============================================================================

This offline package works with zero internet connection across Windows 11
browsers. It includes:
  - chromium\               Unpacked MV3 extension (pinned ID: mmcdeiglkbfbicdjboocmhehodogilfl)
  - firefox\                Unpacked MV3 extension for Firefox 140+ / Dev / Nightly / Zen
  - firefox-esr\            Unpacked MV3 extension for Firefox 128 ESR / Waterfox / Floorp / LibreWolf
  - packages\               .zip and .xpi archives for direct / fork installation
  - native-host\            priexo-native-host.exe native messaging bridge
  - Install-Offline-Extension.cmd   One-click offline setup & browser helper

STEP 1 — Register the Windows 11 Native Messaging Bridge (Offline)
------------------------------------------------------------------
Double-click "Install-Offline-Extension.cmd" (or run PRIEXO once).
This registers the offline native messaging bridge ("dev.priexo.host") for:
  Google Chrome, Microsoft Edge, Brave, Opera, Opera GX, Vivaldi, Helium,
  Chromium, Arc, Mozilla Firefox, Zen Browser, Waterfox, LibreWolf, Floorp.

STEP 2 — Add the Offline Extension to Your Windows 11 Browsers
--------------------------------------------------------------
[Chromium Browsers: Chrome, Edge, Brave, Opera, Opera GX, Vivaldi, Helium, Arc]
  1. Open your browser's extensions page:
       Google Chrome  -> chrome://extensions
       Microsoft Edge -> edge://extensions
       Brave          -> brave://extensions
       Opera / GX     -> opera://extensions
       Vivaldi        -> vivaldi://extensions
       Helium / Arc   -> chrome://extensions
  2. Turn ON "Developer mode" (top-right, or left sidebar in Edge).
  3. Click "Load unpacked" and choose the `chromium` folder inside this extension directory.
     (Pinned Extension ID will be: mmcdeiglkbfbicdjboocmhehodogilfl)

  Tip for Opera / Opera GX: you can also drag packages\priexo-chromium.zip
  directly onto opera://extensions while Developer mode is enabled.

[Firefox-Family Browsers: Mozilla Firefox, Zen Browser, Waterfox, LibreWolf, Floorp]
  Option A — Mozilla Firefox Standard Release (Windows 11):
    Mozilla Release requires AMO signing for permanent install; offline mode
    uses Temporary Add-on load:
    1. Open:  about:debugging#/runtime/this-firefox
    2. Click: "Load Temporary Add-on..."
    3. Pick:  manifest.json inside the `firefox` folder of this extension directory.

  Option B — Firefox Developer Edition / Nightly / Zen / Waterfox / Floorp / LibreWolf:
    1. Open about:config and set xpinstall.signatures.required -> false
       (if using a build that supports unsigned offline .xpi side-loading).
    2. Drag and drop the .xpi archive into the browser window:
       - Firefox Dev / Nightly / Zen:   packages\priexo-firefox.xpi
       - Waterfox / Floorp / LibreWolf: packages\priexo-firefox-esr.xpi
    Or load unpacked via about:debugging#/runtime/this-firefox -> manifest.json.

STEP 3 — Verify Connection
--------------------------
Open PRIEXO -> Settings -> Browser integration (or click the PRIEXO extension
toolbar icon). The badge should turn green ("Connected").
