import 'dart:async';
import 'dart:convert';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:matrixmedia_flutter/src/webrtc_platform.dart';

const _switch = 'https://switch.example';

/// The native side of `flutter_webrtc`: a camera, a microphone and peer
/// connections that only write down what they are asked to do.
class _FakeNative {
  _FakeNative(this.messenger) {
    messenger.setMockMethodCallHandler(_channel, _answer);
    messenger.setMockStreamHandler(
      const EventChannel('FlutterWebRTC.Event'),
      MockStreamHandler.inline(onListen: (_, _) {}),
    );
  }

  static const _channel = MethodChannel('FlutterWebRTC.Method');
  final TestDefaultBinaryMessenger messenger;
  final List<String> calls = [];
  int opened = 0;

  /// Bytes sent so far, as the statistics say.
  int bytesSent = 0;

  /// When set, the question for the camera stays open until it completes.
  Completer<void>? permission;

  Iterable<String> called(String name) =>
      calls.where((c) => c.startsWith(name));
  Set<String> get stopped => called('trackDispose').toSet();
  int get closed => called('peerConnectionClose').toSet().length;

  Future<Object?> _answer(MethodCall call) async {
    final args = call.arguments is Map ? call.arguments as Map : const {};
    final target = args['peerConnectionId'] ?? args['trackId'] ?? '';
    calls.add('${call.method} $target');
    switch (call.method) {
      case 'getUserMedia':
        await permission?.future;
        return {
          'streamId': 'local',
          'audioTracks': [_track('audio')],
          'videoTracks': [_track('video')],
        };
      case 'createPeerConnection':
        final id = 'pc${++opened}';
        messenger.setMockStreamHandler(
          EventChannel('FlutterWebRTC/peerConnectionEvent$id'),
          MockStreamHandler.inline(onListen: (_, _) {}),
        );
        return {'peerConnectionId': id};
      case 'addTrack':
        return _sender;
      case 'addTransceiver':
        return {
          'transceiverId': 't',
          'mid': '0',
          'direction': 'recvonly',
          'sender': _sender,
          'receiver': {
            'receiverId': 'r',
            'track': _track('r'),
            'rtpParameters': _rtp,
          },
        };
      case 'createDataChannel':
        messenger.setMockStreamHandler(
          EventChannel('FlutterWebRTC/dataChannelEvent${target}dc'),
          MockStreamHandler.inline(onListen: (_, _) {}),
        );
        return {'id': 1, 'label': 'mm-control', 'flutterId': 'dc'};
      case 'createOffer':
      case 'getLocalDescription':
        return {'type': 'offer', 'sdp': 'v=0'};
      case 'getStats':
        return {
          'stats': [
            {
              'id': 'o',
              'type': 'outbound-rtp',
              'timestamp': 0.0,
              'values': {'type': 'outbound-rtp', 'bytesSent': bytesSent},
            },
          ],
        };
    }
    return null;
  }

  static Map<String, Object> _track(String kind) => {
    'id': kind,
    'label': kind,
    'kind': kind,
    'enabled': true,
  };
  static const _sender = {
    'senderId': 's',
    'ownsTrack': true,
    'track': <String, Object>{},
    'rtpParameters': _rtp,
  };
  static const _rtp = {
    'transactionId': '',
    'rtcp': {'cname': '', 'reducedSize': false},
    'headerExtensions': <Object>[],
    'encodings': <Object>[],
    'codecs': <Object>[],
  };
}

http.Response _accepted() => http.Response(
  jsonEncode({
    'answer': {'type': 'answer', 'sdp': 'v=0'},
  }),
  200,
);

/// A failure is caught at once, so that the test can look at it later.
class _Outcome {
  _Outcome(Future<void> call) {
    call.then<void>(
      (_) => done = true,
      onError: (Object e) {
        error = e;
      },
    );
  }
  bool done = false;
  Object? error;
}

