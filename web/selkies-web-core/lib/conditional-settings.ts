/**
 * Conditional settings: settings whose default depends on other state (HiDPI
 * defers to whether a manual resolution is set, paint-over to Turbo, ...), and
 * the plain ones that share the ladder so a locked or overridden server value
 * reaches the UI.
 *
 * Each is a declarative spec, and the precedence ladder, resolution, and
 * (through the dashboards' thin `useConditionalSetting` hook) initialization,
 * server sync, and dependency re-derivation are generic; adding a setting is
 * one more spec. A spec fully describes both the read side and the write
 * side so the dashboards touch neither `postMessage` nor localStorage keys
 * directly.
 *
 * Resolution precedence, highest first:
 *  1. locked server value: the operator forces it, the client cannot override;
 *  2. explicit client choice, from localStorage, which must satisfy `isValid`;
 *  3. explicit server choice, a CLI or environment override, which must
 *     satisfy `isValid`;
 *  4. conditional default, derived from other state, which must satisfy
 *     `isValid`;
 *  5. built-in server default, the ground-truth fallback.
 * @module
 */

import { codecCarriesFullColor, codecOfEncoder } from './wire-codecs.ts';
import { isRecord } from "./narrow.ts";

/** One side's backend description. */
export interface CodecBackends {
  hardware: string | null;
  software: string | null;
  fullcolor?: Record<string, boolean | null | undefined>;
  ten_bit?: Record<string, Record<string, boolean>>;
  /** Whether a CBR session on the hardware engine runs under Turbo, which its constant rate needs. */
  cbr_streams?: boolean;
}

/** The server's `encoder_backends` payload entry, keyed by codec name. */
export type EncoderBackends = Record<string, CodecBackends>;

/**
 * Whether a setting's value is an `encoder_backends` table.
 * @param value The setting's value.
 * @returns True where every codec names its hardware and software backend (or null).
 */
export function isEncoderBackends(value: unknown): value is EncoderBackends {
  const side = (v: unknown): boolean => v === null || typeof v === "string";
  return isRecord(value) && Object.values(value).every((b: unknown): boolean => isRecord(b) && side(b.hardware)
    && side(b.software) && (b.fullcolor === undefined || isRecord(b.fullcolor))
    && (b.ten_bit === undefined || isRecord(b.ten_bit))
    && (b.cbr_streams === undefined || typeof b.cbr_streams === "boolean"));
}

/** A setting's IO for `propagate`. */
export interface SettingIO {
  postSetting: (value: Record<string, unknown>) => void;
  postToCore: (message: Record<string, unknown>) => void;
}

/** A conditional setting's declarative spec. */
export interface SettingSpec {
  id: string;
  serverKey: string;
  storageKey: string;
  parse?: (stored: string) => unknown;
  conditional?: (ctx: Record<string, unknown>) => unknown;
  isValid?: (value: unknown, ctx: Record<string, unknown>) => boolean;
  fallback?: unknown;
  toUi?: (value: unknown) => unknown;
  toServer?: (uiValue: unknown) => unknown;
  serialize?: (uiValue: unknown) => string;
  propagate?: (serverValue: unknown, ctx: Record<string, unknown>, io: SettingIO) => void;
}

/**
 * Whether the CPU encode threading switch does anything for a session on an
 * encoder: the session codes in software, on JPEG (whose stripes it codes
 * one after another), where software is forced on a codec that has a software
 * encoder, where the host encodes the codec in software alone, or where the
 * hardware engine hands a full color or 10-bit stream to
 * its software encoder. A hardware engine has no such threads. Without a
 * backend table it cannot be told, and reads as applying.
 * @param encoder Encoder wire value.
 * @param encoderBackends The server's `encoder_backends` payload entry, keyed by codec name.
 * @param useCpu Whether software encoding is forced.
 * @param fullColor Whether full color is asked for.
 * @param tenBit Whether 10-bit is asked for.
 * @returns
 */
