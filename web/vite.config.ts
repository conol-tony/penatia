import { defineConfig } from "vite";

// No React plugin: esbuild compiles the JSX, and the plugin would only add
// fast refresh at the cost of a much larger dependency tree.
//
// `npm run dev` serves the UI on its own port and forwards the API to the
// gateway from the compose stack.
export default defineConfig({
  esbuild: { jsx: "automatic" },
  server: {
    proxy: {
      "/api": "http://127.0.0.1:18080",
      "/health": "http://127.0.0.1:18080",
    },
  },
  build: {
    target: "es2022",
    sourcemap: false,
  },
});
