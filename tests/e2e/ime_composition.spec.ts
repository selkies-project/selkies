/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// IME client paths: replayed composition traces must type the same text the
// IME committed locally, on every platform branch.
//
// Two event anatomies are replayed as DOM events against the real input.ts in
// Chromium (platform-spoofed via CDP where a branch needs it):
//
// - Real IBus (Linux Chrome): the commit arrives as textInput AFTER an
//   empty-data compositionend. A handler that only listens for textInput on
//   Linux erases every committed syllable a Chrome client sends from
//   Windows/macOS -- the "keeps replacing one symbol" report.
// - CDP-style (insertText API): textInput and compositionend BOTH carry the
//   commit. The end must see the stamp and clear the preedit instead of
//   typing the text a second time.
//
// Each preedit stage goes out as it is typed, and a commit of several CJK
// characters goes as one text commit, which the server binds in one keymap
// change; a commit the last update already streamed goes out once.
//
// A dashboard soft modifier is then held over the two soft-keyboard
// anatomies: Android Chromium reports a tap as keyCode 229 with no key or code
// and the letter only as the assist input's text, iOS names the key on the
// keydown and echoes it as text. Both must reach the wire as the one key under
// the held Control, neither dropped nor typed twice.
//
// Finally the two soft-keyboard anatomies of the assist field itself, captured
// from an iPad and an Android phone: iOS keeps the Pinyin preedit in the field
// as composition text (syllables set apart by U+2006), shortens it on
// Backspace, replaces it with the picked candidate, and confirms as a
// deleteCompositionText followed by an insertFromComposition of the same
// text; Android commits each letter as plain insertText with no composition at
// all. The wire must carry the preedit as a rolling diff and the commit
// exactly once.
//
// The `dead-keys` block types on a US-International keyboard as Chromium on
// Windows forwards it, where the key after a dead one it does not combine with
// writes two characters (it's), and on a German one as Chromium on Linux does,
// where only the char event says what the two keys make (ê).
//
// The page is tools/ime_client_page.html. The `client` block runs every
// branch twice, once for each `ime_preedit`: `remote` streams the preedit into
// the session as above; `page` shows it in a box on the page, so mid-syllable
// the box holds the preedit and the wire only the syllables committed before
// it, and every commit goes out whole with no BackSpace before it. Changing
// the setting mid-composition carries the preedit across.
//
// The `completion-*` blocks are the case `page` exists for, in a real session:
// a GTK entry (tools/gtk_entry_probe.c) that completes inline, as a browser's
// address bar completes from its history, so after each letter that starts a
// known word the rest of it stands selected. The page composes through
// Blink's own IME path over CDP (f, fi, fir, fire, then the commit 🔥) and by
// the ibus-hangul order above (한글), in each mode on its own server. That the
// entry completes at all is checked first, by plain keys. In `remote` the
// commit's BackSpaces take the selection rather than the preedit, so a
// letter stays in front of the commit (f🔥, 한한글): those checks pin the
// defect, so that the `page` pass is not a pass against a program that never
// completed. In `page` nothing reaches the session before the commit, the box
// shows the preedit, and the entry holds the commit alone. They run on X11
// under the server's window manager, on the capture compositor, and with
// kwin_wayland nested on it as the session's compositor, where text goes in
// through KWin's fake input and a batch its keymap cannot spell by a
// clipboard paste (the two-emoji commit). KWin types the syllable and its
// BackSpace in order, so 한글 comes out right there in `remote` too, and each
// commit takes seconds to land, which its waits allow for.
import { spawn, spawnSync, type ChildProcessByStdio } from 'node:child_process';
import { createInterface } from 'node:readline';
import type { Readable } from 'node:stream';

import type { Browser, Page } from '@playwright/test';
import { chromium, test, webkit } from '@playwright/test';

import { fields, stringOr } from '../../web/selkies-web-core/lib/narrow.ts';
import { launchBrowser, launchChromium } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { Desktop } from '../lib/desktop.ts';
import { REPO, sleep, suiteOf } from '../lib/env.ts';
import { Host, runtimeDir } from '../lib/host.ts';
import { builtTool } from '../lib/keys.ts';
import { WIRE_TAP_JS } from '../lib/page.ts';
import { serveTypeScript } from '../lib/static.ts';
import { waitWsVideo, within } from '../lib/stream.ts';

const PAGE = '/tests/tools/ime_client_page.html';

type Step = readonly (string | null)[];
type Group = Step[];

// Captured on Linux Chrome with a live ibus-hangul engine: the preedit rolls
// forward, cancels to an empty update, compositionend arrives data-less, and
// the commit rides the textInput after it.
const IBUS_SYLLABLE: readonly (readonly [string, string])[] = [
    ['compositionupdate', 'PRE1'],
    ['compositionupdate', 'FULL'],
    ['compositionupdate', ''],
    ['textInput', ''],
    ['compositionend', ''],
    ['textInput', 'FULL'],
];
// CDP-driven anatomy: the commit is in textInput and in the compositionend data.
const CDP_SYLLABLE: readonly (readonly [string, string])[] = [
    ['compositionupdate', 'PRE1'],
    ['compositionupdate', 'FULL'],
    ['textInput', 'FULL'],
    ['compositionend', 'FULL'],
];

