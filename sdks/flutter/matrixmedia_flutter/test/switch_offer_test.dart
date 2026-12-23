import 'dart:async';
import 'dart:convert';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:matrixmedia_flutter/src/mm_api_client.dart';
import 'package:matrixmedia_flutter/src/mm_stream.dart';
import 'package:matrixmedia_flutter/src/mm_types.dart';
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

  /// A call with one of these names, alone or with what it is about, is not
  /// answered until this completes.
  final Map<String, Completer<void>> held = {};
  final Map<Object, MockStreamHandlerEventSink> _events = {};
  final Map<Object, MockStreamHandlerEventSink> _control = {};

  Iterable<String> called(String name) =>
      calls.where((c) => c.startsWith(name));
  Set<String> get stopped => called('trackDispose').toSet();
  int get closed => called('peerConnectionClose').toSet().length;

  void ice(String connection, String state) => _events[connection]!.success({
    'event': 'iceConnectionState',
    'state': state,
  });

  /// mm-switch says something on the data channel of a connection.
  void say(String connection, Map<String, Object> message) =>
      _control[connection]!.success({
        'event': 'dataChannelReceiveMessage',
        'id': 1,
        'type': 'text',
        'data': jsonEncode(message),
      });

  Future<Object?> _answer(MethodCall call) async {
    final args = call.arguments is Map ? call.arguments as Map : const {};
    final target = args['peerConnectionId'] ?? args['trackId'] ?? '';
    calls.add('${call.method} $target');
    await (held[call.method] ?? held['${call.method} $target'])?.future;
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
          MockStreamHandler.inline(
            onListen: (_, sink) {
              _events[id] = sink;
            },
          ),
        );
        return {'peerConnectionId': id};
      case 'setRemoteDescription':
        // The picture and the sound; the stream has the connection's name.
        for (final kind in ['audio', 'video']) {
          _events[target]?.success({
            'event': 'onTrack',
            'streams': [
              {
                'streamId': target,
                'ownerTag': target,
                'audioTracks': [_track('audio')],
                'videoTracks': [_track('video')],
              },
            ],
            'track': _track(kind),
            'receiver': _receiver,
          });
        }
      case 'peerConnectionClose':
        _events[target]?.success({
          'event': 'iceConnectionState',
          'state': 'closed',
        });
      case 'addTrack':
        return _sender;
      case 'addTransceiver':
        return {
          'transceiverId': 't',
          'mid': '0',
          'direction': 'recvonly',
          'sender': _sender,
          'receiver': _receiver,
        };
      case 'createDataChannel':
        messenger.setMockStreamHandler(
          EventChannel('FlutterWebRTC/dataChannelEvent${target}dc'),
          MockStreamHandler.inline(
            onListen: (_, sink) {
              _control[target] = sink;
            },
          ),
        );
        return {'id': 1, 'label': 'mm-control', 'flutterId': 'dc'};
      case 'createLocalMediaStream':
        return {'streamId': 'rebuilt'};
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
  static final _receiver = {
    'receiverId': 'r',
    'track': _track('r'),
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

MMStream _stream(
  PlatformWebRTC webrtc,
  List<String> api, {
  required bool isHost,
}) => MMStream(
  api: MMApiClient(
    baseUrl: 'https://mm.example',
    httpClient: MockClient((request) async {
      api.add('${request.method} ${request.url.path}');
      return http.Response('{"viewers":1}', 200);
    }),
  ),
  info: MMStreamInfo(
    streamId: 's1',
    roomId: '7',
    hostUserId: '@h:example',
    mediaType: MMMediaType.video,
    status: MMStreamStatus.active,
    participantCount: 1,
    startedAt: DateTime.utc(2026, 6, 7),
  ),
  isHost: isHost,
  webrtc: webrtc,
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

  group('published again while a stalled connection is being replaced:', () {
    for (final late in [true, false]) {
      testWidgets('only the new camera goes on air, when the replacement goes '
          'on ${late ? 'after' : 'before'} it', (tester) async {
        publish(() async => _accepted());
        await sent(tester);

        // The phone asks for the camera again, and the first publisher stalls
        // meanwhile. Its replacement waits for the TURN credentials.
        native.permission = Completer();
        final second = publish(() async => _accepted());
        final credentials = Completer<List<Map<String, dynamic>>>();
        var waiting = false;
        webrtc.iceServers = () {
          waiting = true;
          return credentials.future;
        };
        for (var i = 0; i < 20 && !waiting; i++) {
          await tester.pump(const Duration(seconds: 1));
        }
        expect(waiting, isTrue);
        expect(native.closed, 1);

        webrtc.iceServers = () async => [];
        native.permission!.complete();
        await tester.pump();
        if (!late) credentials.complete([]);
        await tester.pump(const Duration(milliseconds: 500));
        await tester.pump();
        expect(second.done, isTrue);
        if (late) credentials.complete([]);
        await tester.pump(const Duration(seconds: 1));

        expect(asked, hasLength(2));
        expect(native.opened - native.closed, 1);
        expect(webrtc.connected, isTrue);
        webrtc.stopPublishing();
        await tester.pump();
        expect(native.closed, native.opened);
      });
    }

    testWidgets('it is replaced all the same while the phone still asks for '
        'the camera', (tester) async {
      publish(() async => _accepted());
      await sent(tester);
      native.permission = Completer();
      publish(() async => _accepted());
      for (var i = 0; i < 20 && asked.length < 2; i++) {
        await tester.pump(const Duration(seconds: 1));
      }
      expect(asked, hasLength(2));
      await tester.pump();
      expect(native.opened - native.closed, 1);
      webrtc.dispose();
      native.permission!.complete();
      await tester.pump();
    });
  });

  group('a failed publish tells the screen', () {
    late MMStream stream;
    late List<String> api;

    /// What the screen sees whenever it is told: connected, camera,
    /// microphone, preview.
    late List<(bool, bool, bool, bool)> seen;

    setUp(() {
      api = [];
      seen = [];
      stream = _stream(webrtc, api, isHost: true);
      stream.addListener(
        () => seen.add((
          stream.connected,
          stream.cameraEnabled,
          stream.micEnabled,
          stream.publisherStream != null,
        )),
      );
    });

    _Outcome go(Future<http.Response> Function() answer) =>
        withSwitch(answer, () => stream.publishToSwitch(_switch, 'stream-s1'));

    Future<void> onAir(WidgetTester tester) async {
      final first = go(() async => _accepted());
      await sent(tester);
      expect(first.done, isTrue);
      expect(seen.last, (true, true, true, true));
      expect(api, hasLength(1));
      asked.clear();
      api.clear();
      seen.clear();
    }

    for (final (how, answer) in <(String, Future<http.Response> Function())>[
      ('refuses', () async => http.Response('full', 503)),
      ('does not answer', () => Completer<http.Response>().future),
    ]) {
      testWidgets('that nothing goes out any more, when mm-switch $how '
          'another publish of a host on air', (tester) async {
        await onAir(tester);
        final second = go(answer);
        await sent(tester);
        await tester.pump(const Duration(seconds: 15));
        expect(second.error, isNotNull);
        expect(seen.last, (false, false, false, false));
        expect(stream.publisherFailed, isFalse);
        expectAllOff();

        // Nobody watches: the viewers are not counted any more.
        api.clear();
        await tester.pump(const Duration(minutes: 1));
        expect(api, isEmpty);
      });
    }

    testWidgets('that the earlier one runs on as the host set it, when the '
        'camera was refused', (tester) async {
      await onAir(tester);
      await stream.setMicrophoneEnabled(false);
      native.permission = Completer();
      final second = go(() async => _accepted());
      await tester.pump();
      native.permission!.completeError(PlatformException(code: 'denied'));
      await tester.pump();
      expect(second.error, isNotNull);
      expect(asked, isEmpty);
      expect(seen.last, (true, true, false, true));
      expect(native.stopped, isEmpty);
      expect(native.closed, 0);
      await tester.pump(const Duration(seconds: 15));
      expect(api, hasLength(1));
      stream.dispose();
      await tester.pump();
    });

    testWidgets('nothing about a camera that runs over LiveKit', (
      tester,
    ) async {
      await stream.setCameraEnabled(true);
      final first = go(() async => http.Response('full', 503));
      await sent(tester);
      expect(first.error, isNotNull);
      expect(seen.last, (false, true, false, false));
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

    group('left while it connects, and joined again on the same stream:', () {
      late MMStream stream;
      late List<String> api;

      /// The TURN credentials of the first attempt, and mm-switch's answer. Made
      /// in the test itself: one from setUp() completes in real time.
      late Completer<List<Map<String, dynamic>>> credentials;
      late Completer<http.Response> answer;

      setUp(() {
        api = [];
        stream = _stream(webrtc, api, isHost: false);
      });

      _Outcome join(Future<http.Response> Function() answer) => withSwitch(
        answer,
        () => stream.connectViaSwitch(_switch, 'stream-s1'),
      );

      /// Lets a data channel end, which the plugin does in real time.
      Future<void> closed(WidgetTester tester) async {
        for (var i = 0; i < 3; i++) {
          await tester.runAsync(() => Future<void>.delayed(Duration.zero));
          await tester.pump();
        }
      }

      Future<void> hold(WidgetTester tester, String call) async {
        native.held[call] = Completer();
        await tester.pump();
        await tester.pump(const Duration(milliseconds: 500));
        await tester.pump();
        expect(native.called(call), hasLength(1));
      }

      /// Where the first attempt is when the viewer leaves, and whether it has
      /// sent its offer by then.
      final places = <String, (Future<void> Function(WidgetTester), int)>{
        'waiting for the TURN credentials': ((tester) => tester.pump(), 0),
        'opening the connection': (
          (tester) {
            credentials.complete([]);
            return hold(tester, 'createPeerConnection');
          },
          0,
        ),
        'opening the data channel': (
          (tester) {
            credentials.complete([]);
            return hold(tester, 'createDataChannel');
          },
          0,
        ),
        'gathering its addresses': (
          (tester) async {
            credentials.complete([]);
            await tester.pump();
            await tester.pump(const Duration(milliseconds: 200));
            expect(native.called('setLocalDescription'), hasLength(1));
          },
          0,
        ),
        'waiting for the answer': (
          (tester) {
            credentials.complete([]);
            return sent(tester);
          },
          1,
        ),
        'taking the answer': (
          (tester) {
            credentials.complete([]);
            answer.complete(_accepted());
            return hold(tester, 'setRemoteDescription');
          },
          1,
        ),
      };

      for (final MapEntry(key: place, value: (reach, before))
          in places.entries) {
        for (final waits in [true, false]) {
          for (final late in [true, false]) {
            testWidgets('$place, ${waits ? 'after' : 'without waiting for'} '
                'leave(), and the old attempt goes on '
                '${late ? 'after' : 'before'} the new one', (tester) async {
              credentials = Completer();
              answer = Completer();
              webrtc.iceServers = () => credentials.future;
              final first = join(() => answer.future);
              await reach(tester);
              expect(asked, hasLength(before));

              final leaving = _Outcome(stream.leave());
              if (waits) {
                await closed(tester);
                expect(leaving.done, isTrue);
              }
              webrtc.iceServers = () async => [];
              final held = [...native.held.values];
              native.held.clear();
              void goOn() {
                if (!credentials.isCompleted) credentials.complete([]);
                if (!answer.isCompleted) answer.complete(_accepted());
                for (final call in held) {
                  call.complete();
                }
              }

              final second = join(() async => _accepted());
              if (!late) goOn();
              await tester.pump();
              await tester.pump(const Duration(milliseconds: 500));
              await tester.pump();
              expect(second.done, isTrue);
              expect(stream.connected, isTrue);

              if (late) goOn();
              await tester.pump(const Duration(minutes: 1));
              await closed(tester);
              expect(leaving.done, isTrue);
              expect('${first.error}', contains('left'));
              expect(asked, hasLength(before + 1));
              expect(stream.connected, isTrue);
              // The only one still open is the one in use.
              final used = native
                  .called('setRemoteDescription')
                  .last
                  .split(' ');
              expect(webrtc.switchMediaStream!.id, used.last);
              expect(native.closed, native.opened - 1);
              expect(
                native.calls,
                isNot(contains('peerConnectionClose ${used.last}')),
              );

              unawaited(stream.leave());
              await closed(tester);
              expect(native.closed, native.opened);
              expect(native.calls, contains('dataChannelClose ${used.last}'));
              expect(stream.connected, isFalse);
              expect(webrtc.switchMediaStream, isNull);
            });
          }
        }
      }

      testWidgets('a connection that closes slowly takes nothing from the next '
          'one', (tester) async {
        final first = join(() async => _accepted());
        await sent(tester);
        expect(first.done, isTrue);
        asked.clear();
        final closing = native.held['peerConnectionClose'] = Completer();
        unawaited(stream.leave());
        await tester.pump(const Duration(seconds: 1));
        final second = join(() async => _accepted());
        await sent(tester);
        expect(second.done, isTrue);

        native.held.clear();
        closing.complete();
        await tester.pump(const Duration(minutes: 1));
        await closed(tester);
        expect(stream.connected, isTrue);
        expect(webrtc.switchMediaStream!.id, 'pc2');
        expect(native.called('peerConnectionClose'), [
          'peerConnectionClose pc1',
        ]);
        expect(native.called('dataChannelClose'), ['dataChannelClose pc1']);
        unawaited(stream.leave());
        await closed(tester);
        expect(native.closed, 2);
      });

      testWidgets('the end of the old attempt does not let a third one begin', (
        tester,
      ) async {
        answer = Completer();
        join(() => answer.future);
        await sent(tester);
        unawaited(stream.leave());
        final second = Completer<http.Response>();
        join(() => second.future);
        answer.complete(_accepted());
        await tester.pump(const Duration(milliseconds: 500));
        await tester.pump();
        api.clear();
        join(() async => _accepted());
        await tester.pump(const Duration(seconds: 1));
        expect(asked, hasLength(2));
        // Nobody watches yet, so the viewers are not counted yet.
        expect(api, isEmpty);
        second.complete(_accepted());
        await tester.pump();
        expect(stream.connected, isTrue);
        expect(api, hasLength(1));
        unawaited(stream.leave());
        await closed(tester);
      });
    });

    testWidgets('what an earlier connection still says is not heard', (
      tester,
    ) async {
      final heard = <String>[];
      webrtc.captionBatches.listen((b) => heard.addAll(b.map((s) => s.text)));
      watch(() async => _accepted());
      await sent(tester);
      // It breaks, and the viewer connects again without leaving.
      native.ice('pc1', 'disconnected');
      await tester.pump();
      asked.clear();
      watch(() async => _accepted());
      await sent(tester);
      expect(webrtc.connected, isTrue);

      Future<void> say(String connection) async {
        native.say(connection, {'type': 'codec', 'video': 'h264'});
        native.say(connection, {
          'type': 'caption',
          'segments': [
            {'id': '1', 'text': 'from $connection', 'final': true},
          ],
        });
        await tester.pump();
      }

      await say('pc1');
      expect(heard, isEmpty);
      expect(webrtc.switchMediaStream!.id, 'pc2');
      await say('pc2');
      expect(heard, ['from pc2']);
      expect(webrtc.switchMediaStream!.id, 'rebuilt');
      webrtc.dispose();
      await tester.pump();
    });

    for (final step in [
      'createLocalMediaStream ',
      'mediaStreamAddTrack audio',
      'mediaStreamAddTrack video',
    ]) {
      testWidgets('left and joined again while it changes the codec '
          '($step): the new picture stays', (tester) async {
        watch(() async => _accepted());
        await sent(tester);
        final held = native.held[step] = Completer();
        native.say('pc1', {'type': 'codec', 'video': 'h264'});
        await tester.pump();
        expect(native.calls.last, step);
        unawaited(webrtc.disconnect());
        asked.clear();
        watch(() async => _accepted());
        await sent(tester);
        expect(webrtc.switchMediaStream!.id, 'pc2');

        native.calls.clear();
        held.complete();
        await tester.pump();
        expect(webrtc.switchMediaStream!.id, 'pc2');
        expect(native.calls, isEmpty);
        webrtc.dispose();
        await tester.pump();
      });
    }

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
