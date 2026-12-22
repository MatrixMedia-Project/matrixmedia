import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, act, waitFor } from "@testing-library/react";
import type { JoinStreamResponse } from "@matrixmedia/client";
import type { StreamViewerOptions } from "@matrixmedia/client/webrtc";
import { useViewer, type UseViewerResult } from "../hooks/useViewer";

/**
 * mm-switch moves viewers off a node while the stream is still live: it
 * says `{"type":"move",…}` on the `mm-control` channel and hangs up. Given
 * a `rejoin` callback, `useViewer` must carry on by itself from the node a
 * fresh join names. A real end must not be rejoined.
 *
 * Unlike useViewer.test.tsx this runs the REAL StreamViewer (the built
 * `@matrixmedia/client`); only its network edges are faked, through the
 * viewer's own injection options.
 */

/** The relay the viewer starts on. */
const JOIN_A: JoinStreamResponse = {
  sfuUrl: "wss://sfu.example",
  sfuToken: "sfu-token",
  participantId: "p1",
  switchUrl: "https://relay-a.example",
  switchSourceId: "stream-s1",
  switchViewerId: "viewer-a",
  switchViewerToken: "token-a",
};
/** What a fresh join answers after the move: the node that has the stream. */
const JOIN_B: JoinStreamResponse = {
  ...JOIN_A,
  switchUrl: "https://origin.example",
  switchViewerId: "viewer-b",
  switchViewerToken: "token-b",
};

class FakeStream {
  tracks: Array<{ id: string; kind: string }> = [];
  getTracks() {
    return this.tracks;
  }
  getTrackById(id: string) {
    return this.tracks.find((t) => t.id === id) ?? null;
  }
  addTrack(t: { id: string; kind: string }) {
    this.tracks.push(t);
  }
}

/** One viewer connection, with the node's side of the control channel. */
interface NodeConnection {
  closed: boolean;
  /** The node says "move", then hangs up. */
  move(): void;
  /** The node says "ended", then hangs up. */
  end(): void;
  /** The browser gives the connection up. */
  fail(): void;
}

/**
 * Fake mm-switch nodes. Connection n, once answered, opens the control
 * channel and serves audio track `a<n>` and video track `v<n>` as two
 * separate streams, as the switch does.
 */
