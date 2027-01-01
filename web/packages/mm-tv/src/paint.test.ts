import { expect, test } from 'vitest';
import { Pacer, type Picture } from './paint';

/** Pictures that come, and what stands on the screen at each beat. */
function run({ fps, beat, seconds, jitter = 0, from = 0, drift = 0, count = Infinity }: {
  fps: number; beat: number; seconds: number; jitter?: number; from?: number; drift?: number; count?: number;
}) {
  const open = new Set<number>();
  let came = 0;
  let next = 0;
  let closed = 0;
  const pacer = new Pacer<Picture & { n: number }>();
  const spacing = 1000 / fps;
  // A fixed series, so that every run is the same.
  let seed = 7;
  const random = () => (seed = (seed * 16807) % 2147483647) / 2147483647;
  const comes = Array.from({ length: Math.min(count, Math.floor((seconds * 1000) / spacing)) }, (_, n) => ({
    n, made: n * spacing, at: n * spacing * (1 + drift) + from + random() * jitter,
  })).sort((a, b) => a.at - b.at || a.n - b.n);
  const drawn: { n: number; at: number; late: number }[] = [];
  for (let now = 0; now < seconds * 1000; now += beat) {
    while (comes[next] && comes[next]!.at <= now) {
      const { n, made } = comes[next++]!;
      open.add(n);
      came++;
      pacer.came({ n, timestamp: made * 1000, close: () => { open.delete(n); closed++; } }, now);
    }
    const picture = pacer.next(now, beat);
    if (picture) {
      drawn.push({ n: picture.n, at: now, late: now - picture.n * spacing });
      picture.close();
    }
  }
  const settled = drawn.filter((d) => d.at > 1000);
  const gaps = settled.slice(1).map((d, i) => d.at - settled[i]!.at);
  const skipped = settled.slice(1).reduce((sum, d, i) => sum + (d.n - settled[i]!.n - 1), 0);
  return { drawn, gaps, skipped, open, came: () => came, closed: () => closed, pacer };
}

const THIRTY = 1000 / 30;
const SIXTY = 1000 / 60;

test('a screen that beats as often as the host sends shows every picture once', () => {
  for (const from of [0, 5, 16.6, 16.7, 30]) {
    const { gaps, skipped } = run({ fps: 30, beat: THIRTY, seconds: 60, jitter: 12, from });
    expect(skipped, `from ${from}`).toBe(0);
    expect(Math.max(...gaps), `from ${from}`).toBeLessThan(THIRTY * 1.5);
  }
});

test('on a screen with 60 beats each picture stands for two', () => {
  const { gaps, skipped } = run({ fps: 30, beat: SIXTY, seconds: 30, jitter: 8 });
  expect(skipped).toBe(0);
  const even = gaps.filter((gap) => Math.abs(gap - THIRTY) < 1).length;
  expect(even / gaps.length).toBeGreaterThan(0.97);
});

test('a host with 20 pictures a second loses none, and none stands longer than it must', () => {
  const { gaps, skipped } = run({ fps: 20, beat: THIRTY, seconds: 30 });
  expect(skipped).toBe(0);
  expect(Math.max(...gaps)).toBeLessThan(3 * THIRTY - 1);
});

test('one single picture is shown', () => {
  const { drawn } = run({ fps: 30, beat: THIRTY, seconds: 1, count: 1 });
  expect(drawn.map((d) => d.n)).toEqual([0]);
  expect(drawn[0]!.at).toBeLessThan(200);
});

test('the last picture before nothing changes any more is shown', () => {
  expect(run({ fps: 30, beat: SIXTY, seconds: 5, count: 40 }).drawn.pop()!.n).toBe(39);
});

/** As a real TV got them from a real host (1 January 2027): steps of 45 and 21 ms in turn, then some
 *  of 33 and 50. What is taken over for the beat must not add up. */
test('a host who sends unevenly does not put the TV behind', () => {
  for (const hertz of [29.9, 59.94, 50]) {
    const beat = 1000 / hertz;
    const pacer = new Pacer<Picture & { n: number }>();
    const steps = [45, 21, 45, 21, 45, 21, 33, 33, 50, 17, 33, 33, 36, 50];
    let time = 0;
    const comes = Array.from({ length: 9_000 }, (_, n) => ({ n, time: (time += steps[n % steps.length]!) }));
    let next = 0;
    let drawn = 0;
    const held: number[] = [];
    for (let b = 0; b * beat < time; b++) {
      const now = b * beat;
      // The TV is busy when the page opens: the first picture comes late.
      while (now > 250 && comes[next] && comes[next]!.time + 20 <= now) {
        const { n, time: at } = comes[next++]!;
        pacer.came({ n, timestamp: at * 1000, close: () => {} }, Math.max(at + 20, 250));
      }
      if (pacer.next(now, beat)) drawn++;
      if (now > 15_000) held.push(pacer.held);
    }
    expect(Math.max(...held), `${hertz}`).toBeLessThan(200);
    expect(Math.min(...held), `${hertz}`).toBeGreaterThan(50);
    expect(drawn / comes.length, `${hertz}`).toBeGreaterThan(0.97);
  }
});

