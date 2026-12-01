//! Browser integration: native messaging host registration, embedded offline extension bundle,
//! and status.

use priexo_native_host::registration::{self, Browser, Locations, RegisterOptions};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager};

/// Version of the offline browser extension bundled inside `setup.exe` and `priexo.exe`.
pub const BUNDLED_EXTENSION_VERSION: &str = "1.2.8";

const OFFLINE_EXTENSION_ZIP: &[u8] = include_bytes!("../assets/offline-extension.zip");
const OFFLINE_EXTENSION_SHA: &str = include_str!("../assets/offline-extension.sha256");

fn clean_windows_path(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
}

fn has_offline_bundle(dir: &Path) -> bool {
    dir.join("Install-Offline-Extension.cmd").exists()
        && dir.join("Setup-PRIEXO-Extension.ps1").exists()
        && dir.join("chromium/manifest.json").exists()
        && dir.join("firefox-esr/manifest.json").exists()
}

fn offline_extract_dir() -> PathBuf {
    priexo_core::paths::data_dir().join("extension")
}

fn copy_file_tolerant(src: &Path, dst: &Path) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::copy(src, dst) {
        Ok(_) => Ok(()),
        Err(_) if dst.file_name().and_then(|n| n.to_str()) == Some("priexo-native-host.exe") && dst.exists() => {
            // A browser currently holds an open handle on priexo-native-host.exe.
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn merge_dir_tolerant(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            merge_dir_tolerant(&entry.path(), &to)?;
        } else {
            copy_file_tolerant(&entry.path(), &to)?;
        }
    }
    Ok(())
}

fn extract_offline_archive_into(bytes: &[u8], sha: &str, dst: &Path) -> std::io::Result<()> {
    static EXTRACT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = EXTRACT.lock().unwrap_or_else(|e| e.into_inner());
    let stamp = sha.trim();
    let stamp_file = dst.join(".offline-sha256");
    if has_offline_bundle(dst)
        && std::fs::read_to_string(&stamp_file).ok().as_deref().map(str::trim) == Some(stamp)
    {
        return Ok(());
    }

    let staging = dst.with_extension("staging");
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;

    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let Some(rel) = entry.enclosed_name().map(PathBuf::from) else {
            continue;
        };
        let target = staging.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&target)?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut buf = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut buf)?;
        std::fs::write(&target, &buf)?;
    }

    if dst.exists() {
        if std::fs::remove_dir_all(dst).is_ok() {
            std::fs::rename(&staging, dst)?;
        } else {
            merge_dir_tolerant(&staging, dst)?;
            let _ = std::fs::remove_dir_all(&staging);
        }
    } else {
        std::fs::rename(&staging, dst)?;
    }
    let _ = std::fs::write(&stamp_file, format!("{stamp}\n"));
    Ok(())
}

fn ensure_extracted_default() -> Option<PathBuf> {
    let dir = offline_extract_dir();
    match extract_offline_archive_into(OFFLINE_EXTENSION_ZIP, OFFLINE_EXTENSION_SHA, &dir) {
        Ok(()) => Some(clean_windows_path(dir)),
        Err(e) => {
            tracing::warn!("could not unpack embedded browser extension bundle: {e}");
            has_offline_bundle(&dir).then(|| clean_windows_path(dir))
        }
    }
}

fn record_current_app_path() {
    if let Ok(exe) = std::env::current_exe() {
        let clean = clean_windows_path(exe);
        let data = priexo_core::paths::data_dir();
        let _ = std::fs::create_dir_all(&data);
        let path_file = data.join("app-path");
        let target = clean.to_string_lossy();
        if std::fs::read_to_string(&path_file).ok().as_deref() != Some(target.as_ref()) {
            let _ = std::fs::write(&path_file, target.as_bytes());
        }
    }
}

/// Ensures the offline extension folder (and standalone native host copy) exist on disk and
/// points `<data dir>/app-path` to this executable.
pub fn ensure_offline_extension_ready(app: &AppHandle) {
    record_current_app_path();
    let _ = extension_dir(app);
    let _ = host_path();
}