export function cpuEncodeThreadingApplies(encoder: string, encoderBackends: EncoderBackends | undefined, useCpu: boolean, fullColor: boolean, tenBit: boolean): boolean {
    if (encoder === "jpeg" || !encoderBackends) return true;
    const backends = encoderBackends[codecOfEncoder(encoder)];
    if (!backends || !backends.hardware || (useCpu && backends.software)) return true;
    if (fullColor && backends.fullcolor && backends.fullcolor.hardware === false && backends.fullcolor.software) {
        return true;
    }
    const stream = tenBit ? tenBitStream(encoder, encoderBackends, useCpu, fullColor) : null;
    return !!(stream && stream.software);
}

/**
 * Whether the software-encoding switch changes anything for an encoder: its
 * codec has both a hardware backend on the server's encode node and a
 * software encoder in its pixelflux build, so the switch moves the session
 * between them. Never for JPEG, which codes on the CPU alone. Without a
 * backend table (a server whose hardware side could not be probed) only H.264
 * is read as served both ways.
 * @param encoder Encoder wire value.
 * @param encoderBackends The server's `encoder_backends` payload entry, keyed by codec name.
 * @returns
 */
export function softwareChoiceAvailable(encoder: string, encoderBackends: EncoderBackends | undefined): boolean {
    if (encoder === "jpeg") return false;
    if (!encoderBackends) return encoder === "h264enc";
    const backends = encoderBackends[codecOfEncoder(encoder)];
    return !!(backends && backends.hardware && backends.software);
}

/**
 * Whether the server codes a codec's full-color session in 4:4:4, by its own
 * rule (`Settings::encoder_fullcolor`): what the side the session runs on
 * answers, the engine's unless software is forced or there is none. VA-API and
 * Media Foundation hand a 4:4:4 they lack to the software encoder, where
 * another engine streams 4:2:0.
 * @param backends The codec's entry of the server's `encoder_backends`.
 * @param useCpu Whether software encoding is forced.
 * @returns `null` where the server has not said.
 */
export function codesFullColor(backends: CodecBackends | undefined, useCpu: boolean): boolean | null {
    if (!backends?.fullcolor) return null;
    const handsOver = (backends.hardware === "vaapi" || backends.hardware === "mediafoundation")
        && backends.fullcolor.hardware === false && backends.fullcolor.software === true;
    return backends.fullcolor[useCpu || !backends.hardware || handsOver ? "software" : "hardware"] ?? null;
}

/**
 * Whether a session on an encoder streams 4:4:4: full color is on, the codec
 * has a 4:4:4, and the server codes it (`codesFullColor`). What the backend
 * table does not say reads as 4:4:4.
 * @param encoder Encoder wire value.
 * @param encoderBackends The server's `encoder_backends` payload entry, keyed by codec name.
 * @param useCpu Whether software encoding is forced.
 * @param fullColor Whether full color is on.
 */
export function streamsFullColor(encoder: string, encoderBackends: EncoderBackends | undefined, useCpu: boolean, fullColor: boolean): boolean {
    const codec = codecOfEncoder(encoder);
    return fullColor && codecCarriesFullColor(codec) && codesFullColor(encoderBackends?.[codec], useCpu) !== false;
}

/** The 10-bit stream an encoder would run as. */
export interface TenBitStream {
  fullcolor: boolean;
  software: boolean;
}

/**
 * The 10-bit stream an encoder would run on this server, or `null` where it
 * would stream 8 bits. A session runs on the encode node's engine where the
 * codec has one and software is not forced, and the server hands it to its
 * software encoder where the engine lacks the 4:4:4 a full-color session asks
 * for, or the 10 bits this one does while the software encoder codes them.
 * Each side answers at the chroma it would run: its 4:4:4 where full color is
 * on and it carries that, else 4:2:0. `null` without a backend table, so the
 * switch is not offered on a guess.
 * @param encoder Encoder wire value.
 * @param encoderBackends The server's `encoder_backends` payload entry, keyed by codec name.
 * @param useCpu Whether software encoding is forced.
 * @param fullColor Whether full color is on.
 * @returns The stream's chroma, and whether the software encoder codes it.
 */
