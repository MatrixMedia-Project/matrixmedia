import 'dart:async';
import 'package:flutter/foundation.dart';
import 'event_namespaces.dart';
import 'mm_types.dart';
import 'mm_error.dart';
import 'mm_api_client.dart';
import 'mm_stream.dart';

/// Entry point for the MatrixMedia Flutter SDK.
///
/// Usage:
/// ```dart
/// final client = MMClient(serverUrl: 'http://10.0.0.105:6167');
/// await client.authenticate(openIdToken);
/// final stream = await client.joinStream(roomId: '!abc:localhost');
/// ```
class MMClient extends ChangeNotifier {
  final MMApiClient _api;
  String? _userId;
  MMStream? _activeStream;
  Future<MMStream>? _joinInFlight;
  String? _joinInFlightId;

  MMClient({
    required String serverUrl,
    String? clientHeader,
    Future<String?>? pendingClientHeader,
    Duration clientHeaderWait = const Duration(seconds: 2),
  }) : _api = MMApiClient(
         baseUrl: serverUrl,
         clientHeader: clientHeader,
         pendingClientHeader: pendingClientHeader,
         clientHeaderWait: clientHeaderWait,
       );

  // -----------------------------------------------------------------------
  // State
  // -----------------------------------------------------------------------

  bool get isAuthenticated => _api.isAuthenticated;
  String? get userId => _userId;
  MMStream? get activeStream => _activeStream;
  MMApiClient get api => _api;

  /// The server's `event_namespaces` announcement from the latest token
  /// exchange or refresh; null when it sent none. See [MMEventNamespaces]
  /// for the read list and matcher built from it.
  MMEventNamespaceAnnouncement? get eventNamespaces => _api.eventNamespaces;

  /// The `X-MM-Client` header value sent on every mm-core request.
  String? get clientHeader => _api.clientHeader;
  set clientHeader(String? value) => _api.clientHeader = value;

  // -----------------------------------------------------------------------
  // Auth
  // -----------------------------------------------------------------------

  /// Authenticate with the MM server using a Matrix OpenID token.
  ///
  /// After this call, the client is ready to create/join streams.
  Future<String> authenticate(MMOpenIdToken openIdToken) async {
    final result = await _api.authenticate(openIdToken);
    _userId = result.userId;
    notifyListeners();
    return result.userId;
  }

  /// Set an existing MM JWT token (for session restoration).
  void setToken(String mmToken, {String refreshToken = '', String? userId}) {
    _api.setToken(mmToken, refreshToken);
    _userId = userId;
    notifyListeners();
  }

  /// Logout and clear tokens.
  void logout() {
    _api.clearToken();
    _userId = null;
    _activeStream?.dispose();
    _activeStream = null;
    notifyListeners();
  }

  // -----------------------------------------------------------------------
  // Stream lifecycle
  // -----------------------------------------------------------------------

  /// Create and start a new stream as host.
  Future<MMStream> startStream({
    required String roomId,
    MMStreamConfig config = const MMStreamConfig(),
  }) async {
    if (!isAuthenticated) throw MMException.notAuthenticated();

    // Create stream via API
    final info = await _api.createStream(
      roomId: roomId,
      mediaType: config.mediaType,
      title: config.title,
      e2ee: config.e2ee,
      minTier: config.minTier,
      categoryId: config.categoryId,
      tags: config.tags,
      language: config.language,
      discoverable: config.discoverable,
    );

    // Create MMStream
    final stream = MMStream(api: _api, info: info, isHost: true);

    // Apply the go-live captions choice before publishing: a PUT failure
    // aborts before anything is on air, so there is never a live stream
    // whose consent state is unknown. Servers without the captions backend
    // answer 501: go live anyway, without captions.
    if (config.captionsOptIn != null) {
      try {
        await _api.setStreamCaptions(info.streamId, config.captionsOptIn!);
      } on MMException catch (e) {
        if (e.httpStatus != 501) rethrow;
      }
    }

    // Prefer mm-switch direct publish when available — gives mm-switch full
    // PLI control over the publisher (fast keyframes, fast viewer joins).
    if (info.useSwitchPublish) {
      await stream.publishToSwitch(
        info.switchUrl!,
        info.switchSourceId!,
        authToken: info.switchPublisherToken,
      );
    } else if (info.sfuUrl != null && info.sfuToken != null) {
      // Legacy fallback: publish via LiveKit
      await stream.connect(info.sfuUrl!, info.sfuToken!);
    }

    _activeStream = stream;
    notifyListeners();
    return stream;
  }