const groups = (template: readonly (readonly [string, string])[], syllables: readonly (readonly [string, string])[]): Group[] =>
    syllables.map(([p, f]) => template.map(([kind, data]) => [kind, data.replace('PRE1', p).replace('FULL', f)]));

const IBUS_GROUPS = groups(IBUS_SYLLABLE, [['ㅎ', '한'], ['ㄱ', '글'], ['ㅇ', '안'], ['ㄴ', '녕']]);
const CDP_GROUPS = groups(CDP_SYLLABLE, [['ㅎ', '한'], ['ㄱ', '글']]);
const IBUS_EXPECT = '한글안녕';
const IBUS_PROBES = ['한', '한글', '한글안', '한글안녕'];
const IBUS_PROBE_IDX = 1;
const CDP_EXPECT = '한글';

const WIN_UA = 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36';
const LINUX_UA = 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36';
const MAC_UA = 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36';

const SOFT_CHORD_EXPECT = ['kd,65507', 'kd,99', 'ku,99', 'ku,65507'];

const SEP = '\u2006';
// iPad, Chinese Pinyin keyboard: d d d, Backspace, candidate 大的.
const IOS_ASSIST: Step[] = [
    ['keydown', 'd'],
    ['compositionstart', ''],
    ['compositionupdate', 'd'],
    ['input', 'd', 'd', 'insertCompositionText'],
    ['keyup', 'd'],
    ['keydown', 'd'],
    ['compositionupdate', `d${SEP}d`],
    ['input', `d${SEP}d`, `d${SEP}d`, 'insertCompositionText'],
    ['keyup', 'd'],
    ['keydown', 'd'],
    ['compositionupdate', ['d', 'd', 'd'].join(SEP)],
    ['input', ['d', 'd', 'd'].join(SEP), ['d', 'd', 'd'].join(SEP), 'insertCompositionText'],
    ['keyup', 'd'],
    ['keydown', 'Backspace'],
    ['compositionupdate', `d${SEP}d`],
    ['input', `d${SEP}d`, `d${SEP}d`, 'insertCompositionText'],
    ['keyup', 'Backspace'],
    ['compositionupdate', '大的'],
    ['input', '大的', '大的', 'insertCompositionText'],
    ['input', null, '', 'deleteCompositionText'],
    ['textInput', '大的'],
    ['input', '大的', '大的', 'insertFromComposition'],
    ['compositionend', '大的'],
];
const IOS_ASSIST_EXPECT = '大的';
// Android, Gboard Chinese keyboard: the picked word arrives as plain text,
// and an English keyboard commits letter by letter the same way.
const ANDROID_ASSIST: Step[] = [
    ['keydown', 'Unidentified'],
    ['textInput', '得到的'],
    ['input', '得到的', '得到的', 'insertText'],
    ['keyup', 'Unidentified'],
    ['keydown', 'Unidentified'],
    ['textInput', ' '],
    ['input', ' ', ' ', 'insertText'],
    ['keyup', 'Unidentified'],
    ['keydown', 'Unidentified'],
    ['textInput', 'x'],
    ['input', 'x', 'x', 'insertText'],
    ['keyup', 'Unidentified'],
];
const ANDROID_ASSIST_EXPECT = '得到的 x';

interface Replay {
    name: string;
    groups: Group[];
    expect: string;
    mid?: string[];
}

const IBUS: Replay = { name: 'ibus anatomy', groups: IBUS_GROUPS, expect: IBUS_EXPECT, mid: IBUS_PROBES };
const CDP: Replay = { name: 'cdp anatomy', groups: CDP_GROUPS, expect: CDP_EXPECT };

const js = (page: Page, code: string): Promise<unknown> => within(page.evaluate(code));
const call = (page: Page, fn: string, ...args: unknown[]): Promise<unknown> => js(page, `window.${fn}(${args.map((a) => JSON.stringify(a)).join(', ')})`);
const strings = (v: unknown): string[] => (Array.isArray(v) ? v.filter((m): m is string => typeof m === 'string') : []);
const same = (a: unknown, b: unknown): boolean => JSON.stringify(a) === JSON.stringify(b);
const r = (v: unknown): string => JSON.stringify(v);

async function ready(page: Page, url: string): Promise<void> {
    await page.goto(`${url}${PAGE}`);
    await page.waitForFunction('window.__ready === true || window.__errs.length > 0', undefined, { timeout: 15_000 });
}

/** Where a branch shows the preedit: `ime_preedit`'s two values. */
type Preedit = 'remote' | 'page';

