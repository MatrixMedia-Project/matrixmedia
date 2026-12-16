import 'dart:async';

import 'package:flutter_test/flutter_test.dart';

import 'package:matrixmedia_flutter/src/turn_config.dart';

/// What mm-core's GET /turn-credentials hands a signed-in user.
const _turn = MMTurnCredentials(
  urls: [
    'turn:media.example.org:3478',
    'turn:media.example.org:3478?transport=tcp',
  ],
  username: '1765000000:opaque-user',
  credential: 'hmac-of-the-username',
  ttlSecs: 86400,
);

bool _hasTurn(List<Map<String, dynamic>> servers) => servers.any((s) {
  final urls = s['urls'];
  final list = urls is List ? urls : [urls];
  return list.any((u) => RegExp(r'^turns?:').hasMatch('$u'));
});

MMTurnCredentials _with({
  List<String>? urls,
  String? username,
  String? credential,
}) => MMTurnCredentials(
  urls: urls ?? _turn.urls,
  username: username ?? _turn.username,
  credential: credential ?? _turn.credential,
  ttlSecs: _turn.ttlSecs,
);

void main() {
  group('defaults', () {
    test('ship no TURN server of their own', () {
      expect(defaultStunServers, isNotEmpty);
      for (final s in defaultStunServers) {
        expect('${s['urls']}', startsWith('stun:'));
        expect(s.containsKey('credential'), isFalse);
      }
      expect(_hasTurn(buildIceServers(null)), isFalse);
    });
  });

  group('buildIceServers', () {
    test("adds the deployment's TURN under its credential, after STUN", () {
      final servers = buildIceServers(_turn);
      expect(servers, [
        {'urls': 'stun:stun.l.google.com:19302'},
        {
          'urls': _turn.urls,
          'username': _turn.username,
          'credential': _turn.credential,
        },
      ]);
    });

    test('is STUN only without usable TURN', () {
      for (final turn in [
        null,
        _with(urls: []),
        _with(username: ''),
        _with(credential: ''),
        _with(urls: ['https://media.example.org', '']),
      ]) {
        expect(buildIceServers(turn), defaultStunServers, reason: '$turn');
      }
    });

    test('keeps only ICE URLs, trimmed', () {
      final servers = buildIceServers(
        _with(urls: [' turns:media.example.org:5349 ', 'http://nope.example']),
      );
      expect(servers.last['urls'], ['turns:media.example.org:5349']);
    });

    test('keeps a caller base list and never mutates it', () {
      final base = [
        {'urls': 'stun:stun.example.org:3478'},
      ];
      final servers = buildIceServers(_turn, base: base);
      expect(servers, hasLength(2));
      expect(servers.first, {'urls': 'stun:stun.example.org:3478'});
      expect(base, hasLength(1));
      servers.first['urls'] = 'changed';
      expect(base.first['urls'], 'stun:stun.example.org:3478');
    });
  });

  group('resolveIceServers', () {
    test(
      'without a fetcher (signed out) is STUN only and asks nothing',
      () async {
        expect(await resolveIceServers(null), defaultStunServers);
      },
    );

    test('adds TURN when the server hands out credentials', () async {
      var calls = 0;
      final servers = await resolveIceServers(() async {
        calls++;
        return _turn;
      });
      expect(calls, 1);
      expect(_hasTurn(servers), isTrue);
    });

    test(
      'falls back to STUN only when the server refuses (401/404/network)',
      () async {
        Object? why;
        final servers = await resolveIceServers(
          () async => throw Exception('HTTP 404'),
          onFallback: (reason) => why = reason,
        );
        expect(servers, defaultStunServers);
        expect('$why', contains('404'));
      },
    );

    test('does not wait past the timeout', () async {
      final never = Completer<MMTurnCredentials?>();
      Object? why;
      final servers = await resolveIceServers(
        () => never.future,
        timeout: const Duration(milliseconds: 10),
        onFallback: (reason) => why = reason,
      );
      expect(servers, defaultStunServers);
      expect(why, isA<TimeoutException>());
    });
  });

  group('MMTurnCredentials', () {
    test('reads the wire shape, per-call expiry included', () {
      final c = MMTurnCredentials.fromJson({
        'urls': ['turn:media.example.org:3478', 7],
        'username': 'u',
        'credential': 'c',
        'ttl_secs': 600,
        'expires_at': 1765000600,
      });
      expect(c.urls, ['turn:media.example.org:3478']);
      expect(c.ttlSecs, 600);
      expect(c.expiresAt, 1765000600);
    });

    test('toString never prints the credential', () {
      expect('$_turn', isNot(contains(_turn.credential)));
    });
  });
}
