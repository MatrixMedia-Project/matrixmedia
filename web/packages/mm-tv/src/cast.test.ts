import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { REFUSED, open, type Visitors } from './cast';

const listeners: Record<string, (e: Record<string, unknown>) => void> = {};
const interceptors: Record<string, () => unknown> = {};
let context: Record<string, ReturnType<typeof vi.fn>>;
let visitors: { [K in keyof Visitors]: ReturnType<typeof vi.fn> };

beforeEach(() => {
  context = {
    addCustomMessageListener: vi.fn((_, l) => (listeners.message = l)),
    addEventListener: vi.fn((type: string, l) => (listeners[type] = l)),
    sendCustomMessage: vi.fn(),
    setApplicationState: vi.fn(),
    setLastSenderDisconnectedHandler: vi.fn(),
    start: vi.fn(),
    stop: vi.fn(),
    getPlayerManager: vi.fn(() => ({ setMessageInterceptor: (t: string, i: () => unknown) => (interceptors[t] = i) })),
  };
  window.cast = {
    framework: {
      CastReceiverContext: { getInstance: () => context },
      CastReceiverOptions: class {},
      messages: { MessageType: Object.fromEntries(REFUSED.map((name) => [name, name])) },
      system: {
        MessageType: { JSON: 'JSON' },
        EventType: { SENDER_DISCONNECTED: 'gone', STANDBY_CHANGED: 'standby', VISIBILITY_CHANGED: 'visibility' },
      },
    } as never,
  };
  visitors = { heard: vi.fn(), gone: vi.fn(), standby: vi.fn(), visible: vi.fn() };
});
afterEach(() => {
  delete window.cast;
});

const unused = document.createElement('video');
const opened = () => open(unused, visitors as unknown as Visitors)!;

test('without Google the page knows it', () => {
  delete window.cast;
  expect(open(unused, visitors as unknown as Visitors)).toBeNull();
});

test('the page outlives its visitors, and Google gives it all the time', () => {
  opened();
  expect(context.setLastSenderDisconnectedHandler).toHaveBeenCalledTimes(1);
  const options = context.start!.mock.calls[0]![0];
  expect(options).toMatchObject({
    disableIdleTimeout: true, mediaElement: unused, supportedCommands: 0, enforceSupportedCommands: true,
    customNamespaces: { 'urn:x-cast:dev.matrixmedia.tv': 'JSON' },
  });
});

test.each(REFUSED)('%s from anybody is refused', (name) => {
  opened();
  expect(interceptors[name]!()).toBeNull();
});

/** The real one does, for a command that it lists itself. Without this no TV got beyond the logo. */
test('a library that throws at a command does not stop the page', () => {
  context.getPlayerManager = vi.fn(() => ({
    setMessageInterceptor: (type: string, i: () => unknown) => {
      if (type === 'LOAD') throw new Error('Unknown message type - LOAD');
      interceptors[type] = i;
    },
  }));
  expect(opened()).not.toBeNull();
  expect(context.start).toHaveBeenCalledTimes(1);
  expect(interceptors.STOP!()).toBeNull();
});

test('what visitors say and do is passed on', () => {
  const cast = opened();
  listeners.message!({ senderId: 'a', data: { type: 'hello' } });
  expect(visitors.heard).toHaveBeenCalledWith('a', { type: 'hello' });
  listeners.gone!({ senderId: 'a' });
  expect(visitors.gone).toHaveBeenCalledWith('a');
  // The fields as Google's library sends them (`StandbyChangedEvent`, `VisibilityChangedEvent`).
  listeners.standby!({ type: 'standbychanged', isStandby: true });
  listeners.standby!({ type: 'standbychanged', isStandby: false });
  expect(visitors.standby.mock.calls).toEqual([[true], [false]]);
  for (const isVisible of [false, true, undefined]) listeners.visibility!({ type: 'visibilitychanged', isVisible });
  expect(visitors.visible.mock.calls).toEqual([[false], [true], [true]]);
  context.sendCustomMessage!.mockImplementation(() => {
    throw new Error('gone');
  });
  expect(() => cast.send('a', {})).not.toThrow();
  cast.close();
  expect(context.stop).toHaveBeenCalled();
});
