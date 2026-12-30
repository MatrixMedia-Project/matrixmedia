import {
  Room,
  RoomEvent,
  Track,
  ConnectionState,
  ExternalE2EEKeyProvider,
  type RoomOptions,
  type RemoteTrack,
  type RemoteTrackPublication,
  type RemoteParticipant,
} from "livekit-client";
import type { JoinStreamResponse } from "../types";
import { Emitter, type Listener } from "./emitter";
import {
  SwitchViewer,
  canConnectViaSwitch,
  type SwitchCaptionSegment,
  type SwitchMoveEvent,
  type SwitchTrackEvent,
  type SwitchViewerGrant,
  type SwitchViewerOptions,
} from "./SwitchViewer";

/**
 * Following an mm-switch "move": how long to wait before each rejoin try.
 * The first try is immediate; the list's length bounds the tries, so a node
 * that keeps moving the viewer (or a join that keeps failing) cannot loop.
 */
export const MOVE_REJOIN_DELAYS_MS: ReadonlyArray<number> = Object.freeze([
  0, 1_000, 2_000, 4_000,
]);

/**
 * A rejoined connection that has lasted this long is stable: the next move
 * starts with the full set of tries again.
 */
export const MOVE_REJOIN_STABLE_MS = 30_000;

/** Options for a {@link StreamViewer}. */
export interface StreamViewerOptions {
  /**
   * Let LiveKit transparently reconnect on transient network failures.
   * Defaults to true. When true the viewer surfaces `reconnecting` /
   * `reconnected` events; LiveKit performs the actual reconnect.
   */
  autoReconnect?: boolean;
  /**
   * Web Worker used for end-to-end encryption. REQUIRED only when joining an
   * E2EE-enabled stream. The SDK never constructs this itself so it adds
   * **no worker asset to your bundle** — supply it from your own bundler
   * context, e.g.:
   * ```ts
   * new StreamViewer({
   *   e2eeWorker: new Worker(
   *     new URL("livekit-client/e2ee-worker", import.meta.url),
   *     { type: "module" },
   *   ),
   * });
   * ```
   * May be a `Worker` or a factory returning one (invoked once per connect).
   */
  e2eeWorker?: Worker | (() => Worker);
  /** Injectable PeerConnection factory for the mm-switch path (tests). */
  switchPeerConnectionFactory?: (config: RTCConfiguration) => RTCPeerConnection;
  /** Injectable fetch for the mm-switch offer POST (tests). */
  switchFetch?: typeof fetch;
  /**
   * The deployment's TURN credentials for mm-switch connections, e.g.
   * `() => client.getTurnCredentials(streamId)`. Called before every
   * mm-switch connection (move rejoins included), so a short-lived
   * credential is always fresh. Without it, or when it fails, mm-switch
   * connects with STUN only; there is no built-in TURN server. Signed-in
   * viewers only: the endpoint refuses anonymous callers.
   */
  turnCredentials?: SwitchViewerOptions["turnCredentials"];
  /** ICE servers mm-switch connections start from (default: STUN only). */
  switchIceServers?: ReadonlyArray<RTCIceServer>;
  /**
   * Fetch a fresh join for the same stream (e.g.
   * `() => client.joinStream(streamId)`). mm-switch moves viewers off a node
   * while the stream is still live (a relay is drained, or relay delivery
   * stops); with this callback the viewer then joins again by itself and
   * lands on the node the fresh join names — `moved`, `reconnecting`, then
   * `reconnected`. Tries are bounded ({@link MOVE_REJOIN_DELAYS_MS}); when
   * they run out the viewer emits `disconnected` and `error`. Without the
   * callback a move ends in `moved` then `disconnected`, and rejoining is
   * up to the caller. Never called when the stream has ended, nor after
   * `dropped`.
   */
  rejoin?: () => Promise<JoinStreamResponse>;
}

/** Payload for the `track` event. */
export interface ViewerTrackEvent {
  track: RemoteTrack;
  publication: RemoteTrackPublication;
  participant: RemoteParticipant;
  /** True when the subscribed video track is a screen share. */
  isScreenShare: boolean;
}

