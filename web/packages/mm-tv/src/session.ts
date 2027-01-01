/**
 * One TV and one person: what to do when. Everything that reaches outside is passed in, and time
 * is the only thing it reads itself, so the tests can play a whole evening.
 */
import type { Live, Received } from './live';
import { Final, type Answer, type Now, type Shows, type Why } from './server';

/** What stands on the screen. */
export type View =
  /** On the way to the picture, for the first time or after it was gone for long. */
  | { kind: 'loading' }
  /** The picture, and nothing else. */
  | { kind: 'picture' }
  /** The last picture stands still, and the words say why. */
  | { kind: 'again' }
  | { kind: 'paused' }
  /** There is no picture to show. */
  | { kind: 'sound' }
  | { kind: 'cannot' }
  | { kind: 'away' }
  | { kind: 'over'; why: Why };

export interface Outside {
  now(shows: Shows, streamId?: string): Promise<Now>;
  offer(offer: RTCSessionDescriptionInit): Promise<Answer>;
  connect(ask: (offer: RTCSessionDescriptionInit) => Promise<Answer>, lost: () => void): Promise<Live>;
  /** Shows what comes over the connection; `drew` is called with every picture. */
  play(live: Live, drew: () => void): void;
  /** Nothing is played any more. The last picture may stay. */
  quiet(): void;
  show(view: View, now: Now | null): void;
  /** The server has said yes for the first time. */
  settled(): void;
  /** The page closes. `says`: the server does not know yet. */
  close(says: boolean): void;
}

const SECOND = 1_000;
const MINUTE = 60 * SECOND;

/** How often the server is asked while nobody has approved, or when it does not answer. */
const ASK_MS = 5 * SECOND;
/** Without data for so long something is wrong, or the host has paused. */
const SILENT_MS = 5 * SECOND;
/** Words come a moment later: by then the server has said whether it is a pause. */
const SILENT_WORDS_MS = 6 * SECOND;
/** The next one after a connection that brought nothing takes twice as long, up to this. */
const SILENT_MOST_MS = MINUTE;
/** Sound without pictures for so long: the camera is off, or a shared screen does not change. */
const SOUND_ALONE_MS = 4 * SECOND;
/** Pictures come and none is drawn for so long: this connection is broken. */
const NOT_DRAWN_MS = 10 * SECOND;
/** A connection that has stood for so many seconds was good. Even if each ends right after that, the
 *  TV stays within the twenty offers a minute that the server allows. */
const GOOD_AFTER = 3;
/** Real data comes for so many seconds in a row, and not only the last of it. */
const FLOWS_AFTER = 5;
/** Nothing comes during a pause. After so many seconds in which something does, the host is back,
 *  whether the server has noticed or not. */
const BACK_AFTER = 2;
/** A connection that is back sooner needs no words. */
const WORDS_AFTER_MS = 1.5 * SECOND;
/** The pause before the next try grows by this, up to that. */
const TRY_STEP_MS = 0.5 * SECOND;
const TRY_MOST_MS = 5 * SECOND;
/** Not visible for so long is another input, and not a menu of the TV over our picture. */
const HIDDEN_MS = 10 * SECOND;

/** The page closes after so long: */
const UNAPPROVED_MS = 2 * MINUTE;
const AWAY_MS = 2 * MINUTE;
const NOTHING_MS = 10 * MINUTE;
const PAUSED_MS = 20 * MINUTE;
/** So long the last words stay. */
const LAST_WORDS_MS = 5 * SECOND;

type Timer = ReturnType<typeof setTimeout>;

/** Not the time of day: a TV may correct that at any moment. */
const clock = () => performance.now();

export class Session {
  private info: Now | null = null;
  private live: Live | null = null;
  private isConnecting = false;
  private hasPicture = false;
  /** There is no picture to wait for: the broadcast has none, or the camera is off. */
  private hasSound = false;
  private isOver = false;
  /** Counts connections, so that the news of an old one is known as such. */
  private turn = 0;