async function runBranch(res: Checks, url: string, tag: string, platform: string | null, ua: string | null, replays: readonly Replay[], engine: 'chromium' | 'firefox' | 'webkit' = 'chromium', preedit: Preedit = 'remote'): Promise<boolean> {
    const browser: Browser = engine === 'firefox' ? await launchBrowser('firefox') : await (engine === 'webkit' ? webkit : chromium).launch({ headless: true });
    const onPage = preedit === 'page';
    tag = `${preedit}: ${tag}`;
    try {
        const context = await browser.newContext(ua ? { userAgent: ua } : {});
        const page = await context.newPage();
        if (platform && engine === 'chromium') {
            const cdp = await context.newCDPSession(page);
            await cdp.send('Emulation.setUserAgentOverride', { userAgent: ua ?? '', platform });
        }
        await ready(page, url);
        const errs = strings(await js(page, 'window.__errs'));
        res.check(`${tag}: input.ts constructs`, errs.length === 0, errs);
        if (errs.length) return false;
        if (onPage) await call(page, '__preeditOnPage', true);
        let ok = true;
        for (const replay of replays) {
            await js(page, 'window.__sent = []');
            let midOk = true;
            if (replay.mid) {
                await call(page, '__replayWithProbe', replay.groups, IBUS_PROBE_IDX);
                await sleep(400);
                const gotMid = await js(page, 'window.__mid');
                if (onPage) {
                    // Each syllable is in the box mid-syllable, and the session holds only those committed before it.
                    const gotBox = await js(page, 'window.__midBox');
                    const wire = ['', ...replay.mid.slice(0, -1)];
                    const box = replay.groups.map((g) => g[IBUS_PROBE_IDX][1]);
                    midOk = same(gotMid, wire) && same(gotBox, box);
                    res.check(`${tag}: mid-syllable the box shows the preedit and nothing of it reaches the session`, midOk,
                              `wire=${r(gotMid)} expect=${r(wire)} box=${r(gotBox)} expect=${r(box)}`);
                } else {
                    midOk = same(gotMid, replay.mid);
                    res.check(`${tag}: preedit text rolls forward mid-syllable`, midOk, `mid=${r(gotMid)} expect=${r(replay.mid)}`);
                }
            } else {
                await call(page, '__replay', replay.groups);
                await sleep(400);
            }
            const got = await js(page, 'window.__decodeWire()');
            const one = got === replay.expect;
            ok = ok && one && midOk;
            res.check(`${tag}: ${replay.name} mirrors local text remotely`, one, `remote=${r(got)} expect=${r(replay.expect)}`);
            if (onPage) {
                const backspaces = strings(await js(page, 'window.__sent')).filter((m) => m === 'kd,65288').length;
                const box = await js(page, 'window.__box()');
                ok = ok && backspaces === 0 && box === null;
                res.check(`${tag}: ${replay.name} sends no BackSpace and leaves no box`, backspaces === 0 && box === null, `backspaces=${backspaces} box=${r(box)}`);
            }
        }
        await js(page, 'window.__sent = []');
        await js(page, "window.__dispatch('compositionstart', ''); window.__dispatch('compositionupdate', '한');");
        const during = await js(page, 'window.__decodeWire()');
        const duringBox = await js(page, 'window.__box()');
        await js(page, "window.__dispatch('compositionend', '')");
        const afterBox = await js(page, 'window.__box()');
        const shown = onPage ? during === '' && duringBox === '한' && afterBox === null : during === '한';
        ok = ok && shown;
        res.check(onPage ? `${tag}: a preedit stage shows in the box and reaches nothing` : `${tag}: a preedit stage shows as it is typed`,
                  shown, `during=${r(during)} box=${r(duringBox)} after=${r(afterBox)}`);
        await js(page, 'window.__sent = []');
        // The commit rides the end, or the textInput after a clear-only end where the engine commits there.
        await js(page, `(() => {
            window.__dispatch('compositionstart', ''); window.__dispatch('compositionupdate', 'nihao');
            window.__dispatch('compositionend', '你好');
            if (!window.__sent.some((m) => m.startsWith('co,'))) {
                try { window.__dispatch('textInput', '你好'); } catch (e) { /* no TextEvent */ }
            }
        })()`);
        await sleep(350);
        const commits = strings(await js(page, 'window.__sent')).filter((m) => m.startsWith('co,'));
        const whole = same(commits, ['co,end,你好']);
        ok = ok && whole;
        res.check(`${tag}: a commit of several CJK characters goes as one text commit`, whole, `commits=${r(commits)}`);
        await js(page, 'window.__sent = []');
        // Blink's order for a commit (CDP's insertText too): the last update carries it, then textInput and the end.
        await js(page, `(() => {
            window.__dispatch('compositionstart', ''); window.__dispatch('compositionupdate', 'nihao');
            window.__dispatch('compositionupdate', '你好');
            try { window.__dispatch('textInput', '你好'); } catch (e) { /* no TextEvent */ }
            window.__dispatch('compositionend', '你好');
        })()`);
        await sleep(350);
        const sent = strings(await js(page, 'window.__sent'));
        if (onPage) {
            const alone = same(sent.filter((m) => !m.startsWith('kh,')), ['co,end,你好']);
            ok = ok && alone;
            res.check(`${tag}: a commit the last update carried is sent once, and nothing before it`, alone, `sent=${r(sent)}`);
        } else {
            const once = same(sent.filter((m) => m.startsWith('co,')), ['co,end,你好'])
                && sent.filter((m) => m === 'kd,65288').length === 5 && (await js(page, 'window.__decodeWire()')) === '你好';
            ok = ok && once;
            res.check(`${tag}: a commit the last update streamed is not typed again`, once, `sent=${r(sent.filter((m) => !m.startsWith('ku,')))}`);
        }
        return ok;
    } finally {
        await browser.close();
    }
}

