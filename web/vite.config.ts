/// <reference types="vitest/config" />
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { defineConfig, type Plugin } from "vite";
import react from "@vitejs/plugin-react";

const brandingDir = fileURLToPath(new URL("../branding/", import.meta.url));

/**
 * Favicon files from the brand kit, served at the site root as the kit's
 * HTML snippet expects. They are read from `branding/favicon/` unchanged,
 * so there is no second copy to keep in sync.
 */
const faviconFiles = [
  "favicon.ico",
  "favicon.svg",
  "apple-touch-icon.png",
  "icon-192.png",
  "icon-512.png",
  "icon-512-maskable.png",
];

const contentTypes: Record<string, string> = {
  ico: "image/x-icon",
  svg: "image/svg+xml",
  png: "image/png",
};

function brandFavicons(): Plugin {
  const read = (name: string) => readFileSync(`${brandingDir}favicon/${name}`);
  return {
    name: "nunatak-brand-favicons",
    configureServer(server) {
      server.middlewares.use((req, res, next) => {
        const name = req.url?.split("?")[0]?.slice(1) ?? "";
        if (!faviconFiles.includes(name)) return next();
        res.setHeader("Content-Type", contentTypes[name.split(".").pop() ?? ""] ?? "application/octet-stream");
        res.end(read(name));
      });
    },
    generateBundle() {
      for (const name of faviconFiles) {
        this.emitFile({ type: "asset", fileName: name, source: read(name) });
      }
    },
  };
}

export default defineConfig({
  plugins: [react(), brandFavicons()],
  server: {
    // The app imports logo files and tokens from ../branding.
    fs: { allow: [".", brandingDir] },
    proxy: {
      "/healthz": "http://127.0.0.1:8080",
      "/api": "http://127.0.0.1:8080",
      "/dl": "http://127.0.0.1:8080",
    },
  },
  build: {
    target: "es2022",
  },
  test: {
    environment: "jsdom",
    setupFiles: ["./src/test-setup.ts"],
  },
});
