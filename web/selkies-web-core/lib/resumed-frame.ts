/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Tells the dashboard when the picture of a tab that came back is its own
 * again. A hidden tab's video is paused, and its sink keeps the last frame it
 * drew until the resumed stream brings another. `window.videoStale` is true
 * from the pause until a frame received after the resume is on the screen,
 * which a `videoFresh` message to the page's own origin reports.
 * @module
 */

/** How long a frame handed to a sink gets to reach the screen where no callback says it did. */
const PRESENT_GRACE_MS = 100;

/** The marks a core makes on its way from the pause to the first frame after it. */
export interface ResumedFrame {
  /** The video was paused: what the sink shows from here on is old. */
  paused(): void;
  /** The video was asked to resume; the next frame handed over is a fresh one. */
  resumed(): void;
  /** Whether the resumed stream's first frame is still to come. */
  awaited(): boolean;
  /** A frame of the resumed stream went to its sink: the `<video>` given, or a canvas. */
  handed(video?: HTMLVideoElement | null): void;
  /**
   * Watches a `<video>` fed by a peer connection for its first frame received after this call. A
   * browser without `requestVideoFrameCallback` cannot tell that frame from the one the element
   * kept, so nothing is reported there and the overlay's own limit uncovers the page.
   */
  watch(video: HTMLVideoElement | null): void;
}

/** Creates the marks, one set per core. */
export function createResumedFrame(): ResumedFrame {
  let awaiting = false;
  /** Invalidates the callbacks of an earlier pause or resume. */
  let generation = 0;

  /** Two animation frames: the first runs ahead of the paint that carries the frame, the second after it. */
  const reportPainted = (gen: number): void => {
    requestAnimationFrame(() => requestAnimationFrame(() => {
      if (gen !== generation) return;
      window.videoStale = false;
      window.postMessage({ type: 'videoFresh' }, window.location.origin);
    }));
  };

  return {
    paused(): void {
      generation++;
      awaiting = false;
      window.videoStale = true;
    },
    resumed(): void {
      generation++;
      awaiting = true;
    },
    awaited: (): boolean => awaiting,
    handed(video?: HTMLVideoElement | null): void {
      if (!awaiting) return;
      awaiting = false;
      const gen = generation;
      if (!video) { reportPainted(gen); return; }
      let reported = false;
      const report = (): void => {
        if (reported) return;
        reported = true;
        reportPainted(gen);
      };
      if (typeof video.requestVideoFrameCallback === 'function') video.requestVideoFrameCallback(report);
      setTimeout(report, PRESENT_GRACE_MS);
    },
    watch(video: HTMLVideoElement | null): void {
      if (!video || typeof video.requestVideoFrameCallback !== 'function') return;
      const gen = generation;
      const since = performance.now();
      const onFrame = (_now: number, frame: VideoFrameCallbackMetadata): void => {
        if (gen !== generation || !awaiting) return;
        // The element can present its last frame from before the pause first.
        if (frame.receiveTime !== undefined && frame.receiveTime < since) {
          video.requestVideoFrameCallback(onFrame);
          return;
        }
        awaiting = false;
        reportPainted(gen);
      };
      video.requestVideoFrameCallback(onFrame);
    },
  };
}
