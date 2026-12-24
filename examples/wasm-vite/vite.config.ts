import { existsSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";
import { modelProxy } from "./model-proxy.ts";
import { site } from "./site/site.ts";

const repository = fileURLToPath(new URL("../..", import.meta.url));
// Made by scripts/build-wasm-npm.sh. Without it, the package comes from npm.
const localPackage = fileURLToPath(new URL("../../dist/wasm-npm", import.meta.url));
const useLocal = existsSync(`${localPackage}/kestrel_wasm.js`);

export default defineConfig({
  // The built page also works in a folder of a website, as on GitHub Pages.
  base: "./",
  plugins: [modelProxy(repository), site()],
  resolve: {
    alias: useLocal ? [{ find: /^@kestrel-code\/wasm/, replacement: localPackage }] : [],
  },
  // The bundler would move the JavaScript away from its .wasm file.
  optimizeDeps: { exclude: ["@kestrel-code/wasm"] },
  server: { port: 5199, fs: { allow: [".", localPackage] } },
  preview: { port: 5199 },
  build: { target: "es2023", chunkSizeWarningLimit: 1600 },
});
