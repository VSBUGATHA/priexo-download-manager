import { useEffect, useMemo, useRef, useState } from "react";
import { Checkbox } from "./Controls";
import { Icon } from "../design/icons";
import { api, onCoreEvent } from "../lib/api";
import { formatBytes, formatSpeed } from "../lib/format";
import { t } from "../lib/i18n";
import { isActive, useApp } from "../lib/store";
import type { DownloadItem, ItemDetails, NetworkInfo, NetworkStats, Progress } from "../lib/types";
import { attempt } from "../lib/ui";

const FALLBACK_COLORS = [
  "var(--spectrum-1)",
  "var(--spectrum-3)",
  "var(--spectrum-5)",
  "var(--spectrum-6)",
  "var(--spectrum-8)",
];

/** Returns a stable accent color per network adapter across all views and segment visuals. */
export function networkColor(kind: string, id?: string | null, index = 0): string {
  const k = kind.toLowerCase();
  if (k === "ethernet") return "#f59e0b";
  if (k === "wifi" || k === "wi-fi") return "#14b8a6";
  if (k === "usb") return "#818cf8";
  if (id) {
    let hash = 0;
    for (let i = 0; i < id.length; i++) hash = (hash * 31 + id.charCodeAt(i)) | 0;
    return FALLBACK_COLORS[Math.abs(hash) % FALLBACK_COLORS.length];
  }
  return FALLBACK_COLORS[index % FALLBACK_COLORS.length];
}

/** Friendly label for adapter transport kind. */
export function networkKindLabel(kind: string): string {
  switch (kind.toLowerCase()) {
    case "ethernet":
      return t("Ethernet");
    case "wifi":
    case "wi-fi":
      return t("Wi-Fi");
    case "usb":
      return t("USB");
    default:
      return t("Network");
  }
}

/**
 * Computes the next interface selection after toggling `id`.
 * Returns `undefined` when the click would disable the last enabled adapter,
 * or `null` when every known adapter becomes enabled (follow-all semantics).
 */
export function toggleInterfaceSelection(
  allIds: string[],
  currentSelection: string[] | null | undefined,
  id: string,
): string[] | null | undefined {
  if (!allIds.length) return undefined;
  const active = currentSelection && currentSelection.length > 0
    ? currentSelection.filter((x) => allIds.includes(x))
    : [...allIds];
  const isOn = active.includes(id);
  if (isOn && active.length <= 1) return undefined;
  const next = isOn ? active.filter((x) => x !== id) : [...active, id];
  const unique = allIds.filter((x) => next.includes(x));
  if (!unique.length) return undefined;
  return unique.length === allIds.length ? null : unique;
}

/** Resolves selected network IDs against currently known adapters. */
export function resolveEnabledSet(
  networks: NetworkInfo[],
  selection: string[] | null | undefined,
): Set<string> {
  if (!selection || selection.length === 0) {
    return new Set(networks.filter((n) => n.enabled).map((n) => n.id));
  }
  return new Set(selection);
}

/** Subscribes to live detected network interfaces across main and secondary windows. */
export function useNetworks(): NetworkInfo[] {
  const stored = useApp((s) => s.networks);
  const ready = useApp((s) => s.ready);
  const [fallback, setFallback] = useState<NetworkInfo[]>([]);

  useEffect(() => {
    if (ready) return;
    let alive = true;
    let off: (() => void) | undefined;
    void api.networks().then((list) => {
      if (alive) setFallback(list);
    }, () => undefined);
    void onCoreEvent((e) => {
      if (e.type === "networksChanged" && alive) setFallback(e.payload);
    }).then((u) => {
      off = u;
    });
    return () => {
      alive = false;
      off?.();
    };
  }, [ready]);

  return ready ? stored : fallback;
}

function ToolbarSummaryLabel(networks: NetworkInfo[]): string {
  if (networks.length === 0) return t("No networks");
  const on = networks.filter((n) => n.enabled);
  if (on.length === networks.length && networks.length > 1) {
    return t("{count} networks", { count: networks.length });
  }
  if (on.length === 1) return on[0].name;
  return t("{enabled}/{total} networks", { enabled: on.length, total: networks.length });
}

