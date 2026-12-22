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
  type SwitchLostEvent,
  type SwitchMoveEvent,
  type SwitchPausedEvent,
  type SwitchTrackEvent,
  type SwitchViewerGrant,
  type SwitchViewerOptions,
} from "./SwitchViewer";
import {
  FIRST_TRY_SPREAD_MS,
  FULL_LIMIT_MS,
  FULL_RETRY_MS,
  MAX_SERVER_WAIT_MS,
  RECONNECT_DELAYS_MS,
  StreamReconnectError,
  httpStatusOf,
  refusalOf,
  withJitter,
} from "./reconnect";

/**
 * Following an mm-switch "move": how long to wait before each rejoin try.
 * The first try is immediate; the list's length bounds the tries, so a node
 * that keeps moving the viewer (or a join that keeps failing) cannot loop.
 */
export const MOVE_REJOIN_DELAYS_MS: ReadonlyArray<number> = Object.freeze([
  0, 1_000, 2_000, 4_000,
]);

/**
 * One reconnect try: how long the offer may take (TURN credentials and ICE
 * candidates included, 13 s at worst), and then the first media.
 */
const OFFER_TIMEOUT_MS = 20_000;
const MEDIA_TIMEOUT_MS = 10_000;
const MEDIA_POLL_MS = 250;

type RecoveryCause = "moved" | "lost";

/**
 * A rejoined connection that has lasted this long is stable: the next move
 * or loss starts with the full set of tries again.
 */
export const MOVE_REJOIN_STABLE_MS = 30_000;

/** Options for a {@link StreamViewer}. */
export interface StreamViewerOptions {
  /**
   * Reconnect after a network failure. Defaults to true. When true the
   * viewer surfaces `reconnecting` / `reconnected` events. On LiveKit,
   * LiveKit performs the reconnect; on mm-switch the viewer does, which
   * needs `rejoin` too. A move is followed either way.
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
   * `() => client.joinStream(streamId)`). With this callback the viewer
   * comes back by itself in two cases, with `reconnecting`, then
   * `reconnected`:
   *
   * - `moved`: mm-switch moves viewers off a node while the stream is still
   *   live (a relay is drained, or relay delivery stops). The viewer joins
   *   again and lands on the node the fresh join names.
   * - `lost`: the network dropped, or mm-switch was restarted. The viewer
   *   first offers the join it has again, which keeps its seat, and calls
   *   this only when that join's token has ended.
   *
   * Tries are bounded ({@link MOVE_REJOIN_DELAYS_MS},
   * {@link RECONNECT_DELAYS_MS}) and stop at once when the server refuses (a
   * full stream is asked again for two minutes, see `full`);
   * then the viewer emits `disconnected` and `error` with a
   * {@link StreamReconnectError}. Reject with the SDK's `MMError` (or any
   * error with `status` and `serverCode`), so that a refusal is recognised.
   *
   * Without the callback both cases end in `disconnected`, and rejoining is
   * up to the caller. Never called when the stream has ended.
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
  /** A remote track arrived over mm-switch (plain WebRTC transport). */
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
   * The mm-switch connection is gone for good; the stream may be live.
   * Followed by `reconnecting` (unless that was announced already) when a
   * `rejoin` callback was given, else by `disconnected`.
   */
  lost: void;
  /** The host paused the stream. The viewer stays connected without media. */
  paused: SwitchPausedEvent;
  /** The stream goes on after `paused`. */
  resumed: void;
  /**
   * Reconnecting, but every seat is taken. The viewer asks again every 30
   * seconds for two minutes. Then come `reconnected`, or `disconnected` and
   * `error`.
   */
  full: void;
  /** The server says that the stream is over. Followed by `disconnected`. */
  ended: void;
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
  private readonly emitter = new Emitter<StreamViewerEvents>();
  private _room: Room | null = null;
  private _mediaStream: MediaStream | null = null;
  private _switchViewer: SwitchViewer | null = null;
  /**
   * Bumped by every connect()/disconnect() call from outside, so a
   * recovery that is still in flight sees it has been superseded and stops.
   */
  private generation = 0;
  /** True from a move or loss until the recovery succeeded, gave up or was cancelled. */
  private recovering = false;
  /** Tries spent since the last stable connection or connect(). */
  private tries: Record<RecoveryCause, number> = { moved: 0, lost: 0 };
  /** When the last recovery connected (ms since epoch; 0 = never). */
  private lastRejoinAt = 0;
  /** The join of the current mm-switch connection. */
  private join: JoinStreamResponse | null = null;
  /** `reconnecting` was emitted and has no `reconnected` or end yet. */
  private reconnectAnnounced = false;
  private _paused = false;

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

