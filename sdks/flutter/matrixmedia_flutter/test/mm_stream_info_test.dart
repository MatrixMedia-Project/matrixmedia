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
}
