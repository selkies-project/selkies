/**
 * The density a display page streams at: stream pixels per CSS pixel.
 * @module
 */

/** The page's scaling choices `streamDensity` reads. */
export interface StreamDensityPage {
  useCssScaling: boolean;
  localScale?: number;
  manual?: boolean;
  displayId?: string;
  layouts?: { primary?: { scale?: number } } | null;
  shared?: boolean;
  wayland?: boolean;
}

/**
 * The density a display page streams at: stream pixels per CSS pixel.
 *
 * A page asks for its CSS size at the density of the screen it is on, so the
 * stream is one pixel per device pixel there. The primary streams at the
 * device pixel ratio, or under CSS scaling at the ratio divided by the
 * UI-scaling pick, which the desktop then does not apply as a DPI: windows
 * keep the same proportion of the screen either way. A manual resolution is
 * the exception both ways round: it is the framebuffer the operator asked
 * for, so there is nothing for the pick to divide and it governs the desktop
 * DPI instead, and a page dividing here as well would apply it twice --
 * publishing a density its own box does not draw at. On Wayland each screen
 * takes its own page's DPI. On X11 the desktop has one, the primary's, so a
 * secondary streams no denser than the primary's published scale: denser
 * would only draw that UI smaller, so it asks for the primary's density and
 * the browser stretches the stream, which keeps the UI one size across the
 * screens; a screen less dense than the primary keeps its own density, since
 * the primary's would ask for a buffer beyond the screen's pixels, and shows
 * the UI larger. The primary's scale arrives with the layout, and a secondary
 * streams at its own until it does; a shared viewer keeps its own.
 * @param page `localScale` is the UI-scaling pick as a factor (1 is 100%);
 *     `manual` is whether this page's resolution is the operator's own;
 *     `layouts` is the last display-config update's, whose `primary.scale`
 *     is the primary's published scale, and `wayland` the backend that update
 *     names.
 */
export function streamDensity(page: StreamDensityPage): number {
  const { useCssScaling, localScale, manual, displayId, layouts, shared, wayland } = page;
  const dpr = window.devicePixelRatio || 1;
  const stretch = typeof localScale === 'number' && Number.isFinite(localScale) && localScale > 0 ? localScale : 1;
  const own = (useCssScaling && !manual) ? dpr / stretch : dpr;
  if (wayland || shared || manual || !displayId || displayId === 'primary') return own;
  const primary = Number(layouts && layouts.primary && layouts.primary.scale);
  if (!(primary > 0) || primary >= own) return own;
  // A measured scale carries the rounding of the primary's aligned buffer;
  // the request is sized on the density it stands for.
  return Math.round(primary * 100) / 100;
}

/** `scaling_dpi` stops in 25% steps from 96; densities between them snap to the nearest. */
export const DPI_STOPS: number[] = [96, 120, 144, 168, 192, 216, 240, 264, 288];
/** The rows a 96 DPI desktop is for, which a resolution is read against. */
export const DPI_UNITY_ROWS = 1080;

/** The stop nearest a density, clamped at both ends. */
function snapDpi(target: number): number {
  return DPI_STOPS.reduce((prev: number, cur: number) =>
    Math.abs(cur - target) < Math.abs(prev - target) ? cur : prev, DPI_STOPS[0]);
}

/**
 * The default `scaling_dpi`: the local display scaling as a desktop DPI, so
 * the remote UI comes out the size of the local one — 1.5 is 144, 2 is 192,
 * snapped to the nearest stop and clamped at both ends.
 * @returns One of `DPI_STOPS`.
 */
export function autoScalingDpi(): number {
  const dpr = window.devicePixelRatio || 1;
  return snapDpi(Math.round(dpr * 4) * 24);
}

/**
 * The default `scaling_dpi` for a resolution the operator set: that
 * framebuffer read as a desktop DPI, so one asked for in 4K is not drawn with
 * the UI of a 1080p desktop, nor a small one with a dense laptop's.
 *
 * Read off the shorter side, against the rows 96 DPI is for: an ultrawide is
 * wide rather than dense, and a screen turned portrait is the same screen. The
 * local display scaling says nothing about it — the operator's number is the
 * framebuffer whatever screen shows it — so it stands in only for a size not
 * yet known.
 * @param width Pixels the operator asked for.
 * @param height
 * @returns One of `DPI_STOPS`.
 */
export function resolutionScalingDpi(width: number, height: number): number {
  const rows = Math.min(Number(width) || 0, Number(height) || 0);
  if (!(rows > 0)) return autoScalingDpi();
  return snapDpi(96 * rows / DPI_UNITY_ROWS);
}