/** Event map for {@link StreamViewer}. */
export interface StreamViewerEvents {
  connected: void;
  track: ViewerTrackEvent;
  /**
   * A remote track arrived over mm-switch (plain WebRTC transport), or the
   * live video moved to another track: a later `video` replaces the one before.
   */
  switchTrack: SwitchTrackEvent;
  /** A live-caption batch off the mm-switch control channel. */
  switchCaptions: SwitchCaptionSegment[];
  /**
   * mm-switch moved this viewer off its node; the stream is still live.
   * Followed by `reconnecting` when a `rejoin` callback was given, else by
   * `disconnected`.
   */
  moved: SwitchMoveEvent;
  /**
   * The mm-switch connection went in the middle of the stream, and nobody
   * said why: mm-switch hangs up like this on whoever may not watch any
   * more, and a lost network looks the same. Comes after `disconnected`.
   * {@link StreamViewer.reconnect} asks for a fresh join, and its answer
   * says whether this viewer may go on. The viewer does not do that by
   * itself. A member who opens the stream in a second tab is let go in the
   * first one, and both would take turns.
   */
  dropped: void;
  disconnected: void;
  reconnecting: void;
  reconnected: void;
  error: Error;
}

type ViewerEventName = keyof StreamViewerEvents;

/**
 * Decode a base64 string into an ArrayBuffer for the E2EE key provider.
 * ExternalE2EEKeyProvider.setKey() runs HKDF over the supplied random bytes.
 */
function base64ToArrayBuffer(b64: string): ArrayBuffer {
  const bin = atob(b64);
  const buf = new ArrayBuffer(bin.length);
  const view = new Uint8Array(buf);
  for (let i = 0; i < bin.length; i++) view[i] = bin.charCodeAt(i);
  return buf;
}

/**
 * Subscribe-only LiveKit connection for a stream viewer.
 *
 * Mirrors the connection flow of mm-viewer's useLiveKitViewer, packaged as a
 * framework-agnostic class. Connect with the SFU url + token from a
 * {@link JoinStreamResponse}; the most recently subscribed track's MediaStream
 * is exposed via {@link StreamViewer.mediaStream}. LiveKit auto-reconnects;
 * the `reconnecting` / `reconnected` events surface that lifecycle.
 */
export class StreamViewer {
  private readonly autoReconnect: boolean;
  private readonly e2eeWorkerOpt?: Worker | (() => Worker);
  private readonly switchPcFactory?: (config: RTCConfiguration) => RTCPeerConnection;
  private readonly switchFetch?: typeof fetch;
  private readonly turnCredentials?: SwitchViewerOptions["turnCredentials"];
  private readonly switchIceServers?: ReadonlyArray<RTCIceServer>;
  private readonly rejoin?: () => Promise<JoinStreamResponse>;
  /** What the last connect() came with, for reconnect(). */
  private grant?: SwitchViewerGrant;
  private readonly emitter = new Emitter<StreamViewerEvents>();
  private _room: Room | null = null;
  private _mediaStream: MediaStream | null = null;
  private _switchViewer: SwitchViewer | null = null;
  /**
   * Bumped by every connect()/disconnect() call from outside, so a move
   * rejoin that is still in flight sees it has been superseded and stops.
   */
  private generation = 0;
  /** True from a move until its rejoin succeeded, gave up or was cancelled. */
  private followingMove = false;
  /** Rejoin tries spent since the last stable connection or connect(). */
  private moveTries = 0;
  /** When the last move rejoin connected (ms since epoch; 0 = never). */
  private lastRejoinAt = 0;

  constructor(opts: StreamViewerOptions = {}) {
    this.autoReconnect = opts.autoReconnect ?? true;
    this.e2eeWorkerOpt = opts.e2eeWorker;
    this.switchPcFactory = opts.switchPeerConnectionFactory;
    this.switchFetch = opts.switchFetch;
    this.turnCredentials = opts.turnCredentials;
    this.switchIceServers = opts.switchIceServers;
    this.rejoin = opts.rejoin;
  }

