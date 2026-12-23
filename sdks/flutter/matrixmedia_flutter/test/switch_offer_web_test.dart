/// The web side of `switch_offer_test.dart`, in a real browser:
/// `flutter test --platform chrome test/switch_offer_web_test.dart`.
@TestOn('browser')
@Timeout(Duration(minutes: 3))
library;

import 'dart:async';
import 'dart:convert';
import 'dart:js_interop';

import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:matrixmedia_flutter/src/mm_api_client.dart';
import 'package:matrixmedia_flutter/src/mm_stream.dart';
import 'package:matrixmedia_flutter/src/mm_types.dart';
import 'package:matrixmedia_flutter/src/webrtc_platform.dart';

@JS('eval')
external JSAny? _eval(JSString code);

/// A camera and a microphone without a device or a question, a list of the
/// peer connections and data channels made, and the other end of one, which
/// answers an offer.
const _page = '''
window.mmTest = { tracks: [], connections: [], channels: [], permission: null };
(() => {
  // This runs before each test, and wraps the browser's own only.
  const Real = (window.mmReal ??= window.RTCPeerConnection);
  const Listed = function (config) {
    const pc = new Real(config);
    // Chrome gives a plain object, on which `dart:html` waits for ever in a
    // debug build, and tests are one.
    pc.createOffer = async (options) =>
      new RTCSessionDescription(await Real.prototype.createOffer.call(pc, options ?? {}));
    pc.createDataChannel = (label) => {
      const channel = Real.prototype.createDataChannel.call(pc, label);
      mmTest.channels.push(channel);
      return channel;
    };
    mmTest.connections.push(pc);
    return pc;
  };
  Listed.prototype = Real.prototype;
  window.RTCPeerConnection = window.webkitRTCPeerConnection = Listed;
  navigator.mediaDevices.getUserMedia = async () => {
    await mmTest.permission;
    const canvas = document.createElement('canvas');
    canvas.getContext('2d').fillRect(0, 0, 10, 10);
    const audio = new AudioContext().createMediaStreamDestination().stream;
    const stream = new MediaStream([
      ...canvas.captureStream(5).getTracks(), ...audio.getTracks(),
    ]);
    mmTest.tracks.push(...stream.getTracks());
    return stream;
  };
  mmTest.answer = async (sdp) => {
    const pc = new Real();
    await pc.setRemoteDescription({ type: 'offer', sdp });
    await pc.setLocalDescription();
    return pc.localDescription.sdp;
  };
})();
''';

int _count(String js) => (_eval(js.toJS)! as JSNumber).toDartInt;
int get _live =>
    _count("mmTest.tracks.filter((t) => t.readyState === 'live').length");
int get _open => _count(
  "mmTest.connections.filter((c) => c.signalingState !== 'closed').length",
);
int get _made => _count('mmTest.connections.length');

Future<http.Response> _accept(http.Request request) async {
  final offer = (jsonDecode(request.body) as Map)['offer'] as Map;
  final answer = _eval('mmTest.answer(${jsonEncode(offer['sdp'])})'.toJS)!;
  final sdp = await (answer as JSPromise<JSString>).toDart;
  return http.Response(
    jsonEncode({
      'answer': {'type': 'answer', 'sdp': sdp.toDart},
    }),
    200,
  );
}