/** The largest stream width or height a page asks for: NVENC's H.264 limit of 4096, aligned to 16. */
export const STREAM_SIDE_CAP = 4080;

/**
 * The 16x16 macroblocks an H.264 picture may hold over WebRTC: level 5.2's,
 * as in 4096x2304. Chromium drops the headers of a larger one as they arrive
 * in RTP, whatever its decoder takes, so the page would ask for key frames
 * without end and show none.
 */
export const H264_RTP_MACROBLOCKS = 36864;

/**
 * `width` x `height` scaled by one factor so that neither side exceeds `cap`
 * and the picture holds at most `macroblocks`, floored to whole pixels; a size
 * within both comes back as it is. Both sides scale together, so the stream
 * keeps the window's aspect ratio.
 * @param width
 * @param height
 * @param cap The largest side, in the same units as the size.
 * @param macroblocks The most 16x16 blocks, a partial one counted whole; for a size in stream pixels.
 * @returns The width and the height.
 */
export function capStreamSize(width: number, height: number, cap: number = STREAM_SIDE_CAP,
                              macroblocks = Infinity): [number, number] {
  let scale = Math.min(1, cap / width, cap / height);
  // The 1e-9 epsilon keeps `width * (cap / width)` from landing 1 ULP below
  // `cap` (e.g. 4079.9999999999995 -> 4079) and dropping an alignment step.
  const blocks = (side: number): number => Math.ceil(Math.floor(side * scale + 1e-9) / 16);
  if (blocks(width) * blocks(height) > macroblocks) {
    scale = Math.min(scale, Math.sqrt(macroblocks * 256 / (width * height)));
    // The area fits by now and its partial blocks may not: down to the next
    // scale at which either side gives up a block.
    while (blocks(width) * blocks(height) > macroblocks) {
      scale = Math.max((blocks(width) - 1) * 16 / width, (blocks(height) - 1) * 16 / height);
    }
  }
  if (!(scale < 1)) return [width, height];
  return [
    Math.min(cap, Math.floor(width * scale + 1e-9)),
    Math.min(cap, Math.floor(height * scale + 1e-9)),
  ];
}

/**
 * Scales CSS dimensions down together when `density` times the size exceeds
 * `cap` on either side or `macroblocks`, capping in stream pixels first so
 * fractional densities do not lose stream pixels to an early CSS floor, then
 * dividing back to CSS pixels.
 * @param width Uncapped CSS width.
 * @param height Uncapped CSS height.
 * @param density Stream pixels per CSS pixel (`streamDensity()`).
 * @param cap Maximum stream side in pixels.
 * @param macroblocks The most macroblocks of the stream (`capStreamSize`).
 * @returns The CSS width and height whose scaled size fits within both.
 */
export function capCssForStream(
  width: number,
  height: number,
  density: number,
  cap: number = STREAM_SIDE_CAP,
  macroblocks = Infinity,
): [number, number] {
  if (!(density > 0) || !(width > 0 && height > 0)) return [width, height];
  const rawW = width * density;
  const rawH = height * density;
  const [cappedW, cappedH] = capStreamSize(rawW, rawH, cap, macroblocks);
  if (cappedW === rawW && cappedH === rawH) return [width, height];
  // The epsilon keeps a `(px / density) * density` round-trip from landing
  // 1 ULP below `cappedW` / `cappedH` and dropping an alignment step.
  return [(cappedW + 1e-9) / density, (cappedH + 1e-9) / density];
}

/**
 * `width` x `height` scaled up by one factor until the shorter side reaches
 * `floor`, the operator's `resize_min_short_side`; a size already there, or a
 * floor of 0, comes back as it is. One floor on the shorter side holds in
 * portrait and landscape alike, and one factor on both sides keeps the
 * window's aspect ratio, so the stream fills the page's box as a capped one
 * does, mapped through it. Each side is rounded up to `align`, so the
 * alignment the request takes next cannot pull the shorter side back under
 * the floor. The cap wins over the floor: an aspect ratio so extreme that the
 * longer side would pass `cap` first stops there, the shorter side short of
 * the floor.
 * @param width
 * @param height
 * @param floor The smallest shorter side, in the same units as the size.
 * @param align The step each side is rounded up to.
 * @param cap The largest side, a multiple of `align`.
 * @returns The width and the height.
 */
