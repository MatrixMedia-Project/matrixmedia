import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import type { JoinStreamResponse, TurnCredentials } from "../../types";

// ---------------------------------------------------------------------------
// Mock livekit-client. The factory is hoisted above all module-level code, so
// everything it references must be defined inside it. We attach the spies and
// the FakeRoom class to the mocked module so the tests can reach them after
// importing livekit-client.
// ---------------------------------------------------------------------------

vi.mock("livekit-client", () => {
  const connectMock = vi.fn().mockResolvedValue(undefined);
  const disconnectMock = vi.fn().mockResolvedValue(undefined);

  class FakeRoom {
    handlers: Record<string, Array<(...a: unknown[]) => void>> = {};
    state = "connected";
    remoteParticipants = new Map();
    options: unknown;
    constructor(options?: unknown) {
      this.options = options;
    }
    on(event: string, cb: (...a: unknown[]) => void) {
      (this.handlers[event] ||= []).push(cb);
      return this;
    }
    off(event: string, cb: (...a: unknown[]) => void) {
      this.handlers[event] = (this.handlers[event] || []).filter((h) => h !== cb);
      return this;
    }
    emit(event: string, ...args: unknown[]) {
      (this.handlers[event] || []).forEach((h) => h(...args));
    }
    setE2EEEnabled(_enabled: boolean) {
      return Promise.resolve();
    }
    connect(url: string, token: string) {
      return connectMock(url, token);
    }
    disconnect() {
      this.state = "disconnected";
      return disconnectMock();
    }
  }

  return {
    Room: FakeRoom,
    RoomEvent: {
      TrackSubscribed: "trackSubscribed",
      TrackUnsubscribed: "trackUnsubscribed",
      Connected: "connected",
      Disconnected: "disconnected",
      Reconnecting: "reconnecting",
      Reconnected: "reconnected",
    },
    Track: {
      Kind: { Audio: "audio", Video: "video" },
      Source: { Camera: "camera", Microphone: "microphone", ScreenShare: "screen_share" },
    },
    ConnectionState: { Disconnected: "disconnected", Connected: "connected" },
    ExternalE2EEKeyProvider: class {
      setKey() {
        return Promise.resolve();
      }
    },
    // expose spies for assertions
    __connectMock: connectMock,
    __disconnectMock: disconnectMock,
  };
});

import * as LK from "livekit-client";
import {
  StreamViewer,
  MOVE_REJOIN_DELAYS_MS,
  MOVE_REJOIN_STABLE_MS,
} from "../StreamViewer";

// eslint-disable-next-line @typescript-eslint/no-explicit-any
const lk = LK as any;
const connectMock = lk.__connectMock as ReturnType<typeof vi.fn>;
const disconnectMock = lk.__disconnectMock as ReturnType<typeof vi.fn>;

interface FakeRoomLike {
  handlers: Record<string, Array<(...a: unknown[]) => void>>;
  emit(event: string, ...args: unknown[]): void;
}

const JOIN: JoinStreamResponse = {
  sfuUrl: "wss://sfu.example",
  sfuToken: "viewer-token",
  participantId: "p1",
};

const JOIN_E2EE: JoinStreamResponse = {
  ...JOIN,
  e2ee: {
    enabled: true,
    algorithm: "aes-gcm",
    keyId: "k",
    keyGeneration: 0,
    keyB64: btoa("0123456789abcdef0123456789abcdef"),
  },
};

function fakeVideoTrack() {
  return {
    kind: "video",
    mediaStream: { id: "ms-video" } as unknown as MediaStream,
    attach: vi.fn(),
    detach: vi.fn(() => []),
  };
}

/** A video track as `ontrack` hands it over: no packet has arrived yet. */
const videoTrack = () =>
  Object.assign(new EventTarget(), { kind: "video", muted: true });

