import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { MMError, type JoinStreamResponse } from "../../types";
import { StreamViewer, MOVE_REJOIN_DELAYS_MS } from "../StreamViewer";
import {
  RECONNECT_DELAYS_MS,
  StreamReconnectError,
  SwitchOfferError,
  refusalOf,
  withJitter,
} from "../reconnect";
import { SWITCH_DISCONNECT_GRACE_MS } from "../SwitchViewer";

/**
 * What a viewer does when its mm-switch connection is lost while the stream
 * may still be live. Only the network edges are faked: the PeerConnection,
 * the offer POST and the join call.
 */

const JOIN: JoinStreamResponse = {
  sfuUrl: "wss://sfu.example",
  sfuToken: "sfu-token",
  participantId: "p1",
  switchUrl: "https://switch.example",
  switchSourceId: "stream-1",
  switchViewerId: "viewer-1",
  switchViewerToken: "token-1",
};
const FRESH: JoinStreamResponse = {
  ...JOIN,
  switchViewerId: "viewer-2",
  switchViewerToken: "token-2",
};
const GRANT = { grantId: "g1" };

/** How the switch answers one offer. */
interface Answer {
  status?: number;
  body?: unknown;
  /** The request itself fails, as without a network. */
  offline?: boolean;
  /** No answer ever comes. */
  hang?: boolean;
  /** RTP packets that arrive (default 10). 0 = answered without a picture. */
  packets?: number;
  /** The programme is held: the switch says so when the channel opens. */
  paused?: boolean;
}

interface Connection {
  stream: MediaStream;
  closed: boolean;
  state(s: string): void;
  say(msg: Record<string, string>): void;
  hangUp(): void;
}

function fakeSwitch(answers: Answer[] = []) {
  const connections: Connection[] = [];
  const offers: Record<string, unknown>[] = [];
  const answerOf = (n: number): Answer => answers[n] ?? {};

  const factory = (): RTCPeerConnection => {
    const n = connections.length;
    const stream = { id: `ms-${n}` } as unknown as MediaStream;
    const channel = {
      onopen: null as ((ev: Event) => void) | null,
      onmessage: null as ((ev: MessageEvent) => void) | null,
      onclose: null as ((ev: Event) => void) | null,
    };
    const pc = {
      iceGatheringState: "complete",
      connectionState: "new",
      localDescription: null as unknown,
      ontrack: null as ((ev: unknown) => void) | null,
      onconnectionstatechange: null as ((ev: unknown) => void) | null,
      createDataChannel: () => channel,
      addTransceiver: () => ({}),
      createOffer: async () => ({ type: "offer", sdp: "o" }),
      async setLocalDescription(d: unknown) {
        pc.localDescription = d;
      },
      async setRemoteDescription() {
        // The answer names the tracks whether or not media follows.
        pc.ontrack?.({ track: { kind: "video" }, streams: [stream] });
        connection.state("connected");
        channel.onopen?.(new Event("open"));
        if (answerOf(n).paused) connection.say({ type: "paused", reason: "host" });
      },
      async getStats() {
        const packetsReceived = answerOf(n).packets ?? 10;
        return new Map([["v", { type: "inbound-rtp", kind: "video", packetsReceived }]]);
      },
      addEventListener() {},
      removeEventListener() {},
      close() {
        connection.closed = true;
      },
    };
    const connection: Connection = {
      stream,
      closed: false,
      state(s) {
        pc.connectionState = s;
        pc.onconnectionstatechange?.({});
      },
      say(msg) {
        channel.onmessage?.({ data: JSON.stringify(msg) } as MessageEvent);
      },
      hangUp() {
        channel.onclose?.(new Event("close"));
      },
    };
    connections.push(connection);
    return pc as unknown as RTCPeerConnection;
  };

  const fetchFn = vi.fn(async (_url: string, init: { body: string }) => {
    const answer = answerOf(offers.length);
    offers.push(JSON.parse(init.body) as Record<string, unknown>);
    if (answer.offline) throw new TypeError("Failed to fetch");
    if (answer.hang) return new Promise<Response>(() => {});
    const body = answer.body ?? { answer: { type: "answer", sdp: "a" } };
    return new Response(typeof body === "string" ? body : JSON.stringify(body), {
      status: answer.status ?? 200,
    });
  });

  return {
    connections,
    offers,
    options: {
      switchPeerConnectionFactory: factory,
      switchFetch: fetchFn as unknown as typeof fetch,
    },
  };
}

