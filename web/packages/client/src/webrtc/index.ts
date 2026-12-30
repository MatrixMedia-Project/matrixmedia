// @matrixmedia/client/webrtc — LiveKit-backed stream viewer + publisher.
//
// `livekit-client` is an OPTIONAL peer dependency; import this subpath only
// when you need live WebRTC playback/publishing and have livekit-client
// installed.

export { StreamViewer } from "./StreamViewer";

export {
  SwitchViewer,
  canConnectViaSwitch,
  switchIceServers,
  SWITCH_ICE_SERVERS,
  SWITCH_STUN_SERVERS,
  SWITCH_GATHER_TIMEOUT_MS,
  SWITCH_TURN_TIMEOUT_MS,
} from "./SwitchViewer";
export type {
  SwitchViewerEvents,
  SwitchEndedEvent,
  SwitchTrackEvent,
  SwitchCaptionSegment,
  SwitchMoveEvent,
  SwitchViewerOptions,
  SwitchViewerGrant,
} from "./SwitchViewer";
export type {
  StreamViewerOptions,
  StreamViewerEvents,
  ViewerTrackEvent,
} from "./StreamViewer";

export { StreamPublisher } from "./StreamPublisher";
export type {
  StreamPublisherOptions,
  StreamPublisherEvents,
} from "./StreamPublisher";

export { Emitter } from "./emitter";
export type { Listener } from "./emitter";