/**
 * The setting changed while a composition runs takes the preedit along: from
 * the session into the box, the session's copy taken back, and from the box
 * into the session again.
 */
async function runSwitch(res: Checks, url: string): Promise<void> {
    const browser = await chromium.launch({ headless: true });
    try {
        const page = await browser.newPage();
        await ready(page, url);
        await js(page, "window.__sent = []; window.__dispatch('compositionstart', ''); window.__dispatch('compositionupdate', '한');");
        await call(page, '__preeditOnPage', true);
        const toPage = [await js(page, 'window.__decodeWire()'), await js(page, 'window.__box()')];
        res.check('turned to page mid-composition, the preedit leaves the session for the box', same(toPage, ['', '한']), r(toPage));
        await call(page, '__preeditOnPage', false);
        const toRemote = [await js(page, 'window.__decodeWire()'), await js(page, 'window.__box()')];
        res.check('turned back mid-composition, it is typed into the session again and the box goes', same(toRemote, ['한', null]), r(toRemote));
        await js(page, "window.__dispatch('compositionend', '')");

        // The box follows the stream when its layout changes and the preedit does not.
        await call(page, '__preeditOnPage', true);
        await js(page, "window.__dispatch('compositionstart', ''); window.__dispatch('compositionupdate', '한');");
        const left = "document.querySelector('.selkies-ime-preedit')?.getBoundingClientRect().left ?? null";
        const before = await js(page, left);
        await js(page, "document.getElementById('overlayInput').style.marginLeft = '200px'; window.dispatchEvent(new Event('resize'))");
        const after = await js(page, left);
        res.check('a layout change moves the box with the stream', typeof before === 'number' && typeof after === 'number' && after - before >= 150,
                  `left before=${r(before)} after=${r(after)}`);
        await js(page, "document.getElementById('overlayInput').style.marginLeft = ''; window.__dispatch('compositionend', '')");

        // Input taken away mid-composition ends it: nothing of it is typed later, and the next composition starts clean.
        await js(page, "window.__dispatch('compositionstart', ''); window.__dispatch('compositionupdate', '한')");
        await js(page, 'window.__input.detach_context(); window.__input.attach_context(); window.__sent = []');
        const composing = await js(page, 'window.__input.isComposing');
        await call(page, '__preeditOnPage', false);
        const leaked = await js(page, 'window.__decodeWire()');
        res.check('input taken away mid-composition leaves nothing composing and nothing to type', composing === false && leaked === '',
                  `composing=${r(composing)} typed=${r(leaked)}`);
    } finally {
        await browser.close();
    }
}

/**
 * The assist field's iOS and Android anatomies mirror the local text once,
 * and the field empties after. Run in WebKit, the only engine whose
 * InputEvent carries iOS's `deleteCompositionText` and
 * `insertFromComposition` names, and in Chromium, which blanks them, so the
 * handler is shown not to depend on either.
 */
async function runAssist(res: Checks, url: string, engine: 'chromium' | 'webkit'): Promise<void> {
    const browser = await (engine === 'webkit' ? webkit : chromium).launch({ headless: true });
    try {
        const page = await browser.newPage();
        await ready(page, url);
        for (const [name, steps, expect] of [['ios pinyin', IOS_ASSIST, IOS_ASSIST_EXPECT], ['android', ANDROID_ASSIST, ANDROID_ASSIST_EXPECT]] as const) {
            await js(page, 'window.__sent = []');
            await call(page, '__assistReplay', steps);
            await sleep(300);
            const got = await js(page, 'window.__decodeWire()');
            res.check(`${engine}: assist ${name} mirrors local text remotely`, got === expect, `remote=${r(got)} expect=${r(expect)}`);
            const sent = strings(await js(page, 'window.__sent'));
            const commits = sent.filter((m) => m === `kd,${0x01000000 + (expect.codePointAt(0) ?? 0)}`).length;
            res.check(`${engine}: assist ${name} types the commit once, not erased and retyped`, commits === 1, `presses=${commits} wire=${r(sent)}`);
            const value = await js(page, 'window.__assistValue()');
            res.check(`${engine}: assist ${name} leaves the field empty`, value === '', r(value));
        }
    } finally {
        await browser.close();
    }
}

/** A soft Control over an Android and an iOS soft-keyboard tap, on the wire as Ctrl+c once. */
async function runSoftChord(res: Checks, url: string): Promise<void> {
    const browser = await chromium.launch({ headless: true });
    try {
        const page = await browser.newPage();
        await ready(page, url);
        for (const platform of ['android', 'ios']) {
            await js(page, 'window.__sent = []');
            const got = await call(page, '__softChord', platform);
            res.check(`soft Control over a ${platform} keyboard tap sends Ctrl+c once`, same(got, SOFT_CHORD_EXPECT), `wire=${r(got)}`);
        }
    } finally {
        await browser.close();
    }
}

