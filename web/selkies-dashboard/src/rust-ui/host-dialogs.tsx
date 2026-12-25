/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * React host dialog bridge for the pure-Rust WebAssembly UI overlay.
 *
 * Mounts a minimal React root inside `#dashboard-root` so the full-featured
 * Selkies `Apps` catalog (categories, search, icons, detail view, job console)
 * and `FilesDialog` (file browser, upload, download) open over the WASM canvas
 * with synchronized light/dark theming and zero `DashboardProvider` dependency.
 * @module
 */
import React, { useEffect, useSyncExternalStore } from 'react';
import ReactDOM from 'react-dom/client';
import { ThemeProvider, useTheme } from '@/components/ui/theme-provider';
import { Apps } from '@/panels/apps';
import { FilesDialog } from '@/panels/files';

/** Modal dialog identifiers hosted by React for the pure-Rust UI overlay. */
export type HostDialogKind = 'apps' | 'files';

/** Imperative controller returned by `mountHostDialogs`. */
export interface HostDialogsController {
  /** Opens the requested host dialog (`'apps'` or `'files'`). */
  open: (kind: HostDialogKind) => void;
  /** Closes whichever host dialog is currently open. */
  close: () => void;
  /** Synchronously reports whether any host dialog is currently open. */
  isOpen: () => boolean;
  /** Synchronizes the host `ThemeProvider` dark/light polarity with the Rust UI. */
  setDark: (dark: boolean) => void;
  /** Unmounts the React root and removes the host container element. */
  dispose: () => void;
}

/** Optional lifecycle hooks passed to `mountHostDialogs`. */
export interface HostDialogsOptions {
  /** Initial dark appearance polarity matching the Rust UI startup theme. */
  initialDark?: boolean;
  /** Called whenever a host dialog opens or closes. */
  onOpenChange?: (open: boolean) => void;
}

interface HostDialogSnapshot {
  dialog: HostDialogKind | null;
  dark: boolean | null;
}

/**
 * Mounts the React host dialog root inside `dashboardRoot` and returns an
 * imperative controller for opening and closing `Apps` and `FilesDialog`.
 * @param dashboardRoot `#dashboard-root` container created by `main.tsx`.
 * @param options Optional initial theme polarity and open-state listener.
 * @returns Controller for opening, closing, querying, theming, and disposing host dialogs.
 */
export function mountHostDialogs(
  dashboardRoot: HTMLElement,
  options: HostDialogsOptions = {},
): HostDialogsController {
  const container = document.createElement('div');
  container.id = 'selkies-rust-host-dialogs';
  container.className = 'allow-native-input';
  dashboardRoot.appendChild(container);

  let snapshot: HostDialogSnapshot = {
    dialog: null,
    dark: options.initialDark ?? null,
  };
  let disposed = false;
  const listeners = new Set<() => void>();

  const emit = (): void => {
    for (const listener of listeners) {
      listener();
    }
  };

  const setDialog = (next: HostDialogKind | null): void => {
    if (disposed || snapshot.dialog === next) return;
    const wasOpen = snapshot.dialog !== null;
    snapshot = { ...snapshot, dialog: next };
    emit();
    const nowOpen = next !== null;
    if (wasOpen !== nowOpen) {
      options.onOpenChange?.(nowOpen);
    }
  };

  const getSnapshot = (): HostDialogSnapshot => snapshot;
  const subscribe = (listener: () => void): (() => void) => {
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
    };
  };
  const closeDialog = (): void => {
    setDialog(null);
  };

  /** Keeps `ThemeProvider` aligned with explicit dark/light polarity updates from the Rust UI. */
  function ThemeSync({ dark }: { dark: boolean | null }): null {
    const { resolvedTheme, setTheme } = useTheme();
    useEffect(() => {
      if (dark === null) return;
      const target = dark ? 'dark' : 'light';
      if (resolvedTheme !== target) {
        setTheme(target);
      }
    }, [dark, resolvedTheme, setTheme]);
    return null;
  }

  /** Renders the real Selkies `Apps` and `FilesDialog` portals driven by the local store. */
  function HostDialogsView(): React.JSX.Element {
    const snap = useSyncExternalStore(subscribe, getSnapshot);

    return (
      <ThemeProvider defaultTheme="system" storageKey="theme">
        <ThemeSync dark={snap.dark} />
        <Apps isOpen={snap.dialog === 'apps'} onClose={closeDialog} />
        <FilesDialog
          open={snap.dialog === 'files'}
          onOpenChange={(nextOpen) => {
            if (!nextOpen) closeDialog();
          }}
        />
      </ThemeProvider>
    );
  }

  const root = ReactDOM.createRoot(container);
  root.render(
    <React.StrictMode>
      <HostDialogsView />
    </React.StrictMode>,
  );

  return {
    open(kind: HostDialogKind): void {
      setDialog(kind);
    },
    close(): void {
      setDialog(null);
    },
    isOpen(): boolean {
      return !disposed && snapshot.dialog !== null;
    },
    setDark(dark: boolean): void {
      if (disposed || snapshot.dark === dark) return;
      snapshot = { ...snapshot, dark };
      emit();
    },
    dispose(): void {
      if (disposed) return;
      const wasOpen = snapshot.dialog !== null;
      disposed = true;
      snapshot = { ...snapshot, dialog: null };
      listeners.clear();
      root.unmount();
      container.remove();
      if (wasOpen) {
        options.onOpenChange?.(false);
      }
    },
  };
}