export function tenBitStream(encoder: string, encoderBackends: EncoderBackends | undefined | null, useCpu: boolean, fullColor: boolean): TenBitStream | null {
    if (encoder === "jpeg" || !encoderBackends) return null;
    const backends = encoderBackends[codecOfEncoder(encoder)];
    if (!backends || !backends.ten_bit) return null;
    const carries = (side: string): TenBitStream | null => {
        const table = backends.ten_bit![side];
        const fullcolor = !!(fullColor && backends.fullcolor && backends.fullcolor[side]);
        return table && table[fullcolor ? "444" : "420"] ? { fullcolor, software: side === "software" } : null;
    };
    if (useCpu || !backends.hardware) return carries("software");
    if (fullColor && backends.fullcolor && backends.fullcolor.hardware === false && backends.fullcolor.software) {
        return carries("software");
    }
    return carries("hardware") || carries("software");
}

/**
 * Whether a CBR session on an encoder runs under Turbo whatever the switch
 * says, as the server runs it (`Settings::cbr_streams`): the session runs on
 * the encode node's engine, whose constant rate holds only while every frame
 * is coded. One the software encoder takes, forced or for a 4:4:4 or 10 bits
 * the engine lacks, streams as asked.
 * @param encoder Encoder wire value.
 * @param encoderBackends The server's `encoder_backends` payload entry, keyed by codec name.
 * @param useCpu Whether software encoding is forced.
 * @param fullColor Whether full color is asked for.
 * @param tenBit Whether 10-bit is asked for.
 * @returns Whether the server runs a CBR session on this encoder under Turbo.
 */
export function cbrForcesTurbo(encoder: string, encoderBackends: EncoderBackends | undefined, useCpu: boolean, fullColor: boolean, tenBit: boolean): boolean {
    if (encoder === "jpeg" || !encoderBackends || useCpu) return false;
    const backends = encoderBackends[codecOfEncoder(encoder)];
    if (!backends || !backends.hardware || !backends.cbr_streams) return false;
    if (fullColor && backends.fullcolor && backends.fullcolor.hardware === false && backends.fullcolor.software) {
        return false;
    }
    const stream = tenBit ? tenBitStream(encoder, encoderBackends, useCpu, fullColor) : null;
    return !(stream && stream.software);
}

/** A `server_settings` entry. */
export interface ServerSettingEntry {
  value: unknown;
  locked?: boolean;
  overridden?: boolean;
  /** The values an enumerated setting takes. */
  allowed?: string[];
  /** The lowest value a ranged setting takes. */
  min?: number;
  /** The highest value a ranged setting takes. */
  max?: number;
  /** The value a ranged setting starts from. */
  default?: unknown;
}

/** Input to `resolveConditionalSetting`. */
export interface ResolveInput {
  server: ServerSettingEntry | undefined;
  stored: string | null | undefined;
  parse?: (stored: string) => unknown;
  conditional?: () => unknown;
  isValid?: (value: unknown) => boolean;
}

/**
 * Resolves one setting to its value in server terms through the module's
 * precedence ladder.
 * @param input
 * @returns The resolved value; `undefined` without a server entry.
 */
export function resolveConditionalSetting({ server, stored, parse = (v: string) => v, conditional, isValid }: ResolveInput): unknown {
    const usable = (v: unknown): boolean => v !== undefined && v !== null && (!isValid || isValid(v));
    if (server && server.locked) return server.value;
    if (stored !== null && stored !== undefined) {
        const v = parse(stored);
        if (usable(v)) return v;
    }
    if (server && server.overridden && usable(server.value)) return server.value;
    const conditionalValue = conditional ? conditional() : undefined;
    if (usable(conditionalValue)) return conditionalValue;
    return server ? server.value : undefined;
}