/** One key press as Chromium forwards it: the key it names, and the characters the system wrote for it. */
type ForwardedKey = readonly [key: string, code: string, virtualKey: number, chars: string];

const QUOTE: ForwardedKey = ['Dead', 'Quote', 222, ''];
const CIRCUMFLEX: ForwardedKey = ['Dead', 'Backquote', 192, ''];
/** What is pressed, and the text it makes: on a US-International keyboard on Windows, on a German one on Linux. */
const DEAD_KEYS: Readonly<Record<'Windows' | 'Linux', readonly (readonly [string, readonly ForwardedKey[]])[]>> = {
    Windows: [
        ['é', [QUOTE, ['é', 'KeyE', 69, 'é']]],
        ["it's", [['i', 'KeyI', 73, 'i'], ['t', 'KeyT', 84, 't'], QUOTE, ['s', 'KeyS', 83, "'s"]]],
        ["''", [QUOTE, ['Dead', 'Quote', 222, "''"]]],
        ["'x", [QUOTE, ["'", 'Space', 32, "'"], ['x', 'KeyX', 88, 'x']]],
    ],
    Linux: [
        ['ête', [CIRCUMFLEX, ['e', 'KeyE', 69, 'ê'], ['t', 'KeyT', 84, 't'], ['e', 'KeyE', 69, 'e']]],
        ['^x', [CIRCUMFLEX, [' ', 'Space', 32, '^'], ['x', 'KeyX', 88, 'x']]],
        ['^', [CIRCUMFLEX, ['Dead', 'Backquote', 192, '^']]],
        // Chromium takes the Enter and writes the accent alone.
        ['^', [CIRCUMFLEX, ['Process', 'Enter', 229, '^']]],
    ],
};

/**
 * A dead key and the key after it write what the system writes for them: the
 * composed character, or the accent and, on Windows, then the key's own
 * character where the two do not combine. Each key goes through Chromium's own
 * path as its window there sends it, a raw keydown and then a char event per
 * character.
 */
async function runDeadKeys(res: Checks, url: string, system: keyof typeof DEAD_KEYS): Promise<void> {
    const browser = await chromium.launch({ headless: true });
    try {
        const page = await browser.newPage();
        const cdp = await page.context().newCDPSession(page);
        const userAgentMetadata = { brands: [{ brand: 'Chromium', version: '131' }], platform: system, platformVersion: '15.0.0', architecture: 'x86', model: '', mobile: false };
        const windows = system === 'Windows';
        await cdp.send('Emulation.setUserAgentOverride', { userAgent: windows ? WIN_UA : LINUX_UA, platform: windows ? 'Win32' : 'Linux x86_64', userAgentMetadata });
        await ready(page, url);
        for (const [text, keys] of DEAD_KEYS[system]) {
            await js(page, 'window.__sent = []');
            for (const [key, code, windowsVirtualKeyCode, chars] of keys) {
                await cdp.send('Input.dispatchKeyEvent', { type: 'rawKeyDown', key, code, windowsVirtualKeyCode });
                for (const char of chars) await cdp.send('Input.dispatchKeyEvent', { type: 'char', key: char, code, text: char, unmodifiedText: char, windowsVirtualKeyCode: char.charCodeAt(0) });
                await cdp.send('Input.dispatchKeyEvent', { type: 'keyUp', key, code, windowsVirtualKeyCode });
            }
            await sleep(100);
            const got = await js(page, 'window.__decodeWire()');
            res.check(`dead keys on ${system} write ${text}`, got === text, `wire=${r(got)} of ${r(await js(page, 'window.__sent'))}`);
        }
        res.check(`the overlay keeps none of it on ${system}`, (await js(page, "document.getElementById('overlayInput').value")) === '');
    } finally {
        await browser.close();
    }
}

/**
 * The host IME places its candidates at the composition's caret, so a click on
 * the stream moves the overlay's caret there (selkies#667): an IME composition
 * started after a click at (900, 500) on a 1280x720 overlay laid out as the
 * client lays it out has its caret at the click, not at the overlay's left
 * edge. Read with caretPositionFromPoint, which Chromium answers inside a text
 * control.
 */
