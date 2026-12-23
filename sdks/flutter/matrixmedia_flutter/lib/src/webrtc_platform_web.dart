import 'dart:async';
import 'dart:convert';
import 'dart:html' as html;
import 'dart:js_interop';

import 'package:flutter/foundation.dart';
import 'live_captions.dart';
import 'publish_log.dart';
import 'publish_watchdog.dart';
import 'switch_offer.dart';
import 'turn_config.dart';

/// `dart:html` exposes no `addTransceiver` binding, so just that method is
/// declared via `dart:js_interop`. The `dart:html` peer connection object is
/// the underlying JS RTCPeerConnection, so this cast is sound on web.
extension type _JsRtcPeerConnection._(JSObject _) implements JSObject {
  external JSAny? addTransceiver(JSString kind, _RtcTransceiverInit init);
}

extension type _RtcTransceiverInit._(JSObject _) implements JSObject {
  external factory _RtcTransceiverInit({JSString direction});
}

/// Web implementation of platform-specific WebRTC operations.
///
/// Uses `dart:html` RtcPeerConnection and MediaStream for direct WebRTC
/// connections to mm-switch. Only compiled on web targets.
class PlatformWebRTC {
  /// Wait until ICE gathering completes (or [timeout] elapses) before the
  /// offer is read. A fixed short delay is not enough: STUN/TURN lookups
  /// routinely take longer than a few hundred milliseconds, and an offer
  /// sent without srflx/relay candidates leaves the switch with only the
  /// browser's (unreachable) host candidates — publish and view both fail
  /// silently with zero RTP flowing.
  ///
  /// `dart:html` exposes no gathering-state-change stream, so completion is
  /// detected two ways: the null candidate at the end of [onIceCandidate],
  /// plus polling [iceGatheringState] in case gathering already finished.
  static Future<void> waitIceGatheringComplete(
    html.RtcPeerConnection pc, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    if (pc.iceGatheringState == 'complete') return;
    final completer = Completer<void>();
    late StreamSubscription<html.RtcPeerConnectionIceEvent> sub;
    Timer? timer;
    Timer? poller;
    void done() {
      if (completer.isCompleted) return;
      completer.complete();
      timer?.cancel();
      poller?.cancel();
      sub.cancel();
    }

    sub = pc.onIceCandidate.listen((event) {
      if (event.candidate == null) done();
    });
    poller = Timer.periodic(const Duration(milliseconds: 200), (_) {
      if (pc.iceGatheringState == 'complete') done();
    });
    timer = Timer(timeout, done);
    await completer.future;
  }

  html.RtcPeerConnection? _switchPc;
  html.MediaStream? _switchMediaStream;

  /// Video tracks received on the viewer PC, in arrival order. The switch
  /// sends one track per codec (VP8 ads, H264 programme); a <video>
  /// element renders only the first video track of its stream, so on a
  /// codec change the exposed stream is rebuilt around the newest live
  /// video track (see _handleCodecSwitch).
  final List<html.MediaStreamTrack> _viewerVideoTracks = [];
  html.RtcPeerConnection? _publisherPc;
  html.MediaStream? _publisherMediaStream;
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
  html.MediaStream? get switchMediaStream => _switchMediaStream;
  html.MediaStream? get publisherStream => _publisherMediaStream;

  final _captionController =
      StreamController<List<LiveCaptionSegment>>.broadcast();

  /// Live-caption batches pushed by mm-switch on the viewer's mm-control
  /// data channel. Emits only for caption traffic the streamer opted into;
  /// stays silent otherwise.
  Stream<List<LiveCaptionSegment>> get captionBatches =>
      _captionController.stream;

  /// ICE servers for each new peer connection (viewer, publisher and every
  /// watchdog re-publish). `MMStream` points this at the deployment's own
  /// TURN credentials; on its own it is STUN only.
  Future<List<Map<String, dynamic>>> Function() iceServers = () async =>
      buildIceServers(null);

