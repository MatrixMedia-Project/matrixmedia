import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import type { Live, Received } from './live';
import { Final, type Now, type Shows } from './server';
import { Session, type Outside, type View } from './session';

/** A server, a media server and a screen. The tests change what they say. */
class World implements Outside {
  // the server
  stream = 's1';
  state: Now['state'] = 'live';
  way: Now['way'] = 'live';
  soundOnly = false;
  isApproved = true;
  refuses: unknown = null;
  refusesOffers: unknown = null;
  isSilent = false;
  // the media server and the host
  sends = true;
  stands = true;
  camera = true;
  /** The page can draw. */
  draws = true;
  /** So long it takes to connect. */
  takes = 0;
  /** Something comes although the server still says "paused". */
  isBack = false;
  // what was seen
  said: Shows[] = [];
  offers = 0;
  open: FakeLive[] = [];
  views: string[] = [];
  closed: boolean | null = null;
  isSettled = false;
  session!: Session;

  now(shows: Shows): Promise<Now> {
    this.said.push(shows);
    if (this.isSilent) return new Promise((_, fail) => setTimeout(() => fail(new Error('no answer')), 8_000));
    if (!this.isApproved) return Promise.reject(new Final('stopped'));
    if (this.refuses) return Promise.reject(this.refuses);
    return Promise.resolve({
      stream_id: this.stream, state: this.state, way: this.way, sound_only: this.soundOnly,
      title: 'Evening show', host_name: 'Nova', ask_again_ms: this.way ? 10_000 : 3_000,
    });
  }

  offer(): Promise<{ stream_id: string; answer: RTCSessionDescriptionInit }> {
    this.offers++;
    if (this.refusesOffers) return Promise.reject(this.refusesOffers);
    return Promise.resolve({ stream_id: this.stream, answer: { type: 'answer' } });
  }

  async connect(ask: (offer: RTCSessionDescriptionInit) => Promise<unknown>, lost: () => void): Promise<Live> {
    await ask({ type: 'offer' });
    if (this.takes) await new Promise((done) => setTimeout(done, this.takes));
    const live = new FakeLive(this, lost);
    this.open.push(live);
    return live;
  }

  play(live: Live, drew: () => void): void {
    (live as FakeLive).drew = drew;
  }
  quiet(): void {}
  show(view: View): void {
    const name = view.kind === 'over' ? `over: ${view.why}` : view.kind;
    if (this.views[this.views.length - 1] !== name) this.views.push(name);
  }
  settled(): void {
    this.isSettled = true;
  }
  close(says: boolean): void {
    this.closed = says;
  }

  get view(): string {
    return this.views[this.views.length - 1]!;
  }
  get shows(): Shows {
    return this.said[this.said.length - 1]!;
  }
  /** The media server hangs up on everybody. */
  hangUp(): void {
    this.open.slice().forEach((live) => live.ends());
  }
}

class FakeLive implements Live {
  readonly stream = {} as MediaStream;
  drew: () => void = () => {};
  private sum = { sound: 0, picture: 0 };
  constructor(private readonly world: World, private readonly lost: () => void) {}
  stands(): boolean {
    return this.world.stands;
  }
  async received(): Promise<Received> {
    const { sends, state, isBack, soundOnly, camera, draws } = this.world;
    if (sends && (state === 'live' || isBack)) {
      const hasPicture = camera && !soundOnly;
      if (hasPicture && draws) this.drew();
      this.sum = { sound: this.sum.sound + 5_000, picture: this.sum.picture + (hasPicture ? 100_000 : 0) };
    }
    return this.sum;
  }
  holdSound(): void {}
  close(): void {
    this.world.open = this.world.open.filter((live) => live !== this);
  }
  ends(): void {
    this.close();
    this.lost();
  }
}

beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

const seconds = (n: number) => vi.advanceTimersByTimeAsync(n * 1000);
const minutes = (n: number) => seconds(n * 60);