async function runAnchor(res: Checks, url: string): Promise<void> {
    const browser = await chromium.launch({ headless: true });
    try {
        const page = await browser.newPage({ viewport: { width: 1280, height: 720 } });
        await ready(page, url);
        await page.addStyleTag({ content: 'body { margin: 0 } #overlayInput { position: absolute; top: 0; left: 0; width: 1280px; height: 720px; padding: 0; margin: 0; border: none; opacity: 0 }' });
        await js(page, 'window.__input.attach_context()');
        const caretAt = async (x: number, y: number): Promise<number[] | null> => {
            const rect = await js(page, `(() => {
                const p = document.caretPositionFromPoint(${x}, ${y});
                const r = p && p.offsetNode && p.offsetNode.id === 'overlayInput' ? p.getClientRect() : null;
                return r ? [Math.round(r.left), Math.round(r.top), Math.round(r.bottom)] : null;
            })()`);
            return Array.isArray(rect) ? rect.filter((n): n is number => typeof n === 'number') : null;
        };
        for (const [x, y] of [[900, 500], [200, 120]] as const) {
            await page.mouse.click(x, y);
            const cdp = await page.context().newCDPSession(page);
            await cdp.send('Input.imeSetComposition', { text: '漢字', selectionStart: 2, selectionEnd: 2 });
            await sleep(100);
            const caret = await caretAt(x, y);
            res.check(`a composition after a click at (${x}, ${y}) starts its caret there`,
                      caret !== null && Math.abs(caret[0] - x) <= 2 && caret[1] <= y && y <= caret[2], `caret=${r(caret)}`);
            await cdp.send('Input.insertText', { text: '' });
            await js(page, "document.getElementById('overlayInput').value = ''");
            await cdp.detach();
        }
    } finally {
        await browser.close();
    }
}

/** The words the entry completes, and what each composition commits into it. */
const WORDS = ['fireplace', '한글'];
const FIRE_STAGES = ['f', 'fi', 'fir', 'fire'];
const FIRE_COMMITS = ['🔥', '🔥🔥'];
const KO_GROUPS = groups(IBUS_SYLLABLE, [['ㅎ', '한'], ['ㄱ', '글']]);
// The browser window, and so the desktop a nested compositor is sized to.
const WINDOW = [1280, 720] as const;

/** The GTK entry in the session, the texts it reported kept as they come. */
class Entry {
    readonly texts: string[] = [];
    focused = false;
    private readonly child: ChildProcessByStdio<null, Readable, null>;

    /** @param env Where it runs: `DISPLAY` or `WAYLAND_DISPLAY` with `XDG_RUNTIME_DIR`. */
    constructor(env: Record<string, string>) {
        const own: Record<string, string> = { NO_AT_BRIDGE: '1', GTK_IM_MODULE: 'gtk-im-context-simple' };
        for (const key of ['PATH', 'HOME', 'LANG', 'XDG_DATA_DIRS']) {
            const value = process.env[key];
            if (value !== undefined) own[key] = value;
        }
        this.child = spawn(builtTool('gtk_entry_probe', ['gtk+-3.0']), WORDS.map((w) => `complete=${w}`),
                           { env: { ...own, ...env }, stdio: ['ignore', 'pipe', 'ignore'] });
        createInterface({ input: this.child.stdout }).on('line', (line) => {
            let parsed: unknown;
            try {
                parsed = JSON.parse(line);
            } catch {
                return;
            }
            const f = fields(parsed);
            if (f.kind === 'ready') this.focused = true;
            const text = stringOr(f.text);
            if (f.kind === 'text' && text !== undefined) this.texts.push(text);
        });
    }

    /** @returns The entry's text as last reported. */
    get text(): string {
        return this.texts.at(-1) ?? '';
    }

    /**
     * Waits for the entry's text to be `want`, else for it to stand still for `quietMs`.
     * @param want The text hoped for.
     * @param timeoutS How long to wait for it.
     * @param quietMs How long a text that is not `want` must stand before it is taken as final.
     * @returns The text it came to.
     */
    async settle(want: string, timeoutS = 6, quietMs = 1500): Promise<string> {
        let seen = this.texts.length;
        let still = Date.now();
        for (const until = Date.now() + timeoutS * 1000; Date.now() < until && this.text !== want; await sleep(100)) {
            if (this.texts.length !== seen) [seen, still] = [this.texts.length, Date.now()];
            else if (Date.now() - still > quietMs && seen > 0) break;
        }
        return this.text;
    }

    /** @returns Whether the entry took the keyboard focus in time. */
    async ready(timeoutS = 20): Promise<boolean> {
        for (const until = Date.now() + timeoutS * 1000; Date.now() < until && !this.focused;) await sleep(100);
        return this.focused;
    }

    stop(): void {
        this.child.kill();
    }
}

/**
 * Whether a window manager runs on an X display: the supporting check window the root names,
 * naming itself.
 * @param display The display.
 * @param timeoutS How long to wait.
 * @returns Whether one runs.
 */
async function windowManager(display: string, timeoutS: number): Promise<boolean> {
    const check = (...args: string[]): string | undefined =>
        /window id # (0x[0-9a-f]+)/.exec(spawnSync('xprop', ['-display', display, ...args, '_NET_SUPPORTING_WM_CHECK'], { encoding: 'utf8' }).stdout ?? '')?.[1];
    for (const until = Date.now() + timeoutS * 1000; Date.now() < until; await sleep(100)) {
        const id = check('-root');
        if (id !== undefined && check('-id', id) === id) return true;
    }
    return false;
}

/** What the client sent the session since `mark` that types: keys and text commits. */
async function typedSince(page: Page, mark: number): Promise<string[]> {
    return strings(await js(page, `(window.__wireSent || []).slice(${mark})`)).filter((m) => m.startsWith('kd,') || m.startsWith('co,'));
}

