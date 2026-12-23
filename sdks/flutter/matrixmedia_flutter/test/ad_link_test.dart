import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:matrixmedia_flutter/src/ad_link.dart';
import 'package:matrixmedia_flutter/src/mm_api_client.dart';
import 'package:matrixmedia_flutter/src/mm_types.dart';
import 'package:matrixmedia_flutter/widgets/mm_ad_player.dart';

void main() {
  test('https links are opened', () {
    for (final link in [
      'https://shop.example/offer?id=1&x=a%20b#top',
      'https://shop.example:8443/',
    ]) {
      expect(safeAdLink(link), link);
    }
    expect(safeAdLink('  HTTPS://shop.example/ '), 'https://shop.example/');
  });

  test('anything else is not', () {
    for (final link in [
      null,
      '',
      'shop.example',
      '/offer',
      '//shop.example/offer',
      'https:',
      'https:///offer',
      'http://shop.example',
      'mailto:a@shop.example',
      'file:///tmp/a',
      'data:text/html,hi',
      'blob:https://shop.example/1',
      'javascript:void(0)',
      ' JavaScript:void(0)',
      'java\nscript:void(0)',
      '\u0001javascript:void(0)',
    ]) {
      expect(safeAdLink(link), isNull, reason: '$link');
    }
  });

  Future<List<String>> showAd(WidgetTester tester, String? link) async {
    final requests = <String>[];
    final api = MMApiClient(
      baseUrl: 'https://mm.example',
      httpClient: MockClient((request) async {
        requests.add(request.body);
        return http.Response('{}', 200);
      }),
    );
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: MMAdPlayer(
            decision: MMAdDecision(
              type: 'serve_ad',
              ad: MMAdDecisionAd(
                adId: 'a1',
                title: 'Ad',
                mediaUrl: 'https://cdn.example/a.webm',
                durationSecs: 15,
                clickThroughUrl: link,
                ownerType: 'creator',
              ),
              impressionToken: 't1',
            ),
            api: api,
            streamId: 's1',
            onComplete: () {},
          ),
        ),
      ),
    );
    return requests;
  }

  testWidgets('the player offers an https link', (tester) async {
    await showAd(tester, 'https://shop.example');
    expect(find.text('Learn More'), findsOneWidget);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('the player offers no link of another kind', (tester) async {
    await showAd(tester, 'javascript:void(0)');
    expect(find.text('AD'), findsOneWidget);
    expect(find.text('Learn More'), findsNothing);
    await tester.pumpWidget(const SizedBox());
  });
}
