/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The Rust interface as a user reaches it, by the names the dashboard's
 * controls go by.
 *
 * It is drawn on a canvas and keeps an element for each control beside it, in
 * its place and with its state, for screen readers. So a control is a locator
 * here too, of that element, and is read like any other; what is done with it
 * goes to the place it is drawn at, as a pointer's press does. `dashboard.ts`
 * calls this where a page has this interface, so that a suite does not ask
 * which one it has.
 * @module
 */

import { join } from 'node:path';

import type { Locator, Page } from '@playwright/test';

import { DASHBOARD_DIST, REPO, sleep } from './env.ts';
import { within } from './stream.ts';

/** The assembled web bundle, the only one with the interface's module in it (`scripts/ci/build-web.sh`). */
export const RUST_DIST: string = join(REPO, 'dist/web');

/** The interface as a layout beside `default`, `wish`, and `edge`; `rust-LOOK` has another of its looks than the sidebar's. */
export const RUST = 'rust';

/**
 * The server's environment for a layout: a dashboard's, or the Rust interface's.
 * @param layout `default`, `wish`, `edge`, `rust`, or `rust-LOOK`.
 * @returns The variables.
 */
export function layoutEnv(layout: string): Record<string, string> {
    if (layout !== RUST && !layout.startsWith(`${RUST}-`)) return { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_UI_LAYOUT: layout };
    return { SELKIES_WEB_ROOT: RUST_DIST, SELKIES_UI_RUST: 'true', SELKIES_UI_RUST_SHELL: layout.slice(RUST.length + 1) || 'classic' };
}

/** The element the interface keeps for a control, by the control's id. */
const elementOf = (id: string): string => `.selkies-ui-words [data-id="${id}"]`;
const told = (page: Page, id: string): Locator => page.locator(elementOf(id));

/** The dashboard's controls whose names differ from the setting they are of. */
const NAMES: Readonly<Record<string, string>> = {
    '.toggle-handle': 'activator',
    '.sidebar-menu-button': 'classic:menu',
    '.gaming-mode-button': 'control:input.gaming_mode',
    '.trackpad-mode-button': 'set:trackpad_mode',
    '.touch-scroll-button': 'set:touch_scroll',
    '.keyboard-toggle-button': 'set:keyboard_button',
    '.key-palette-toggle': 'classic:soft_keys_more',
    '.key-palette-input': 'chord:new',
    'text=/^CTR?L$/': 'tool:hold:ControlLeft',
    'button:has-text("Copy hidden text")': 'clipboard:copy_local',
    'button:has-text("Upload Image")': 'tool:clipboard:picture',
    '#trackpadSpeedSelect': 'set:trackpad_speed',
    '#touchGamepadToggle': 'gamepad:touch_toggle',
    '#gamepadRumbleToggle': 'gamepad:rumble_toggle',
    '#gamepadInputToggle': 'stream:gamepad',
    '#dashboardClipboardTextarea': 'clipboard:box',
    '#clipboardUpToggle': 'set:clipboard_send',
    '#clipboardDownToggle': 'set:clipboard_receive',
    '#encoderSelect': 'list:encoder',
    '#webcamEncoderSelect': 'list:webcam_encoder',
    '#rateControlSelect': 'list:rate_control_mode',
    '#streamModeSelect': 'list:transport',
    '#resolutionPresetSelect': 'list:resolution',
    '#uiScalingSelect': 'list:scaling_dpi',
    '#audioCodecSelect': 'list:audio_codec',
    '#audioInputSelect': 'list:audio_input',
    '#audioOutputSelect': 'list:audio_output',
    '#audioBufferSizeSlider': 'set:audio_target_buffer_ms',
    '#videoCRFSlider': 'set:video_crf',
    '#videoPaintoverCRFSlider': 'set:video_paintover_crf',
    '#videoPaintoverBurstSlider': 'set:video_paintover_burst_frames',
    '#videoFullColorToggle': 'set:video_fullcolor',
    '#video10BitToggle': 'set:video_10bit',
    '#refreshVideoButton': 'video:refresh',
    '#paintOverJpegQualitySlider': 'set:paint_over_jpeg_quality',
    '#preeditOnPageToggle': 'set:ime_preedit',
    '#manualWidthInput': 'size:width',
    '#manualHeightInput': 'size:height',
    '#printAutoToggle': 'tool:print:auto',
    '#files-content button:has-text("Upload Files")': 'files:upload_quick',
    '#files-content button:has-text("Download Files")': 'files:open',
    '#mediaPlayerSelect': 'list:media',
    '#mediaArtworkToggle': 'set:media_artwork',
    '#mediaKeysToggle': 'set:media_keys',
    '#mediaShuffle': 'media:shuffle',
    '#mediaRepeat': 'media:repeat',
    '#mediaNext': 'media:next',
    '#mediaPlay': 'media:play',
    '#mediaPause': 'media:pause',
    '#mediaVolume': 'slider:media_volume',
    '#mediaSeek': 'slider:media_seek',
};