/**
 * Resolves a spec to its UI value.
 * @param spec The setting.
 * @param serverSettings The `server_settings` payload.
 * @param ctx State the spec's conditional and validator read.
 * @param readStored localStorage reader.
 * @returns The value in the UI domain.
 */
export function resolveSpec(spec: SettingSpec, serverSettings: Record<string, ServerSettingEntry> | null, ctx: Record<string, unknown>, readStored: (key: string) => string | null): unknown {
    const raw = resolveConditionalSetting({
        server: serverSettings ? serverSettings[spec.serverKey] : undefined,
        stored: readStored(spec.storageKey),
        parse: spec.parse,
        conditional: spec.conditional ? () => spec.conditional?.(ctx) : undefined,
        isValid: spec.isValid ? (v: unknown) => spec.isValid?.(v, ctx) ?? false : undefined,
    });
    const value = (raw !== undefined && raw !== null) ? raw : spec.fallback;
    return spec.toUi ? spec.toUi(value) : value;
}

/**
 * A boolean setting resolved: `resolveSpec` for a spec whose values are
 * booleans, read as the boolean it is.
 * @param spec The setting.
 * @param serverSettings The `server_settings` payload.
 * @param ctx State the spec's conditional and validator read.
 * @param readStored localStorage reader.
 * @returns True where the resolved value is true.
 */
export function resolveBoolean(spec: SettingSpec, serverSettings: Record<string, ServerSettingEntry> | null, ctx: Record<string, unknown>, readStored: (key: string) => string | null): boolean {
    return resolveSpec(spec, serverSettings, ctx, readStored) === true;
}

/**
 * A string setting resolved: `resolveSpec` for a spec whose values are strings.
 * @param spec The setting.
 * @param serverSettings The `server_settings` payload.
 * @param ctx State the spec's conditional and validator read.
 * @param readStored localStorage reader.
 * @returns The resolved value, or the empty string where it is no string.
 */
export function resolveString(spec: SettingSpec, serverSettings: Record<string, ServerSettingEntry> | null, ctx: Record<string, unknown>, readStored: (key: string) => string | null): string {
    const value = resolveSpec(spec, serverSettings, ctx, readStored);
    return typeof value === 'string' ? value : '';
}

/**
 * Whether a clipboard direction is open: the user's pick, from a locked
 * server value, else the page's own pick, else the server's default for the
 * direction (`clipboard_send`, `clipboard_receive`); the deployment's policy
 * (`enable_clipboard`, published as `clipboard_in_enabled` and
 * `clipboard_out_enabled`) only ever closes it.
 * @param serverSettings The `server_settings` payload, null before one came.
 * @param direction `in` for the browser's copies going to the session, `out` for the session's coming to the browser.
 * @param pick The page's pick, as stored (`"true"`, `"false"`), null for none.
 * @returns
 */
export function clipboardDirectionOpen(serverSettings: Record<string, ServerSettingEntry> | null, direction: 'in' | 'out', pick: string | null): boolean {
    if (serverSettings?.[`clipboard_${direction}_enabled`]?.value === false) return false;
    return resolveConditionalSetting({
        server: serverSettings?.[direction === 'in' ? 'clipboard_send' : 'clipboard_receive'],
        stored: pick,
        parse: (v) => v === 'true',
    }) !== false;
}

/**
 * Whether a setting is explicitly pinned, so a dependency change must not
 * re-derive it: the client stored a choice, or the operator overrode or
 * locked it.
 * @param spec The setting.
 * @param serverSettings The `server_settings` payload.
 * @param readStored localStorage reader.
 * @returns
 */
export function isSettingPinned(spec: SettingSpec, serverSettings: Record<string, ServerSettingEntry> | null, readStored: (key: string) => string | null): boolean {
    const server = serverSettings ? serverSettings[spec.serverKey] : undefined;
    return readStored(spec.storageKey) !== null || !!(server && (server.overridden || server.locked));
}

