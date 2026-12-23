import 'dart:async';

import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:livekit_client/livekit_client.dart' hide TimeoutException;
import 'package:matrixmedia_flutter/src/mm_api_client.dart';
import 'package:matrixmedia_flutter/src/mm_stream.dart';
import 'package:matrixmedia_flutter/src/mm_types.dart';
import 'package:matrixmedia_flutter/src/webrtc_platform.dart';

/// Camera, microphone and connection, without a device.
class _FakeMedia extends PlatformWebRTC {
  _FakeMedia(this.log, {this.fails = false});
  final List<String> log;
  final bool fails;

  /// When set, closing takes until it completes.
  Completer<void>? closing;

  @override
  Future<void> connectViaSwitch(
    String switchUrl,
    String sourceId, {
    String? viewerId,
    String? authToken,
  }) async => connected = true;

  @override
  Future<void> disconnect({bool isHost = false}) async {
    log.add('media off');
    if (fails) throw StateError('close failed');
    await closing?.future;
  }
}

class _Participant extends Fake implements RemoteParticipant {}

class _Publication extends Fake implements RemoteTrackPublication {}

class _Track extends Fake implements Track {}

MMStream _stream(
  List<String> log,
  Future<http.Response> Function() answer, {
  required bool isHost,
  bool mediaFails = false,
  _FakeMedia? media,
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
  webrtc: media ?? _FakeMedia(log, fails: mediaFails),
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

  test('a LiveKit room that was left changes nothing any more', () async {
    final media = _FakeMedia([])..closing = Completer();
    final stream = _stream(
      [],
      () async => http.Response('{"viewers":5}', 200),
      isHost: false,
      media: media,
    );
    // Nobody answers there, but the room is there and says what happens in it.
    await expectLater(
      stream.connect('http://127.0.0.1:9', 'token'),
      throwsA(anything),
    );
    final room = stream.room!;
    Future<void> say(RoomEvent event) async {
      // ignore: invalid_use_of_internal_member
      room.events.emit(event);
      await Future<void>.delayed(Duration.zero);
    }

    final participant = _Participant();
    final publication = _Publication();
    final subscribed = TrackSubscribedEvent(
      participant: participant,
      publication: publication,
      track: _Track(),
    );
    await say(subscribed);
    expect(stream.remoteTracks, [publication]);

    // Left, and joined again over mm-switch while the room still closes.
    final leaving = stream.leave();
    await stream.connectViaSwitch('https://switch.example', 'stream-s1');
    await Future<void>.delayed(Duration.zero);
    expect(stream.viewerCount, 5);
    var told = 0;
    stream.addListener(() => told++);
    for (final event in <RoomEvent>[
      const RoomReconnectedEvent(),
      subscribed,
      TrackUnsubscribedEvent(
        participant: participant,
        publication: publication,
        track: _Track(),
      ),
      ParticipantConnectedEvent(participant: participant),
      ParticipantDisconnectedEvent(participant: participant),
      RoomDisconnectedEvent(),
    ]) {
      await say(event);
      expect(
        (
          stream.connected,
          stream.viewerCount,
          stream.remoteTracks.length,
          told,
        ),
        (true, 5, 0, 0),
        reason: '${event.runtimeType}',
      );
    }

    media.closing!.complete();
    await leaving;
    expect(stream.connected, isTrue);
    stream.dispose();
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
