// Re-exports react/jsx-runtime from the shell host object.

import { getShellHost } from "./shell";

const J = getShellHost().jsxRuntime;

export const Fragment = J.Fragment;
export const jsx = J.jsx;
export const jsxs = J.jsxs;

export default J;
