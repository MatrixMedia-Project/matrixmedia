import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import type { Live } from './live';
import * as paint from './paint';
import { Player } from './player';

let video: HTMLVideoElement;
let canvas: HTMLCanvasElement;
let play: ReturnType<typeof vi.fn>;
/** The browser shows a picture. */
let shown: () => void;

beforeEach(() => {
  vi.useFakeTimers();
  video = document.createElement('video');
  canvas = document.createElement('canvas');
  play = vi.fn(async () => {});
  shown = () => {};
  Object.assign(video, { play, requestVideoFrameCallback: (then: () => void) => (shown = then) });
  video.cancelVideoFrameCallback = vi.fn();
  let source: unknown = null;
  Object.defineProperty(video, 'srcObject', { get: () => source, set: (s) => (source = s) });
  canvas.getContext = vi.fn(() => ({ drawImage: vi.fn() })) as never;
});
afterEach(() => {
  vi.useRealTimers();
  delete window.MediaStreamTrackProcessor;
});

const holdSound = vi.fn();
const live = (tracks: unknown[] = [{}]) => ({ stream: { getVideoTracks: () => tracks }, holdSound }) as unknown as Live;

test('where the page cannot draw, the browser shows the picture', () => {
  const drew = vi.fn();
  const player = new Player(video, canvas);
  player.play(live(), drew);
  expect(canvas.hidden).toBe(true);
  expect(video.style.visibility).toBe('visible');
  video.dispatchEvent(new Event('loadeddata'));
  expect(drew, 'that was only the sound').not.toHaveBeenCalled();
  shown();
  shown();
  expect(drew).toHaveBeenCalledTimes(2);
  player.quiet();
  expect(video.cancelVideoFrameCallback).toHaveBeenCalledTimes(1);
});

test('when the TV stops the sound, it goes on; when we are done, it does not', async () => {
  const player = new Player(video, canvas);
  player.play(live(), () => {});
  video.dispatchEvent(new Event('pause'));
  await vi.advanceTimersByTimeAsync(1_000);
  expect(play).toHaveBeenCalledTimes(2);
  player.quiet();
  video.dispatchEvent(new Event('pause'));
  await vi.advanceTimersByTimeAsync(60_000);
  expect(play).toHaveBeenCalledTimes(2);
});

test('where it can, the video only plays the sound', () => {
  const cancel = vi.fn(async () => {});
  window.MediaStreamTrackProcessor = class {
    readable = { getReader: () => ({ read: () => new Promise(() => {}), cancel }) };
  } as never;
  const player = new Player(video, canvas);
  player.play(live(), () => {});
  expect(canvas.hidden).toBe(false);
  expect(video.style.visibility).toBe('hidden');
  expect(play).toHaveBeenCalled();
  expect(video.muted).toBe(false);
  player.quiet();
  expect(cancel).toHaveBeenCalled();
  expect([canvas.hidden, video.srcObject]).toEqual([true, null]);
});

test('the sound waits as long as the pictures do, and not for every millisecond', async () => {
  let drew: (held: number) => void = () => {};
  vi.spyOn(paint, 'paint').mockImplementation((_track, _canvas, then) => {
    drew = then;
    return () => {};
  });
  window.MediaStreamTrackProcessor = vi.fn() as never;
  holdSound.mockClear();
  const shown = vi.fn();
  new Player(video, canvas).play(live(), shown);
  for (const held of [110, 112, 118, 210, 205, 20]) drew(held);
  expect(holdSound.mock.calls).toEqual([[80], [180], [0]]);
  expect(shown).toHaveBeenCalledTimes(6);
  vi.restoreAllMocks();
});

test('a page that fails at drawing leaves it to the browser', () => {
  window.MediaStreamTrackProcessor = class {
    constructor() {
      throw new Error('not for this track');
    }
  } as never;
  new Player(video, canvas).play(live(), () => {});
  expect([canvas.hidden, video.style.visibility]).toEqual([true, 'visible']);
});

test('without leave for sound it plays muted, and tries again', async () => {
  const no = Object.assign(new Error('no'), { name: 'NotAllowedError' });
  play.mockRejectedValueOnce(no);
  new Player(video, canvas).play(live(), () => {});
  await vi.advanceTimersByTimeAsync(0);
  expect(video.muted).toBe(true);
  await vi.advanceTimersByTimeAsync(5_000);
  expect(video.muted).toBe(false);
});

test('sound only has no picture to draw', () => {
  window.MediaStreamTrackProcessor = vi.fn() as never;
  new Player(video, canvas).play(live([]), () => {});
  expect(window.MediaStreamTrackProcessor).not.toHaveBeenCalled();
  expect(play).toHaveBeenCalled();
});
