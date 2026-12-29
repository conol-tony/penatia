// Host bridge inside the private Insights bundle (CONTRACT.md §5.1).

import type { PenatiaShellHost } from "../../shell/types";

export function getShellHost(): PenatiaShellHost {
  const host = (globalThis as { penatiaShell?: PenatiaShellHost }).penatiaShell;
  if (!host || host.version !== 1) {
    throw new Error("Penatia shell host is unavailable");
  }
  return host;
}
