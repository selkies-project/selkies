/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What the page can do that is its own rather than a setting of the session:
 * showing another of the host's displays, the keys a phone's keyboard lacks,
 * and the Pelorus page. The interface lists them by name in the card each
 * belongs to, and a press comes back by the name.
 * @module
 */
import { t } from '@/i18n';
import { hostMonitorPanels } from '@/panels/host-monitors';
import { pelorusPageURL } from '@/pelorus/page-url';
import { pickClipboardImage, sendClipboardImage } from '@/lib/clipboard-image';
import { CITATION_URL, isRenamed } from '@/lib/credit';
import { PALETTE_CHORDS, PALETTE_KEYS, PROJECT_URL } from '@/state/dashboard';
import { getPrefixedKey, getPrintJobs, getRoutePrefix, isMobileClient, storedBool, storeItem } from '@/utils';
import { picksOf, type Session } from './session';
import type { WasmPageTool } from './wasm-bridge';

/** One of the page's tools with what it does. */
interface Tool extends WasmPageTool { run: (sent: (picture: File) => void) => void }

/** The keys that stay down until pressed again or used. */
const HELD = [['Control', 'ControlLeft', 'CTRL'], ['Alt', 'AltLeft', 'ALT'], ['Meta', 'MetaLeft', 'WIN']] as const;

/** Saves what `href` names as `name`, on a phone in a page of its own. */
function saveLink(href: string, name: string, beside: boolean): void {
  const anchor = document.createElement('a');
  Object.assign(anchor, { href, download: name }, beside ? { target: '_blank', rel: 'noopener' } : {});
  document.body.appendChild(anchor);
  anchor.click();
  anchor.remove();
}

/** Whatever shows or arranges the host's displays. */
function displayTools({ dashboard: d, displays }: Session): Tool[] {
  const card = 'displays';
  // A second window with the same picture, which only a host that streams its own monitors has.
  const duplicate: Tool[] = d.renderable.secondScreenDuplicate && d.canAddScreen && !d.isSecondaryDisplay && !d.isViewer && !d.isViewShare
    ? [{ card, id: 'display:duplicate', name: t('sections.screen.duplicateScreenTitle'), on: null, run: d.duplicateScreen }] : [];
  if (displays.length === 0) return duplicate;
  const tools: Tool[] = displays.map(({ id, label }) => ({
    card, id: `display:${id}`, name: label, on: !d.gridView && id === d.displayId, run: () => { d.switchDisplay(id); },
  }));
  if (d.isViewer || d.isViewShare) return tools;
  tools.push({ card, id: 'display:grid', name: t('sections.screen.displayGridMenu'), on: d.gridView, run: d.toggleGridView });
  tools.push({
    card, id: 'display:window', name: t('sections.screen.displayOpenWindowTitle', { n: displays.findIndex(({ id }) => id === d.displayId) + 1 }),
    on: null, run: () => { d.openDisplayWindow(d.displayId); },
  });
  if (d.renderable.secondScreenDuplicate && hostMonitorPanels()) {
    tools.push({ card, id: 'display:manager', name: t('sections.screen.displayManagerMenu'), on: null, run: () => { d.openDialog('displays'); } });
  }
  return [...tools, ...duplicate];
}

/** The machine's MIDI devices, which a browser that has them can hand the session. */
function streamTools({ dashboard: d }: Session): Tool[] {
  const { coreButtons, midiToggle } = d.renderable;
  if (!coreButtons || !midiToggle || d.isSecondaryDisplay || d.isViewer || d.isViewShare) return [];
  return [{ card: 'streams', id: 'stream:midi', name: t('topMenu.midi'), on: d.midi, run: d.toggleMidi }];
}

/** The picture put on the session's clipboard last, until it is taken out of sight. */
let sentPicture: File | null = null;

/** What puts a picture on the session's clipboard, where it takes pictures, and what puts the last one out of sight. */
function clipboardTools(session: Session): Tool[] {
  if (!session.dashboard.renderable.binaryClipboard || picksOf(session).enable_binary_clipboard !== true) return [];
  return [{
    card: 'clipboard', id: 'clipboard:picture', name: t('clipboard.uploadImage'), on: null,
    run: (sent) => {
      pickClipboardImage((file) => {
        if (!sendClipboardImage(file)) return;
        sentPicture = file;
        sent(file);
      });
    },
  }, ...(sentPicture ? [{
    card: 'clipboard', id: 'clipboard:clear', name: t('clipboard.clearImage'), on: null, run: () => { sentPicture = null; },
  } as const] : [])];
}

