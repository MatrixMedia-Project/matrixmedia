/**
 * Who may tell this TV anything.
 *
 * On a home network everybody can write to a Cast page. So the page trusts nobody by name: the
 * first phone that says hello gets a random word, and from then on only messages with that word
 * count. Together with the word it gets the fingerprint of the page's secret, which it has approved
 * by the server. The secret itself leaves the page only towards the server.
 */

/** Messages between phone and page, as JSON. */
export const NAMESPACE = 'urn:x-cast:dev.matrixmedia.tv';

const NAME_MAX = 80;

export interface Listener {
  /** A phone is about to have this secret approved. From now on the server can be asked. */
  paired(secret: string, person: string): void;
  /** The phone says that it has. It may be wrong, and it may never say so. */
  approved(): void;
  /** The phone is done with this page. */
  bye(): void;
}

/** 128 random bits in hexadecimal, `n` times. */
function random(n: number): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16 * n));
  return Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
}

/** SHA-256 of the text, in hexadecimal. */
export async function fingerprint(text: string): Promise<string> {
  const hash = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(text));
  return Array.from(new Uint8Array(hash), (b) => b.toString(16).padStart(2, '0')).join('');
}

interface Message {
  type?: unknown;
  word?: unknown;
  name?: unknown;
}

function read(data: unknown): Message | null {
  let message = data;
  if (typeof message === 'string') {
    try {
      message = JSON.parse(message);
    } catch {
      return null;
    }
  }
  return typeof message === 'object' && message !== null ? (message as Message) : null;
}

export class Pairing {
  private word = '';
  private secret = '';
  private phone: string | null = null;
  private isApproved = false;

  constructor(
    private readonly send: (to: string, message: object) => void,
    private readonly listener: Listener,
  ) {}

  /** The server has said yes: the page is nobody else's any more. */
  settle(): void {
    this.isApproved = true;
  }

  gone(sender: string): void {
    if (sender === this.phone) this.phone = null;
  }

  async heard(sender: string, data: unknown): Promise<void> {
    const message = read(data);
    if (!message) return;
    const isOurs = this.word !== '' && message.word === this.word;
    if (message.type === 'hello') return this.hello(sender, isOurs, message.name);
    if (!isOurs) return;
    if (message.type === 'approved') this.listener.approved();
    if (message.type === 'bye') this.listener.bye();
  }

  private async hello(sender: string, isOurs: boolean, name: unknown): Promise<void> {
    // Before anybody has approved, a phone that has gone again blocks nobody. Often it is the
    // same one, whose connection broke before it heard its word.
    const isFree = this.word === '' || (!this.isApproved && this.phone === null);
    if (!isOurs && !isFree) {
      this.send(sender, { type: 'busy' });
      return;
    }
    this.phone = sender;
    if (!isOurs) {
      this.word = random(1);
      this.secret = random(2);
      const person = typeof name === 'string' ? Array.from(name.trim()).slice(0, NAME_MAX).join('') : '';
      this.listener.paired(this.secret, person);
    }
    const { word, secret } = this;
    const hash = this.isApproved ? undefined : await fingerprint(secret);
    this.send(sender, { type: 'paired', word, hash });
  }
}
