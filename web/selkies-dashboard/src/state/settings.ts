/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The stream settings' state and rules, held once above the layout and read
 * by the video, audio, and screen panels wherever a layout paints them.
 *
 * State arrives through the `message` events the core posts on `window`:
 * `serverSettings` (the server's settings payload, per key a `value`,
 * `allowed`, `min`/`max`, `default`, `locked`, and `overridden`),
 * `effectiveCursorState`, `scalingDpiFollowed` (the UI-scaling default the
 * core re-derived), `screenScalingChanged` (the UI scaling and HiDPI the core
 * applied for the screen the window moved to), `displayRefresh` (the
 * display's measured refresh, also `window.displayRefreshRate`, which the
 * frame-rate slider offers as a stop of its own), and `audioDeviceSelected`.
 * Changes go back as `window.postMessage` messages: `settings` (debounced key/value batches the
 * core forwards to the server), `mode`, `setScaleLocally`,
 * `setManualResolution`, `resetResolutionToWindow`, `setAntiAliasing`, and
 * whatever the shared conditional-setting specs post. The transport is seeded
 * from `window.__SELKIES_STREAMING_MODE__`, and a switch goes through the
 * shared `switchStreamMode`.
 *
 * Every value persists under a localStorage key from `getPrefixedKey`, which
 * adds the `_display2` suffix for per-display settings on a secondary display;
 * the cores read the same keys. The cores also persist every value they are
 * told to apply, so a stored key alone cannot tell a user's explicit pick from
 * one the dashboard derived (HiDPI from the resolution mode) or applied from the
 * server (paint-over). Those settings therefore carry an
 * `_explicit_choice` marker beside their value and resolve through the shared
 * specs of `selkies-web-core/lib/conditional-settings.ts`, which honor pinned,
 * locked, and operator-overridden server values: a derived write never pins
 * them, and an unmarked stored echo is dropped once the ladder moves on.
 * @module
 */
import { useState, useEffect, useEffectEvent, useCallback, useMemo, useRef } from "react";
import { toast } from "sonner";
import { displayLabel, canPlayEncoder, decoderSupportReady, canDecodeFullColor, canDecodeTenBit, tenBitFormat,
    codecOfEncoder, codecCarriesFullColor, codecCarriesTenBit, isMacDesktop, webTransportBar } from "../../../selkies-web-core/lib/util.ts";
import { switchStreamMode } from "../../../selkies-web-core/lib/mode-switch.ts";
import { BITRATE_STOPS, CRF_STOPS, FRAMERATE_STOPS, framerateStopIndex, stopIndex, stopsWithin, withDisplayStop } from "../../../selkies-web-core/lib/slider-stops.ts";
import { audioBuffer, audioPacketFor } from "../../../selkies-web-core/lib/audio-buffer.ts";
import { FRAMERATE_DISPLAY, followsDisplay, framerateLabel, matchDisplay } from "../../../selkies-web-core/lib/display-refresh.ts";
import { resolveSpec, resolveBoolean, resolveString, isEncoderBackends, isSettingPinned, HIDPI_SPEC, RATE_CONTROL_SPEC,
    USE_BROWSER_CURSORS_SPEC, VIDEO_FULLCOLOR_SPEC, VIDEO_10BIT_SPEC, VIDEO_STREAMING_MODE_SPEC,
    USE_PAINT_OVER_QUALITY_SPEC, VIDEO_LOSSLESS_STILL_SPEC, AUDIO_LOW_LATENCY_HINT_SPEC, USE_CPU_SPEC, FORCE_ALIGNED_RESOLUTION_SPEC, softwareChoiceAvailable,
    streamsFullColor, tenBitStream, CPU_ENCODE_THREADING_SPEC, cpuEncodeThreadingApplies, cbrForcesTurbo,
    MEDIA_ARTWORK_SPEC, MEDIA_KEYS_SPEC, RAW_POINTER_MOTION_SPEC, MAC_CMD_AS_CTRL_SPEC, MAC_CTRL_CLICK_AS_RIGHT_CLICK_SPEC,
    KEYBOARD_KEYS_ONLY_SPEC, IME_PREEDIT_SPEC, IME_PREEDIT_MODES, MAC_OPTION_AS_ALT_SPEC,
    type SettingSpec } from "../../../selkies-web-core/lib/conditional-settings.ts";
import { getPrefixedKey, computeRenderableSettings, getLastServerSettings,
    getLastEffectiveCursorState, getLastAudioRaw, getLastAudioDevices, isSecondaryDisplay, onCoreMessage, serverSettingsOf, storeItem, type ServerSetting, type ServerSettings } from "@/utils";
import { t } from "@/i18n";
import { storedChoice } from "../../../selkies-web-core/lib/held-settings.ts";
import { numberOr, stringOr } from "../../../selkies-web-core/lib/narrow.ts";

export { displayLabel, canPlayEncoder, framerateLabel };

/**
 * Mirrors the server's `audio_bitrate` allowed enum (the settings table) so
 * the slider never offers a value the server rejects; 510000 is libopus's
 * maximum.
 */
const audioBitrateOptions = [32000, 48000, 64000, 96000, 128000, 192000, 256000, 320000, 384000, 510000];
const DEFAULT_AUDIO_BITRATE = 128000;
/** One channel of the server's raw PCM in kbps: 32-bit float at 48 kHz, whatever rate its sound server runs at. */
const PCM_CHANNEL_KBPS = 48000 * 32 / 1000;

/** UI scaling stops offered until the server's `scaling_dpi` enum arrives. */
const dpiScalingOptions = [
    { label: "100%", value: 96 },
    { label: "125%", value: 120 },
    { label: "150%", value: 144 },
    { label: "175%", value: 168 },
    { label: "200%", value: 192 },
    { label: "225%", value: 216 },
    { label: "250%", value: 240 },
    { label: "275%", value: 264 },
    { label: "300%", value: 288 },
];
/** The rows a 96 DPI desktop is for, which a manual resolution is read against. */
const DPI_UNITY_ROWS = 1080;

/**
 * The default `scaling_dpi`, derived as the core derives it
 * (lib/stream-density.ts): from a manual resolution when one is set, since
 * that framebuffer decides how large the desktop draws its UI and the local
 * screen says nothing about it, and otherwise from the local display scaling
 * (devicePixelRatio), so the remote desktop's fonts and UI match the local
 * environment. A manual resolution is read off its shorter side -- an
 * ultrawide is wide rather than dense -- and either density is snapped to the
 * nearest option and clamped at both ends.
 *
 * The ladder that governs the desktop is an operator override (which the
 * server refuses to let clients clobber), then the stored pick, then this
 * derived default; the cores send stored-else-derived on every connect.
 */
const deriveDpi = (manual: { w: number; h: number }): number => {
    const rows = Math.min(manual.w || 0, manual.h || 0);
    const dpr = window.devicePixelRatio || 1;
    const target = rows > 0 ? 96 * rows / DPI_UNITY_ROWS : Math.round(dpr * 4) * 24;
    return dpiScalingOptions.reduce((prev, curr) =>
        Math.abs(curr.value - target) < Math.abs(prev.value - target) ? curr : prev, dpiScalingOptions[0]
    ).value;
};

/**
 * The manual resolution in force, as the cores resolve it: a deployment that
 * forces one and names its size wins, since the core takes the server's over
 * the client's there; otherwise the stored pick, and zeroes for a session
 * sized to its window.
 */
const manualResolution = (serverSettings: ServerSettings | null): { w: number; h: number } => {
    const forced = serverSettings?.manual_resolution?.value === true;
    const server = {
        w: Number.parseInt(String(serverSettings?.manual_width?.value), 10) || 0,
        h: Number.parseInt(String(serverSettings?.manual_height?.value), 10) || 0,
    };
    if (forced && server.w > 0 && server.h > 0) return server;
    return {
        w: Number.parseInt(localStorage.getItem(getPrefixedKey('manual_width')) ?? '', 10) || 0,
        h: Number.parseInt(localStorage.getItem(getPrefixedKey('manual_height')) ?? '', 10) || 0,
    };
};

/** The presets the resolution menu offers. */
export const RESOLUTION_PRESETS = [
    "1920x1080", "1280x720", "1366x768", "1920x1200", "2560x1440", "3840x2160",
    "1024x768", "800x600", "640x480", "320x240",
];

const encoderOptions = ["h264enc", "h265enc", "vp8enc", "vp9enc", "av1enc", "jpeg"];
/** WebRTC encoders offered until the server payload arrives; its `encoder` allowed list is already filtered. */
const encoderOptionsRTC = ["h264enc", "h265enc", "vp8enc", "vp9enc", "av1enc"];
/** `webcam_encoder` values; labels come from `displayLabel`. */
export const WEBCAM_ENCODER_OPTIONS = ["auto", "h264", "h265", "vp8", "vp9", "av1", "mjpeg"];
/** Encoders that support both CBR and CRF (constant-QP) rate control. */
const VIDEO_ENCODERS = ["h264enc", "h265enc", "vp8enc", "vp9enc", "av1enc"];

