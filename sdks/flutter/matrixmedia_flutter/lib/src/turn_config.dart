/// ICE servers for mm-switch WebRTC publishers and viewers.
///
/// No TURN server is built in: TURN belongs to the deployment the client
/// talks to. `MMStream` asks that deployment's mm-core
/// (`GET /turn-credentials`) before every peer connection and adds the TURN
/// servers it names, with a fresh short-lived credential. When the server
/// offers none — signed out, TURN not configured, an error, or no answer in
/// time — the connection runs on STUN alone. It never falls back to a TURN
/// host of its own.
library;

/// STUN every connection starts from. STUN only tells the client its public
/// address: it relays no media and takes no credential.
const defaultStunServers = <Map<String, dynamic>>[
  {'urls': 'stun:stun.l.google.com:19302'},
];

/// How long a connection waits for TURN credentials before going on without.
const turnCredentialsTimeout = Duration(seconds: 5);

/// ICE URL schemes WebRTC accepts (RFC 7064 / RFC 7065).
final _iceUrl = RegExp(r'^(stun|stuns|turn|turns):', caseSensitive: false);

/// Short-lived TURN credentials from mm-core's `GET /turn-credentials`.
class MMTurnCredentials {
  /// ICE server URIs the credential is valid for. Empty when the server has
  /// no `MM_TURN_URLS` configured: there is then no TURN to use.
  final List<String> urls;

  /// TURN username (coturn REST: `"<unix_expiry>[:<opaque_id>]"`).
  final String username;

  /// TURN password for [username].
  final String credential;

  /// Seconds the credential stays valid.
  final int ttlSecs;

  /// Unix second the credential stops working (per-call mode only).
  final int? expiresAt;

  const MMTurnCredentials({
    required this.urls,
    required this.username,
    required this.credential,
    required this.ttlSecs,
    this.expiresAt,
  });

  factory MMTurnCredentials.fromJson(Map<String, dynamic> json) {
    final rawUrls = json['urls'];
    return MMTurnCredentials(
      urls: rawUrls is List ? rawUrls.whereType<String>().toList() : const [],
      username: json['username'] as String? ?? '',
      credential: json['credential'] as String? ?? '',
      ttlSecs: (json['ttl_secs'] as num?)?.toInt() ?? 0,
      expiresAt: (json['expires_at'] as num?)?.toInt(),
    );
  }

  /// Never prints the credential.
  @override
  String toString() =>
      'MMTurnCredentials(urls: $urls, ttlSecs: $ttlSecs, credential: <redacted>)';
}

/// ICE servers for one connection: [base] (STUN by default) plus the
/// deployment's TURN servers from [turn]. Without usable TURN — no
/// credentials, no ICE URLs, or an empty username or credential (which
/// WebRTC would reject outright) — the result is [base] alone.
List<Map<String, dynamic>> buildIceServers(
  MMTurnCredentials? turn, {
  List<Map<String, dynamic>> base = defaultStunServers,
}) {
  final servers = [for (final s in base) Map<String, dynamic>.of(s)];
  if (turn == null || turn.username.isEmpty || turn.credential.isEmpty) {
    return servers;
  }
  final urls = turn.urls
      .map((u) => u.trim())
      .where((u) => _iceUrl.hasMatch(u))
      .toList();
  if (urls.isEmpty) return servers;
  servers.add({
    'urls': urls,
    'username': turn.username,
    'credential': turn.credential,
  });
  return servers;
}

/// Resolve the ICE servers for a new peer connection: [fetchTurn] (when
/// given) is awaited for at most [timeout]; any failure or a late answer
/// means STUN only. Never throws, so a missing TURN credential can never cost
/// the user the stream. [onFallback] hears why TURN was left out.
Future<List<Map<String, dynamic>>> resolveIceServers(
  Future<MMTurnCredentials?> Function()? fetchTurn, {
  Duration timeout = turnCredentialsTimeout,
  void Function(Object reason)? onFallback,
}) async {
  if (fetchTurn == null) return buildIceServers(null);
  try {
    final turn = await fetchTurn().timeout(timeout);
    return buildIceServers(turn);
  } catch (e) {
    onFallback?.call(e);
    return buildIceServers(null);
  }
}
