/**
 * Subscribe-only mm-switch WebRTC viewer.
 *
 * On switch-native deployments the host publishes only to mm-switch; there
 * is no LiveKit media to subscribe to. This is the plain-RTCPeerConnection
 * offer/answer client for `POST {switchUrl}/api/viewers/offer` using the
 * credentials mm-core issues in the join response (`switchUrl`,
 * `switchViewerId`, `switchViewerToken`, `switchSourceId`). It mirrors the
 * native `MMSwitchViewer` (Android/iOS) and the Flutter SDK's switch path:
 * two recvonly transceivers (audio then video, pinned order), the
 * `mm-control` data channel (created BEFORE createOffer — mm-switch parses
 * the first data-channel m-line as control), and full-trickle-free ICE
 * gathering before the POST.
 *
 * The `mm-control` channel carries: `{"type":"caption","segments":[…]}` live
 * caption batches, `{"type":"ended","source":"stream-<id>"}` when the
 * source goes away, `{"type":"paused",…}` / `{"type":"resumed",…}` while the
 * host pauses (the connection stays up, no media flows), and `{"type":"move","source":"stream-<id>","reason":…}`
 * when this node lets the viewer go while the stream is still live (a relay
 * is drained, or relay delivery stops) — the viewer should join again and
 * is placed on a node that still has the stream. A control channel that
 * opened and then closed likewise means "the source is gone", unless a
 * "move" came first; one that never opened means nothing (servers without
 * the channel never accept it).
 */
import { Emitter, type Listener } from "./emitter";
import { SwitchOfferError } from "./reconnect";
import type { JoinStreamResponse, TurnCredentials } from "../types";

/** Control data-channel label. Must match mm-switch exactly. */
export const SWITCH_CONTROL_LABEL = "mm-control";

/** One live-caption segment off the mm-control channel (mirrors iOS/Android). */
export interface SwitchCaptionSegment {
  id: string;
  text: string;
  /** BCP-47 tag from the STT worker; empty when the server omits it. */
  language: string;
  final: boolean;
}

/** Payload for the `track` event: a freshly arrived remote track. */
export interface SwitchTrackEvent {
  kind: "audio" | "video";
  /** The exact MediaStream the browser delivered with this track. */
  mediaStream: MediaStream;
}

/** Payload for the `moved` event: this node is letting the viewer go. */
export interface SwitchMoveEvent {
  /** The programme source the move is for (`stream-<id>`); empty if omitted. */
  source: string;
  /** Why the node let the viewer go (e.g. "drain"); empty if omitted. */
  reason: string;
}

/** Payload for the `lost` event. */
export interface SwitchLostEvent {
  /**
   * - `failed`: the browser gave the connection up.
   * - `dropped`: the network was gone for {@link SWITCH_DISCONNECT_GRACE_MS},
   *   or mm-switch let go of this viewer while it was.
   * - `hung-up`: mm-switch closed the connection without saying why. Another
   *   tab of the same member may have taken the place, or the source is gone.
   */
  reason: "failed" | "dropped" | "hung-up";
}

/** Payload for the `paused` event. */
export interface SwitchPausedEvent {
  /** `host`, or `publisher_gone` when the host's connection dropped. */
  reason: string;
}

/** Event map for {@link SwitchViewer}. */
export interface SwitchViewerEvents {
  connected: void;
  track: SwitchTrackEvent;
  disconnected: void;
  error: Error;
  /** mm-switch says the source is gone (host ended / publisher dropped). */
  ended: void;
  /** The network dropped. Followed by `restored`, or by `lost`. */
  interrupted: void;
  /** The connection came back by itself after `interrupted`. */
  restored: void;
  /**
   * The connection is gone for good and has been closed. `error` (when the
   * browser gave up) or `disconnected` follows.
   */
  lost: SwitchLostEvent;
  /** The programme is paused; the connection stays up without media. */
  paused: SwitchPausedEvent;
  /** The programme goes on after `paused`. */
  resumed: void;
  /**
   * mm-switch is hanging up on this node while the stream is still live:
   * join again to be placed on a node that has it. Never followed by
   * `ended` on this connection.
   */
  moved: SwitchMoveEvent;
  /** A live-caption batch off the control channel. */
  captions: SwitchCaptionSegment[];
}

