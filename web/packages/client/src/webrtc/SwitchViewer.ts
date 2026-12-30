/**
 * Subscribe-only mm-switch WebRTC viewer.
 *
 * On switch-native deployments the host publishes only to mm-switch; there
 * is no LiveKit media to subscribe to. This is the plain-RTCPeerConnection
 * offer/answer client for `POST {switchUrl}/api/viewers/offer` using the
 * credentials mm-core issues in the join response (`switchUrl`,
 * `switchViewerId`, `switchViewerToken`, `switchSourceId`). It mirrors the
 * native `MMSwitchViewer` (Android/iOS) and the Flutter SDK's switch path:
 * three recvonly transceivers (audio, then a video for each codec mm-switch
 * sends, VP8 and H.264; pinned order), the `mm-control` data channel
 * (created BEFORE createOffer — mm-switch parses the first data-channel
 * m-line as control), and full-trickle-free ICE gathering before the POST.
 *
 * The `mm-control` channel carries: `{"type":"caption","segments":[…]}` live
 * caption batches, `{"type":"codec","video":"VP8"|"H264"}` when the live
 * video moves to the other codec's track (an ad before an encoder's
 * broadcast, say), `{"type":"ended","source":"stream-<id>"}` when the
 * source goes away, and `{"type":"move","source":"stream-<id>","reason":…}`
 * when this node lets the viewer go while the stream is still live (a relay
 * is drained, or relay delivery stops) — the viewer should join again and
 * is placed on a node that still has the stream. A control channel that
 * opened and then closed without either is a hangup without a word: this
 * viewer may not watch any more, or the node went away. One that never
 * opened means nothing (servers without the channel never accept it).
 */
import { Emitter, type Listener } from "./emitter";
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

/**
 * Payload for the `track` event. `video` comes again when the live video
 * moves to another track: show the new stream instead of the one before.
 */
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

/** Payload for the `ended` event. */
export interface SwitchEndedEvent {
  /**
   * True when mm-switch said that the source is gone. False when it hung up
   * without a word: ask for a fresh join, its answer says whether the stream
   * is over, or whether this viewer may not watch any more.
   */
  announced: boolean;
}

