/** What stands over the picture, or in its place. */
import logo from './logo.svg?raw';
import type { Now, Why } from './server';
import type { View } from './session';
import { words } from './words';

/** So long the title stays over a picture that has just begun. */
const TITLE_MS = 6_000;
/** Words on a dark screen move on after so long: they would stay on it for good otherwise. */
const WANDER_MS = 30_000;
const PLACES = 4;

const LAST_WORDS: Record<Why, string> = {
  stopped: words.stopped,
  no_access: words.noAccess,
  ended: words.over,
};

export class Screen {
  private readonly logo = document.createElement('div');
  private readonly spinner = document.createElement('div');
  private readonly card = document.createElement('div');
  private readonly headline = document.createElement('div');
  private readonly line = document.createElement('div');
  private drawn = '';
  private kind: View['kind'] | null = null;
  private titleTimer: ReturnType<typeof setTimeout> | undefined;

  constructor(
    private readonly root: HTMLElement,
    /** For whom it plays, as the phone has said. */
    public person = '',
  ) {
    this.logo.className = 'logo';
    // A file of this package, no text from outside.
    this.logo.innerHTML = logo;
    this.spinner.className = 'spinner';
    this.card.className = 'card';
    this.headline.className = 'headline';
    this.line.className = 'line';
    this.card.append(this.headline, this.line);
    root.append(this.logo, this.spinner, this.card);
    let place = 0;
    setInterval(() => {
      place = (place + 1) % PLACES;
      root.dataset.place = String(place);
    }, WANDER_MS);
    root.dataset.place = '0';
    this.show({ kind: 'loading' }, null);
  }

  show(view: View, now: Now | null): void {
    const host = now?.host_name ?? '';
    const title = now?.title?.trim() ?? '';
    const begins = view.kind === 'picture' && this.kind !== 'picture' && this.kind !== 'again';
    this.kind = view.kind;
    if (begins) {
      clearTimeout(this.titleTimer);
      this.root.classList.add('begins');
      this.titleTimer = setTimeout(() => this.root.classList.remove('begins'), TITLE_MS);
    }
    const [headline, line] = this.text(view, title, host);
    const drawn = [view.kind, headline, line].join('\n');
    if (drawn === this.drawn) return;
    this.drawn = drawn;
    this.root.dataset.view = view.kind;
    this.headline.textContent = headline;
    this.line.textContent = line;
    this.card.hidden = headline === '' && line === '';
  }

  /** Nothing of this can work: Google's library did not load. */
  fail(): void {
    this.root.dataset.view = 'over';
    this.headline.textContent = words.didNotStart;
    this.line.textContent = '';
    this.card.hidden = false;
  }

  private text(view: View, title: string, host: string): [string, string] {
    switch (view.kind) {
      case 'loading':
        return [this.person ? words.forPerson(this.person) : '', title || host];
      case 'picture':
        return title ? [title, host] : [host, ''];
      case 'sound':
        return title ? [title, host] : [host, ''];
      case 'again':
        return [words.connectingAgain, ''];
      case 'paused':
        return [words.paused(host), title];
      case 'cannot':
        return [words.cannotShow, title];
      case 'away':
        return ['', ''];
      case 'over':
        return [LAST_WORDS[view.why], title];
    }
  }
}