type SwitchEventName = keyof SwitchViewerEvents;

/**
 * STUN every mm-switch connection starts from. STUN only tells the client
 * its public address: it relays no media and takes no credential.
 */
export const SWITCH_STUN_SERVERS: ReadonlyArray<RTCIceServer> = Object.freeze([
  Object.freeze({ urls: "stun:stun.l.google.com:19302" }),
]);

/**
 * Default ICE servers for mm-switch connections: STUN only. No TURN server
 * is built in — TURN belongs to the deployment the client talks to. Give
 * {@link SwitchViewer} (or `StreamViewer`) a `turnCredentials` provider such
 * as `() => client.getTurnCredentials()` and each connection adds that
 * deployment's own TURN servers, with a fresh short-lived credential.
 *
 * The name is kept for compatibility; it used to carry a fixed TURN host.
 */
export const SWITCH_ICE_SERVERS: ReadonlyArray<RTCIceServer> =
  SWITCH_STUN_SERVERS;

/** How long connect() waits for TURN credentials before going on without. */
export const SWITCH_TURN_TIMEOUT_MS = 5_000;

/**
 * How long a dropped connection may heal by itself before it is given up.
 * Short on purpose: mm-switch lets a viewer go after three seconds without
 * network, and then only a new offer helps.
 */
export const SWITCH_DISCONNECT_GRACE_MS = 2_000;

/** How long the offer waits for ICE candidates; see waitForIceGathering(). */
const GATHER_LIMIT_MS = 3_000;
const GATHER_RELAY_LIMIT_MS = 8_000;

/** ICE URL schemes a browser accepts (RFC 7064 / RFC 7065). */
const ICE_URL = /^(stun|stuns|turn|turns):/i;

/**
 * ICE servers for one mm-switch connection: `base` (STUN by default) plus
 * the deployment's TURN servers from `turn`. Without usable TURN — no
 * credentials, no URLs, or an empty username or credential (which a browser
 * would reject outright) — the result is `base` alone. Never adds a host of
 * its own.
 */
export function switchIceServers(
  turn: TurnCredentials | null | undefined,
  base: ReadonlyArray<RTCIceServer> = SWITCH_STUN_SERVERS,
): RTCIceServer[] {
  const servers = base.map((s) => ({ ...s }));
  if (!turn || !turn.username || !turn.credential) return servers;
  const urls = (turn.urls ?? [])
    .map((u) => u.trim())
    .filter((u) => ICE_URL.test(u));
  if (urls.length === 0) return servers;
  servers.push({ urls, username: turn.username, credential: turn.credential });
  return servers;
}

/** True when the join result carries everything a switch attach needs. */
export function canConnectViaSwitch(join: JoinStreamResponse): boolean {
  return Boolean(
    join.switchUrl && join.switchViewerId && join.switchSourceId,
  );
}

/** Decode an mm-control caption message; null for any other payload. */
export function parseSwitchCaptionMessage(
  text: string,
): SwitchCaptionSegment[] | null {
  try {
    const root = JSON.parse(text) as {
      type?: unknown;
      segments?: unknown;
    };
    if (root.type !== "caption" || !Array.isArray(root.segments)) return null;
    const out: SwitchCaptionSegment[] = [];
    for (const raw of root.segments) {
      if (typeof raw !== "object" || raw === null) continue;
      const e = raw as Record<string, unknown>;
      const id = typeof e.id === "string" ? e.id : null;
      const msg =
        typeof e.text === "string" && e.text.trim().length > 0 ? e.text : null;
      if (!id || !msg) continue;
      out.push({
        id,
        text: msg,
        language: typeof e.language === "string" ? e.language : "",
        final: e.final === true,
      });
    }
    return out.length ? out : null;
  } catch {
    return null;
  }
}

/** True when [text] is mm-switch's "ended" control message. */
export function isSwitchEndedMessage(text: string): boolean {
  try {
    return (JSON.parse(text) as { type?: unknown }).type === "ended";
  } catch {
    return false;
  }
}