const apiError = (status: number, code: string) =>
  new MMError("unknown", status, `refused: ${code}`, null, {}, code);

async function watching(
  answers: Answer[],
  opts: { grant?: typeof GRANT; rejoin?: (() => Promise<JoinStreamResponse>) | null } = {},
) {
  const net = fakeSwitch(answers);
  const rejoin = vi.fn(opts.rejoin ?? (async () => FRESH));
  const v = new StreamViewer({
    ...net.options,
    ...(opts.rejoin === null ? {} : { rejoin }),
  });
  await v.connect(JOIN, opts.grant);
  const events: string[] = [];
  const errors: Error[] = [];
  for (const name of [
    "moved", "lost", "reconnecting", "reconnected", "disconnected", "paused", "resumed", "error",
    "full", "ended",
  ] as const) {
    v.on(name, (e: unknown) => {
      events.push(name);
      if (name === "error") errors.push(e as Error);
    });
  }
  return { ...net, v, rejoin, events, errors };
}

/** Lose connection `c` for good: the browser gives it up after the grace. */
async function drop(c: Connection) {
  c.state("disconnected");
  await vi.advanceTimersByTimeAsync(SWITCH_DISCONNECT_GRACE_MS);
}
/** Until the first try after a loss. */
const firstTry = () => run(RECONNECT_DELAYS_MS[0]);
const last = (events: string[]) => events[events.length - 1];
const run = (ms: number) => vi.advanceTimersByTimeAsync(ms);
const LONG = 15 * 60_000;

