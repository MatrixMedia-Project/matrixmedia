import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';
import 'package:flutter_webrtc/flutter_webrtc.dart';

import 'live_captions.dart';
import 'publish_watchdog.dart';
import 'switch_offer.dart';
import 'turn_config.dart';

/// Mobile implementation of platform-specific WebRTC operations.
///
/// Uses `flutter_webrtc` for direct WebRTC connections to mm-switch
/// on Android and iOS. Mirrors the web implementation's API surface.
class PlatformWebRTC {
  RTCPeerConnection? _switchPc;
  MediaStream? _switchMediaStream;

  /// Viewer video tracks in arrival order (one per codec from the
  /// switch); used to rebuild the rendered stream on a codec change.
  final List<MediaStreamTrack> _viewerVideoTracks = [];
  RTCPeerConnection? _publisherPc;
  MediaStream? _publisherMediaStream;
  Timer? _watchdogTimer;
  bool _watchdogTickRunning = false;
  final PublishWatchdog _watchdog = PublishWatchdog();

  /// Goes up whenever publishing starts or is stopped. A step that finds
  /// another number than its own comes too late and must not go on air.
  int _publishRun = 0;

  /// Callback invoked when connection or track state changes.
  void Function()? onStateChanged;
  bool _viewerConnecting = false;

  /// Goes up whenever the viewer connects or leaves. An attempt that finds
  /// another number than its own was left; the viewer state may belong to the
  /// next one already.
  int _viewerRun = 0;
  bool connected = false;
  bool cameraEnabled = false;
  bool micEnabled = false;

  /// True when the publisher watchdog gave up after [PublishWatchdog.maxRestarts]
  /// dead-uplink restarts. The host UI should surface this (check uplink/VPN)
  /// instead of showing a silently black stream.
  bool publisherFailed = false;

  bool get usesSwitch => _switchPc != null;
  MediaStream? get switchMediaStream => _switchMediaStream;
  MediaStream? get publisherStream => _publisherMediaStream;

  RTCDataChannel? _controlChannel;
  final _captionController =
      StreamController<List<LiveCaptionSegment>>.broadcast();

  /// Live-caption batches pushed by mm-switch on the viewer's mm-control
  /// data channel. Emits only for caption traffic the streamer opted into;
  /// stays silent otherwise.
  /// Rebuilds the rendered stream around the newest video track after
  /// a codec change announced on mm-control (ad VP8 -> programme H264
  /// would otherwise leave the renderer on the ended ad track).
  Future<void> _handleCodecSwitch(String codec, int run) async {
    if (_viewerVideoTracks.isEmpty) return;
    final active = _viewerVideoTracks.last;
    final rebuilt = await createLocalMediaStream('switch-active');
    // Left meanwhile: the picture may be the one of the next connection.
    if (run != _viewerRun) return;
    final old = _switchMediaStream;
    if (old != null) {
      for (final track in old.getAudioTracks()) {
        await rebuilt.addTrack(track);
        if (run != _viewerRun) return;
      }
    }
    await rebuilt.addTrack(active);
    if (run != _viewerRun) return;
    _switchMediaStream = rebuilt;
    debugPrint(
      '[PlatformWebRTC-mobile] codec switch to $codec: rendering newest video track',
    );
    onStateChanged?.call();
  }

  Stream<List<LiveCaptionSegment>> get captionBatches =>
      _captionController.stream;

  /// ICE servers for each new peer connection (viewer, publisher and every
  /// watchdog re-publish). `MMStream` points this at the deployment's own
  /// TURN credentials; on its own it is STUN only.
  Future<List<Map<String, dynamic>>> Function() iceServers = () async =>
      buildIceServers(null);