/** Top-bar available networks pill with interactive popover menu. */
export function NetworkToolbarPill() {
  const networks = useNetworks();
  const items = useApp((s) => s.items);
  const progress = useApp((s) => s.progress);
  const [open, setOpen] = useState(false);
  const wrapRef = useRef<HTMLDivElement>(null);

  const activeTorrents = useMemo(
    () =>
      Object.values(items).filter((it) => {
        if (it.trashed || it.kind !== "torrent") return false;
        const st = progress[it.id]?.status ?? it.status;
        return st === "downloading" || st === "connecting";
      }),
    [items, progress],
  );
  const activePeerCount = useMemo(
    () => activeTorrents.reduce((sum, it) => sum + (progress[it.id]?.connections ?? 0), 0),
    [activeTorrents, progress],
  );

  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      if (!wrapRef.current?.contains(e.target as Node)) setOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpen(false);
    };
    window.addEventListener("mousedown", onDown);
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("mousedown", onDown);
      window.removeEventListener("keydown", onKey);
    };
  }, [open]);

  const allIds = useMemo(() => networks.map((n) => n.id), [networks]);
  const currentIds = useMemo(
    () => (networks.every((n) => n.enabled) ? null : networks.filter((n) => n.enabled).map((n) => n.id)),
    [networks],
  );
  const activeCount = networks.filter((n) => n.enabled).length;
  const customSubset = networks.length > 1 && activeCount < networks.length;

  const toggle = (id: string) => {
    const next = toggleInterfaceSelection(allIds, currentIds, id);
    if (next === undefined) return;
    void attempt(
      api.setEnabledInterfaces(next).then((updated) => useApp.setState({ networks: updated })),
      t("Could not update network interfaces"),
    );
  };

  const resetAll = () => {
    void attempt(
      api.setEnabledInterfaces(null).then((updated) => useApp.setState({ networks: updated })),
      t("Could not update network interfaces"),
    );
  };

  const dots = (activeCount > 0 ? networks.filter((n) => n.enabled) : networks).slice(0, 4);

  return (
    <div className="netpill-wrap" ref={wrapRef}>
      <button
        type="button"
        className={`netpill${open ? " is-open" : ""}`}
        aria-expanded={open}
        aria-haspopup="menu"
        onClick={() => setOpen((v) => !v)}
        data-tip={t("Available networks for downloads")}
      >
        <span className="netpill__dots" aria-hidden="true">
          {dots.length > 0 ? (
            dots.map((n, i) => (
              <span
                key={n.id}
                className="net-dot"
                style={{ background: networkColor(n.kind, n.id, i) }}
              />
            ))
          ) : (
            <span className="net-dot net-dot--off" />
          )}
        </span>
        <span className="netpill__label">{ToolbarSummaryLabel(networks)}</span>
        {activeTorrents.length > 0 && (
          <span className={`netpill__peers tnum${activePeerCount > 0 ? " is-live" : ""}`}>
            {t("{count} peers", { count: activePeerCount })}
          </span>
        )}
        <Icon name={open ? "chevron-up" : "chevron-down"} size={12} />
      </button>

      {open && (
        <div className="net-pop glass-strong" role="menu" aria-label={t("Available networks")}>
          <div className="net-pop__head">
            <span>{t("Connected networks")}</span>
            {customSubset && (
              <button type="button" className="net-pop__reset" onClick={resetAll}>
                {t("Use all")}
              </button>
            )}
          </div>
          {networks.length === 0 ? (
            <p className="net-pop__empty">{t("No active network adapters detected.")}</p>
          ) : (
            <div className="net-pop__list">
              {networks.map((n, i) => {
                const onlyOneLeft = n.enabled && activeCount <= 1;
                return (
                  <label
                    key={n.id}
                    className={`net-pop__row${onlyOneLeft ? " is-locked" : ""}`}
                    title={onlyOneLeft ? t("At least one network must stay enabled") : undefined}
                  >
                    <Checkbox
                      checked={n.enabled}
                      disabled={onlyOneLeft}
                      onChange={() => toggle(n.id)}
                    />
                    <span
                      className="net-dot"
                      style={{ background: networkColor(n.kind, n.id, i) }}
                      aria-hidden="true"
                    />
                    <span className="net-pop__info">
                      <span className="net-pop__name">{n.name}</span>
                      <span className="net-pop__meta tnum">
                        {networkKindLabel(n.kind)}
                        {n.ipv4[0] ? ` · ${n.ipv4[0]}` : ""}
                      </span>
                    </span>
                  </label>
                );
              })}
            </div>
          )}
        </div>
      )}
    </div>
  );
}

