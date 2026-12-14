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
 * `width` x `height` scaled by one factor so that neither side exceeds `cap`,
 * floored to whole pixels; a size within the cap comes back as it is. Both
 * sides scale together, so the stream keeps the window's aspect ratio.
 * @param width
 * @param height
 * @param cap The largest side, in the same units as the size.
 * @returns The width and the height.
 */
export function capStreamSize(width: number, height: number, cap: number = STREAM_SIDE_CAP): [number, number] {
  const scale = Math.min(1, cap / width, cap / height);
  if (!(scale < 1)) return [width, height];
  return [Math.floor(width * scale), Math.floor(height * scale)];
}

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
  return Math.abs(width - cssWidth * density) <= 0.5 && Math.abs(height - cssHeight * density) <= 0.5;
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
