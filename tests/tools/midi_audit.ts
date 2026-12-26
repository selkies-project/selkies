/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * How a page hands the client's MIDI devices to the session (lib/midi.ts):
 * nothing asked of the browser until the setting is on; SysEx asked for along
 * with the rest, and the rest alone where only SysEx is withheld; each input
 * named to the server with the tab's id, its messages sent with their time
 * stamps, and the input taken back as its device goes or the setting turns off;
 * all of them named again to a server the page connects to anew; none on a page
 * that is not to play them; and the setting turned off, until the user turns it
 * on, where the browser refuses or the session has nowhere to publish them. The
 * browser's Web MIDI is a stand-in the checks step by hand.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { type StandIn, standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [midi] ${label}  ${JSON.stringify(detail)}`);
}

/** One MIDI input of the machine. */
class FakeInput implements StandIn<MIDIInput> {
    name: string | null;
    state: MIDIPortDeviceState = 'connected';
    onmidimessage: ((event: MIDIMessageEvent) => void) | null = null;
    closed = 0;

    constructor(name: string | null) { this.name = name; }

    close(): Promise<MIDIPort> { this.closed++; return Promise.resolve(standIn<MIDIPort>({})); }

    /** Plays `bytes`, received `ms` into the page's life. */
    play(bytes: number[], ms: number): void {
        this.onmidimessage?.(standIn<MIDIMessageEvent>({ data: Uint8Array.from(bytes), timeStamp: ms }));
    }
}

/** What the browser is asked for, and how it answers. */
const asked: boolean[] = [];
let answer: (sysex: boolean) => Promise<void> = () => Promise.resolve();
let allowed: PermissionState = 'prompt';
const inputs = new Map<string, MIDIInput>();
/** The access the browser gives, and what the page has it call as a device comes or goes. */
const access = standIn<MIDIAccess>({ inputs: standIn<MIDIInputMap>({ values: () => inputs.values() }), onstatechange: null });
/** Has the page look at the inputs again. */
const plugged = (): void => { access.onstatechange?.(standIn<MIDIConnectionEvent>({})); };
Object.defineProperty(globalThis, 'navigator', {
    configurable: true,
    value: standIn<Navigator>({
        requestMIDIAccess: async (options?: MIDIOptions) => {
            asked.push(options?.sysex === true);
            await answer(options?.sysex === true);
            return access;
        },
        permissions: { query: () => Promise.resolve(standIn<PermissionStatus>({ state: allowed })) },
    }),
});

/** The page's tab, as its storage has it. */
const TAB = '0123456789abcdef';
Object.defineProperty(globalThis, 'window', { value: { localStorage: { length: 0, getItem: () => null }, sessionStorage: { length: 1, getItem: () => TAB } } });

const { createMidi } = await import('../../web/selkies-web-core/lib/midi.ts');

const sent: string[] = [];
const stored = new Map<string, string>();
let changes = 0;
const page = (plays = (): boolean => true): ReturnType<typeof createMidi> => createMidi({
    plays,
    send: (message) => { sent.push(message); },
    readStored: (key) => stored.get(key) ?? null,
    store: (key, on) => { stored.set(key, String(on)); },
    changed: () => { changes++; },
});
/** Lets the promises an answer settles run. */
const settle = async (): Promise<void> => { for (let i = 0; i < 10; i++) await Promise.resolve(); };
/** What was sent since the last call. */
const said = (): string => sent.splice(0).join(' ');
/** The message that names an input. */
const named = (port: number, name: string): string => `midi,c,${port},${Buffer.from(name).toString('base64')},${TAB}`;
const settings = (value: boolean, locked = false): Record<string, { value: boolean; locked: boolean }> => ({ midi_enabled: { value, locked } });
const refuse = (): Promise<void> => Promise.reject(new DOMException('no', 'NotAllowedError'));

const keys = new FakeInput('Clavier maître 61');
const pads = new FakeInput('Pads');
const looped = new FakeInput('Selkies MIDI Pads');
inputs.set('a', standIn<MIDIInput>(keys)).set('b', standIn<MIDIInput>(looped));

let midi = page();
midi.resolve(settings(false));
await settle();
check('off, the browser is not asked', asked.length === 0 && !midi.held(), asked);
check('another message is not the setting', !midi.pick('setMediaKeys', true));
check('the setting is taken and stored', midi.pick('setMidi', true) && stored.get('midi_enabled') === 'true', [...stored]);
await settle();
check('the browser is asked once, for SysEx too', JSON.stringify(asked) === '[true]' && midi.held() && changes === 1, { asked, changes });
check('an input is named, and one the server published is not', said() === named(0, 'Clavier maître 61'));

