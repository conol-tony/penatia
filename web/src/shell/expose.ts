// Publishes the single shared host object on globalThis.penatiaShell
// before any private module is imported (CONTRACT.md §5.1).

import * as React from "react";
import * as JsxRuntime from "react/jsx-runtime";
import * as ReactDom from "react-dom";
import { ApiError, request } from "../api";
import { useLocations } from "../LocationsPage";
import type { PenatiaShellHost } from "./types";

let cachedHost: PenatiaShellHost | null = null;

export function publishShellHost(): PenatiaShellHost {
  if (!cachedHost) {
    cachedHost = Object.freeze({
      version: 1 as const,
      react: React,
      jsxRuntime: JsxRuntime,
      reactDom: ReactDom,
      request,
      ApiError,
      useLocations,
    });
  }
  (globalThis as Record<string, unknown>).penatiaShell = cachedHost;
  return cachedHost;
}
