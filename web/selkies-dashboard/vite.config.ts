/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

import { codecovRollupPlugin } from "@codecov/rollup-plugin"
import { readFileSync } from "node:fs"
import path from "path"
import tailwindcss from "@tailwindcss/vite"
import react from "@vitejs/plugin-react"
import { minify } from "html-minifier-next"
import { defineConfig, loadEnv, type ConfigEnv, type Plugin } from "vite"
import { reloadOnLostFile } from "../selkies-web-core/lib/page-reload.ts"

// The build's statistics go to Codecov's bundle analysis where CI hands it the
// upload token. The plugin is typed for Rollup, whose hooks Vite's bundler runs as they are:
// its objects are Vite's by shape, which `isPlugin` checks
const isPlugin = <T extends object>(plugin: T): plugin is T & Plugin => "name" in plugin;
function bundleAnalysis(bundleName: string): Plugin[] {
  const uploadToken = process.env.CODECOV_TOKEN;
  if (!uploadToken) return [];
  return codecovRollupPlugin({ enableBundleAnalysis: true, bundleName, uploadToken, telemetry: false }).filter(isPlugin);
}

// The built pages' HTML, minified after every other transform
function minifyHtml(): Plugin {
  return {
    name: "minify-html",
    apply: "build",
    transformIndexHtml: {
      order: "post",
      handler: (html) =>
        minify(html, {
          removeComments: true,
          collapseWhitespace: true,
          collapseBooleanAttributes: true,
          removeAttributeQuotes: false,
          removeEmptyAttributes: true,
          minifyCSS: true,
          minifyJS: true,
          minifyURLs: true,
        }),
    },
  }
}

// The entry page of a host that streams its own monitors: the dashboard's page, starting the
// dashboard through the entry that brings their panels along (src/monitors.tsx)
const MONITORS_PAGE = path.resolve(import.meta.dirname, "monitors.html");
function monitorsPage(): Plugin {
  return {
    name: "monitors-page",
    enforce: "pre",
    resolveId: (id) => (id === MONITORS_PAGE ? id : undefined),
    load(id) {
      if (id !== MONITORS_PAGE) return undefined;
      const page = readFileSync(path.resolve(import.meta.dirname, "index.html"), "utf8");
      const own = page.replace("src/main.tsx", "src/monitors.tsx");
      if (own === page) throw new Error("index.html loads no src/main.tsx");
      return own;
    },
  }
}

// The script that loads a page again when it lost a file, inline in each page's
// head: a `pre` hook's tags stand ahead of the files Vite adds there
function pageReload(): Plugin {
  return {
    name: "selkies-page-reload",
    apply: "build",
    transformIndexHtml: {
      order: "pre",
      handler: () => [{ tag: "script", children: `(${reloadOnLostFile.toString()})()`, injectTo: "head" }],
    },
  }
}

// https://vite.dev/config/
export default ({ mode }: ConfigEnv) => {
  const env = loadEnv(mode, process.cwd(), '');
  const inject = env.SELKIES_INJECT === '1' || env.SELKIES_INJECT === 'true';
  const downloadsPath = env.SELKIES_UPLOAD_DIR || '~/Desktop';

  return defineConfig({
    // Relative asset URLs so the dist works when served under a subfolder prefix.
    base: '',
    plugins: [monitorsPage(), react(), tailwindcss(), pageReload(), minifyHtml(), ...bundleAnalysis("selkies-dashboard")],
    resolve: {
      alias: {
        "@": path.resolve(import.meta.dirname, "./src"),
      },
    },
    server: {
      // Dev-server exposure is opt-in: bind loopback unless SELKIES_VITE_HOST is set
      // (parity with selkies-web-core).
      host: process.env.SELKIES_VITE_HOST || '127.0.0.1',
      allowedHosts: process.env.SELKIES_VITE_HOST ? true : undefined,
      // main.tsx imports the touch gamepad and the core's lib from the sibling packages.
      fs: { allow: ['.', '../universal-touch-gamepad', '../selkies-web-core'] },
    },
    build: {
      target: 'chrome94',
      chunkSizeWarningLimit: 1000,
      rollupOptions: {
        // Three pages: the dashboard, the dashboard of a host's own monitors, and the Pelorus
        // chat on a page of its own at pelorus/.
        input: {
          main: path.resolve(import.meta.dirname, "index.html"),
          monitors: MONITORS_PAGE,
          pelorus: path.resolve(import.meta.dirname, "pelorus/index.html"),
        },
        output: {
          manualChunks: (id: string) => {
            if (id.includes('node_modules')) {
              if (id.includes('@base-ui')) {
                return 'base-ui';
              }
              if (id.includes('react') || id.includes('lucide-react')) {
                return 'vendor';
              }
            }
          }
        }
      }
    },
    define: {
      // if inject=false -> undefined, so runtime falls back to localStorage/default
      'window.__SELKIES_INJECTED_PATH_PREFIX__': inject ? JSON.stringify(downloadsPath) : 'undefined'
    }
  })
}