  private tries = 0;
  /** Connections in a row that brought nothing. */
  private silences = 0;
  private got: Received = { sound: 0, picture: 0 };
  /** When something came last, when something of a picture, and when one was drawn. */
  private bytesAt = clock();
  private pictureAt = clock();
  private drawnAt = clock();
  /** Seconds in a row in which something came. */
  private flowing = 0;
  /** Seconds for which this connection has stood. */
  private stood = 0;
  /** Connections in a row whose pictures could not be drawn. */
  private undrawn = 0;

  private isStandby = false;
  private hiddenSince: number | null = null;
  private isAway = false;

  private readonly began = clock();
  /** Since when it has been like this; null when it is not. */
  private nothingSince: number | null = clock();
  private cannotSince: number | null = null;
  private pausedSince: number | null = null;
  private awaySince: number | null = null;
  private lostSince: number | null = null;

  private asking = false;
  private asksAgain = false;
  private askTimer: Timer | undefined;
  private tryTimer: Timer | undefined;
  private readonly tick: ReturnType<typeof setInterval>;
  private said: Shows = 'connecting';

  constructor(private readonly outside: Outside) {
    this.tick = setInterval(() => void this.look(), SECOND);
    this.draw();
    this.ask();
  }

  // ---- what comes from outside --------------------------------------------------------------

  /** The phone says that it has approved this TV. */
  approved(): void {
    if (!this.info) this.ask();
  }

  /** The TV goes to sleep, or wakes up. */
  standby(yes: boolean): void {
    this.isStandby = yes;
    this.comesAndGoes();
  }

  /** Somebody chose another input, or came back to this one. Not every TV says so. */
  visible(yes: boolean): void {
    this.hiddenSince = yes ? null : (this.hiddenSince ?? clock());
    this.comesAndGoes();
  }

  /** The phone is done with this page. */
  bye(): void {
    this.end(true, 0);
  }

  // ---- how things stand ---------------------------------------------------------------------

  /** Ask the server now. While it is being asked, once more afterwards. */
  private ask(): void {
    clearTimeout(this.askTimer);
    if (this.isOver) return;
    if (this.asking) {
      this.asksAgain = true;
      return;
    }
    this.asking = true;
    this.asksAgain = false;
    this.said = this.shows();
    this.outside.now(this.said, this.info?.stream_id).then(
      (now) => this.heard(now),
      (error: unknown) => this.heardNothing(error),
    );
  }

  private askIn(ms: number): void {
    this.asking = false;
    if (this.isOver) return;
    if (this.asksAgain) return this.ask();
    clearTimeout(this.askTimer);
    this.askTimer = setTimeout(() => this.ask(), ms);
  }

  private heard(now: Now): void {
    if (this.isOver) return;
    const before = this.info;
    this.info = now;
    if (!before) {
      this.nothingSince = clock();
      this.outside.settled();
    }
    if (before && before.stream_id !== now.stream_id) {
      this.clear();
      this.silences = 0;
      this.tries = 0;
      this.nothingSince = clock();
    }
    const isPaused = now.state === 'paused' && this.flowing < BACK_AFTER;
    this.pausedSince = isPaused ? (this.pausedSince ?? clock()) : null;
    if (before?.state === 'paused' && now.state === 'live') this.startClocks();
    this.cannotSince = now.way === 'none' ? (this.cannotSince ?? clock()) : null;
    if (now.way === 'none') this.clear();
    this.connect();
    this.draw();
    this.askIn(now.ask_again_ms);
  }

  private heardNothing(error: unknown): void {
    if (this.isOver) return;
    // Before the first yes this only means that the phone has not got through yet.
    const isFinal = error instanceof Final && !(error.why === 'stopped' && !this.info);
    if (isFinal) return this.finish(error.why);
    this.askIn(ASK_MS);
  }

  /** What this TV says about itself. */
  private shows(): Shows {
    if (this.isAway) return 'away';
    if (this.cannotSince !== null) return 'cannot';
    if (this.pausedSince !== null) return 'paused';
    const isHeard = this.hasSound && this.live?.stands();
    return this.live && this.lostSince === null && (this.hasPicture || isHeard) ? 'playing' : 'connecting';
  }

  // ---- the connection -----------------------------------------------------------------------