  /// Connect as a viewer via mm-switch (plain WebRTC).
  ///
  /// Media lines are added with explicit recvonly transceivers rather than
  /// the legacy `offerToReceiveAudio/Video` flags: Safari ignores those
  /// flags and produces an offer with zero m-lines, which the switch
  /// rejects (`SetRemoteDescription called with no ice-ufrag`). This mirrors
  /// the mobile implementation, which also uses explicit transceivers.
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
        if (!watching) _closeViewerPc();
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
    // A re-connect (leave -> watch again, or a retry on the same
    // MMStream) must not leak or reuse the previous peer connection:
    // close it and drop its MediaStream before creating fresh ones.
    _closeViewerPc();
    final id = (viewerId != null && viewerId.isNotEmpty)
        ? viewerId
        : 'v-${DateTime.now().millisecondsSinceEpoch}';
    debugPrint(
      '[PlatformWebRTC] connecting to mm-switch: $switchUrl source=$sourceId viewer=$id',
    );

    final servers = await iceServers();
    _checkWatching(run);
    final pc = html.RtcPeerConnection({'iceServers': servers});
    _switchPc = pc;

    // Single MediaStream accumulates all incoming tracks.
    final ms = html.MediaStream();
    _switchMediaStream = ms;

    pc.onTrack.listen((e) {
      if (run != _viewerRun) return;
      final track = e.track;
      if (track == null) return;
      debugPrint(
        '[PlatformWebRTC] onTrack: kind=${track.kind} (accumulating into shared stream)',
      );
      if (track.kind == 'video') _viewerVideoTracks.add(track);
      ms.addTrack(track);
      onStateChanged?.call();
    });
    pc.onIceConnectionStateChange.listen((_) {
      debugPrint('[PlatformWebRTC] ICE: ${pc.iceConnectionState}');
      if (run != _viewerRun) return;
      connected =
          pc.iceConnectionState == 'connected' ||
          pc.iceConnectionState == 'completed';
      onStateChanged?.call();
    });

    // mm-control data channel: the viewer opens it, the switch pushes
    // live-caption batches over it (`{"type":"caption",...}`). Mirrors iOS
    // `MMSwitchViewer` and the flutter_webrtc mobile path below.
    final control = pc.createDataChannel('mm-control');
    control.onMessage.listen((event) {
      if (run != _viewerRun) return;
      final data = event.data;
      if (data is! String) return;
      // Codec handoff (ad <-> programme across VP8/H264): the switch
      // announces the now-active codec; follow it or the element keeps
      // rendering the ended ad track (frozen last frame).
      try {
        final msg = jsonDecode(data) as Map<String, dynamic>;
        if (msg['type'] == 'codec') {
          _handleCodecSwitch('${msg['video']}');
          return;
        }
      } catch (_) {
        // Not JSON: fall through to caption parsing.
      }
      final batch = parseCaptionBatch(data);
      if (batch == null || batch.isEmpty) return;
      if (!_captionController.isClosed) _captionController.add(batch);
    });

    // (`dart:html` has no transceiver binding, so this goes through
    // `dart:js_interop`; the object is the underlying JS RTCPeerConnection.)
    final jsPc = JSObject.fromInteropObject(pc) as _JsRtcPeerConnection;
    jsPc.addTransceiver(
      'audio'.toJS,
      _RtcTransceiverInit(direction: 'recvonly'.toJS),
    );
    // TWO video transceivers, one per codec the switch sends: it has a
    // VP8 track (ads, app publishers) and an H264 track (OBS/WHIP), and
    // SDP can only announce tracks bound to an offered transceiver.
    // With a single video transceiver the second track is never
    // announced and every client silently drops its RTP (proven live:
    // audio decoded, zero video inbound-rtp in Chrome).
    jsPc.addTransceiver(
      'video'.toJS,
      _RtcTransceiverInit(direction: 'recvonly'.toJS),
    );
    jsPc.addTransceiver(
      'video'.toJS,
      _RtcTransceiverInit(direction: 'recvonly'.toJS),
    );
    // (No codec preferences: pion binds its two tracks in order;
    // the mm-control codec message drives track selection instead.)
    final offer = await pc.createOffer({});
    await pc.setLocalDescription({'type': offer.type, 'sdp': offer.sdp});
    await waitIceGatheringComplete(pc);