  /// Connect as a viewer via mm-switch (plain WebRTC).
  Future<void> connectViaSwitch(
    String switchUrl,
    String sourceId, {
    String? viewerId,
    String? authToken,
  }) async {
    if (connected || _viewerConnecting) return;
    _viewerConnecting = true;
    final run = ++_viewerRun;
    var watching = false;
    try {
      await _connectViaSwitchImpl(
        switchUrl,
        sourceId,
        run,
        viewerId: viewerId,
        authToken: authToken,
      );
      watching = true;
    } finally {
      if (run == _viewerRun) {
        _viewerConnecting = false;
        // Don't leave a half-negotiated PC behind for the next attempt.
        if (!watching) _closeViewerPc().ignore();
      }
    }
  }

  void _checkWatching(int run) {
    if (run != _viewerRun) throw StateError('the stream was left');
  }

  Future<void> _connectViaSwitchImpl(
    String switchUrl,
    String sourceId,
    int run, {
    String? viewerId,
    String? authToken,
  }) async {
    // Close any previous viewer PC so a re-watch starts fresh.
    await _closeViewerPc();
    final id = (viewerId != null && viewerId.isNotEmpty)
        ? viewerId
        : 'v-${DateTime.now().millisecondsSinceEpoch}';
    debugPrint(
      '[PlatformWebRTC-mobile] connecting to mm-switch: $switchUrl source=$sourceId viewer=$id',
    );

    final servers = await iceServers();
    _checkWatching(run);
    final pc = await createPeerConnection({'iceServers': servers});
    if (run != _viewerRun) pc.close().ignore();
    _checkWatching(run);
    _switchPc = pc;

    // Add recv-only transceivers for audio + video.
    await pc.addTransceiver(
      kind: RTCRtpMediaType.RTCRtpMediaTypeAudio,
      init: RTCRtpTransceiverInit(direction: TransceiverDirection.RecvOnly),
    );
    // TWO video transceivers: the switch sends VP8 and H264 on separate
    // tracks, and SDP only announces tracks bound to an offered
    // transceiver. With one, the second track's RTP is dropped by the
    // client as unknown-SSRC (proven live against the web path).
    await pc.addTransceiver(
      kind: RTCRtpMediaType.RTCRtpMediaTypeVideo,
      init: RTCRtpTransceiverInit(direction: TransceiverDirection.RecvOnly),
    );
    await pc.addTransceiver(
      kind: RTCRtpMediaType.RTCRtpMediaTypeVideo,
      init: RTCRtpTransceiverInit(direction: TransceiverDirection.RecvOnly),
    );

    pc.onTrack = (RTCTrackEvent event) {
      if (run != _viewerRun) return;
      debugPrint('[PlatformWebRTC-mobile] onTrack: kind=${event.track.kind}');
      if (event.track.kind == 'video') _viewerVideoTracks.add(event.track);
      if (event.streams.isNotEmpty) {
        _switchMediaStream = event.streams[0];
      }
      onStateChanged?.call();
    };

    pc.onIceConnectionState = (RTCIceConnectionState state) {
      debugPrint('[PlatformWebRTC-mobile] ICE: $state');
      // A connection that was closed says so later.
      if (run != _viewerRun) return;
      connected =
          state == RTCIceConnectionState.RTCIceConnectionStateConnected ||
          state == RTCIceConnectionState.RTCIceConnectionStateCompleted;
      onStateChanged?.call();
    };

    // mm-control data channel: the viewer opens it, the switch pushes
    // live-caption batches over it (`{"type":"caption",...}`). Mirrors iOS
    // `MMSwitchViewer` and the `dart:html` web path above.
    final control = await pc.createDataChannel(
      'mm-control',
      RTCDataChannelInit(),
    );
    _checkWatching(run);
    _controlChannel = control;
    control.onMessage = (RTCDataChannelMessage message) {
      if (run != _viewerRun) return;
      if (message.isBinary) return;
      // Codec handoff (ad <-> programme across VP8/H264): follow the
      // switch's announcement or the renderer keeps the ended ad track.
      try {
        final msg = jsonDecode(message.text) as Map<String, dynamic>;
        if (msg['type'] == 'codec') {
          _handleCodecSwitch('${msg['video']}', run);
          return;
        }
      } catch (_) {
        // Not JSON: fall through to caption parsing.
      }
      final batch = parseCaptionBatch(message.text);
      if (batch == null || batch.isEmpty) return;
      if (!_captionController.isClosed) _captionController.add(batch);
    };

    final offer = await pc.createOffer({
      'offerToReceiveAudio': true,
      'offerToReceiveVideo': true,
    });
    await pc.setLocalDescription(offer);

    // Wait for ICE gathering.
    await Future.delayed(const Duration(milliseconds: 500));

    final localDesc = await pc.getLocalDescription();
    final headers = <String, String>{'Content-Type': 'application/json'};
    if (authToken != null && authToken.isNotEmpty) {
      headers['Authorization'] = 'Bearer $authToken';
    }
    _checkWatching(run);
    final resp = await postSwitchOffer(
      Uri.parse('$switchUrl/api/viewers/offer'),
      headers: headers,
      body: jsonEncode({
        'id': id,
        'source_id': sourceId,
        'offer': {'type': localDesc?.type, 'sdp': localDesc?.sdp},
      }),
    );
    if (resp.statusCode != 200) {
      throw Exception('mm-switch: ${resp.statusCode}');
    }
    _checkWatching(run);

    final result = jsonDecode(resp.body) as Map<String, dynamic>;
    final answer = result['answer'] as Map<String, dynamic>;
    await pc.setRemoteDescription(
      RTCSessionDescription(
        answer['sdp'] as String?,
        answer['type'] as String?,
      ),
    );
    _checkWatching(run);
    connected = true;
    debugPrint('[PlatformWebRTC-mobile] connected to mm-switch');
    onStateChanged?.call();
  }

