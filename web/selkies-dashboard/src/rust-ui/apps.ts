/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The applications of the session for the Rust interface: the catalog and its
 * icons, which are fetched when the interface first asks for them, and what is
 * installed and under way, which the session says.
 * @module
 */
import * as yaml from 'js-yaml';
import { getLastServerSettings } from '@/utils';
import {
  appsCatalog,
  appsSnapshot,
  jobFinished,
  jobForApp,
  sendAppsRequest,
  subscribeApps,
} from '../../../selkies-web-core/lib/app-commands.ts';
import { errorMessage, fields, hasFields } from '../../../selkies-web-core/lib/narrow.ts';
import { sessionAuthHeaders, withSessionToken } from '../../../selkies-web-core/lib/session-token.ts';
import type { WasmAppEntry, WasmAppJobInfo, WasmUiBridge } from './wasm-bridge';

/** Fetch timeout for remote or local proot-apps metadata catalogs. */
const APPS_CATALOG_TIMEOUT_MS = 10_000;
/** Fetch timeout for individual application icon assets. */
const APP_ICON_TIMEOUT_MS = 8_000;
/** Square pixel resolution for decoded RGBA8 application icons uploaded to GPU. */
const APP_ICON_SIZE = 48;
/** Maximum number of concurrent application icon fetch/decode operations. */
const MAX_CONCURRENT_ICON_LOADS = 6;

/** One entry of the proot-apps metadata YAML catalog. */
interface CatalogApp {
  name: string;
  full_name: string;
  description: string;
  icon?: string;
  category?: string;
  disabled?: boolean;
}

/** Runtime guard validating one catalog app entry from `metadata.yml`. */
function isCatalogApp(entry: unknown): entry is CatalogApp {
  return hasFields(entry, {
    name: 'string',
    full_name: 'string',
    description: 'string',
    icon: ['string', 'undefined'],
    category: ['string', 'undefined'],
    disabled: ['boolean', 'undefined'],
  });
}

/** Loads an image blob via an `HTMLImageElement` fallback (used for SVG icons). */
function loadImageFromBlob(blob: Blob): Promise<HTMLImageElement> {
  return new Promise((resolve, reject) => {
    const objectUrl = URL.createObjectURL(blob);
    const img = new Image();
    img.decoding = 'async';
    img.onload = () => {
      URL.revokeObjectURL(objectUrl);
      resolve(img);
    };
    img.onerror = () => {
      URL.revokeObjectURL(objectUrl);
      reject(new Error('Image decode failed'));
    };
    img.src = objectUrl;
  });
}

/** Keeps the interface's list of applications current. */
export class AppsFeed {
  private readonly bridge: WasmUiBridge;
  private readonly changed: () => void;
  private readonly unsubscribe: () => void;
  private disposed = false;
  private appsCatalogEntries: CatalogApp[] = [];
  private appsCatalogUrl: string | null = null;
  private appsCatalogIconUrl: ((name: string) => string) | null = null;
  private appsCatalogLocal = true;
  private appsCatalogError: string | null = null;
  private appsCatalogFetching = false;
  private readonly uploadedIcons = new Set<string>();
  private readonly iconQueuedNames = new Set<string>();
  private readonly iconQueue: CatalogApp[] = [];
  private iconActiveLoads = 0;
  private iconCanvas: HTMLCanvasElement | null = null;
  private iconCtx: CanvasRenderingContext2D | null = null;


  /**
   * Starts following the session's applications.
   * @param bridge The interface.
   * @param changed Called when it has something new to draw.
   */
  constructor(bridge: WasmUiBridge, changed: () => void) {
    this.bridge = bridge;
    this.changed = changed;
    this.unsubscribe = subscribeApps(() => { this.push(); });
  }

  /** Stops following them. */
  dispose(): void {
    this.disposed = true;
    this.unsubscribe();
  }

  /** Fetches the catalog again where the server's new settings name another. */
  settingsChanged(): void {
    const next = appsCatalog(getLastServerSettings(), withSessionToken);
    if (this.appsCatalogUrl !== null && next.metadata !== this.appsCatalogUrl) void this.load(true);
    else if (this.appsCatalogEntries.length > 0 || this.appsCatalogError !== null) this.push();
  }

