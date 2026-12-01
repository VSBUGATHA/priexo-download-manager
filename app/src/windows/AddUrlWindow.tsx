import { useEffect, useRef, useState } from "react";
import { TextField } from "../components/Controls";
import { LogoMark } from "../components/LogoMark";
import { NetworkPills, useNetworks } from "../components/Networks";
import { WindowFrame } from "../components/WindowFrame";
import { Icon } from "../design/icons";
import { api, inTauri, type TorrentSource } from "../lib/api";
import { t } from "../lib/i18n";
import { bytesToBase64, isTorrentLink, looksLikeUrl } from "../lib/present";
import { hexEncode } from "../lib/route";
import { pickFile, readClipboardText, win } from "../lib/win";

function normalizeInput(raw: string): string {
  return raw.trim().replace(/^"(.*)"$/, "$1").trim();
}

export default function AddUrlWindow() {
  const [url, setUrl] = useState("");
  const [auth, setAuth] = useState(false);
  const [user, setUser] = useState("");
  const [pass, setPass] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [interfaces, setInterfaces] = useState<string[] | null>(null);
  const [streams, setStreams] = useState<number | null>(null);
  const networks = useNetworks();
  const [uploadedTorrent, setUploadedTorrent] = useState<TorrentSource | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);

  useEffect(() => {
    void readClipboardText().then((text) => {
      const v = normalizeInput(text);
      if (looksLikeUrl(v)) setUrl((cur) => cur || v);
    });
  }, []);

  const cleaned = normalizeInput(url);
  // A Hugging Face model's name ("Qwen/Qwen3-8B") opens the model window.
  const model = /^(datasets\/)?[A-Za-z0-9][\w-]*\/[\w.-]+$/.test(cleaned);
  const valid = !!uploadedTorrent || model || looksLikeUrl(cleaned) || /^ftps?:\/\//i.test(cleaned);
  const torrent = !!uploadedTorrent || isTorrentLink(cleaned);

  const browseTorrent = async () => {
    setError("");
    if (inTauri) {
      await win.setAlwaysOnTop(false).catch(() => undefined);
      const path = await pickFile([
        { name: t("Torrent files"), extensions: ["torrent"] },
        { name: t("All files"), extensions: ["*"] },
      ]);
      if (path) {
        setUploadedTorrent(null);
        setUrl(path);
      }
      return;
    }
    fileInputRef.current?.click();
  };

  const onFilePicked = async (file: File | undefined) => {
    if (!file) return;
    setError("");
    const value = bytesToBase64(new Uint8Array(await file.arrayBuffer()));
    setUploadedTorrent({ type: "file", value });
    setUrl(file.name);
  };

  const submit = async () => {
    if (!valid || busy) return;
    setBusy(true);
    setError("");
    try {
      if (uploadedTorrent) {
        const meta = await api.inspectTorrent(uploadedTorrent);
        await api.addTorrent({ source: uploadedTorrent, name: meta.name, size: meta.totalSize });
      } else if (model) {
        await api.openWindow("model", hexEncode(cleaned));
      } else if (torrent) {
        await api.openWindow("torrent", hexEncode(cleaned));
      } else {
        await api.addUrl({
          url: cleaned,
          username: auth ? user : undefined,
          password: auth ? pass : undefined,
          interfaces: interfaces ?? undefined,
          connectionsPerNetwork: streams ?? undefined,
        });
      }
      await win.close();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <WindowFrame kind="addurl" title={t("Add URL")} icon={<LogoMark size={18} glass="indigo" />} className="addurl">
      <div className="wbody">
        <div className="field">
          <span className="field__label">{t("Address")}</span>
          <input
            ref={fileInputRef}
            type="file"
            accept=".torrent,application/x-bittorrent"
            hidden
            onChange={(e) => {
              void onFilePicked(e.target.files?.[0]);
              e.target.value = "";
            }}
          />
          <TextField
            value={url}
            onChange={(v) => {
              setUploadedTorrent(null);
              setUrl(v);
              setError("");
            }}
            label={t("Download address")}
            icon={torrent ? "magnet" : "link"}
            mono
            autoFocus
            placeholder={t("https://… , ftp://… , magnet:?… or .torrent")}
            invalid={!!error}
            onEnter={submit}
            trailing={
              <button
                type="button"
                className="addurl__browse"
                title={t("Upload .torrent file")}
                onClick={(e) => {
                  e.preventDefault();
                  e.stopPropagation();
                  void browseTorrent();
                }}
              >
                <Icon name="folder-open" size={13} />
                <span>{t("Browse")}</span>
              </button>
            }
          />
          <span className={`field__hint${error ? " text-danger" : ""}`}>
            {error || (torrent ? t("Torrent — you will choose the files next.") : t("Priexo Download Manager checks the address and shows the Download File dialog."))}
          </span>
        </div>
        <NetworkPills
          networks={networks}
          value={interfaces}
          onChange={setInterfaces}
          streams={streams}
          onStreamsChange={setStreams}
          compact
        />
        <button type="button" className="disclose" aria-expanded={auth} onClick={() => setAuth(!auth)}>
          <Icon name={auth ? "chevron-down" : "chevron-right"} size={12} strokeWidth={2.2} /> {t("Use a user name and password")}
        </button>
        {auth && (
          <div className="row2">
            <TextField value={user} onChange={setUser} label={t("User name")} placeholder={t("User name")} icon="user" />
            <TextField value={pass} onChange={setPass} label={t("Password")} placeholder={t("Password")} type="password" icon="key" onEnter={submit} />
          </div>
        )}
      </div>
      <footer className="dialog__footer">
        <span className="spacer" />
        <button type="button" className="btn btn--ghost" onClick={() => void win.close()}>
          {t("Cancel")}
        </button>
        <button type="button" className="btn btn--primary" disabled={!valid || busy} onClick={submit}>
          {busy ? t("Checking…") : t("Continue")}
        </button>
      </footer>
    </WindowFrame>
  );
}