  /// Host-side: capture camera+mic and publish directly to mm-switch.
  Future<void> publishToSwitch(
    String switchUrl,
    String sourceId, {
    String? authToken,
  }) async {
    debugPrint(
      '[PlatformWebRTC-mobile] publishing to mm-switch: $switchUrl as $sourceId',
    );

    final run = ++_publishRun;
    final stream = await navigator.mediaDevices.getUserMedia({
      'video': true,
      'audio': true,
    });
    if (run == _publishRun) {
      // An earlier publisher would keep the camera on with nobody to stop it.
      _closePublisher();
      _publisherMediaStream = stream;
    }
    var published = false;
    try {
      _checkPublishing(run, stream);
      await _connectPublisherPc(switchUrl, sourceId, run, authToken: authToken);
      published = true;
    } finally {
      // Nobody publishes: camera and microphone must not stay on.
      if (!published) {
        if (identical(_publisherMediaStream, stream)) {
          _closePublisher();
          connected = false;
        } else {
          stream.getTracks().forEach((t) => t.stop());
        }
      }
    }

    cameraEnabled = stream.getVideoTracks().isNotEmpty;
    micEnabled = stream.getAudioTracks().isNotEmpty;
    connected = true;
    debugPrint('[PlatformWebRTC-mobile] published to mm-switch as $sourceId');
    _startPublisherWatchdog(switchUrl, sourceId, authToken);
    onStateChanged?.call();
  }

  /// The stream counts, too: while a new publish waits for the camera, the
  /// watchdog may still replace the connection of the one before, and that has
  /// to end once the new camera is there.
  void _checkPublishing(int run, MediaStream stream) {
    if (run != _publishRun || !identical(stream, _publisherMediaStream)) {
      throw StateError('publishing was stopped');
    }
  }

