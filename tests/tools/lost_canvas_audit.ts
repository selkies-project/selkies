/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What becomes of a canvas whose context the browser took back
 * (lib/lost-canvas.ts): it is hidden as its tab shows, ahead of the browser's
 * own word of the loss, and by a mark that a rewrite of its style leaves;
 * shown and drawn again once its context is back; and given up for another
 * once it stayed away from a page that shows for as long as the browser
 * tries, a tab in the back not counted for a loss nobody has told of. Of the
 * two kinds of loss only the WebGL one is claimed, since claiming a 2D one
 * ends the browser's attempts. The canvas, the page, and the clock are
 * stand-ins.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { mendLostCanvas } from '../../web/selkies-web-core/lib/lost-canvas.ts';
import { standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [lost-canvas] ${label}  ${JSON.stringify(detail)}`);
}

let now = 0;
let timers: { at: number; run: () => void }[] = [];
/** Moves the clock on, running what falls due. */
function pass(ms: number): void {
    now += ms;
    const due = timers.filter((t) => t.at <= now);
    timers = timers.filter((t) => t.at > now);
    for (const t of due) t.run();
}

/** An element with attributes. */
class Marked extends EventTarget {
    readonly marks = new Set<string>();
    setAttribute(name: string): void { this.marks.add(name); }
    removeAttribute(name: string): void { this.marks.delete(name); }
    hasAttribute(name: string): boolean { return this.marks.has(name); }
}
const rules: string[] = [];
const page = Object.assign(new EventTarget(), { hidden: false, documentElement: new Marked(), adoptedStyleSheets: [] as unknown[] });
Object.assign(globalThis, {
    document: page,
    CSSStyleSheet: class { replaceSync(text: string): void { rules.push(text); } },
    setTimeout: (run: () => void, ms: number) => { const t = { at: now + ms, run }; timers.push(t); return t; },
    clearTimeout: (t: unknown) => { timers = timers.filter((x) => x !== t); },
});
Object.defineProperty(globalThis, 'performance', { value: { now: () => now } });

/** One watched canvas and what was done about it. */
function watched(): { canvas: Marked; state: { lost: boolean; drawn: number; replaced: number }; hidden: () => boolean; stop: () => void } {
    const canvas = new Marked();
    const state = { lost: false, drawn: 0, replaced: 0 };
    const stop = mendLostCanvas(standIn<HTMLCanvasElement>(canvas), () => state.lost, () => { state.drawn++; }, () => { state.replaced++; });
    return { canvas, state, hidden: () => canvas.marks.has('data-context-lost'), stop };
}
const show = (shown: boolean): void => { page.hidden = !shown; page.dispatchEvent(new Event('visibilitychange')); };
const tell = (canvas: Marked, name: string): boolean => canvas.dispatchEvent(new Event(name, { cancelable: true }));

let it = watched();
show(false); show(true);
check('a canvas that keeps its context is left alone', !it.hidden() && timers.length === 0 && rules.length === 0, [timers.length, rules.length]);

show(false); it.state.lost = true; pass(60_000); show(true);
check('a 2D canvas lost in the back is hidden as the tab shows, before the browser tells', it.hidden(), rules);
check('by a rule no style of its own goes over', /canvas\[data-context-lost\] \{ visibility: hidden !important; \}/.test(rules.join()), rules);
check('its loss is not claimed, which would end the browser\'s attempts', tell(it.canvas, 'contextlost'));
pass(500); it.state.lost = false; tell(it.canvas, 'contextrestored');
check('it is shown and drawn again as its context is back', !it.hidden() && it.state.drawn === 1, it.state);
pass(10_000);
check('and is not replaced', it.state.replaced === 0 && timers.length === 0, [it.state, timers.length]);

it.state.lost = true; show(false); show(true); tell(it.canvas, 'contextlost'); pass(2900);
const early = it.state.replaced;
pass(200);
check('one whose context stays away is given up once the browser\'s own attempts are over', early === 0 && it.state.replaced === 1, [early, it.state.replaced]);
it.state.lost = false; tell(it.canvas, 'contextrestored');
check('and is not watched any more', it.state.drawn === 1, it.state);

it = watched();
it.state.lost = true;
check('a WebGL loss is claimed, without which its context never returns', !tell(it.canvas, 'webglcontextlost'));
check('and hides its canvas', it.hidden());
tell(it.canvas, 'webglcontextrestored');
check('a return without what it takes to draw counts for none', it.hidden() && it.state.drawn === 0, it.state);
show(false); pass(60_000);
check('nothing is replaced in the back', it.state.replaced === 0, it.state);
show(true); pass(0);
check('a WebGL canvas the browser gave up in the back is replaced as the tab shows', it.state.replaced === 1, it.state);

it = watched();
it.stop(); it.state.lost = true; show(true); tell(it.canvas, 'contextlost');
check('a watch that ended does nothing', !it.hidden() && timers.length === 0, timers.length);
check('one rule serves every canvas', rules.length === 1 && page.adoptedStyleSheets.length === 1, rules.length);

Reflect.deleteProperty(page, 'adoptedStyleSheets');
page.documentElement.marks.clear();
it = watched();
it.state.lost = true; tell(it.canvas, 'webglcontextlost'); pass(3000);
check('a page without room for the rule has its canvas replaced all the same', it.state.replaced === 1 && rules.length === 1, it.state);

console.log(`[lost-canvas] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