const readStored = (key: string) => localStorage.getItem(getPrefixedKey(key));
const readAudioBufferPick = () => Number(readStored("audio_target_buffer_ms")) || null;

/**
 * Suffix of the marker an explicit choice writes beside its value; settings
 * that are also derived read storage only through the marker, so a derived
 * write never pins them. The marker key is suffixed onto the already-prefixed
 * value key so it inherits the per-display suffix.
 */
const EXPLICIT_CHOICE_SUFFIX = "_explicit_choice";
const explicitChoiceKey = (spec: SettingSpec) => `${getPrefixedKey(spec.storageKey)}${EXPLICIT_CHOICE_SUFFIX}`;
const isExplicitChoice = (spec: SettingSpec) => localStorage.getItem(explicitChoiceKey(spec)) === "true";
const readExplicitStored = (spec: SettingSpec) => (key: string) => (isExplicitChoice(spec) ? readStored(key) : null);
/** The same, and what the display this page shares streams with while the tab holds it, which is not re-derived either. */
const readChoice = (key: string) => storedChoice(getPrefixedKey, key);

/**
 * Drives a conditional setting: lazy init, then a re-resolve whenever the
 * server settings change, against the context as it is then. The resolver
 * honors explicit choices, so a re-resolve never clobbers a pinned value.
 * Re-resolving writes state rather than deriving during render because the
 * caller edits the value afterwards.
 * @param spec Conditional-setting spec from `conditional-settings.ts`.
 * @param serverSettings The last server settings payload, or null before one arrives.
 * @param ctx Resolution context the spec reads (stream mode, encoder, ...).
 * @param resolve How the spec's value is read: `resolveBoolean` or `resolveString`.
 * @param read Storage reader; the explicit-choice reader for settings that are also derived.
 * @returns A `[value, setValue]` pair.
 */
function useConditionalSetting<T>(spec: SettingSpec, serverSettings: ServerSettings | null, ctx: Record<string, unknown>,
    resolve: (spec: SettingSpec, serverSettings: ServerSettings | null, ctx: Record<string, unknown>, read: (key: string) => string | null) => T,
    read: ((key: string) => string | null) = readStored) {
    const compute = () => resolve(spec, serverSettings, ctx, read);
    const [value, setValue] = useState<T>(compute);
    const [resolvedFor, setResolvedFor] = useState(serverSettings);
    if (resolvedFor !== serverSettings) {
        setResolvedFor(serverSettings);
        setValue(compute());
    }
    return [value, setValue] as const;
}

const STREAM_MODE_WEBRTC = "webrtc";
const STREAM_MODE_WEBSOCKETS = "websockets";
const STREAM_MODE_WEBTRANSPORT = "webtransport";
/** The transports the mode menu offers. */
const STREAMING_MODES = [STREAM_MODE_WEBSOCKETS, STREAM_MODE_WEBTRANSPORT, STREAM_MODE_WEBRTC];

/**
 * The streaming modes to choose from: those the server offers and the one it
 * runs. WebTransport says that it is experimental and, on a page that can have
 * none, why, and cannot be chosen there.
 */
function streamModeOptions(current: string): { value: string; label: string; disabled?: boolean }[] {
    const offered = window.__SELKIES_MODES__ ?? [STREAM_MODE_WEBSOCKETS, STREAM_MODE_WEBRTC];
    return STREAMING_MODES.filter((mode) => mode === current || offered.includes(mode)).map((mode) => {
        if (mode !== STREAM_MODE_WEBTRANSPORT) return { value: mode, label: displayLabel(mode) };
        const bar = webTransportBar();
        const says = [t('streamingModes.experimental')];
        if (bar) says.push(t(bar === 'insecure' ? 'streamingModes.needsHttps' : 'streamingModes.notThisBrowser'));
        return { value: mode, label: `${displayLabel(mode)} (${says.join(', ')})`, disabled: bar !== null };
    });
}

const rateControlOptions = ["cbr", "crf"];
const readHidpiStored = readExplicitStored(HIDPI_SPEC);
const readPaintOverPick = readExplicitStored(USE_PAINT_OVER_QUALITY_SPEC);
/** Default `video_bitrate` in kbps, the unit the slider and the wire share. */
const DEFAULT_VIDEO_BITRATE = 8000;
/** Client-side cooldown (ms) keeping the manual video refresh button disabled after a click, independent of server-side rate limiting. */
const REFRESH_VIDEO_COOLDOWN_MS = 1000;

const roundDownToEven = (num: number) => {
    const n = Number.parseInt(num.toString(), 10);
    return Number.isNaN(n) ? 0 : Math.floor(n / 2) * 2;
};

/**
 * Trailing debounce of settings posts: a burst coalesces into one post
 * carrying every setting changed in it, each at its last value, so a derived
 * change never drops the one that caused it. The post names the settings last
 * written as derived (`derived`), which the core does not take for the user's
 * picks.
 */
function settingsPoster(delay: number) {
    let pending: Record<string, unknown> = {};
    const derivedNames = new Set<string>();
    let timeoutId: ReturnType<typeof setTimeout> | undefined;
    return (setting: Record<string, unknown>, derived = false) => {
        Object.assign(pending, setting);
        for (const name of Object.keys(setting)) {
            if (derived) derivedNames.add(name);
            else derivedNames.delete(name);
        }
        clearTimeout(timeoutId);
        timeoutId = setTimeout(() => {
            const settings = pending;
            pending = {};
            const message = { type: "settings", settings, derived: [...derivedNames] };
            derivedNames.clear();
            window.postMessage(message, window.location.origin);
        }, delay);
    };
}

/** Whether the browser lets the page choose the speaker the transport's audio plays through. */
const sinkSelectable = (isWebrtc: boolean): boolean => 'setSinkId' in HTMLMediaElement.prototype
    || (!isWebrtc && typeof AudioContext !== 'undefined' && 'setSinkId' in AudioContext.prototype);

/** An audio device as the picker lists it. */
export interface AudioDevice { deviceId: string; label: string }

/**
 * The stream settings' state and handlers. Server settings are seeded from the
 * cached broadcast because the provider may mount after the core connects,
 * and every value stays editable afterwards with localStorage taking
 * precedence. Each conditional setting is one `useConditionalSetting` call
 * over a shared spec: the hook owns init and server sync, and client-driven
 * changes go through `writeConditional`.
 * @returns Everything the video, audio, and screen panels render from.
 */