/// The host executable shipped next to the app binary.
pub fn bundled_host_path() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    let name = if cfg!(windows) {
        "priexo-native-host.exe"
    } else {
        "priexo-native-host"
    };
    exe.parent()
        .map(|d| d.join(name))
        .unwrap_or_else(|| PathBuf::from(name))
}

/// Host path that browsers should launch.
/// * AppImage: mount point changes on every run, so the host is copied to `<data dir>/bin/`.
/// * Standalone Windows `priexo.exe`: if `priexo-native-host.exe` isn't next to `priexo.exe`,
///   unpack the copy embedded inside `priexo.exe` into `<data dir>/bin/priexo-native-host.exe`.
pub fn host_path() -> PathBuf {
    let bundled = bundled_host_path();
    if let Some(appimage) = std::env::var_os("APPIMAGE") {
        let data = priexo_core::paths::data_dir();
        let stable = data.join("bin").join("priexo-native-host");
        let copy = || -> std::io::Result<()> {
            std::fs::create_dir_all(data.join("bin"))?;
            let needs_copy = std::fs::metadata(&stable).map(|m| m.len()).ok()
                != std::fs::metadata(&bundled).map(|m| m.len()).ok();
            if needs_copy {
                let tmp = stable.with_extension("tmp");
                std::fs::copy(&bundled, &tmp)?;
                std::fs::rename(&tmp, &stable)?;
            }
            std::fs::write(data.join("app-path"), appimage.to_string_lossy().as_bytes())
        };
        match copy() {
            Ok(()) => return stable,
            Err(e) => tracing::warn!("could not install stable native host copy: {e}"),
        }
    }
    #[cfg(windows)]
    if !bundled.exists() {
        record_current_app_path();
        if let Some(ext_dir) = ensure_extracted_default() {
            let embedded_host = ext_dir.join("native-host").join("priexo-native-host.exe");
            if embedded_host.exists() {
                let data = priexo_core::paths::data_dir();
                let bin_dir = data.join("bin");
                let stable = bin_dir.join("priexo-native-host.exe");
                let needs_copy = std::fs::metadata(&stable).map(|m| m.len()).ok()
                    != std::fs::metadata(&embedded_host).map(|m| m.len()).ok();
                if needs_copy {
                    let _ = std::fs::create_dir_all(&bin_dir);
                    if copy_file_tolerant(&embedded_host, &stable).is_ok() && stable.exists() {
                        return clean_windows_path(stable);
                    }
                } else if stable.exists() {
                    return clean_windows_path(stable);
                }
            }
        }
    }
    bundled
}