  /**
   * Resolve the consumer-supplied E2EE worker. We never build it ourselves:
   * a `new Worker(new URL(..., import.meta.url))` here would make every
   * bundler emit a worker asset into downstream builds even when E2EE is off.
   */
  private resolveE2eeWorker(): Worker {
    const w = this.e2eeWorkerOpt;
    if (!w) {
      throw new Error(
        "E2EE is enabled for this stream but no e2eeWorker was provided. " +
          "Pass `e2eeWorker` to the StreamViewer constructor, e.g. " +
          "new StreamViewer({ e2eeWorker: new Worker(new URL('livekit-client/e2ee-worker', import.meta.url), { type: 'module' }) }).",
      );
    }
    return typeof w === "function" ? w() : w;
  }

  /** The underlying LiveKit Room, or null before connect()/after disconnect(). */
  get room(): Room | null {
    return this._room;
  }

  /** MediaStream of the most recently subscribed track, or null. */
  get mediaStream(): MediaStream | null {
    return this._switchViewer?.mediaStream ?? this._mediaStream;
  }

  on<K extends ViewerEventName>(
    event: K,
    cb: Listener<StreamViewerEvents[K]>,
  ): this {
    this.emitter.on(event, cb);
    return this;
  }

  off<K extends ViewerEventName>(
    event: K,
    cb: Listener<StreamViewerEvents[K]>,
  ): this {
    this.emitter.off(event, cb);
    return this;
  }

  /**
   * Connect to the stream's SFU as a subscribe-only viewer.
   *
   * Transport selection: mm-switch is preferred when the join result
   * carries switch viewer credentials (`switchUrl`, `switchViewerId`,
   * `switchSourceId`) — on switch-native deployments the host publishes
   * only to mm-switch and the LiveKit room stays empty. If the switch
   * attach fails (or serves no track), we fall back to LiveKit once so
   * hosts that publish to LiveKit keep working. E2EE streams always use
   * LiveKit (switch media has no E2EE layer). Pass `grant` when the join
   * was anonymous so the fleet viewer proxy can admit the offer.
   */
  async connect(join: JoinStreamResponse, grant?: SwitchViewerGrant): Promise<void> {
    // A connect from outside supersedes a move rejoin still in flight, and
    // is a new start: it gets the full set of rejoin tries.
    const generation = ++this.generation;
    this.grant = grant;
    this.followingMove = false;
    this.moveTries = 0;
    if (!join.e2ee?.enabled && canConnectViaSwitch(join)) {
      try {
        await this.connectViaSwitch(join, grant);
        return;
      } catch (switchErr) {
        // A disconnect() (or a newer connect()) while the switch attach was
        // in flight — waiting for TURN credentials, say — superseded this
        // connect: falling back to LiveKit now would connect a viewer the
        // caller already let go.
        if (this.generation !== generation) throw switchErr;
        try {
          await this.connectLiveKit(join);
          return;
        } catch (lkErr) {
          const s =
            switchErr instanceof Error ? switchErr.message : String(switchErr);
          const l =
            lkErr instanceof Error ? lkErr.message : String(lkErr);
          throw new Error(`mm-switch failed (${s}); LiveKit fallback failed (${l})`);
        }
      }
    }
    await this.connectLiveKit(join);
  }

  /**
   * Come back after `dropped`: one fresh join from the `rejoin` option, and
   * a connection to the node it names. Rejects with the join's own error (an
   * `MMError` says whether this viewer may still watch), or with what went
   * wrong on the way; call it again to try again. Stays on mm-switch, like a
   * move rejoin. disconnect() and connect() cancel it.
   */
  async reconnect(): Promise<void> {
    const rejoin = this.rejoin;
    if (!rejoin) throw new Error("StreamViewer.reconnect() needs the `rejoin` option");
    const generation = ++this.generation;
    this.followingMove = false;
    this.moveTries = 0;
    const goOn = () => {
      if (this.generation !== generation) {
        throw new Error("StreamViewer was disconnected while reconnecting");
      }
    };
    await this.release();
    goOn();
    const join = await rejoin();
    goOn();
    await this.attachSwitch(onSwitch(join), this.grant, true);
  }

  private async connectViaSwitch(join: JoinStreamResponse, grant?: SwitchViewerGrant): Promise<void> {
    await this.release();
    await this.attachSwitch(join, grant);
  }

