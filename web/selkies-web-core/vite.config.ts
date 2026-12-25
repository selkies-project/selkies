/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

import { readFileSync } from 'node:fs';
import { defineConfig, transformWithOxc, type Plugin } from 'vite';
import { codecovRollupPlugin } from '@codecov/rollup-plugin';
import { minify } from 'html-minifier-next';
import { reloadOnLostFile } from './lib/page-reload.ts';

// The build's statistics go to Codecov's bundle analysis where CI hands it the
// upload token. The plugin is typed for Rollup, whose hooks Vite's bundler runs as they are:
// its objects are Vite's by shape, which `isPlugin` checks
const isPlugin = <T extends object>(plugin: T): plugin is T & Plugin => 'name' in plugin;
function bundleAnalysis(bundleName: string): Plugin[] {
  const uploadToken = process.env.CODECOV_TOKEN;
  if (!uploadToken) return [];
  return codecovRollupPlugin({ enableBundleAnalysis: true, bundleName, uploadToken, telemetry: false }).filter(isPlugin);
}

// The built pages' HTML, minified after every other transform
function minifyHtml(): Plugin {
  return {
    name: 'minify-html',
    apply: 'build',
    transformIndexHtml: {
      order: 'post',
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
  };
}

// The script that loads a page again when it lost a file, inline in each page's
// head: a `pre` hook's tags stand ahead of the files Vite adds there
function pageReload(): Plugin {
  return {
    name: 'selkies-page-reload',
    apply: 'build',
    transformIndexHtml: {
      order: 'pre',
      handler: () => [{ tag: 'script', children: `(${reloadOnLostFile.toString()})()`, injectTo: 'head' }],
    },
  };
}

// selkies-ws-core.ts inlines six lib modules into Blob workers by source
// (`?raw`): a bundler rename would leave the stringified copy's bindings
// unresolved. Vite hands back the raw file, so a TypeScript source would
// land in the worker verbatim and fail to parse; run it through the OXC
// transform and hand the worker the emitted JavaScript instead. Only those
// five are inlined this way.
const RAW_TS_MODULES = new Set([
  'lib/decode-gate.ts',
  'lib/decode-pace.ts',
  'lib/opus-module.ts',
  'lib/webtransport-repair.ts',
  'lib/webtransport-socket.ts',
  'lib/wire-codecs.ts',
]);
function stripRawTs(): Plugin {
  return {
    name: 'selkies-strip-raw-ts',
    enforce: 'pre',
    async load(id) {
      if (!id.includes('?raw')) return;
      const file = id.split('?')[0];
      const rel = file.split(/[\\/]/).join('/').replace(/^.*selkies-web-core\//, '');
      if (!RAW_TS_MODULES.has(rel)) return;
      const source = readFileSync(file, 'utf8');
      const { code } = await transformWithOxc(source, file);
      return { code: `export default ${JSON.stringify(code)};`, map: null };
    },
  };
}

// libopus in WASM for the engines without WebCodecs audio, served from codecs/
// beside the bundle for them to import on first use; no other engine loads it.
// The package's two modules go out as one file, for lib/opus-module.ts to ask
// for again where the request failed.
function opusWasm(): Plugin {
  const pkg = new URL('./node_modules/libopus-wasm/', import.meta.url);
  const IMPORT = 'import createLibopusModule from "./generated/libopus.generated.mjs";';
  const EXPORT = 'export default Module;';
  const files = (): Record<string, string | Buffer> => {
    const index = readFileSync(new URL('dist/index.js', pkg), 'utf8');
    const generated = readFileSync(new URL('dist/generated/libopus.generated.mjs', pkg), 'utf8');
    if (!index.includes(IMPORT) || !generated.includes(EXPORT)) throw new Error(`libopus-wasm changed: its index.js needs \`${IMPORT}\`, the generated module \`${EXPORT}\``);
    return {
      'codecs/libopus-wasm/index.js': index.replace(IMPORT, () => generated.replace(EXPORT, 'const createLibopusModule = Module;')),
      'codecs/libopus-wasm/LICENSE': readFileSync(new URL('LICENSE', pkg)),
      'codecs/libopus-wasm/THIRD_PARTY_NOTICES.md': readFileSync(new URL('THIRD_PARTY_NOTICES.md', pkg)),
    };
  };
  return {
    name: 'selkies-opus-wasm',
    configureServer(server) {
      const served = files();
      server.middlewares.use((req, res, next) => {
        const name = (req.url || '').split('?')[0].replace(/^\//, '');
        if (!served[name]) return next();
        res.setHeader('Content-Type', name.endsWith('.js') ? 'text/javascript' : 'text/plain');
        res.end(served[name]);
      });
    },
    generateBundle() {
      for (const [fileName, source] of Object.entries(files())) this.emitFile({ type: 'asset', fileName, source });
    },
  };
}

// Restarts the dev server when a file Vite does not track as a module changes.
function restartOnChange(globs: string[]): Plugin {
  const patterns = globs.map((glob) => new RegExp(
    '(^|/)' + glob.replace(/[.+^${}()|[\]\\]/g, '\\$&')
                  .replace(/\*\*/g, '\0')
                  .replace(/\*/g, '[^/]*')
                  .replace(/\0/g, '.*') + '$'));
  return {
    name: 'selkies-restart-on-change',
    apply: 'serve',
    configureServer(server) {
      server.watcher.add(globs);
      const onChange = (file: string) => {
        const path = file.split(/[\\/]/).join('/');
        if (patterns.some((pattern) => pattern.test(path))) void server.restart();
      };
      server.watcher.on('add', onChange);
      server.watcher.on('change', onChange);
    },
  };
}

export default defineConfig({
  base: '',
  server: {
    // Dev-server exposure is opt-in: bind loopback unless SELKIES_VITE_HOST is set
    // (e.g. SELKIES_VITE_HOST=0.0.0.0 for LAN testing). Vite restricts allowed hosts
    // to loopback by default; wide binding also opts into allowing all hosts.
    host: process.env.SELKIES_VITE_HOST || '127.0.0.1',
    allowedHosts: process.env.SELKIES_VITE_HOST ? true : undefined,
  },
  plugins: [
    pageReload(),
    minifyHtml(),
    opusWasm(),
    stripRawTs(),
    restartOnChange(['selkies-core.ts', 'lib/**', 'selkies-version.txt']),
    ...bundleAnalysis('selkies-web-core'),
  ],
  build: {
    target: 'chrome94',
    rollupOptions: {
      input: {
        main: './index.html',
      },
      output: {
        entryFileNames: 'selkies-core.js'
      }
    }
  },
  worker: {
    format: 'es',
    rollupOptions: {
      output: {
        entryFileNames: '[name]-[hash].js'
      }
    }
  }
})