/** How many messages the client has sent. */
async function wireMark(page: Page): Promise<number> {
    return Number(await js(page, '(window.__wireSent || []).length'));
}

/** The text of the page's preedit box, or null where there is none. */
function boxText(page: Page): Promise<unknown> {
    return js(page, "document.querySelector('.selkies-ime-preedit')?.textContent ?? null");
}

/**
 * Empties the entry by its own keys, Control+A and BackSpace.
 * @param timeoutS How long to wait for it to empty.
 * @param quietMs How long a text that is not empty must stand before it is taken as final.
 * @returns Whether it came to be empty.
 */
async function clearEntry(page: Page, entry: Entry, timeoutS: number, quietMs: number): Promise<boolean> {
    await page.keyboard.press('Control+a');
    await page.keyboard.press('Backspace');
    return (await entry.settle('', timeoutS, quietMs)) === '';
}

/**
 * One server with `ime_preedit` set by the operator, the entry in its session,
 * and each composition typed into it from a page.
 * @param res The checks.
 * @param host The server's host.
 * @param backend `x11`, `wl` (the capture compositor), or `wl-kwin` (KWin nested on it).
 * @param preedit The server's `ime_preedit`.
 */
async function runCompletion(res: Checks, host: Host, backend: string, preedit: Preedit): Promise<void> {
    const x11 = backend === 'x11';
    const kwin = backend === 'wl-kwin';
    const onPage = preedit === 'page';
    // KWin is slow to type: a commit outside its keymap lands 4-5 s after it is sent
    // (through fake input, or by paste for several), 한글 in 2-4 s, and plain keys
    // have missed a 1.5 s quiet window, most often just after it starts.
    const [waitS, quietMs] = kwin ? [15, 8000] : [6, 1500];
    const env: Record<string, string> = { SELKIES_IME_PREEDIT: preedit };
    if (x11) env.SELKIES_WM = 'true';
    const { url, pid } = await host.start({ label: `completion-${backend}-${preedit}`, wayland: !x11, env });
    let session: Desktop | null = null;
    let entry: Entry | null = null;
    const browser = await launchChromium();
    try {
        let where: Record<string, string>;
        if (x11) {
            const display = process.env.E2E_DISPLAY ?? '';
            // A window mapped before the window manager claims the screen is never given the focus.
            res.check(`${preedit}: the window manager runs`, await windowManager(display, 20));
            where = { DISPLAY: display, GDK_BACKEND: 'x11' };
        } else {
            const capture = await host.captureSocket();
            res.check(`${preedit}: the capture compositor announced its socket`, capture !== '', capture);
            let socket = capture;
            if (kwin) {
                session = new Desktop('kwin', true, runtimeDir(pid), WINDOW);
                if (!(await session.start(capture)) || session.socket === null) {
                    res.skip(`${preedit}: kwin_wayland runs nested`, session.why);
                    return;
                }
                socket = session.socket;
            }
            where = { XDG_RUNTIME_DIR: runtimeDir(pid), WAYLAND_DISPLAY: socket, GDK_BACKEND: 'wayland' };
        }
        entry = new Entry(where);
        const ctx = await browser.newContext({ viewport: { width: WINDOW[0], height: WINDOW[1] } });
        await ctx.addInitScript({ content: "window.__SELKIES_STREAMING_MODE__ = 'websockets';" });
        await ctx.addInitScript({ content: WIRE_TAP_JS });
        const page = await ctx.newPage();
        await page.goto(`${url}/`, { waitUntil: 'load' });
        res.check(`${preedit}: video flowing`, Boolean(await waitWsVideo(page)));
        res.check(`${preedit}: the GTK entry has the keyboard focus`, await entry.ready());
        // Not a click, which could land beside the entry.
        await page.focus('#overlayInput');
        await sleep(500);

        await page.keyboard.type('fire');
        res.check(`${preedit}: plain keys complete inline (fire to fireplace)`, (await entry.settle(WORDS[0], waitS, quietMs)) === WORDS[0], entry.text);
        res.check(`${preedit}: the entry empties`, await clearEntry(page, entry, waitS, quietMs), entry.text);

        const cdp = await ctx.newCDPSession(page);
        for (const commit of FIRE_COMMITS) {
            const mark = await wireMark(page);
            for (const stage of FIRE_STAGES) {
                await cdp.send('Input.imeSetComposition', { text: stage, selectionStart: stage.length, selectionEnd: stage.length });
                await sleep(120);
            }
            await sleep(500);
            const before = await typedSince(page, mark);
            const box = await boxText(page);
            if (onPage) {
                res.check(`${preedit}: composing fire sends nothing and the box shows it`, before.length === 0 && box === 'fire', { sent: before, box });
                res.check(`${preedit}: the entry is still empty before the commit`, entry.text === '', entry.text);
            }
            await cdp.send('Input.insertText', { text: commit });
            const got = await entry.settle(commit, waitS, quietMs);
            if (onPage) {
                res.check(`${preedit}: the entry holds the commit ${commit} alone`, got === commit, got);
            } else {
                res.check(`${preedit}: the entry keeps a letter of the preedit in front of the commit ${commit}`, got !== commit && got.endsWith(commit), got);
            }
            res.check(`${preedit}: the box is gone after the commit`, (await boxText(page)) === null);
            res.check(`${preedit}: the entry empties`, await clearEntry(page, entry, waitS, quietMs), entry.text);
        }

        const mark = await wireMark(page);
        let mid: unknown = null;
        for (const [i, g] of KO_GROUPS.entries()) {
            await js(page, `(() => {
                const el = document.getElementById('overlayInput');
                el.dispatchEvent(new CompositionEvent('compositionstart', { data: '' }));
                for (const [kind, data] of ${JSON.stringify(g.slice(0, 2))}) el.dispatchEvent(new CompositionEvent(kind, { data }));
            })()`);
            await sleep(300);
            if (i === 0) mid = [await typedSince(page, mark), await boxText(page), entry.text];
            await js(page, `(() => {
                const el = document.getElementById('overlayInput');
                for (const [kind, data] of ${JSON.stringify(g.slice(2))}) {
                    if (kind === 'textInput') {
                        const ev = document.createEvent('TextEvent');
                        ev.initTextEvent('textInput', true, true, window, data, 0, '');
                        el.dispatchEvent(ev);
                    } else {
                        el.dispatchEvent(new CompositionEvent(kind, { data }));
                    }
                }
            })()`);
            await sleep(300);
        }
        if (onPage) res.check(`${preedit}: composing 한 sends nothing, the entry stays empty, and the box shows it`, same(mid, [[], '한', '']), r(mid));
        const ko = await entry.settle(WORDS[1], waitS, quietMs);
        if (onPage) res.check(`${preedit}: the entry holds 한글`, ko === WORDS[1], ko);
        // KWin types the syllable and its BackSpace in order, so the entry comes out right there.
        else if (kwin) res.check(`${preedit}: the entry ends with 한글`, ko.endsWith(WORDS[1]), ko);
        else res.check(`${preedit}: the entry keeps the syllable twice (한한글)`, ko !== WORDS[1] && ko.endsWith(WORDS[1]), ko);
    } finally {
        entry?.stop();
        await session?.stop();
        await browser.close();
        await host.stop();
    }
}