describe("StreamViewer", () => {
  beforeEach(() => {
    connectMock.mockClear();
    disconnectMock.mockClear();
  });

  it("connect() constructs a Room and connects with the SFU url + token from the join result", async () => {
    const v = new StreamViewer();
    await v.connect(JOIN);
    expect(connectMock).toHaveBeenCalledTimes(1);
    expect(connectMock).toHaveBeenCalledWith("wss://sfu.example", "viewer-token");
  });

  it("registers a TrackSubscribed handler and exposes the subscribed track's MediaStream", async () => {
    const v = new StreamViewer();
    await v.connect(JOIN);
    const room = v.room as unknown as FakeRoomLike;
    expect(room.handlers["trackSubscribed"]?.length).toBeGreaterThan(0);

    expect(v.mediaStream).toBeNull();
    const track = fakeVideoTrack();
    room.emit("trackSubscribed", track, { source: "camera" }, { identity: "host" });
    expect(v.mediaStream).toBe(track.mediaStream);
  });

  it("emits a 'track' event when a track is subscribed", async () => {
    const v = new StreamViewer();
    await v.connect(JOIN);
    const room = v.room as unknown as FakeRoomLike;
    const onTrack = vi.fn();
    v.on("track", onTrack);
    room.emit("trackSubscribed", fakeVideoTrack(), { source: "camera" }, { identity: "host" });
    expect(onTrack).toHaveBeenCalledTimes(1);
  });

  it("emits a 'connected' event after connect()", async () => {
    const v = new StreamViewer();
    const onConnected = vi.fn();
    v.on("connected", onConnected);
    await v.connect(JOIN);
    expect(onConnected).toHaveBeenCalledTimes(1);
  });

  it("surfaces reconnecting/reconnected events from the Room", async () => {
    const v = new StreamViewer();
    await v.connect(JOIN);
    const room = v.room as unknown as FakeRoomLike;
    const onReconnecting = vi.fn();
    const onReconnected = vi.fn();
    v.on("reconnecting", onReconnecting);
    v.on("reconnected", onReconnected);
    room.emit("reconnecting");
    room.emit("reconnected");
    expect(onReconnecting).toHaveBeenCalledTimes(1);
    expect(onReconnected).toHaveBeenCalledTimes(1);
  });

  it("off() removes a listener", async () => {
    const v = new StreamViewer();
    await v.connect(JOIN);
    const room = v.room as unknown as FakeRoomLike;
    const onTrack = vi.fn();
    v.on("track", onTrack);
    v.off("track", onTrack);
    room.emit("trackSubscribed", fakeVideoTrack(), { source: "camera" }, {});
    expect(onTrack).not.toHaveBeenCalled();
  });

  it("connect() to an E2EE stream without an e2eeWorker rejects mentioning e2eeWorker", async () => {
    const v = new StreamViewer();
    await expect(v.connect(JOIN_E2EE)).rejects.toThrow(/e2eeWorker/);
    expect(connectMock).not.toHaveBeenCalled();
  });

  it("connect() to an E2EE stream with an e2eeWorker reaches room.connect()", async () => {
    const worker = {} as unknown as Worker;
    const v = new StreamViewer({ e2eeWorker: worker });
    await v.connect(JOIN_E2EE);
    expect(connectMock).toHaveBeenCalledTimes(1);
    expect(connectMock).toHaveBeenCalledWith("wss://sfu.example", "viewer-token");
  });

  it("disconnect() calls room.disconnect() and emits 'disconnected'", async () => {
    const v = new StreamViewer();
    await v.connect(JOIN);
    const onDisc = vi.fn();
    v.on("disconnected", onDisc);
    await v.disconnect();
    expect(disconnectMock).toHaveBeenCalledTimes(1);
    expect(onDisc).toHaveBeenCalledTimes(1);
  });

  it("detaches all Room listeners on disconnect() (no leak)", async () => {
    const v = new StreamViewer();
    await v.connect(JOIN);
    const room = v.room as unknown as FakeRoomLike;
    expect(room.handlers["disconnected"]?.length ?? 0).toBeGreaterThan(0);
    await v.disconnect();
    expect(room.handlers["disconnected"]?.length ?? 0).toBe(0);
    expect(room.handlers["trackSubscribed"]?.length ?? 0).toBe(0);
    expect(room.handlers["reconnecting"]?.length ?? 0).toBe(0);
  });

  it("emits 'disconnected' exactly once across a server drop then disconnect()", async () => {
    const v = new StreamViewer();
    await v.connect(JOIN);
    const room = v.room as unknown as FakeRoomLike;
    const onDisc = vi.fn();
    v.on("disconnected", onDisc);
    room.emit("disconnected"); // LiveKit-initiated drop
    await v.disconnect(); // app cleanup afterwards
    expect(onDisc).toHaveBeenCalledTimes(1);
  });

  it("prefers the video track's MediaStream over a later audio track", async () => {
    const v = new StreamViewer();
    await v.connect(JOIN);
    const room = v.room as unknown as FakeRoomLike;
    const video = { kind: "video", mediaStream: { id: "v" } };
    const audio = { kind: "audio", mediaStream: { id: "a" } };
    room.emit("trackSubscribed", video, { source: "camera" }, {});
    room.emit("trackSubscribed", audio, { source: "microphone" }, {});
    expect(v.mediaStream).toBe(video.mediaStream);
  });

  it("clears mediaStream when the exposed track is unsubscribed", async () => {
    const v = new StreamViewer();
    await v.connect(JOIN);
    const room = v.room as unknown as FakeRoomLike;
    const video = { kind: "video", mediaStream: { id: "v" } };
    room.emit("trackSubscribed", video, { source: "camera" }, {});
    expect(v.mediaStream).toBe(video.mediaStream);
    room.emit("trackUnsubscribed", video);
    expect(v.mediaStream).toBeNull();
  });
});

