/** Google's library for pages on a TV: who is connected, what they say, and the end of the page. */
import { NAMESPACE } from './pairing';

/** The little of `cast_receiver_framework.js` that is used here. */
interface Framework {
  CastReceiverContext: { getInstance(): Context };
  CastReceiverOptions: new () => Record<string, unknown>;
  messages: { MessageType: Record<string, string | undefined> };
  system: { MessageType: { JSON: string }; EventType: Record<string, string> };
}
interface Context {
  getPlayerManager(): { setMessageInterceptor(type: string, interceptor: () => null): void };
  addCustomMessageListener(namespace: string, listener: (e: { senderId: string; data: unknown }) => void): void;
  addEventListener(type: string, listener: (e: Record<string, unknown>) => void): void;
  sendCustomMessage(namespace: string, senderId: string, message: unknown): void;
  setApplicationState(text: string): void;
  setLastSenderDisconnectedHandler?(handler: () => void): void;
  start(options: unknown): void;
  stop(): void;
}
declare global {
  interface Window {
    cast?: { framework?: Framework };
  }
}

/** Everything a phone can ask Google's player to do. This page has a player of its own, and
 *  anybody on the home network can send these. */
export const REFUSED = [
  'LOAD', 'PRELOAD', 'QUEUE_LOAD', 'QUEUE_INSERT', 'QUEUE_UPDATE', 'QUEUE_REMOVE', 'QUEUE_REORDER',
  'LOAD_BY_ENTITY', 'SET_CREDENTIALS', 'RESUME_SESSION', 'STORE_SESSION', 'PLAY', 'PAUSE', 'SEEK', 'STOP',
  'PLAY_AGAIN', 'SKIP_AD', 'SET_PLAYBACK_RATE', 'EDIT_TRACKS_INFO', 'EDIT_AUDIO_TRACKS', 'CUSTOM_COMMAND', 'USER_ACTION',
  'DISPLAY_STATUS', 'FOCUS_STATE',
] as const;

export interface Visitors {
  heard(sender: string, data: unknown): void;
  gone(sender: string): void;
  standby(yes: boolean): void;
  visible(yes: boolean): void;
}

export interface Cast {
  send(to: string, message: object): void;
  /** What other phones see in their list of TVs. */
  isInUse(): void;
  close(): void;
}

/** `null` when Google's library is not there. */
export function open(unused: HTMLMediaElement, visitors: Visitors): Cast | null {
  const framework = window.cast?.framework;
  if (!framework) return null;
  const context = framework.CastReceiverContext.getInstance();
  const { EventType } = framework.system;

  const player = context.getPlayerManager();
  for (const name of REFUSED) {
    const type = framework.messages.MessageType[name];
    try {
      if (type) player.setMessageInterceptor(type, () => null);
    } catch {
      // The player does not know this one, so it does nothing with it either. The library always
      // comes from Google in its newest version: none of its changes may keep the page from starting.
    }
  }
  context.addCustomMessageListener(NAMESPACE, (e) => visitors.heard(e.senderId, e.data));
  const on = (type: string | undefined, listener: (e: Record<string, unknown>) => void) => {
    if (type) context.addEventListener(type, listener);
  };
  on(EventType.SENDER_DISCONNECTED, (e) => visitors.gone(String(e.senderId)));
  on(EventType.STANDBY_CHANGED, (e) => visitors.standby(e.isStandby === true));
  // Not knowing is no "not visible".
  on(EventType.VISIBILITY_CHANGED, (e) => visitors.visible(e.isVisible !== false));
  // Otherwise the page closes when the last phone leaves politely, for example a visitor who has
  // only looked: the phone it plays for is asleep, and not connected.
  context.setLastSenderDisconnectedHandler?.(() => {});

  const options = new framework.CastReceiverOptions();
  options.customNamespaces = { [NAMESPACE]: framework.system.MessageType.JSON };
  // Google's player is not used: the page would count as idle and be closed.
  options.disableIdleTimeout = true;
  options.skipPlayersLoad = true;
  // By default it would take the first video element, which is ours.
  options.mediaElement = unused;
  options.supportedCommands = 0;
  options.enforceSupportedCommands = true;
  context.start(options);

  return {
    send(to, message) {
      try {
        context.sendCustomMessage(NAMESPACE, to, message);
      } catch {
        // That phone has just left.
      }
    },
    isInUse: () => context.setApplicationState('In use'),
    close: () => context.stop(),
  };
}
