import { useEffect, useState } from "react";
import { Checkbox } from "../../components/Controls";
import { Modal } from "../../components/Modal";
import { Icon } from "../../design/icons";
import { api } from "../../lib/api";
import { t } from "../../lib/i18n";
import { useApp } from "../../lib/store";
import { attempt, toast, useUi } from "../../lib/ui";
import { versionNewer } from "../../lib/version";
import { BrowserConnect, useExtensionStatus } from "../BrowserConnect";

const DISMISS_KEY = "priexo.extensionPrompt.dismissedVersion";
const BUNDLED_FALLBACK = "1.2.8";

function readDismissed(): string | null {
  try {
    return localStorage.getItem(DISMISS_KEY);
  } catch {
    return null;
  }
}

function writeDismissed(version: string) {
  try {
    localStorage.setItem(DISMISS_KEY, version);
  } catch {
    /* storage unavailable */
  }
}

/**
 * Prompts when the user opens PRIEXO and either the browser extension is not connected, is older
 * than the bundled offline package (e.g., 1.2.6 vs 1.2.8), or setup.exe just finished installing.
 */
export function useBrowserExtensionPrompt() {
  const onboarded = useApp((s) => s.settings?.onboardingDone);
  useEffect(() => {
    if (onboarded === undefined) return;
    let alive = true;
    const maybeOpen = async () => {
      if (document.visibilityState !== "visible") return false;
      const visible = await api.mainWindowStartsVisible().catch(() => true);
      if (!alive || visible === false) return false;
      const status = await api.integrationStatus().catch(() => null);
      if (!alive || !status) return false;

      const bundled = status.bundledExtensionVersion ?? BUNDLED_FALLBACK;
      const versionMismatch = !!status.extensionVersion && versionNewer(bundled, status.extensionVersion);
      const needsExtension = !status.extensionConnected || versionMismatch;
      const forcedBySetup = !!status.extensionPromptPending;
      if (!forcedBySetup && !needsExtension) return true;
      if (!forcedBySetup && readDismissed() === bundled) return true;

      const ui = useUi.getState();
      if (!ui.dialog && !ui.sheet) {
        ui.openDialog({ kind: "extensionPrompt" });
      }
      return true;
    };

    let done = false;
    void maybeOpen().then((handled) => {
      done = !!handled;
    });
    const onVisible = () => {
      if (done) return;
      void maybeOpen().then((handled) => {
        if (handled) {
          done = true;
          document.removeEventListener("visibilitychange", onVisible);
        }
      });
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      alive = false;
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [onboarded]);
}

export function BrowserExtensionPromptDialog({ open, onClose }: { open: boolean; onClose: () => void }) {
  const { status, connected } = useExtensionStatus(open ? 2000 : 60_000);
  const [setupView, setSetupView] = useState(false);
  const [dontAsk, setDontAsk] = useState(false);

  useEffect(() => {
    if (open) {
      setSetupView(false);
      setDontAsk(false);
    }
  }, [open]);

  const bundled = status?.bundledExtensionVersion ?? BUNDLED_FALLBACK;
  const oldVersion =
    status?.extensionVersion && versionNewer(bundled, status.extensionVersion) ? status.extensionVersion : null;

  const dismiss = (persist: boolean) => {
    if (persist) writeDismissed(bundled);
    void api.dismissExtensionPrompt().catch(() => undefined);
    onClose();
  };

  const launchOfflineInstaller = async () => {
    const ok = await attempt(api.runOfflineExtensionInstaller(), t("Offline installer could not be started"));
    if (ok !== undefined) {
      toast(t("Offline extension setup opened"), {
        kind: "success",
        body: t("Follow the setup window to pick your browser and add the Priexo Download Manager extension."),
      });
      void api.dismissExtensionPrompt().catch(() => undefined);
      setSetupView(true);
    }
  };

  return (
    <Modal
      open={open}
      onClose={() => dismiss(dontAsk)}
      width={setupView ? 740 : 620}
      title={t("Add browser extension?")}
      icon={<Icon name="puzzle" size={18} className="text-accent" />}
      footer={
        setupView ? (
          <>
            <button type="button" className="btn" onClick={() => void launchOfflineInstaller()}>
              <Icon name="bolt" size={14} /> {t("Run offline installer")}
            </button>
            <span className="spacer" />
            <button type="button" className="btn btn--primary" onClick={() => dismiss(true)}>
              {t("Close")}
            </button>
          </>
        ) : (
          <>
            <Checkbox checked={dontAsk} onChange={setDontAsk}>{t("Don't ask again")}</Checkbox>
            <span className="spacer" />
            <button type="button" className="btn btn--ghost" onClick={() => dismiss(dontAsk)}>
              {t("Not now")}
            </button>
            <button type="button" className="btn" onClick={() => void launchOfflineInstaller()}>
              <Icon name="bolt" size={14} /> {t("Run offline installer")}
            </button>
            <button
              type="button"
              className="btn btn--primary"
              data-autofocus
              onClick={() => {
                void api.dismissExtensionPrompt().catch(() => undefined);
                setSetupView(true);
              }}
            >
              <Icon name="puzzle" size={14} /> {t("Yes, add extension")}
            </button>
          </>
        )
      }
    >
      {setupView ? (
        <BrowserConnect status={status} connected={connected} />
      ) : (
        <div className="stack">
          <div className="card">
            <div className="srow">
              <Icon name="browser" size={22} className="text-accent" />
              <div className="srow__txt">
                <div className="srow__t1">{t("Would you like to add the Priexo Download Manager extension to your browser?")}</div>
                <div className="srow__t2">
                  {oldVersion
                    ? t("Your browser currently runs an older extension ({version}). Priexo Download Manager includes the offline v{bundled} extension packages for all supported browsers.", {
                        version: oldVersion,
                        bundled,
                      })
                    : t("Priexo Download Manager includes ready-to-use offline extension packages for Chromium browsers (Chrome, Edge, Brave, Opera, Vivaldi, Helium) and Firefox-family browsers (Firefox, Zen, Waterfox, LibreWolf, Floorp).")}
                </div>
              </div>
            </div>
          </div>
          <p className="dialog-text">
            {t("Include Chromium, Firefox 140+, Firefox ESR / Waterfox / LibreWolf / Floorp, and .zip / .xpi packages.")}
          </p>
        </div>
      )}
    </Modal>
  );
}