#[cfg(windows)]
fn register_extra_vendor_keys() {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let manifests = priexo_core::paths::data_dir().join("native-messaging");
    let chromium = manifests.join("dev.priexo.host.chromium.json");
    let firefox = manifests.join("dev.priexo.host.firefox.json");
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    for (subkey, target) in [
        (r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\dev.priexo.host", &chromium),
        (r"Software\Vivaldi\NativeMessagingHosts\dev.priexo.host", &chromium),
        (r"Software\Opera Software\NativeMessagingHosts\dev.priexo.host", &chromium),
        (r"Software\Waterfox\NativeMessagingHosts\dev.priexo.host", &firefox),
        (r"Software\LibreWolf\NativeMessagingHosts\dev.priexo.host", &firefox),
    ] {
        if target.exists()
            && let Ok((key, _)) = hkcu.create_subkey(subkey)
        {
            let _ = key.set_value("", &target.to_string_lossy().as_ref());
        }
    }
}

/// Register the host for every supported browser (idempotent).
pub fn register() -> Result<serde_json::Value, String> {
    let host = host_path();
    if !host.exists() {
        return Err(format!("Native host not found at {}", host.display()));
    }
    registration::register(&RegisterOptions::new(&host)).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    register_extra_vendor_keys();
    Ok(status())
}

pub fn status() -> serde_json::Value {
    let host = host_path();
    let browsers = registration::status(&Browser::ALL, &host, &Locations::default());
    serde_json::json!({
        "hostPath": host,
        "hostExists": host.exists(),
        "browsers": browsers,
        "extensionId": priexo_native_host::CHROME_EXTENSION_ID,
        "firefoxExtensionId": priexo_native_host::FIREFOX_EXTENSION_ID,
    })
}

/// Folder with the unpacked offline extension builds, packages, and helper scripts.
pub fn extension_dir(app: &AppHandle) -> Option<PathBuf> {
    if let Ok(res) = app.path().resource_dir() {
        let bundled = res.join("extension");
        if has_offline_bundle(&bundled) {
            return Some(clean_windows_path(bundled));
        }
    }
    if cfg!(debug_assertions) {
        let dev = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../offline-extension");
        if has_offline_bundle(&dev) {
            return Some(clean_windows_path(dev.canonicalize().unwrap_or(dev)));
        }
    }
    ensure_extracted_default()
}

/// Folder containing `priexo-chromium.zip`, `priexo-firefox.xpi`, and `priexo-firefox-esr.xpi`.
pub fn extension_packages_dir(app: &AppHandle) -> Option<PathBuf> {
    extension_dir(app)
        .map(|d| d.join("packages"))
        .filter(|d| d.exists())
        .map(clean_windows_path)
}

/// Launches the interactive offline browser extension installer (`Setup-PRIEXO-Extension.ps1`)
/// after ensuring the embedded bundle is extracted and native messaging is registered.
pub fn launch_offline_extension_installer(app: &AppHandle) -> Result<PathBuf, String> {
    ensure_offline_extension_ready(app);
    let _ = register();
    let dir = extension_dir(app)
        .ok_or_else(|| "Offline extension bundle could not be found or extracted".to_string())?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        let ps1 = dir.join("Setup-PRIEXO-Extension.ps1");
        let exe = std::env::current_exe()
            .map(clean_windows_path)
            .unwrap_or_else(|_| PathBuf::from("priexo.exe"));
        if !ps1.exists() {
            return Err(format!("Installer script missing at {}", ps1.display()));
        }
        std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                &ps1.to_string_lossy(),
                "-AppPath",
                &exe.to_string_lossy(),
            ])
            .current_dir(&dir)
            .creation_flags(CREATE_NEW_CONSOLE)
            .spawn()
            .map_err(|e| format!("Could not launch offline extension setup: {e}"))?;
        return Ok(dir);
    }
    #[cfg(not(windows))]
    {
        let _ = app;
        Err("Offline Windows installer is only available on Windows".to_string())
    }
}

/// The folder a user picks in the browser's "Load unpacked" dialog (`.../extension/chromium`,
/// or the Firefox build), as a plain path that can be pasted into a file dialog.
pub fn extension_folder(app: &AppHandle, firefox: bool) -> Option<PathBuf> {
    let sub = if firefox { "firefox" } else { "chromium" };
    let dir = extension_dir(app)?.join(sub);
    let dir = match extension_copy_root() {
        Some(root) => {
            let copy = root.join(sub);
            match sync_dir(&dir, &copy) {
                Ok(()) => copy,
                Err(e) => {
                    tracing::warn!("could not copy the extension to {}: {e}", copy.display());
                    dir
                }
            }
        }
        None => dir,
    };
    Some(clean_windows_path(dir))
}

/// Where the browser loads the extension from when not straight from the app's resources:
/// * macOS: a folder inside Priexo.app can't be picked comfortably in the browser's file dialog;
/// * AppImage: the resources sit under the AppImage's mount point (`/tmp/.mount_XXXXXX`), which
///   changes on every run, so the browser would lose the extension once Priexo restarts.
///
/// Both keep a copy in the data dir that the app refreshes when an update changes it.
fn extension_copy_root() -> Option<PathBuf> {
    let copy = cfg!(target_os = "macos")
        || (cfg!(target_os = "linux") && std::env::var_os("APPIMAGE").is_some());
    copy.then(|| priexo_core::paths::data_dir().join("extension"))
}