  /**
   * Open the mm-switch connection. Nothing may be connected when this is
   * called. The new SwitchViewer is registered before the first await, so
   * a disconnect() at any later point finds it and tears it down. A move
   * is followed only once media has arrived: before that it just fails
   * this attach, so a follow never starts inside another one.
   * `quietUntilAttached` (a move rejoin try) keeps a failed try's `error`
   * to the caller: only the final outcome of a rejoin is announced.
   */
  private async attachSwitch(
    join: JoinStreamResponse,
    grant?: SwitchViewerGrant,
    quietUntilAttached = false,
  ): Promise<void> {
    const sw = new SwitchViewer({
      peerConnectionFactory: this.switchPcFactory,
      fetchFn: this.switchFetch,
      iceServers: this.switchIceServers,
      turnCredentials: this.turnCredentials,
    });
    this._switchViewer = sw;
    let attached = false;
    sw.on("connected", () => this.emitter.emit("connected", undefined));
    sw.on("track", (t) => this.emitter.emit("switchTrack", t));
    sw.on("captions", (segs) => this.emitter.emit("switchCaptions", segs));
    // Last, when nothing of this connection is left: a listener may reconnect().
    const sayDropped = (generation: number) => {
      if (this.generation === generation) this.emitter.emit("dropped", undefined);
    };
    sw.on("ended", ({ announced }) => {
      const dropped = attached && !announced && this._switchViewer === sw;
      const gone = this.disconnect();
      const generation = this.generation;
      if (dropped) void gone.then(() => sayDropped(generation));
    });
    sw.on("moved", (move) => {
      if (attached) void this.followMove(sw, move, grant);
    });
    sw.on("disconnected", () => {
      if (this._switchViewer !== sw) return;
      this._switchViewer = null;
      const generation = this.generation;
      this.emitter.emit("disconnected", undefined);
      if (attached) sayDropped(generation);
    });
    sw.on("error", (e) => {
      if (attached || !quietUntilAttached) this.emitter.emit("error", e);
    });
    try {
      await sw.connect(join, grant);
      await waitForSwitchTrack(sw, 15_000);
      attached = true;
    } catch (err) {
      if (this._switchViewer === sw) this._switchViewer = null;
      await sw.disconnect().catch(() => {});
      throw err instanceof Error ? err : new Error("Failed to connect via mm-switch");
    }
  }

  /**
   * mm-switch said "move": this node is hanging up, the stream is live.
   * With a `rejoin` callback, fetch a fresh join and attach to the node it
   * names — at once, then with a short backoff, a bounded number of times.
   * A rejoin stays on mm-switch, where the move came from: connect()'s
   * LiveKit fallback would "succeed" against the empty room of a
   * switch-native server and hide a failed try from the retry. So a fresh
   * join without switch credentials is a failed try too.
   */
  private async followMove(
    sw: SwitchViewer,
    move: SwitchMoveEvent,
    grant?: SwitchViewerGrant,
  ): Promise<void> {
    if (this._switchViewer !== sw) return;
    const generation = this.generation;
    this.emitter.emit("moved", move);
    // A `moved` listener may have disconnected or connected anew.
    if (this.generation !== generation) return;
    const rejoin = this.rejoin;
    if (!rejoin) {
      await this.disconnect();
      return;
    }

    // Let go of the old node without announcing a disconnect: to the
    // consumer this is a reconnect. (Nulling the field first silences the
    // identity-guarded `disconnected` relay.)
    this._switchViewer = null;
    this.followingMove = true;
    await sw.disconnect();
    if (this.generation !== generation) return;
    this.emitter.emit("reconnecting", undefined);

    if (Date.now() - this.lastRejoinAt > MOVE_REJOIN_STABLE_MS) {
      this.moveTries = 0;
    }
    let lastError: Error | null = null;
    while (this.moveTries < MOVE_REJOIN_DELAYS_MS.length) {
      const delay = MOVE_REJOIN_DELAYS_MS[this.moveTries++];
      if (delay > 0) {
        await new Promise<void>((resolve) => setTimeout(resolve, delay));
      }
      // Checked before every join, the immediate first one too: a
      // `reconnecting` listener may have disconnected, and a join takes a
      // viewer seat on the server.
      if (this.generation !== generation) return;
      try {
        const join = await rejoin();
        if (this.generation !== generation) return;
        await this.attachSwitch(onSwitch(join), grant, true);
      } catch (err) {
        if (this.generation !== generation) return;
        lastError = err instanceof Error ? err : new Error(String(err));
        continue;
      }
      if (this.generation !== generation) return;
      this.followingMove = false;
      this.lastRejoinAt = Date.now();
      this.emitter.emit("reconnected", undefined);
      return;
    }

    this.followingMove = false;
    this.emitter.emit("disconnected", undefined);
    this.emitter.emit(
      "error",
      new Error(
        lastError
          ? `Could not rejoin after mm-switch moved this viewer: ${lastError.message}`
          : "mm-switch moved this viewer too many times in a row",
      ),
    );
  }