  act(op: string, app?: string, jobId?: string): void {
    if (op === 'refresh' || op === 'list') {
      const commandEnabled = getLastServerSettings()?.command_enabled?.value === true;
      if (commandEnabled) {
        sendAppsRequest('list');
      }
      const needsRefetch = this.appsCatalogEntries.length === 0 || this.appsCatalogError !== null;
      void this.load(needsRefetch);
      return;
    }
    if (op === 'launch' || op === 'install' || op === 'remove' || op === 'update') {
      if (app) sendAppsRequest(op, app);
      return;
    }
    if (op === 'cancel' || op === 'clear') {
      const parsedId = jobId !== undefined ? Number.parseInt(jobId, 10) : undefined;
      sendAppsRequest(op, undefined, parsedId !== undefined && Number.isFinite(parsedId) ? parsedId : undefined);
    }
  }

  private async load(force: boolean): Promise<void> {
    const serverSettings = getLastServerSettings();
    const catalog = appsCatalog(serverSettings, withSessionToken);
    if (!force && this.appsCatalogUrl === catalog.metadata && this.appsCatalogEntries.length > 0) {
      this.push();
      this.enqueueAppIcons(this.appsCatalogEntries);
      return;
    }
    if (this.appsCatalogFetching) return;
    this.appsCatalogFetching = true;
    try {
      const resp = await fetch(catalog.metadata, {
        credentials: catalog.local ? 'same-origin' : 'omit',
        headers: catalog.local ? sessionAuthHeaders() : undefined,
        signal: AbortSignal.timeout(APPS_CATALOG_TIMEOUT_MS),
      });
      if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
      const text = await resp.text();
      const loaded: unknown = yaml.load(text);
      const listed = fields(loaded).include;
      const entries = Array.isArray(listed) ? listed.filter(isCatalogApp).filter((item) => !item.disabled) : [];
      if (this.disposed) return;
      if (this.appsCatalogUrl !== catalog.metadata) {
        this.uploadedIcons.clear();
        this.iconQueuedNames.clear();
        this.iconQueue.length = 0;
      }
      this.appsCatalogEntries = entries;
      this.appsCatalogUrl = catalog.metadata;
      this.appsCatalogIconUrl = catalog.icon;
      this.appsCatalogLocal = catalog.local;
      this.appsCatalogError = null;
    } catch (err) {
      console.warn('Failed to fetch apps catalog:', err);
      if (!this.disposed) {
        this.appsCatalogUrl = catalog.metadata;
        this.appsCatalogError = `Failed to load apps catalog: ${errorMessage(err)}`;
      }
    } finally {
      this.appsCatalogFetching = false;
    }
    if (!this.disposed) {
      this.push();
      if (this.appsCatalogEntries.length > 0) {
        this.enqueueAppIcons(this.appsCatalogEntries);
      }
    }
  }

  wantIcons(names: readonly string[]): void {
    if (names.length === 0 || this.appsCatalogEntries.length === 0) return;
    const requested = new Set(names);
    const matching = this.appsCatalogEntries.filter((entry) => requested.has(entry.name));
    if (matching.length > 0) {
      this.enqueueAppIcons(matching, true);
    }
  }

  private enqueueAppIcons(entries: readonly CatalogApp[], prioritize = false): void {
    if (!this.appsCatalogIconUrl || entries.length === 0) return;
    for (const entry of entries) {
      if (!entry.icon) continue;
      if (this.uploadedIcons.has(entry.name) || this.iconQueuedNames.has(entry.name)) continue;
      this.iconQueuedNames.add(entry.name);
      if (prioritize) {
        this.iconQueue.unshift(entry);
      } else {
        this.iconQueue.push(entry);
      }
    }
    this.pumpIconQueue();
  }

  private pumpIconQueue(): void {
    while (!this.disposed && this.iconActiveLoads < MAX_CONCURRENT_ICON_LOADS && this.iconQueue.length > 0) {
      const entry = this.iconQueue.shift();
      if (!entry) break;
      this.iconActiveLoads += 1;
      void this.loadAndUploadAppIcon(entry).finally(() => {
        this.iconActiveLoads -= 1;
        this.pumpIconQueue();
      });
    }
  }

  private getIconCanvasCtx(): CanvasRenderingContext2D | null {
    if (!this.iconCanvas) {
      const canvas = document.createElement('canvas');
      canvas.width = APP_ICON_SIZE;
      canvas.height = APP_ICON_SIZE;
      this.iconCanvas = canvas;
      this.iconCtx = canvas.getContext('2d', { willReadFrequently: true });
    }
    return this.iconCtx;
  }

