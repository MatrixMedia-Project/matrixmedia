import 'package:flutter_test/flutter_test.dart';
import 'package:matrixmedia_flutter/src/mm_types.dart';

/// Real recording-API wire shape (`RecordingResponse`): `playback_url` is the
/// WebM, and `mp4_url` the H.264/AAC rendition the server adds once its
/// transcode is ready. The server's rule for clients: prefer `mp4_url`, fall
/// back to the WebM `playback_url` when it is absent.
Map<String, dynamic> _recordingJson({Object? mp4Url}) => {
  'id': 'rec1',
  'stream_id': 's1',
  'host_user_id': '@a:x.y',
  'media_type': 'video',
  'title': 'Show',
  'status': 'ready',
  'playback_url': 'https://cdn.example/r1.webm',
  'mxc_url': null,
  'created_at': '2026-12-07T00:00:00Z',
  'mp4_url': mp4Url,
};

void main() {
  group('MMRecording MP4 rendition', () {
    test('mp4_url parses and is the preferred playback URL', () {
      final r = MMRecording.fromJson(
        _recordingJson(mp4Url: 'https://cdn.example/r1.mp4'),
      );
      expect(r.mp4Url, 'https://cdn.example/r1.mp4');
      expect(r.playbackUrl, 'https://cdn.example/r1.webm');
      expect(r.preferredPlaybackUrl, 'https://cdn.example/r1.mp4');
    });

    test('without mp4_url the WebM playback_url is used', () {
      final r = MMRecording.fromJson(_recordingJson());
      expect(r.mp4Url, isNull);
      expect(r.preferredPlaybackUrl, 'https://cdn.example/r1.webm');
    });

    test('a payload without the key (older servers) still parses', () {
      final json = _recordingJson()..remove('mp4_url');
      final r = MMRecording.fromJson(json);
      expect(r.mp4Url, isNull);
      expect(r.preferredPlaybackUrl, 'https://cdn.example/r1.webm');
    });

    test('nothing playable yet gives null', () {
      final json = _recordingJson()..remove('playback_url');
      expect(MMRecording.fromJson(json).preferredPlaybackUrl, isNull);
    });
  });
}
