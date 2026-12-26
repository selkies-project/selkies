/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The MIDI devices of the client's machine, handed to the session.
 *
 * With `midi_enabled` on, the page takes the machine's MIDI inputs from the
 * browser (Web MIDI, which Safari does not have) and forwards what they play
 * over the input channel: `midi,c,<port>,<base64 name>,<tab>` names an input,
 * under a number of the page's own and with the tab's id, by which a page that
 * comes back finds it; `midi,m,<port>,<us>,<hex>` is one message of it, with
 * the browser's time stamp in microseconds, by which the server keeps the
 * spacing it was played with; and `midi,d,<port>` takes the input back, as its
 * device is unplugged or the setting turns off. The server publishes each as a
 * MIDI input of the session.
 *
 * The browser asks the user once, for SysEx along with the rest. Where it gives
 * nothing, the setting goes off until the user turns it on, on later pages too.
 * It also goes off where the session has nowhere to publish an input
 * (`midi_unavailable`), but the next page tries again, as a session can be
 * without a PipeWire daemon only for a time.
 *
 * A second display's page is the same browser, in which each note would be
 * played twice, and the server takes no viewer's input. Neither has the inputs,
 * however the setting comes to be on there.
 * @module
 */
import { stringToBase64 } from './clipboard-codec.ts';
import { MIDI_ENABLED_SPEC } from './conditional-settings.ts';
import { errorMessage } from './narrow.ts';
import { createSettingToggle, type SettingToggle, type StoredPicks } from './setting-toggle.ts';
import { pageTabId } from './util.ts';

/** The dashboard message that picks the setting. */
const PICK = 'setMidi';
/**
 * What the names of the inputs the server publishes begin with. A browser on
 * the server's own machine can list those too, and would hand each back.
 */
const PUBLISHED = 'Selkies MIDI ';
/**
 * Active Sensing, which some devices send several times a second. A listener
 * that has had one lets go of every note once they stop, as they would at each
 * stall of the network.
 */
const ACTIVE_SENSING = 0xfe;

/** A core's hold on the MIDI inputs, with the `midi_enabled` setting. */
export interface Midi extends SettingToggle {
  /** Whether the page has the machine's MIDI inputs. */
  held: () => boolean;
  /** Takes the server's word that the session has nowhere to publish an input. */
  unavailable: () => void;
  /**
   * Tells that the server has said what the page may do: whether it is one that
   * plays them, and that its input is taken, which may have been refused so far,
   * and the names of the devices with it.
   */
  permitted: () => void;
  /** Tells that the connection is gone, and with it all the server was told. */
  disconnected: () => void;
  /** Gives the machine's inputs back as the core is torn down or its session ends for good, and leaves the user's pick. */
  close: () => void;
}

/**
 * Asks the browser for the MIDI inputs, with SysEx, or without it where the
 * user has allowed MIDI and only that is withheld.
 * @returns The access given.
 */
async function requestAccess(): Promise<MIDIAccess> {
  try {
    return await navigator.requestMIDIAccess({ sysex: true });
  } catch (err) {
    const allowed = await navigator.permissions.query({ name: 'midi' }).then(({ state }) => state === 'granted', () => false);
    if (!allowed) throw err;
    return navigator.requestMIDIAccess();
  }
}

/**
 * The MIDI inputs of one page, held while the setting is on.
 * @param io The core's side.
 * @param io.plays Whether the page is one that plays them: the primary display's, and no viewer's.
 * @param io.send Sends one input message to the server.
 * @param io.readStored Reads a stored setting.
 * @param io.store Persists a pick.
 * @param io.changed Called as the inputs are taken and given back.
 * @returns The hold.
 */
export function createMidi(io: StoredPicks & { plays: () => boolean; send: (message: string) => void; changed: () => void }): Midi {
  const setting = createSettingToggle(MIDI_ENABLED_SPEC, PICK, io, apply);
  let access: MIDIAccess | null = null;
  let asking = false;
  let refused = false;
  let connected = false;
  /** The inputs the page forwards, each with its number. */
  const ports = new Map<MIDIInput, number>();
  let nextPort = 0;

  function tell(message: string): void {
    if (connected) io.send(message);
  }

  function name(input: MIDIInput, port: number): void {
    tell(`midi,c,${port},${stringToBase64(input.name ?? '')},${pageTabId() ?? ''}`);
  }

  function nameAll(): void {
    for (const [input, port] of ports) name(input, port);
  }

  function play(port: number, { data, timeStamp }: MIDIMessageEvent): void {
    if (!data || data[0] === ACTIVE_SENSING) return;
    let hex = '';
    for (const byte of data) hex += byte.toString(16).padStart(2, '0');
    tell(`midi,m,${port},${Math.round(timeStamp * 1000)},${hex}`);
  }

  /** Brings the inputs forwarded in line with the ones there are. */
  function follow(): void {
    const present = [...(access?.inputs.values() ?? [])]
      .filter((input) => input.state === 'connected' && !input.name?.startsWith(PUBLISHED));
    for (const [input, port] of ports) {
      if (present.includes(input)) continue;
      ports.delete(input);
      input.onmidimessage = null;
      // Some systems let one program at a time have a device.
      void input.close();
      tell(`midi,d,${port}`);
    }
    for (const input of present) {
      if (ports.has(input)) continue;
      const port = nextPort++;
      ports.set(input, port);
      name(input, port);
      input.onmidimessage = (event): void => play(port, event);
    }
  }

  async function take(): Promise<void> {
    asking = true;
    try {
      const given = await requestAccess();
      // Turned off, or found not to play them, while the user was being asked.
      if (!setting.on() || !io.plays()) return;
      access = given;
      access.onstatechange = follow;
      follow();
      io.changed();
    } catch (err) {
      console.warn(`The browser gives no MIDI devices: ${errorMessage(err)}`);
      io.store(MIDI_ENABLED_SPEC.storageKey, false);
      giveUp();
    } finally {
      asking = false;
    }
  }

  /** Takes the inputs or gives them back, as the setting says. */
  function apply(): void {
    if (setting.on() && io.plays()) {
      if (!access && !asking && !refused && 'requestMIDIAccess' in navigator) void take();
    } else if (access) {
      access.onstatechange = null;
      access = null;
      follow();
      io.changed();
    }
  }

  function giveUp(): void {
    refused = true;
    setting.push({ [MIDI_ENABLED_SPEC.serverKey]: false });
  }

  return {
    on: setting.on,
    pick: (type, value) => {
      if (!setting.pick(type, value)) return false;
      // Asks again after a refusal, though the setting may have been on all along.
      refused = false;
      apply();
      return true;
    },
    push: setting.push,
    resolve: (serverSettings) => {
      if (!connected) {
        connected = true;
        nameAll();
      }
      setting.resolve(serverSettings);
    },
    held: () => access !== null,
    unavailable: () => {
      console.warn('The session has nowhere to publish MIDI inputs.');
      giveUp();
    },
    permitted: () => {
      apply();
      nameAll();
    },
    disconnected: () => { connected = false; },
    close: () => {
      connected = false;
      giveUp();
    },
  };
}