/**
 * HiDPI, shown as the inverse of `use_css_scaling`. A manual or preset
 * resolution wants CSS scaling on (HiDPI off). The core owns `useCssScaling`,
 * applying and persisting it on the propagated message.
 */
export const HIDPI_SPEC: SettingSpec & Required<Pick<SettingSpec, "toServer" | "serialize">> = {
    id: "hidpi",
    serverKey: "use_css_scaling",
    storageKey: "useCssScaling",
    parse: (v) => v === "true",
    conditional: (ctx) => (ctx.manualActive ? true : undefined),
    fallback: false,
    toUi: (cssScaling) => !cssScaling,
    toServer: (hidpi) => !hidpi,
    serialize: (hidpi) => String(!hidpi),
    propagate: (cssScaling, _ctx, io) => io.postToCore({ type: "setUseCssScaling", value: cssScaling }),
};

/** Rate control: the server's, CBR unless an operator set it, on both transports. */
export const RATE_CONTROL_SPEC: SettingSpec = {
    id: "rate_control_mode",
    serverKey: "rate_control_mode",
    storageKey: "rate_control_mode",
    isValid: (v, ctx) => Array.isArray(ctx.allowedRateControl) && ctx.allowedRateControl.includes(v),
    fallback: "cbr",
    propagate: (mode, _ctx, io) => io.postSetting({ rate_control_mode: mode }),
};

/**
 * A spec for a plain boolean setting that carries a server truth. Routing it
 * through the ladder makes the displayed state track the real applied value,
 * so a locked or overridden operator value reaches the toggle. `serverKey`
 * and `storageKey` are the same key.
 * @param key The server and storage key.
 * @param fallback Value when nothing else resolves.
 * @param propagate Pushes a change.
 * @returns
 */
function boolSpec(key: string, fallback: boolean, propagate: NonNullable<SettingSpec['propagate']>): SettingSpec {
    return { id: key, serverKey: key, storageKey: key, parse: (v) => v === "true", fallback, propagate };
}

/**
 * The core owns `use_browser_cursors`, applying and persisting it on the
 * propagated message, so this spec posts to the core rather than a settings
 * message.
 */
export const USE_BROWSER_CURSORS_SPEC: SettingSpec = boolSpec("use_browser_cursors", false,
    (value, _ctx, io) => io.postToCore({ type: "setUseBrowserCursors", value }));
export const VIDEO_FULLCOLOR_SPEC: SettingSpec = boolSpec("video_fullcolor", false,
    (value, _ctx, io) => io.postSetting({ video_fullcolor: value }));
export const VIDEO_10BIT_SPEC: SettingSpec = boolSpec("video_10bit", false,
    (value, _ctx, io) => io.postSetting({ video_10bit: value }));
export const VIDEO_STREAMING_MODE_SPEC: SettingSpec = boolSpec("video_streaming_mode", false,
    (value, _ctx, io) => io.postSetting({ video_streaming_mode: value }));
/**
 * Paint-over cleans up a still screen at its own quality; it defaults off under
 * Turbo and on without it, JPEG included (a constant rate cleans a still screen
 * up without it too, to the session's quality); a stored choice or an
 * operator's value overrides it. `ctx.encoder` and `ctx.videoStreamingMode`
 * carry the encoder and Turbo.
 */
export const USE_PAINT_OVER_QUALITY_SPEC: SettingSpec = {
    ...boolSpec("use_paint_over_quality", true,
        (value, _ctx, io) => io.postSetting({ use_paint_over_quality: value })),
    conditional: (ctx) => (ctx.videoStreamingMode === undefined ? undefined
        : ctx.encoder === "jpeg" || !ctx.videoStreamingMode),
};
/** The still screen's exact pixels laid over a 4:2:0 stream (`video_lossless_still`). */
export const VIDEO_LOSSLESS_STILL_SPEC: SettingSpec = boolSpec("video_lossless_still", false,
    (value, _ctx, io) => io.postSetting({ video_lossless_still: value }));
