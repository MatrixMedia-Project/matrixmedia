import 'dart:async';

import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:matrixmedia_flutter/src/mm_api_client.dart';
import 'package:matrixmedia_flutter/src/mm_stream.dart';
import 'package:matrixmedia_flutter/src/mm_types.dart';
import 'package:matrixmedia_flutter/src/webrtc_platform.dart';

/// Camera, microphone and connection, without a device.
class _FakeMedia extends PlatformWebRTC {
  _FakeMedia(this.log, {this.fails = false});
  final List<String> log;
  final bool fails;

  @override
  Future<void> connectViaSwitch(
    String switchUrl,
    String sourceId, {
    String? viewerId,
    String? authToken,
  }) async => connected = true;

  @override
  Future<void> publishToSwitch(
    String switchUrl,
    String sourceId, {
    String? authToken,
  }) async => throw StateError('no answer');

  @override
  Future<void> disconnect({bool isHost = false}) async {
    log.add('media off');
    if (fails) throw StateError('close failed');
  }
}

MMStream _stream(
  List<String> log,
  Future<http.Response> Function() answer, {
  required bool isHost,
  bool mediaFails = false,
}) => MMStream(
  api: MMApiClient(
    baseUrl: 'https://mm.example',
    httpClient: MockClient((request) {
      log.add('${request.method} ${request.url.path}');
      return answer();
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
  webrtc: _FakeMedia(log, fails: mediaFails),
);

Future<http.Response> _ok() async => http.Response('{"viewers":1}', 200);

void main() {
  for (final (name, isHost, path) in [
    ('end', true, 'POST /_mm/client/v1/streams/s1/end'),
    ('leave', false, 'POST /_mm/client/v1/streams/s1/leave'),
  ]) {
    Future<void> go(MMStream s) => isHost ? s.end() : s.leave();

    group('$name()', () {
      test('stops the media before it calls the server', () async {
        final log = <String>[];
        await go(_stream(log, _ok, isHost: isHost));
        expect(log, ['media off', path]);
      });

      testWidgets('stops the media at once when the server never answers', (
        tester,
      ) async {
        final log = <String>[];
        Object? error;
        final stream = _stream(
          log,
          () => Completer<http.Response>().future,
          isHost: isHost,
        );
        unawaited(go(stream).catchError((Object e) => error = e));
        await tester.pump();
        expect(log.first, 'media off');
        expect(stream.connected, isFalse);
        expect(error, isNull);

        // The caller is told, and does not wait for ever.
        await tester.pump(const Duration(seconds: 5));
        expect(error, isA<TimeoutException>());
        // The request itself ends later, unnoticed.
        await tester.pump(const Duration(seconds: 10));
        expect(error, isA<TimeoutException>());
      });

      test('passes the server\'s error on, with the media off', () async {
        final log = <String>[];
        final stream = _stream(
          log,
          () async => http.Response('{"error":"MM_INTERNAL"}', 500),
          isHost: isHost,
        );
        await expectLater(go(stream), throwsA(anything));
        expect(log.first, 'media off');
        expect(stream.connected, isFalse);
      });

      test('tells the server even when closing the media fails', () async {
        final log = <String>[];
        final stream = _stream(log, _ok, isHost: isHost, mediaFails: true);
        await go(stream);
        expect(log, ['media off', path]);
        expect(stream.connected, isFalse);
      });
    });
  }

  test('a failed publish tells the screen, which drops the preview', () async {
    final stream = _stream([], _ok, isHost: true);
    var told = 0;
    stream.addListener(() => told++);
    await expectLater(
      stream.publishToSwitch('https://switch.example', 'stream-s1'),
      throwsStateError,
    );
    expect(told, 1);
    expect(stream.connected, isFalse);
  });

  test('sends nothing to mm-switch itself', () async {
    final log = <String>[];
    final stream = _stream(log, _ok, isHost: true);
    await stream.connectViaSwitch('https://switch.example', 'stream-s1');
    await http.runWithClient(
      stream.end,
      () => MockClient((request) async {
        log.add('direct ${request.method} ${request.url}');
        return http.Response('', 401);
      }),
    );
    expect(log.where((l) => l.startsWith('direct')), isEmpty);
  });

  group('viewer count', () {
    const path = 'GET /_mm/fleet/v1/streams/s1/api/viewers';

    testWidgets('is asked for at once, then every 15 seconds', (tester) async {
      final log = <String>[];
      final stream = _stream(log, _ok, isHost: false);
      await stream.connectViaSwitch('https://switch.example', 'stream-s1');
      await tester.pump();
      expect(log, [path]);
      expect(stream.viewerCount, 1);
      await tester.pump(const Duration(seconds: 14));
      expect(log, [path]);
      await tester.pump(const Duration(seconds: 1));
      expect(log, [path, path]);

      await stream.leave();
      log.clear();
      await tester.pump(const Duration(minutes: 1));
      expect(log, isEmpty);
    });

    testWidgets('is not asked for again while a request runs', (tester) async {
      final log = <String>[];
      final stream = _stream(
        log,
        () => Completer<http.Response>().future,
        isHost: false,
      );
      await stream.connectViaSwitch('https://switch.example', 'stream-s1');
      await tester.pump(const Duration(seconds: 15));
      expect(log, [path]);

      // The first request has reached its time limit: the count goes on.
      await tester.pump(const Duration(seconds: 15));
      expect(log, [path, path]);
      stream.dispose();
      await tester.pump(const Duration(seconds: 15));
      expect(log, [path, path]);
    });
  });
}
