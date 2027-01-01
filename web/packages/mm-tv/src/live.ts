/** One live connection to the media server: one sound, one picture, like any viewer. */
import type { Answer } from './server';

/** Addresses of the own network are there at once. */
const GATHER_LIMIT_MS = 2_000;
/** From the answer until the connection stands. */
const STAND_LIMIT_MS = 15_000;
/** So long an interruption may take before it counts as an end. */
const DISCONNECTED_LIMIT_MS = 5_000;

/** In bytes. */
export interface Received {
  sound: number;
  picture: number;
}

export interface Live {
  readonly stream: MediaStream;
  /** The connection stands, whether or not anything comes over it. */
  stands(): boolean;
  /** Everything received so far. */
  received(): Promise<Received>;
  /** The sound waits for at least so long. */
  holdSound(ms: number): void;
  close(): void;
}

/** Hold what comes back for at least so long. Older browsers have another name for it, or none. */
function holdBack(receiver: RTCRtpReceiver & { playoutDelayHint?: number | null }, ms: number): void {
  if (receiver.jitterBufferTarget !== undefined) receiver.jitterBufferTarget = ms;
  else if (receiver.playoutDelayHint !== undefined) receiver.playoutDelayHint = ms / 1000;
}

/**
 * Connect with what `ask` gets from the server. `lost` is called once, when the connection ends by
 * itself: the media server hangs up, or the network is gone.
 */
export async function connect(
  ask: (offer: RTCSessionDescriptionInit) => Promise<Answer>,
  lost: () => void,
): Promise<Live> {
  // No data channel and one picture only: some TVs refuse to open a channel, and the media server
  // refuses a second picture to a browser without H.264. No STUN: it learns our address by itself.
  const pc = new RTCPeerConnection({ iceServers: [] });
  let isOver = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const close = () => {
    isOver = true;
    clearTimeout(timer);
    pc.close();
  };
  const ends = () => {
    if (isOver) return;
    close();
    lost();
  };
  const endsIn = (ms: number) => {
    clearTimeout(timer);
    timer = setTimeout(ends, ms);
  };
  try {
    const stream = new MediaStream();
    const sound = pc.addTransceiver('audio', { direction: 'recvonly' }).receiver;
    pc.addTransceiver('video', { direction: 'recvonly' });
    pc.ontrack = ({ track }) => stream.addTrack(track);
    await pc.setLocalDescription(await pc.createOffer());
    await gathered(pc);
    const { type, sdp } = pc.localDescription!;
    const { answer } = await ask({ type, sdp });
    await pc.setRemoteDescription(answer);
    endsIn(STAND_LIMIT_MS);
    const look = () => {
      if (isOver) return;
      if (pc.connectionState === 'connected') clearTimeout(timer);
      else if (pc.connectionState === 'disconnected') endsIn(DISCONNECTED_LIMIT_MS);
      else if (pc.connectionState === 'failed' || pc.connectionState === 'closed') ends();
    };
    pc.addEventListener('connectionstatechange', look);
    // A hang-up of the media server shows here first.
    pc.getReceivers()[0]?.transport?.addEventListener('statechange', (e) => {
      const state = (e.target as RTCDtlsTransport).state;
      if (state === 'closed' || state === 'failed') ends();
    });
    look();
    const holdSound = (ms: number) => holdBack(sound, ms);
    return { stream, close, holdSound, stands: () => !isOver && pc.connectionState === 'connected', received: () => received(pc) };
  } catch (e) {
    // A try that fails must not leave its connection behind: there can be hundreds.
    close();
    throw e;
  }
}

function gathered(pc: RTCPeerConnection): Promise<void> {
  return new Promise((done) => {
    const look = () => {
      if (pc.iceGatheringState !== 'complete') return;
      clearTimeout(timer);
      done();
    };
    const timer = setTimeout(done, GATHER_LIMIT_MS);
    pc.addEventListener('icegatheringstatechange', look);
    look();
  });
}

async function received(pc: RTCPeerConnection): Promise<Received> {
  const all = { sound: 0, picture: 0 };
  (await pc.getStats()).forEach((s: { type: string; kind?: string; bytesReceived?: number }) => {
    if (s.type === 'inbound-rtp') all[s.kind === 'video' ? 'picture' : 'sound'] += s.bytesReceived ?? 0;
  });
  return all;
}