export function useStreamSettings() {
    const [serverSettings, setServerSettings] = useState<ServerSettings | null>(getLastServerSettings);
    const renderable = useMemo(() => computeRenderableSettings(serverSettings), [serverSettings]);

    const [streamMode, setStreamMode] = useState(() => {
        const saved = localStorage.getItem(getPrefixedKey("stream_mode"));
        if (saved && STREAMING_MODES.includes(saved)) return saved;
        const runtimeMode = window.__SELKIES_STREAMING_MODE__;
        if (runtimeMode && STREAMING_MODES.includes(runtimeMode)) return runtimeMode;
        return STREAM_MODE_WEBSOCKETS;
    });
    const isWebrtc = streamMode === STREAM_MODE_WEBRTC;
    /** Why this page streams over the WebSocket while the server's mode is WebTransport (the core's `streamTransport`). */
    const [webTransportMissing, setWebTransportMissing] = useState<string | null>(null);

    /**
     * The encoders the menu lists: the static list seeds it and the server's
     * own allowed list replaces it as soon as settings arrive. Every entry is
     * listed; the ones this browser cannot play on the transport are disabled
     * and say so (`canPlayEncoder`).
     */
    const [encoderOptionsShown, setEncoderOptionsShown] = useState<string[]>(isWebrtc ? encoderOptionsRTC : encoderOptions);
    // The decoder probe answers after the first render; the menu is rebuilt
    // from whatever list is current once it has.
    const serverEncoderList: string[] | undefined = serverSettings?.encoder?.allowed;
    useEffect(() => {
        let live = true;
        void decoderSupportReady.then(() => {
            if (!live) return;
            setEncoderOptionsShown((serverEncoderList || (isWebrtc ? encoderOptionsRTC : encoderOptions)).slice());
        });
        return () => { live = false; };
    }, [serverEncoderList, isWebrtc]);

    const [manualWidth, setManualWidth] = useState(() => readStored("manual_width") || '');
    const [manualHeight, setManualHeight] = useState(() => readStored("manual_height") || '');
    const [presetValue, setPresetValue] = useState("");
    const [scaleLocally, setScaleLocally] = useState(() => {
        const saved = readStored("scaleLocallyManual");
        return saved !== null ? saved === 'true' : true;
    });
    const [selectedDpi, setSelectedDpi] = useState(() =>
        Number.parseInt(readStored("scaling_dpi") ?? "", 10) || deriveDpi(manualResolution(serverSettings)));
    const [videoBitRate, setVideoBitRate] = useState(() => {
        const parsed = Number.parseInt(readStored("video_bitrate") ?? "", 10);
        return !Number.isNaN(parsed) ? parsed : DEFAULT_VIDEO_BITRATE;
    });
    const [audioBitRate, setAudioBitRate] = useState(() => Number.parseInt(readStored("audio_bitrate") ?? "", 10) || DEFAULT_AUDIO_BITRATE);
    /** Whether the sound arrives as raw samples; null while none has. */
    const [audioRaw, setAudioRaw] = useState(getLastAudioRaw);
    const [audioCodecChoice, setAudioCodecChoice] = useState(() => readStored("audio_codec"));
    const [audioPacketStored, setAudioPacketStored] = useState(() => readStored("audio_frame_duration_ms"));
    const [audioBufferPick, setAudioBufferPick] = useState(readAudioBufferPick);
    const [encoder, setEncoder] = useState(() => readStored("encoder") || "h264enc");
    const [webcamEncoderChoice, setWebcamEncoderChoice] = useState(() => readStored("webcam_encoder"));
    const [framerate, setFramerate] = useState(() => Number.parseFloat(readStored("framerate") ?? "") || 60);
    /** The stored frame-rate choice: a rate, `FRAMERATE_DISPLAY`, or null for none. */
    const [framerateChoice, setFramerateChoice] = useState<string | null>(() => readStored("framerate"));
    /** The display's refresh the core measured, null until it has. */
    const [displayRate, setDisplayRate] = useState<number | null>(() => window.displayRefreshRate ?? null);
    const [videoCRF, setVideoCRF] = useState(() => {
        const saved = readStored("video_crf");
        return saved !== null ? Number.parseInt(saved, 10) : 25;
    });
    /**
     * State the conditional settings read; rebuilt each render so the hooks
     * below re-resolve against current values when their deps change.
     * `encoderBackends` decides whether the software encoding switch is shown.
     */
    const conditionalCtx = {
        manualActive: !!readStored("manual_width") || serverSettings?.manual_resolution?.value === true,
        encoderBackends: isEncoderBackends(serverSettings?.encoder_backends?.value) ? serverSettings.encoder_backends.value : undefined,
        allowedRateControl: serverSettings?.rate_control_mode?.allowed || rateControlOptions,
        allowedImePreedit: serverSettings?.ime_preedit?.allowed,
        macDesktop: isMacDesktop(),
    };
    /**
     * Paint-over also reads the encoder and Turbo, Turbo resolved here rather
     * than taken from its state, which trails the `serverSettings` sync by a render.
     */
    const paintOverCtx = {
        ...conditionalCtx,
        encoder,
        videoStreamingMode: resolveSpec(VIDEO_STREAMING_MODE_SPEC, serverSettings, conditionalCtx, readStored),
    };
    const debouncedPostSetting = useMemo(() => settingsPoster(500), []);

    /** The two push channels a spec's `propagate` may use. */
    const conditionalIo = {
        postSetting: (obj: Record<string, unknown>) => debouncedPostSetting(obj),
        postToCore: (obj: Record<string, unknown>) => window.postMessage(obj, window.location.origin),
    };
    /**
     * The one write path for conditional settings: optimistic setState,
     * persistence only for an explicit choice (which pins it; a derived value
     * keeps following), then propagation through the spec, as the user's pick
     * where it is one or follows from one (`picked`).
     */
    const writeConditional = <V>(spec: SettingSpec, uiValue: V, setValue: (value: V) => void, opts: { persist?: boolean; picked?: boolean } = {}) => {
        setValue(uiValue);
        if (opts.persist) {
            storeItem(getPrefixedKey(spec.storageKey), spec.serialize ? spec.serialize(uiValue) : String(uiValue));
            storeItem(explicitChoiceKey(spec), "true");
        }
        const derived = !opts.persist && !opts.picked;
        spec.propagate!(spec.toServer ? spec.toServer(uiValue) : uiValue, conditionalCtx, {
            ...conditionalIo, postSetting: (obj: Record<string, unknown>) => debouncedPostSetting(obj, derived),
        });
    };

    const [hidpiEnabled, setHidpiEnabled] = useConditionalSetting(HIDPI_SPEC, serverSettings, conditionalCtx, resolveBoolean, readHidpiStored);
    const [rateControlMode, setRateControlMode] = useConditionalSetting(RATE_CONTROL_SPEC, serverSettings, conditionalCtx, resolveString, readChoice);
    /**
     * With rate control disabled the server ignores rate_control_mode and
     * keeps the encoder's built-in default, so the dashboard neither pushes a
     * mode nor lets its own pick decide which quality slider is shown.
     */
    const rateControlEnabled = renderable.enableRateControl;
    // Stale-echo rule (module docblock): a stored mode without an explicit
    // pick echoes a value a dashboard derived, and is dropped once it stops
    // matching the ladder, which resolves to the server's own value.
    const dropStaleRateControl = useEffectEvent(() => {
        if (!serverSettings) return;
        if (serverSettings.enable_rate_control?.value === false) return;
        const rcKey = RATE_CONTROL_SPEC.storageKey;
        const resolved = resolveSpec(RATE_CONTROL_SPEC, serverSettings, conditionalCtx, readChoice);
        if (!isExplicitChoice(RATE_CONTROL_SPEC) && readStored(rcKey) !== null && readStored(rcKey) !== resolved) {
            localStorage.removeItem(getPrefixedKey(rcKey));
        }
    });
    useEffect(() => { dropStaleRateControl(); }, [serverSettings]);
    // Same stale-echo rule for HiDPI, or a derived pick outlives its resolution
    // mode, and a push of the resolved value: the core starts from its own
    // stored default, so a deployment that configures a resolution would stream
    // pixel-perfect on every load with the toggle reading off.
    const syncHidpi = useEffectEvent(() => {
        if (!serverSettings) return;
        const key = HIDPI_SPEC.storageKey;
        const resolved = resolveSpec(HIDPI_SPEC, serverSettings, conditionalCtx, readHidpiStored);
        if (!isExplicitChoice(HIDPI_SPEC) && readStored(key) !== null && readStored(key) !== HIDPI_SPEC.serialize(resolved)) {
            localStorage.removeItem(getPrefixedKey(key));
        }
        if (serverSettings.enable_resize?.value === false) return;
        if (isSettingPinned(HIDPI_SPEC, serverSettings, readHidpiStored)) return;
        const serverValue = serverSettings[HIDPI_SPEC.serverKey]?.value;
        if (serverValue !== undefined && HIDPI_SPEC.toServer(resolved) !== serverValue) {
            writeConditional(HIDPI_SPEC, resolved === true, setHidpiEnabled, { persist: false });
        }
    });
    useEffect(() => { syncHidpi(); }, [serverSettings]);
    const [videoFullColor, setVideoFullColor] = useConditionalSetting(VIDEO_FULLCOLOR_SPEC, serverSettings, conditionalCtx, resolveBoolean);
    const [videoLosslessStill, setVideoLosslessStill] = useConditionalSetting(VIDEO_LOSSLESS_STILL_SPEC, serverSettings, conditionalCtx, resolveBoolean);
    // Full color is 4:4:4; where the decoder has no such profile the core
    // turns it off, so offering the switch would offer nothing.
    const [fullColorDecodable, setFullColorDecodable] = useState(true);
    const fullColorCodec = codecOfEncoder(encoder);
    useEffect(() => {
        let live = true;
        void canDecodeFullColor(fullColorCodec).then((ok: boolean) => { if (live) setFullColorDecodable(ok); });
        return () => { live = false; };
    }, [fullColorCodec]);
    const [videoStreamingMode, setVideoStreamingMode] = useConditionalSetting(VIDEO_STREAMING_MODE_SPEC, serverSettings, conditionalCtx, resolveBoolean);
    // Pre-settings fallbacks mirror the server defaults (the settings table).
    const [jpegQuality, setJpegQuality] = useState(() => Number.parseInt(readStored("jpeg_quality") ?? "", 10) || 40);
    const [paintOverJpegQuality, setPaintOverJpegQuality] = useState(() => Number.parseInt(readStored("paint_over_jpeg_quality") ?? "", 10) || 90);
    const [videoPaintoverCRF, setVideoPaintoverCRF] = useState(() => Number.parseInt(readStored("video_paintover_crf") ?? "", 10) || 18);
    const [videoPaintoverBurstFrames, setVideoPaintoverBurstFrames] = useState(() => Number.parseInt(readStored("video_paintover_burst_frames") ?? "", 10) || 5);
    const [usePaintOverQuality, setUsePaintOverQuality] = useConditionalSetting(USE_PAINT_OVER_QUALITY_SPEC, serverSettings, paintOverCtx, resolveBoolean, readChoice);
    // Push the resolved paint-over value so the encoder agrees.
    const syncPaintOver = useEffectEvent(() => {
        if (!serverSettings) return;
        const key = USE_PAINT_OVER_QUALITY_SPEC.storageKey;
        const resolved = resolveSpec(USE_PAINT_OVER_QUALITY_SPEC, serverSettings, paintOverCtx, readChoice);
        // Same stale-echo rule as rate control.
        if (!isExplicitChoice(USE_PAINT_OVER_QUALITY_SPEC) && readStored(key) !== null && readStored(key) !== String(resolved)) {
            localStorage.removeItem(getPrefixedKey(key));
        }
        if (isSettingPinned(USE_PAINT_OVER_QUALITY_SPEC, serverSettings, readChoice)) return;
        const serverValue = serverSettings.use_paint_over_quality?.value;
        if (resolved !== undefined && serverValue !== undefined && resolved !== serverValue) {
            writeConditional(USE_PAINT_OVER_QUALITY_SPEC, resolved === true, setUsePaintOverQuality, { persist: false });
        }
    });
    useEffect(() => { syncPaintOver(); }, [serverSettings]);
    // A later encoder or Turbo change re-derives paint-over where nothing pins it. One the
    // user made here takes paint-over with it, also from a display this page shares.
    const pickedHere = useRef(false);
    const rederivePaintOver = useEffectEvent(() => {
        const picked = pickedHere.current;
        pickedHere.current = false;
        const read = picked ? readPaintOverPick : readChoice;
        if (!serverSettings || isSettingPinned(USE_PAINT_OVER_QUALITY_SPEC, serverSettings, read)) return;
        const resolved = resolveSpec(USE_PAINT_OVER_QUALITY_SPEC, serverSettings, paintOverCtx, read);
        if (resolved !== usePaintOverQuality) {
            writeConditional(USE_PAINT_OVER_QUALITY_SPEC, resolved === true, setUsePaintOverQuality, { persist: false, picked });
        }
    });
    useEffect(() => { rederivePaintOver(); }, [encoder, videoStreamingMode]);
    const [audioLowLatencyHint, setAudioLowLatencyHint] = useConditionalSetting(AUDIO_LOW_LATENCY_HINT_SPEC, serverSettings, conditionalCtx, resolveBoolean);
    const [useCpu, setUseCpu] = useConditionalSetting(USE_CPU_SPEC, serverSettings, conditionalCtx, resolveBoolean);
    // The server's value is what the display's encoder runs with unless the user chose
    // (single-threaded for VP8): only an explicit pick read back from storage outranks it.
    const [cpuEncodeThreading, setCpuEncodeThreading] = useConditionalSetting(CPU_ENCODE_THREADING_SPEC, serverSettings, conditionalCtx, resolveBoolean, readChoice);
    const [video10Bit, setVideo10Bit] = useConditionalSetting(VIDEO_10BIT_SPEC, serverSettings, conditionalCtx, resolveBoolean);
    /** 10-bit is offered only where this engine shows a 10-bit picture of the stream's format. */
    const [tenBitAnswer, setTenBitAnswer] = useState({ format: "", ok: false });
    const tenBitOffered = tenBitStream(encoder, conditionalCtx.encoderBackends, useCpu, videoFullColor);
    const tenBitFullColor = !!tenBitOffered && tenBitOffered.fullcolor;
    const tenBitAsked = tenBitFormat(fullColorCodec, tenBitFullColor);
    useEffect(() => {
        let live = true;
        void canDecodeTenBit(fullColorCodec, tenBitFullColor).then((ok: boolean) => {
            if (live) setTenBitAnswer({ format: tenBitFormat(fullColorCodec, tenBitFullColor), ok });
        });
        return () => { live = false; };
    }, [fullColorCodec, tenBitFullColor]);
    const tenBitDecodable = tenBitAnswer.ok && tenBitAnswer.format === tenBitAsked;

    // Anti-aliasing stays client-only (no server truth), so it keeps its own state.
    const [antiAliasing, setAntiAliasing] = useState(() => {
        const saved = readStored("antiAliasingEnabled");
        return saved !== null ? saved === "true" : true;
    });
    const [useBrowserCursors, setUseBrowserCursors] = useConditionalSetting(USE_BROWSER_CURSORS_SPEC, serverSettings, conditionalCtx, resolveBoolean);
    const [rawPointerMotion, setRawPointerMotion] = useConditionalSetting(RAW_POINTER_MOTION_SPEC, serverSettings, conditionalCtx, resolveBoolean);
    const [macCmdAsCtrl, setMacCmdAsCtrl] = useConditionalSetting(MAC_CMD_AS_CTRL_SPEC, serverSettings, conditionalCtx, resolveBoolean);
    const [macCtrlClickAsRightClick, setMacCtrlClickAsRightClick] = useConditionalSetting(MAC_CTRL_CLICK_AS_RIGHT_CLICK_SPEC, serverSettings, conditionalCtx, resolveBoolean);
    const [keyboardKeysOnly, setKeyboardKeysOnly] = useConditionalSetting(KEYBOARD_KEYS_ONLY_SPEC, serverSettings, conditionalCtx, resolveBoolean);
    const [mediaArtwork, setMediaArtwork] = useConditionalSetting(MEDIA_ARTWORK_SPEC, serverSettings, conditionalCtx, resolveBoolean);
    const [mediaKeys, setMediaKeys] = useConditionalSetting(MEDIA_KEYS_SPEC, serverSettings, conditionalCtx, resolveBoolean);
    const [imePreedit, setImePreedit] = useConditionalSetting(IME_PREEDIT_SPEC, serverSettings, conditionalCtx, resolveString);
    const preeditOnPage = imePreedit === IME_PREEDIT_MODES[1];
    const [macOptionAsAlt, setMacOptionAsAlt] = useConditionalSetting(MAC_OPTION_AS_ALT_SPEC, serverSettings, conditionalCtx, resolveBoolean);
    /**
     * The cursor mode the core reports as actually in effect (multi-monitor
     * forces browser cursors on), null until reported; the toggle shows it
     * over the stored preference so it never lies about the live state.
     */
    const [effectiveCursor, setEffectiveCursor] = useState<boolean | null>(getLastEffectiveCursorState);
    const [forceAlignedResolution, setForceAlignedResolution] = useConditionalSetting(FORCE_ALIGNED_RESOLUTION_SPEC, serverSettings, conditionalCtx, resolveBoolean);

    const [audioInputDevices, setAudioInputDevices] = useState<AudioDevice[]>([]);
    const [audioOutputDevices, setAudioOutputDevices] = useState<AudioDevice[]>([]);
    const [selectedInputDeviceId, setSelectedInputDeviceId] = useState(() => getLastAudioDevices().input ?? 'default');
    const [selectedOutputDeviceId, setSelectedOutputDeviceId] = useState(() => getLastAudioDevices().output ?? 'default');
    const [isOutputSelectionSupported, setIsOutputSelectionSupported] = useState(false);
    const [audioDeviceError, setAudioDeviceError] = useState<string | null>(null);
    const [isLoadingAudioDevices, setIsLoadingAudioDevices] = useState(false);
    const [refreshingVideo, setRefreshingVideo] = useState(false);
    const refreshVideoTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
    useEffect(() => () => clearTimeout(refreshVideoTimer.current), []);

    /** Requests a fresh video keyframe and holds the action disabled briefly to rate-limit clicks. */
    const refreshVideo = useCallback(() => {
        if (refreshVideoTimer.current !== undefined) return;
        setRefreshingVideo(true);
        window.postMessage({ type: 'requestKeyframe' }, window.location.origin);
        refreshVideoTimer.current = setTimeout(() => {
            refreshVideoTimer.current = undefined;
            setRefreshingVideo(false);
        }, REFRESH_VIDEO_COOLDOWN_MS);
    }, []);

    useEffect(() => onCoreMessage((message) => {
        if (message.type === "serverSettings") setServerSettings(serverSettingsOf(message.payload));
        if (message.type === "streamTransport" && typeof message.mode === "string") {
            setStreamMode(message.mode);
            setWebTransportMissing(stringOr(message.reason) ?? null);
        }
        if (message.type === "effectiveCursorState" && typeof message.value === "boolean") setEffectiveCursor(message.value);
        if (message.type === "audioCodingUpdate") setAudioRaw(typeof message.pcm === "boolean" ? message.pcm : null);
        if (message.type === "displayRefresh") {
    const rate = numberOr(message.rate);
    if (rate !== undefined) setDisplayRate(rate);
}
        // The core's derived pick; a stored pick is the user's and stays.
        if (message.type === "scalingDpiFollowed" && typeof message.value === "number" && readStored("scaling_dpi") === null) {
            setSelectedDpi(message.value);
        }
        // The window moved to another screen: the core applied that screen's picks.
        if (message.type === "screenScalingChanged") {
            if (typeof message.scaling_dpi === "number") setSelectedDpi(message.scaling_dpi);
            if (typeof message.use_css_scaling === "boolean") setHidpiEnabled(!message.use_css_scaling);
        }
        // The page went to another display: what the server's settings do not seed is that one's too.
        if (message.type === "displayChanged") {
            setManualWidth(readStored("manual_width") || '');
            setManualHeight(readStored("manual_height") || '');
            setPresetValue("");
            setScaleLocally(readStored("scaleLocallyManual") !== 'false');
        }
        // Echo of this dashboard's own pick: the picker shows what the core was told.
        if (message.type === "audioDeviceSelected" && message.deviceId) {
            if (message.context === "input") setSelectedInputDeviceId(String(message.deviceId));
            else if (message.context === "output") setSelectedOutputDeviceId(String(message.deviceId));
        }
    }), [setHidpiEnabled]);

    // Seeding and re-clamping write state rather than deriving in render:
    // every value stays editable afterwards, so recomputing would discard edits.
    // They run as the render that brings new server settings or a new
    // transport does, before anything reads the values they replace.
    const [seededFor, setSeededFor] = useState<readonly [ServerSettings | null, string, boolean] | null>(null);
    if (!seededFor || seededFor[0] !== serverSettings || seededFor[1] !== streamMode || seededFor[2] !== isWebrtc) {
        setSeededFor([serverSettings, streamMode, isWebrtc]);
        seed();
    }
    function seed(): void {
        if (!serverSettings) return;
        const getStoredInt = (key: string) => Number.parseInt(readStored(key) ?? "", 10);
        const clamped = (setting: ServerSetting, key: string): number => {
            const stored = getStoredInt(key);
            return !Number.isNaN(stored) ? Math.max(setting.min!, Math.min(setting.max!, stored)) : Number(setting.default);
        };

        const s_encoder = serverSettings.encoder;
        if (s_encoder) {
            const playable = s_encoder.allowed!.filter((enc: string) => canPlayEncoder(enc, isWebrtc));
            const stored = readStored("encoder");
            const final = stored !== null && playable.includes(stored) ? stored
                : ((typeof s_encoder.value === "string" && playable.includes(s_encoder.value)) || playable.length === 0) ? s_encoder.value : playable[0];
                setEncoder(String(final));
            setEncoderOptionsShown(s_encoder.allowed!);
        }
        if (serverSettings.framerate) {
            const stored = Number.parseFloat(readStored("framerate") ?? "");
            setFramerate((!Number.isNaN(stored)
                ? Math.max(serverSettings.framerate.min!, Math.min(serverSettings.framerate.max!, stored))
                : Number(serverSettings.framerate.default)));
            setFramerateChoice(readStored("framerate"));
        }
        if (serverSettings.video_bitrate) setVideoBitRate(clamped(serverSettings.video_bitrate, "video_bitrate"));
        const s_audio_bitrate = serverSettings.audio_bitrate;
        if (s_audio_bitrate) {
            const stored = getStoredInt("audio_bitrate");
            // `allowed` holds string bps ("128000"), `stored`/`value` are numbers.
            const final = !Number.isNaN(stored)
                ? (s_audio_bitrate.allowed
                    ? (s_audio_bitrate.allowed.includes(String(stored)) ? stored : Number.parseInt(String(s_audio_bitrate.value), 10))
                    : Math.max(s_audio_bitrate.min ?? stored, Math.min(s_audio_bitrate.max ?? stored, stored)))
                : Number.parseInt(String(s_audio_bitrate.value), 10);
            setAudioBitRate(final);
        }
        // Another page of the display may have picked these: the core holds its picks in storage.
        setAudioCodecChoice(readStored("audio_codec"));
        setAudioPacketStored(readStored("audio_frame_duration_ms"));
        setAudioBufferPick(readAudioBufferPick());
        if (serverSettings.video_crf) setVideoCRF(clamped(serverSettings.video_crf, "video_crf"));
        if (serverSettings.jpeg_quality) setJpegQuality(clamped(serverSettings.jpeg_quality, "jpeg_quality"));
        if (serverSettings.paint_over_jpeg_quality) setPaintOverJpegQuality(clamped(serverSettings.paint_over_jpeg_quality, "paint_over_jpeg_quality"));
        if (serverSettings.video_paintover_crf) setVideoPaintoverCRF(clamped(serverSettings.video_paintover_crf, "video_paintover_crf"));
        if (serverSettings.video_paintover_burst_frames) setVideoPaintoverBurstFrames(clamped(serverSettings.video_paintover_burst_frames, "video_paintover_burst_frames"));

        const s_scaling_dpi = serverSettings.scaling_dpi;
        if (s_scaling_dpi) {
            const stored = getStoredInt("scaling_dpi");
            const storedAllowed = s_scaling_dpi.allowed!.includes(String(stored));
            const serverVal = Number.parseInt(String(s_scaling_dpi.value), 10);
            const derived = deriveDpi(manualResolution(serverSettings));
            setSelectedDpi(s_scaling_dpi.overridden ? serverVal : storedAllowed ? stored : derived);
        }
    }
    // The DPI the seed derived goes to the server where nothing chose one.
    useEffect(() => {
        const s_scaling_dpi = serverSettings?.scaling_dpi;
        if (!serverSettings || !s_scaling_dpi) return;
        const storedAllowed = s_scaling_dpi.allowed!.includes(String(Number.parseInt(readStored("scaling_dpi") ?? "", 10)));
        const serverVal = Number.parseInt(String(s_scaling_dpi.value), 10);
        const derived = deriveDpi(manualResolution(serverSettings));
        if (!storedAllowed && !s_scaling_dpi.overridden && derived !== serverVal) debouncedPostSetting({ scaling_dpi: derived });
    }, [serverSettings, streamMode, debouncedPostSetting, isWebrtc]);

    const microphone = serverSettings?.microphone_enabled;
    const audioOff = serverSettings?.audio_enabled?.value === false;
    /**
     * Whether the session can never hear the browser's microphone: the server
     * has audio off, or the microphone locked off. Null until its settings
     * arrive.
     */
    const microphoneUnheard = serverSettings ? audioOff || (microphone?.value === false && !!microphone.locked) : null;
    const audioDevicesRequested = useRef(false);
    const [audioOutputsUnnamed, setAudioOutputsUnnamed] = useState(false);
    /** Fills the pickers' lists with the devices the browser named; the speakers among them. */
    const showAudioDevices = useCallback((devices: MediaDeviceInfo[], supportsSinkId: boolean): AudioDevice[] => {
        const inputs: AudioDevice[] = [];
        const outputs: AudioDevice[] = [];
        devices.forEach((device, index) => {
            if (!device.deviceId) return;
            const label = device.label || t(device.kind === 'audiooutput'
                ? 'sections.audio.defaultOutputLabelFallback' : 'sections.audio.defaultInputLabelFallback', { index: index + 1 });
            if (device.kind === 'audioinput') inputs.push({ deviceId: device.deviceId, label });
            else if (device.kind === 'audiooutput' && supportsSinkId) outputs.push({ deviceId: device.deviceId, label });
        });
        setAudioInputDevices(inputs);
        setAudioOutputDevices(outputs);
        return outputs;
    }, []);
    /**
     * Lists the devices again without a prompt: one came or went, or the user
     * allowed the microphone since a request was refused. Where the browser
     * has devices and names none, the page has no grant, and the lists, or the
     * error in their place, stay as they are. Whether the output can be picked
     * at all is known without them.
     */
    const relistAudioDevices = useCallback(() => {
        setIsOutputSelectionSupported(sinkSelectable(isWebrtc));
        if (!('mediaDevices' in navigator)) return;
        void navigator.mediaDevices.enumerateDevices().then((devices) => {
            const audio = devices.filter((device) => device.kind.startsWith('audio'));
            const named = audio.some((device) => device.label);
            if (audio.length > 0 && !named) return;
            const outputs = showAudioDevices(devices, sinkSelectable(isWebrtc));
            if (named) setAudioDeviceError(null);
            if (outputs.length > 0) setAudioOutputsUnnamed(false);
        }).catch((e: unknown) => { console.warn('Listing the audio devices again failed:', e); });
    }, [showAudioDevices, isWebrtc]);
    /**
     * Populates the audio device lists once. Enumerating labeled devices
     * needs a getUserMedia grant, so this runs only when the audio panel is
     * actually shown: merely opening the settings must not raise a microphone
     * permission prompt. Where the session can never hear the microphone it
     * is not asked for, and the lists hold what the browser names without it;
     * the speakers' names need the same grant, so where audio plays
     * `askForAudioOutputs` asks for it when the user wants them, and again
     * after a request that failed: a prompt the user dismissed is shown once
     * more.
     *
     * Output selection is probed on the sink the active core plays through,
     * `HTMLMediaElement.setSinkId` for the WebRTC core's video element and
     * `AudioContext.setSinkId` for the WebSocket core, or where that is
     * missing, as in Firefox, the media element that core then plays its
     * context through; probing the wrong one would render a picker that does
     * nothing.
     */
    const ensureAudioDevices = useCallback((ask = false) => {
        if ((audioDevicesRequested.current && !ask) || microphoneUnheard === null) return;
        audioDevicesRequested.current = true;
        void (async () => {
            setIsLoadingAudioDevices(true);
            setAudioDeviceError(null);
            setAudioInputDevices([]);
            setAudioOutputDevices([]);
            setAudioOutputsUnnamed(false);
            const supportsSinkId = sinkSelectable(isWebrtc);
            setIsOutputSelectionSupported(supportsSinkId);
            try {
                if (ask || !microphoneUnheard) {
                    const tempStream = await navigator.mediaDevices.getUserMedia({ audio: true });
                    tempStream.getTracks().forEach(track => track.stop());
                }
                const outputs = showAudioDevices(await navigator.mediaDevices.enumerateDevices(), supportsSinkId);
                setAudioOutputsUnnamed(!ask && microphoneUnheard && !audioOff && supportsSinkId && outputs.length === 0);
            } catch (err) {
                const error = err instanceof Error ? err : new Error(String(err));
                console.error('Error getting media devices:', error);
                const messageKey = error.name === 'NotAllowedError' ? 'sections.audio.deviceErrorPermission'
                    : error.name === 'NotFoundError' ? 'sections.audio.deviceErrorNotFound'
                    : 'sections.audio.deviceErrorDefault';
                setAudioDeviceError(t(messageKey, { errorName: error.name || 'unknown' }));
                if (ask) setAudioOutputsUnnamed(true);
            } finally {
                setIsLoadingAudioDevices(false);
            }
        })();
    }, [isWebrtc, microphoneUnheard, audioOff, showAudioDevices]);
    const askForAudioOutputs = useCallback(() => ensureAudioDevices(true), [ensureAudioDevices]);

    const selectAudioDevice = (context: "input" | "output", deviceId: string) => {
        if (context === "input") setSelectedInputDeviceId(deviceId);
        else setSelectedOutputDeviceId(deviceId);
        window.postMessage({ type: 'audioDeviceSelected', context, deviceId }, window.location.origin);
    };

    /** The core persists scaleLocallyManual itself when it applies the message. */
    const toggleScaleLocally = () => {
        const next = !scaleLocally;
        setScaleLocally(next);
        window.postMessage({ type: 'setScaleLocally', value: next }, window.location.origin);
    };

    /** An explicit toggle pins the choice; the core persists useCssScaling when it applies the message. */
    const toggleHidpi = () => writeConditional(HIDPI_SPEC, !hidpiEnabled, setHidpiEnabled, { persist: true });

    const setDpi = (value: string) => {
        const newDpi = Number.parseInt(value, 10);
        setSelectedDpi(newDpi);
        storeItem(getPrefixedKey('scaling_dpi'), newDpi.toString());
        debouncedPostSetting({ scaling_dpi: newDpi });
    };

    /** Switches the transport (`switchStreamMode`); the core goes over to it, by a reload where another core carries it. */
    const setStreamModeChoice = async (mode: string) => {
        if (mode === streamMode) return;
        if (await switchStreamMode(mode)) setStreamMode(mode);
        else toast.error(t('streamingModes.failed'));
    };

    /** Stores a plain setting and posts it to the server. */
    const storeAndPost = <V extends string | number>(key: string, value: V, setValue: (v: V) => void) => {
        setValue(value);
        storeItem(getPrefixedKey(key), String(value));
        debouncedPostSetting({ [key]: value });
    };

    // Derived, not synced: the server default stands in for a missing choice, locked overrides it.
    const wceServer = serverSettings?.webcam_encoder;
    const wceRaw = stringOr(wceServer?.value);
    const wceServerValue = wceRaw !== undefined && WEBCAM_ENCODER_OPTIONS.includes(wceRaw) ? wceRaw : null;
    const wceChoice = WEBCAM_ENCODER_OPTIONS.includes(webcamEncoderChoice ?? "") ? webcamEncoderChoice : null;
    const webcamEncoder: string = (wceServer?.locked && wceServerValue) || wceChoice || wceServerValue || "auto";

    /**
     * The slider stops inside the server's ranges; a stored value between stops
     * (a server default, a clamp) shows at the nearest one.
     */
    const videoBitrateChoices: number[] = stopsWithin(BITRATE_STOPS, serverSettings?.video_bitrate?.min ?? 100, serverSettings?.video_bitrate?.max ?? 1000000);
    const framerateSpan = serverSettings?.framerate ? { min: serverSettings.framerate.min!, max: serverSettings.framerate.max! } : null;
    const displayFramerate: number | null = displayRate ? matchDisplay(displayRate, framerateSpan?.min ?? 8, framerateSpan?.max ?? 240) : null;
    const framerateOptions = withDisplayStop(stopsWithin(FRAMERATE_STOPS, framerateSpan?.min ?? 8, framerateSpan?.max ?? 240), displayFramerate);
    const framerateFollows = followsDisplay(framerateChoice, framerateSpan) && displayFramerate !== null;
    const framerateIndex: number = framerateStopIndex(framerateOptions, framerate, framerateFollows);
    const videoCRFChoices: number[] = stopsWithin(CRF_STOPS, serverSettings?.video_crf?.min ?? 5, serverSettings?.video_crf?.max ?? 50);
    const videoPaintoverCRFChoices: number[] = stopsWithin(CRF_STOPS, serverSettings?.video_paintover_crf?.min ?? 5, serverSettings?.video_paintover_crf?.max ?? 50);
    const audioBitrateChoices: number[] = (serverSettings?.audio_bitrate?.allowed?.map((v: string) => Number.parseInt(v, 10))) || audioBitrateOptions;
    // Over WebRTC the browser buffers the sound itself, WebTransport takes no PCM, and a second display plays no sound.
    const picksAudioBuffer = streamMode !== STREAM_MODE_WEBRTC && !isSecondaryDisplay;
    const picksAudioCodec = streamMode === STREAM_MODE_WEBSOCKETS && !isSecondaryDisplay;
    // Derived like the webcam encoder: the server's value stands in for a missing or refused choice.
    const audioCodecChoices: string[] = serverSettings?.audio_codec?.allowed ?? [];
    const audioCodec: string = (audioCodecChoices.includes(audioCodecChoice ?? "") ? audioCodecChoice : stringOr(serverSettings?.audio_codec?.value)) ?? "opus";
    /**
     * What PCM takes, which nothing but the channel count sets, or null while Opus is what plays: a session
     * set to PCM sends Opus while one of its pages plays nothing else. Before any sound the codec set counts.
     */
    const pcmBitrateKbps: number | null = picksAudioCodec && audioCodec === 'pcm' && audioRaw !== false
        ? PCM_CHANNEL_KBPS * (Number(serverSettings?.audio_channels?.value) || 2) : null;
    const audioPacketAllowed: string[] = serverSettings?.audio_frame_duration_ms?.allowed ?? [];
    /** The packet duration the display runs with: this page's pick or another's, held in storage, else the server's. */
    const audioPacket = Number(audioPacketAllowed.includes(audioPacketStored ?? "") ? audioPacketStored : serverSettings?.audio_frame_duration_ms?.value) || null;
    const { stops: audioBufferChoices, ms: audioBufferSize } = audioBuffer(serverSettings, audioBufferPick, audioPacket);
    const setAudioBufferSize = (ms: number) => {
        // The core asks the server for the packets the size runs with, and stores them.
        setAudioPacketStored(audioPacketFor(serverSettings, ms));
        storeAndPost('audio_target_buffer_ms', ms, setAudioBufferPick);
    };
    const dpiScalingChoices: { label: string; value: number }[] = (serverSettings?.scaling_dpi?.allowed?.map((v: string) => {
        const value = Number.parseInt(v, 10);
        return { label: `${Math.round((value / 96) * 100)}%`, value };
    })) || dpiScalingOptions;

    /** The display's own stop asks for the display's refresh wherever it moves. */
    const setFramerateIndex = (index: number) => {
        const selected = framerateOptions.stops[index];
        if (selected === undefined) return;
        const choice = index === framerateOptions.display ? FRAMERATE_DISPLAY : String(selected);
        setFramerate(selected);
        setFramerateChoice(choice);
        storeItem(getPrefixedKey('framerate'), choice);
        debouncedPostSetting({ framerate: choice === FRAMERATE_DISPLAY ? choice : selected });
    };

    /**
     * Pairs the resolution mode with CSS scaling: HiDPI off when a manual or
     * preset resolution is set, on when reset, as a derived (unpinned) write.
     * An explicit toggle or a locked or overridden server value pins HiDPI and
     * stops the resolution buttons from re-deriving it.
     */
    const deriveHidpiForResolution = (manual: boolean) => {
        if (isSettingPinned(HIDPI_SPEC, serverSettings, readHidpiStored)) return;
        writeConditional(HIDPI_SPEC, !manual, setHidpiEnabled, { persist: false });
    };

    /**
     * A resolution the operator sets carries its own UI-scaling default, since
     * the framebuffer asked for decides how large the desktop draws its UI.
     * Not stored, so it stays a default: a stored pick, or a locked or
     * operator-explicit server value, outranks it as it does at connect.
     */
    const deriveDpiForResolution = () => {
        const s = serverSettings?.scaling_dpi;
        if (s?.locked || s?.overridden) return;
        if (s?.allowed?.includes(String(Number.parseInt(readStored('scaling_dpi') ?? '', 10)))) return;
        const derived = deriveDpi(manualResolution(serverSettings));
        setSelectedDpi(derived);
        debouncedPostSetting({ scaling_dpi: derived });
    };

    /** Applies a manual size: stores it, tells the core, and re-derives HiDPI and the UI scaling. */
    const applyManualResolution = (width: number, height: number) => {
        const evenWidth = roundDownToEven(width);
        const evenHeight = roundDownToEven(height);
        setManualWidth(evenWidth.toString());
        setManualHeight(evenHeight.toString());
        storeItem(getPrefixedKey('manual_width'), evenWidth.toString());
        storeItem(getPrefixedKey('manual_height'), evenHeight.toString());
        window.postMessage({ type: 'setManualResolution', width: evenWidth, height: evenHeight }, window.location.origin);
        deriveHidpiForResolution(true);
        deriveDpiForResolution();
    };

    const setManualResolution = () => {
        const width = Number.parseInt(manualWidth.trim(), 10);
        const height = Number.parseInt(manualHeight.trim(), 10);
        if (Number.isNaN(width) || width <= 0 || Number.isNaN(height) || height <= 0) {
            alert(t('alerts.invalidResolution'));
            return;
        }
        setPresetValue("");
        applyManualResolution(width, height);
    };

    const choosePreset = (preset: string) => {
        setPresetValue(preset);
        const [width, height] = preset.split('x').map((part) => Number.parseInt(part, 10));
        if (width > 0 && height > 0) applyManualResolution(width, height);
    };

    /**
     * Restores HiDPI and the UI scaling to their derived defaults on
     * reset-to-window. Unlike the resolution-derived writes, which respect a
     * pinned choice, a reset means "back to defaults", so the client's own pin
     * is dropped even under an operator-explicit value: `use_css_scaling`
     * overridden does not imply locked, and a kept pin would keep outranking
     * the operator's value in the resolution ladder. Only a locked value, or
     * for the scaling an operator override, leaves everything alone.
     */
    const resetResolution = () => {
        setManualWidth('');
        setManualHeight('');
        setPresetValue("");
        localStorage.removeItem(getPrefixedKey('manual_width'));
        localStorage.removeItem(getPrefixedKey('manual_height'));
        window.postMessage({ type: 'resetResolutionToWindow' }, window.location.origin);
        const css = serverSettings?.use_css_scaling;
        if (!css?.locked) {
            localStorage.removeItem(getPrefixedKey(HIDPI_SPEC.storageKey));
            localStorage.removeItem(explicitChoiceKey(HIDPI_SPEC));
            writeConditional(HIDPI_SPEC, css?.overridden ? css.value !== true : true, setHidpiEnabled, { persist: false });
        }
        const dpi = serverSettings?.scaling_dpi;
        if (!(dpi?.locked || dpi?.overridden)) {
            localStorage.removeItem(getPrefixedKey('scaling_dpi'));
            const derived = deriveDpi(manualResolution(serverSettings));
            setSelectedDpi(derived);
            debouncedPostSetting({ scaling_dpi: derived });
        }
    };

    /** Anti-aliasing is client-only; the core persists antiAliasingEnabled itself. */
    const toggleAntiAliasing = () => {
        const next = !antiAliasing;
        setAntiAliasing(next);
        window.postMessage({ type: 'setAntiAliasing', value: next }, window.location.origin);
    };

    const isVideoEncoder = VIDEO_ENCODERS.includes(encoder);
    const showJpegOptions = !isWebrtc && encoder === 'jpeg';
    /**
     * The mode the encoder is actually using, which the quality slider must
     * belong to: with rate control disabled that is the server's mode.
     */
    const appliedRateControlMode: string = rateControlEnabled ? rateControlMode : String(serverSettings?.rate_control_mode?.value ?? rateControlMode);
    // Under CBR a video stream's still screen is cleaned up to the paint-over quality whatever the switch says.
    const cbrVideo = isVideoEncoder && appliedRateControlMode === 'cbr';
    const turboForced = cbrVideo && cbrForcesTurbo(encoder, conditionalCtx.encoderBackends, useCpu, videoFullColor, video10Bit);
    const locked = (key: string) => !serverSettings || !!serverSettings[key]?.locked;
    const fixed = (key: string) => !serverSettings || serverSettings[key]?.min === serverSettings[key]?.max;
    // The exact pixels go beside a 4:2:0 stream alone, and once they cover a still screen no
    // paint-over quality shows.
    const losslessStillOffered = isVideoEncoder && renderable.videoLosslessStill
        && !streamsFullColor(encoder, conditionalCtx.encoderBackends, useCpu, videoFullColor);
    const lossless = losslessStillOffered && videoLosslessStill;

    const show = {
        streamMode: renderable.enableDualMode || !!window.__SELKIES_DUAL_MODE__,
        encoder: renderable.encoder,
        webcamEncoder: renderable.webcamEncoder && !isWebrtc,
        fullColor: isVideoEncoder && codecCarriesFullColor(codecOfEncoder(encoder)) && renderable.videoFullColor && fullColorDecodable,
        tenBit: isVideoEncoder && codecCarriesTenBit(codecOfEncoder(encoder)) && !!tenBitOffered && renderable.video10Bit && tenBitDecodable,
        framerate: renderable.framerate,
        rateControl: isVideoEncoder && rateControlEnabled,
        bitrate: isVideoEncoder && appliedRateControlMode === 'cbr' && renderable.videoBitrate,
        crf: isVideoEncoder && appliedRateControlMode === 'crf' && renderable.videoCRF,
        turbo: isVideoEncoder && renderable.videoStreamingMode && !turboForced,
        jpegQuality: showJpegOptions && renderable.jpegQuality,
        paintOver: ((isVideoEncoder && !cbrVideo) || encoder === 'jpeg') && renderable.usePaintOverQuality,
        losslessStill: losslessStillOffered,
        paintoverCrf: isVideoEncoder && (usePaintOverQuality || cbrVideo) && !lossless && renderable.videoPaintoverCRF,
        paintoverBurst: isVideoEncoder && (usePaintOverQuality || cbrVideo) && !lossless && renderable.videoPaintoverBurstFrames,
        paintOverJpeg: showJpegOptions && usePaintOverQuality && renderable.paintOverJpegQuality,
        cpu: softwareChoiceAvailable(encoder, conditionalCtx.encoderBackends) && renderable.useCpu,
        cpuThreading: cpuEncodeThreadingApplies(encoder, conditionalCtx.encoderBackends, useCpu, videoFullColor, video10Bit) && renderable.cpuEncodeThreading,
        audioBitrate: renderable.audioBitrate || pcmBitrateKbps !== null,
        audioCodec: renderable.audioCodec && audioCodecChoices.length > 1 && picksAudioCodec,
        audioBufferSize: audioBufferChoices.length > 1 && picksAudioBuffer,
        audioLowLatencyHint: renderable.audioLowLatencyHint && picksAudioBuffer,
        audioInputDevice: renderable.audioInputDevice,
        hidpi: !isSecondaryDisplay && renderable.hidpi,
        forceAligned: !isSecondaryDisplay && renderable.forceAlignedResolution,
        uiScaling: !isSecondaryDisplay && renderable.uiScaling,
        useBrowserCursors: renderable.useBrowserCursors,
        rawPointerMotion: renderable.rawPointerMotion,
        macCmdAsCtrl: renderable.macCmdAsCtrl,
        macCtrlClickAsRightClick: renderable.macCtrlClickAsRightClick,
        keyboardKeysOnly: renderable.keyboardKeysOnly,
        imePreedit: renderable.imePreedit,
        macOptionAsAlt: renderable.macOptionAsAlt,
        mediaArtwork: renderable.mediaArtwork,
        mediaKeys: renderable.mediaKeys,
        resolutionControls: !serverSettings?.manual_resolution?.locked && (isSecondaryDisplay || serverSettings?.enable_resize?.value !== false),
        videoPanel: renderable.videoSettings,
        audioPanel: renderable.audioSettings,
        screenPanel: renderable.screenSettings,
    };

    return {
        serverSettings,
        renderable,
        isWebrtc,
        show,
        streamMode, setStreamMode: setStreamModeChoice, streamModeOptions: streamModeOptions(streamMode), webTransportMissing,
        encoder, encoderOptions: encoderOptionsShown,
        setEncoder: (value: string) => {
            pickedHere.current = value !== encoder;
            storeAndPost('encoder', value, setEncoder);
        },
        webcamEncoder, webcamEncoderLocked: !!wceServer?.locked,
        setWebcamEncoder: (value: string) => storeAndPost('webcam_encoder', value, setWebcamEncoderChoice),
        videoFullColor, toggleFullColor: () => writeConditional(VIDEO_FULLCOLOR_SPEC, !videoFullColor, setVideoFullColor, { persist: true }),
        fullColorLocked: locked('video_fullcolor'),
        video10Bit, toggle10Bit: () => writeConditional(VIDEO_10BIT_SPEC, !video10Bit, setVideo10Bit, { persist: true }),
        tenBitLocked: locked('video_10bit'),
        framerate, framerateFollows, displayFramerate, framerateStops: framerateOptions.stops as number[], framerateIndex, setFramerateIndex,
        framerateFixed: fixed('framerate'),
        rateControlMode, rateControlOptions: (serverSettings?.rate_control_mode?.allowed || rateControlOptions) as string[],
        setRateControlMode: (mode: string) => writeConditional(RATE_CONTROL_SPEC, mode, setRateControlMode, { persist: true }),
        videoBitRate, videoBitrateChoices, bitrateIndex: stopIndex(videoBitrateChoices, videoBitRate) as number,
        setVideoBitRate: (value: number) => storeAndPost('video_bitrate', value, setVideoBitRate), bitrateFixed: fixed('video_bitrate'),
        videoCRF, videoCRFChoices, crfIndex: stopIndex(videoCRFChoices, videoCRF) as number,
        setVideoCRF: (value: number) => storeAndPost('video_crf', value, setVideoCRF), crfFixed: fixed('video_crf'),
        videoStreamingMode, toggleTurbo: () => {
            pickedHere.current = true;
            writeConditional(VIDEO_STREAMING_MODE_SPEC, !videoStreamingMode, setVideoStreamingMode, { persist: true });
        },
        turboLocked: locked('video_streaming_mode'),
        jpegQuality, setJpegQuality: (value: number) => storeAndPost('jpeg_quality', value, setJpegQuality),
        jpegQualityRange: { min: serverSettings?.jpeg_quality?.min || 1, max: serverSettings?.jpeg_quality?.max || 100 }, jpegQualityFixed: fixed('jpeg_quality'),
        usePaintOverQuality, togglePaintOver: () => writeConditional(USE_PAINT_OVER_QUALITY_SPEC, !usePaintOverQuality, setUsePaintOverQuality, { persist: true }),
        paintOverLocked: locked('use_paint_over_quality'),
        videoLosslessStill, toggleLosslessStill: () => writeConditional(VIDEO_LOSSLESS_STILL_SPEC, !videoLosslessStill, setVideoLosslessStill, { persist: true }),
        losslessStillLocked: locked('video_lossless_still'),
        videoPaintoverCRF, videoPaintoverCRFChoices, paintoverCrfIndex: stopIndex(videoPaintoverCRFChoices, videoPaintoverCRF) as number,
        setVideoPaintoverCRF: (value: number) => storeAndPost('video_paintover_crf', value, setVideoPaintoverCRF), paintoverCrfFixed: fixed('video_paintover_crf'),
        videoPaintoverBurstFrames, setVideoPaintoverBurstFrames: (value: number) => storeAndPost('video_paintover_burst_frames', value, setVideoPaintoverBurstFrames),
        paintoverBurstRange: { min: serverSettings?.video_paintover_burst_frames?.min || 1, max: serverSettings?.video_paintover_burst_frames?.max || 30 },
        paintoverBurstFixed: fixed('video_paintover_burst_frames'),
        paintOverJpegQuality, setPaintOverJpegQuality: (value: number) => storeAndPost('paint_over_jpeg_quality', value, setPaintOverJpegQuality),
        paintOverJpegRange: { min: serverSettings?.paint_over_jpeg_quality?.min || 1, max: serverSettings?.paint_over_jpeg_quality?.max || 100 },
        paintOverJpegFixed: fixed('paint_over_jpeg_quality'),
        useCpu, toggleCpu: () => writeConditional(USE_CPU_SPEC, !useCpu, setUseCpu, { persist: true }), cpuLocked: locked('use_cpu'),
        cpuEncodeThreading, toggleCpuThreading: () => writeConditional(CPU_ENCODE_THREADING_SPEC, !cpuEncodeThreading, setCpuEncodeThreading, { persist: true }),
        cpuThreadingLocked: locked('cpu_encode_threading'),
        audioBitRate, audioBitrateChoices, pcmBitrateKbps,
        setAudioBitRate: (value: number) => storeAndPost('audio_bitrate', value, setAudioBitRate),
        audioCodec, audioCodecChoices, setAudioCodec: (value: string) => storeAndPost('audio_codec', value, setAudioCodecChoice),
        audioBufferSize, audioBufferChoices, setAudioBufferSize,
        audioLowLatencyHint, toggleAudioLowLatencyHint: () => writeConditional(AUDIO_LOW_LATENCY_HINT_SPEC, !audioLowLatencyHint, setAudioLowLatencyHint, { persist: true }),
        audioInputDevices, audioOutputDevices, selectedInputDeviceId, selectedOutputDeviceId, isOutputSelectionSupported,
        audioDeviceError, isLoadingAudioDevices, ensureAudioDevices, relistAudioDevices, audioOutputsUnnamed, askForAudioOutputs, selectAudioDevice,
        antiAliasing, toggleAntiAliasing,
        useBrowserCursors: effectiveCursor !== null ? effectiveCursor : useBrowserCursors,
        /**
         * Propagates the new preference and lets the core, which owns persistence,
         * report the effective (possibly multi-monitor-forced) value back. Derived
         * from the displayed value: while multi-monitor forces the toggle on, the
         * base preference may be off, and negating the base would silently persist
         * the forced value over the user's real choice.
         */
        toggleBrowserCursors: () => writeConditional(USE_BROWSER_CURSORS_SPEC, !(effectiveCursor ?? useBrowserCursors), setUseBrowserCursors, { persist: false }),
        rawPointerMotion, toggleRawPointerMotion: () => writeConditional(RAW_POINTER_MOTION_SPEC, !rawPointerMotion, setRawPointerMotion, { persist: false }),
        macCmdAsCtrl, toggleMacCmdAsCtrl: () => writeConditional(MAC_CMD_AS_CTRL_SPEC, !macCmdAsCtrl, setMacCmdAsCtrl, { persist: false }),
        macCtrlClickAsRightClick, toggleMacCtrlClickAsRightClick: () => writeConditional(MAC_CTRL_CLICK_AS_RIGHT_CLICK_SPEC, !macCtrlClickAsRightClick, setMacCtrlClickAsRightClick, { persist: false }),
        keyboardKeysOnly, toggleKeyboardKeysOnly: () => writeConditional(KEYBOARD_KEYS_ONLY_SPEC, !keyboardKeysOnly, setKeyboardKeysOnly, { persist: false }),
        mediaArtwork, toggleMediaArtwork: () => writeConditional(MEDIA_ARTWORK_SPEC, !mediaArtwork, setMediaArtwork, { persist: false }),
        mediaKeys, toggleMediaKeys: () => writeConditional(MEDIA_KEYS_SPEC, !mediaKeys, setMediaKeys, { persist: false }),
        preeditOnPage, togglePreeditOnPage: () => writeConditional(IME_PREEDIT_SPEC,
            IME_PREEDIT_MODES[preeditOnPage ? 0 : 1], setImePreedit, { persist: false }),
        macOptionAsAlt, toggleMacOptionAsAlt: () => writeConditional(MAC_OPTION_AS_ALT_SPEC, !macOptionAsAlt, setMacOptionAsAlt, { persist: false }),
        hidpiEnabled, toggleHidpi,
        hidpiDisabledReason: serverSettings?.enable_resize?.value === false ? 'sections.screen.hidpiDisabledNoResizeTitle'
            : conditionalCtx.manualActive ? 'sections.screen.hidpiDisabledManualTitle' : null,
        forceAlignedResolution, toggleForceAligned: () => writeConditional(FORCE_ALIGNED_RESOLUTION_SPEC, !forceAlignedResolution, setForceAlignedResolution, { persist: true }),
        selectedDpi, dpiScalingChoices, setDpi,
        /** A single allowed stop, or an operator-set DPI, leaves nothing to change. */
        dpiDisabled: !serverSettings || (serverSettings.scaling_dpi?.allowed?.length ?? Number.NaN) <= 1 || serverSettings.scaling_dpi?.overridden === true,
        manualWidth, manualHeight, presetValue,
        setManualWidth: (value: string) => { setManualWidth(value); setPresetValue(""); },
        setManualHeight: (value: string) => { setManualHeight(value); setPresetValue(""); },
        setManualResolution, choosePreset, resetResolution,
        scaleLocally, toggleScaleLocally,
        refreshingVideo, refreshVideo,
    };
}

/** What `useStreamSettings` returns. */
export type StreamSettings = ReturnType<typeof useStreamSettings>;
