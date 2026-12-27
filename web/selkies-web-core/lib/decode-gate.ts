/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What a decoder should do with each frame that arrives, so a decoder that
 * falls behind costs the stream as little as possible.
 *
 * A decoder given more than it can decode has to let something go, and what it
 * lets go breaks the frames that predict from it. Where the encoder says what
 * each frame predicts from, the cheapest repair is to drop the frame, tell the
 * server which one went, and hold back only what predicts from it: the encoder
 * predicts past it and decoding resumes on its next frame, no key frame on the
 * wire. Where the encoder says nothing -- a codec whose session does not track
 * its references -- the only repair is a key frame, so the gate asks for one
 * instead. A run of drops that the encoder
 * never predicts past is the same case and ends in that request too. A key
 * frame that finds the decoder behind is decoded in place of everything queued
 * ahead of it, all of which predicts from before it and would only be shown
 * late: without that, a decoder slower than the stream falls further behind at
 * every key frame, since each one starts the hold over while the backlog stays.
 *
 * @module
 */

/** Frames of decode backlog that count as falling behind. */
export const OVERLOAD_QUEUE = 6;
/** How long that backlog must stand before a frame is let go, in ms. */
export const OVERLOAD_HOLD_MS = 250;
/** How long frames may go undecodable before a key frame is asked for, in ms. */
export const LOST_RECOVERY_MS = 1000;
/** How many dropped frame ids are remembered. A frame predicts from one of the
 * last few its encoder produced, so nothing is lost by forgetting an older one. */
export const LOST_MEMORY = 64;
/** How far behind the frame being decided a remembered id is forgotten. Frame ids
 * are 16-bit and recur every 65536 frames, which an infinite GOP outlasts; half
 * the id space is far past any reference or frame in flight, and well short of
 * the id coming round again. */
export const LOST_HORIZON = 0x8000;

/**
 * What to do with a frame: decode it, decode it after dropping the decoder's
 * backlog (a key frame behind more than OVERLOAD_QUEUE frames), let it go and
 * report it lost, or ask for a key frame because none has been decoded yet or
 * because dropping more would not help.
 */
export type Decision = 'decode' | 'flush' | 'lost' | 'no_key' | 'overload';

/** Options for a decoder gate. */
export interface DecodeGateOptions {
  /** Monotonic clock in ms. */
  now?: () => number;
}

export class DecodeGate {
  private _now: () => number;
  private _lost: number[];
  private _lostSince: number;
  private _overloadSince: number;
  private _haveKey: boolean;
  private _needKey: boolean;
  private _given: number | undefined;
  private _gap: boolean;

  constructor({ now = () => performance.now() }: DecodeGateOptions = {}) {
    this._now = now;
    this._lost = [];
    this._lostSince = 0;
    this._overloadSince = 0;
    this._haveKey = false;
    this._needKey = false;
    this._given = undefined;
    this._gap = false;
  }

  /** The decoder was (re)built, so it needs a key frame before anything else. */
  public configured(): void {
    this._haveKey = false;
    this._needKey = true;
    this._gap = false;
    this._reset();
  }

  /** Nothing decoded so far is usable, so only a key frame is. */
  public invalidated(): void {
    this._needKey = true;
  }

  /**
   * Whether a picture is missing between those given to the decoder since its last
   * key frame. It was let go here or left out on its way, and the frame behind it
   * was coded to predict past it. False where nothing counts the pictures.
   */
  public hasGap(): boolean {
    return this._gap;
  }

  private _reset(): void {
    this._lost.length = 0;
    this._lostSince = 0;
    this._overloadSince = 0;
  }

  /**
   * Decides what to do with a frame.
   * @param key Whether the frame decodes on its own.
   * @param frameId The frame's own id.
   * @param reference The id of the frame it predicts from; its own id, or undefined, where the encoder does not say.
   * @param queueSize Frames the decoder has yet to decode.
   * @param picture How many pictures the encoder had coded with this one (`PictureCount`), where they are counted.
   * @returns What to do with the frame.
   */
  public decide(key: boolean, frameId: number, reference: number | undefined, queueSize: number, picture?: number): Decision {
    const decision = this._decide(key, frameId, reference, queueSize);
    if (decision === 'decode' || decision === 'flush') {
      const follows = picture === undefined || this._given === undefined || picture === this._given + 1;
      this._gap = !key && (this._gap || !follows);
      this._given = picture;
    }
    return decision;
  }

  private _decide(key: boolean, frameId: number, reference: number | undefined, queueSize: number): Decision {
    if (key) {
      this._haveKey = true;
      this._needKey = false;
      this._reset();
      return queueSize > OVERLOAD_QUEUE ? 'flush' : 'decode';
    }
    if (!this._haveKey || this._needKey) return 'no_key';
    const tracked = reference !== undefined && reference !== frameId;
    const now = this._now();
    while (this._lost.length && ((frameId - this._lost[0]) & 0xFFFF) >= LOST_HORIZON) this._lost.shift();
    if (tracked && this._lost.includes(reference!)) {
      this._remember(frameId);
      if (now - this._lostSince > LOST_RECOVERY_MS) {
        this._needKey = true;
        return 'overload';
      }
      return 'lost';
    }
    if (queueSize > OVERLOAD_QUEUE) {
      if (!this._overloadSince) this._overloadSince = now;
      else if (now - this._overloadSince > OVERLOAD_HOLD_MS) {
        if (!tracked) {
          this._needKey = true;
          return 'overload';
        }
        this._remember(frameId);
        if (!this._lostSince) this._lostSince = now;
        return 'lost';
      }
      return 'decode';
    }
    this._overloadSince = 0;
    this._lostSince = 0;
    return 'decode';
  }

  private _remember(frameId: number): void {
    this._lost.push(frameId);
    if (this._lost.length > LOST_MEMORY) this._lost.shift();
  }
}
