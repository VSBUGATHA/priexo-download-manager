Priexo browser extension
=======================

  Chrome / Edge / Brave / Opera / Vivaldi / Helium / Chromium
    Add it from the Chrome Web Store (it updates by itself):
    https://chromewebstore.google.com/detail/priexo-download-manager/mmcdeiglkbfbicdjboocmhehodogilfl
    Click "Add to Chrome" (Brave: "Add to Brave"), then "Add extension".
    Added Priexo by hand before? Remove that copy on chrome://extensions first.

  Firefox / Zen (Priexo isn't in Firefox Add-ons yet)
    about:debugging#/runtime/this-firefox -> "Load Temporary Add-on" -> manifest.json
    in the `firefox` folder Priexo shows in Settings -> Browser integration:

      deb / rpm   /usr/lib/Priexo/extension
      AppImage    ~/.local/share/priexo/extension (Priexo copies it there: the AppImage's own
                  files move to a new place every time it starts)

    or priexo-firefox.zip from the release page, unzipped into a folder that stays.

Priexo registers its native messaging host automatically. Open Priexo -> Settings ->
Browser integration to check the status or repair it with one click.