export function floorStreamSize(width: number, height: number, floor: number, align = 1,
                                cap: number = STREAM_SIDE_CAP): [number, number] {
  if (!(width > 0 && height > 0)) return [width, height];
  const scale = Math.min(floor / Math.min(width, height), cap / width, cap / height);
  if (!(scale > 1)) return [width, height];
  // The epsilon keeps a product that lands a rounding error over a step from taking the next one.
  const up = (side: number): number => Math.min(cap, Math.ceil(side * scale / align - 1e-9) * align);
  return [up(width), up(height)];
}

/** Tolerance in device pixels for 1:1 stream-to-box fill and offset checks. */
export const STREAM_FILL_TOLERANCE = 0.5;

/**
 * Whether a stream drawn over a CSS box shows one stream pixel per CSS pixel
 * times the density, so that multiplying a position in the box by the density
 * gives the stream pixel under it.
 *
 * A request is floored to the encoder's alignment after that multiplication,
 * so a fractional density leaves the stream short of its box, by up to 15
 * pixels at the 16-pixel alignment, and the browser stretches it: a position
 * then has to map through the box. Half a pixel is allowed, less than the
 * mapping rounds to; `devicePixelRatio` itself carries an error.
 * @param width Stream pixels.
 * @param height
 * @param cssWidth The box drawing them, in CSS pixels.
 * @param cssHeight
 * @param density Stream pixels per CSS pixel the request was built with.
 */
export function streamFillsBox(width: number, height: number, cssWidth: number, cssHeight: number, density: number): boolean {
  return Math.abs(width - cssWidth * density) <= STREAM_FILL_TOLERANCE && Math.abs(height - cssHeight * density) <= STREAM_FILL_TOLERANCE;
}

/** Alignment margin in device pixels: 16 px encoder macroblock alignment. */
export const AUTO_ALIGNMENT_MARGIN = 16;

/** Input for `autoStreamBox`. */
export interface AutoStreamBoxInput {
  /** Realized stream width in device/stream pixels (0 if not yet known). */
  streamWidth: number;
  /** Realized stream height in device/stream pixels (0 if not yet known). */
  streamHeight: number;
  /** Container width in CSS pixels. */
  containerWidth: number;
  /** Container height in CSS pixels. */
  containerHeight: number;
  /** Fallback target width in CSS pixels when outside the alignment margin. */
  targetWidth: number;
  /** Fallback target height in CSS pixels when outside the alignment margin. */
  targetHeight: number;
  /** Display devicePixelRatio (defaults to 1 if non-positive/non-finite). */
  dpr: number;
  /** Whether 1:1 exact sizing is allowed (false for shared mode, manual mode, or CSS scaling). */
  allowExact?: boolean;
}

/** Computed CSS box geometry from `autoStreamBox`. */
export interface AutoStreamBox {
  width: number;
  height: number;
  left: number;
  top: number;
  exact: boolean;
}

/**
 * Computes the CSS box geometry for an auto-resolution stream.
 *
 * When `allowExact` is true and the realized stream fits within the alignment
 * margin (`-0.5..16` device px under the container), returns exact 1:1 physical
 * pixel CSS dimensions (`streamWidth / dpr` x `streamHeight / dpr`) centered
 * on whole device pixels, an odd one going to the right and bottom, rather than stretching across the alignment gap.
 * Otherwise falls back to the rounded target box centered within the
 * container (clamped to `0` when the target fills or exceeds it) so oversized
 * streams scale down rather than clipping edges.
 */
export function autoStreamBox(input: AutoStreamBoxInput): AutoStreamBox {
  const {
    streamWidth,
    streamHeight,
    containerWidth,
    containerHeight,
    targetWidth,
    targetHeight,
    allowExact = true,
  } = input;
  const dpr = Number.isFinite(input.dpr) && input.dpr > 0 ? input.dpr : 1;
  const dw = containerWidth * dpr - streamWidth;
  const dh = containerHeight * dpr - streamHeight;
  const exact = allowExact
    && streamWidth > 0 && streamHeight > 0
    && dw >= -STREAM_FILL_TOLERANCE && dw <= AUTO_ALIGNMENT_MARGIN
    && dh >= -STREAM_FILL_TOLERANCE && dh <= AUTO_ALIGNMENT_MARGIN;
  const width = exact ? streamWidth / dpr : Math.round(targetWidth);
  const height = exact ? streamHeight / dpr : Math.round(targetHeight);
  const left = Math.max(0, centeredOffset(containerWidth, width, dpr)) || 0;
  const top = Math.max(0, centeredOffset(containerHeight, height, dpr)) || 0;
  return { width, height, left, top, exact };
}