/** Decode mm-switch's "move" control message; null for any other payload. */
export function parseSwitchMoveMessage(text: string): SwitchMoveEvent | null {
  try {
    const root = JSON.parse(text) as {
      type?: unknown;
      source?: unknown;
      reason?: unknown;
    };
    if (root.type !== "move") return null;
    return {
      source: typeof root.source === "string" ? root.source : "",
      reason: typeof root.reason === "string" ? root.reason : "",
    };
  } catch {
    return null;
  }
}

/** Decode mm-switch's "paused" / "resumed" messages; null for any other payload. */
function parseSwitchPauseMessage(
  text: string,
): { paused: boolean; reason: string } | null {
  try {
    const root = JSON.parse(text) as { type?: unknown; reason?: unknown };
    if (root.type !== "paused" && root.type !== "resumed") return null;
    return {
      paused: root.type === "paused",
      reason: typeof root.reason === "string" ? root.reason : "",
    };
  } catch {
    return null;
  }
}

export interface SwitchViewerOptions {
  /**
   * ICE servers every connection starts from. Defaults to
   * {@link SWITCH_STUN_SERVERS}. TURN from `turnCredentials` is added on top.
   */
  iceServers?: ReadonlyArray<RTCIceServer>;
  /**
   * The deployment's TURN credentials, fetched once per connect() just
   * before the PeerConnection is made — typically
   * `() => client.getTurnCredentials(streamId)` (mm-core's
   * `GET /turn-credentials`). Any failure (signed out, not configured on
   * the server, network error, no answer within
   * {@link SWITCH_TURN_TIMEOUT_MS}) connects with `iceServers` alone, so
   * TURN can only help, never block. Leave it out for anonymous viewers:
   * the endpoint needs a signed-in user.
   */
  turnCredentials?: () => Promise<TurnCredentials | null | undefined>;
  /** How long to wait for `turnCredentials` (ms). Tests shorten it. */
  turnTimeoutMs?: number;
  /** Injectable RTCPeerConnection factory (tests). */
  peerConnectionFactory?: (config: RTCConfiguration) => RTCPeerConnection;
  /** Injectable fetch for the offer POST (tests). */
  fetchFn?: typeof fetch;
}

/**
 * Credentials an anonymous share-link viewer adds to the offer: the fleet
 * viewer proxy admits them without a member JWT when the body carries the
 * watch link's grant id and the viewer token their public-join minted
 * (plus the paywall access token on a priced link). The direct switch path
 * ignores the extra fields; the proxy requires them.
 */
export interface SwitchViewerGrant {
  grantId: string;
  accessToken?: string;
}

/**
 * Plain-WebRTC viewer against mm-switch. One instance, one connection:
 * connect() may be called once; disconnect() releases the PeerConnection.
 * There is no automatic reconnect on this transport (mm-switch has no
 * renegotiation) — consumers surface `disconnected`/`ended`/`moved` and
 * re-join (at once on `moved`: the stream is still live). `StreamViewer`
 * does that by itself.
 */
export class SwitchViewer {
  private readonly emitter = new Emitter<SwitchViewerEvents>();
  private readonly iceServers: ReadonlyArray<RTCIceServer>;
  private readonly turnCredentials?: () => Promise<
    TurnCredentials | null | undefined
  >;
  private readonly turnTimeoutMs: number;
  private readonly pcFactory: (config: RTCConfiguration) => RTCPeerConnection;
  private readonly fetchFn: typeof fetch;
  private pc: RTCPeerConnection | null = null;
  /** connect() is waiting for TURN credentials (no PeerConnection yet). */
  private resolvingIce = false;
  /** disconnect() arrived while connect() was waiting for credentials. */
  private cancelled = false;
  private disconnectedEmitted = false;
  private controlOpened = false;
  /** A "move" arrived: the hangup that follows is not the stream ending. */
  private moved = false;
  /** mm-switch said "ended"; the close that follows means nothing new. */
  private ended = false;
  private _mediaStream: MediaStream | null = null;
  private _wasConnected = false;
  private _paused = false;
  /** Runs while a dropped connection may still heal by itself. */
  private graceTimer: ReturnType<typeof setTimeout> | null = null;

