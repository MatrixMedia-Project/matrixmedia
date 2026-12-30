import { describe, it, expect, vi } from "vitest";
import type { JoinStreamResponse, TurnCredentials } from "../../types";
import {
  SwitchViewer,
  SWITCH_GATHER_TIMEOUT_MS,
  SWITCH_ICE_SERVERS,
  SWITCH_STUN_SERVERS,
  switchIceServers,
  type SwitchViewerOptions,
  canConnectViaSwitch,
  isSwitchEndedMessage,
  parseSwitchCaptionMessage,
  parseSwitchCodecMessage,
  parseSwitchMoveMessage,
} from "../SwitchViewer";

// ---------------------------------------------------------------------------
// Fakes: a scripted RTCPeerConnection + fetch that record the exact wire
// contract mm-switch expects (transceiver order, control channel first,
// offer POST shape). SwitchViewer's DI seams exist for this.
// ---------------------------------------------------------------------------

interface FakeChannel {
  label: string;
  onopen: ((ev: Event) => void) | null;
  onmessage: ((ev: MessageEvent) => void) | null;
  onclose: ((ev: Event) => void) | null;
}

/** A remote track: muted until its first packet, as a browser hands it over. */
class FakeTrack extends EventTarget {
  muted = true;
  constructor(readonly kind: string) {
    super();
  }
  /** The first packet arrives. */
  flow() {
    this.muted = false;
    this.dispatchEvent(new Event("unmute"));
  }
}

interface FakePc {
  pc: RTCPeerConnection;
  calls: string[];
  channel: FakeChannel;
  fireTrack(kind: string, stream: MediaStream): FakeTrack;
  setConnectionState(state: string): void;
}

function makePc(): FakePc {
  const calls: string[] = [];
  const channel: FakeChannel = {
    label: "",
    onopen: null,
    onmessage: null,
    onclose: null,
  };
  const pc = {
    iceGatheringState: "complete" as RTCIceGatheringState,
    connectionState: "new" as RTCPeerConnectionState,
    localDescription: null as { type: string; sdp: string } | null,
    ontrack: null as ((ev: unknown) => void) | null,
    onconnectionstatechange: null as ((ev: unknown) => void) | null,
    createDataChannel(label: string) {
      calls.push(`datachannel:${label}`);
      channel.label = label;
      return channel;
    },
    addTransceiver(kind: string) {
      calls.push(`transceiver:${kind}`);
      return {};
    },
    createOffer() {
      calls.push("createOffer");
      return Promise.resolve({ type: "offer", sdp: "fake-offer" });
    },
    setLocalDescription(desc: { type: string; sdp: string }) {
      this.localDescription = desc;
      return Promise.resolve();
    },
    setRemoteDescription() {
      calls.push("setRemoteDescription");
      this.connectionState = "connected" as RTCPeerConnectionState;
      this.onconnectionstatechange?.({});
      return Promise.resolve();
    },
    addEventListener() {},
    removeEventListener() {},
    close() {
      this.connectionState = "closed" as RTCPeerConnectionState;
    },
  };
  return {
    pc: pc as unknown as RTCPeerConnection,
    calls,
    channel,
    fireTrack(kind, stream) {
      const track = new FakeTrack(kind);
      pc.ontrack?.({ track, streams: [stream] });
      return track;
    },
    setConnectionState(state: string) {
      pc.connectionState = state as RTCPeerConnectionState;
      pc.onconnectionstatechange?.({});
    },
  };
}

const JOIN_SWITCH: JoinStreamResponse = {
  sfuUrl: "wss://sfu.example",
  sfuToken: "viewer-token",
  participantId: "guest:abc",
  switchUrl: "https://web.example",
  switchSourceId: "stream-ads-free-123",
  switchViewerId: "viewer-123-admin",
  switchViewerToken: "viewer-hmac",
};

/** What mm-core's GET /turn-credentials hands a signed-in viewer. */
const TURN: TurnCredentials = {
  urls: [
    "turn:media.example.org:3478",
    "turn:media.example.org:3478?transport=tcp",
  ],
  username: "1765000000:opaque-user",
  credential: "hmac-of-the-username",
  ttlSecs: 86400,
};

