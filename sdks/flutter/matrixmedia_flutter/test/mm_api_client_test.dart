import 'dart:async';

import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'dart:convert';

import 'package:matrixmedia_flutter/src/mm_api_client.dart';
import 'package:matrixmedia_flutter/src/mm_error.dart';
import 'package:matrixmedia_flutter/src/mm_types.dart';

void main() {
  MMApiClient apiWith(void Function(http.Request) onRequest) {
    final client = MockClient((request) async {
      onRequest(request);
      return http.Response('{}', 200);
    });
    return MMApiClient(baseUrl: 'https://mm.example', httpClient: client)
      ..setToken('mm-token', 'refresh-token');
  }

  group('time limit', () {
    final networkError = isA<MMException>()
        .having((e) => e.code, 'code', 'MM_NETWORK')
        .having((e) => e.httpStatus, 'status', null);

    // One call per HTTP method that _request() knows.
    final calls = <String, Future<void> Function(MMApiClient)>{
      'GET': (api) => api.getStream('s1'),
      'POST': (api) => api.subscribe('t1'),
      'PUT': (api) => api.setStreamCaptions('s1', 'on'),
      'PATCH': (api) =>
          api.updateStreamInfo('s1', const MMStreamInfoChanges(title: 'New')),
      'DELETE': (api) => api.deleteAd('a1'),
    };
    for (final MapEntry(key: method, value: call) in calls.entries) {
      testWidgets('$method ends after 15 seconds without an answer', (
        tester,
      ) async {
        final methods = <String>[];
        final api = MMApiClient(
          baseUrl: 'https://mm.example',
          httpClient: MockClient((request) {
            methods.add(request.method);
            return Completer<http.Response>().future;
          }),
        );
        Object? error;
        call(api).then<void>((_) {}, onError: (Object e) => error = e).ignore();
        await tester.pump(const Duration(milliseconds: 14900));
        expect(error, isNull);
        await tester.pump(const Duration(milliseconds: 200));
        expect(error, networkError);
        // Not sent again: the server may have done it already.
        await tester.pump(const Duration(minutes: 1));
        expect(methods, [method]);
      });
    }

    testWidgets('an answer after 14 seconds still counts', (tester) async {
      final api = MMApiClient(
        baseUrl: 'https://mm.example',
        httpClient: MockClient((_) async {
          await Future<void>.delayed(const Duration(seconds: 14));
          return http.Response('{"done":true}', 200);
        }),
      );
      Map<String, dynamic>? answer;
      api.subscribe('t1').then((v) => answer = v).ignore();
      await tester.pump(const Duration(seconds: 14));
      await tester.pump();
      expect(answer, {'done': true});
    });

    testWidgets('a refresh that hangs gives the original error', (
      tester,
    ) async {
      final api = MMApiClient(
        baseUrl: 'https://mm.example',
        httpClient: MockClient((request) async {
          if (request.url.path.endsWith('/auth/refresh')) {
            return Completer<http.Response>().future;
          }
          return http.Response(
            '{"error":"MM_TOKEN_EXPIRED","message":"expired"}',
            401,
          );
        }),
      )..setToken('mm-token', 'refresh-token');
      Object? error;
      api
          .subscribe('t1')
          .then<void>((_) {}, onError: (Object e) => error = e)
          .ignore();
      await tester.pump(const Duration(milliseconds: 14900));
      expect(error, isNull);
      await tester.pump(const Duration(milliseconds: 200));
      expect(
        error,
        isA<MMException>().having((e) => e.code, 'code', 'MM_TOKEN_EXPIRED'),
      );
      expect(api.isAuthenticated, isTrue);
    });
  });

  group('fleet viewer count', () {
    test(
      'uses the authenticated fleet proxy, not the direct switch list',
      () async {
        final requests = <http.Request>[];
        final client = MockClient((request) async {
          requests.add(request);
          return http.Response('{"stream_id":"abc","viewers":3}', 200);
        });
        final api = MMApiClient(
          baseUrl: 'https://mm.example',
          httpClient: client,
        )..setToken('mm-token', 'refresh-token');

        expect(await api.getStreamViewerCount('abc'), 3);
        expect(requests, hasLength(1));
        expect(
          requests.single.url.toString(),
          'https://mm.example/_mm/fleet/v1/streams/abc/api/viewers',
        );
        expect(requests.single.headers['Authorization'], 'Bearer mm-token');
      },
    );

    test('refresh keeps the fleet prefix when the session expires', () async {
      final paths = <String>[];
      var viewerCalls = 0;
      final client = MockClient((request) async {
        paths.add(request.url.path);
        if (request.url.path.endsWith('/auth/refresh')) {
          return http.Response(
            '{"mm_token":"fresh-mm","refresh_token":"fresh-refresh","user_id":"@a:example","expires_in":900}',
            200,
          );
        }
        viewerCalls++;
        if (viewerCalls == 1) {
          return http.Response(
            '{"error":"MM_TOKEN_EXPIRED","message":"invalid token: ExpiredSignature"}',
            403,
          );
        }
        return http.Response('{"stream_id":"abc","viewers":4}', 200);
      });
      final api = MMApiClient(baseUrl: 'https://mm.example', httpClient: client)
        ..setToken('expired-mm', 'refresh-token');

      expect(await api.getStreamViewerCount('abc'), 4);
      expect(paths, [
        '/_mm/fleet/v1/streams/abc/api/viewers',
        '/_mm/client/v1/auth/refresh',
        '/_mm/fleet/v1/streams/abc/api/viewers',
      ]);
    });
  });

  group('stream captions opt-in', () {
    test('getStreamCaptions hits the per-stream endpoint', () async {
      http.Request? seen;
      final api = apiWith((r) => seen = r);
      await api.getStreamCaptions('abc');
      expect(
        seen!.url.toString(),
        'https://mm.example/_mm/client/v1/streams/abc/captions',
      );
      expect(seen!.method, 'GET');
    });

    test('setStreamCaptions PUTs the opt-in choice', () async {
      http.Request? seen;
      final api = apiWith((r) => seen = r);
      await api.setStreamCaptions('abc', 'on');
      expect(
        seen!.url.toString(),
        'https://mm.example/_mm/client/v1/streams/abc/captions',
      );
      expect(seen!.method, 'PUT');
      expect(seen!.body, '{"opt_in":"on"}');
    });

    test('getCreatorCaptions hits the creator default endpoint', () async {
      http.Request? seen;
      final api = apiWith((r) => seen = r);
      await api.getCreatorCaptions();
      expect(
        seen!.url.toString(),
        'https://mm.example/_mm/client/v1/creator/me/captions',
      );
      expect(seen!.method, 'GET');
    });
  });

  group('stream share grants', () {
    MMApiClient apiReturning(String body) {
      final client = MockClient((_) async => http.Response(body, 200));
      return MMApiClient(baseUrl: 'https://mm.example', httpClient: client)
        ..setToken('mm-token', 'refresh-token');
    }

    test(
      'createStreamShareGrant POSTs link_access public and returns the grant',
      () async {
        http.Request? seen;
        final api = apiWith((r) => seen = r);
        // The mock answers {} so the shape assertion lives in the
        // integration path; here we pin method, path, and body.
        await api.createStreamShareGrant('abc', linkAccess: 'public');
        expect(
          seen!.url.toString(),
          'https://mm.example/_mm/client/v1/streams/abc/share-grants',
        );
        expect(seen!.method, 'POST');
        expect(seen!.body, '{"link_access":"public"}');
      },
    );

    test('createStreamShareGrant decodes the minted grant', () async {
      final api = apiReturning(
        '{"grant_id":"g1","stream_id":"abc","expires_at":"2026-11-13T04:33:07Z","link_access":"public","paywall_price_sats":null}',
      );
      final grant = await api.createStreamShareGrant(
        'abc',
        linkAccess: 'public',
      );
      expect(grant['grant_id'], 'g1');
      expect(grant['link_access'], 'public');
    });

    test(
      'createStreamShareGrant sends share_type and price when given',
      () async {
        http.Request? seen;
        final api = apiWith((r) => seen = r);
        await api.createStreamShareGrant(
          'abc',
          linkAccess: 'public',
          shareType: 'SINGLE_SHARE_PAID',
          paywallPriceSats: 250,
        );
        expect(seen!.method, 'POST');
        expect(
          seen!.body,
          '{"link_access":"public","share_type":"SINGLE_SHARE_PAID","paywall_price_sats":250}',
        );
      },
    );

    test('createStreamShareGrant decodes the minted share_type', () async {
      final api = apiReturning(
        '{"grant_id":"g1","stream_id":"abc","expires_at":"2026-11-13T04:33:07Z","link_access":"public","share_type":"SINGLE_SHARE_FREE","paywall_price_sats":null}',
      );
      final grant = await api.createStreamShareGrant(
        'abc',
        shareType: 'SINGLE_SHARE_FREE',
      );
      expect(grant['share_type'], 'SINGLE_SHARE_FREE');
    });

    test('revokeStreamShareGrant DELETEs the grant', () async {
      http.Request? seen;
      final api = apiWith((r) => seen = r);
      await api.revokeStreamShareGrant('abc', 'g1');
      expect(
        seen!.url.toString(),
        'https://mm.example/_mm/client/v1/streams/abc/share-grants/g1',
      );
      expect(seen!.method, 'DELETE');
    });

    test(
      'shareWatchUrl builds the anonymous viewer link on the API origin',
      () async {
        final api = apiWith((_) {});
        expect(
          api.shareWatchUrl('abc', 'g1'),
          'https://mm.example/_mm/viewer/watch/abc?grant=g1',
        );
      },
    );
  });

  group('discoverSearch', () {
    test('encodes spaces, @ and : in the query string', () async {
      late http.Request seen;
      final api = apiWith((r) => seen = r);
      await api.discoverSearch(
        q: '@alice:example.org live music',
        type: 'live',
        category: 'gaming',
        limit: 20,
        cursor: 40,
      );
      expect(seen.method, 'GET');
      expect(seen.url.path, '/_mm/client/v1/discover/search');
      expect(seen.url.queryParameters, {
        'q': '@alice:example.org live music',
        'type': 'live',
        'category': 'gaming',
        'limit': '20',
        'cursor': '40',
      });
      final raw = seen.url.query;
      expect(raw, contains('%40alice%3Aexample.org'));
      expect(raw, isNot(contains(' ')));
      expect(raw, isNot(contains('@')));
      expect(seen.headers['Authorization'], 'Bearer mm-token');
    });

    test('omits optional parameters and sends an empty q', () async {
      late http.Request seen;
      final api = apiWith((r) => seen = r);
      await api.discoverSearch(type: 'live');
      expect(seen.url.queryParameters, {'q': '', 'type': 'live'});
    });

    test('429 surfaces as MMException with httpStatus 429', () async {
      var calls = 0;
      final client = MockClient((request) async {
        calls++;
        return http.Response(
          '{"error":"MM_RATE_LIMITED","message":"slow down"}',
          429,
        );
      });
      final api = MMApiClient(baseUrl: 'https://mm.example', httpClient: client)
        ..setToken('mm-token', 'refresh-token');
      await expectLater(
        api.discoverSearch(q: 'abc'),
        throwsA(
          isA<MMException>().having((e) => e.httpStatus, 'httpStatus', 429),
        ),
      );
      expect(calls, 1, reason: 'no automatic retry');
    });

    test('keeps the query when retrying after a token refresh', () async {
      final urls = <Uri>[];
      var searchCalls = 0;
      final client = MockClient((request) async {
        urls.add(request.url);
        if (request.url.path.endsWith('/auth/refresh')) {
          return http.Response(
            '{"mm_token":"m2","refresh_token":"r2","user_id":"@a:example","expires_in":900}',
            200,
          );
        }
        searchCalls++;
        if (searchCalls == 1) {
          return http.Response(
            '{"error":"MM_TOKEN_EXPIRED","message":"invalid token: ExpiredSignature"}',
            403,
          );
        }
        return http.Response('{"results":[],"next_cursor":null}', 200);
      });
      final api = MMApiClient(baseUrl: 'https://mm.example', httpClient: client)
        ..setToken('mm-token', 'refresh-token');
      final res = await api.discoverSearch(q: 'a b');
      expect(res['results'], isEmpty);
      expect(urls.last.queryParameters['q'], 'a b');
    });

    test('a 401 refresh retry re-sends q, type and cursor', () async {
      final urls = <Uri>[];
      var searchCalls = 0;
      final client = MockClient((request) async {
        urls.add(request.url);
        if (request.url.path.endsWith('/auth/refresh')) {
          return http.Response(
            '{"mm_token":"m2","refresh_token":"r2","user_id":"@a:example","expires_in":900}',
            200,
          );
        }
        searchCalls++;
        if (searchCalls == 1) {
          return http.Response(
            '{"error":"MM_TOKEN_EXPIRED","message":"token expired"}',
            401,
          );
        }
        return http.Response('{"results":[],"next_cursor":null}', 200);
      });
      final api = MMApiClient(baseUrl: 'https://mm.example', httpClient: client)
        ..setToken('mm-token', 'refresh-token');
      await api.discoverSearch(q: 'a b', type: 'vod', cursor: 40);
      final searches = urls
          .where((u) => u.path.endsWith('/discover/search'))
          .toList();
      expect(searches, hasLength(2));
      for (final u in searches) {
        expect(u.queryParameters, {'q': 'a b', 'type': 'vod', 'cursor': '40'});
      }
    });

    test('q with + & # round-trips', () async {
      late http.Request seen;
      final api = apiWith((r) => seen = r);
      await api.discoverSearch(q: 'c++ & #tag');
      expect(seen.url.query, contains('%2B'));
      expect(seen.url.query, contains('%26'));
      expect(seen.url.query, contains('%23'));
      expect(seen.url.queryParameters['q'], 'c++ & #tag');
    });

    test('a plain-text 429 body still yields MMException(429)', () async {
      final client = MockClient(
        (request) async => http.Response('Too Many Requests', 429),
      );
      final api = MMApiClient(baseUrl: 'https://mm.example', httpClient: client)
        ..setToken('mm-token', 'refresh-token');
      await expectLater(
        api.discoverSearch(q: 'abc'),
        throwsA(
          isA<MMException>().having((e) => e.httpStatus, 'httpStatus', 429),
        ),
      );
    });
  });

  group('createStream body', () {
    Future<Map<String, dynamic>> bodyOf(
      Future<void> Function(MMApiClient api) call,
    ) async {
      late Map<String, dynamic> body;
      final client = MockClient((request) async {
        expect(request.url.path, '/_mm/client/v1/streams');
        body = jsonDecode(request.body) as Map<String, dynamic>;
        return http.Response('{"stream_id":"s1","room_id":"!r:x"}', 200);
      });
      final api = MMApiClient(baseUrl: 'https://mm.example', httpClient: client)
        ..setToken('mm-token', 'refresh-token');
      await call(api);
      return body;
    }

    test('sends category_id, tags, language and discoverable', () async {
      final body = await bodyOf((api) async {
        await api.createStream(
          roomId: '!r:x',
          title: 'T',
          categoryId: '11111111-2222-3333-4444-555555555555',
          tags: ['music', 'live'],
          language: 'en',
          discoverable: false,
        );
      });
      expect(body['category_id'], '11111111-2222-3333-4444-555555555555');
      expect(body['tags'], ['music', 'live']);
      expect(body['language'], 'en');
      expect(body['discoverable'], false);
    });

    test(
      'omits null category and language, always sends discoverable',
      () async {
        final body = await bodyOf((api) => api.createStream(roomId: '!r:x'));
        expect(body.containsKey('category_id'), isFalse);
        expect(body.containsKey('language'), isFalse);
        expect(body['tags'], isEmpty);
        expect(body['discoverable'], true);
      },
    );

    test('MMStreamConfig defaults', () {
      const c = MMStreamConfig();
      expect(c.categoryId, isNull);
      expect(c.tags, isEmpty);
      expect(c.language, isNull);
      expect(c.discoverable, isTrue);
    });
  });

  group('stream info edit', () {
    test('updateStreamInfo sends PATCH', () async {
      final requests = <http.Request>[];
      final client = MockClient((request) async {
        requests.add(request);
        return http.Response(
          jsonEncode({
            'id': 's1',
            'room_id': 7,
            'host_user_id': '@h:example',
            'media_type': 'video',
            'title': 'New',
            'status': 'active',
            'participant_count': 1,
            'started_at': '2026-06-07T00:00:00Z',
            'category_id': null,
            'tags': ['a', 'b'],
            'language': 'de',
          }),
          200,
        );
      });
      final api = MMApiClient(baseUrl: 'https://mm.example', httpClient: client)
        ..setToken('mm-token', 'refresh-token');

      final info = await api.updateStreamInfo(
        's1',
        const MMStreamInfoChanges(
          title: 'New',
          clearCategory: true,
          tags: ['a', 'b'],
        ),
      );

      expect(requests.single.method, 'PATCH');
      expect(
        requests.single.url.toString(),
        'https://mm.example/_mm/client/v1/streams/s1',
      );
      expect(jsonDecode(requests.single.body), {
        'title': 'New',
        'category_id': null,
        'tags': ['a', 'b'],
      });
      expect(info.title, 'New');
      expect(info.categoryId, isNull);
      expect(info.tags, ['a', 'b']);
      expect(info.language, 'de');
    });

    test('toJson omits absent fields and writes null for clears', () {
      expect(const MMStreamInfoChanges().toJson(), isEmpty);
      expect(const MMStreamInfoChanges(title: 'T').toJson(), {'title': 'T'});
      expect(
        const MMStreamInfoChanges(
          categoryId: 'c1',
          language: 'en',
          tags: [],
        ).toJson(),
        {'category_id': 'c1', 'language': 'en', 'tags': <String>[]},
      );
      expect(
        const MMStreamInfoChanges(
          clearCategory: true,
          clearLanguage: true,
        ).toJson(),
        {'category_id': null, 'language': null},
      );
    });

    test('MMStreamInfo tolerates absent category, tags and language', () {
      final info = MMStreamInfo.fromJson({
        'id': 's1',
        'room_id': 7,
        'host_user_id': '@h:example',
      });
      expect(info.categoryId, isNull);
      expect(info.tags, isEmpty);
      expect(info.language, isNull);
    });
  });

  group('turn credentials', () {
    test('asks this deployment, signed in, for one stream', () async {
      final requests = <http.Request>[];
      final client = MockClient((request) async {
        requests.add(request);
        return http.Response(
          '{"urls":["turn:media.example.org:3478"],"username":"u","credential":"c","ttl_secs":600}',
          200,
        );
      });
      final api = MMApiClient(baseUrl: 'https://mm.example', httpClient: client)
        ..setToken('mm-token', 'refresh-token');

      final turn = await api.getTurnCredentials(streamId: 's 1');
      expect(turn.urls, ['turn:media.example.org:3478']);
      expect(turn.username, 'u');
      expect(turn.ttlSecs, 600);
      expect(
        requests.single.url.toString(),
        'https://mm.example/_mm/client/v1/turn-credentials?stream_id=s+1',
      );
      expect(requests.single.headers['Authorization'], 'Bearer mm-token');
    });

    test('sends no stream id when none is given', () async {
      final requests = <http.Request>[];
      final api = apiWith(requests.add);
      await api.getTurnCredentials();
      expect(requests.single.url.query, isEmpty);
    });

    test('a server without TURN answers 404 as an MMException', () async {
      final client = MockClient(
        (_) async => http.Response(
          '{"error":"MM_NOT_FOUND","message":"TURN credentials not configured"}',
          404,
        ),
      );
      final api = MMApiClient(baseUrl: 'https://mm.example', httpClient: client)
        ..setToken('mm-token', 'refresh-token');
      await expectLater(
        api.getTurnCredentials(),
        throwsA(isA<MMException>().having((e) => e.httpStatus, 'status', 404)),
      );
    });
  });
}