  /** Not while the pause before the next try runs: every failure asks the server how things stand,
   *  and its answer comes through here. */
  private connect(): void {
    if (this.isOver || this.isAway || this.live || this.isConnecting || this.tryTimer) return;
    if (this.info?.way !== 'live') return;
    this.isConnecting = true;
    const turn = ++this.turn;
    const isOld = () => this.isOver || turn !== this.turn;
    const streamId = this.info.stream_id;
    const ask = async (offer: RTCSessionDescriptionInit) => {
      const answer = await this.outside.offer(offer);
      // The person has sent another broadcast meanwhile: this is not the one we know.
      if (answer.stream_id !== streamId) throw new Error('another broadcast');
      return answer;
    };
    this.outside.connect(ask, () => !isOld() && this.lost()).then(
      (live) => {
        if (isOld()) return live.close();
        this.isConnecting = false;
        this.live = live;
        this.got = { sound: 0, picture: 0 };
        this.flowing = 0;
        this.stood = 0;
        this.startClocks();
        this.outside.play(live, () => !isOld() && this.drew());
        this.draw();
      },
      (error: unknown) => {
        if (isOld()) return;
        this.isConnecting = false;
        if (error instanceof Final) return this.finish(error.why);
        this.tries++;
        this.lostSince ??= this.hasPicture ? clock() : null;
        this.ask();
        this.connectIn(Math.min(this.tries * TRY_STEP_MS, TRY_MOST_MS));
      },
    );
  }

  private connectIn(ms: number): void {
    this.stopWaiting();
    this.tryTimer = setTimeout(() => {
      this.tryTimer = undefined;
      this.connect();
    }, ms);
  }

  private stopWaiting(): void {
    clearTimeout(this.tryTimer);
    this.tryTimer = undefined;
  }

  private startClocks(): void {
    this.bytesAt = this.pictureAt = this.drawnAt = clock();
  }

  /** A picture is on the screen. */
  private drew(): void {
    this.drawnAt = clock();
    this.undrawn = 0;
    if (this.hasPicture && this.lostSince === null) return;
    this.hasPicture = true;
    this.hasSound = false;
    this.lostSince = null;
    this.draw();
  }

  /** The connection is over. The next one comes at once if this one was good, or was given up here. */
  private lost(isGivenUp = false): void {
    const wasGood = isGivenUp || this.stood >= GOOD_AFTER;
    // Words that stand already stay. Otherwise a host who sends nothing needs none: each of these
    // connections was given up for its silence, and only the time since counts.
    const hasWords = this.view().kind === 'again';
    if (isGivenUp && !hasWords) this.lostSince = null;
    this.drop();
    this.lostSince ??= hasWords ? this.bytesAt : clock();
    this.draw();
    if (wasGood) return this.connect();
    this.tries++;
    this.connectIn(Math.min(this.tries * TRY_STEP_MS, TRY_MOST_MS));
  }

  /** Nothing of the picture is left. */
  private clear(): void {
    this.drop();
    this.outside.quiet();
    this.hasPicture = false;
    this.hasSound = false;
    this.lostSince = null;
  }

  private drop(): void {
    this.turn++;
    this.isConnecting = false;
    this.stopWaiting();
    this.live?.close();
    this.live = null;
  }

  // ---- once a second ------------------------------------------------------------------------

  private async look(): Promise<void> {
    if (this.hiddenSince !== null) this.comesAndGoes();
    if (this.isTimeToClose()) return this.end(true, 0);
    const { live, turn } = this;
    if (live) {
      if (live.stands()) {
        if (++this.stood >= GOOD_AFTER) this.tries = 0;
        // Without a picture there is no other sign that it is there.
        if (this.info?.sound_only) this.needsNoPicture();
      }
      const got = await live.received().catch(() => this.got);
      if (this.isOver || turn !== this.turn) return;
      this.hears(got);
    }
    this.draw();
  }

  /** All is well without a new picture. The last one stays, if there ever was one. */
  private needsNoPicture(): void {
    this.hasSound = !this.hasPicture;
    this.lostSince = null;
  }