keys.play([0x90, 60, 100], 1234.5678);
keys.play([0xf0, 0x7e, 0x7f, 0x06, 0x01, 0xf7], 1240);
check('its messages carry the browser\'s time in microseconds', said() === 'midi,m,0,1234568,903c64 midi,m,0,1240000,f07e7f0601f7');
keys.play([0xfe], 1300);
check('but Active Sensing is not sent', said() === '');

inputs.set('c', standIn<MIDIInput>(pads));
plugged();
plugged();
check('an input connected later is named once', said() === named(1, 'Pads'));
keys.state = 'disconnected';
plugged();
check('one that goes is taken back, and let go of', said() === 'midi,d,0' && keys.closed === 1 && keys.onmidimessage === null);
keys.state = 'connected';
plugged();
check('and is another once it is back', said() === named(2, 'Clavier maître 61'));

midi.disconnected();
pads.play([0x90, 36, 90], 2000);
check('without a connection nothing is sent', said() === '');
midi.resolve(settings(false));
check('the next server is told of every input', said() === `${named(1, 'Pads')} ${named(2, 'Clavier maître 61')}`);
midi.resolve(settings(false));
pads.play([0x80, 36, 64], 2100);
check('once, and hears them', said() === 'midi,m,1,2100000,802440' && asked.length === 1);

midi.permitted();
check('a server that takes them only now is told of them again', said() === `${named(1, 'Pads')} ${named(2, 'Clavier maître 61')}` && asked.length === 1);

midi.pick('setMidi', false);
check('turned off, all are taken back', said() === 'midi,d,1 midi,d,2' && !midi.held() && access.onstatechange === null && pads.closed === 1, { changes });

midi = page();
stored.set('midi_enabled', 'true');
midi.resolve(settings(false));
await settle();
check('the choice is kept for the next page', midi.held() && said() !== '');
midi.unavailable();
check('with nowhere to publish them, all are taken back', !midi.held() && said().split(' ').every((message) => message.startsWith('midi,d,')));
midi.resolve(settings(false));
await settle();
check('and stay so', !midi.held() && said() === '' && stored.get('midi_enabled') === 'true');
midi.pick('setMidi', true);
await settle();
check('until the user tries again', midi.held() && said() !== '');
midi.unavailable();
said();
midi = page();
midi.resolve(settings(false));
await settle();
check('or the page is loaded anew', midi.held() && said() !== '');

const open = pads.closed;
midi.close();
midi.resolve(settings(false));
await settle();
check('a core torn down gives them back and leaves the choice', !midi.held() && pads.closed === open + 1 && pads.onmidimessage === null
    && said() === '' && stored.get('midi_enabled') === 'true', [...stored]);

midi = page(() => false);
asked.length = 0;
midi.push({ midi_enabled: true });
midi.resolve(settings(true, true));
midi.pick('setMidi', true);
await settle();
check('a second display\'s page or a viewer\'s asks for none, however the setting is on', asked.length === 0 && !midi.held(), asked);

let plays = false;
midi = page(() => plays);
midi.resolve(settings(true, true));
await settle();
const early = asked.length;
plays = true;
midi.permitted();
await settle();
check('one the server says only later plays them asks then', early === 0 && asked.length === 1 && midi.held(), { early, asked });
midi.close();
said();

asked.length = 0;
let allow = (): void => { /* set as the browser is asked */ };
answer = () => new Promise((resolve) => { allow = resolve; });
midi = page(() => plays);
midi.resolve(settings(true, true));
plays = false;
allow();
await settle();
check('and one that turns out not to while the user is asked takes none', asked.length === 1 && !midi.held() && said() === '', asked);

midi = page();
asked.length = 0;
answer = refuse;
midi.resolve(settings(true, true));
midi.resolve(settings(true, true));
await settle();
midi.resolve(settings(true, true));
await settle();
check('a refusal is not asked about again', JSON.stringify(asked) === '[true]' && !midi.held(), asked);
stored.clear();
midi = page();
midi.pick('setMidi', true);
await settle();
check('nor on the next page', stored.get('midi_enabled') === 'false' && !midi.held(), [...stored]);

asked.length = 0;
allowed = 'granted';
answer = (sysex) => (sysex ? refuse() : Promise.resolve());
midi.pick('setMidi', true);
await settle();
check('without SysEx, the rest is taken', JSON.stringify(asked) === '[true,false]' && midi.held(), asked);
midi.pick('setMidi', false);

let give = (): void => { /* set as the browser is asked */ };
answer = () => new Promise((resolve) => { give = resolve; });
midi.pick('setMidi', true);
midi.pick('setMidi', false);
give();
await settle();
check('turned off while the user is asked, nothing is taken', !midi.held() && !midi.on());

Object.defineProperty(globalThis, 'navigator', { value: {}, configurable: true });
midi = page();
said();
midi.resolve(settings(true, true));
await settle();
check('without Web MIDI nothing is asked', !midi.held() && said() === '');

process.exit(failed ? 1 : 0);