/** Bottom-left sidebar selector to choose which network(s) to use for downloads. */
export function NetworkSidebarSelector() {
  const networks = useNetworks();
  const selection = useApp((s) => s.selection);
  const items = useApp((s) => s.items);
  const progress = useApp((s) => s.progress);
  const [scope, setScope] = useState<"selected" | "all">("selected");

  const selectedItem = selection.length === 1 ? items[selection[0]] : undefined;
  const canTargetSelected = !!selectedItem && selectedItem.status !== "completed" && !selectedItem.trashed;
  const targetingSelected = canTargetSelected && scope === "selected";

  const selectedProgress = selectedItem ? progress[selectedItem.id] : undefined;
  const selectedStatus = selectedItem ? (selectedProgress?.status ?? selectedItem.status) : undefined;
  const selectedIsActiveTorrent =
    selectedItem?.kind === "torrent" && (selectedStatus === "downloading" || selectedStatus === "connecting");
  const activeTorrents = useMemo(
    () =>
      Object.values(items).filter((it) => {
        if (it.trashed || it.kind !== "torrent") return false;
        const st = progress[it.id]?.status ?? it.status;
        return st === "downloading" || st === "connecting";
      }),
    [items, progress],
  );
  const torrentPeerByNet = useMemo(() => {
    if (!selectedIsActiveTorrent && (!activeTorrents.length || (canTargetSelected && targetingSelected))) {
      return null;
    }
    const map = new Map<string, number>();
    const list = selectedIsActiveTorrent && selectedItem ? [selectedItem] : activeTorrents;
    for (const it of list) {
      for (const net of progress[it.id]?.networks ?? []) {
        if (net.enabled) map.set(net.id, (map.get(net.id) ?? 0) + net.activeConnections);
      }
    }
    return map;
  }, [selectedIsActiveTorrent, selectedItem, activeTorrents, canTargetSelected, targetingSelected, progress]);
  const liveByNet = useMemo(() => {
    const map = new Map<string, NetworkStats>();
    for (const s of selectedProgress?.networks ?? []) map.set(s.id, s);
    return map;
  }, [selectedProgress]);

  const allIds = useMemo(() => networks.map((n) => n.id), [networks]);
  const effectiveSelection = targetingSelected ? selectedItem.interfaces : undefined;
  const enabledSet = useMemo(() => {
    if (targetingSelected && selectedItem.interfaces && selectedItem.interfaces.length > 0) {
      return new Set(selectedItem.interfaces);
    }
    return new Set(networks.filter((n) => n.enabled).map((n) => n.id));
  }, [targetingSelected, selectedItem?.interfaces, networks]);

  const enabledList = allIds.filter((id) => enabledSet.has(id));

  const onToggle = (id: string) => {
    const cur = targetingSelected
      ? (effectiveSelection && effectiveSelection.length > 0 ? effectiveSelection : enabledList)
      : (networks.every((n) => n.enabled) ? null : enabledList);
    const next = toggleInterfaceSelection(allIds, cur, id);
    if (next === undefined) return;
    if (targetingSelected && selectedItem) {
      void attempt(
        api.setItemInterfaces(selectedItem.id, next).then((updated) => {
          useApp.setState((st) => ({ items: { ...st.items, [updated.id]: updated } }));
        }),
        t("Could not update download networks"),
      );
    } else {
      void attempt(
        api.setEnabledInterfaces(next).then((updated) => useApp.setState({ networks: updated })),
        t("Could not update network interfaces"),
      );
    }
  };

  return (
    <section className="netcard" aria-label={t("Network selection")}>
      <div className="netcard__head">
        <span className="t-overline">{t("Networks")}</span>
        {canTargetSelected ? (
          <div className="netcard__scope" role="group" aria-label={t("Selection scope")}>
            <button
              type="button"
              className={`netcard__chip${scope === "selected" ? " on" : ""}`}
              onClick={() => setScope("selected")}
            >
              {t("Selected")}
            </button>
            <button
              type="button"
              className={`netcard__chip${scope === "all" ? " on" : ""}`}
              onClick={() => setScope("all")}
            >
              {t("All")}
            </button>
          </div>
        ) : (
          <span className="netcard__count tnum">
            {networks.length > 0 ? `${enabledList.length}/${networks.length}` : "0"}
          </span>
        )}
      </div>

      {/* Download filename/reset details removed cleanly per UX spec so NETWORKS card never expands */}

      {networks.length === 0 ? (
        <p className="netcard__empty">{t("No active adapters")}</p>
      ) : (
        <div className="netcard__list">
          {networks.map((n, i) => {
            const on = enabledSet.has(n.id);
            const locked = on && enabledList.length <= 1;
            const live = liveByNet.get(n.id);
            return (
              <label
                key={n.id}
                className={`netcard__row${on ? " is-on" : ""}${locked ? " is-locked" : ""}`}
                title={locked ? t("At least one network must stay enabled") : `${n.name}${n.ipv4[0] ? ` (${n.ipv4[0]})` : ""}`}
              >
                <Checkbox checked={on} disabled={locked} onChange={() => onToggle(n.id)} />
                <span
                  className="net-dot"
                  style={{ background: networkColor(n.kind, n.id, i) }}
                  aria-hidden="true"
                />
                <span className="netcard__name ellipsis">{n.name}</span>
                {((torrentPeerByNet && on) || !torrentPeerByNet || !on || (live && live.speed > 0)) && (
                  <span className="netcard__tail">
                    {torrentPeerByNet && on && (
                      <span className={`netcard__peers tnum${(torrentPeerByNet.get(n.id) ?? 0) > 0 ? " is-live" : ""}`}>
                        {t("{count} peers", { count: torrentPeerByNet.get(n.id) ?? 0 })}
                      </span>
                    )}
                    {(!torrentPeerByNet || !on || (live && live.speed > 0)) && (
                      <span className="netcard__meta tnum">
                        {live && live.speed > 0
                          ? formatSpeed(live.speed)
                          : n.ipv4[0] ?? networkKindLabel(n.kind)}
                      </span>
                    )}
                  </span>
                )}
              </label>
            );
          })}
        </div>
      )}
    </section>
  );
}