  /// Creates a fresh publisher peer connection over the already-captured
  /// [_publisherMediaStream] tracks and negotiates it with mm-switch as
  /// `sourceId`.
  ///
  /// When that fails the connection is closed. The tracks stay on, because the
  /// watchdog tries again with them; [publishToSwitch] stops them itself.
  Future<void> _connectPublisherPc(
    String switchUrl,
    String sourceId,
    int run, {
    String? authToken,
  }) async {
    final stream = _publisherMediaStream;
    if (stream == null) {
      throw StateError('publish requested with no captured media stream');
    }
    final servers = await iceServers();
    _checkPublishing(run, stream);
    final pc = await createPeerConnection({'iceServers': servers});
    var published = false;
    try {
      _checkPublishing(run, stream);
      _publisherPc = pc;
      await _negotiatePublisher(
        pc,
        stream,
        switchUrl,
        sourceId,
        run,
        authToken: authToken,
      );
      published = true;
    } finally {
      if (!published) {
        pc.close().ignore();
        if (identical(_publisherPc, pc)) _publisherPc = null;
      }
    }
  }

  Future<void> _negotiatePublisher(
    RTCPeerConnection pc,
    MediaStream stream,
    String switchUrl,
    String sourceId,
    int run, {
    String? authToken,
  }) async {
    for (final t in stream.getTracks()) {
      await pc.addTrack(t, stream);
    }

    pc.onIceConnectionState = (RTCIceConnectionState state) {
      debugPrint('[PlatformWebRTC-mobile] publisher ICE: $state');
    };

    final offer = await pc.createOffer();
    await pc.setLocalDescription(offer);
    await Future.delayed(const Duration(milliseconds: 500));

    final localDesc = await pc.getLocalDescription();
    final pubHeaders = <String, String>{'Content-Type': 'application/json'};
    if (authToken != null && authToken.isNotEmpty) {
      pubHeaders['Authorization'] = 'Bearer $authToken';
    }
    _checkPublishing(run, stream);
    final resp = await postSwitchOffer(
      Uri.parse('$switchUrl/api/publish/offer'),
      headers: pubHeaders,
      body: jsonEncode({
        'id': sourceId,
        'offer': {'type': localDesc?.type, 'sdp': localDesc?.sdp},
      }),
    );
    if (resp.statusCode != 200) {
      throw Exception('mm-switch publish: ${resp.statusCode} ${resp.body}');
    }
    _checkPublishing(run, stream);
    final result = jsonDecode(resp.body) as Map<String, dynamic>;
    final answer = result['answer'] as Map<String, dynamic>;
    await pc.setRemoteDescription(
      RTCSessionDescription(
        answer['sdp'] as String?,
        answer['type'] as String?,
      ),
    );
    _checkPublishing(run, stream);
  }

  /// Dead-uplink watchdog: samples `outbound-rtp bytesSent` every 2.5s;
  /// ~10s of zero growth means RTP is blackholed, so the peer connection
  /// is closed and re-published under the same stream id.
  void _startPublisherWatchdog(
    String switchUrl,
    String sourceId,
    String? authToken,
  ) {
    _cancelPublisherWatchdog();
    _watchdog.reset();
    _watchdogTimer = Timer.periodic(const Duration(milliseconds: 2500), (_) {
      _watchdogTick(switchUrl, sourceId, authToken);
    });
  }

  void _cancelPublisherWatchdog() {
    _watchdogTimer?.cancel();
    _watchdogTimer = null;
  }

