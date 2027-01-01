import { version } from '../package.json';

/** What the TV asks its server. It has no sign-in, only the secret this page has made. */

/** Why the TV closes for good. */
export type Why = 'stopped' | 'no_access' | 'ended';

const FINAL: Record<string, Why> = {
  MM_TV_STOPPED: 'stopped',
  MM_TV_NO_ACCESS: 'no_access',
  MM_TV_ENDED: 'ended',
};

/** The server's last word. Any other error means "ask again". */
export class Final extends Error {
  constructor(readonly why: Why) {
    super(why);
  }
}

/** What the TV says about itself. */
export type Shows = 'connecting' | 'playing' | 'paused' | 'cannot' | 'away' | 'closed';

/** How things stand (`TvNow` in `contracts/api/mm_api_v1.yaml`). */
export interface Now {
  stream_id: string;
  state: 'live' | 'paused';
  /** `none`: a TV cannot show this broadcast. `null`: not known now. */
  way: 'live' | 'none' | null;
  sound_only: boolean;
  title: string | null;
  host_name: string;
  ask_again_ms: number;
}

export interface Answer {
  stream_id: string;
  answer: RTCSessionDescriptionInit;
}

/** How the server knows which pages are out there, as for every app. */
const CLIENT = `matrixmedia-tv/${version} (tv; build 0)`;

const NOW_LIMIT_MS = 8_000;
/** The server looks twice whether the person may watch, and a relay may keep it waiting between. */
const OFFER_LIMIT_MS = 30_000;

export class Server {
  constructor(
    private readonly secret: string,
    private readonly base = '/_mm/client/v1/tv',
  ) {}

  now(shows: Shows, streamId?: string): Promise<Now> {
    return this.post('now', { shows, stream_id: streamId }, NOW_LIMIT_MS) as Promise<Now>;
  }

  /** The last word: nobody needs to wait for a TV that closes. It goes out although the page does. */
  async closes(): Promise<void> {
    await this.post('now', { shows: 'closed' }, NOW_LIMIT_MS, true).catch(() => {});
  }

  offer(offer: RTCSessionDescriptionInit): Promise<Answer> {
    return this.post('offer', { offer }, OFFER_LIMIT_MS) as Promise<Answer>;
  }

  private async post(what: string, body: object, limit: number, keepalive = false): Promise<unknown> {
    const cut = new AbortController();
    const timer = setTimeout(() => cut.abort(), limit);
    try {
      const response = await fetch(`${this.base}/${what}`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', Authorization: `TV ${this.secret}`, 'X-MM-Client': CLIENT },
        body: JSON.stringify(body),
        signal: cut.signal,
        cache: 'no-store',
        keepalive,
      });
      const answer: unknown = await response.json().catch(() => null);
      if (response.ok && answer) return answer;
      const code = (answer as { error?: string } | null)?.error ?? '';
      const why = response.status === 403 ? FINAL[code] : undefined;
      if (why) throw new Final(why);
      throw new Error(`${what}: ${response.status} ${code}`);
    } finally {
      clearTimeout(timer);
    }
  }
}