async function playing(change: (world: World) => void = () => {}): Promise<World> {
  const world = new World();
  change(world);
  world.session = new Session(world);
  await seconds(3);
  return world;
}

test('from the yes of the server to the picture', async () => {
  const w = await playing((w) => (w.isApproved = false));
  await seconds(30);
  expect(w.views).toEqual(['loading']);
  expect(w.offers).toBe(0);
  expect(w.isSettled).toBe(false);
  w.isApproved = true;
  w.session.approved();
  await seconds(2);
  expect(w.isSettled).toBe(true);
  expect(w.views).toEqual(['loading', 'picture']);
  expect(w.shows).toBe('playing');
});

test('it begins although the phone died right after approving', async () => {
  const w = await playing((w) => (w.isApproved = false));
  w.isApproved = true;
  await seconds(8);
  expect(w.view).toBe('picture');
});

test('nobody approves: the TV is free again after two minutes', async () => {
  const w = await playing((w) => (w.isApproved = false));
  await minutes(1.8);
  expect(w.closed).toBeNull();
  await seconds(20);
  expect(w.closed).toBe(true);
});

test('a hang-up: back at once, without words', async () => {
  const w = await playing();
  for (let n = 0; n < 3; n++) {
    await seconds(10);
    w.hangUp();
    await seconds(2);
  }
  expect(w.views).toEqual(['loading', 'picture']);
  expect(w.offers).toBe(4);
  expect(w.open.length).toBe(1);
});

test('while the server is away it says so and keeps trying, a little less often each time', async () => {
  const w = await playing();
  w.refusesOffers = new Error('503');
  w.isSilent = true;
  w.hangUp();
  await seconds(3);
  expect(w.view).toBe('again');
  expect(w.said).toContain('playing');
  await minutes(3);
  expect(w.offers).toBeGreaterThan(20);
  expect(w.offers).toBeLessThan(60);
  w.refusesOffers = null;
  w.isSilent = false;
  await seconds(8);
  expect(w.view).toBe('picture');
});

test('a dead network shows words within six seconds and a new connection follows', async () => {
  const w = await playing();
  await seconds(10);
  w.sends = false;
  w.isSilent = true;
  await seconds(7);
  expect(w.view).toBe('again');
  await seconds(4);
  expect(w.offers).toBe(2);
  w.sends = true;
  w.isSilent = false;
  await seconds(3);
  expect(w.view).toBe('picture');
});

test('the host pauses: the same connection waits, and nobody reads "connecting again"', async () => {
  const w = await playing();
  w.state = 'paused';
  await minutes(9);
  expect(w.view).toBe('paused');
  expect(w.shows).toBe('paused');
  w.state = 'live';
  await seconds(12);
  expect(w.views).toEqual(['loading', 'picture', 'paused', 'picture']);
  expect(w.offers).toBe(1);
  expect(w.closed).toBeNull();
});

test('a pause without an end closes the page after twenty minutes', async () => {
  const w = await playing();
  w.state = 'paused';
  await minutes(19);
  expect(w.closed).toBeNull();
  await minutes(2);
  expect(w.closed).toBe(true);
});

test('a host who sends nothing causes no storm, and no words', async () => {
  const w = await playing((w) => (w.takes = 1_000));
  w.sends = false;
  await minutes(8);
  // After 5 s, and then 10, 20, 40 and 60 s apart.
  expect(w.offers).toBeLessThanOrEqual(12);
  w.sends = true;
  await minutes(1);
  expect(w.view).toBe('picture');
  const before = w.offers;
  w.sends = false;
  await seconds(8);
  expect(w.offers).toBe(before + 1);
  expect(w.views).toEqual(['loading', 'picture']);
});