  /// Join an existing stream as viewer.
  Future<MMStream> joinStream({required String roomId}) {
    if (!isAuthenticated) throw MMException.notAuthenticated();
    if (_joinInFlight != null && _joinInFlightId == 'room:$roomId') {
      return _joinInFlight!;
    }
    final future = _joinStreamImpl(roomId: roomId);
    _joinInFlight = future;
    _joinInFlightId = 'room:$roomId';
    future.whenComplete(() {
      if (identical(_joinInFlight, future)) {
        _joinInFlight = null;
        _joinInFlightId = null;
      }
    }).ignore();
    return future;
  }

  Future<MMStream> _joinStreamImpl({required String roomId}) async {
    // Find active stream in room
    final streams = await _api.listRoomStreams(roomId);
    final active = streams.where((s) => s.isActive).firstOrNull;
    if (active == null) throw MMException.streamNotFound();

    // Join via API to get SFU token
    final joinResult = await _api.joinStream(active.streamId);

    // Get full stream info
    final info = await _api.getStream(active.streamId);

    // Create MMStream and connect (prefer mm-switch if available)
    final stream = MMStream(api: _api, info: info, isHost: false);
    if (joinResult.useSwitch) {
      await stream.connectViaSwitch(
        joinResult.switchUrl!,
        joinResult.switchSourceId!,
        viewerId: joinResult.switchViewerId,
        authToken: joinResult.switchViewerToken,
      );
    } else {
      await stream.connect(joinResult.sfuUrl, joinResult.sfuToken);
    }

    _activeStream = stream;
    notifyListeners();
    return stream;
  }

  /// Join a specific stream by ID.
  /// Uses mm-switch (direct Pion WebRTC with keyframe caching) when available.
  Future<MMStream> joinStreamById(String streamId) {
    if (!isAuthenticated) throw MMException.notAuthenticated();
    // One Watch = one viewer registration: a concurrent second join for
    // the same stream (double tap / two widgets firing) must share the
    // in-flight join, not register a second viewer that displaces the
    // first server-side and re-triggers a pre-roll decision.
    final active = _activeStream;
    if (active != null &&
        active.streamId == streamId &&
        active.connected &&
        !active.isDisposed) {
      return Future.value(active);
    }
    if (active != null && active.streamId == streamId) {
      // Same stream, but the previous viewing session is dead (overlay
      // disposed without leave, PC closed): drop it and join fresh
      // instead of handing back a black, never-reconnecting stream —
      // the bug that used to need a hard reload to recover from.
      active.dispose();
      _activeStream = null;
    }
    if (_joinInFlight != null && _joinInFlightId == streamId) {
      return _joinInFlight!;
    }
    final future = _joinStreamByIdImpl(streamId);
    _joinInFlight = future;
    _joinInFlightId = streamId;
    future.whenComplete(() {
      if (identical(_joinInFlight, future)) {
        _joinInFlight = null;
        _joinInFlightId = null;
      }
    }).ignore();
    return future;
  }

  Future<MMStream> _joinStreamByIdImpl(String streamId) async {
    final joinResult = await _api.joinStream(streamId);
    final info = await _api.getStream(streamId);

    final stream = MMStream(api: _api, info: info, isHost: false);
    if (joinResult.useSwitch) {
      await stream.connectViaSwitch(
        joinResult.switchUrl!,
        joinResult.switchSourceId!,
        viewerId: joinResult.switchViewerId,
        authToken: joinResult.switchViewerToken,
      );
    } else {
      await stream.connect(joinResult.sfuUrl, joinResult.sfuToken);
    }

    _activeStream = stream;
    notifyListeners();
    return stream;
  }

  /// Leave or end the active stream. Afterwards there is none, even when the
  /// server did not confirm it and this throws; see [MMStream.end].
  Future<void> disconnect() async {
    final stream = _activeStream;
    if (stream == null) return;
    try {
      await (stream.isHost ? stream.end() : stream.leave());
    } finally {
      _activeStream = null;
      notifyListeners();
    }
  }

  // -----------------------------------------------------------------------
  // Room queries
  // -----------------------------------------------------------------------

  /// List active streams in a Matrix room.
  Future<List<MMStreamInfo>> listRoomStreams(String roomId) =>
      _api.listRoomStreams(roomId);

  /// Edit a stream's title, category, tags and language. Only the fields set
  /// on [changes] are sent.
  Future<MMStreamInfo> updateStreamInfo(
    String streamId,
    MMStreamInfoChanges changes,
  ) => _api.updateStreamInfo(streamId, changes);

  /// List recordings in a Matrix room.
  Future<List<MMRecording>> listRoomRecordings(String roomId) =>
      _api.listRoomRecordings(roomId);

  @override
  void dispose() {
    _activeStream?.dispose();
    super.dispose();
  }
}