  constructor(opts: SwitchViewerOptions = {}) {
    this.iceServers = opts.iceServers ?? SWITCH_STUN_SERVERS;
    this.turnCredentials = opts.turnCredentials;
    this.turnTimeoutMs = opts.turnTimeoutMs ?? SWITCH_TURN_TIMEOUT_MS;
    this.pcFactory =
      opts.peerConnectionFactory ??
      ((config) => new RTCPeerConnection(config));
    this.fetchFn = opts.fetchFn ?? fetch.bind(globalThis);
  }

  /** MediaStream of the most recently received video track, else audio. */
  get mediaStream(): MediaStream | null {
    return this._mediaStream;
  }

  /** True once the connection has been up. */
  get wasConnected(): boolean {
    return this._wasConnected;
  }

  /** True while the network has dropped and may still come back by itself. */
  get interrupted(): boolean {
    return this.graceTimer !== null;
  }

  /** True while the programme is paused. */
  get paused(): boolean {
    return this._paused;
  }

  /**
   * Whether media has arrived on this connection; null when the browser
   * cannot tell. A `track` event does not prove it: mm-switch names its
   * tracks in the answer even when it has nothing to send on them.
   */
  async hasMedia(): Promise<boolean | null> {
    try {
      const stats = await this.stats();
      if (!stats) return null;
      let arrived = false;
      stats.forEach((r: { type?: string; packetsReceived?: number }) => {
        if (r.type === "inbound-rtp" && (r.packetsReceived ?? 0) > 0) arrived = true;
      });
      return arrived;
    } catch {
      return null;
    }
  }

  on<K extends SwitchEventName>(
    event: K,
    cb: Listener<SwitchViewerEvents[K]>,
  ): this {
    this.emitter.on(event, cb);
    return this;
  }

  off<K extends SwitchEventName>(
    event: K,
    cb: Listener<SwitchViewerEvents[K]>,
  ): this {
    this.emitter.off(event, cb);
    return this;
  }

