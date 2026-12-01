// Assembles the full Windows offline browser extension package into `offline-extension/`
// (used by Tauri NSIS bundle resources -> `$INSTDIR\extension\`) and packs a single
// deterministic archive at `app/src-tauri/assets/offline-extension.zip` (embedded into `priexo.exe`).
import { createHash } from "node:crypto";
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { crc32, deflateRawSync } from "node:zlib";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const extBuild = join(root, "extension", "build");
const chromiumSrc = join(extBuild, "chromium");
const firefoxSrc = join(extBuild, "firefox");

if (!existsSync(join(chromiumSrc, "manifest.json")) || !existsSync(join(firefoxSrc, "manifest.json"))) {
  throw new Error("extension/build/{chromium,firefox} missing — run node build.mjs in extension/ first.");
}

const outRoot = join(root, "offline-extension");
rmSync(outRoot, { recursive: true, force: true });
mkdirSync(outRoot, { recursive: true });

function copyDir(from, to) {
  mkdirSync(to, { recursive: true });
  for (const name of readdirSync(from)) {
    const s = join(from, name);
    const d = join(to, name);
    if (statSync(s).isDirectory()) copyDir(s, d);
    else copyFileSync(s, d);
  }
}

function listFiles(dir, base = dir) {
  return readdirSync(dir).flatMap((name) => {
    const p = join(dir, name);
    return statSync(p).isDirectory() ? listFiles(p, base) : [relative(base, p).split("\\").join("/")];
  });
}

function zipDir(dir, outFile) {
  mkdirSync(dirname(outFile), { recursive: true });
  const locals = [];
  const centrals = [];
  let offset = 0;
  const dosTime = 0x0000;
  const dosDate = ((2026 - 1980) << 9) | (1 << 5) | 1;
  for (const name of listFiles(dir).sort()) {
    const data = readFileSync(join(dir, name));
    const comp = deflateRawSync(data, { level: 9 });
    const crc = crc32(data) >>> 0;
    const nameBuf = Buffer.from(name, "utf8");
    const lh = Buffer.alloc(30);
    lh.writeUInt32LE(0x04034b50, 0);
    lh.writeUInt16LE(20, 4);
    lh.writeUInt16LE(0x0800, 6);
    lh.writeUInt16LE(8, 8);
    lh.writeUInt16LE(dosTime, 10);
    lh.writeUInt16LE(dosDate, 12);
    lh.writeUInt32LE(crc, 14);
    lh.writeUInt32LE(comp.length, 18);
    lh.writeUInt32LE(data.length, 22);
    lh.writeUInt16LE(nameBuf.length, 26);
    lh.writeUInt16LE(0, 28);
    locals.push(lh, nameBuf, comp);

    const ch = Buffer.alloc(46);
    ch.writeUInt32LE(0x02014b50, 0);
    ch.writeUInt16LE(20, 4);
    ch.writeUInt16LE(20, 6);
    ch.writeUInt16LE(0x0800, 8);
    ch.writeUInt16LE(8, 10);
    ch.writeUInt16LE(dosTime, 12);
    ch.writeUInt16LE(dosDate, 14);
    ch.writeUInt32LE(crc, 16);
    ch.writeUInt32LE(comp.length, 20);
    ch.writeUInt32LE(data.length, 24);
    ch.writeUInt16LE(nameBuf.length, 28);
    ch.writeUInt32LE(offset, 42);
    centrals.push(ch, nameBuf);
    offset += lh.length + nameBuf.length + comp.length;
  }
  const central = Buffer.concat(centrals);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(centrals.length / 2, 8);
  end.writeUInt16LE(centrals.length / 2, 10);
  end.writeUInt32LE(central.length, 12);
  end.writeUInt32LE(offset, 16);
  writeFileSync(outFile, Buffer.concat([...locals, central, end]));
}

// 1. Copy chromium & firefox (with refreshed Liquid Glass icons) + build firefox-esr (128 ESR min).
const chromiumDst = join(outRoot, "chromium");
const firefoxDst = join(outRoot, "firefox");
const firefoxEsrDst = join(outRoot, "firefox-esr");
copyDir(chromiumSrc, chromiumDst);
copyDir(firefoxSrc, firefoxDst);
copyDir(firefoxSrc, firefoxEsrDst);

const esrManifestPath = join(firefoxEsrDst, "manifest.json");
const esrManifest = JSON.parse(readFileSync(esrManifestPath, "utf8"));
esrManifest.browser_specific_settings ??= {};
esrManifest.browser_specific_settings.gecko ??= {};
esrManifest.browser_specific_settings.gecko.strict_min_version = "128.0";
writeFileSync(esrManifestPath, JSON.stringify(esrManifest, null, 2) + "\n");

// 2. Build packages/*.zip & *.xpi (and refresh extension/build/*.zip to include Liquid Glass icons).
const pkgDir = join(outRoot, "packages");
mkdirSync(pkgDir, { recursive: true });
const chromiumZip = join(pkgDir, "priexo-chromium.zip");
const firefoxXpi = join(pkgDir, "priexo-firefox.xpi");
const firefoxEsrXpi = join(pkgDir, "priexo-firefox-esr.xpi");
zipDir(chromiumDst, chromiumZip);
zipDir(firefoxDst, firefoxXpi);
zipDir(firefoxEsrDst, firefoxEsrXpi);
copyFileSync(chromiumZip, join(extBuild, "priexo-chromium.zip"));
copyFileSync(firefoxXpi, join(extBuild, "priexo-firefox.zip"));

// 3. Copy bundled priexo-native-host.exe sidecar (when built on Windows).
const hostCandidates = [
  join(root, "app", "src-tauri", "binaries", "priexo-native-host-x86_64-pc-windows-msvc.exe"),
  join(root, "target", "x86_64-pc-windows-msvc", "release", "priexo-native-host.exe"),
  join(root, "target", "release", "priexo-native-host.exe"),
];
const hostSrc = hostCandidates.find((p) => existsSync(p));
if (!hostSrc) {
  throw new Error("priexo-native-host sidecar binary not found; run npm run build:sidecar first.");
}
const nativeHostDir = join(outRoot, "native-host");
mkdirSync(nativeHostDir, { recursive: true });
copyFileSync(hostSrc, join(nativeHostDir, "priexo-native-host.exe"));

// 4. Copy Windows offline setup helper & README.
const winPkg = join(root, "packaging", "windows");
copyFileSync(join(winPkg, "Install-Offline-Extension.cmd"), join(outRoot, "Install-Offline-Extension.cmd"));
copyFileSync(join(winPkg, "Setup-PRIEXO-Extension.ps1"), join(outRoot, "Setup-PRIEXO-Extension.ps1"));
copyFileSync(join(winPkg, "EXTENSION-README.txt"), join(outRoot, "README.txt"));

// 5. Pack the complete offline-extension directory for embedding in priexo.exe.
const tauriAssets = join(root, "app", "src-tauri", "assets");
const embeddedZip = join(tauriAssets, "offline-extension.zip");
zipDir(outRoot, embeddedZip);
const digest = createHash("sha256").update(readFileSync(embeddedZip)).digest("hex");
writeFileSync(join(tauriAssets, "offline-extension.sha256"), digest + "\n");

console.log(`Prepared offline-extension/ (${listFiles(outRoot).length} files) and ${embeddedZip} (${statSync(embeddedZip).size} bytes, sha256=${digest.slice(0, 12)})`);
