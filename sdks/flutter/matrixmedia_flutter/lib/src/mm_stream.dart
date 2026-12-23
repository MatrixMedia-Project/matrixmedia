import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:livekit_client/livekit_client.dart';
import 'mm_types.dart';
import 'live_captions.dart';
import 'mm_api_client.dart';
import 'turn_config.dart';
import 'webrtc_platform.dart';

/// Represents an active stream connection.
///
/// Wraps a LiveKit [Room] and exposes reactive state via [ChangeNotifier].
/// Use [MMClient.joinStream] or [MMClient.startStream] to create instances.
///
/// On web, supports mm-switch direct WebRTC for low-latency source switching.
/// On mobile, falls back to LiveKit-only mode.
class MMStream extends ChangeNotifier {
  final MMApiClient _api;
  MMStreamInfo _info;
  final bool isHost;

  Room? _room;
  final PlatformWebRTC _webrtc;
  // mm-switch viewer-count polling (when using direct publish, LK room is
  // empty so the LK-based count is wrong; poll mm-switch instead).
  Timer? _viewerCountTimer;
  bool _connected = false;

  /// The attempt to connect that is under way, if any. Leaving ends it.
  Object? _connecting;
  bool _disposed = false;
  bool preRollAdRequested = false;
  int _viewerCount = 0;

  // Track state
  final List<RemoteTrackPublication> _remoteTracks = [];
  final List<LocalTrackPublication> _localTracks = [];
  bool _micEnabled = false;
  bool _cameraEnabled = false;
  bool _screenShareEnabled = false;

  MMStream({
    required MMApiClient api,
    required MMStreamInfo info,
    required this.isHost,
    @visibleForTesting PlatformWebRTC? webrtc,
  }) : _api = api,
       _info = info,
       _webrtc = webrtc ?? PlatformWebRTC() {
    _webrtc.onStateChanged = _onWebrtcStateChanged;
    _webrtc.iceServers = _resolveIceServers;
  }

  /// STUN plus this deployment's own TURN, with a credential fetched fresh
  /// for each peer connection (watchdog re-publishes included). Signed out,
  /// or when the server has no TURN, the connection runs on STUN alone.
  Future<List<Map<String, dynamic>>> _resolveIceServers() => resolveIceServers(
    _api.isAuthenticated
        ? () => _api.getTurnCredentials(streamId: streamId)
        : null,
    onFallback: (reason) =>
        debugPrint('[MMStream] no TURN from this server ($reason): STUN only'),
  );

  // -----------------------------------------------------------------------
  // Getters
  // -----------------------------------------------------------------------

  bool get connected => _connected;

  /// True after [dispose]: a disposed stream can never render again, and
  /// callers holding it (MMClient's active-stream slot) must not hand it
  /// back out as if it were live.
  bool get isDisposed => _disposed;

  /// True when the publisher watchdog gave up after repeated dead-uplink
  /// restarts. The host UI should surface this instead of a black stream.
  bool get publisherFailed => _webrtc.publisherFailed;

  /// Live-caption batches for this viewing session, pushed by mm-switch on
  /// the viewer's mm-control data channel. Silent when the streamer did not
  /// opt into captions. Available on both web and mobile switch paths.
  Stream<List<LiveCaptionSegment>> get captionBatches => _webrtc.captionBatches;
  int get viewerCount => _viewerCount;
  Room? get room => _room;
  List<RemoteTrackPublication> get remoteTracks =>
      List.unmodifiable(_remoteTracks);
  List<LocalTrackPublication> get localTracks =>
      List.unmodifiable(_localTracks);
  bool get micEnabled => _micEnabled;
  bool get cameraEnabled => _cameraEnabled;
  bool get screenShareEnabled => _screenShareEnabled;

  /// The stream's info. Changed only through [applyInfo], which tells
  /// listeners.
  MMStreamInfo get info => _info;

  /// Take the stream's info from [newInfo] (an edit's reply, or a refresh from
  /// the server) and tell listeners. The session fields [newInfo] lacks (SFU,
  /// mm-switch and E2EE details, the comment anchor) are kept, so a reply
  /// without them cannot cut the stream off; see
  /// [MMStreamInfo.withStreamFieldsOf].
  void applyInfo(MMStreamInfo newInfo) {
    _info = _info.withStreamFieldsOf(newInfo);
    if (!_disposed) notifyListeners();
  }

  String get streamId => info.streamId;
  String get title => info.title ?? 'Untitled';
  String get hostUserId => info.hostUserId;
  MMApiClient get api => _api;
  bool get usesSwitch => _webrtc.usesSwitch;

  /// The viewer's incoming MediaStream from mm-switch (web-only).
  /// Returns null on mobile.
  dynamic get switchMediaStream => _webrtc.switchMediaStream;