  /**
   * Attach to the stream's switch source using the viewer credentials from
   * a join result: ICE servers resolved (STUN, plus the deployment's TURN
   * when `turnCredentials` yields it), two recvonly transceivers (audio,
   * then video), the
   * `mm-control` channel created before the offer, full non-trickle ICE
   * gathering, then POST /api/viewers/offer and remote-description answer.
   * `Authorization: Bearer {switchViewerToken}` is sent when present.
   * Pass `grant` when the join was anonymous: the fleet viewer proxy reads
   * the credential from the body, since these callers hold no header
   * credential.
   */
  async connect(join: JoinStreamResponse, grant?: SwitchViewerGrant): Promise<void> {
    if (this.pc || this.resolvingIce) {
      throw new Error("SwitchViewer is already connected");
    }
    const { switchUrl, switchViewerId, switchViewerToken, switchSourceId } =
      join;
    if (!switchUrl || !switchViewerId || !switchSourceId) {
      throw new Error("join result is missing mm-switch viewer credentials");
    }

    this.resolvingIce = true;
    let iceServers: RTCIceServer[];
    try {
      iceServers = await this.resolveIceServers();
    } finally {
      this.resolvingIce = false;
    }
    if (this.cancelled) {
      // disconnect() during the credential wait: never open a connection
      // nobody is listening to.
      this.cancelled = false;
      throw new Error("SwitchViewer was disconnected while connecting");
    }

    const pc = this.pcFactory({ iceServers });
    this.pc = pc;
    this.wirePeerConnection(pc);

    const control = pc.createDataChannel(SWITCH_CONTROL_LABEL);
    this.wireControlChannel(control);

    // Pinned m-line order: audio, then video.
    pc.addTransceiver("audio", { direction: "recvonly" });
    pc.addTransceiver("video", { direction: "recvonly" });

    try {
      const offer = await pc.createOffer();
      await pc.setLocalDescription(offer);
      await waitForIceGathering(pc, iceServers);
      // disconnect() meanwhile: do not ask the server for a viewer any more.
      if (this.pc !== pc) {
        throw new Error("SwitchViewer was disconnected while connecting");
      }

      const local = pc.localDescription;
      if (!local) throw new Error("local description vanished after gather");

      const res = await this.fetchFn(`${switchUrl}/api/viewers/offer`, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          ...(switchViewerToken
            ? { Authorization: `Bearer ${switchViewerToken}` }
            : {}),
        },
        // `id` MUST be the server-assigned viewer id verbatim; mm-switch
        // binds it to the token subject and pins the source to the token.
        // `grant_id`/`viewer_token` ride along for the fleet proxy's
        // anonymous branch; the direct switch path ignores unknown fields.
        body: JSON.stringify({
          id: switchViewerId,
          offer: { type: local.type, sdp: local.sdp },
          source_id: switchSourceId,
          ...(grant
            ? {
                grant_id: grant.grantId,
                viewer_token: switchViewerToken,
                ...(grant.accessToken
                  ? { access_token: grant.accessToken }
                  : {}),
              }
            : {}),
        }),
      });
      if (!res.ok) {
        throw new SwitchOfferError(res.status, await apiErrorCode(res));
      }
      const body = (await res.json()) as {
        answer?: { type: RTCSdpType; sdp: string };
      };
      if (!body.answer?.sdp) {
        throw new Error("mm-switch offer response is missing an SDP answer");
      }
      await pc.setRemoteDescription({
        type: body.answer.type,
        sdp: body.answer.sdp,
      });
    } catch (err) {
      const e = err instanceof Error ? err : new Error("Failed to connect via mm-switch");
      // Not an error when disconnect() was the reason.
      if (this.pc === pc) {
        this.teardownPc();
        this.emitter.emit("error", e);
      }
      throw e;
    }
  }

  /** Disconnect and release the PeerConnection. Safe when not connected. */
  async disconnect(): Promise<void> {
    if (this.resolvingIce) this.cancelled = true;
    const had = this.teardownPc();
    if (had && !this.disconnectedEmitted) {
      this.disconnectedEmitted = true;
      this.emitter.emit("disconnected", undefined);
    }
  }

  /** WebRTC stats for the connection, or null when there is no PC. */
  async stats(): Promise<RTCStatsReport | null> {
    if (!this.pc) return null;
    return this.pc.getStats();
  }

  /**
   * STUN plus the deployment's TURN when `turnCredentials` yields it in
   * time. Never throws: without TURN the connection still works on every
   * network that passes UDP (or where mm-switch is directly reachable), so
   * a missing credential must not cost the viewer the stream.
   */
  private async resolveIceServers(): Promise<RTCIceServer[]> {
    const provider = this.turnCredentials;
    if (!provider) return switchIceServers(null, this.iceServers);
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      const timeout = new Promise<null>((resolve) => {
        timer = setTimeout(() => resolve(null), this.turnTimeoutMs);
      });
      const turn = await Promise.race([provider(), timeout]);
      return switchIceServers(turn, this.iceServers);
    } catch {
      return switchIceServers(null, this.iceServers);
    } finally {
      if (timer !== undefined) clearTimeout(timer);
    }
  }

  /** The connection will not come back: close it and say so. */
  private lose(reason: SwitchLostEvent["reason"]): void {
    this.teardownPc();
    this.emitter.emit("lost", { reason });
    if (reason === "failed") {
      this.emitter.emit("error", new Error("mm-switch connection failed"));
    } else if (!this.disconnectedEmitted) {
      this.disconnectedEmitted = true;
      this.emitter.emit("disconnected", undefined);
    }
  }

  /** Stop waiting for a dropped connection to heal; true when it was waiting. */
  private endGrace(): boolean {
    if (this.graceTimer === null) return false;
    clearTimeout(this.graceTimer);
    this.graceTimer = null;
    return true;
  }

  private teardownPc(): boolean {
    this.endGrace();
    const pc = this.pc;
    this.pc = null;
    this._mediaStream = null;
    this.controlOpened = false;
    if (pc) {
      try {
        pc.close();
      } catch {
        /* already closed */
      }
      return true;
    }
    return false;
  }

  private wirePeerConnection(pc: RTCPeerConnection): void {
    pc.ontrack = (ev) => {
      const kind = ev.track.kind;
      if (kind !== "audio" && kind !== "video") return;
      const stream = ev.streams[0];
      if (!stream) return;
      if (kind === "video" || this._mediaStream === null) {
        this._mediaStream = stream;
      }
      this.emitter.emit("track", { kind, mediaStream: stream });
    };

    pc.onconnectionstatechange = () => {
      if (!this.pc) return;
      switch (pc.connectionState) {
        case "connected":
          this._wasConnected = true;
          this.emitter.emit(this.endGrace() ? "restored" : "connected", undefined);
          break;
        case "failed":
          this.lose("failed");
          break;
        case "disconnected":
          // Often passes by itself (a short gap in the network).
          if (this.graceTimer !== null) break;
          this.graceTimer = setTimeout(
            () => this.lose("dropped"),
            SWITCH_DISCONNECT_GRACE_MS,
          );
          this.emitter.emit("interrupted", undefined);
          break;
        case "closed":
          this.teardownPc();
          if (!this.disconnectedEmitted) {
            this.disconnectedEmitted = true;
            this.emitter.emit("disconnected", undefined);
          }
          break;
        default:
          break;
      }
    };
  }

  private wireControlChannel(channel: RTCDataChannel): void {
    channel.onopen = () => {
      this.controlOpened = true;
    };
    channel.onmessage = (ev: MessageEvent) => {
      if (typeof ev.data !== "string") return;
      const segments = parseSwitchCaptionMessage(ev.data);
      if (segments) {
        this.emitter.emit("captions", segments);
        return;
      }
      if (isSwitchEndedMessage(ev.data)) {
        this.ended = true;
        this.emitter.emit("ended", undefined);
        return;
      }
      const pause = parseSwitchPauseMessage(ev.data);
      if (pause) {
        this._paused = pause.paused;
        if (pause.paused) this.emitter.emit("paused", { reason: pause.reason });
        else this.emitter.emit("resumed", undefined);
        return;
      }
      const move = parseSwitchMoveMessage(ev.data);
      if (move) {
        this.moved = true;
        this.emitter.emit("moved", move);
      }
    };
    channel.onclose = () => {
      // A channel that never opened means nothing (servers without it).
      // After "ended" or "move" the close was announced. Any other close
      // is mm-switch letting go of this viewer; the stream may be live.
      if (this.controlOpened && !this.moved && !this.ended) {
        this.lose(this.interrupted ? "dropped" : "hung-up");
      }
    };
  }
}