describe("StreamViewer switch transport selection", () => {
  beforeEach(() => {
    connectMock.mockClear();
    disconnectMock.mockClear();
  });

  const JOIN_SWITCH: JoinStreamResponse = {
    ...JOIN,
    switchUrl: "https://web.example",
    switchSourceId: "stream-ads-free-123",
    switchViewerId: "viewer-123-admin",
    switchViewerToken: "viewer-hmac",
  };

  function fakePc() {
    const pc = {
      iceGatheringState: "complete",
      connectionState: "new",
      localDescription: null as unknown,
      ontrack: null as ((ev: unknown) => void) | null,
      onconnectionstatechange: null as ((ev: unknown) => void) | null,
      channel: {
        onopen: null,
        onmessage: null,
        onclose: null,
      } as Record<string, unknown>,
      createDataChannel() {
        return this.channel;
      },
      addTransceiver() {
        return {};
      },
      createOffer() {
        return Promise.resolve({ type: "offer", sdp: "o" });
      },
      setLocalDescription(d: unknown) {
        pc.localDescription = d;
        return Promise.resolve();
      },
      setRemoteDescription() {
        this.connectionState = "connected";
        this.onconnectionstatechange?.({});
        return Promise.resolve();
      },
      addEventListener() {},
      removeEventListener() {},
      close() {},
    };
    return pc;
  }

  const okFetch = () =>
    vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      json: () => Promise.resolve({ answer: { type: "answer", sdp: "a" } }),
    }) as unknown as typeof fetch;

  it("prefers mm-switch when the join carries switch credentials", async () => {
    const pc = fakePc();
    const v = new StreamViewer({
      switchPeerConnectionFactory: () => pc as unknown as RTCPeerConnection,
      switchFetch: okFetch(),
    });
    const onSwitchTrack = vi.fn();
    v.on("switchTrack", onSwitchTrack);
    const p = v.connect(JOIN_SWITCH);
    await vi.waitFor(() => expect(pc.ontrack).toBeTypeOf("function"));
    const stream = { id: "ms" } as unknown as MediaStream;
    pc.ontrack?.({ track: videoTrack(), streams: [stream] });
    await p;
    expect(onSwitchTrack).toHaveBeenCalledTimes(1);
    expect(v.mediaStream).toBe(stream);
    expect(connectMock).not.toHaveBeenCalled();
  });

  it("a disconnect while waiting for TURN credentials connects nothing, LiveKit included", async () => {
    let release: ((t: TurnCredentials) => void) | undefined;
    const factory = vi.fn(() => fakePc() as unknown as RTCPeerConnection);
    const v = new StreamViewer({
      switchPeerConnectionFactory: factory,
      switchFetch: okFetch(),
      turnCredentials: () =>
        new Promise<TurnCredentials>((resolve) => {
          release = resolve;
        }),
    });
    const connecting = v.connect(JOIN_SWITCH);
    await vi.waitFor(() => expect(release).toBeTypeOf("function"));
    await v.disconnect();
    release!({ urls: ["turn:media.example.org:3478"], username: "u", credential: "c", ttlSecs: 60 });
    await expect(connecting).rejects.toThrow(/disconnected while connecting/);
    expect(factory).not.toHaveBeenCalled();
    expect(connectMock).not.toHaveBeenCalled();
  });

  it("falls back to LiveKit when the switch offer fails", async () => {
    const pc = fakePc();
    const badFetch = vi.fn().mockResolvedValue({ ok: false, status: 401 }) as unknown as typeof fetch;
    const v = new StreamViewer({
      switchPeerConnectionFactory: () => pc as unknown as RTCPeerConnection,
      switchFetch: badFetch,
    });
    await v.connect(JOIN_SWITCH);
    expect(connectMock).toHaveBeenCalledTimes(1);
  });

  it("never uses switch for E2EE streams", async () => {
    const pc = fakePc();
    const v = new StreamViewer({
      e2eeWorker: {} as unknown as Worker,
      switchPeerConnectionFactory: () => pc as unknown as RTCPeerConnection,
      switchFetch: okFetch(),
    });
    await v.connect({ ...JOIN_SWITCH, e2ee: JOIN_E2EE.e2ee });
    expect(pc.ontrack).toBeNull();
    expect(connectMock).toHaveBeenCalledTimes(1);
  });
});

// ---------------------------------------------------------------------------
// mm-switch "move": a node lets its viewers go while the stream is still live
// (a relay is drained, or relay delivery stops). The viewer must join again
// by itself and land on the node the fresh join names — not end up
// disconnected, and not treat the hangup as the broadcast ending.
// ---------------------------------------------------------------------------