  /// The host's local publisher MediaStream for self-preview (web-only).
  /// Returns null on mobile.
  dynamic get publisherStream => _webrtc.publisherStream;

  // -----------------------------------------------------------------------
  // Callback from PlatformWebRTC
  // -----------------------------------------------------------------------

  void _onWebrtcStateChanged() {
    _connected = _webrtc.connected;
    _notify();
  }

  // -----------------------------------------------------------------------
  // LiveKit connection
  // -----------------------------------------------------------------------

  /// Connect to the LiveKit SFU.
  Future<void> connect(String sfuUrl, String sfuToken) async {
    if (_connected || _connecting != null) return;
    final attempt = _connecting = Object();
    try {
      final wsUrl = sfuUrl
          .replaceFirst('http:', 'ws:')
          .replaceFirst('https:', 'wss:');
      _room = Room();
      _setupRoomListeners();
      await _room!.connect(wsUrl, sfuToken);
      _connected = true;
      _notify();
    } finally {
      if (identical(_connecting, attempt)) _connecting = null;
    }
  }

  /// Connect via mm-switch (plain WebRTC).
  /// Forwards original VP8 RTP from the source. Per-viewer seq + ts rewriting
  /// ensures continuous timeline across source switches. See
  /// MM_SWITCH_IMPLEMENTATION_PLAN.md for the validated design.
  Future<void> connectViaSwitch(
    String switchUrl,
    String sourceId, {
    String? viewerId,
    String? authToken,
  }) async {
    if (_connected || _connecting != null) return;
    final attempt = _connecting = Object();
    try {
      await _webrtc.connectViaSwitch(
        switchUrl,
        sourceId,
        viewerId: viewerId,
        authToken: authToken,
      );
      _connected = _webrtc.connected;
      _startViewerCountPolling();
      _notify();
    } finally {
      if (identical(_connecting, attempt)) _connecting = null;
    }
  }

  /// Poll mm-core for accurate viewer counts. When using direct publish,
  /// the LiveKit room is empty so the LK-based count is always 0. This uses
  /// the authenticated fleet-proxy count rather than mm-switch's direct list,
  /// which requires the switch server role and would otherwise return 401.
  void _startViewerCountPolling() {
    _viewerCountTimer?.cancel();
    var asking = false;
    Future<void> tick() async {
      if (_disposed || asking) return;
      asking = true;
      try {
        final count = await _api.getStreamViewerCount(streamId);
        if (count != _viewerCount) {
          _viewerCount = count;
          _notify();
        }
      } catch (_) {
        /* ignore transient errors */
      } finally {
        asking = false;
      }
    }

    tick();
    _viewerCountTimer = Timer.periodic(
      const Duration(seconds: 15),
      (_) => tick(),
    );
  }

  void _cancelViewerCountPolling() {
    _viewerCountTimer?.cancel();
    _viewerCountTimer = null;
  }

  /// Host-side: capture camera+mic and publish directly to mm-switch as
  /// `sourceId`. Bypasses LiveKit for the streaming path so mm-switch can
  /// PLI the publisher directly (no keyframe delay) and viewers see fast
  /// source switching. LiveKit may still be connected in parallel for
  /// recording purposes -- call `connect()` separately if needed.
  Future<void> publishToSwitch(
    String switchUrl,
    String sourceId, {
    String? authToken,
  }) async {
    final wasPublishing = _webrtc.publisherStream != null;
    try {
      await _webrtc.publishToSwitch(switchUrl, sourceId, authToken: authToken);
    } catch (_) {
      // An earlier publisher makes room for this one, so nothing goes out any
      // more. It runs on only when the camera was refused.
      if (wasPublishing && _webrtc.publisherStream == null) {
        _connected = false;
        _cameraEnabled = false;
        _micEnabled = false;
        _cancelViewerCountPolling();
      }
      // Camera and microphone are off again: the preview has to go.
      _notify();
      rethrow;
    }
    _cameraEnabled = _webrtc.cameraEnabled;
    _micEnabled = _webrtc.micEnabled;
    _connected = _webrtc.connected;
    _startViewerCountPolling();
    _notify();
  }

  /// Host-side: stop the mm-switch publisher.
  void stopPublishing() {
    _webrtc.stopPublishing();
    _cameraEnabled = false;
    _micEnabled = false;
    _notify();
  }