/**
 * The id of the control the dashboard's `selector` names.
 * @param selector The dashboard's selector, or an id of this interface.
 * @returns The id.
 */
export function rustId(selector: string): string {
    const known = NAMES[selector];
    if (known !== undefined) return known;
    const key = /^\[data-(code|chord)=['"](.*)['"]\]$/.exec(selector);
    if (key) return `tool:${key[1] === 'code' ? 'key' : 'chord'}:${key[2]}`;
    const setting = /^#(\w+?)(Toggle|Slider)$/.exec(selector);
    // `hideOnBlurToggle` is the setting `hide_on_blur`.
    if (setting) return `set:${setting[1].replace(/[A-Z]/g, (letter) => `_${letter.toLowerCase()}`)}`;
    return selector;
}

/**
 * The selector of the element that lies where a control is drawn, for a suite that moves a pointer of its own.
 * @param selector The dashboard's selector, or an id of this interface.
 * @returns The selector here.
 */
export const rustSelector = (selector: string): string => elementOf(rustId(selector));

/**
 * Whether the page's server gave it the Rust interface, once it has said: the page asks as it starts.
 * @param page The client.
 * @returns Whether it did.
 */
export async function isRust(page: Page): Promise<boolean> {
    // The page asks once the first picture has come, or after 5 seconds without one.
    for (const end = Date.now() + 10_000; Date.now() < end; await sleep(100)) {
        const said = await within(page.evaluate((): unknown => Reflect.get(window, '__SELKIES_UI_RUST__')));
        if (typeof said === 'boolean') return said;
    }
    return false;
}

/** Waits for the element of a control to be there, or with `gone` to go. */
async function waits(page: Page, id: string, gone = false, forMs = 3000): Promise<boolean> {
    for (const end = Date.now() + forMs; Date.now() < end; await sleep(50)) {
        if (((await told(page, id).count()) > 0) !== gone) return true;
    }
    return false;
}

/** One control as the interface reports it: where it is, and what of its panel is in sight. */
interface Drawn { id: string; rect: [number, number, number, number]; clip?: [number, number, number, number] }

/** The middle of what of a control is in sight, or null where it is scrolled away. */
async function seen(page: Page, id: string): Promise<[number, number] | null> {
    const layout = "JSON.parse(window.__selkiesUiAgent?.('{\"cmd\":\"layout\"}') ?? '{}')";
    const { drawn, width, height } = await within(page.evaluate<{ drawn: Drawn[]; width: number; height: number }>(
        `({ drawn: ${layout}.tree?.elements ?? [], width: innerWidth, height: innerHeight })`));
    const found = drawn.find((one) => one.id === id);
    if (!found) return null;
    const [x, y, w, h] = found.rect;
    const [cx, cy, cw, ch] = found.clip ?? [0, 0, width, height];
    const [top, bottom] = [Math.max(y, cy, 0), Math.min(y + h, cy + ch, height)];
    const [left, right] = [Math.max(x, cx, 0), Math.min(x + w, cx + cw, width)];
    // A control cut to a sliver is one a user scrolls to first.
    return right > left && bottom - top > Math.min(h, 24) * 0.75 ? [(left + right) / 2, (top + bottom) / 2] : null;
}

/** Scrolls a control into sight with the wheel. */
async function inSight(page: Page, id: string): Promise<[number, number] | null> {
    for (let i = 0; i < 25; i++) {
        const at = await seen(page, id);
        if (at) return at;
        const box = await told(page, id).first().boundingBox();
        if (!box) return null;
        const height = await within(page.evaluate(() => window.innerHeight));
        await page.mouse.move(box.x + Math.min(8, box.width / 2), height * 0.6);
        await page.mouse.wheel(0, box.y > height * 0.4 ? 160 : -160);
        await sleep(250);
    }
    return null;
}

/** Presses a control where it is drawn: with the mouse, or a finger. */
async function press(page: Page, id: string, finger = false): Promise<void> {
    const at = await inSight(page, id);
    if (!at) throw new Error(`the interface shows no ${id} to press`);
    await (finger ? page.touchscreen.tap(...at) : page.mouse.click(...at));
    await sleep(200);
}

/** The field each page was last written in. */
const inField = new WeakMap<Page, string>();

/** Moves a slider with presses on its track until it stands at `value`, as it says itself. */
async function slide(page: Page, id: string, value: string): Promise<string[]> {
    const track = told(page, id).first();
    await inSight(page, id);
    const box = await track.boundingBox();
    if (!box) throw new Error(`the interface shows no ${id} to slide`);
    let [low, high] = [0, 1];
    for (let i = 0; i < 12; i++) {
        const now = parseFloat((await track.getAttribute('aria-valuetext')) ?? '');
        if (now === Number(value)) return [value];
        const at = (low + high) / 2;
        await page.mouse.click(box.x + box.width * at, box.y + box.height * 0.75);
        await sleep(200);
        if (parseFloat((await track.getAttribute('aria-valuetext')) ?? '') < Number(value)) low = at;
        else high = at;
    }
    throw new Error(`${id} does not come to stand at ${value}`);
}

/**
 * A control of the interface as a locator: read off the element kept for it,
 * and pressed, picked from, and written in where it is drawn.
 * @param page The client.
 * @param selector The control, by the dashboard's selector or its id.
 * @returns The locator, of nothing where the interface does not show it now.
 */
export function rustControl(page: Page, selector: string): Locator {
    const id = rustId(selector);
    const element = told(page, id).first();
    const writing = (): Locator => page.locator('input.allow-native-input:focus, textarea.allow-native-input:focus');
    const write = async (): Promise<void> => {
        // Another field that is written in still has the page's input.
        if (inField.get(page) !== id || !(await writing().count())) await press(page, id);
        inField.set(page, id);
        await writing().waitFor({ timeout: 3000 });
    };
    return Object.assign(element, {
        first: () => rustControl(page, selector),
        click: () => press(page, id),
        tap: () => press(page, id, true),
        scrollIntoViewIfNeeded: async () => { await inSight(page, id); },
        pressSequentially: async (text: string, options?: { delay?: number }) => { await write(); await page.keyboard.type(text, options); },
        press: async (key: string) => { await write(); await page.keyboard.press(key); },
        // What stands in a field is the page's own while it is written in.
        inputValue: async () => {
            if (id.startsWith('list:')) return (await rustChoices(page, id)).find((one) => one.picked)?.value ?? '';
            await write();
            return writing().inputValue();
        },
        fill: async (text: string) => { await write(); await writing().fill(text); },
        selectOption: async (value: string) => {
            if (id.startsWith('set:')) return slide(page, id, value);
            await press(page, id);
            const pick = `${picksOf(id)}${value}`;
            if (!(await waits(page, pick))) throw new Error(`${id} offers no ${value}`);
            await press(page, pick);
            return [value];
        },
    });
}

/** What the ids of a list's entries begin with. */
const picksOf = (id: string): string => (id === 'list:media' ? 'media:pick:' : `set:${id.replace(/^list:/, '')}:`);

/** One entry of a list. */
export interface Choice { value: string; text: string; disabled: boolean; picked: boolean }

/**
 * What a list offers: it is opened, read, and shut again.
 * @param page The client.
 * @param selector The list, by the dashboard's selector or its id.
 * @returns Its entries; none where the interface does not show the list.
 */
export async function rustChoices(page: Page, selector: string): Promise<Choice[]> {
    const id = rustId(selector);
    if (!(await waits(page, id, false, 1000))) return [];
    const prefix = picksOf(id);
    const picks = page.locator(`.selkies-ui-words [data-id^="${prefix}"]`);
    if (!(await picks.count())) await press(page, id);
    await picks.first().waitFor({ state: 'attached', timeout: 3000 }).catch(() => undefined);
    const found = await picks.evaluateAll((all, from) => all.map((e) => ({
        value: (e instanceof HTMLElement ? e.dataset.id ?? '' : '').slice(from),
        text: e.getAttribute('aria-label') ?? '',
        disabled: e.getAttribute('aria-disabled') === 'true',
        picked: e.getAttribute('aria-checked') === 'true',
    })), prefix.length);
    if (found.length) {
        await page.keyboard.press('Escape');
        for (const end = Date.now() + 3000; Date.now() < end && await picks.count();) await sleep(50);
    }
    return found;
}

/** What only the open interface has: the sidebar's look is shut by its handle, and has the button for fingers alone. */
const OPEN_SIGN = `${elementOf('close_dashboard')}, ${elementOf('classic:menu')}`;

/**
 * @param page The client.
 * @returns Whether the interface is open.
 */
export const rustIsOpen = async (page: Page): Promise<boolean> => (await page.locator(OPEN_SIGN).count()) > 0;

/** Waits for the interface to be open, or shut. */
async function waitsOpen(page: Page, open: boolean): Promise<void> {
    for (const end = Date.now() + 3000; Date.now() < end && (await rustIsOpen(page)) !== open;) await sleep(50);
}

/**
 * Waits for the interface to have come, which is after the picture.
 * @param page The client.
 * @returns Whether it came.
 */
export const rustThere = (page: Page): Promise<boolean> => waits(page, 'activator', false, 20_000);

/**
 * Opens the interface by its handle where it is shut.
 * @param page The client.
 */
export async function rustOpen(page: Page): Promise<void> {
    if (await rustIsOpen(page)) return;
    await rustThere(page);
    await press(page, 'activator');
    await waitsOpen(page, true);
}

/**
 * Shuts the interface where it is open, by its own button, or its handle where it has none.
 * @param page The client.
 */
export async function rustClose(page: Page): Promise<void> {
    if (!(await rustIsOpen(page))) return;
    await rustCloseMenu(page);
    await press(page, (await told(page, 'close_dashboard').count()) ? 'close_dashboard' : 'activator');
    await waitsOpen(page, false);
}

/** What the header's menu always has while it is open. */
const MENU_SIGN = 'classic:translucency';

/**
 * Shuts the header's menu where it is open.
 * @param page The client.
 */
export async function rustCloseMenu(page: Page): Promise<void> {
    if (!(await told(page, MENU_SIGN).count())) return;
    await press(page, 'classic:menu');
    await waits(page, MENU_SIGN, true);
}

/**
 * Unfolds or folds a section of the sidebar's look.
 * @param page The client, its interface open.
 * @param section The section's id.
 * @param open Unfold, or fold.
 * @returns Whether it is there.
 */
export async function rustSection(page: Page, section: string, open = true): Promise<boolean> {
    const head = `section:${section}:head`;
    if (!(await told(page, head).count())) return false;
    if (((await told(page, head).getAttribute('aria-expanded')) === 'true') !== open) {
        await press(page, head);
        await sleep(500);
    }
    return true;
}

/**
 * Brings a control up as a user finds it: opens the interface, and looks in
 * the header's menu, the section, or the view that has it.
 * @param page The client.
 * @param selector The control, by the dashboard's selector or its id.
 * @returns Its locator, or null where the interface does not offer it.
 */
export async function rustReach(page: Page, selector: string): Promise<Locator | null> {
    const id = rustId(selector);
    const here = async (): Promise<boolean> => (await told(page, id).count()) > 0;
    if (id !== 'activator') await rustOpen(page);
    // The elements follow what is drawn a moment later.
    if (await waits(page, id, false, 500)) return rustControl(page, id);
    if (await told(page, 'classic:menu').count()) {
        await rustCloseMenu(page);
        await press(page, 'classic:menu');
        await waits(page, MENU_SIGN);
        if (await here()) return rustControl(page, id);
        await rustCloseMenu(page);
    }
    if (/^tool:(key|chord):|^chord:new$/.test(id) && (await told(page, 'classic:soft_keys_more').count())) {
        await press(page, 'classic:soft_keys_more');
        if (await waits(page, id, false, 1000)) return rustControl(page, id);
    }
    const ids = (kind: string): Promise<string[]> => page.locator(`.selkies-ui-words [data-id^="${kind}:"]`)
        .evaluateAll((all) => all.map((e) => (e instanceof HTMLElement ? e.dataset.id ?? '' : '')));
    if (await told(page, 'drawer:toggle').count()) {
        await press(page, 'drawer:toggle');
        await sleep(500);
        if (await here()) return rustControl(page, id);
    }
    for (const tab of await ids('tab')) {
        await press(page, tab);
        if (await waits(page, id, false, 600)) return rustControl(page, id);
    }
    for (const head of (await ids('section')).filter((one) => one.endsWith(':head'))) {
        const section = head.split(':')[1];
        if ((await told(page, head).getAttribute('aria-expanded')) === 'true') continue;
        await rustSection(page, section);
        if (await here()) return rustControl(page, id);
        await rustSection(page, section, false);
    }
    return null;
}

/**
 * What the clipboard's part of the interface shows of the session's clipboard.
 * @param page The client.
 * @returns The text of its box; `hidden` where it says that there is one it does not show.
 */
export async function rustClipboard(page: Page): Promise<{ text: string; hidden: boolean }> {
    const box = await rustReach(page, 'clipboard:box');
    if (box === null) return { text: '<no box>', hidden: false };
    return { text: await box.inputValue(), hidden: (await told(page, 'clipboard:hidden').count()) > 0 };
}