test('after a pause the picture is back with the host, not with the next question', async () => {
  const w = await playing();
  w.state = 'paused';
  await minutes(1);
  expect(w.view).toBe('paused');
  // The server notices it a little later.
  const asked = w.said.length;
  w.isBack = true;
  await seconds(2.1);
  expect(w.view).toBe('picture');
  await seconds(10);
  expect(w.said.length - asked).toBeLessThanOrEqual(3);
  w.state = 'live';
  await minutes(1);
  expect(w.views).toEqual(['loading', 'picture', 'paused', 'picture']);
  expect(w.offers).toBe(1);
  // And the next pause is one again.
  w.isBack = false;
  w.state = 'paused';
  await seconds(12);
  expect(w.view).toBe('paused');
});

test('the camera is off, or a shared screen stands still: the last picture stays, also after a cut', async () => {
  const w = await playing();
  await seconds(10);
  w.camera = false;
  await minutes(5);
  w.hangUp();
  await minutes(30);
  expect(w.views).toEqual(['loading', 'picture']);
  expect(w.shows).toBe('playing');
  expect(w.offers).toBe(2);
  expect(w.closed).toBeNull();
});

test('the camera is off from the start: the sound is enough, until there is a picture', async () => {
  const w = await playing((w) => (w.camera = false));
  await seconds(4);
  expect(w.view).toBe('sound');
  await minutes(60);
  expect(w.shows).toBe('playing');
  w.camera = true;
  await seconds(2);
  expect(w.views).toEqual(['loading', 'sound', 'picture']);
  expect(w.offers).toBe(1);
});

test('pictures that come but are not drawn: another connection, less often each time', async () => {
  const w = await playing();
  await seconds(10);
  w.draws = false;
  await seconds(12);
  expect(w.offers).toBe(2);
  await minutes(10);
  expect(w.offers).toBeLessThan(16);
  w.draws = true;
  await seconds(2);
  expect(w.view).toBe('picture');
});

test('a hidden page draws nothing, and that is no fault', async () => {
  const w = await playing((w) => (w.camera = true));
  await seconds(5);
  w.draws = false;
  w.session.visible(false);
  await seconds(9);
  expect(w.offers).toBe(1);
});

test('a TV that corrects its clock notices nothing, and still notices a dead line', async () => {
  for (const hours of [1, -1]) {
    const w = await playing((w) => (w.isApproved = false));
    vi.setSystemTime(Date.now() + hours * 3_600_000);
    await seconds(20);
    expect(w.closed).toBeNull();
    w.isApproved = true;
    await seconds(20);
    expect(w.view).toBe('picture');
    vi.setSystemTime(Date.now() + hours * 3_600_000);
    w.sends = false;
    await seconds(12);
    expect(w.offers).toBe(2);
  }
});

test('sound only: no picture is waited for, and a muted host is no fault', async () => {
  const w = await playing((w) => (w.soundOnly = true));
  expect(w.view).toBe('sound');
  expect(w.shows).toBe('playing');
  await minutes(15);
  w.sends = false;
  await minutes(11);
  expect(w.views).toEqual(['loading', 'sound']);
  expect(w.closed).toBeNull();
  expect(w.offers).toBeLessThan(15);
  w.hangUp();
  await seconds(5);
  expect(w.view).toBe('sound');
});

test('OBS takes over from the phone, and the phone comes back', async () => {
  const w = await playing();
  w.way = 'none';
  await seconds(12);
  expect(w.view).toBe('cannot');
  expect(w.shows).toBe('cannot');
  expect(w.open.length).toBe(0);
  w.way = 'live';
  await seconds(12);
  expect(w.view).toBe('picture');
  w.way = 'none';
  await minutes(11);
  expect(w.closed).toBe(true);
});

test('not knowing the way starts nothing and stops nothing', async () => {
  const w = await playing((w) => (w.way = null));
  await seconds(20);
  expect(w.offers).toBe(0);
  w.way = 'live';
  await seconds(5);
  expect(w.view).toBe('picture');
  w.way = null;
  await minutes(2);
  expect(w.view).toBe('picture');
  expect(w.offers).toBe(1);
});