/** The API error code (`MM_…` / `M_…`) in an error answer, if it has one. */
async function apiErrorCode(res: Response): Promise<string | null> {
  try {
    const { error } = (await res.json()) as { error?: unknown };
    return typeof error === "string" && /^MM?_/.test(error) ? error : null;
  } catch {
    return null;
  }
}

/**
 * Resolve when the offer has the candidates it needs. "Complete" can be very
 * late: a browser reports it only when every network interface has had its
 * answer, and one that cannot reach a STUN server (a VPN, say) holds that up
 * for 40 seconds. So go on after {@link GATHER_LIMIT_MS} with what is there,
 * or, when a TURN server is configured, as soon after that as its relay
 * candidate is there, and after {@link GATHER_RELAY_LIMIT_MS} in any case.
 */
function waitForIceGathering(
  pc: RTCPeerConnection,
  iceServers: ReadonlyArray<RTCIceServer>,
): Promise<void> {
  if (pc.iceGatheringState === "complete") return Promise.resolve();
  const wantsRelay = iceServers.some((s) =>
    [s.urls].flat().some((url) => /^turns?:/i.test(url)),
  );
  return new Promise<void>((resolve) => {
    const startedAt = Date.now();
    const done = () => {
      clearInterval(timer);
      pc.removeEventListener("icegatheringstatechange", onChange);
      resolve();
    };
    const onChange = () => {
      if (pc.iceGatheringState === "complete") done();
    };
    const timer = setInterval(() => {
      const waited = Date.now() - startedAt;
      const enough =
        !wantsRelay || / typ relay\b/.test(pc.localDescription?.sdp ?? "");
      // `closed`: the viewer was disconnected meanwhile.
      if (
        waited >= (enough ? GATHER_LIMIT_MS : GATHER_RELAY_LIMIT_MS) ||
        pc.signalingState === "closed"
      ) {
        done();
      }
    }, 100);
    pc.addEventListener("icegatheringstatechange", onChange);
  });
}