  /** True while the host has paused the stream (mm-switch only). */
  get paused(): boolean {
    return this._paused;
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
    // A connect from outside supersedes a recovery still in flight, and is
    // a new start: it gets the full set of tries.
    const generation = ++this.generation;
    this.recovering = false;
    this.reconnectAnnounced = false;
    this._paused = false;
    this.tries = { moved: 0, lost: 0 };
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

  private async connectViaSwitch(join: JoinStreamResponse, grant?: SwitchViewerGrant): Promise<void> {
    await this.release();
    await this.attachSwitch(join, grant);
  }

  /**
   * Open the mm-switch connection. Nothing may be connected when this is
   * called. The new SwitchViewer is registered before the first await, so
   * a disconnect() at any later point finds it and tears it down. A move or
   * a loss is recovered from only once media has arrived: before that it
   * just fails this attach, so a recovery never starts inside another one.
   *
   * `isTry` (one try of a recovery) keeps everything about a failed try to
   * the caller, because only the outcome of a recovery is announced. It also
   * waits for real media: a restarted mm-switch answers an offer for a
   * stream it does not have yet, and names tracks that never carry anything.
   */
  private async attachSwitch(
    join: JoinStreamResponse,
    grant?: SwitchViewerGrant,
    isTry = false,
  ): Promise<void> {
    const sw = new SwitchViewer({
      peerConnectionFactory: this.switchPcFactory,
      fetchFn: this.switchFetch,
      iceServers: this.switchIceServers,
      turnCredentials: this.turnCredentials,
    });
    this._switchViewer = sw;
    let attached = false;
    let pauseReason = "";
    const heldTracks: SwitchTrackEvent[] = [];
    sw.on("connected", () => {
      if (!isTry) this.emitter.emit("connected", undefined);
    });
    sw.on("track", (t) => {
      if (isTry && !attached) heldTracks.push(t);
      else this.emitter.emit("switchTrack", t);
    });
    sw.on("captions", (segs) => this.emitter.emit("switchCaptions", segs));
    sw.on("paused", ({ reason }) => {
      pauseReason = reason;
      if (attached || !isTry) this.setPaused(true, reason);
    });
    sw.on("resumed", () => {
      if (attached || !isTry) this.setPaused(false);
    });
    sw.on("ended", () => {
      if (this._switchViewer === sw) this.emitter.emit("ended", undefined);
      void this.disconnect();
    });
    sw.on("moved", (move) => {
      if (attached) void this.onMoved(sw, move, grant);
    });
    sw.on("interrupted", () => {
      if (!attached || this._switchViewer !== sw) return;
      this.announceReconnecting();
    });
    sw.on("restored", () => {
      if (!attached || this._switchViewer !== sw) return;
      this.announceReconnected();
    });
    sw.on("lost", ({ reason }) => {
      if (attached) void this.onLost(sw, reason, grant);
    });
    sw.on("disconnected", () => {
      // Before it is attached, a loss just fails this attach (see `catch`).
      if (!attached || this._switchViewer !== sw) return;
      this._switchViewer = null;
      this.emitter.emit("disconnected", undefined);
    });
    sw.on("error", (e) => {
      // Once attached, onLost() has the last word on a failed connection.
      if (!attached && !isTry) this.emitter.emit("error", e);
    });
    try {
      if (isTry) {
        await withTimeout(sw.connect(join, grant), OFFER_TIMEOUT_MS, "mm-switch did not answer");
      } else {
        await sw.connect(join, grant);
      }
      await waitForSwitchTrack(sw, 15_000);
      if (isTry) await waitForSwitchMedia(sw, MEDIA_TIMEOUT_MS);
    } catch (err) {
      if (this._switchViewer === sw) this._switchViewer = null;
      await sw.disconnect().catch(() => {});
      throw err instanceof Error ? err : new Error("Failed to connect via mm-switch");
    }
    attached = true;
    this.join = join;
    if (isTry) {
      for (const t of heldTracks) this.emitter.emit("switchTrack", t);
      this.setPaused(sw.paused, pauseReason);
    }
  }

  /**
   * mm-switch said "move": this node is hanging up, the stream is live.
   * With a `rejoin` callback, fetch a fresh join and attach to the node it
   * names; without one, rejoining is up to the caller.
   */
  private async onMoved(
    sw: SwitchViewer,
    move: SwitchMoveEvent,
    grant?: SwitchViewerGrant,
  ): Promise<void> {
    if (this._switchViewer !== sw) return;
    const generation = this.generation;
    this.emitter.emit("moved", move);
    // A `moved` listener may have disconnected or connected anew.
    if (this.generation !== generation) return;
    if (!this.rejoin) {
      await this.disconnect();
      return;
    }
    await this.recover(sw, "moved", this.rejoin, grant);
  }

  /** The connection is gone and has closed itself; the stream may be live. */
  private async onLost(
    sw: SwitchViewer,
    reason: SwitchLostEvent["reason"],
    grant?: SwitchViewerGrant,
  ): Promise<void> {
    if (this._switchViewer !== sw) return;
    if (!sw.wasConnected) {
      // The network never let this viewer through: trying the same again
      // would not help.
      this._switchViewer = null;
      this.emitter.emit("disconnected", undefined);
      this.emitter.emit("error", new Error("mm-switch connection failed"));
      return;
    }
    // Two tabs of one member share a viewer id, and the newer one takes the
    // place. Reconnecting here would make the tabs push each other out for
    // ever. A share link gives every tab its own id.
    if (reason === "hung-up" && !grant) {
      await this.disconnect();
      return;
    }
    const generation = this.generation;
    this.emitter.emit("lost", undefined);
    if (this.generation !== generation) return;
    if (!this.rejoin || !this.autoReconnect) {
      await this.disconnect();
      return;
    }
    await this.recover(sw, "lost", this.rejoin, grant);
  }

  /**
   * Connect again after a move or a loss: with growing, slightly random
   * delays, a bounded number of times, and never after a refusal.
   *
   * After a loss the join in hand is offered again first. That keeps the
   * viewer's seat (each new join through a share link takes another one, and
   * a single-use link allows only one). Its token lives five minutes; when
   * the offer is answered 401, one fresh join follows at once. After a move
   * every try takes a fresh join, because that names the new node.
   *
   * A recovery stays on mm-switch: connect()'s LiveKit fallback would
   * "succeed" against the empty room of a switch-native server and hide a
   * failed try. So a fresh join without switch credentials is a failed try.
   */
  private async recover(
    sw: SwitchViewer,
    cause: RecoveryCause,
    rejoin: () => Promise<JoinStreamResponse>,
    grant?: SwitchViewerGrant,
  ): Promise<void> {
    const generation = this.generation;
    // Let go of the old connection without announcing a disconnect: to the
    // consumer this is a reconnect. (Nulling the field first silences the
    // identity-guarded `disconnected` relay.)
    this._switchViewer = null;
    this.recovering = true;
    await sw.disconnect();
    if (this.generation !== generation) return;
    this.announceReconnecting();

    if (Date.now() - this.lastRejoinAt > MOVE_REJOIN_STABLE_MS) {
      this.tries = { moved: 0, lost: 0 };
    }
    const delays = cause === "moved" ? MOVE_REJOIN_DELAYS_MS : RECONNECT_DELAYS_MS;
    const freshJoin = async (): Promise<JoinStreamResponse> => {
      const join = await rejoin();
      if (join.e2ee?.enabled || !canConnectViaSwitch(join)) {
        throw new Error("the fresh join has no mm-switch viewer credentials");
      }
      return join;
    };

    // The join to offer; null = fetch a fresh one.
    let join = cause === "lost" ? this.join : null;
    let isFresh = false;
    let lastError: unknown = null;
    const startedAt = Date.now();
    let toldFull = false;
    while (this.tries[cause] < delays.length) {
      const spread = cause === "lost" && this.tries.lost === 0 ? FIRST_TRY_SPREAD_MS : undefined;
      const delay = Math.max(
        delays[this.tries[cause]++],
        Math.min(retryAfterOf(lastError), MAX_SERVER_WAIT_MS),
        refusalOf(lastError) === "full" ? FULL_RETRY_MS : 0,
      );
      await this.waitForTry(withJitter(delay, spread));
      // Checked before every join, the first one too: a `reconnecting`
      // listener may have disconnected, and a join may take a viewer seat.
      if (this.generation !== generation) return;
      try {
        if (!join) {
          join = await freshJoin();
          isFresh = true;
          if (this.generation !== generation) return;
        }
        try {
          await this.attachSwitch(join, grant, true);
        } catch (err) {
          if (this.generation !== generation) return;
          if (isFresh || httpStatusOf(err) !== 401) throw err;
          // The token of the join in hand has ended.
          join = null;
          join = await freshJoin();
          isFresh = true;
          if (this.generation !== generation) return;
          await this.attachSwitch(join, grant, true);
        }
      } catch (err) {
        if (this.generation !== generation) return;
        lastError = err;
        const refusal = refusalOf(err);
        const askAgain =
          refusal === "full" && Date.now() - startedAt + FULL_RETRY_MS <= FULL_LIMIT_MS;
        if (refusal === "ended") {
          this.emitter.emit("ended", undefined);
          if (this.generation === generation) this.giveUp(null);
          return;
        }
        if (refusal && !askAgain) {
          this.giveUp(
            new StreamReconnectError(refusal, `Not allowed to reconnect: ${messageOf(err)}`, err),
          );
          return;
        }
        if (askAgain && !toldFull) {
          toldFull = true;
          this.emitter.emit("full", undefined);
          if (this.generation !== generation) return;
        }
        if (cause === "moved" || err instanceof MovedDuringAttachError) join = null;
        continue;
      }
      if (this.generation !== generation) return;
      this.recovering = false;
      this.lastRejoinAt = Date.now();
      this.announceReconnected();
      return;
    }

    let message: string;
    if (cause === "moved") {
      message = lastError
        ? `Could not rejoin after mm-switch moved this viewer: ${messageOf(lastError)}`
        : "mm-switch moved this viewer too many times in a row";
    } else {
      message = lastError
        ? `Could not reconnect: ${messageOf(lastError)}`
        : "The connection was lost too many times in a row";
    }
    const reason = refusalOf(lastError) === "full" ? "full" : "gave-up";
    this.giveUp(new StreamReconnectError(reason, message, lastError));
  }

  /** End a recovery without a connection. No error when the stream has ended. */
  private giveUp(error: StreamReconnectError | null): void {
    this.recovering = false;
    this.reconnectAnnounced = false;
    this._paused = false;
    this.emitter.emit("disconnected", undefined);
    if (error) this.emitter.emit("error", error);
  }

  /** Wait before a try; over at once when the browser is online again. */
  private waitForTry(ms: number): Promise<void> {
    if (ms <= 0) return Promise.resolve();
    return new Promise((resolve) => {
      const done = () => {
        clearTimeout(timer);
        globalThis.removeEventListener?.("online", done);
        resolve();
      };
      const timer = setTimeout(done, ms);
      globalThis.addEventListener?.("online", done);
    });
  }

  /** `reconnecting`, once per outage. */
  private announceReconnecting(): void {
    if (this.reconnectAnnounced) return;
    this.reconnectAnnounced = true;
    this.emitter.emit("reconnecting", undefined);
  }

  private announceReconnected(): void {
    if (!this.reconnectAnnounced) return;
    this.reconnectAnnounced = false;
    this.emitter.emit("reconnected", undefined);
  }

  private setPaused(paused: boolean, reason = ""): void {
    if (this._paused === paused) return;
    this._paused = paused;
    if (paused) this.emitter.emit("paused", { reason });
    else this.emitter.emit("resumed", undefined);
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
    // Stop a recovery that is still in flight. If it had nothing connected
    // yet, release() has nothing to announce — but the consumer was told
    // `reconnecting`, so close that with one `disconnected`.
    this.generation++;
    const wasRecovering = this.recovering;
    this.recovering = false;
    this.reconnectAnnounced = false;
    this._paused = false;
    const announced = await this.release();
    if (wasRecovering && !announced) {
      this.emitter.emit("disconnected", undefined);
    }
  }

  /**
   * Tear down whatever is connected; resolves true when it emitted
   * `disconnected`. Unlike disconnect() it leaves a recovery alone, so
   * the recovery's own connect steps can use it.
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
    const stopWatching = onAttachFailure(sw, (err) => {
      cleanup();
      reject(err);
    });
    function cleanup() {
      clearTimeout(timer);
      sw.off("track", onTrack);
      stopWatching();
    }
    sw.on("track", onTrack);
  });
}

/**
 * Resolve when media really arrives, or when the programme is paused and
 * none is due; reject after [ms]. A browser that cannot tell passes.
 */
async function waitForSwitchMedia(sw: SwitchViewer, ms: number): Promise<void> {
  let failure: Error | null = null;
  const stopWatching = onAttachFailure(sw, (err) => (failure = err));
  try {
    for (let waited = 0; ; waited += MEDIA_POLL_MS) {
      const arrived = await sw.hasMedia();
      if (failure) throw failure;
      if (sw.paused || arrived !== false) return;
      if (waited >= ms) throw new Error("mm-switch sent no media");
      await new Promise((resolve) => setTimeout(resolve, MEDIA_POLL_MS));
    }
  } finally {
    stopWatching();
  }
}

/** mm-switch sent this viewer to another node before media arrived. */
class MovedDuringAttachError extends Error {}

/** Report whatever ends an attach before it is complete; returns the undo. */
function onAttachFailure(sw: SwitchViewer, fail: (err: Error) => void): () => void {
  const onEnded = () => fail(new Error("stream ended before media arrived"));
  const onMoved = () =>
    fail(new MovedDuringAttachError("mm-switch moved the viewer before media arrived"));
  const onLost = () => fail(new Error("connection lost before media arrived"));
  sw.on("ended", onEnded);
  sw.on("moved", onMoved);
  sw.on("lost", onLost);
  return () => {
    sw.off("ended", onEnded);
    sw.off("moved", onMoved);
    sw.off("lost", onLost);
  };
}

function withTimeout<T>(work: Promise<T>, ms: number, message: string): Promise<T> {
  let timer: ReturnType<typeof setTimeout>;
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error(message)), ms);
  });
  return Promise.race([work, timeout]).finally(() => clearTimeout(timer));
}

function messageOf(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

/** The wait a "try again later" answer asked for, in ms; 0 when none. */
function retryAfterOf(err: unknown): number {
  const ms = (err as { retryAfterMs?: unknown } | null)?.retryAfterMs;
  return typeof ms === "number" && ms > 0 ? ms : 0;
}