/** Event map for {@link SwitchViewer}. */
export interface SwitchViewerEvents {
  connected: void;
  track: SwitchTrackEvent;
  disconnected: void;
  error: Error;
  /**
   * mm-switch says the source is gone (host ended / publisher dropped), or
   * it hung up without a word (`announced` is false).
   */
  ended: SwitchEndedEvent;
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
 * How long connect() gathers ICE candidates before it sends the offer with
 * those it has. Usable ones come in the first moments. The end can take 12 s:
 * a browser that sees every network of the computer (Firefox does once a page
 * may use the camera) also waits for STUN answers on a VPN or a virtual
 * network that never come. A candidate missing from the offer is not lost:
 * mm-switch has a public address and learns ours from the checks we send.
 */
export const SWITCH_GATHER_TIMEOUT_MS = 3_000;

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

/** The codec of mm-switch's "codec" control message; null for any other payload. */
export function parseSwitchCodecMessage(text: string): "VP8" | "H264" | null {
  try {
    const root = JSON.parse(text) as { type?: unknown; video?: unknown };
    if (root.type !== "codec") return null;
    return root.video === "VP8" || root.video === "H264" ? root.video : null;
  } catch {
    return null;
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
 * re-join (at once on `moved`: the stream is still live).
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
  /** mm-switch said "ended": the hangup that follows is the announced one. */
  private saidEnded = false;
  private _mediaStream: MediaStream | null = null;
  /** The remote videos in the order mm-switch sends them: VP8, then H.264. */
  private videos: { track: MediaStreamTrack; stream: MediaStream }[] = [];
  /** The one of `videos` last announced as `track`. */
  private shownVideo: MediaStream | null = null;

  constructor(opts: SwitchViewerOptions = {}) {
    this.iceServers = opts.iceServers ?? SWITCH_STUN_SERVERS;
    this.turnCredentials = opts.turnCredentials;
    this.turnTimeoutMs = opts.turnTimeoutMs ?? SWITCH_TURN_TIMEOUT_MS;
    this.pcFactory =
      opts.peerConnectionFactory ??
      ((config) => new RTCPeerConnection(config));
    this.fetchFn = opts.fetchFn ?? fetch.bind(globalThis);
  }

  /** MediaStream of the live video track, else audio. */
  get mediaStream(): MediaStream | null {
    return this._mediaStream;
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
   * when `turnCredentials` yields it), three recvonly transceivers (audio,
   * then two videos), the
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

    // Pinned m-line order: audio, then video twice. mm-switch sends VP8 (apps,
    // ads) and H.264 (encoders such as OBS) as two tracks, and a track without a
    // transceiver is never announced: H.264 was sound without a picture.
    pc.addTransceiver("audio", { direction: "recvonly" });
    pc.addTransceiver("video", { direction: "recvonly" });
    pc.addTransceiver("video", { direction: "recvonly" });

    try {
      const offer = await pc.createOffer();
      await pc.setLocalDescription(offer);
      await waitForIceGathering(pc);
      // disconnect() while gathering: an offer now would take a viewer seat.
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
        throw new Error(`mm-switch offer failed: HTTP ${res.status}`);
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
      const released = this.pc !== pc; // by disconnect(): nobody is listening
      this.teardownPc();
      if (!released) this.emitter.emit("error", e);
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

  private teardownPc(): boolean {
    const pc = this.pc;
    this.pc = null;
    this._mediaStream = null;
    this.videos = [];
    this.shownVideo = null;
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
      if (kind === "audio") {
        this._mediaStream ??= stream;
        this.emitter.emit("track", { kind, mediaStream: stream });
        return;
      }
      // mm-switch does not say which codec it starts with, but only the live
      // track gets packets, and a track is muted until its first one. The first
      // track is announced without waiting for that.
      this.videos.push({ track: ev.track, stream });
      ev.track.addEventListener("unmute", () => this.showVideo(stream));
      if (this.videos.length === 1) this.showVideo(stream);
    };

    pc.onconnectionstatechange = () => {
      if (!this.pc) return;
      switch (pc.connectionState) {
        case "connected":
          this.emitter.emit("connected", undefined);
          break;
        case "failed":
          this.teardownPc();
          this.emitter.emit(
            "error",
            new Error("mm-switch connection failed"),
          );
          break;
        case "disconnected":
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

  /** Announce `stream` as the live video, unless it already is. */
  private showVideo(stream: MediaStream): void {
    if (!this.pc || stream === this.shownVideo) return;
    this.shownVideo = stream;
    this._mediaStream = stream;
    this.emitter.emit("track", { kind: "video", mediaStream: stream });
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
        this.saidEnded = true;
        this.emitter.emit("ended", { announced: true });
        return;
      }
      const codec = parseSwitchCodecMessage(ev.data);
      if (codec) {
        // A track that never had a packet waits for its first one (see ontrack):
        // until then the last picture of the other track stays.
        const video = this.videos[codec === "H264" ? 1 : 0];
        if (video && !video.track.muted) this.showVideo(video.stream);
        return;
      }
      const move = parseSwitchMoveMessage(ev.data);
      if (move) {
        this.moved = true;
        this.emitter.emit("moved", move);
      }
    };
    channel.onclose = () => {
      // A channel that opened and then closed means that mm-switch hung up;
      // one that never opened means nothing (servers without the channel).
      // After a "move" the close is this node hanging up, not the stream
      // ending, so it must not read as `ended`.
      if (this.controlOpened && !this.moved) {
        this.emitter.emit("ended", { announced: this.saidEnded });
      }
    };
  }
}

/**
 * Resolve when ICE gathering completes, or after {@link SWITCH_GATHER_TIMEOUT_MS}
 * (mm-switch does no trickle, so the offer carries what is there by then).
 */
function waitForIceGathering(pc: RTCPeerConnection): Promise<void> {
  if (pc.iceGatheringState === "complete") return Promise.resolve();
  return new Promise<void>((resolve) => {
    const done = () => {
      clearTimeout(timer);
      pc.removeEventListener("icegatheringstatechange", check);
      resolve();
    };
    const check = () => {
      if (pc.iceGatheringState === "complete") done();
    };
    const timer = setTimeout(done, SWITCH_GATHER_TIMEOUT_MS);
    pc.addEventListener("icegatheringstatechange", check);
  });
}