/** The documents the session printed, to print or to save, and the switch that prints each as it arrives. */
function printingTools({ dashboard: d }: Session): Tool[] {
  if (d.printJobCount === 0 || d.isSecondaryDisplay || d.isViewer || d.isViewShare) return [];
  const card = 'printing';
  const post = (message: object): void => { window.postMessage(message, window.location.origin); };
  const automatic = storedBool('print_auto', true);
  const tools: Tool[] = [{
    card, id: 'print:auto', name: t('sections.printing.automaticLabel'), on: automatic,
    run: () => {
      storeItem(getPrefixedKey('print_auto'), String(!automatic));
      post({ type: 'settings', settings: { print_auto: !automatic } });
    },
  }];
  getPrintJobs().forEach(({ name, url }, at) => {
    // A phone or a tablet prints only from its own viewer.
    if (!isMobileClient) {
      tools.push({ card, id: `print:print:${at}`, name: `${t('sections.printing.printButton')}: ${name}`, on: null, run: () => { post({ type: 'printRequest', url }); } });
    }
    tools.push({ card, id: `print:save:${at}`, name: `${t('sections.printing.saveButton')}: ${name}`, on: null, run: () => { saveLink(url, name, isMobileClient); } });
  });
  return tools;
}

/** The paper to cite, and the credit where the deployment goes by another name. */
function aboutTools({ dashboard: d }: Session): Tool[] {
  const link = (id: string, name: string, href: string): Tool => (
    { card: 'about', id: `about:${id}`, name, on: null, run: () => { window.open(href, '_blank', 'noopener'); } });
  return [
    ...(isRenamed(d) ? [link('selkies', t('poweredBy', { name: 'Selkies' }), PROJECT_URL)] : []),
    ...(d.renderable.shortcuts ? [link('paper', t('sections.shortcuts.citeNotice'), CITATION_URL)] : []),
  ];
}

/** The keys a touch client lacks. */
function keyTools({ dashboard: d }: Session): Tool[] {
  if (!d.isTouch || !d.renderable.softButtons) return [];
  const card = 'keys';
  const chord = (words: string): Tool => ({
    card, id: `chord:${words}`, name: words, on: null, own: !PALETTE_CHORDS.includes(words), run: () => { d.playChord(words); },
  });
  return [
    ...HELD.map(([key, code, name]): Tool => ({ card, id: `hold:${code}`, name, on: d.heldKeys[key], run: () => { d.holdKey(key, code); } })),
    ...[['TAB', 'Tab', 'Tab'], ['ESC', 'Escape', 'Escape'], ...PALETTE_KEYS].map(([name, key, code]): Tool => (
      { card, id: `key:${code}`, name, on: null, run: () => { d.pressKey(key, code); } })),
    ...[...new Set([...PALETTE_CHORDS, ...d.userChords])].map(chord),
  ];
}

/** The page of the Pelorus chat. */
function pelorusTools({ dashboard: d }: Session): Tool[] {
  if (window.__SELKIES_PELORUS__ !== true || d.isViewer || d.isViewShare) return [];
  return [{
    card: 'pelorus', id: 'pelorus:open', name: t('pelorus.popout'), on: null,
    run: () => { window.open(pelorusPageURL(getRoutePrefix()), '_blank', 'noopener'); },
  }];
}

const all = (session: Session): Tool[] => [
  ...streamTools(session), ...displayTools(session), ...clipboardTools(session), ...printingTools(session), ...keyTools(session), ...pelorusTools(session), ...aboutTools(session),
];

/**
 * The page's tools as they are now.
 * @param session The page's state.
 * @returns Them, without what they do.
 */
export function pageTools(session: Session): WasmPageTool[] {
  return all(session).map(({ card, id, name, on, own }) => ({ card, id, name, on, own: own === true }));
}

/**
 * Uses one of them, or adds or removes a chord of the user's own.
 * @param session The page's state.
 * @param id Its id.
 * @param sent Told of a picture once it is put on the session's clipboard.
 */
export function runPageTool(session: Session, id: string, sent: (picture: File) => void): void {
  const [, change, words] = /^chord:(add|remove):(.*)$/.exec(id) ?? [];
  if (words !== undefined) {
    if (change === 'add') session.dashboard.addChord(words);
    else session.dashboard.removeChord(words);
    return;
  }
  all(session).find((tool) => tool.id === id)?.run(sent);
}

/** @returns The picture put on the session's clipboard last, for an interface that starts over. */
export const lastSentPicture = (): File | null => sentPicture;
