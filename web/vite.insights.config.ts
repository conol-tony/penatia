import path from "node:path";
import { defineConfig } from "vite";

const hostDir = path.resolve(import.meta.dirname, "src/insights/host");

export default defineConfig({
  esbuild: { jsx: "automatic" },
  resolve: {
    alias: [
      { find: /^react\/jsx-runtime$/, replacement: path.join(hostDir, "jsx-runtime.ts") },
      { find: /^react-dom$/, replacement: path.join(hostDir, "react-dom.ts") },
      { find: /^react$/, replacement: path.join(hostDir, "react.ts") },
    ],
  },
  build: {
    outDir: "dist-private",
    emptyOutDir: true,
    copyPublicDir: false,
    target: "es2022",
    sourcemap: false,
    cssCodeSplit: false,
    lib: {
      entry: path.resolve(import.meta.dirname, "src/insights/module.tsx"),
      formats: ["es"],
      fileName: () => "module.js",
      cssFileName: "module",
    },
    rollupOptions: {
      output: {
        inlineDynamicImports: true,
      },
    },
  },
});
