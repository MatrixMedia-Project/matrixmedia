import './style.css';
import { open } from './cast';
import { connect } from './live';
import { Pairing } from './pairing';
import { Player } from './player';
import { Screen } from './screen';
import { Server } from './server';
import { Session } from './session';

const element = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const screen = new Screen(element('screen'));
const player = new Player(element('picture'), element('drawn'));
let session: Session | null = null;

const cast = open(element<HTMLVideoElement>('unused'), {
  heard: (sender, data) => void pairing.heard(sender, data),
  gone: (sender) => pairing.gone(sender),
  standby: (yes) => session?.standby(yes),
  visible: (yes) => session?.visible(yes),
});

const pairing = new Pairing((to, message) => cast?.send(to, message), {
  paired(secret, person) {
    // A phone that left before it approved leaves a session that never began.
    session?.bye();
    screen.person = person;
    session = begin(new Server(secret));
  },
  approved: () => session?.approved(),
  bye: () => session?.bye(),
});

function begin(server: Server): Session {
  const mine: Session = new Session({
    now: (shows, streamId) => server.now(shows, streamId),
    offer: (offer) => server.offer(offer),
    connect,
    play: (live, drew) => player.play(live, drew),
    quiet: () => player.quiet(),
    show: (view, now) => screen.show(view, now),
    settled() {
      pairing.settle();
      cast?.isInUse();
    },
    close(says) {
      if (says) void server.closes();
      if (session === mine) setTimeout(() => cast?.close(), 300);
    },
  });
  return mine;
}

if (!cast) screen.fail();
// Nobody may keep the TV by opening the page and going away.
setTimeout(() => {
  if (!session) cast?.close();
}, 2 * 60_000);