void main() {
  late _FakeNative native;
  late PlatformWebRTC webrtc;
  late List<Uri> asked;

  setUp(() {
    native = _FakeNative(
      TestWidgetsFlutterBinding.ensureInitialized().defaultBinaryMessenger,
    );
    webrtc = PlatformWebRTC();
    asked = [];
  });

  _Outcome withSwitch(
    Future<http.Response> Function() answer,
    Future<void> Function() call,
  ) => _Outcome(
    http.runWithClient(
      call,
      () => MockClient((request) {
        asked.add(request.url);
        return answer();
      }),
    ),
  );

  _Outcome publish(Future<http.Response> Function() answer) =>
      withSwitch(answer, () => webrtc.publishToSwitch(_switch, 'stream-s1'));

  /// Lets the offer be made and sent.
  Future<void> sent(WidgetTester tester) async {
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 500));
    await tester.pump();
    expect(asked, hasLength(1));
  }

  void expectAllOff() {
    expect(native.stopped, {'trackDispose audio', 'trackDispose video'});
    expect(native.closed, native.opened);
    expect(webrtc.publisherStream, isNull);
    expect(webrtc.connected, isFalse);
    expect(webrtc.cameraEnabled, isFalse);
    expect(webrtc.micEnabled, isFalse);
  }

  group('publishing', () {
    testWidgets('goes on air when mm-switch accepts', (tester) async {
      final outcome = publish(() async => _accepted());
      await sent(tester);
      expect(outcome.done, isTrue);
      expect(webrtc.connected, isTrue);
      expect(webrtc.cameraEnabled, isTrue);
      expect(native.stopped, isEmpty);
      expect(native.closed, 0);
      webrtc.dispose();
      await tester.pump();
    });

    testWidgets('switches the camera off when mm-switch does not answer in 15 '
        'seconds, and a late answer changes nothing', (tester) async {
      final late = Completer<http.Response>();
      final outcome = publish(() => late.future);
      await sent(tester);
      await tester.pump(const Duration(milliseconds: 14900));
      expect(outcome.error, isNull);
      expect(native.stopped, isEmpty);

      await tester.pump(const Duration(milliseconds: 200));
      expect('${outcome.error}', contains('15 seconds'));
      expectAllOff();

      late.complete(_accepted());
      await tester.pump(const Duration(minutes: 1));
      expect(outcome.done, isFalse);
      expect(native.called('setRemoteDescription'), isEmpty);
      expect(native.called('getStats'), isEmpty);
      expectAllOff();
    });

    testWidgets('switches the camera off when mm-switch refuses', (
      tester,
    ) async {
      final outcome = publish(() async => http.Response('full', 503));
      await sent(tester);
      expect('${outcome.error}', contains('503'));
      expectAllOff();
    });

    testWidgets('stays off when it was stopped before the answer came', (
      tester,
    ) async {
      final late = Completer<http.Response>();
      final outcome = publish(() => late.future);
      await sent(tester);
      webrtc.stopPublishing();
      late.complete(_accepted());
      await tester.pump(const Duration(minutes: 1));
      expect(outcome.error, isNotNull);
      expect(native.called('getStats'), isEmpty);
      expectAllOff();
    });

    testWidgets('does not start when the stream was left while the browser or '
        'phone still asked for the camera', (tester) async {
      native.permission = Completer<void>();
      final outcome = publish(() async => _accepted());
      await tester.pump();
      unawaited(webrtc.disconnect(isHost: true));
      await tester.pump();
      native.permission!.complete();
      await tester.pump(const Duration(minutes: 1));
      expect(outcome.error, isNotNull);
      expect(asked, isEmpty);
      expectAllOff();
    });

    testWidgets('can be tried again after it failed', (tester) async {
      publish(() async => http.Response('full', 503));
      await sent(tester);
      asked.clear();
      native.calls.clear();
      final outcome = publish(() async => _accepted());
      await sent(tester);
      expect(outcome.done, isTrue);
      expect(webrtc.connected, isTrue);
      expect(native.stopped, isEmpty);
      webrtc.dispose();
      await tester.pump();
    });

    testWidgets('a stalled connection is replaced three times, then given up, '
        'also when mm-switch does not answer', (tester) async {
      var up = true;
      publish(
        () =>
            up ? Future.value(_accepted()) : Completer<http.Response>().future,
      );
      await sent(tester);
      up = false;
      for (var i = 0; i < 120 && !webrtc.publisherFailed; i++) {
        await tester.pump(const Duration(seconds: 1));
      }
      expect(webrtc.publisherFailed, isTrue);
      expect(asked, hasLength(4));
      // The picture stays: the host sees what went wrong, and decides.
      expect(native.stopped, isEmpty);
      expect(native.closed, native.opened);
      webrtc.dispose();
      await tester.pump();
    });
  });

  group('watching', () {
    _Outcome watch(Future<http.Response> Function() answer) =>
        withSwitch(answer, () => webrtc.connectViaSwitch(_switch, 'stream-s1'));

    testWidgets('ends after 15 seconds without an answer, and can be tried '
        'again', (tester) async {
      final late = Completer<http.Response>();
      final outcome = watch(() => late.future);
      await sent(tester);
      await tester.pump(const Duration(seconds: 15));
      expect('${outcome.error}', contains('15 seconds'));
      expect(native.closed, 1);
      expect(webrtc.usesSwitch, isFalse);

      late.complete(_accepted());
      await tester.pump(const Duration(minutes: 1));
      expect(native.called('setRemoteDescription'), isEmpty);
      expect(webrtc.connected, isFalse);

      asked.clear();
      final again = watch(() async => _accepted());
      await sent(tester);
      expect(again.done, isTrue);
      expect(webrtc.connected, isTrue);
      expect(native.closed, 1);
      webrtc.dispose();
      await tester.pump();
    });

    testWidgets('closes its connection when mm-switch refuses', (tester) async {
      final outcome = watch(() async => http.Response('gone', 404));
      await sent(tester);
      expect('${outcome.error}', contains('404'));
      expect(native.closed, 1);
      expect(webrtc.usesSwitch, isFalse);
    });

    testWidgets('does not begin when the stream was left before the answer '
        'came', (tester) async {
      final late = Completer<http.Response>();
      final outcome = watch(() => late.future);
      await sent(tester);
      unawaited(webrtc.disconnect());
      await tester.pump();
      late.complete(_accepted());
      await tester.pump();
      expect(outcome.error, isNotNull);
      expect(webrtc.connected, isFalse);
      expect(native.called('setRemoteDescription'), isEmpty);
    });
  });
}