/** Toggleable adapter pills and optional per-network streams for Add URL & Capture windows. */
const STREAM_COUNTS = [4, 8, 16, 32] as const;

export function NetworkPills({
  networks,
  value,
  onChange,
  streams,
  onStreamsChange,
  compact = false,
}: {
  networks: NetworkInfo[];
  value: string[] | null;
  onChange: (next: string[] | null) => void;
  streams?: number | null;
  onStreamsChange?: (next: number | null) => void;
  compact?: boolean;
}) {
  const allIds = useMemo(() => networks.map((n) => n.id), [networks]);
  const enabledSet = useMemo(() => {
    if (value && value.length > 0) return new Set(value);
    const globalEnabled = networks.filter((n) => n.enabled).map((n) => n.id);
    return new Set(globalEnabled.length > 0 ? globalEnabled : allIds);
  }, [value, networks, allIds]);

  const activeIds = allIds.filter((id) => enabledSet.has(id));
  const summaryText = networks.length === 0
    ? t("Default route")
    : activeIds.length === networks.length && networks.length > 1
      ? t("All {count} enabled", { count: networks.length })
      : t("{count} enabled", { count: activeIds.length });

  const handleClick = (id: string) => {
    const next = toggleInterfaceSelection(allIds, activeIds, id);
    if (next === undefined) return;
    onChange(next);
  };

  return (
    <div className={`netpills${compact ? " netpills--compact" : ""}`}>
      <div className="netpills__line">
        <div className="netpills__label">
          <span>{t("Networks")}</span>
          {!compact && <span className="netpills__sum">{summaryText}</span>}
        </div>
        <div className="netpills__row" role="group" aria-label={t("Networks")}>
          {networks.length === 0 ? (
            <span className="netpill-chip is-static">{t("System default")}</span>
          ) : (
            <>
              {networks.map((n, i) => {
                const on = enabledSet.has(n.id);
                const locked = on && activeIds.length <= 1;
                const color = networkColor(n.kind, n.id, i);
                return (
                  <button
                    key={n.id}
                    type="button"
                    className={`netpill-chip${on ? " on" : ""}`}
                    aria-pressed={on}
                    disabled={locked}
                    style={{ ["--nc" as string]: color }}
                    onClick={() => handleClick(n.id)}
                    title={locked ? t("At least one network must stay enabled") : `${n.name}${n.ipv4[0] ? ` · ${n.ipv4[0]}` : ""}`}
                  >
                    <span className="net-dot" style={{ background: color }} aria-hidden="true" />
                    <span>{n.name}</span>
                  </button>
                );
              })}
              {compact && <span className="netpills__sum">{summaryText}</span>}
            </>
          )}
        </div>
      </div>

      {onStreamsChange && (
        <div className="netpills__line">
          <div className="netpills__label">
            <span>{t("Streams")}</span>
          </div>
          <div className="netpills__row" role="group" aria-label={t("Streams per network")}>
            <button
              type="button"
              className={`stream-chip${streams == null ? " on" : ""}`}
              aria-pressed={streams == null}
              onClick={() => onStreamsChange(null)}
            >
              {t("Auto")}
            </button>
            {STREAM_COUNTS.map((count) => (
              <button
                key={count}
                type="button"
                className={`stream-chip tnum${streams === count ? " on" : ""}`}
                aria-pressed={streams === count}
                onClick={() => onStreamsChange(count)}
              >
                {count}
              </button>
            ))}
            <span className="netpills__sum">{t("per network")}</span>
          </div>
        </div>
      )}
    </div>
  );
}