/**
 * Where a box shown 1:1 starts so that it is centered in its container on a
 * whole device pixel, an odd one going to the right and bottom. A browser
 * draws a box that starts between two pixels from the next one, while the
 * pointer is mapped from where the box is.
 * @param container The container's width or height in CSS pixels.
 * @param box The box's, which may exceed it.
 * @param dpr Device pixels per CSS pixel.
 * @returns The offset in CSS pixels, negative for a box past its container.
 */
export function centeredOffset(container: number, box: number, dpr: number): number {
  return Math.floor(((container - box) / 2) * dpr + 1e-6) / dpr;
}

/** The viewport the primary last fit, before any page zoom. */
interface FittedViewport {
  width: number;
  height: number;
  dpr: number;
}

const fittedViewports = new WeakMap<HTMLElement, FittedViewport>();

/** Releases the fitted viewport when the screen or the server's resize policy changes. */
export function clearPinnedStreamFit(container: HTMLElement | null | undefined): void {
  if (!container || !fittedViewports.delete(container)) return;
  container.style.minWidth = '';
  container.style.minHeight = '';
  if (container.parentElement) container.parentElement.style.overflow = '';
}

/**
 * Fits a fixed desktop to its page without changing the remote resolution.
 *
 * A page zoom changes the CSS viewport and the pixel ratio inversely. Keep
 * the previous fit in CSS pixels while the device size holds, allowing for
 * the browser rounding the viewport to whole CSS pixels. A window resize
 * or a change of display density that changes the device size fits anew.
 * The parent viewport scrolls the entire video container so the picture,
 * input overlay, and still tiles move together. The container keeps its
 * own overflow clipped to prevent caret focus from scrolling it.
 * @param container The stream's positioned parent inside the page viewport.
 * @param streamWidth Realized stream width in pixels.
 * @param streamHeight Realized stream height in pixels.
 * @param allowExact Whether the page renders at the device pixel ratio.
 */
export function pinnedStreamBox(container: HTMLElement, streamWidth: number, streamHeight: number, allowExact: boolean): AutoStreamBox {
  const viewport = container.parentElement!;
  const { width, height } = viewport.getBoundingClientRect();
  const dpr = window.devicePixelRatio || 1;
  let fit = fittedViewports.get(container);
  if (!fit || Math.abs(width * dpr - fit.width * fit.dpr) > Math.max(dpr, fit.dpr)
      || Math.abs(height * dpr - fit.height * fit.dpr) > Math.max(dpr, fit.dpr)) {
    fit = { width, height, dpr };
    fittedViewports.set(container, fit);
  }
  const zoomed = dpr !== fit.dpr;
  const enlarged = dpr > fit.dpr;
  const scale = Math.min((zoomed ? fit.width : width) / streamWidth, (zoomed ? fit.height : height) / streamHeight);
  const targetWidth = streamWidth * scale;
  const targetHeight = streamHeight * scale;
  viewport.style.overflow = enlarged ? 'auto' : '';
  container.style.minWidth = enlarged ? `${targetWidth}px` : '';
  container.style.minHeight = enlarged ? `${targetHeight}px` : '';
  const rect = container.getBoundingClientRect();
  return autoStreamBox({
    streamWidth, streamHeight, containerWidth: rect.width, containerHeight: rect.height,
    targetWidth, targetHeight, dpr, allowExact: allowExact && !zoomed,
  });
}

/** The stream box `publishedScale` measures. */
export interface PublishedBox {
  stream: number[] | null;
  css: number[] | null;
  realized: number[] | null;
  density: number;
}

/**
 * The scale a page publishes with the layout: the remote pixels per CSS pixel
 * of the stream box it presents.
 *
 * Measured off that box, since a manual resolution or the pixel cap makes the
 * ratio something other than the density. Only while the box is showing the
 * stream the server realized, though: a box still holding the stream from
 * before a resize measures that one's ratio instead, and a neighboring
 * display would take the answer for this page's density and stream at it. The
 * density the request was built with stands in until the two agree.
 * @param box Sink pixels, the CSS box drawing them, the size the server
 *     realized, and the density.
 */
export function publishedScale(box: PublishedBox): number {
  const { stream, css, realized, density } = box;
  if (!stream || !css || !realized || !(css[0] > 0) || !(css[1] > 0)) return density;
  if (stream[0] !== realized[0] || stream[1] !== realized[1]) return density;
  // The tighter dimension is the one a fitted box scales by.
  return Math.max(stream[0] / css[0], stream[1] / css[1]);
}