beforeEach(() => {
  vi.useFakeTimers();
  vi.spyOn(Math, "random").mockReturnValue(0);
});
afterEach(() => {
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("a short network drop", () => {
  it("that heals by itself keeps the connection", async () => {
    const t = await watching([]);
    t.connections[0].state("disconnected");
    expect(t.events).toEqual(["reconnecting"]);
    await run(SWITCH_DISCONNECT_GRACE_MS - 1);
    t.connections[0].state("connected");
    await run(LONG);

    expect(t.events).toEqual(["reconnecting", "reconnected"]);
    expect(t.offers).toHaveLength(1);
    expect(t.connections[0].closed).toBe(false);
  });

  it("that does not heal makes a new offer with the same join, so the seat is kept", async () => {
    const t = await watching([], { grant: GRANT });
    await drop(t.connections[0]);
    await firstTry();

    expect(t.events).toEqual(["reconnecting", "lost", "reconnected"]);
    expect(t.rejoin).not.toHaveBeenCalled();
    expect(t.offers[1]).toEqual(t.offers[0]);
    expect(t.connections[0].closed).toBe(true);
    expect(t.v.mediaStream).toBe(t.connections[1].stream);
  });

  it("does not wait when the browser says the connection failed", async () => {
    const t = await watching([]);
    t.connections[0].state("failed");
    await firstTry();
    expect(t.events).toEqual(["lost", "reconnecting", "reconnected"]);
    expect(t.offers).toHaveLength(2);
  });

  it("tries at once when the browser is online again", async () => {
    const online = new EventTarget();
    vi.stubGlobal("addEventListener", online.addEventListener.bind(online));
    vi.stubGlobal("removeEventListener", online.removeEventListener.bind(online));
    const t = await watching([{}, { offline: true }, { offline: true }, { offline: true }]);
    await drop(t.connections[0]);
    await firstTry();
    await run(RECONNECT_DELAYS_MS[1] + RECONNECT_DELAYS_MS[2]);
    expect(t.offers).toHaveLength(4);
    online.dispatchEvent(new Event("online"));
    await run(0);
    expect(last(t.events)).toBe("reconnected");
    vi.unstubAllGlobals();
  });

  it("without a rejoin callback ends in disconnected, as before", async () => {
    const t = await watching([], { rejoin: null });
    await drop(t.connections[0]);
    await run(LONG);
    expect(t.events).toEqual(["reconnecting", "lost", "disconnected"]);
    expect(t.offers).toHaveLength(1);
  });
});

describe("the viewer token has ended", () => {
  it("fetches one fresh join after a 401, at once", async () => {
    const t = await watching([{}, { status: 401 }], { grant: GRANT });
    await drop(t.connections[0]);
    await firstTry();
    expect(t.rejoin).toHaveBeenCalledTimes(1);
    expect(t.offers[2].id).toBe("viewer-2");
    expect(t.events).toEqual(["reconnecting", "lost", "reconnected"]);
  });

  it("keeps the fresh join, and its seat, for the tries that follow", async () => {
    const t = await watching([{}, { status: 401 }, { status: 503 }, { status: 503 }]);
    await drop(t.connections[0]);
    await run(LONG);
    expect(last(t.events)).toBe("reconnected");
    expect(t.rejoin).toHaveBeenCalledTimes(1);
    expect(t.offers.slice(2).map((o) => o.id)).toEqual(["viewer-2", "viewer-2", "viewer-2"]);
  });

  it("treats a 401 for the fresh join as a refusal", async () => {
    const t = await watching([{}, { status: 401 }, { status: 401 }]);
    await drop(t.connections[0]);
    await run(LONG);
    expect(t.rejoin).toHaveBeenCalledTimes(1);
    expect(t.offers).toHaveLength(3);
    expect(t.events).toEqual(["reconnecting", "lost", "disconnected", "error"]);
  });
});

describe("mm-switch was restarted", () => {
  it("keeps trying with growing delays while it is away", async () => {
    const away = { status: 502, body: "Bad Gateway" };
    // A proxy without a backend answers a plain 404: not a refusal.
    const gone = { status: 404, body: "404 page not found" };
    // Nor is an error of mm-switch itself, which has no API code.
    const unknown = { status: 404, body: { error: "source not found" } };
    const t = await watching([{}, { offline: true }, away, gone, unknown]);
    await drop(t.connections[0]);
    await firstTry();
    for (let i = 1; i <= 4; i++) {
      expect(t.offers).toHaveLength(i + 1);
      await run(RECONNECT_DELAYS_MS[i] - 1);
      expect(t.offers).toHaveLength(i + 1);
      await run(1);
    }
    expect(t.events).toEqual(["reconnecting", "lost", "reconnected"]);
  });

  it("does not take an answer without media for a working connection", async () => {
    const t = await watching([{}, { packets: 0 }]);
    const tracks: unknown[] = [];
    t.v.on("switchTrack", (e) => tracks.push(e.mediaStream));
    await drop(t.connections[0]);
    await run(5_000);
    expect(t.events).toEqual(["reconnecting", "lost"]);
    await run(LONG);
    expect(t.events).toEqual(["reconnecting", "lost", "reconnected"]);
    expect(t.connections[1].closed).toBe(true);
    // The page never got the empty stream: its last picture stayed.
    expect(tracks).toEqual([t.connections[2].stream]);
  });

  it("does not wait for ever for an offer that is not answered", async () => {
    const t = await watching([{}, { hang: true }]);
    await drop(t.connections[0]);
    await run(LONG);
    expect(t.events).toEqual(["reconnecting", "lost", "reconnected"]);
  });

  it("a try that is lost again is one failed try, not an end", async () => {
    const t = await watching([{}, { packets: 0 }], { grant: GRANT });
    await drop(t.connections[0]);
    await firstTry();
    t.connections[1].hangUp();
    expect(t.events).toEqual(["reconnecting", "lost"]);
    await run(LONG);
    expect(t.events).toEqual(["reconnecting", "lost", "reconnected"]);
    expect(t.offers).toHaveLength(3);
  });

  it("stops after the last try with one error", async () => {
    const t = await watching([{}, ...Array(40).fill({ status: 503 })]);
    await drop(t.connections[0]);
    await run(LONG);
    expect(t.offers).toHaveLength(1 + RECONNECT_DELAYS_MS.length);
    expect(t.events).toEqual(["reconnecting", "lost", "disconnected", "error"]);
    expect((t.errors[0] as StreamReconnectError).reason).toBe("gave-up");
  });
});

describe("paused", () => {
  it("is announced and is not a loss", async () => {
    const t = await watching([]);
    t.connections[0].say({ type: "paused", source: "stream-1", reason: "host" });
    await run(LONG);
    t.connections[0].say({ type: "resumed", source: "stream-1" });
    expect(t.events).toEqual(["paused", "resumed"]);
    expect(t.offers).toHaveLength(1);
  });

  it("counts as reconnected although no media flows", async () => {
    const t = await watching([{}, { packets: 0, paused: true }]);
    await drop(t.connections[0]);
    await run(500);
    expect(t.events).toEqual(["reconnecting", "lost", "paused", "reconnected"]);
  });

  it("is over when the viewer comes back to a running stream", async () => {
    const t = await watching([]);
    t.connections[0].say({ type: "paused", source: "stream-1", reason: "host" });
    await drop(t.connections[0]);
    await firstTry();
    expect(t.events).toEqual(["paused", "reconnecting", "lost", "resumed", "reconnected"]);
  });
});

describe("the server hangs up without a reason", () => {
  it("a share-link viewer reconnects", async () => {
    const t = await watching([], { grant: GRANT });
    t.connections[0].hangUp();
    await firstTry();
    expect(t.events).toEqual(["lost", "reconnecting", "reconnected"]);
  });

  it("a member does not: another tab may hold the seat", async () => {
    const t = await watching([]);
    t.connections[0].hangUp();
    await run(LONG);
    expect(t.events).toEqual(["disconnected"]);
    expect(t.offers).toHaveLength(1);
  });

  it("a member does after a network drop", async () => {
    const t = await watching([]);
    t.connections[0].state("disconnected");
    t.connections[0].hangUp();
    await firstTry();
    expect(t.events).toEqual(["reconnecting", "lost", "reconnected"]);
  });

  it("but an announced end is an end, also during a drop", async () => {
    const t = await watching([], { grant: GRANT });
    t.connections[0].state("disconnected");
    t.connections[0].say({ type: "ended", source: "stream-1" });
    t.connections[0].hangUp();
    await run(LONG);
    expect(t.events).toEqual(["reconnecting", "ended", "disconnected"]);
    expect(t.offers).toHaveLength(1);
  });
});

describe("no free seat", () => {
  const full = { status: 409, body: { error: "MM_ROOM_FULL", message: "no" } };

  it("asks again every 30 seconds and comes back when a seat is free", async () => {
    const t = await watching([{}, full, full]);
    await drop(t.connections[0]);
    await firstTry();
    expect(t.events).toEqual(["reconnecting", "lost", "full"]);
    await run(29_900);
    expect(t.offers).toHaveLength(2);
    await run(100);
    expect(t.offers).toHaveLength(3);
    await run(30_000);
    expect(t.offers).toHaveLength(4);
    expect(t.events).toEqual(["reconnecting", "lost", "full", "reconnected"]);
  });

  it("stops after two minutes, also when the join itself says so", async () => {
    const t = await watching([{}, { status: 401 }], {
      rejoin: async () => {
        throw apiError(409, "MM_ROOM_FULL");
      },
    });
    await drop(t.connections[0]);
    await run(2 * 60_000);
    expect(t.events).toEqual(["reconnecting", "lost", "full", "disconnected", "error"]);
    expect(t.errors[0]).toMatchObject({ reason: "full", status: 409 });
    const asked = t.rejoin.mock.calls.length;
    expect(asked).toBeGreaterThanOrEqual(3);
    expect(asked).toBeLessThanOrEqual(5);
    await run(LONG);
    expect(t.rejoin).toHaveBeenCalledTimes(asked);
  });
});

describe("a refusal is never retried", () => {
  it.each([
    [403, "MM_FORBIDDEN", "refused"],
    [404, "MM_NOT_FOUND", "refused"],
    [402, "MM_CONTENT_GATED", "refused"],
    [402, "MM_PAYMENT_REQUIRED", "payment"],
  ] as const)("offer answered %i %s", async (status, code, reason) => {
    const t = await watching([{}, { status, body: { error: code, message: "no" } }]);
    await drop(t.connections[0]);
    await run(LONG);
    expect(t.offers).toHaveLength(2);
    expect(t.rejoin).not.toHaveBeenCalled();
    expect(t.events).toEqual(["reconnecting", "lost", "disconnected", "error"]);
    expect(t.errors[0]).toMatchObject({ reason, status, serverCode: code });
  });

  it("a refused fresh join", async () => {
    const t = await watching([{}, { status: 401 }], {
      rejoin: async () => {
        throw apiError(404, "MM_NOT_FOUND");
      },
    });
    await drop(t.connections[0]);
    await run(LONG);
    expect(t.rejoin).toHaveBeenCalledTimes(1);
    expect(t.errors[0]).toMatchObject({ reason: "refused", status: 404 });
  });

  it("a refused join after a move", async () => {
    const t = await watching([], {
      rejoin: async () => {
        throw apiError(403, "MM_FORBIDDEN");
      },
    });
    t.connections[0].say({ type: "move", source: "stream-1", reason: "drain" });
    await run(LONG);
    expect(t.rejoin).toHaveBeenCalledTimes(1);
    expect(t.events).toEqual(["moved", "reconnecting", "disconnected", "error"]);
  });

  it("an ended stream is an end, not an error", async () => {
    const t = await watching([{}, { status: 410, body: { error: "MM_STREAM_ENDED" } }]);
    await drop(t.connections[0]);
    await run(LONG);
    expect(t.offers).toHaveLength(2);
    expect(t.events).toEqual(["reconnecting", "lost", "ended", "disconnected"]);
  });

  it("but a busy server is asked again, after the wait it names", async () => {
    let calls = 0;
    const t = await watching([{}, { status: 401 }], {
      rejoin: async () => {
        if (++calls === 1) throw new MMError("rate_limited", 429, "slow down", 9_000);
        return FRESH;
      },
    });
    await drop(t.connections[0]);
    await firstTry();
    await run(8_999);
    expect(t.rejoin).toHaveBeenCalledTimes(1);
    await run(1);
    expect(last(t.events)).toBe("reconnected");
  });
});

describe("leaving", () => {
  it("disconnect() during a drop stops everything and is announced once", async () => {
    const t = await watching([]);
    t.connections[0].state("disconnected");
    await t.v.disconnect();
    await run(LONG);
    expect(t.events).toEqual(["reconnecting", "disconnected"]);
    expect(t.offers).toHaveLength(1);
  });

  it("disconnect() between two tries stops the tries", async () => {
    const t = await watching([{}, { status: 503 }]);
    await drop(t.connections[0]);
    await firstTry();
    await t.v.disconnect();
    await run(LONG);
    expect(t.events).toEqual(["reconnecting", "lost", "disconnected"]);
    expect(t.offers).toHaveLength(2);
  });

  it("a connection that never came up is an error, not a reconnect", async () => {
    const net = fakeSwitch();
    const rejoin = vi.fn(async () => FRESH);
    const v = new StreamViewer({
      ...net.options,
      switchPeerConnectionFactory: (() => {
        const pc = net.options.switchPeerConnectionFactory() as unknown as Record<string, unknown>;
        const answered = pc.setRemoteDescription as () => Promise<void>;
        // The answer names the track, but the network never connects.
        pc.setRemoteDescription = async () => {
          const c = net.connections[net.connections.length - 1];
          const state = c.state;
          c.state = () => {};
          await answered();
          c.state = state;
        };
        return pc as unknown as RTCPeerConnection;
      }) as () => RTCPeerConnection,
      rejoin,
    });
    const events: string[] = [];
    await v.connect(JOIN);
    v.on("reconnecting", () => events.push("reconnecting"));
    v.on("disconnected", () => events.push("disconnected"));
    v.on("error", () => events.push("error"));
    net.connections[0].state("failed");
    await run(LONG);
    expect(events).toEqual(["disconnected", "error"]);
    expect(rejoin).not.toHaveBeenCalled();
  });
});

describe("helpers", () => {
  it("the viewers of a restarted server come back spread over 3 seconds", async () => {
    vi.mocked(Math.random).mockReturnValue(0.999);
    const t = await watching([]);
    await drop(t.connections[0]);
    await run(2_900);
    expect(t.offers).toHaveLength(1);
    await run(100);
    expect(t.offers).toHaveLength(2);
  });

  it("jitter only ever adds, and spreads the first try too", () => {
    vi.mocked(Math.random).mockReturnValue(0.999);
    for (const ms of [0, 1_000, 30_000]) {
      expect(withJitter(ms)).toBeGreaterThan(ms);
      expect(withJitter(ms)).toBeLessThanOrEqual(ms + Math.max(500, ms * 0.3));
    }
  });

  it("delays grow and cover a restart", () => {
    for (const delays of [MOVE_REJOIN_DELAYS_MS, RECONNECT_DELAYS_MS]) {
      expect([...delays].sort((a, b) => a - b)).toEqual([...delays]);
    }
    expect(RECONNECT_DELAYS_MS.reduce((a, b) => a + b, 0)).toBeGreaterThanOrEqual(120_000);
  });

  it("reads a refusal from the status and the server's code", () => {
    expect(refusalOf(new Error("network"))).toBeNull();
    expect(refusalOf(new SwitchOfferError(404, null))).toBeNull();
    expect(refusalOf(new SwitchOfferError(404, "MM_NOT_FOUND"))).toBe("refused");
    for (const s of [408, 429, 500, 501, 502, 503, 504]) {
      expect(refusalOf(new SwitchOfferError(s, null))).toBeNull();
    }
  });
});