  private async connectLiveKit(join: JoinStreamResponse): Promise<void> {
    await this.release();

    // LiveKit auto-reconnects by default. When autoReconnect is disabled we
    // pass a policy that never retries so a drop surfaces as `disconnected`.
    const baseOptions: RoomOptions = {
      adaptiveStream: true,
      dynacast: true,
      ...(this.autoReconnect
        ? {}
        : { reconnectPolicy: { nextRetryDelayInMs: () => null } }),
    };

    let roomOptions: RoomOptions = baseOptions;

    if (join.e2ee?.enabled) {
      const keyProvider = new ExternalE2EEKeyProvider();
      await keyProvider.setKey(base64ToArrayBuffer(join.e2ee.keyB64));
      roomOptions = {
        ...baseOptions,
        e2ee: { keyProvider, worker: this.resolveE2eeWorker() },
      };
    }

    const room = new Room(roomOptions);

    if (join.e2ee?.enabled) {
      await room.setE2EEEnabled(true);
    }

    this.wireEvents(room);
    this._room = room;

    try {
      await room.connect(join.sfuUrl, join.sfuToken);
      this.emitter.emit("connected", undefined);
    } catch (err) {
      const e = err instanceof Error ? err : new Error("Failed to connect to stream");
      this.emitter.emit("error", e);
      throw e;
    }
  }

  /** Disconnect and release the Room/Switch connection. Safe when not connected. */
  async disconnect(): Promise<void> {
    // Stop a move rejoin that is still in flight. If it had nothing
    // connected yet, release() has nothing to announce — but the consumer
    // was told `reconnecting`, so close that with one `disconnected`.
    this.generation++;
    const wasFollowingMove = this.followingMove;
    this.followingMove = false;
    const announced = await this.release();
    if (wasFollowingMove && !announced) {
      this.emitter.emit("disconnected", undefined);
    }
  }

  /**
   * Tear down whatever is connected; resolves true when it emitted
   * `disconnected`. Unlike disconnect() it leaves a move rejoin alone, so
   * the rejoin's own connect steps can use it.
   */
  private async release(): Promise<boolean> {
    let announced = false;
    const sw = this._switchViewer;
    if (sw) {
      this._switchViewer = null;
      await sw.disconnect();
      // The identity guard in attachSwitch silences the relay for this
      // teardown, so emit exactly once here.
      this.emitter.emit("disconnected", undefined);
      announced = true;
    }
    const room = this._room;
    if (!room) return announced;
    this._room = null;
    this._mediaStream = null;
    // Detach our handlers BEFORE room.disconnect() so LiveKit's own
    // RoomEvent.Disconnected can't re-emit — the caller gets exactly one
    // `disconnected`, emitted explicitly below.
    this.detachRoomEvents(room);
    if (room.state !== ConnectionState.Disconnected) {
      await room.disconnect();
    }
    this.emitter.emit("disconnected", undefined);
    return true;
  }

  /** WebRTC stats for the active connection, or null when not connected. */
  async stats(): Promise<RTCStatsReport[] | null> {
    const room = this._room;
    if (!room) return null;
    const reports: RTCStatsReport[] = [];
    for (const participant of room.remoteParticipants.values()) {
      for (const pub of participant.trackPublications.values()) {
        const track = pub.track;
        if (!track) continue;
        const report = await track.getRTCStatsReport();
        if (report) reports.push(report);
      }
    }
    return reports;
  }