test('the person sends another broadcast', async () => {
  const w = await playing();
  w.stream = 's2';
  await seconds(12);
  expect(w.views).toEqual(['loading', 'picture', 'loading', 'picture']);
  expect(w.open.length).toBe(1);
});

test.each(['stopped', 'no_access', 'ended'] as const)('%s ends it, with words and for good', async (why) => {
  for (const how of ['refuses', 'refusesOffers'] as const) {
    const w = await playing();
    w[how] = new Final(why);
    w.hangUp();
    await seconds(12);
    expect(w.view).toBe(`over: ${why}`);
    await seconds(6);
    expect(w.closed).toBe(false);
    const { offers, said } = w;
    const asked = said.length;
    await minutes(5);
    expect([w.offers, w.said.length]).toEqual([offers, asked]);
  }
});

test('the phone says goodbye: the server hears it', async () => {
  const w = await playing();
  w.session.bye();
  await seconds(1);
  expect(w.closed).toBe(true);
  expect(w.open.length).toBe(0);
});

test('switched off: it hangs up, tries nothing, and is back when the TV is', async () => {
  const w = await playing();
  w.session.standby(true);
  await seconds(60);
  expect(w.open.length).toBe(0);
  expect(w.offers).toBe(1);
  expect(w.shows).toBe('away');
  w.session.standby(false);
  await seconds(3);
  expect(w.view).toBe('picture');
  w.session.standby(true);
  await minutes(2.1);
  expect(w.closed).toBe(true);
});

test('another input counts after ten seconds, a menu of the TV does not', async () => {
  const w = await playing();
  w.session.visible(false);
  await seconds(8);
  w.session.visible(true);
  await seconds(8);
  expect(w.offers).toBe(1);
  w.session.visible(false);
  await seconds(12);
  expect(w.shows).toBe('away');
  expect(w.open.length).toBe(0);
  w.session.visible(true);
  await seconds(3);
  expect(w.view).toBe('picture');
});

test('ten minutes without a connection free the TV', async () => {
  const w = await playing();
  w.refusesOffers = new Error('503');
  w.stands = false;
  w.hangUp();
  await minutes(9);
  expect(w.closed).toBeNull();
  await minutes(1.5);
  expect(w.closed).toBe(true);
});

test('a connection that ends at once is no reason to hurry', async () => {
  const w = await playing((w) => (w.sends = false));
  for (let n = 0; n < 60; n++) {
    w.hangUp();
    await seconds(1);
  }
  expect(w.offers).toBeLessThan(30);
});

test('nor is one that ends at once after a silence, or one that brings a little each time', async () => {
  for (const sends of [false, true]) {
    const w = await playing((w) => (w.sends = sends));
    w.sends = false;
    await seconds(20);
    w.sends = sends;
    const before = w.offers;
    for (let n = 0; n < 40; n++) {
      w.hangUp();
      await seconds(1.5);
    }
    // The server allows twenty a minute.
    expect(w.offers - before).toBeLessThan(20);
  }
});

test('failures of long ago do not slow down the next connection', async () => {
  for (const soundOnly of [false, true]) {
    const w = await playing((w) => (w.soundOnly = soundOnly));
    for (let n = 0; n < 10; n++) {
      w.refusesOffers = new Error('503');
      w.hangUp();
      await seconds(2);
      w.refusesOffers = null;
      await seconds(60);
    }
    w.refusesOffers = new Error('503');
    w.hangUp();
    await seconds(0.1);
    w.refusesOffers = null;
    const before = w.offers;
    await seconds(0.6);
    expect(w.offers).toBe(before + 1);
  }
});

test('an evening of three hours', async () => {
  const w = await playing();
  for (let n = 0; n < 18; n++) {
    await minutes(10);
    w.hangUp();
  }
  await seconds(5);
  expect(w.views).toEqual(['loading', 'picture']);
  expect(w.offers).toBe(19);
  expect(w.closed).toBeNull();
});