/// Refresh the extension copies that exist (see `extension_copy_root`) on every start, so an
/// update brings the new extension along (the browser loads it on its next start).
pub fn refresh_extension_copies(app: &AppHandle) {
    let Some(root) = extension_copy_root() else {
        return;
    };
    for firefox in [false, true] {
        let sub = if firefox { "firefox" } else { "chromium" };
        if root.join(sub).exists() {
            let _ = extension_folder(app, firefox);
        }
    }
}

/// Starts (or focuses) the browser with a new window. Browsers refuse to open their internal
/// pages (`chrome://extensions`) from the command line, so the UI copies that address for the
/// user to paste.
pub fn open_browser(browser: &str) -> Result<(), String> {
    launch(browser, None).map_err(|e| format!("Could not start the browser: {e}"))
}

/// Priexo's extension in the Chrome Web Store (Chrome, Edge, Brave, Opera, Vivaldi, Chromium).
pub const EXTENSION_STORE_URL: &str = "https://chromewebstore.google.com/detail/priexo-download-manager/mmcdeiglkbfbicdjboocmhehodogilfl";

/// Priexo's add-on in Firefox Add-ons (Firefox, Zen, Waterfox).
pub const FIREFOX_ADDON_URL: &str =
    "https://addons.mozilla.org/firefox/addon/priexo-download-manager/";

/// Where `browser` gets Priexo's extension: Firefox Add-ons for Firefox, Zen and Waterfox, else the Chrome
/// Web Store.
pub fn store_url(browser: &str) -> &'static str {
    if matches!(browser, "firefox" | "zen" | "waterfox") {
        FIREFOX_ADDON_URL
    } else {
        EXTENSION_STORE_URL
    }
}

/// Opens the extension's store page in `browser`.
pub fn open_extension_store(browser: &str) -> Result<(), String> {
    launch(browser, Some(store_url(browser)))
        .map_err(|e| format!("Could not start the browser: {e}"))
}