  // -------------------------------------------------------------------------
  // Internal
  // -------------------------------------------------------------------------

  private wireEvents(room: Room): void {
    room.on(RoomEvent.TrackSubscribed, this.onTrackSubscribed);
    room.on(RoomEvent.TrackUnsubscribed, this.onTrackUnsubscribed);
    room.on(RoomEvent.Disconnected, this.onDisconnected);
    room.on(RoomEvent.Reconnecting, this.onReconnecting);
    room.on(RoomEvent.Reconnected, this.onReconnected);
  }

  /** Detach every handler wireEvents() attached, so a released Room leaks nothing. */
  private detachRoomEvents(room: Room): void {
    room.off(RoomEvent.TrackSubscribed, this.onTrackSubscribed);
    room.off(RoomEvent.TrackUnsubscribed, this.onTrackUnsubscribed);
    room.off(RoomEvent.Disconnected, this.onDisconnected);
    room.off(RoomEvent.Reconnecting, this.onReconnecting);
    room.off(RoomEvent.Reconnected, this.onReconnected);
  }

  private readonly onTrackSubscribed = (
    track: RemoteTrack,
    publication: RemoteTrackPublication,
    participant: RemoteParticipant,
  ): void => {
    // Prefer the video track's MediaStream so `mediaStream` is unambiguous: a
    // later audio-only track never clobbers the renderable video stream, but
    // an audio track still populates it when no video has arrived yet.
    if (
      track.mediaStream &&
      (track.kind === Track.Kind.Video || this._mediaStream === null)
    ) {
      this._mediaStream = track.mediaStream;
    }
    this.emitter.emit("track", {
      track,
      publication,
      participant,
      isScreenShare: publication.source === Track.Source.ScreenShare,
    });
  };

  private readonly onTrackUnsubscribed = (track: RemoteTrack): void => {
    // Drop the exposed stream once its track goes away so it can't go stale.
    if (track.mediaStream && track.mediaStream === this._mediaStream) {
      this._mediaStream = null;
    }
  };

  private readonly onDisconnected = (): void => {
    // A server/network-initiated drop (LiveKit fired Disconnected). Tear down
    // once; a subsequent explicit disconnect() then sees _room === null and
    // no-ops, so `disconnected` is emitted exactly once.
    const room = this._room;
    if (!room) return;
    this._room = null;
    this._mediaStream = null;
    this.detachRoomEvents(room);
    this.emitter.emit("disconnected", undefined);
  };

  private readonly onReconnecting = (): void => {
    this.emitter.emit("reconnecting", undefined);
  };

  private readonly onReconnected = (): void => {
    this.emitter.emit("reconnected", undefined);
  };
}

/** `join`, when it leads to mm-switch, where the viewer came from. */
function onSwitch(join: JoinStreamResponse): JoinStreamResponse {
  if (join.e2ee?.enabled || !canConnectViaSwitch(join)) {
    throw new Error("the fresh join has no mm-switch viewer credentials");
  }
  return join;
}

/**
 * Resolve with the first switch track, or reject after [ms]. A switch
 * attach that answers but never serves media must reach the LiveKit
 * fallback instead of stranding the viewer on an empty connection.
 */
function waitForSwitchTrack(sw: SwitchViewer, ms: number): Promise<void> {
  // A track may already have arrived before we subscribe (ontrack can fire
  // as setRemoteDescription resolves) — don't hang waiting for a second one.
  if (sw.mediaStream) return Promise.resolve();
  return new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => {
      cleanup();
      reject(new Error("mm-switch served no track"));
    }, ms);
    const onTrack = () => {
      cleanup();
      resolve();
    };
    const onEnded = () => {
      cleanup();
      reject(new Error("stream ended before media arrived"));
    };
    const onMoved = () => {
      cleanup();
      reject(new Error("mm-switch moved the viewer before media arrived"));
    };
    function cleanup() {
      clearTimeout(timer);
      sw.off("track", onTrack);
      sw.off("ended", onEnded);
      sw.off("moved", onMoved);
    }
    sw.on("track", onTrack);
    sw.on("ended", onEnded);
    sw.on("moved", onMoved);
  });
}
