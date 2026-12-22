import 'package:flutter_test/flutter_test.dart';
import 'package:matrixmedia_flutter/src/mm_types.dart';

Map<String, dynamic> _recordingJson() => {
  'id': 'rec1',
  'stream_id': 's1',
  'host_user_id': '@a:x.y',
  'media_type': 'video',
  'status': 'ready',
  'playback_url': 'https://mm.example/_mm/recordings/r1.webm',
  'created_at': '2026-12-07T00:00:00Z',
};

void main() {
  group('MMRecording preview picture', () {
    test('thumbnail_url is passed on as the server sent it', () {
      final r = MMRecording.fromJson({
        ..._recordingJson(),
        'thumbnail_url': 'https://mm.example/_mm/recordings/r1.jpg',
      });
      expect(r.thumbnailUrl, 'https://mm.example/_mm/recordings/r1.jpg');
    });

    test('is null when the server has none, or is too old to say', () {
      expect(
        MMRecording.fromJson({
          ..._recordingJson(),
          'thumbnail_url': null,
        }).thumbnailUrl,
        isNull,
      );
      expect(MMRecording.fromJson(_recordingJson()).thumbnailUrl, isNull);
    });
  });
}