/** A screen never beats exactly as the host's clock does. */
test('over half an hour the delay stays what it was', () => {
  for (const [fps, hertz] of [[30, 59.94], [30, 29.97], [30, 50], [15, 59.94], [30.002, 60], [29.998, 60]] as const) {
    const { drawn, skipped } = run({ fps, beat: 1000 / hertz, seconds: 1800, jitter: 10 });
    const late = drawn.filter((d) => d.at > 60_000).map((d) => d.late);
    const most = late.reduce((a, b) => Math.max(a, b), 0);
    expect(most, `${fps} on ${hertz}`).toBeLessThan(fps < 20 ? 300 : 220);
    expect(skipped / 1800, `${fps} on ${hertz}`).toBeLessThan(0.1);
  }
});

test('times that jump, ahead or back, hold the picture up only for a moment', () => {
  for (const jump of [-1_900, -500, 500, 1_900, 60_000]) {
    const pacer = new Pacer<Picture>();
    const drawn: number[] = [];
    for (let n = 0; n < 300; n++) {
      const now = n * THIRTY;
      pacer.came({ timestamp: (now + (n > 100 ? jump : 0)) * 1000, close: () => {} }, now);
      if (pacer.next(now, THIRTY)) drawn.push(n);
    }
    const gaps = drawn.slice(1).map((n, i) => n - drawn[i]!);
    expect(Math.max(...gaps), `jump ${jump}`).toBeLessThan(25);
    expect(drawn.filter((n) => n >= 200).length, `jump ${jump}`).toBeGreaterThan(95);
  }
});

test('pictures that nobody fetches do not fill the memory', () => {
  const pacer = new Pacer<Picture>();
  let open = 0;
  let most = 0;
  for (let n = 0; n < 3_000; n++) {
    most = Math.max(most, ++open);
    pacer.came({ timestamp: n * THIRTY * 1000, close: () => open-- }, n * THIRTY);
  }
  expect(most).toBeLessThanOrEqual(21);
  // Somebody looks again: the newest is there, and nothing of what was missed.
  let shown: Picture | null = null;
  for (let n = 0; n < 10; n++) {
    const picture = pacer.next((3_000 + n) * THIRTY, THIRTY);
    picture?.close();
    shown = picture ?? shown;
  }
  expect(shown!.timestamp / 1000).toBeGreaterThan(2_980 * THIRTY);
});

test('clocks that drift apart change the delay, not the evenness', () => {
  for (const drift of [0.001, -0.001]) {
    const { drawn, skipped, gaps } = run({ fps: 30, beat: THIRTY, seconds: 300, jitter: 8, drift });
    expect(skipped, `drift ${drift}`).toBeLessThan(15);
    expect(gaps.filter((gap) => gap > THIRTY * 1.5).length, `drift ${drift}`).toBeLessThan(30);
    const late = drawn.slice(-300).map((d) => d.late - d.n * THIRTY * drift);
    expect(Math.max(...late), `drift ${drift}`).toBeLessThan(300);
  }
});

test('after a stall the delay comes back to what it was', () => {
  const pacer = new Pacer<Picture>();
  let waiting = 0;
  const add = (n: number, now: number) => {
    waiting++;
    pacer.came({ timestamp: n * THIRTY * 1000, close: () => waiting-- }, now);
  };
  let n = 0;
  let worst = 0;
  for (let b = 0; b < 1200; b++) {
    const now = b * THIRTY;
    // Nothing for half a second, then everything at once.
    if (b < 300 || b > 315) while (n <= b) add(n++, now);
    pacer.next(now, THIRTY)?.close();
    if (b > 600) worst = Math.max(worst, waiting);
  }
  expect(worst).toBeLessThanOrEqual(7);
});

test('a break starts over', () => {
  const closed: number[] = [];
  const pacer = new Pacer<Picture>();
  const add = (ms: number, now: number) => pacer.came({ timestamp: ms * 1000, close: () => closed.push(ms) }, now);
  add(0, 0);
  add(33, 33);
  add(90_000, 100);
  expect(closed).toEqual([0, 33]);
  expect(pacer.next(110, THIRTY)).toBeNull();
  expect(pacer.next(230, THIRTY)!.timestamp).toBe(90_000_000);
});

/** A picture that is not closed stays in the TV's memory, and after a few the decoder stops. */
test('every picture is closed once', () => {
  const { open, came, closed, pacer } = run({ fps: 60, beat: THIRTY, seconds: 10, jitter: 20 });
  pacer.startOver();
  expect(open.size).toBe(0);
  expect(closed()).toBe(came());
  expect(came()).toBeGreaterThan(590);
});