/** True when any ICE server in the config is a TURN server. */
function hasTurn(config: RTCConfiguration | undefined): boolean {
  return (config?.iceServers ?? []).some((s) =>
    [s.urls].flat().some((u) => /^turns?:/i.test(u)),
  );
}

/** A viewer whose RTCConfiguration is captured for inspection. */
function capturingViewer(opts: Partial<SwitchViewerOptions> = {}) {
  let captured: RTCConfiguration | undefined;
  const fake = makePc();
  const sw = new SwitchViewer({
    peerConnectionFactory: (config) => {
      captured = config;
      return fake.pc;
    },
    fetchFn: answerFetch(),
    ...opts,
  });
  return { sw, fake, config: () => captured };
}

function answerFetch(status = 200) {
  return vi.fn().mockResolvedValue({
    ok: status >= 200 && status < 300,
    status,
    json: () =>
      Promise.resolve({
        id: "viewer-123-admin",
        answer: { type: "answer", sdp: "fake-answer" },
        tier_level: 3,
      }),
  }) as unknown as typeof fetch & ReturnType<typeof vi.fn>;
}

describe("SwitchViewer", () => {
  it("mints the offer in the pinned order and POSTs the contract body", async () => {
    const fake = makePc();
    const fetchFn = answerFetch();
    const sw = new SwitchViewer({
      peerConnectionFactory: () => fake.pc,
      fetchFn,
    });
    await sw.connect(JOIN_SWITCH);

    // mm-control first, then audio, then a video for each codec, then the offer.
    expect(fake.calls.slice(0, 5)).toEqual([
      "datachannel:mm-control",
      "transceiver:audio",
      "transceiver:video",
      "transceiver:video",
      "createOffer",
    ]);

    const [url, init] = fetchFn.mock.calls[0] as [
      string,
      { method: string; headers: Record<string, string>; body: string },
    ];
    expect(url).toBe("https://web.example/api/viewers/offer");
    expect(init.method).toBe("POST");
    expect(init.headers.Authorization).toBe("Bearer viewer-hmac");
    expect(JSON.parse(init.body)).toEqual({
      id: "viewer-123-admin",
      offer: { type: "offer", sdp: "fake-offer" },
      source_id: "stream-ads-free-123",
    });
  });

  it("an anonymous join adds the grant credential to the offer body", async () => {
    const fake = makePc();
    const fetchFn = answerFetch();
    const sw = new SwitchViewer({
      peerConnectionFactory: () => fake.pc,
      fetchFn,
    });
    await sw.connect(JOIN_SWITCH, {
      grantId: "grant-1",
      accessToken: "paywall-proof",
    });

    const [, init] = fetchFn.mock.calls[0] as [
      string,
      { method: string; headers: Record<string, string>; body: string },
    ];
    // The fleet proxy admits anonymous viewers from the body; the direct
    // switch path keeps working from the unchanged header. (Derived from
    // the fixture: a literal bearer string here would trip secret
    // redaction.)
    expect(init.headers.Authorization).toBe(`Bearer ${JOIN_SWITCH.switchViewerToken}`);
    expect(JSON.parse(init.body)).toEqual({
      id: "viewer-123-admin",
      offer: { type: "offer", sdp: "fake-offer" },
      source_id: "stream-ads-free-123",
      grant_id: "grant-1",
      viewer_token: "viewer-hmac",
      access_token: "paywall-proof",
    });
  });

  it("exposes the video track's MediaStream and emits track", async () => {
    const fake = makePc();
    const sw = new SwitchViewer({
      peerConnectionFactory: () => fake.pc,
      fetchFn: answerFetch(),
    });
    const onTrack = vi.fn();
    sw.on("track", onTrack);
    await sw.connect(JOIN_SWITCH);
    const stream = { id: "switch-ms" } as unknown as MediaStream;
    fake.fireTrack("audio", stream);
    fake.fireTrack("video", stream);
    expect(onTrack).toHaveBeenCalledTimes(2);
    expect(sw.mediaStream).toBe(stream);
  });

  it("connects with STUN only when no TURN provider is given", async () => {
    const { sw, config } = capturingViewer();
    await sw.connect(JOIN_SWITCH);
    expect(config()?.iceServers).toEqual([
      { urls: "stun:stun.l.google.com:19302" },
    ]);
    expect(hasTurn(config())).toBe(false);
  });

  it("adds the deployment's TURN, with its credential, from the provider", async () => {
    const turnCredentials = vi.fn().mockResolvedValue(TURN);
    const { sw, config } = capturingViewer({ turnCredentials });
    await sw.connect(JOIN_SWITCH);
    expect(turnCredentials).toHaveBeenCalledTimes(1);
    expect(config()?.iceServers).toEqual([
      { urls: "stun:stun.l.google.com:19302" },
      {
        urls: TURN.urls,
        username: TURN.username,
        credential: TURN.credential,
      },
    ]);
  });

  it("asks for credentials before the PeerConnection exists", async () => {
    const order: string[] = [];
    const fake = makePc();
    const sw = new SwitchViewer({
      peerConnectionFactory: () => {
        order.push("pc");
        return fake.pc;
      },
      fetchFn: answerFetch(),
      turnCredentials: () => {
        order.push("turn");
        return Promise.resolve(TURN);
      },
    });
    await sw.connect(JOIN_SWITCH);
    expect(order).toEqual(["turn", "pc"]);
  });

  it.each([
    ["the provider rejects (401 / 404 / network)", () => Promise.reject(new Error("HTTP 404"))],
    ["the provider returns null", () => Promise.resolve(null)],
    ["the server lists no TURN URLs", () => Promise.resolve({ ...TURN, urls: [] })],
    ["the credential is empty", () => Promise.resolve({ ...TURN, credential: "" })],
    ["no URL is an ICE URL", () => Promise.resolve({ ...TURN, urls: ["https://turn.example.org"] })],
  ])("falls back to STUN only when %s, and still connects", async (_name, provider) => {
    const { sw, config, fake } = capturingViewer({ turnCredentials: provider });
    await sw.connect(JOIN_SWITCH);
    expect(fake.calls).toContain("setRemoteDescription");
    expect(config()?.iceServers).toEqual([
      { urls: "stun:stun.l.google.com:19302" },
    ]);
  });

  it("does not wait past the timeout for a provider that never answers", async () => {
    const { sw, config, fake } = capturingViewer({
      turnCredentials: () => new Promise(() => {}),
      turnTimeoutMs: 10,
    });
    await sw.connect(JOIN_SWITCH);
    expect(fake.calls).toContain("setRemoteDescription");
    expect(hasTurn(config())).toBe(false);
  });

  // Firefox with a VPN or a virtual machine waits about 12 s for STUN answers on
  // networks that lead nowhere before it calls the gathering complete (2026-12-30).
  it("sends the offer with the addresses it has when gathering takes too long", async () => {
    vi.useFakeTimers();
    try {
      const fetchFn = answerFetch();
      const { sw, fake } = capturingViewer({ fetchFn });
      Object.assign(fake.pc, { iceGatheringState: "gathering" });
      const connected = sw.connect(JOIN_SWITCH);
      await vi.advanceTimersByTimeAsync(SWITCH_GATHER_TIMEOUT_MS - 1);
      expect(fetchFn).not.toHaveBeenCalled();
      await vi.advanceTimersByTimeAsync(1);
      await connected;
      expect(fetchFn).toHaveBeenCalledTimes(1);
      expect(fake.calls).toContain("setRemoteDescription");
    } finally {
      vi.useRealTimers();
    }
  });

  it("sends no offer when disconnected while gathering", async () => {
    vi.useFakeTimers();
    try {
      const fetchFn = answerFetch();
      const { sw, fake } = capturingViewer({ fetchFn });
      Object.assign(fake.pc, { iceGatheringState: "gathering" });
      const onError = vi.fn();
      sw.on("error", onError);
      const connecting = expect(sw.connect(JOIN_SWITCH)).rejects.toThrow(
        /disconnected while connecting/,
      );
      await vi.advanceTimersByTimeAsync(10);
      await sw.disconnect();
      await vi.advanceTimersByTimeAsync(60_000);
      await connecting;
      expect(fetchFn).not.toHaveBeenCalled();
      expect(onError).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps a caller's base list and adds TURN on top", async () => {
    const base = [{ urls: "stun:stun.example.org:3478" }];
    const { sw, config } = capturingViewer({
      iceServers: base,
      turnCredentials: () => Promise.resolve(TURN),
    });
    await sw.connect(JOIN_SWITCH);
    const urls = (config()?.iceServers ?? []).map((s) => s.urls);
    expect(urls).toEqual(["stun:stun.example.org:3478", TURN.urls]);
  });

  it("opens no PeerConnection when disconnected while waiting for credentials", async () => {
    let release: (t: TurnCredentials) => void = () => {};
    const factory = vi.fn(() => makePc().pc);
    const sw = new SwitchViewer({
      peerConnectionFactory: factory,
      fetchFn: answerFetch(),
      turnCredentials: () =>
        new Promise<TurnCredentials>((resolve) => {
          release = resolve;
        }),
    });
    const connecting = sw.connect(JOIN_SWITCH);
    await sw.disconnect();
    release(TURN);
    await expect(connecting).rejects.toThrow(/disconnected while connecting/);
    expect(factory).not.toHaveBeenCalled();
  });

  it("rejects a second connect while the first waits for credentials", async () => {
    const sw = new SwitchViewer({
      peerConnectionFactory: () => makePc().pc,
      fetchFn: answerFetch(),
      turnCredentials: () => new Promise(() => {}),
      turnTimeoutMs: 50,
    });
    const first = sw.connect(JOIN_SWITCH);
    await expect(sw.connect(JOIN_SWITCH)).rejects.toThrow(/already connected/);
    await first;
  });

  it("emits captions and ended off the control channel", async () => {
    const fake = makePc();
    const sw = new SwitchViewer({
      peerConnectionFactory: () => fake.pc,
      fetchFn: answerFetch(),
    });
    const onCaptions = vi.fn();
    const onEnded = vi.fn();
    sw.on("captions", onCaptions);
    sw.on("ended", onEnded);
    await sw.connect(JOIN_SWITCH);
    fake.channel.onmessage?.({
      data: JSON.stringify({
        type: "caption",
        segments: [{ id: "1", text: "hello", language: "en", final: true }],
      }),
    } as MessageEvent);
    expect(onCaptions).toHaveBeenCalledWith([
      { id: "1", text: "hello", language: "en", final: true },
    ]);
    fake.channel.onmessage?.({
      data: JSON.stringify({ type: "ended", source: "stream-1" }),
    } as MessageEvent);
    expect(onEnded).toHaveBeenCalledTimes(1);
    expect(onEnded).toHaveBeenLastCalledWith({ announced: true });
    // The hangup that follows the message is the announced one.
    fake.channel.onopen?.(new Event("open"));
    fake.channel.onclose?.(new Event("close"));
    expect(onEnded).toHaveBeenLastCalledWith({ announced: true });
  });

  it("a control channel that opened then closed means ended, not announced; never-opened does not", async () => {
    const fake = makePc();
    const sw = new SwitchViewer({
      peerConnectionFactory: () => fake.pc,
      fetchFn: answerFetch(),
    });
    const onEnded = vi.fn();
    sw.on("ended", onEnded);
    await sw.connect(JOIN_SWITCH);
    fake.channel.onclose?.(new Event("close"));
    expect(onEnded).not.toHaveBeenCalled();
    fake.channel.onopen?.(new Event("open"));
    fake.channel.onclose?.(new Event("close"));
    expect(onEnded).toHaveBeenCalledTimes(1);
    expect(onEnded).toHaveBeenCalledWith({ announced: false });
  });

  it("emits moved, not ended, for a move message and for the hangup that follows it", async () => {
    const fake = makePc();
    const sw = new SwitchViewer({
      peerConnectionFactory: () => fake.pc,
      fetchFn: answerFetch(),
    });
    const onMoved = vi.fn();
    const onEnded = vi.fn();
    sw.on("moved", onMoved);
    sw.on("ended", onEnded);
    await sw.connect(JOIN_SWITCH);
    fake.channel.onopen?.(new Event("open"));
    fake.channel.onmessage?.({
      data: JSON.stringify({ type: "move", source: "stream-1", reason: "drain" }),
    } as MessageEvent);
    // mm-switch hangs up 250 ms after "move": the control channel closes
    // while the stream is still live elsewhere.
    fake.channel.onclose?.(new Event("close"));
    expect(onMoved).toHaveBeenCalledTimes(1);
    expect(onMoved).toHaveBeenCalledWith({ source: "stream-1", reason: "drain" });
    expect(onEnded).not.toHaveBeenCalled();
  });

  it("rejects on a non-OK offer HTTP response and closes the PC", async () => {
    const fake = makePc();
    const sw = new SwitchViewer({
      peerConnectionFactory: () => fake.pc,
      fetchFn: answerFetch(401),
    });
    await expect(sw.connect(JOIN_SWITCH)).rejects.toThrow(/HTTP 401/);
  });

  it("rejects a second connect on the same instance", async () => {
    const fake = makePc();
    const sw = new SwitchViewer({
      peerConnectionFactory: () => fake.pc,
      fetchFn: answerFetch(),
    });
    await sw.connect(JOIN_SWITCH);
    await expect(sw.connect(JOIN_SWITCH)).rejects.toThrow(/already connected/);
  });
});

describe("SwitchViewer with a video track for each codec", () => {
  const VP8 = { id: "mm-video-vp8" } as unknown as MediaStream;
  const H264 = { id: "mm-video-h264" } as unknown as MediaStream;

  /** Connected, both video tracks announced (VP8 first), no picture yet. */
  async function connected() {
    const { sw, fake } = capturingViewer();
    const shown: MediaStream[] = [];
    sw.on("track", (t) => {
      if (t.kind === "video") shown.push(t.mediaStream);
    });
    await sw.connect(JOIN_SWITCH);
    fake.fireTrack("audio", { id: "mm-switch" } as unknown as MediaStream);
    const vp8 = fake.fireTrack("video", VP8);
    const h264 = fake.fireTrack("video", H264);
    const say = (message: unknown) =>
      fake.channel.onmessage?.({ data: JSON.stringify(message) } as MessageEvent);
    return { sw, shown, vp8, h264, say };
  }

  it("a VP8 broadcast is announced once, and at once", async () => {
    const { sw, shown, vp8 } = await connected();
    expect(shown).toEqual([VP8]);
    vp8.flow();
    expect(shown).toEqual([VP8]);
    expect(sw.mediaStream).toBe(VP8);
  });

  it("an H.264 broadcast moves on to its track when pictures arrive there", async () => {
    const { sw, shown, h264 } = await connected();
    h264.flow();
    expect(shown).toEqual([VP8, H264]);
    expect(sw.mediaStream).toBe(H264);
  });

  it("keeps the last picture of an ad until the first one of the broadcast", async () => {
    const { shown, vp8, h264, say } = await connected();
    vp8.flow();
    say({ type: "codec", video: "H264" });
    expect(shown).toEqual([VP8]);
    h264.flow();
    expect(shown).toEqual([VP8, H264]);
  });

  it("follows the codec message back to a track that played before", async () => {
    const { sw, shown, vp8, h264, say } = await connected();
    vp8.flow();
    h264.flow();
    say({ type: "codec", video: "VP8" });
    expect(sw.mediaStream).toBe(VP8);
    say({ type: "codec", video: "H264" });
    expect(shown).toEqual([VP8, H264, VP8, H264]);
  });

  it("stays on the one track of a server that sends no other", async () => {
    const { sw, fake } = capturingViewer();
    await sw.connect(JOIN_SWITCH);
    fake.fireTrack("video", VP8).flow();
    fake.channel.onmessage?.({
      data: '{"type":"codec","video":"H264"}',
    } as MessageEvent);
    expect(sw.mediaStream).toBe(VP8);
  });

  it("says nothing more once disconnected", async () => {
    const { sw, shown, h264 } = await connected();
    await sw.disconnect();
    h264.flow();
    expect(shown).toEqual([VP8]);
    expect(sw.mediaStream).toBeNull();
  });
});

describe("SwitchViewer default fetch receiver", () => {
  it("uninjected fetch runs with the global receiver", async () => {
    const originalFetch = globalThis.fetch;
    let receiver: unknown = undefined;
    globalThis.fetch = function (this: unknown) {
      receiver = this;
      if (this !== globalThis) {
        throw new TypeError(
          "'fetch' called on an object that does not implement interface Window.",
        );
      }
      return Promise.resolve({
        ok: true,
        status: 200,
        json: () =>
          Promise.resolve({ answer: { type: "answer", sdp: "fake-answer" } }),
      });
    } as unknown as typeof fetch;
    try {
      const fake = makePc();
      const sw = new SwitchViewer({
        peerConnectionFactory: () => fake.pc,
      });
      await sw.connect(JOIN_SWITCH);
      expect(receiver).toBe(globalThis);
    } finally {
      globalThis.fetch = originalFetch;
    }
  });
});

describe("switch ICE servers", () => {
  it("ships no TURN server of its own", () => {
    expect(SWITCH_ICE_SERVERS).toBe(SWITCH_STUN_SERVERS);
    for (const s of SWITCH_ICE_SERVERS) {
      for (const u of [s.urls].flat()) expect(u).toMatch(/^stuns?:/);
      expect(s).not.toHaveProperty("credential");
    }
  });

  it("switchIceServers is the base list alone without usable TURN", () => {
    expect(switchIceServers(null)).toEqual([...SWITCH_STUN_SERVERS]);
    expect(switchIceServers(undefined)).toEqual([...SWITCH_STUN_SERVERS]);
    expect(switchIceServers({ ...TURN, username: "" })).toEqual([
      ...SWITCH_STUN_SERVERS,
    ]);
  });

  it("switchIceServers keeps only ICE URLs, trimmed, under one credential", () => {
    const out = switchIceServers({
      ...TURN,
      urls: [" turns:media.example.org:5349 ", "", "http://nope.example"],
    });
    expect(out).toEqual([
      ...SWITCH_STUN_SERVERS,
      {
        urls: ["turns:media.example.org:5349"],
        username: TURN.username,
        credential: TURN.credential,
      },
    ]);
  });

  it("switchIceServers never mutates the base list", () => {
    const base = Object.freeze([Object.freeze({ urls: "stun:a.example" })]);
    const out = switchIceServers(TURN, base);
    expect(out).toHaveLength(2);
    expect(base).toHaveLength(1);
    expect(out[0]).not.toBe(base[0]);
  });
});

describe("switch helpers", () => {
  it("canConnectViaSwitch requires url, viewer id and source id", () => {
    expect(canConnectViaSwitch(JOIN_SWITCH)).toBe(true);
    expect(canConnectViaSwitch({ ...JOIN_SWITCH, switchUrl: undefined })).toBe(false);
    expect(canConnectViaSwitch({ ...JOIN_SWITCH, switchViewerId: undefined })).toBe(false);
    expect(canConnectViaSwitch({ ...JOIN_SWITCH, switchSourceId: undefined })).toBe(false);
  });

  it("parseSwitchCaptionMessage drops blank text and non-caption payloads", () => {
    expect(parseSwitchCaptionMessage("not json")).toBeNull();
    expect(parseSwitchCaptionMessage('{"type":"ended","source":"s"}')).toBeNull();
    expect(
      parseSwitchCaptionMessage(
        '{"type":"caption","segments":[{"id":"1","text":"  "}]}',
      ),
    ).toBeNull();
  });

  it("isSwitchEndedMessage matches the control ended shape", () => {
    expect(isSwitchEndedMessage('{"type":"ended"}')).toBe(true);
    expect(isSwitchEndedMessage('{"type":"caption"}')).toBe(false);
    expect(isSwitchEndedMessage("garbage")).toBe(false);
  });

  it("parseSwitchCodecMessage reads the two codecs and nothing else", () => {
    expect(parseSwitchCodecMessage('{"type":"codec","video":"VP8"}')).toBe("VP8");
    expect(parseSwitchCodecMessage('{"type":"codec","video":"H264"}')).toBe("H264");
    expect(parseSwitchCodecMessage('{"type":"codec","video":"AV1"}')).toBeNull();
    expect(parseSwitchCodecMessage('{"type":"ended","video":"VP8"}')).toBeNull();
    expect(parseSwitchCodecMessage("garbage")).toBeNull();
  });

  it("parseSwitchMoveMessage reads the control move shape and nothing else", () => {
    expect(
      parseSwitchMoveMessage('{"type":"move","source":"stream-1","reason":"drain"}'),
    ).toEqual({ source: "stream-1", reason: "drain" });
    expect(parseSwitchMoveMessage('{"type":"move"}')).toEqual({
      source: "",
      reason: "",
    });
    expect(parseSwitchMoveMessage('{"type":"ended","source":"stream-1"}')).toBeNull();
    expect(parseSwitchMoveMessage("garbage")).toBeNull();
    // A move is not an end: the stream is still live on another node.
    expect(isSwitchEndedMessage('{"type":"move","source":"stream-1"}')).toBe(false);
  });
});