void main() {
  const url = 'https://switch.example';
  late PlatformWebRTC webrtc;
  late int asked;

  setUp(() {
    _eval(_page.toJS);
    webrtc = PlatformWebRTC()..iceServers = () async => [];
    asked = 0;
  });
  tearDown(() => webrtc.dispose());

  Future<void> withSwitch(
    Future<http.Response> Function(http.Request) answer,
    Future<void> Function() call,
  ) => http.runWithClient(
    call,
    () => MockClient((request) {
      asked++;
      return answer(request);
    }),
  );
  Future<void> publish(Future<http.Response> Function(http.Request) answer) =>
      withSwitch(answer, () => webrtc.publishToSwitch(url, 'stream-s1'));

  Future<void> until(bool Function() isSo) async {
    while (!isSo()) {
      await Future<void>.delayed(const Duration(milliseconds: 50));
    }
  }

  void expectAllOff() {
    expect(_live, 0);
    expect(_open, 0);
    expect(webrtc.publisherStream, isNull);
    expect(webrtc.connected, isFalse);
    expect(webrtc.cameraEnabled, isFalse);
  }

  test('publishes with camera and microphone', () async {
    await publish(_accept);
    expect(webrtc.connected, isTrue);
    expect(webrtc.cameraEnabled, isTrue);
    expect(_live, 2);
    webrtc.stopPublishing();
    expect(_live, 0);
    expect(_open, 0);
  });

  test('no answer in 15 seconds: camera and microphone go off, and a late '
      'answer changes nothing', () async {
    final late = Completer<http.Response>();
    late http.Request request;
    await expectLater(
      publish((r) {
        request = r;
        return late.future;
      }),
      throwsA(predicate((e) => '$e'.contains('15 seconds'))),
    );
    expectAllOff();
    late.complete(await _accept(request));
    await Future<void>.delayed(const Duration(seconds: 4));
    expectAllOff();
  });

  test('a refusal switches camera and microphone off', () async {
    await expectLater(
      publish((_) async => http.Response('full', 503)),
      throwsA(predicate((e) => '$e'.contains('503'))),
    );
    expectAllOff();
  });

  test('stopped before the answer came: stays off', () async {
    final answered = expectLater(
      publish((r) async {
        final answer = await _accept(r);
        webrtc.stopPublishing();
        return answer;
      }),
      throwsA(anything),
    );
    await answered;
    expectAllOff();
  });

  test('left while the browser asked for the camera: does not start', () async {
    _eval('mmTest.permission = new Promise((r) => { mmTest.allow = r; })'.toJS);
    final failed = expectLater(publish(_accept), throwsA(anything));
    await webrtc.disconnect(isHost: true);
    _eval('mmTest.allow()'.toJS);
    await failed;
    expect(asked, 0);
    expectAllOff();
  });

  test('a stalled connection is replaced three times, then given up, also '
      'when mm-switch refuses', () async {
    await publish(
      (r) => asked == 1 ? _accept(r) : Future.value(http.Response('full', 503)),
    );
    // Nothing goes out any more.
    _eval(
      'mmTest.connections[0].getSenders().forEach((s) => s.replaceTrack(null))'
          .toJS,
    );
    await until(() => webrtc.publisherFailed);
    expect(asked, 4);
    expect(_made, 4);
    expect(_open, 0);
    expect(_live, 2);
  });

  test('published again while a stalled connection is being replaced: only '
      'the new camera goes on air', () async {
    await publish(_accept);
    _eval(
      'mmTest.connections[0].getSenders().forEach((s) => s.replaceTrack(null))'
          .toJS,
    );
    // The browser asks for the camera again, and the replacement of the first
    // connection waits for the TURN credentials meanwhile.
    _eval('mmTest.permission = new Promise((r) => { mmTest.allow = r; })'.toJS);
    final second = publish(_accept);
    final credentials = Completer<List<Map<String, dynamic>>>();
    var waiting = false;
    webrtc.iceServers = () {
      waiting = true;
      return credentials.future;
    };
    await until(() => waiting);
    expect(_open, 0);

    webrtc.iceServers = () async => [];
    _eval('mmTest.allow()'.toJS);
    await second;
    credentials.complete([]);
    await Future<void>.delayed(const Duration(seconds: 1));
    expect(asked, 2);
    expect(_open, 1);
    expect(_live, 2);
    expect(webrtc.connected, isTrue);
    webrtc.stopPublishing();
    expect(_open, 0);
    expect(_live, 0);
  });

  test('watching: no answer in 15 seconds closes the connection, and it can '
      'be tried again', () async {
    await expectLater(
      withSwitch(
        (_) => Completer<http.Response>().future,
        () => webrtc.connectViaSwitch(url, 'stream-s1'),
      ),
      throwsA(predicate((e) => '$e'.contains('15 seconds'))),
    );
    expect(_open, 0);
    expect(webrtc.usesSwitch, isFalse);
    await withSwitch(_accept, () => webrtc.connectViaSwitch(url, 'stream-s1'));
    expect(webrtc.connected, isTrue);
    expect(_open, 1);
  });

  test('watching: left before the answer came, it does not begin', () async {
    await expectLater(
      withSwitch((r) async {
        final answer = await _accept(r);
        await webrtc.disconnect();
        return answer;
      }, () => webrtc.connectViaSwitch(url, 'stream-s1')),
      throwsA(anything),
    );
    expect(webrtc.connected, isFalse);
    expect(_open, 0);
  });

  group('watching: left while it connects, and joined again on the same '
      'stream:', () {
    late MMStream stream;
    late List<Map<String, dynamic>> servers;
    setUp(() {
      stream = MMStream(
        api: MMApiClient(
          baseUrl: 'https://mm.example',
          httpClient: MockClient((_) async => http.Response('{}', 200)),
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
        isHost: false,
        webrtc: webrtc,
      );
      servers = [];
      webrtc.iceServers = () async => servers;
    });
    tearDown(() => stream.dispose());

    Future<void> join(Future<http.Response> Function(http.Request) answer) =>
        withSwitch(answer, () => stream.connectViaSwitch(url, 'stream-s1'));

    /// Leaves, joins again while [goOn] has not let the first attempt go on
    /// yet, and looks at the new connection once that attempt has ended.
    Future<void> leaveAndJoin(Future<void> first, void Function() goOn) async {
      final ended = expectLater(
        first,
        throwsA(predicate((e) => '$e'.contains('left'))),
      );
      final before = asked;
      await stream.leave();
      expect(_open, 0);
      servers = [];
      await join(_accept);
      expect(stream.connected, isTrue);
      expect(asked, before + 1);
      final picture = webrtc.switchMediaStream;
      expect(picture, isNotNull);
      goOn();
      await ended;
      await Future<void>.delayed(const Duration(seconds: 1));
      expect(stream.connected, isTrue);
      expect(webrtc.connected, isTrue);
      expect(webrtc.switchMediaStream, same(picture));
      expect(asked, before + 1);
      expect(_open, 1);
      await stream.leave();
      expect(_open, 0);
    }

    test('waiting for the TURN credentials', () async {
      final credentials = Completer<List<Map<String, dynamic>>>();
      webrtc.iceServers = () => credentials.future;
      final first = join(_accept);
      webrtc.iceServers = () async => [];
      await leaveAndJoin(first, () => credentials.complete([]));
      expect(_made, 1);
    });

    test('gathering its addresses', () async {
      // Nobody answers there, so that it takes the full 8 seconds.
      servers = [
        {'urls': 'stun:192.0.2.1:3478'},
      ];
      final first = join(_accept);
      await until(
        () =>
            _count(
              "mmTest.connections.filter((c) => c.iceGatheringState === 'gathering').length",
            ) ==
            1,
      );
      await leaveAndJoin(first, () {});
      expect(_made, 2);
    });

    test('waiting for the answer', () async {
      final answer = Completer<http.Response>();
      late http.Request request;
      final first = join((r) {
        request = r;
        return answer.future;
      });
      await until(() => asked == 1);
      final accepted = await _accept(request);
      await leaveAndJoin(first, () => answer.complete(accepted));
      expect(_made, 2);
    });

    // A browser says little about a connection that was closed, so the events
    // are made here.
    test('what the earlier connection still says is not heard', () async {
      final heard = <String>[];
      stream.captionBatches.listen((b) => heard.addAll(b.map((s) => s.text)));
      await join(_accept);
      await stream.leave();
      await join(_accept);
      // The new one has said by then all it has to say.
      await until(
        () =>
            _count(
              "['connected', 'completed'].includes(mmTest.connections[1].iceConnectionState) ? 1 : 0",
            ) ==
            1,
      );
      await Future<void>.delayed(const Duration(seconds: 1));
      final picture = webrtc.switchMediaStream!;
      var told = 0;
      stream.addListener(() => told++);

      String track(int connection) =>
          (_eval(
                    '''(() => {
          const pc = new mmReal();
          const transceiver = pc.addTransceiver('video');
          const { receiver } = transceiver;
          mmTest.connections[$connection].dispatchEvent(new RTCTrackEvent(
            'track', { receiver, transceiver, track: receiver.track }));
          return receiver.track.id;
        })()'''
                        .toJS,
                  )!
                  as JSString)
              .toDart;
      void ice(int connection) => _eval(
        'mmTest.connections[$connection].dispatchEvent('
                "new Event('iceconnectionstatechange'))"
            .toJS,
      );
      Future<void> say(int connection, Map<String, Object> message) async {
        final data = jsonEncode(jsonEncode(message));
        _eval(
          'mmTest.channels[$connection].dispatchEvent('
                  "new MessageEvent('message', { data: $data }))"
              .toJS,
        );
        await Future<void>.delayed(Duration.zero);
      }

      Map<String, Object> caption(String text) => {
        'type': 'caption',
        'segments': [
          {'id': '1', 'text': text, 'final': true},
        ],
      };
      const codec = {'type': 'codec', 'video': 'h264'};

      final newest = track(1);
      expect(told, 1);
      told = 0;
      ice(0);
      expect(stream.connected, isTrue);
      track(0);
      await say(0, codec);
      expect(webrtc.switchMediaStream, same(picture));
      await say(0, caption('old'));
      expect(heard, isEmpty);
      expect(told, 0);

      await say(1, caption('new'));
      expect(heard, ['new']);
      await say(1, codec);
      expect(told, 1);
      expect(webrtc.switchMediaStream!.getVideoTracks().single.id, newest);
    });
  });
}
