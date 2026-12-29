// Re-exports react-dom from the shell host object.

import { getShellHost } from "./shell";

const RD = getShellHost().reactDom;

export const createPortal = RD.createPortal;
export const flushSync = RD.flushSync;

export default RD;