#[cfg(windows)]
fn launch(browser: &str, url: Option<&str>) -> std::io::Result<()> {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    // Browsers register their executable under "App Paths" (what the Run dialog uses).
    let app_path = |exe: &str| {
        let key = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{exe}");
        [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
            .into_iter()
            .find_map(|root| {
                let v: String = RegKey::predef(root)
                    .open_subkey(&key)
                    .ok()?
                    .get_value("")
                    .ok()?;
                let p = PathBuf::from(v.trim_matches('"'));
                p.exists().then_some(p)
            })
    };
    let under = |var: &str, rel: &str| {
        std::env::var_os(var)
            .map(|d| PathBuf::from(d).join(rel))
            .filter(|p| p.exists())
    };
    let path = match browser {
        // Helium registers no App Paths (its chrome.exe would clash with Chrome's): it installs
        // to imput\Helium\Application (imputnet/helium-windows installer/helium.nsi).
        "helium" => under("LOCALAPPDATA", r"imput\Helium\Application\chrome.exe")
            .or_else(|| under("ProgramFiles", r"imput\Helium\Application\chrome.exe")),
        "zen" => app_path("zen.exe").or_else(|| under("ProgramFiles", r"Zen Browser\zen.exe")),
        "edge" => app_path("msedge.exe"),
        "brave" => app_path("brave.exe"),
        "vivaldi" => app_path("vivaldi.exe"),
        "opera" => app_path("opera.exe"),
        "firefox" => app_path("firefox.exe"),
        "waterfox" => {
            app_path("waterfox.exe").or_else(|| under("ProgramFiles", r"Waterfox\waterfox.exe"))
        }
        _ => app_path("chrome.exe"),
    }
    .ok_or_else(|| std::io::Error::other(format!("{browser} is not installed")))?;
    std::process::Command::new(path)
        .args(url)
        .spawn()
        .map(|_| ())
}

#[cfg(target_os = "macos")]
fn launch(browser: &str, url: Option<&str>) -> std::io::Result<()> {
    let apps: &[&str] = match browser {
        "edge" => &["Microsoft Edge"],
        "brave" => &["Brave Browser"],
        "vivaldi" => &["Vivaldi"],
        "opera" => &["Opera"],
        "chromium" => &["Chromium"],
        "helium" => &["Helium"],
        "firefox" => &["Firefox"],
        "waterfox" => &["Waterfox"],
        // Zen.app (older releases: "Zen Browser.app").
        "zen" => &["Zen", "Zen Browser"],
        _ => &["Google Chrome"],
    };
    for &app in apps {
        let status = std::process::Command::new("open")
            .args(["-a", app])
            .args(url)
            .status()?;
        if status.success() {
            return Ok(());
        }
    }
    Err(std::io::Error::other(format!("{browser} not found")))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn launch(browser: &str, url: Option<&str>) -> std::io::Result<()> {
    let candidates: &[&str] = match browser {
        "edge" => &["microsoft-edge", "microsoft-edge-stable"],
        "brave" => &["brave-browser", "brave"],
        "vivaldi" => &["vivaldi", "vivaldi-stable"],
        "opera" => &["opera"],
        "chromium" => &["chromium", "chromium-browser"],
        "helium" => &["helium", "helium-browser"],
        "firefox" => &["firefox"],
        "waterfox" => &["waterfox", "waterfox-g"],
        "zen" => &["zen-browser", "zen"],
        _ => &["google-chrome", "google-chrome-stable"],
    };
    let mut last = std::io::Error::from(std::io::ErrorKind::NotFound);
    for exe in candidates {
        match std::process::Command::new(exe)
            .args(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                // Reap it (a browser that hands the URL to a running instance exits at once).
                std::thread::spawn(move || child.wait());
                return Ok(());
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Mirrors `src` into `dst` when the extension build differs (new app version).
fn sync_dir(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    // The start-up refresh and the setup screen may sync at the same time.
    static SYNC: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = SYNC.lock().unwrap_or_else(|e| e.into_inner());
    let stamp = |d: &std::path::Path| {
        ["manifest.json", "background.js"].map(|f| std::fs::read(d.join(f)).ok())
    };
    let current = stamp(src);
    if current[0].is_some() && current == stamp(dst) {
        return Ok(());
    }
    let tmp = dst.with_extension("tmp");
    let _ = std::fs::remove_dir_all(&tmp);
    copy_dir(src, &tmp)?;
    let _ = std::fs::remove_dir_all(dst);
    std::fs::rename(&tmp, dst)
}

fn copy_dir(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

fn extension_prompt_flag_path() -> PathBuf {
    priexo_core::paths::data_dir().join("extension-prompt-pending")
}

/// True when `setup.exe` recently completed installation and queued a startup browser extension prompt.
pub fn extension_prompt_pending() -> bool {
    extension_prompt_flag_path().exists()
}

/// Clears the post-install browser extension prompt flag once the prompt has been answered.
pub fn clear_extension_prompt_pending() {
    let _ = std::fs::remove_file(extension_prompt_flag_path());
}

#[cfg(test)]
mod tests {
    use super::{
        BUNDLED_EXTENSION_VERSION, EXTENSION_STORE_URL, FIREFOX_ADDON_URL, OFFLINE_EXTENSION_SHA,
        OFFLINE_EXTENSION_ZIP, extract_offline_archive_into, store_url, sync_dir,
    };
    use std::fs;
    use std::path::Path;

    #[test]
    fn bundled_extension_version_matches_package_json() {
        let raw = include_str!("../../../extension/package.json");
        let parsed: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed["version"].as_str(), Some(BUNDLED_EXTENSION_VERSION));
    }

    #[test]
    fn embedded_offline_bundle_extracts_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("extension");
        extract_offline_archive_into(OFFLINE_EXTENSION_ZIP, OFFLINE_EXTENSION_SHA, &dst).unwrap();
        for rel in [
            "Install-Offline-Extension.cmd",
            "Setup-PRIEXO-Extension.ps1",
            "README.txt",
            "chromium/manifest.json",
            "chromium/icons/icon-128.png",
            "firefox/manifest.json",
            "firefox-esr/manifest.json",
            "packages/priexo-chromium.zip",
            "packages/priexo-firefox.xpi",
            "packages/priexo-firefox-esr.xpi",
            "native-host/priexo-native-host.exe",
        ] {
            assert!(dst.join(rel).exists(), "missing extracted asset: {rel}");
        }
        let esr: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dst.join("firefox-esr/manifest.json")).unwrap())
                .unwrap();
        assert_eq!(
            esr["browser_specific_settings"]["gecko"]["strict_min_version"].as_str(),
            Some("128.0")
        );
    }

    #[test]
    fn firefox_and_zen_get_firefox_add_ons() {
        assert_eq!(store_url("firefox"), FIREFOX_ADDON_URL);
        assert_eq!(store_url("zen"), FIREFOX_ADDON_URL);
        assert_eq!(store_url("waterfox"), FIREFOX_ADDON_URL);
        for b in [
            "chrome", "edge", "brave", "opera", "vivaldi", "helium", "chromium",
        ] {
            assert_eq!(store_url(b), EXTENSION_STORE_URL, "{b}");
        }
    }

    fn write_build(dir: &Path, version: &str, icon: &str) {
        fs::create_dir_all(dir.join("icons")).unwrap();
        fs::write(
            dir.join("manifest.json"),
            format!(r#"{{"version":"{version}"}}"#),
        )
        .unwrap();
        fs::write(dir.join("background.js"), format!("// {version}")).unwrap();
        fs::write(dir.join("icons").join(icon), "png").unwrap();
    }

    fn version(dir: &Path) -> String {
        fs::read_to_string(dir.join("manifest.json")).unwrap()
    }

    /// An AppImage is mounted at a new `/tmp/.mount_XXXXXX` on every run and unmounted on exit.
    /// The folder the browser loads the extension from has to outlive the mount, stay put
    /// across runs and pick up the extension of an updated AppImage.
    #[test]
    fn extension_copy_outlives_the_mount_and_follows_updates() {
        let tmp = tempfile::tempdir().unwrap();
        let mount = |id: &str| {
            tmp.path()
                .join(format!(".mount_{id}/usr/lib/Priexo/extension/chromium"))
        };
        let copy = tmp.path().join("data/extension/chromium");

        write_build(&mount("aaaaaa"), "1.0.4", "old.png");
        sync_dir(&mount("aaaaaa"), &copy).unwrap();
        fs::remove_dir_all(tmp.path().join(".mount_aaaaaa")).unwrap();
        assert_eq!(version(&copy), r#"{"version":"1.0.4"}"#);
        assert!(copy.join("background.js").exists() && copy.join("icons/old.png").exists());

        // Next run of the same AppImage: the copy is left as it is.
        write_build(&mount("bbbbbb"), "1.0.4", "old.png");
        fs::write(copy.join("untouched"), "").unwrap();
        sync_dir(&mount("bbbbbb"), &copy).unwrap();
        assert!(copy.join("untouched").exists());

        // Updated AppImage: the copy becomes the new build, without the files it dropped.
        write_build(&mount("cccccc"), "1.0.5", "new.png");
        sync_dir(&mount("cccccc"), &copy).unwrap();
        assert_eq!(version(&copy), r#"{"version":"1.0.5"}"#);
        assert!(copy.join("icons/new.png").exists());
        assert!(!copy.join("icons/old.png").exists() && !copy.join("untouched").exists());
        assert!(!copy.with_extension("tmp").exists());
    }
}