describe("StreamViewer follows an mm-switch move", () => {
  beforeEach(() => {
    connectMock.mockClear();
    disconnectMock.mockClear();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  /** The relay the viewer starts on. */
  const JOIN_A: JoinStreamResponse = {
    ...JOIN,
    switchUrl: "https://relay-a.example",
    switchSourceId: "stream-123",
    switchViewerId: "viewer-a",
    switchViewerToken: "token-a",
  };
  /** What a fresh join answers after the move: the node that has the stream. */
  const JOIN_B: JoinStreamResponse = {
    ...JOIN,
    switchUrl: "https://origin.example",
    switchSourceId: "stream-123",
    switchViewerId: "viewer-b",
    switchViewerToken: "token-b",
  };

  /** One viewer connection, with the node's side of the control channel. */
  interface NodeConnection {
    stream: MediaStream;
    closed: boolean;
    /** The node says "move", then hangs up (programme_move.go). */
    move(): void;
    /** The node says "ended", then hangs up (Viewer.EndProgramme). */
    end(): void;
    /** The node hangs up with no message at all. */
    hangUp(): void;
    /** The network goes: the browser finds out by itself. */
    loseNetwork(): void;
  }

  interface Offer {
    url: string;
    authorization: string | undefined;
    body: Record<string, unknown>;
  }

  /**
   * Fake mm-switch nodes: every PeerConnection the viewer opens (in order)
   * and every offer it POSTs. Each answered connection opens the control
   * channel and serves one video track. `offerStatuses[n]` is the HTTP
   * status of the n-th offer (default 200); a connection listed in
   * `withoutMedia` is answered but never serves a track; `holdOffer(n)` may
   * return a promise the n-th offer waits on before it is answered.
   */
  function fakeNodes(
    offerStatuses: number[] = [],
    opts: {
      withoutMedia?: number[];
      holdOffer?: (n: number) => Promise<void> | undefined;
    } = {},
  ) {
    const connections: NodeConnection[] = [];
    const offers: Offer[] = [];

    const factory = (): RTCPeerConnection => {
      const index = connections.length;
      const stream = { id: `ms-${index}` } as unknown as MediaStream;
      const channel: {
        onopen: ((ev: Event) => void) | null;
        onmessage: ((ev: MessageEvent) => void) | null;
        onclose: ((ev: Event) => void) | null;
      } = { onopen: null, onmessage: null, onclose: null };
      const say = (msg: Record<string, string>) =>
        channel.onmessage?.({ data: JSON.stringify(msg) } as MessageEvent);
      const hangUp = () => channel.onclose?.(new Event("close"));
      const connection: NodeConnection = {
        stream,
        closed: false,
        move() {
          say({ type: "move", source: "stream-123", reason: "drain" });
          hangUp();
        },
        end() {
          say({ type: "ended", source: "stream-123" });
          hangUp();
        },
        hangUp,
        loseNetwork() {
          pc.connectionState = "disconnected";
          pc.onconnectionstatechange?.({});
        },
      };
      const pc = {
        iceGatheringState: "complete",
        connectionState: "new",
        localDescription: null as unknown,
        ontrack: null as ((ev: unknown) => void) | null,
        onconnectionstatechange: null as ((ev: unknown) => void) | null,
        createDataChannel: () => channel,
        addTransceiver: () => ({}),
        createOffer: () => Promise.resolve({ type: "offer", sdp: "o" }),
        setLocalDescription(d: unknown) {
          pc.localDescription = d;
          return Promise.resolve();
        },
        setRemoteDescription() {
          pc.connectionState = "connected";
          pc.onconnectionstatechange?.({});
          channel.onopen?.(new Event("open"));
          if (!opts.withoutMedia?.includes(index)) {
            pc.ontrack?.({ track: videoTrack(), streams: [stream] });
          }
          return Promise.resolve();
        },
        addEventListener() {},
        removeEventListener() {},
        close() {
          connection.closed = true;
        },
      };
      connections.push(connection);
      return pc as unknown as RTCPeerConnection;
    };

    const fetchFn = vi.fn(
      async (url: string, init: { headers: Record<string, string>; body: string }) => {
        offers.push({
          url,
          authorization: init.headers.Authorization,
          body: JSON.parse(init.body) as Record<string, unknown>,
        });
        const status = offerStatuses[offers.length - 1] ?? 200;
        await opts.holdOffer?.(offers.length - 1);
        return {
          ok: status === 200,
          status,
          json: async () => ({ answer: { type: "answer", sdp: "a" } }),
        };
      },
    );

    return {
      connections,
      offers,
      factory,
      fetchFn: fetchFn as unknown as typeof fetch,
    };
  }

  /** Record, in order, the lifecycle events a consumer would see. */
  function record(v: StreamViewer): string[] {
    const events: string[] = [];
    const names = ["moved", "dropped", "reconnecting", "reconnected", "disconnected", "error"] as const;
    for (const name of names) {
      v.on(name, () => {
        events.push(name);
      });
    }
    return events;
  }

  /** Let every pending promise chain run; fires fake timers that are due now. */
  const settle = () => vi.advanceTimersByTimeAsync(0);

  it("rejoins exactly once on a move, on the node the fresh join names, with no disconnect", async () => {
    const net = fakeNodes();
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    const events = record(v);

    net.connections[0].move();
    await vi.waitFor(() => expect(events).toContain("reconnected"));

    expect(rejoin).toHaveBeenCalledTimes(1);
    expect(net.offers.map((o) => o.url)).toEqual([
      "https://relay-a.example/api/viewers/offer",
      "https://origin.example/api/viewers/offer",
    ]);
    // The second offer carries the FRESH join's credentials. (Derived from
    // the fixture: a literal bearer string would trip secret redaction.)
    expect(net.offers[1].authorization).toBe(`Bearer ${JOIN_B.switchViewerToken}`);
    expect(net.offers[1].body).toEqual({
      id: "viewer-b",
      offer: { type: "offer", sdp: "o" },
      source_id: "stream-123",
    });
    expect(events).toEqual(["moved", "reconnecting", "reconnected"]);
    expect(net.connections[0].closed).toBe(true);
    expect(v.mediaStream).toBe(net.connections[1].stream);
    expect(connectMock).not.toHaveBeenCalled();
  });

  it("fetches a fresh TURN credential for every mm-switch connection, move rejoins included", async () => {
    const net = fakeNodes();
    const configs: RTCConfiguration[] = [];
    let minted = 0;
    const turnCredentials = vi.fn(async () => {
      minted += 1;
      return {
        urls: ["turn:media.example.org:3478"],
        username: `expiry-${minted}:opaque`,
        credential: `hmac-${minted}`,
        ttlSecs: 600,
      };
    });
    const v = new StreamViewer({
      switchPeerConnectionFactory: (config) => {
        configs.push(config);
        return net.factory();
      },
      switchFetch: net.fetchFn,
      rejoin: vi.fn().mockResolvedValue(JOIN_B),
      turnCredentials,
    });
    await v.connect(JOIN_A);
    const events = record(v);

    net.connections[0].move();
    await vi.waitFor(() => expect(events).toContain("reconnected"));

    expect(turnCredentials).toHaveBeenCalledTimes(2);
    const turnOf = (c: RTCConfiguration) =>
      (c.iceServers ?? []).find((s) => s.credential !== undefined);
    expect(configs.map((c) => turnOf(c)?.username)).toEqual([
      "expiry-1:opaque",
      "expiry-2:opaque",
    ]);
  });

  it("without a TURN provider every mm-switch connection is STUN only", async () => {
    const net = fakeNodes();
    const configs: RTCConfiguration[] = [];
    const v = new StreamViewer({
      switchPeerConnectionFactory: (config) => {
        configs.push(config);
        return net.factory();
      },
      switchFetch: net.fetchFn,
    });
    await v.connect(JOIN_A);
    expect(configs).toHaveLength(1);
    const urls = (configs[0].iceServers ?? []).flatMap((s) => [s.urls].flat());
    expect(urls.length).toBeGreaterThan(0);
    for (const u of urls) expect(u).toMatch(/^stuns?:/);
  });

  it("a share-link viewer's rejoin offers with the same grant and the fresh viewer token", async () => {
    const net = fakeNodes();
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A, { grantId: "grant-1", accessToken: "paywall-proof" });
    const events = record(v);

    net.connections[0].move();
    await vi.waitFor(() => expect(events).toContain("reconnected"));

    expect(rejoin).toHaveBeenCalledTimes(1);
    expect(net.offers[1].body).toEqual({
      id: "viewer-b",
      offer: { type: "offer", sdp: "o" },
      source_id: "stream-123",
      grant_id: "grant-1",
      viewer_token: JOIN_B.switchViewerToken,
      access_token: "paywall-proof",
    });
  });

  // Not rejoined by itself after "dropped" either: somebody with the same broadcast in two tabs
  // would throw themselves out of one with the other, again and again.
  it.each([
    ["an ended message", (c: NodeConnection) => c.end(), ["disconnected"]],
    ["a hangup with no message", (c: NodeConnection) => c.hangUp(), ["disconnected", "dropped"]],
    ["a lost network", (c: NodeConnection) => c.loseNetwork(), ["disconnected", "dropped"]],
  ])("%s disconnects and is never rejoined", async (_name, endIt, expected) => {
    vi.useFakeTimers();
    const net = fakeNodes();
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    const events = record(v);

    endIt(net.connections[0]);
    // Long enough for every backoff a wrongly started rejoin would use.
    await vi.advanceTimersByTimeAsync(60_000);

    expect(events).toEqual(expected);
    expect(rejoin).not.toHaveBeenCalled();
    expect(net.connections).toHaveLength(1);
    expect(net.connections[0].closed).toBe(true);
  });

  it("reconnect() after a drop goes on with a fresh join, also called from the dropped listener", async () => {
    vi.useFakeTimers();
    const net = fakeNodes();
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A, { grantId: "grant-1" });
    const events = record(v);
    let back: Promise<void> | undefined;
    v.on("dropped", () => (back = v.reconnect()));

    net.connections[0].hangUp();
    await settle();
    await back;

    expect(rejoin).toHaveBeenCalledTimes(1);
    expect(net.offers[1].url).toBe("https://origin.example/api/viewers/offer");
    expect(net.offers[1].body).toMatchObject({ id: "viewer-b", grant_id: "grant-1" });
    expect(v.mediaStream).toBe(net.connections[1].stream);
    expect(events).toEqual(["disconnected", "dropped"]);
  });

  it("reconnect() rejects with the server's refusal, or when the node does not take the viewer, and never tries LiveKit", async () => {
    vi.useFakeTimers();
    const net = fakeNodes([200, 503]);
    const refusal = new Error("stream not found");
    const rejoin = vi.fn().mockRejectedValueOnce(refusal).mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    net.connections[0].hangUp();
    await settle();

    await expect(v.reconnect()).rejects.toBe(refusal);
    await expect(v.reconnect()).rejects.toThrow(/HTTP 503/);
    expect(connectMock).not.toHaveBeenCalled();
    // And a later try can still work.
    await v.reconnect();
    expect(v.mediaStream).toBe(net.connections[2].stream);
  });

  it("disconnect() while reconnect() asks: nothing is connected any more", async () => {
    vi.useFakeTimers();
    const net = fakeNodes();
    let answer!: (join: JoinStreamResponse) => void;
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin: () => new Promise((resolve) => (answer = resolve)),
    });
    await v.connect(JOIN_A);
    net.connections[0].hangUp();
    await settle();
    const back = expect(v.reconnect()).rejects.toThrow(/disconnected/);
    await settle();
    await v.disconnect();
    answer(JOIN_B);
    await back;
    expect(net.connections).toHaveLength(1);
  });

  it("says nothing of a drop when the caller disconnects, or before anything played", async () => {
    vi.useFakeTimers();
    const net = fakeNodes([], { withoutMedia: [1] });
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
    });
    const events = record(v);
    await v.connect(JOIN_A);
    await v.disconnect();
    expect(events).toEqual(["disconnected"]);

    // The second connection is answered, plays nothing, and is hung up on: a failed connect.
    connectMock.mockRejectedValueOnce(new Error("no LiveKit here"));
    const failed = expect(v.connect(JOIN_A)).rejects.toThrow(/before media arrived/);
    await settle();
    net.connections[1].hangUp();
    await failed;
    expect(events).not.toContain("dropped");
  });

  it("after a move, the new connection ending is a real end: no second rejoin", async () => {
    vi.useFakeTimers();
    const net = fakeNodes();
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    const events = record(v);
    net.connections[0].move();
    await settle();
    expect(events).toEqual(["moved", "reconnecting", "reconnected"]);

    net.connections[1].end();
    await vi.advanceTimersByTimeAsync(60_000);

    expect(events).toEqual(["moved", "reconnecting", "reconnected", "disconnected"]);
    expect(rejoin).toHaveBeenCalledTimes(1);
    expect(net.connections).toHaveLength(2);
  });

  it("with no rejoin callback a move is surfaced as moved, then disconnected", async () => {
    const net = fakeNodes();
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
    });
    await v.connect(JOIN_A);
    const events = record(v);

    net.connections[0].move();
    await vi.waitFor(() => expect(events).toContain("disconnected"));

    expect(events).toEqual(["moved", "disconnected"]);
    expect(net.connections).toHaveLength(1);
    expect(net.connections[0].closed).toBe(true);
  });

  it("retries a failed fresh join after a backoff", async () => {
    vi.useFakeTimers();
    const net = fakeNodes();
    const rejoin = vi
      .fn()
      .mockRejectedValueOnce(new Error("join: HTTP 503"))
      .mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    const events = record(v);

    net.connections[0].move();
    await settle();
    // The first try is immediate and failed; the second waits its backoff.
    expect(rejoin).toHaveBeenCalledTimes(1);
    expect(events).toEqual(["moved", "reconnecting"]);
    await vi.advanceTimersByTimeAsync(MOVE_REJOIN_DELAYS_MS[1] - 1);
    expect(rejoin).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1);

    expect(rejoin).toHaveBeenCalledTimes(2);
    expect(events).toEqual(["moved", "reconnecting", "reconnected"]);
    expect(v.mediaStream).toBe(net.connections[1].stream);
  });

  it("retries on mm-switch when the node refuses the offer: no LiveKit fallback, no error surfaced", async () => {
    vi.useFakeTimers();
    // Offer 1 (first join) is fine; offer 2 hits a node that no longer has
    // the stream; offer 3 is fine.
    const net = fakeNodes([200, 404, 200]);
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    const events = record(v);

    net.connections[0].move();
    await vi.advanceTimersByTimeAsync(MOVE_REJOIN_DELAYS_MS[1]);

    expect(rejoin).toHaveBeenCalledTimes(2);
    expect(net.offers).toHaveLength(3);
    // On a switch-native server the LiveKit room is empty: falling back
    // would "succeed" and strand the viewer without media.
    expect(connectMock).not.toHaveBeenCalled();
    expect(events).toEqual(["moved", "reconnecting", "reconnected"]);
    expect(v.mediaStream).toBe(net.connections[2].stream);
  });

  it("follows a node that keeps moving it only a bounded number of times, then gives up", async () => {
    vi.useFakeTimers();
    const net = fakeNodes();
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    const events = record(v);
    const errors: Error[] = [];
    v.on("error", (e) => errors.push(e));

    // Every node the viewer lands on moves it again straight away.
    for (let i = 0; i < MOVE_REJOIN_DELAYS_MS.length; i++) {
      net.connections[i].move();
      await vi.advanceTimersByTimeAsync(MOVE_REJOIN_DELAYS_MS[i]);
      expect(net.connections).toHaveLength(i + 2);
    }
    net.connections[net.connections.length - 1].move();
    await vi.advanceTimersByTimeAsync(60_000);

    expect(rejoin).toHaveBeenCalledTimes(MOVE_REJOIN_DELAYS_MS.length);
    expect(net.connections).toHaveLength(MOVE_REJOIN_DELAYS_MS.length + 1);
    expect(events.slice(-4)).toEqual(["moved", "reconnecting", "disconnected", "error"]);
    expect(errors).toHaveLength(1);
    expect(errors[0].message).toMatch(/moved/i);
    expect(v.mediaStream).toBeNull();
  });

  it("gives up with one error after every try failed", async () => {
    vi.useFakeTimers();
    const net = fakeNodes();
    const rejoin = vi.fn().mockRejectedValue(new Error("join: HTTP 404"));
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    const events = record(v);
    const errors: Error[] = [];
    v.on("error", (e) => errors.push(e));

    net.connections[0].move();
    await vi.advanceTimersByTimeAsync(60_000);

    expect(rejoin).toHaveBeenCalledTimes(MOVE_REJOIN_DELAYS_MS.length);
    expect(events).toEqual(["moved", "reconnecting", "disconnected", "error"]);
    expect(errors).toHaveLength(1);
    expect(errors[0].message).toContain("join: HTTP 404");
  });

  it("a connection that stayed up starts the next move with a fresh budget", async () => {
    vi.useFakeTimers();
    const net = fakeNodes();
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    net.connections[0].move();
    await settle();
    expect(net.connections).toHaveLength(2);

    await vi.advanceTimersByTimeAsync(MOVE_REJOIN_STABLE_MS + 1);
    net.connections[1].move();
    await settle();

    // Immediate again: no backoff carried over from the earlier move.
    expect(rejoin).toHaveBeenCalledTimes(2);
    expect(net.connections).toHaveLength(3);
  });

  it("disconnect() while a rejoin is pending cancels it and reports disconnected once", async () => {
    vi.useFakeTimers();
    const net = fakeNodes();
    const rejoin = vi
      .fn()
      .mockRejectedValueOnce(new Error("join: HTTP 503"))
      .mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    const events = record(v);
    net.connections[0].move();
    await settle();
    expect(events).toEqual(["moved", "reconnecting"]);

    await v.disconnect();
    await vi.advanceTimersByTimeAsync(60_000);

    expect(rejoin).toHaveBeenCalledTimes(1);
    expect(net.connections).toHaveLength(1);
    expect(events).toEqual(["moved", "reconnecting", "disconnected"]);
  });

  it("disconnect() while the fresh join is still being fetched opens no new connection", async () => {
    vi.useFakeTimers();
    const net = fakeNodes();
    let answerJoin: (join: JoinStreamResponse) => void = () => {};
    const rejoin = vi.fn(
      () =>
        new Promise<JoinStreamResponse>((resolve) => {
          answerJoin = resolve;
        }),
    );
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    const events = record(v);
    net.connections[0].move();
    await settle();
    expect(rejoin).toHaveBeenCalledTimes(1);

    await v.disconnect();
    answerJoin(JOIN_B);
    await vi.advanceTimersByTimeAsync(60_000);

    expect(net.connections).toHaveLength(1);
    expect(net.offers).toHaveLength(1);
    expect(events).toEqual(["moved", "reconnecting", "disconnected"]);
    expect(rejoin).toHaveBeenCalledTimes(1);
  });

  it("disconnect() while a rejoin is attaching tears the new connection down", async () => {
    vi.useFakeTimers();
    let answerSecondOffer: () => void = () => {};
    const net = fakeNodes([], {
      holdOffer: (n) =>
        n === 1
          ? new Promise<void>((resolve) => {
              answerSecondOffer = resolve;
            })
          : undefined,
    });
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    const events = record(v);
    net.connections[0].move();
    await settle();
    // The rejoin's offer is on the wire, not answered yet.
    expect(net.offers).toHaveLength(2);

    await v.disconnect();
    answerSecondOffer();
    await vi.advanceTimersByTimeAsync(60_000);

    expect(net.connections[1].closed).toBe(true);
    expect(events).toEqual(["moved", "reconnecting", "disconnected"]);
    expect(rejoin).toHaveBeenCalledTimes(1);
    expect(v.mediaStream).toBeNull();
  });

  it("the stream ending while the rejoin attaches stops the rejoin", async () => {
    vi.useFakeTimers();
    // The node the fresh join names answers, but the broadcast ends before
    // it serves any media.
    const net = fakeNodes([], { withoutMedia: [1] });
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    const events = record(v);
    net.connections[0].move();
    await settle();
    expect(net.connections).toHaveLength(2);

    net.connections[1].end();
    await vi.advanceTimersByTimeAsync(60_000);

    expect(events).toEqual(["moved", "reconnecting", "disconnected"]);
    expect(rejoin).toHaveBeenCalledTimes(1);
    expect(net.connections).toHaveLength(2);
    expect(connectMock).not.toHaveBeenCalled();
  });

  it("a move before the new node served media fails that try; the next try follows", async () => {
    vi.useFakeTimers();
    const net = fakeNodes([], { withoutMedia: [1] });
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    const events = record(v);
    net.connections[0].move();
    await settle();
    expect(net.connections).toHaveLength(2);

    // The node picked first is itself being emptied.
    net.connections[1].move();
    await vi.advanceTimersByTimeAsync(MOVE_REJOIN_DELAYS_MS[1]);

    // One follow, two tries — not a second follow stacked on the first.
    expect(events).toEqual(["moved", "reconnecting", "reconnected"]);
    expect(rejoin).toHaveBeenCalledTimes(2);
    expect(net.connections).toHaveLength(3);
    expect(net.connections[1].closed).toBe(true);
    expect(v.mediaStream).toBe(net.connections[2].stream);
  });

  it("a reconnecting listener that disconnects makes no join call", async () => {
    vi.useFakeTimers();
    const net = fakeNodes();
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    const events = record(v);
    v.on("reconnecting", () => void v.disconnect());

    net.connections[0].move();
    await vi.advanceTimersByTimeAsync(60_000);

    // A join takes a viewer seat on the server: none for a viewer that left.
    expect(rejoin).not.toHaveBeenCalled();
    expect(net.connections).toHaveLength(1);
    expect(events).toEqual(["moved", "reconnecting", "disconnected"]);
  });

  it("a connect() from outside starts with a fresh budget", async () => {
    vi.useFakeTimers();
    const net = fakeNodes();
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    // Spend every try: each node the viewer lands on moves it on at once.
    for (let i = 0; i < MOVE_REJOIN_DELAYS_MS.length; i++) {
      net.connections[i].move();
      await vi.advanceTimersByTimeAsync(MOVE_REJOIN_DELAYS_MS[i]);
    }
    net.connections[net.connections.length - 1].move();
    await settle();
    expect(rejoin).toHaveBeenCalledTimes(MOVE_REJOIN_DELAYS_MS.length);
    expect(v.mediaStream).toBeNull();

    // The app connects again by itself, well inside the "stable" window,
    // and that node is drained too.
    await v.connect(JOIN_A);
    const events = record(v);
    net.connections[net.connections.length - 1].move();
    await settle();

    expect(rejoin).toHaveBeenCalledTimes(MOVE_REJOIN_DELAYS_MS.length + 1);
    expect(events).toEqual(["moved", "reconnecting", "reconnected"]);
  });

  it("a fresh join without switch credentials is a failed try, not a LiveKit connect", async () => {
    vi.useFakeTimers();
    const net = fakeNodes();
    // JOIN carries no mm-switch fields. The viewer was on mm-switch, where
    // the LiveKit room is empty: connecting there would look like success.
    const rejoin = vi.fn().mockResolvedValueOnce(JOIN).mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    const events = record(v);

    net.connections[0].move();
    await settle();
    expect(connectMock).not.toHaveBeenCalled();
    expect(events).toEqual(["moved", "reconnecting"]);
    await vi.advanceTimersByTimeAsync(MOVE_REJOIN_DELAYS_MS[1]);

    expect(rejoin).toHaveBeenCalledTimes(2);
    expect(connectMock).not.toHaveBeenCalled();
    expect(events).toEqual(["moved", "reconnecting", "reconnected"]);
    expect(v.mediaStream).toBe(net.connections[1].stream);
  });

  it("a moved listener that disconnects stops the rejoin before it starts", async () => {
    vi.useFakeTimers();
    const net = fakeNodes();
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const v = new StreamViewer({
      switchPeerConnectionFactory: net.factory,
      switchFetch: net.fetchFn,
      rejoin,
    });
    await v.connect(JOIN_A);
    const events = record(v);
    v.on("moved", () => void v.disconnect());

    net.connections[0].move();
    await vi.advanceTimersByTimeAsync(60_000);

    expect(rejoin).not.toHaveBeenCalled();
    expect(net.connections).toHaveLength(1);
    expect(net.connections[0].closed).toBe(true);
    expect(events).toEqual(["moved", "disconnected"]);
  });
});
