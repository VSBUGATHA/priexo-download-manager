import { describe, expect, it } from "vitest";
import { networkColor, resolveEnabledSet, toggleInterfaceSelection } from "./Networks";
import type { NetworkInfo } from "../lib/types";

describe("multi-network UI helpers", () => {
  it("assigns distinct stable colors per transport kind", () => {
    expect(networkColor("ethernet", "eth3", 0)).toBe("#f59e0b");
    expect(networkColor("wifi", "wifi0", 1)).toBe("#14b8a6");
    expect(networkColor("usb", "usb0", 2)).toBe("#818cf8");
    expect(networkColor("other", "tun0", 0)).toBe(networkColor("other", "tun0", 1));
  });

  it("toggles individual adapters while keeping at least one enabled", () => {
    const all = ["eth3", "wifi0"];
    // Turning one off when both active leaves the other only.
    expect(toggleInterfaceSelection(all, null, "wifi0")).toEqual(["eth3"]);
    // Trying to turn off the last active adapter is blocked.
    expect(toggleInterfaceSelection(all, ["eth3"], "eth3")).toBeUndefined();
    // Re-enabling all adapters normalizes back to null (follow all).
    expect(toggleInterfaceSelection(all, ["eth3"], "wifi0")).toBeNull();
  });

  it("resolves enabled adapter sets against custom or global defaults", () => {
    const nets: NetworkInfo[] = [
      { id: "eth3", name: "Ethernet 3", kind: "ethernet", ipv4: ["192.168.1.42"], hasGateway: true, enabled: true },
      { id: "wifi0", name: "Wi-Fi", kind: "wifi", ipv4: ["192.168.1.88"], hasGateway: true, enabled: false },
    ];
    expect([...resolveEnabledSet(nets, null)]).toEqual(["eth3"]);
    expect([...resolveEnabledSet(nets, ["eth3", "wifi0"])]).toEqual(["eth3", "wifi0"]);
  });
});
