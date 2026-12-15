import 'package:flutter_test/flutter_test.dart';
import 'package:matrixmedia_flutter/src/mm_api_client.dart';
import 'package:matrixmedia_flutter/src/mm_stream.dart';
import 'package:matrixmedia_flutter/src/mm_types.dart';

MMStreamInfo _info({String? title, List<String> tags = const []}) =>
    MMStreamInfo(
      streamId: 's1',
      roomId: '7',
      hostUserId: '@h:example',
      mediaType: MMMediaType.video,
      title: title,
      status: MMStreamStatus.active,
      participantCount: 1,
      startedAt: DateTime.utc(2026, 6, 7),
      tags: tags,
    );

void main() {
  test('applyInfo notifies listeners', () {
    final stream = MMStream(
      api: MMApiClient(baseUrl: 'https://mm.example'),
      info: _info(title: 'Old'),
      isHost: true,
    );
    var calls = 0;
    stream.addListener(() => calls++);

    stream.applyInfo(_info(title: 'New', tags: ['a']));

    expect(calls, 1);
    expect(stream.title, 'New');
    expect(stream.info.tags, ['a']);
  });

  test('applyInfo keeps session fields', () {
    // The host's stream as create answered it: connection details included.
    const e2ee = MME2eeInfo(
      enabled: true,
      algorithm: 'aes-gcm-256',
      keyId: 'k1',
      keyGeneration: 2,
      keyB64: 'a2V5',
    );
    final stream = MMStream(
      api: MMApiClient(baseUrl: 'https://mm.example'),
      info: MMStreamInfo(
        streamId: 's1',
        roomId: '7',
        hostUserId: '@h:example',
        mediaType: MMMediaType.video,
        title: 'Old',
        status: MMStreamStatus.active,
        participantCount: 1,
        startedAt: DateTime.utc(2026, 6, 7),
        sfuUrl: 'wss://sfu.example',
        sfuToken: 'sfu-token',
        e2ee: e2ee,
        switchUrl: 'https://switch.example',
        switchSourceId: 'stream-s1',
        switchPublisherToken: 'publisher-token',
        stateEventId: r'$anchor',
        categoryId: 'c1',
        tags: const ['old'],
        language: 'en',
      ),
      isHost: true,
    );

    // A PATCH reply: the stream row only, with the category and language cleared.
    stream.applyInfo(
      MMStreamInfo.fromJson({
        'id': 's1',
        'room_id': 7,
        'host_user_id': '@h:example',
        'media_type': 'video',
        'title': 'New',
        'status': 'active',
        'participant_count': 3,
        'started_at': '2026-06-07T00:00:00Z',
        'category_id': null,
        'tags': ['a'],
        'language': null,
      }),
    );

    final info = stream.info;
    expect(info.title, 'New');
    expect(info.tags, ['a']);
    expect(info.categoryId, isNull, reason: 'a cleared category stays cleared');
    expect(info.language, isNull, reason: 'a cleared language stays cleared');
    expect(info.participantCount, 3);
    expect(info.sfuUrl, 'wss://sfu.example');
    expect(info.sfuToken, 'sfu-token');
    expect(info.e2ee, same(e2ee));
    expect(info.switchUrl, 'https://switch.example');
    expect(info.switchSourceId, 'stream-s1');
    expect(info.switchPublisherToken, 'publisher-token');
    expect(info.useSwitchPublish, isTrue);
    expect(info.stateEventId, r'$anchor');
  });

  test('an empty state_event_id reads as none', () {
    // create/resume answer "" when the stream's marker write failed.
    final info = MMStreamInfo.fromJson({
      'stream_id': 's1',
      'state_event_id': '',
    });
    expect(info.stateEventId, isNull);
  });
}