  void _setupRoomListeners() {
    final room = _room;
    if (room == null) return;

    // A room that was left still closes, and says so. By then the stream may
    // have been joined again.
    room.addListener(() {
      if (identical(room, _room)) _onRoomEvent();
    });

    // Listen for track events
    room.createListener()
      ..on<TrackSubscribedEvent>((event) {
        if (!identical(room, _room)) return;
        _remoteTracks.add(event.publication);
        _notify();
      })
      ..on<TrackUnsubscribedEvent>((event) {
        if (!identical(room, _room)) return;
        _remoteTracks.remove(event.publication);
        _notify();
      })
      ..on<ParticipantConnectedEvent>((event) {
        if (!identical(room, _room)) return;
        _viewerCount = room.remoteParticipants.length + 1;
        _notify();
      })
      ..on<ParticipantDisconnectedEvent>((event) {
        if (!identical(room, _room)) return;
        _viewerCount = room.remoteParticipants.length + 1;
        _notify();
      })
      ..on<RoomDisconnectedEvent>((event) {
        if (!identical(room, _room)) return;
        _connected = false;
        _notify();
      });
  }

  void _onRoomEvent() {
    if (_disposed) return;
    _viewerCount = (_room?.remoteParticipants.length ?? 0) + 1;
  }

  // -----------------------------------------------------------------------
  // Media controls (host only)
  // -----------------------------------------------------------------------

  /// Enable/disable microphone.
  Future<void> setMicrophoneEnabled(bool enabled) async {
    if (_webrtc.publisherStream != null) {
      // mm-switch direct publish: toggle audio tracks on the MediaStream
      _webrtc.setMicEnabled(enabled);
    } else {
      await _room?.localParticipant?.setMicrophoneEnabled(enabled);
    }
    _micEnabled = enabled;
    _notify();
  }

  /// Enable/disable camera.
  Future<void> setCameraEnabled(bool enabled) async {
    if (_webrtc.publisherStream != null) {
      _webrtc.setCameraEnabled(enabled);
    } else {
      await _room?.localParticipant?.setCameraEnabled(enabled);
      if (enabled) _updateLocalTracks();
    }
    _cameraEnabled = enabled;
    _notify();
  }

  /// Enable/disable screen sharing.
  Future<void> setScreenShareEnabled(bool enabled) async {
    await _room?.localParticipant?.setScreenShareEnabled(enabled);
    _screenShareEnabled = enabled;
    if (enabled) _updateLocalTracks();
    _notify();
  }

  /// Set audio output volume (0.0 to 1.0).
  void setVolume(double volume) {
    // Volume control via LiveKit
    // LiveKit handles volume at the track level
  }

  void _updateLocalTracks() {
    _localTracks.clear();
    final local = _room?.localParticipant;
    if (local != null) {
      _localTracks.addAll(local.trackPublications.values);
    }
  }

  // -----------------------------------------------------------------------
  // Stream lifecycle
  // -----------------------------------------------------------------------

  /// How long [leave] and [end] wait for the server, and for each step of
  /// closing a connection.
  static const _timeLimit = Duration(seconds: 5);

  /// Leave the stream (viewer).
  ///
  /// The connection is closed first, then the server is told. An error of the
  /// server, or a [TimeoutException], is passed on; the stream is left here
  /// all the same.
  Future<void> leave() async {
    await _disconnect();
    await _api.leaveStream(streamId).timeout(_timeLimit);
  }

  /// End the stream (host only).
  ///
  /// Camera and microphone are switched off first, whatever the server does
  /// after that. An error of the server, or a [TimeoutException], is passed
  /// on: nothing is sent any more, but the server did not confirm the end.
  /// It then ends the stream by itself, because the host is gone.
  Future<void> end() async {
    await _disconnect();
    await _api.endStream(streamId).timeout(_timeLimit);
  }

  Future<void> _disconnect() async {
    _cancelViewerCountPolling();
    final room = _room;
    _room = null;
    // Left from here on: the stream can be joined again while the old
    // connection still closes.
    _connected = false;
    _connecting = null;
    preRollAdRequested = false;
    _cameraEnabled = false;
    _micEnabled = false;
    _screenShareEnabled = false;
    _remoteTracks.clear();
    _localTracks.clear();
    // Camera and microphone first, on both transports.
    await _attempt(() => _webrtc.disconnect(isHost: isHost));
    if (room != null) {
      await _attempt(() async {
        for (final publication
            in room.localParticipant?.trackPublications.values.toList() ??
                const <LocalTrackPublication>[]) {
          await publication.track?.stop();
        }
      });
    }
    _notify();
    if (room != null) {
      await _attempt(room.disconnect);
      await _attempt(room.dispose);
    }
  }

  /// Run one step of closing down. A step that fails or hangs must not keep
  /// the next ones from running.
  Future<void> _attempt(Future<void> Function() step) async {
    try {
      await step().timeout(_timeLimit);
    } catch (e) {
      debugPrint('[MMStream] closing down: $e');
    }
  }

  void _notify() {
    if (!_disposed) notifyListeners();
  }

  @override
  void dispose() {
    _disposed = true;
    _connected = false;
    _cancelViewerCountPolling();
    _webrtc.dispose();
    _room?.disconnect();
    _room?.dispose();
    _room = null;
    super.dispose();
  }
}