    final localDesc = pc.localDescription;
    debugPrint('[PlatformWebRTC] viewer offer SDP:\n${localDesc?.sdp}');
    final mLines = RegExp(
      r'^m=',
      multiLine: true,
    ).allMatches(localDesc?.sdp ?? '').length;
    debugPrint('[PlatformWebRTC] viewer offer created, m-lines=$mLines');
    final viewerHeaders = <String, String>{'Content-Type': 'application/json'};
    if (authToken != null && authToken.isNotEmpty) {
      viewerHeaders['Authorization'] = 'Bearer $authToken';
    }
    _checkWatching(run);
    final resp = await postSwitchOffer(
      Uri.parse('$switchUrl/api/viewers/offer'),
      headers: viewerHeaders,
      body: jsonEncode({
        'id': id,
        'source_id': sourceId,
        'offer': {'type': localDesc?.type, 'sdp': localDesc?.sdp},
      }),
    );
    if (resp.statusCode != 200) {
      debugPrint(
        '[PlatformWebRTC] offer rejected ${resp.statusCode}: ${resp.body}',
      );
      throw Exception('mm-switch offer: ${resp.statusCode} ${resp.body}');
    }
    _checkWatching(run);

    final result = jsonDecode(resp.body) as Map<String, dynamic>;
    final answer = result['answer'] as Map<String, dynamic>;
    final answerSdp = '${answer['sdp']}';
    debugPrint(
      '[PlatformWebRTC] answer m-lines: '
      '${RegExp(r'^m=', multiLine: true).allMatches(answerSdp).length}',
    );
    await pc.setRemoteDescription({
      'type': answer['type'],
      'sdp': answer['sdp'],
    });
    _checkWatching(run);
    connected = true;
    debugPrint('[PlatformWebRTC] connected to mm-switch');
    onStateChanged?.call();
  }

  /// Host-side: capture camera+mic and publish directly to mm-switch.
  Future<void> publishToSwitch(
    String switchUrl,
    String sourceId, {
    String? authToken,
  }) async {
    debugPrint(
      '[PlatformWebRTC] publishing to mm-switch: $switchUrl as $sourceId',
    );
    final run = ++_publishRun;
    final stream = await html.window.navigator.mediaDevices!.getUserMedia({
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
    debugPrint('[PlatformWebRTC] published to mm-switch as $sourceId');
    _startPublisherWatchdog(switchUrl, sourceId, authToken);
    onStateChanged?.call();
  }

  /// The stream counts, too: while a new publish waits for the camera, the
  /// watchdog may still replace the connection of the one before, and that has
  /// to end once the new camera is there.
  void _checkPublishing(int run, html.MediaStream stream) {
    if (run != _publishRun || !identical(stream, _publisherMediaStream)) {
      throw StateError('publishing was stopped');
    }
  }

  /// Creates a fresh publisher peer connection over the already-captured
  /// [_publisherMediaStream] tracks and negotiates it with mm-switch as
  /// `sourceId`. Reuses the captured tracks so no new permission prompt
  /// appears on watchdog restarts and the preview element keeps its stream.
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
    final pc = html.RtcPeerConnection({'iceServers': servers});
    _publisherPc = pc;
    var published = false;
    try {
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
        pc.close();
        if (identical(_publisherPc, pc)) _publisherPc = null;
      }
    }
  }

  Future<void> _negotiatePublisher(
    html.RtcPeerConnection pc,
    html.MediaStream stream,
    String switchUrl,
    String sourceId,
    int run, {
    String? authToken,
  }) async {
    for (final t in stream.getTracks()) {
      pc.addTrack(t, stream);
    }
    final capturedKinds = stream.getTracks().map((t) => '${t.kind}').toList();
    pc.onIceConnectionStateChange.listen((_) {
      debugPrint('[PlatformWebRTC] publisher ICE: ${pc.iceConnectionState}');
    });

    final offer = await pc.createOffer();
    debugPrint(
      '[PlatformWebRTC] publish ${describePublishCapture(trackKinds: capturedKinds, offerSdp: '${offer.sdp}')}',
    );
    await pc.setLocalDescription({'type': offer.type, 'sdp': offer.sdp});
    await waitIceGatheringComplete(pc);

    final localDesc = pc.localDescription;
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
    await pc.setRemoteDescription({
      'type': answer['type'],
      'sdp': answer['sdp'],
    });
    _checkPublishing(run, stream);
  }

  /// Starts the dead-uplink watchdog: every 2.5s the publisher's
  /// `outbound-rtp bytesSent` is sampled. ~10s of zero growth with ICE
  /// "connected" means RTP is blackholed (UDP blocked) — the peer
  /// connection is closed and re-published under the same stream id so
  /// ICE restarts flow over the TURN/TCP fallback.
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
      final report = await pc?.getStats();
      if (run != _publishRun) return;
      final bytes = sumOutboundBytesSent([...?report?.values.whereType<Map>()]);
      switch (_watchdog.sample(bytes)) {
        case WatchdogAction.ok:
          break;
        case WatchdogAction.restart:
          debugPrint(
            '[PlatformWebRTC] publisher stalled '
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
            debugPrint('[PlatformWebRTC] publisher restart failed: $e');
          }
          onStateChanged?.call();
          break;
        case WatchdogAction.failed:
          _cancelPublisherWatchdog();
          publisherFailed = true;
          debugPrint(
            '[PlatformWebRTC] publisher still stalled after '
            '${_watchdog.maxRestarts} restarts (bytesSent=$bytes): giving '
            'up — check uplink/VPN/firewall, then rejoin',
          );
          onStateChanged?.call();
          break;
      }
    } catch (e) {
      debugPrint('[PlatformWebRTC] publisher watchdog tick failed: $e');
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
  void _closeViewerPc() {
    _viewerVideoTracks.clear();
    _switchPc?.close();
    _switchPc = null;
    _switchMediaStream?.getTracks().forEach((t) => t.stop());
    _switchMediaStream = null;
    connected = false;
  }

  /// Rebuilds the exposed viewer stream around the newest live video
  /// track after a codec change announced on mm-control. Audio tracks
  /// carry over; older/ended video tracks are dropped so the element
  /// cannot keep rendering a finished ad.
  void _handleCodecSwitch(String codec) {
    final pc = _switchPc;
    if (pc == null) return;
    final live = _viewerVideoTracks
        .where((track) => track.readyState == 'live')
        .toList();
    if (live.isEmpty) return;
    final active = live.last;
    final rebuilt = html.MediaStream();
    final old = _switchMediaStream;
    if (old != null) {
      for (final track in old.getAudioTracks()) {
        rebuilt.addTrack(track);
      }
    }
    rebuilt.addTrack(active);
    _switchMediaStream = rebuilt;
    debugPrint(
      '[PlatformWebRTC] codec switch to $codec: rendering newest live video track',
    );
    onStateChanged?.call();
  }

  /// Disconnect and clean up all WebRTC resources.
  Future<void> disconnect({bool isHost = false}) async {
    _viewerRun++;
    _viewerConnecting = false;
    _publishRun++;
    // Publisher (host camera+mic)
    _cancelPublisherWatchdog();
    _watchdog.reset();
    publisherFailed = false;
    _publisherMediaStream?.getTracks().forEach((t) => t.stop());
    _publisherPc?.close();
    _publisherPc = null;
    _publisherMediaStream = null;
    // Viewer
    _closeViewerPc();
    // State
    connected = false;
    cameraEnabled = false;
    micEnabled = false;
  }

  void dispose() {
    _viewerRun++;
    _publishRun++;
    _cancelPublisherWatchdog();
    // Previously the viewer MediaStream and `connected` survived
    // dispose(), so a renderer reading them after teardown could
    // attach to the dead session's stream.
    _closeViewerPc();
    connected = false;
    _publisherMediaStream?.getTracks().forEach((t) => t.stop());
    _publisherPc?.close();
    _publisherPc = null;
    _publisherMediaStream = null;
    _captionController.close();
  }
}