function fakeNodes() {
  const connections: NodeConnection[] = [];
  const offerUrls: string[] = [];

  const factory = (): RTCPeerConnection => {
    const n = connections.length;
    const channel: {
      onopen: ((ev: Event) => void) | null;
      onmessage: ((ev: MessageEvent) => void) | null;
      onclose: ((ev: Event) => void) | null;
    } = { onopen: null, onmessage: null, onclose: null };
    const say = (msg: Record<string, string>) =>
      channel.onmessage?.({ data: JSON.stringify(msg) } as MessageEvent);
    const hangUp = () => channel.onclose?.(new Event("close"));
    const connection: NodeConnection = {
      closed: false,
      move() {
        say({ type: "move", source: "stream-s1", reason: "drain" });
        hangUp();
      },
      end() {
        say({ type: "ended", source: "stream-s1" });
        hangUp();
      },
      fail() {
        pc.connectionState = "failed";
        pc.onconnectionstatechange?.({});
      },
    };
    const serve = (kind: "audio" | "video") => {
      const stream = new FakeStream();
      stream.addTrack({ id: `${kind[0]}${n}`, kind });
      pc.ontrack?.({ track: { kind }, streams: [stream] });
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
        serve("audio");
        serve("video");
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

  const fetchFn = vi.fn(async (url: string) => {
    offerUrls.push(url);
    return {
      ok: true,
      status: 200,
      json: async () => ({ answer: { type: "answer", sdp: "a" } }),
    };
  });

  return {
    connections,
    offerUrls,
    factory,
    fetchFn: fetchFn as unknown as typeof fetch,
  };
}

function Probe({
  options,
  onResult,
}: {
  options: StreamViewerOptions;
  onResult: (r: UseViewerResult) => void;
}) {
  onResult(useViewer(JOIN_A, options));
  return null;
}

/** Render the hook against fake nodes and collect everything it returns. */
function watch(rejoin?: () => Promise<JoinStreamResponse>) {
  const net = fakeNodes();
  const seen: UseViewerResult[] = [];
  const options: StreamViewerOptions = {
    switchPeerConnectionFactory: net.factory,
    switchFetch: net.fetchFn,
    rejoin,
  };
  render(<Probe options={options} onResult={(r) => seen.push(r)} />);
  const latest = () => seen[seen.length - 1];
  const trackIds = () =>
    ((latest().mediaStream as unknown as FakeStream | null)?.getTracks() ?? [])
      .map((t) => t.id)
      .sort();
  /** The states the hook went through, without repeats. */
  const states = () =>
    seen.map((r) => r.state).filter((s, i, all) => i === 0 || s !== all[i - 1]);
  return { net, latest, trackIds, states };
}

describe("useViewer and an mm-switch move", () => {
  beforeEach(() => {
    vi.stubGlobal("MediaStream", FakeStream);
    // No random part in the delays between tries.
    vi.spyOn(Math, "random").mockReturnValue(0);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.mocked(Math.random).mockRestore();
  });

  it("rejoins once with a fresh join and hands over a stream of the new node's tracks only", async () => {
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const { net, latest, trackIds, states } = watch(rejoin);
    await waitFor(() => expect(trackIds()).toEqual(["a0", "v0"]));
    const before = latest().mediaStream;

    await act(async () => {
      net.connections[0].move();
    });
    await waitFor(() => expect(net.offerUrls).toHaveLength(2));
    await waitFor(() => expect(latest().state).toBe("connected"));

    expect(rejoin).toHaveBeenCalledTimes(1);
    expect(net.offerUrls).toEqual([
      "https://relay-a.example/api/viewers/offer",
      "https://origin.example/api/viewers/offer",
    ]);
    // A media element renders the first video track of its stream: the old
    // node's dead tracks must not ride along in front of the live ones.
    expect(trackIds()).toEqual(["a1", "v1"]);
    expect(latest().mediaStream).not.toBe(before);
    expect(states().slice(-3)).toEqual(["connected", "reconnecting", "connected"]);
    expect(latest().error).toBeNull();
    expect(net.connections[0].closed).toBe(true);
  });

  it("comes back after a lost connection with a stream of the new tracks only", async () => {
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const { net, latest, trackIds, states } = watch(rejoin);
    await waitFor(() => expect(trackIds()).toEqual(["a0", "v0"]));

    await act(async () => {
      net.connections[0].fail();
    });
    await waitFor(() => expect(trackIds()).toEqual(["a1", "v1"]));

    // The join in hand is offered again: the viewer keeps its seat.
    expect(rejoin).not.toHaveBeenCalled();
    expect(states().slice(-3)).toEqual(["connected", "reconnecting", "connected"]);
    expect(latest().error).toBeNull();
  });

  it("does not rejoin when the broadcast really ends", async () => {
    const rejoin = vi.fn().mockResolvedValue(JOIN_B);
    const { net, latest, trackIds } = watch(rejoin);
    await waitFor(() => expect(trackIds()).toEqual(["a0", "v0"]));

    await act(async () => {
      net.connections[0].end();
      // A wrongly started rejoin would join at once; give it room to show.
      await new Promise((resolve) => setTimeout(resolve, 50));
    });

    expect(latest().state).toBe("disconnected");
    expect(rejoin).not.toHaveBeenCalled();
    expect(net.connections).toHaveLength(1);
  });

  it("without a rejoin callback a move ends disconnected, as a hangup did before", async () => {
    const { net, latest, trackIds } = watch();
    await waitFor(() => expect(trackIds()).toEqual(["a0", "v0"]));

    await act(async () => {
      net.connections[0].move();
    });
    await waitFor(() => expect(latest().state).toBe("disconnected"));

    expect(net.connections).toHaveLength(1);
    expect(latest().error).toBeNull();
  });

  it("ends in the error state when every rejoin try fails", async () => {
    vi.useFakeTimers();
    const rejoin = vi.fn().mockRejectedValue(new Error("join: HTTP 404"));
    const { net, latest } = watch(rejoin);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(latest().state).toBe("connected");

    await act(async () => {
      net.connections[0].move();
      await vi.advanceTimersByTimeAsync(60_000);
    });

    expect(latest().state).toBe("error");
    expect(latest().error?.message).toContain("join: HTTP 404");
    expect(rejoin.mock.calls.length).toBeGreaterThan(1);
    expect(net.connections).toHaveLength(1);
  });
});