  Future<void> _watchdogTick(
    String switchUrl,
    String sourceId,
    String? authToken,
  ) async {
    if (_publisherMediaStream == null || _watchdogTickRunning) return;
    final run = _publishRun;
    // Null after a restart that failed: nothing goes out, so it counts as a
    // stall and the next restart (or giving up) comes in its turn.
    final pc = _publisherPc;
    _watchdogTickRunning = true;
    try {
      final stats = await pc?.getStats();
      if (run != _publishRun) return;
      final bytes = sumOutboundBytesSent([...?stats?.map((s) => s.values)]);
      switch (_watchdog.sample(bytes)) {
        case WatchdogAction.ok:
          break;
        case WatchdogAction.restart:
          debugPrint(
            '[PlatformWebRTC-mobile] publisher stalled '
            '(outbound bytesSent=$bytes, no growth ~10s): re-publishing '
            '$sourceId (attempt ${_watchdog.restarts}/${_watchdog.maxRestarts})',
          );
          _publisherPc?.close();
          _publisherPc = null;
          try {
            await _connectPublisherPc(
              switchUrl,
              sourceId,
              run,
              authToken: authToken,
            );
            connected = true;
          } catch (e) {
            debugPrint('[PlatformWebRTC-mobile] publisher restart failed: $e');
          }
          onStateChanged?.call();
          break;
        case WatchdogAction.failed:
          _cancelPublisherWatchdog();
          publisherFailed = true;
          debugPrint(
            '[PlatformWebRTC-mobile] publisher still stalled after '
            '${_watchdog.maxRestarts} restarts (bytesSent=$bytes): giving '
            'up — check uplink/VPN/firewall, then rejoin',
          );
          onStateChanged?.call();
          break;
      }
    } catch (e) {
      debugPrint('[PlatformWebRTC-mobile] publisher watchdog tick failed: $e');
    } finally {
      _watchdogTickRunning = false;
    }
  }

  /// Host-side: stop the mm-switch publisher.
  void stopPublishing() {
    _publishRun++;
    _closePublisher();
    onStateChanged?.call();
  }

  /// Switches camera and microphone off and closes the publisher connection.
  void _closePublisher() {
    _cancelPublisherWatchdog();
    _watchdog.reset();
    publisherFailed = false;
    _publisherMediaStream?.getTracks().forEach((t) => t.stop());
    _publisherPc?.close();
    _publisherPc = null;
    _publisherMediaStream = null;
    cameraEnabled = false;
    micEnabled = false;
  }

  /// Enable/disable microphone on the publisher MediaStream.
  void setMicEnabled(bool enabled) {
    if (_publisherMediaStream != null) {
      for (final t in _publisherMediaStream!.getAudioTracks()) {
        t.enabled = enabled;
      }
    }
  }

  /// Enable/disable camera on the publisher MediaStream.
  void setCameraEnabled(bool enabled) {
    if (_publisherMediaStream != null) {
      for (final t in _publisherMediaStream!.getVideoTracks()) {
        t.enabled = enabled;
      }
    }
  }

  /// Closes the viewer peer connection and drops its MediaStream so
  /// the next connect (and its renderer) start from a clean slate.
  Future<void> _closeViewerPc() async {
    final pc = _switchPc;
    _switchPc = null;
    _viewerVideoTracks.clear();
    _switchMediaStream = null;
    connected = false;
    await pc?.close();
  }

  /// Disconnect and clean up all WebRTC resources.
  Future<void> disconnect({bool isHost = false}) async {
    _viewerRun++;
    _viewerConnecting = false;
    _publishRun++;
    _cancelPublisherWatchdog();
    _watchdog.reset();
    publisherFailed = false;
    _publisherMediaStream?.getTracks().forEach((t) => t.stop());
    // Everything is let go of before the first wait: closing can take long,
    // and what is here after it may belong to the next connection.
    final publisherPc = _publisherPc;
    final controlChannel = _controlChannel;
    _publisherPc = null;
    _publisherMediaStream = null;
    _controlChannel = null;
    cameraEnabled = false;
    micEnabled = false;
    await Future.wait([
      ?publisherPc?.close(),
      _closeViewerPc(),
      ?controlChannel?.close(),
    ]);
  }

  void dispose() {
    _viewerRun++;
    _publishRun++;
    _cancelPublisherWatchdog();
    connected = false;
    _switchPc?.close();
    _switchPc = null;
    _publisherMediaStream?.getTracks().forEach((t) => t.stop());
    _publisherPc?.close();
    _publisherPc = null;
    _publisherMediaStream = null;
    _controlChannel?.close();
    _controlChannel = null;
    _captionController.close();
  }
}