/** Combined throughput flow + interactive per-network breakdown for active downloads. */
export function NetworkBreakdown({
  item,
  details,
  progress,
  compact = false,
}: {
  item: DownloadItem;
  details: ItemDetails;
  progress?: Progress | null;
  compact?: boolean;
}) {
  const known = useNetworks();
  const liveStats = progress?.networks?.length ? progress.networks : details.networks;
  const active = isActive(progress?.status ?? item.status);

  // Merge known OS adapters with live per-download telemetry so idle/disabled adapters still appear.
  const rows: NetworkStats[] = useMemo(() => {
    const byId = new Map<string, NetworkStats>();
    for (const s of liveStats) byId.set(s.id, s);
    const out: NetworkStats[] = [];
    const seen = new Set<string>();
    const customSet = item.interfaces && item.interfaces.length > 0 ? new Set(item.interfaces) : null;

    for (const n of known) {
      seen.add(n.id);
      const live = byId.get(n.id);
      const isEnabled = customSet ? customSet.has(n.id) : (live?.enabled ?? n.enabled);
      out.push({
        id: n.id,
        name: live?.name ?? n.name,
        kind: live?.kind ?? n.kind,
        enabled: isEnabled,
        activeConnections: live?.activeConnections ?? 0,
        speed: live?.speed ?? 0,
        downloaded: live?.downloaded ?? 0,
        degraded: live?.degraded ?? false,
      });
    }
    for (const s of liveStats) {
      if (!seen.has(s.id)) out.push(s);
    }
    return out;
  }, [known, liveStats, item.interfaces]);

  if (rows.length === 0) return null;

  const allIds = rows.map((r) => r.id);
  const enabledIds = rows.filter((r) => r.enabled).map((r) => r.id);
  const totalSpeed = rows.reduce((sum, r) => sum + (r.enabled ? r.speed : 0), 0);
  const totalBytes = Math.max(
    1,
    rows.reduce((sum, r) => sum + r.downloaded, 0) || (progress?.downloaded ?? item.downloaded),
  );
  const activeFastest = rows.reduce(
    (best, r) => (r.enabled && r.speed > best.speed ? r : best),
    rows[0],
  );
  const contributing = rows.filter((r) => r.enabled && r.speed > 0);
  const boostRatio = contributing.length >= 2 && activeFastest.speed > 0
    ? totalSpeed / activeFastest.speed
    : null;

  const toggleRow = (id: string) => {
    const cur = item.interfaces && item.interfaces.length > 0 ? item.interfaces : enabledIds;
    const next = toggleInterfaceSelection(allIds, cur, id);
    if (next === undefined) return;
    void attempt(
      api.setItemInterfaces(item.id, next).then((updated) => {
        useApp.setState((st) => ({ items: { ...st.items, [updated.id]: updated } }));
      }),
      t("Could not update download networks"),
    );
  };

  const singleStreamOnly = item.kind !== "torrent" && item.resumable === false;
  const disconnectedCustom = item.kind !== "torrent" && enabledIds.length === 0 && rows.length > 0;
  const streamValue = item.connectionsPerNetwork ?? 0;
  const setStreams = (val: number) => {
    void attempt(
      api.setItemStreams(item.id, val > 0 ? val : null).then((updated) => {
        useApp.setState((st) => ({ items: { ...st.items, [updated.id]: updated } }));
      }),
      t("Could not update download streams"),
    );
  };

  const svgRowH = 26;
  const svgH = Math.max(40, rows.length * svgRowH);
  const midY = svgH / 2;

  return (
    <div className={`netbox${compact ? " netbox--compact" : ""}`}>
      {!compact && (
        <div className="netflow">
          <div className="netflow__diagram">
            <div className="netflow__legs">
              {rows.map((r, i) => {
                const c = networkColor(r.kind, r.id, i);
                return (
                  <div key={r.id} className={`netflow__leg${r.enabled ? "" : " is-off"}`}>
                    <span className="netflow__name">{r.name}</span>
                    <span className="netflow__spd tnum" style={{ color: r.enabled ? c : undefined }}>
                      {formatSpeed(r.speed)}
                    </span>
                  </div>
                );
              })}
            </div>
            <svg
              className="netflow__svg"
              viewBox={`0 0 88 ${svgH}`}
              width={88}
              height={svgH}
              aria-hidden="true"
            >
              {rows.map((r, i) => {
                const c = networkColor(r.kind, r.id, i);
                const y = (i + 0.5) * (svgH / rows.length);
                return (
                  <g key={r.id} opacity={r.enabled ? 0.95 : 0.3}>
                    <path
                      d={`M 5 ${y} C 24 ${y}, 30 ${midY}, 46 ${midY}`}
                      fill="none"
                      stroke={c}
                      strokeWidth="2"
                      strokeDasharray="3.5 3.5"
                      strokeLinecap="round"
                    />
                    <circle cx={5} cy={y} r={2.8} fill={c} />
                  </g>
                );
              })}
              <circle cx={46} cy={midY} r={4.5} fill="none" stroke="var(--text-tertiary)" strokeWidth="1.2" opacity="0.5" />
              <circle cx={46} cy={midY} r={2.1} fill="var(--text-primary)" />
              <text
                x={65}
                y={midY - 7}
                textAnchor="middle"
                fontSize="6.5"
                fontWeight="600"
                letterSpacing="0.7"
                fill="var(--text-tertiary)"
              >
                {t("Combined")}
              </text>
              <line x1={50} y1={midY} x2={79} y2={midY} stroke="var(--text-primary)" strokeWidth="2.2" strokeLinecap="round" />
              <path d={`M 75 ${midY - 3.6} L 83 ${midY} L 75 ${midY + 3.6} Z`} fill="var(--text-primary)" />
            </svg>
          </div>
          <div className="netflow__combined">
            <div className="netflow__cap">{t("Total speed")}</div>
            <div className="netflow__total tnum">{formatSpeed(totalSpeed)}</div>
            {boostRatio && boostRatio > 1.05 && (
              <span className="netflow__boost">
                {t("{ratio}× {name} alone", { ratio: boostRatio.toFixed(1), name: activeFastest.name })}
              </span>
            )}
          </div>
        </div>
      )}

      {(singleStreamOnly || disconnectedCustom) && (
        <div className="banner banner--warn" style={{ marginBottom: 8, padding: "8px 12px", fontSize: 12 }}>
          <Icon name="warning" size={14} />
          <span>
            {disconnectedCustom
              ? t("Selected network disconnected — pick an active network below to continue")
              : t("The server does not support ranges: one connection, restarts from zero if interrupted")}
          </span>
        </div>
      )}

      <div className="nettable" role="table" aria-label={t("Download networks")}>
        <div className="nettable__head" role="row">
          <span role="columnheader">{t("Network")}</span>
          <span role="columnheader">{item.kind === "torrent" ? t("Peers") : t("Streams")}</span>
          <span role="columnheader">{t("Share")}</span>
          <span role="columnheader" className="num">{t("Speed")}</span>
          <span role="columnheader" className="num">{t("Downloaded")}</span>
        </div>
        {rows.map((r, i) => {
          const color = networkColor(r.kind, r.id, i);
          const locked = r.enabled && enabledIds.length <= 1;
          const share = active && totalSpeed > 0
            ? Math.round((r.speed / totalSpeed) * 100)
            : Math.round((r.downloaded / totalBytes) * 100);
          return (
            <div key={r.id} className={`nettable__row${r.enabled ? "" : " is-off"}`} role="row">
              <label
                className="nettable__net"
                title={locked ? t("At least one network must stay enabled") : t("Toggle network for this download")}
              >
                <Checkbox checked={r.enabled} disabled={locked} onChange={() => toggleRow(r.id)} />
                <span className="net-dot" style={{ background: color }} aria-hidden="true" />
                <span className="nettable__name ellipsis">{r.name}</span>
                {r.degraded && (
                  <span className="badge badge--warning">{t("Degraded")}</span>
                )}
              </label>
              <span className="nettable__streams">
                {item.kind === "torrent" ? (
                  <span
                    className={`nettable__peerpill tnum${r.enabled && r.activeConnections > 0 ? " is-live" : ""}`}
                    title={t("{count} peers", { count: r.enabled ? r.activeConnections : 0 })}
                  >
                    {t("{count} peers", { count: r.enabled ? r.activeConnections : 0 })}
                  </span>
                ) : singleStreamOnly ? (
                  <span
                    className={`nettable__peerpill tnum${r.enabled && r.activeConnections > 0 ? " is-live" : ""}`}
                    title={t("The server does not support ranges: one connection, restarts from zero if interrupted")}
                  >
                    {t("{count} streams", { count: r.enabled && r.activeConnections > 0 ? 1 : 0 })}
                  </span>
                ) : (
                  <select
                    className="nettable__sel tnum"
                    aria-label={t("Streams per network")}
                    value={streamValue}
                    disabled={!r.enabled}
                    onChange={(e) => setStreams(Number(e.target.value))}
                  >
                    <option value={0}>
                      {r.activeConnections > 0 ? `${t("Auto")} (${r.activeConnections})` : t("Auto")}
                    </option>
                    {STREAM_COUNTS.map((count) => (
                      <option key={count} value={count}>
                        {t("{count} streams", { count })}
                      </option>
                    ))}
                  </select>
                )}
              </span>
              <span className="nettable__share">
                <span className="nettable__bar">
                  <span
                    className="nettable__fill"
                    style={{ width: `${Math.min(100, Math.max(0, share))}%`, background: color }}
                  />
                </span>
                <span className="tnum nettable__pct">{`${share}%`}</span>
              </span>
              <span className="nettable__spd num tnum" style={{ color: r.enabled && r.speed > 0 ? color : undefined }}>
                {formatSpeed(r.speed)}
              </span>
              <span className="nettable__dl num tnum">{formatBytes(r.downloaded)}</span>
            </div>
          );
        })}
      </div>
    </div>
  );
}