  private async loadAndUploadAppIcon(entry: CatalogApp): Promise<void> {
    if (this.disposed || !entry.icon || !this.appsCatalogIconUrl || this.uploadedIcons.has(entry.name)) {
      return;
    }
    const url = this.appsCatalogIconUrl(entry.icon);
    if (!url) return;

    try {
      const resp = await fetch(url, {
        credentials: this.appsCatalogLocal ? 'same-origin' : 'omit',
        headers: this.appsCatalogLocal ? sessionAuthHeaders() : undefined,
        mode: this.appsCatalogLocal ? 'same-origin' : 'cors',
        signal: AbortSignal.timeout(APP_ICON_TIMEOUT_MS),
      });
      if (!resp.ok || this.disposed) return;
      const blob = await resp.blob();
      if (this.disposed || blob.size === 0) return;

      const ctx = this.getIconCanvasCtx();
      if (!ctx) return;

      let bitmap: ImageBitmap | null = null;
      let source: CanvasImageSource;
      let srcW = 0;
      let srcH = 0;
      try {
        if (typeof createImageBitmap === 'function') {
          try {
            bitmap = await createImageBitmap(blob);
            source = bitmap;
            srcW = bitmap.width;
            srcH = bitmap.height;
          } catch {
            const img = await loadImageFromBlob(blob);
            source = img;
            srcW = img.naturalWidth || img.width;
            srcH = img.naturalHeight || img.height;
          }
        } else {
          const img = await loadImageFromBlob(blob);
          source = img;
          srcW = img.naturalWidth || img.width;
          srcH = img.naturalHeight || img.height;
        }
        if (this.disposed || srcW <= 0 || srcH <= 0) return;

        const scale = Math.min(APP_ICON_SIZE / srcW, APP_ICON_SIZE / srcH);
        const dw = Math.max(1, Math.round(srcW * scale));
        const dh = Math.max(1, Math.round(srcH * scale));
        const dx = Math.floor((APP_ICON_SIZE - dw) / 2);
        const dy = Math.floor((APP_ICON_SIZE - dh) / 2);

        ctx.clearRect(0, 0, APP_ICON_SIZE, APP_ICON_SIZE);
        ctx.drawImage(source, dx, dy, dw, dh);
        const imageData = ctx.getImageData(0, 0, APP_ICON_SIZE, APP_ICON_SIZE);
        const rgba = new Uint8Array(imageData.data.buffer, imageData.data.byteOffset, imageData.data.byteLength);
        const texId = this.bridge.uploadIcon(entry.name, APP_ICON_SIZE, APP_ICON_SIZE, rgba);
        if (texId > 0) {
          this.uploadedIcons.add(entry.name);
          this.changed();
        }
      } finally {
        bitmap?.close();
      }
    } catch {
      // Fall back silently to the pure-Rust initial medallion on CORS/404/decode errors.
    }
  }

  push(): void {
    if (this.disposed) return;
    const snap = appsSnapshot();
    const installedSet = new Set(snap.installed ?? []);
    const commandEnabled = getLastServerSettings()?.command_enabled?.value === true;
    const entries: WasmAppEntry[] = [];
    const seen = new Set<string>();

    for (const item of this.appsCatalogEntries) {
      seen.add(item.name);
      const job = jobForApp(snap, item.name);
      const pending = job && !jobFinished(job) ? job : null;
      entries.push({
        name: item.name,
        full_name: item.full_name,
        description: item.description,
        category: item.category ?? '',
        icon: item.icon ?? '',
        installed: installedSet.has(item.name),
        running_job: pending ? String(pending.id) : null,
      });
    }

    for (const installedName of installedSet) {
      if (seen.has(installedName)) continue;
      const job = jobForApp(snap, installedName);
      const pending = job && !jobFinished(job) ? job : null;
      entries.push({
        name: installedName,
        full_name: installedName,
        description: '',
        category: '',
        icon: '',
        installed: true,
        running_job: pending ? String(pending.id) : null,
      });
    }

    const jobs: WasmAppJobInfo[] = snap.jobs.map((job) => ({
      id: job.id,
      app: job.app,
      op: job.op,
      state: job.state,
      phase: job.phase,
      progress: job.progress === null ? null : Math.max(0, Math.min(1, job.progress / 100)),
      code: job.code,
      lines: job.lines,
      current: job.current,
    }));

    this.bridge.pushEvent({
      type: 'apps_list',
      entries,
      jobs,
      error: this.appsCatalogError,
      command_enabled: commandEnabled,
    });
    this.changed();
  }
}