/** Whether this page asks its browser for the smallest audio output buffer (`audio_low_latency_hint`); the core rebuilds its playback for it. */
export const AUDIO_LOW_LATENCY_HINT_SPEC: SettingSpec = boolSpec("audio_low_latency_hint", false,
    (value, _ctx, io) => io.postSetting({ audio_low_latency_hint: value }));
export const USE_CPU_SPEC: SettingSpec = boolSpec("use_cpu", false,
    (value, _ctx, io) => io.postSetting({ use_cpu: value }));
export const CPU_ENCODE_THREADING_SPEC: SettingSpec = boolSpec("cpu_encode_threading", true,
    (value, _ctx, io) => io.postSetting({ cpu_encode_threading: value }));
export const FORCE_ALIGNED_RESOLUTION_SPEC: SettingSpec = boolSpec("force_aligned_resolution", false,
    (value, _ctx, io) => io.postSetting({ force_aligned_resolution: value }));
/**
 * Raw pointer motion under pointer lock: whether the client asks the engine
 * for the deltas ahead of the OS acceleration curve. Off until chosen on macOS
 * (`ctx.macDesktop`), where the engine grants the option and the curve it
 * removes is what carried a slow hand across the remote screen; a stored
 * choice or an operator value overrides the platform. The core owns it,
 * applying and persisting it on the propagated message.
 */
export const RAW_POINTER_MOTION_SPEC: SettingSpec = {
    ...boolSpec("raw_pointer_motion", true,
        (value, _ctx, io) => io.postToCore({ type: "setRawPointerMotion", value })),
    conditional: (ctx) => (ctx.macDesktop ? false : undefined),
};

/**
 * Whether a macOS Command chord is sent as its Control chord. On unless chosen
 * or set otherwise; only macOS clients read it (`ctx.macDesktop` decides
 * whether a panel offers it at all). The core owns it, applying and persisting
 * it on the propagated message.
 */
export const MAC_CMD_AS_CTRL_SPEC: SettingSpec = boolSpec("mac_cmd_as_ctrl", true,
    (value, _ctx, io) => io.postToCore({ type: "setMacCmdAsCtrl", value }));

/**
 * Whether a macOS Control-click is sent as a right click. Off unless chosen or
 * set otherwise, which sends Control and the left button; only Apple clients
 * read it, and only a macOS panel offers it. The core owns it, applying and
 * persisting it on the propagated message.
 */
export const MAC_CTRL_CLICK_AS_RIGHT_CLICK_SPEC: SettingSpec = boolSpec("mac_ctrl_click_as_right_click", false,
    (value, _ctx, io) => io.postToCore({ type: "setMacCtrlClickAsRightClick", value }));

/**
 * Whether the keyboard is taken as keys only, the overlay read-only so no
 * text helper of the client desktop is offered a key. Off unless chosen or
 * set otherwise, since it ends composition through a client input method.
 * The core owns it, applying and persisting it on the propagated message.
 */
export const KEYBOARD_KEYS_ONLY_SPEC: SettingSpec = boolSpec("keyboard_keys_only", false,
    (value, _ctx, io) => io.postToCore({ type: "setKeyboardKeysOnly", value }));

/** Where a client input method's preedit is shown (`ime_preedit`): `remote` first, the default. */
export const IME_PREEDIT_MODES = ["remote", "page"] as const;

/**
 * Where the text an input method composes is shown: typed into the remote
 * program as keys (`remote`, unless chosen or set otherwise) or in a box on
 * the page, with only the commit sent (`page`). A stored choice counts only
 * while the server allows it (`allowedImePreedit`). The core owns it,
 * applying and persisting it on the propagated message.
 */
