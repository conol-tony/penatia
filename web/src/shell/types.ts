// Public, generic module contract types for the app shell (CONTRACT.md §5.1).

import type { ComponentType } from "react";
import type * as ReactNS from "react";
import type * as JsxRuntimeNS from "react/jsx-runtime";
import type * as ReactDomNS from "react-dom";
import type { ApiError, Device, request } from "../api";
import type { HostHealth } from "../host";
import type { useLocations } from "../LocationsPage";

export interface TopBarSlotProps {
  token: string;
  devices: Device[] | undefined;
  healthOf: (device: Device) => HostHealth | undefined;
  connected: boolean;
  now: number;
  onGone: () => void;
}

export interface RailSlotProps {
  hash: string;
  onGone: () => void;
}

export interface PageSlotProps {
  token: string;
  hash: string;
  devices: Device[] | undefined;
  healthOf: (device: Device) => HostHealth | undefined;
  connected: boolean;
  now: number;
  onUnauthorized: () => void;
  onGone: () => void;
}

export interface TabsSlotProps {
  hash: string;
  devices: Device[] | undefined;
  healthOf: (device: Device) => HostHealth | undefined;
  connected: boolean;
  updates: boolean;
  onGone: () => void;
}

export interface ShellModuleSlots {
  page: ComponentType<PageSlotProps>;
  topBar?: ComponentType<TopBarSlotProps>;
  rail?: ComponentType<RailSlotProps>;
  tabs?: ComponentType<TabsSlotProps>;
}

export interface ShellModule {
  id: string;
  home: string;
  claims(hash: string): boolean;
  dispose(): void;
  slots: ShellModuleSlots;
}

/** `none`: there is no module. `unavailable`: it could not be found out or loaded; asking again is worthwhile. */
export type ShellModuleState = "pending" | "loaded" | "none" | "unavailable";

export interface ShellModuleHandle {
  state: ShellModuleState;
  home: string | null;
  /** Where an address without a hash leads; null when the module loaded by itself after a failed start. */
  start: string | null;
  claims(hash: string): boolean;
  module: ShellModule | null;
  generation: number;
  /** The last attempt failed; stays true while the next one is on its way. */
  failed: boolean;
  /** An attempt asked for with retry() is on its way. */
  retrying: boolean;
  /** Ask again now. Attempts also repeat by themselves while `failed`. */
  retry(): void;
  onGone(): void;
}

export interface ModuleDescriptor {
  id: string;
  script: string;
  style: string | null;
}

export interface PenatiaShellHost {
  version: 1;
  react: typeof ReactNS;
  jsxRuntime: typeof JsxRuntimeNS;
  reactDom: typeof ReactDomNS;
  request: typeof request;
  ApiError: typeof ApiError;
  useLocations: typeof useLocations;
}