/** The replays and commit paths of each platform branch, with the preedit shown where `preedit` says. */
async function runBranches(res: Checks, url: string, preedit: Preedit): Promise<void> {
    await runBranch(res, url, 'linux-ibus', null, null, [IBUS], 'chromium', preedit);
    await runBranch(res, url, 'win-ibus', 'Windows', WIN_UA, [IBUS], 'chromium', preedit);
    await runBranch(res, url, 'mac-ibus', 'MacIntel', MAC_UA, [IBUS], 'chromium', preedit);
    await runBranch(res, url, 'linux-cdp', null, null, [CDP, { ...CDP, name: 'two cdp syllables stay single' }], 'chromium', preedit);
    await runBranch(res, url, 'win-cdp', 'Windows', WIN_UA, [CDP], 'chromium', preedit);
    // WebKit (the Safari stand-in) commits a composition as textInput
    // before compositionend, the cdp anatomy; the ibus anatomy is the
    // reversed order a platform IME may deliver. Real macOS/iOS Safari
    // stays uncovered.
    await runBranch(res, url, 'webkit-textinput-first', null, null, [CDP], 'webkit', preedit);
    await runBranch(res, url, 'webkit-textinput-after', null, null, [IBUS], 'webkit', preedit);
    // Older Gecko builds dispatch no textInput at all; the handler asks
    // the engine which event carries the commit, so both anatomies must
    // land here.
    await runBranch(res, url, 'firefox-ibus', null, null, [IBUS], 'firefox', preedit);
    await runBranch(res, url, 'firefox-cdp', null, null, [CDP], 'firefox', preedit);
}

test('client', async () => {
    const res = new Checks('ime-client');
    const served = await serveTypeScript(REPO);
    try {
        const { url } = served;
        await runSoftChord(res, url);
        await runAnchor(res, url);
        await runAssist(res, url, 'webkit');
        await runAssist(res, url, 'chromium');
        await runBranches(res, url, 'remote');
        await runBranches(res, url, 'page');
        await runSwitch(res, url);
    } finally {
        await served.close();
    }
    res.finish();
});

test('dead-keys', async () => {
    const res = new Checks('ime-dead-keys');
    const served = await serveTypeScript(REPO);
    try {
        await runDeadKeys(res, served.url, 'Windows');
        await runDeadKeys(res, served.url, 'Linux');
    } finally {
        await served.close();
    }
    res.finish();
});

for (const backend of ['x11', 'wl', 'wl-kwin']) {
    test(`completion-${backend}`, async () => {
        const res = new Checks(`ime-completion-${backend}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            await runCompletion(res, host, backend, 'remote');
            await runCompletion(res, host, backend, 'page');
        } finally {
            await host.close();
        }
        res.finish();
    });
}
