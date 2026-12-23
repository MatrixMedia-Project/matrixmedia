import 'package:http/http.dart' as http;

import 'mm_error.dart';

/// How long mm-switch may take to answer an offer.
const switchAnswerLimit = Duration(seconds: 15);

/// Sends an offer to mm-switch.
///
/// After [switchAnswerLimit] it fails with [MMException.network] and the
/// request is cut off, so a late answer reaches nobody. mm-switch may still
/// have taken the offer; the caller closes its peer connection, and nothing
/// is sent.
Future<http.Response> postSwitchOffer(
  Uri url, {
  required Map<String, String> headers,
  required String body,
}) async {
  final client = http.Client();
  try {
    return await client
        .post(url, headers: headers, body: body)
        .timeout(
          switchAnswerLimit,
          onTimeout: () => throw MMException.network(
            'mm-switch did not answer within '
            '${switchAnswerLimit.inSeconds} seconds',
          ),
        );
  } finally {
    client.close();
  }
}