  private hears(got: Received): void {
    const now = clock();
    const before = this.got;
    this.got = got;
    if (got.picture !== before.picture) this.pictureAt = now;
    if (got.sound === before.sound && got.picture === before.picture) return this.hearsNothing(now);
    this.bytesAt = now;
    if (++this.flowing >= FLOWS_AFTER) this.silences = 0;
    if (this.pausedSince !== null && this.flowing >= BACK_AFTER) {
      this.pausedSince = null;
      this.startClocks();
    }
    if (this.pausedSince !== null || this.info?.sound_only) return;
    if (now - this.pictureAt >= SOUND_ALONE_MS) return this.needsNoPicture();
    // A page that is hidden draws nothing.
    const patience = Math.min(NOT_DRAWN_MS * 2 ** this.undrawn, SILENT_MOST_MS);
    if (now - this.drawnAt < patience || now - this.pictureAt > SECOND || this.hiddenSince !== null) return;
    this.undrawn++;
    this.lost(true);
  }

  private hearsNothing(now: number): void {
    this.flowing = 0;
    if (this.pausedSince !== null) return;
    const silent = now - this.bytesAt;
    // A host who has muted sends nothing: without a picture that is no fault.
    const patience = this.hasSound ? SILENT_MOST_MS : Math.min(SILENT_MS * 2 ** this.silences, SILENT_MOST_MS);
    if (silent >= SILENT_MS && silent < SILENT_MS + SECOND) this.ask();
    if (silent < patience) return;
    // The server has been asked, and does not say "paused".
    if (this.asking && silent < patience + 3 * SECOND) return;
    this.silences++;
    this.lost(true);
  }

  private comesAndGoes(): void {
    const isHidden = this.hiddenSince !== null && clock() - this.hiddenSince >= HIDDEN_MS;
    const isAway = this.isStandby || isHidden;
    if (isAway === this.isAway || this.isOver) return;
    this.isAway = isAway;
    this.awaySince = isAway ? clock() : null;
    if (isAway) {
      this.clear();
    } else {
      this.nothingSince = clock();
      this.connect();
    }
    this.draw();
    this.ask();
  }

  private isTimeToClose(): boolean {
    const now = clock();
    const longerThan = (since: number | null, ms: number) => since !== null && now - since >= ms;
    if (!this.info) return longerThan(this.began, UNAPPROVED_MS);
    const isThere = this.live?.stands() || this.pausedSince !== null || this.isAway;
    this.nothingSince = isThere ? null : (this.nothingSince ?? now);
    return (
      longerThan(this.nothingSince, NOTHING_MS) ||
      longerThan(this.cannotSince, NOTHING_MS) ||
      longerThan(this.pausedSince, PAUSED_MS) ||
      longerThan(this.awaySince, AWAY_MS)
    );
  }

  // ---- the screen ---------------------------------------------------------------------------

  private view(): View {
    if (this.isAway) return { kind: 'away' };
    if (this.cannotSince !== null) return { kind: 'cannot' };
    if (this.pausedSince !== null) return { kind: 'paused' };
    if (this.lostSince !== null) {
      // On a connection that stands nothing is wrong here: the host sends nothing, or only sound.
      const isFine = this.live?.stands() && (this.silences > 0 || this.flowing > 0);
      const hasWords = clock() - this.lostSince >= WORDS_AFTER_MS && !isFine;
      if (hasWords) return { kind: 'again' };
    } else if (this.isSilent()) {
      return { kind: 'again' };
    }
    if (this.hasPicture) return { kind: 'picture' };
    return this.hasSound ? { kind: 'sound' } : { kind: 'loading' };
  }

  private isSilent(): boolean {
    if (!this.live || !this.hasPicture || this.silences > 0) return false;
    return clock() - this.bytesAt >= SILENT_WORDS_MS;
  }

  private draw(): void {
    if (this.isOver) return;
    this.outside.show(this.view(), this.info);
    // The phone shows this word. It should not have to wait for the next question.
    if (this.info && this.shows() !== this.said) this.ask();
  }

  // ---- the end ------------------------------------------------------------------------------

  private finish(why: Why): void {
    this.outside.show({ kind: 'over', why }, this.info);
    this.end(false, LAST_WORDS_MS);
  }

  private end(says: boolean, ms: number): void {
    if (this.isOver) return;
    this.isOver = true;
    clearInterval(this.tick);
    clearTimeout(this.askTimer);
    this.drop();
    this.outside.quiet();
    setTimeout(() => this.outside.close(says), ms);
  }
}
