import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { connect } from './live';

/** As much of a browser's connection as the page uses. */
class FakePc extends EventTarget {
  static made: FakePc[] = [];
  connectionState = 'new';
  iceGatheringState = 'new';
  localDescription: RTCSessionDescriptionInit | null = null;
  kinds: [string, unknown][] = [];
  channels = 0;
  isClosed = false;
  ontrack: unknown = null;
  transport = Object.assign(new EventTarget(), { state: 'new' });
  constructor(readonly config: RTCConfiguration) {
    super();
    FakePc.made.push(this);
  }
  /** Of the sound. */
  static receiver: Record<string, number | null> = {};
  addTransceiver(kind: string, init: unknown) {
    this.kinds.push([kind, init]);
    return { receiver: kind === 'audio' ? FakePc.receiver : {} };
  }
  createDataChannel() {
    this.channels++;
  }
  async createOffer() {
    return { type: 'offer', sdp: 'mine' };
  }
  async setLocalDescription(d: RTCSessionDescriptionInit) {
    this.localDescription = d;
  }
  async setRemoteDescription() {}
  getReceivers() {
    return [{ transport: this.transport }];
  }
  async getStats() {
    return new Map([['a', { type: 'inbound-rtp', kind: 'audio', bytesReceived: 5 }], ['b', { type: 'outbound-rtp', kind: 'audio', bytesReceived: 9 }], ['c', { type: 'inbound-rtp', kind: 'video', bytesReceived: 7 }]]);
  }
  close() {
    this.isClosed = true;
  }
  is(state: string) {
    this.connectionState = state;
    this.dispatchEvent(new Event('connectionstatechange'));
  }
}

beforeEach(() => {
  vi.useFakeTimers();
  FakePc.made = [];
  vi.stubGlobal('RTCPeerConnection', FakePc);
  vi.stubGlobal('MediaStream', class { addTrack() {} });
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

const answer = { stream_id: 's', answer: { type: 'answer' as const, sdp: 'theirs' } };

async function connected() {
  const lost = vi.fn();
  const asked = vi.fn(async () => answer);
  const connecting = connect(asked, lost);
  await vi.advanceTimersByTimeAsync(2_000);
  const live = await connecting;
  return { live, lost, asked, pc: FakePc.made[0]! };
}

test('it asks for one sound and one picture, and opens no channel', async () => {
  const { pc, asked } = await connected();
  expect(pc.kinds).toEqual([['audio', { direction: 'recvonly' }], ['video', { direction: 'recvonly' }]]);
  expect(pc.channels).toBe(0);
  expect(pc.config.iceServers).toEqual([]);
  expect(asked).toHaveBeenCalledWith({ type: 'offer', sdp: 'mine' });
});

test.each([
  [{ jitterBufferTarget: null, playoutDelayHint: null }, { jitterBufferTarget: 120, playoutDelayHint: null }],
  [{ playoutDelayHint: null }, { playoutDelayHint: 0.12 }],
  [{}, {}],
])('the sound waits for the pictures, in a browser with %j', async (has, becomes) => {
  FakePc.receiver = { ...has };
  const connecting = connect(async () => answer, () => {});
  await vi.advanceTimersByTimeAsync(2_000);
  (await connecting).holdSound(120);
  expect(FakePc.receiver).toEqual(becomes);
});

test('addresses that are there at once cost no time', async () => {
  const connecting = connect(async () => answer, () => {});
  await vi.advanceTimersByTimeAsync(0);
  FakePc.made[0]!.iceGatheringState = 'complete';
  FakePc.made[0]!.dispatchEvent(new Event('icegatheringstatechange'));
  await vi.advanceTimersByTimeAsync(0);
  await expect(connecting).resolves.toBeDefined();
});

test('it counts what was received, and knows whether the connection stands', async () => {
  const { live, pc } = await connected();
  expect(await live.received()).toEqual({ sound: 5, picture: 7 });
  expect(live.stands()).toBe(false);
  pc.is('connected');
  expect(live.stands()).toBe(true);
});

test.each([
  ['a closed transport', (pc: FakePc) => { pc.transport.state = 'closed'; pc.transport.dispatchEvent(new Event('statechange')); }, 0],
  ['a failed connection', (pc: FakePc) => pc.is('failed'), 0],
  ['an interruption of more than five seconds', (pc: FakePc) => pc.is('disconnected'), 5_000],
])('%s is an end, once', async (_, happens, after) => {
  const { live, lost, pc } = await connected();
  pc.is('connected');
  happens(pc);
  if (after) {
    await vi.advanceTimersByTimeAsync(after - 1);
    expect(lost).not.toHaveBeenCalled();
  }
  await vi.advanceTimersByTimeAsync(60_000);
  pc.is('failed');
  expect(lost).toHaveBeenCalledTimes(1);
  expect(pc.isClosed).toBe(true);
  expect(live.stands()).toBe(false);
});

test('a short interruption is none', async () => {
  const { lost, pc } = await connected();
  pc.is('connected');
  pc.is('disconnected');
  await vi.advanceTimersByTimeAsync(3_000);
  pc.is('connected');
  await vi.advanceTimersByTimeAsync(60_000);
  expect(lost).not.toHaveBeenCalled();
});

test('a connection that never stands is given up after fifteen seconds', async () => {
  const { lost } = await connected();
  await vi.advanceTimersByTimeAsync(14_000);
  expect(lost).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(2_000);
  expect(lost).toHaveBeenCalledTimes(1);
});

test('closing it is no loss, and a try that fails leaves nothing behind', async () => {
  const { live, lost, pc } = await connected();
  live.close();
  pc.is('closed');
  await vi.advanceTimersByTimeAsync(60_000);
  expect(lost).not.toHaveBeenCalled();

  const failing = connect(async () => Promise.reject(new Error('503')), lost).catch((e: Error) => e.message);
  await vi.advanceTimersByTimeAsync(2_000);
  expect(await failing).toBe('503');
  expect(FakePc.made[1]!.isClosed).toBe(true);
  expect(lost).not.toHaveBeenCalled();
});