export const IME_PREEDIT_SPEC: SettingSpec = {
    id: "ime_preedit",
    serverKey: "ime_preedit",
    storageKey: "ime_preedit",
    isValid: (v, ctx) => IME_PREEDIT_MODES.some((mode) => mode === v)
        && (!Array.isArray(ctx.allowedImePreedit) || ctx.allowedImePreedit.includes(v)),
    fallback: IME_PREEDIT_MODES[0],
    propagate: (value, _ctx, io) => io.postToCore({ type: "setImePreedit", value }),
};

/**
 * Whether a macOS Option key is sent as Alt instead of level-3 character
 * composition. Off unless chosen or set otherwise; only Apple clients read it,
 * and only a macOS panel offers it. The core owns it, applying and persisting
 * it on the propagated message.
 */
export const MAC_OPTION_AS_ALT_SPEC: SettingSpec = boolSpec("mac_option_as_alt", false,
    (value, _ctx, io) => io.postToCore({ type: "setMacOptionAsAlt", value }));

/**
 * Whether the page shows the artwork of what plays in the session, which the
 * server reads once such a page asks for it. The core owns it, applying and
 * persisting it on the propagated message (lib/media-player.ts).
 */
export const MEDIA_ARTWORK_SPEC: SettingSpec = boolSpec("media_artwork", true,
    (value, _ctx, io) => io.postToCore({ type: "setMediaArtwork", value }));

/**
 * Whether the page holds the client's media keys for the session's media
 * player, which it does only while there is one. Off unless chosen or set
 * otherwise, since it takes them from what else plays on the client. The core
 * owns it, applying and persisting it on the propagated message
 * (lib/media-keys.ts).
 */
export const MEDIA_KEYS_SPEC: SettingSpec = boolSpec("media_keys", false,
    (value, _ctx, io) => io.postToCore({ type: "setMediaKeys", value }));

/**
 * Whether the page hands the MIDI devices of the client's machine to the
 * session. Off unless chosen or set otherwise, since the browser asks its user
 * for them. The core owns it, applying and persisting it on the propagated
 * message (lib/midi.ts).
 */
export const MIDI_ENABLED_SPEC: SettingSpec = boolSpec("midi_enabled", false,
    (value, _ctx, io) => io.postToCore({ type: "setMidi", value }));

const SETTING_SPECS: SettingSpec[] = [
    HIDPI_SPEC, RATE_CONTROL_SPEC, USE_BROWSER_CURSORS_SPEC, VIDEO_FULLCOLOR_SPEC, VIDEO_10BIT_SPEC,
    VIDEO_STREAMING_MODE_SPEC, USE_PAINT_OVER_QUALITY_SPEC, USE_CPU_SPEC, CPU_ENCODE_THREADING_SPEC,
    FORCE_ALIGNED_RESOLUTION_SPEC, RAW_POINTER_MOTION_SPEC, MAC_CMD_AS_CTRL_SPEC,
    MAC_CTRL_CLICK_AS_RIGHT_CLICK_SPEC, KEYBOARD_KEYS_ONLY_SPEC, IME_PREEDIT_SPEC, MAC_OPTION_AS_ALT_SPEC,
    MEDIA_ARTWORK_SPEC, MEDIA_KEYS_SPEC, MIDI_ENABLED_SPEC,
];

/**
 * Server payload key to localStorage key, derived from the specs so the two
 * names cannot drift apart. Only HiDPI differs (`use_css_scaling` is stored
 * as the client-side `useCssScaling` flag); anything unregistered stores
 * under its own server key.
 */
const SERVER_TO_STORAGE_KEY: Record<string, string> = SETTING_SPECS.reduce((map, spec) => {
    if (spec.storageKey !== spec.serverKey) map[spec.serverKey] = spec.storageKey;
    return map;
}, {} as Record<string, string>);

/**
 * The localStorage key a server setting's client choice lives under, which is
 * what the cores ask "has the user overridden this?" about.
 * @param serverKey Key into `server_settings`.
 * @returns
 */
export function storageKeyForServerKey(serverKey: string): string {
    return SERVER_TO_STORAGE_KEY[serverKey] || serverKey;
}
