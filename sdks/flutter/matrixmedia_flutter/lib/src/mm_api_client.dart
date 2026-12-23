import 'dart:convert';
import 'package:flutter/foundation.dart';
import 'package:http/http.dart' as http;
import 'event_namespaces.dart';
import 'mm_types.dart';
import 'mm_error.dart';
import 'turn_config.dart';

/// HTTP client for the MatrixMedia backend API (/_mm/client/v1/).
class MMApiClient {
  final String baseUrl;
  final http.Client _http;
  String? _mmToken;
  String? _refreshToken;

  /// Value of the `X-MM-Client` header sent on every request, or null to
  /// send none. Build it with [formatMMClientHeader].
  String? clientHeader;

  /// A header value still being resolved (for example while the app reads
  /// its own version). While [clientHeader] is null, requests wait for it,
  /// at most [clientHeaderWait], so the first token exchange can carry the
  /// header; after that the request is sent without it (brief 7.5). One
  /// wait at most: requests made after it ended do not wait again, and a
  /// late answer still sets [clientHeader] for them.
  Future<String?>? pendingClientHeader;

  /// The longest any request waits for [pendingClientHeader].
  final Duration clientHeaderWait;

  /// On web, also send `X-MM-Client` when [baseUrl] is on another origin
  /// than the page. Off by default: a server whose CORS allow-list lacks
  /// the header would make the browser block every request (brief 8.4).
  /// Other platforms always send it.
  bool sendClientHeaderCrossOrigin;

  /// Test hooks for [mmMaySendClientHeader]'s platform inputs.
  @visibleForTesting
  bool? debugIsWeb;
  @visibleForTesting
  Uri? debugPageUri;

  Future<void>? _headerWait;

  /// Called after every successful token exchange or refresh with the
  /// announcement it carried, or null when it carried none.
  void Function(MMEventNamespaceAnnouncement? announcement)? onEventNamespaces;

  MMEventNamespaceAnnouncement? _eventNamespaces;

  /// How long a request may take, its answer included. After that it fails
  /// with [MMException.network]. The server may still carry it out.
  static const requestTimeout = Duration(seconds: 15);

  MMApiClient({
    required this.baseUrl,
    http.Client? httpClient,
    this.clientHeader,
    this.pendingClientHeader,
    this.clientHeaderWait = const Duration(seconds: 2),
    this.sendClientHeaderCrossOrigin = false,
  }) : _http = httpClient ?? http.Client();

  /// The `event_namespaces` block of the latest token exchange or refresh,
  /// or null when that response had none (or no exchange happened yet).
  MMEventNamespaceAnnouncement? get eventNamespaces => _eventNamespaces;

  /// Set the current MM JWT token.
  void setToken(String token, String refreshToken) {
    _mmToken = token;
    _refreshToken = refreshToken;
  }

  /// Clear tokens (logout).
  void clearToken() {
    _mmToken = null;
    _refreshToken = null;
  }

  bool get isAuthenticated => _mmToken != null;

  // -----------------------------------------------------------------------
  // HTTP helpers
  // -----------------------------------------------------------------------

  Map<String, String> _headersFor(Uri uri) => {
    'Content-Type': 'application/json',
    if (_mmToken != null) 'Authorization': 'Bearer $_mmToken',
    if (clientHeader != null &&
        mmMaySendClientHeader(
          uri,
          isWeb: debugIsWeb ?? kIsWeb,
          page: debugPageUri ?? Uri.base,
          crossOriginOptIn: sendClientHeaderCrossOrigin,
        ))
      'X-MM-Client': clientHeader!,
  };

  Future<Map<String, dynamic>> _request(
    String method,
    String path, {
    Map<String, dynamic>? body,
    Map<String, String>? extraHeaders,
    Map<String, String>? queryParameters,
    String apiPrefix = '/_mm/client/v1',
    bool isRetry = false,
  }) async {
    var uri = Uri.parse('$baseUrl$apiPrefix$path');
    if (queryParameters != null && queryParameters.isNotEmpty) {
      uri = uri.replace(
        queryParameters: {...uri.queryParameters, ...queryParameters},
      );
    }
    await _waitForClientHeader();
    final headers = {..._headersFor(uri), ...?extraHeaders};

    final encoded = body != null ? jsonEncode(body) : null;
    final res =
        await switch (method) {
          'GET' => _http.get(uri, headers: headers),
          'POST' => _http.post(uri, headers: headers, body: encoded),
          'PUT' => _http.put(uri, headers: headers, body: encoded),
          'PATCH' => _http.patch(uri, headers: headers, body: encoded),
          'DELETE' => _http.delete(uri, headers: headers),
          _ => throw MMException.network('Unknown method: $method'),
        }.timeout(
          requestTimeout,
          // Not sent again: the server may have done it already.
          onTimeout: () => throw MMException.network(
            'No answer within ${requestTimeout.inSeconds} seconds',
          ),
        );

    final Map<String, dynamic> data;
    if (res.body.isEmpty) {
      data = <String, dynamic>{};
    } else if (res.statusCode < 400) {
      data = jsonDecode(res.body) as Map<String, dynamic>;
    } else {
      // A proxy's plain-text error page must still surface as an
      // MMException carrying the HTTP status.
      Object? decoded;
      try {
        decoded = jsonDecode(res.body);
      } on FormatException {
        decoded = null;
      }
      data = decoded is Map<String, dynamic> ? decoded : <String, dynamic>{};
    }

    if (res.statusCode < 400) return data;

    final ex = MMException.fromApiResponse(res.statusCode, data);

    // Auto-refresh on expired JWT. mm-core returns 403 MM_FORBIDDEN
    // with "invalid token: ExpiredSignature" once the 15-minute
    // session JWT TTL elapses. Refresh once and retry the original
    // call. Skip when:
    //   * we're already in the retry pass (no infinite loop),
    //   * we have no refresh token (login required),
    //   * the failing call IS the refresh / token endpoint itself.
    final canRetry =
        !isRetry &&
        (res.statusCode == 401 || res.statusCode == 403) &&
        _refreshToken != null &&
        path != '/auth/refresh' &&
        path != '/auth/token' &&
        (ex.message.contains('Expired') ||
            ex.message.contains('expired') ||
            ex.code == 'MM_TOKEN_EXPIRED');
    if (canRetry) {
      try {
        await refreshSession();
      } catch (_) {
        // Refresh failed (refresh token also expired, server rotated
        // the signing key, etc.) — surface the original error.
        throw ex;
      }
      return _request(
        method,
        path,
        body: body,
        extraHeaders: extraHeaders,
        queryParameters: queryParameters,
        apiPrefix: apiPrefix,
        isRetry: true,
      );
    }

    throw ex;
  }

  /// Wait, bounded and shared by concurrent requests, for
  /// [pendingClientHeader]. Never throws.
  Future<void> _waitForClientHeader() {
    final pending = pendingClientHeader;
    if (clientHeader != null || pending == null) return Future.value();
    return _headerWait ??= () async {
      // A late answer still fills the header for later requests.
      pending.then((v) {
        if (v != null) clientHeader ??= v;
      }, onError: (_) {}).ignore();
      try {
        final v = await pending.timeout(clientHeaderWait);
        if (v != null) clientHeader ??= v;
      } catch (_) {
        // Timed out or failed: send without the header.
      }
      if (identical(pendingClientHeader, pending)) pendingClientHeader = null;
      _headerWait = null;
    }();
  }

  // -----------------------------------------------------------------------
  // Auth
  // -----------------------------------------------------------------------

  /// Exchange a Matrix OpenID token for an MM JWT.
  Future<MMAuthResult> authenticate(MMOpenIdToken openIdToken) async {
    final data = await _request(
      'POST',
      '/auth/token',
      body: {'openid_token': openIdToken.toJson()},
    );
    final result = MMAuthResult.fromJson(data);
    setToken(result.mmToken, result.refreshToken);
    _recordEventNamespaces(result);
    return result;
  }

  void _recordEventNamespaces(MMAuthResult result) {
    _eventNamespaces = result.eventNamespaces;
    try {
      onEventNamespaces?.call(result.eventNamespaces);
    } catch (_) {
      // The listener's failure must not fail a token exchange that has
      // already succeeded and set the token.
    }
  }

  /// Refresh the MM JWT using the refresh token.
  Future<MMAuthResult> refreshSession() async {
    if (_refreshToken == null) throw MMException.notAuthenticated();
    final data = await _request(
      'POST',
      '/auth/refresh',
      body: {'refresh_token': _refreshToken},
    );
    final result = MMAuthResult.fromJson(data);
    setToken(result.mmToken, result.refreshToken);
    _recordEventNamespaces(result);
    return result;
  }

  // -----------------------------------------------------------------------
  // Streams
  // -----------------------------------------------------------------------

  /// Create a new stream in a Matrix room.
  Future<MMStreamInfo> createStream({
    required String roomId,
    MMMediaType mediaType = MMMediaType.audio,
    String? title,
    bool e2ee = false,
    int? minTier,
    String? categoryId,
    List<String>? tags,
    String? language,
    bool discoverable = true,
  }) async {
    final data = await _request(
      'POST',
      '/streams',
      body: {
        'room_id': roomId,
        'media_type': mediaType.value,
        if (title != null) 'title': title,
        'e2ee': e2ee,
        if (minTier != null) 'min_tier': minTier,
        if (categoryId != null) 'category_id': categoryId,
        'tags': tags ?? const <String>[],
        if (language != null) 'language': language,
        'discoverable': discoverable,
      },
    );
    return MMStreamInfo.fromJson(data);
  }

  /// Get current creator defaults (tier gates + ads_enabled).
  Future<Map<String, dynamic>> getCreatorDefaults() async {
    return _request('GET', '/creator/me/defaults');
  }

  /// Get per-room stream-host permissions.
  /// Returns `{ mode, owner_user_id, allowed_user_ids }`.
  Future<Map<String, dynamic>> getStreamPermissions(String roomId) async {
    return _request(
      'GET',
      '/rooms/${Uri.encodeComponent(roomId)}/stream-permissions',
    );
  }

  /// Update stream-host permissions for a room (owner only).
  Future<Map<String, dynamic>> putStreamPermissions(
    String roomId, {
    required String mode,
    required List<String> allowedUserIds,
  }) async {
    return _request(
      'PUT',
      '/rooms/${Uri.encodeComponent(roomId)}/stream-permissions',
      body: {
        'mode': mode,
        'allowed_user_ids': allowedUserIds,
        'owner_user_id': null,
      },
    );
  }

  /// Claim ownership of a room's stream-host permissions (first-claim wins).
  Future<Map<String, dynamic>> claimRoomOwner(String roomId) async {
    return _request(
      'POST',
      '/rooms/${Uri.encodeComponent(roomId)}/stream-permissions/claim',
    );
  }

  /// Invite the MM appservice bot to a room. The bot auto-joins.
  Future<Map<String, dynamic>> enableMMInRoom(String roomId) async {
    return _request('POST', '/rooms/${Uri.encodeComponent(roomId)}/enable-mm');
  }

  /// Per-room MatrixMedia config (admin opt-out). Returns
  /// `{ mm_enabled: bool, updated_by, updated_at }`. Default is enabled.
  Future<Map<String, dynamic>> getRoomMmConfig(String roomId) async {
    return _request('GET', '/rooms/${Uri.encodeComponent(roomId)}/mm-config');
  }

  /// Toggle MatrixMedia features on/off for a room (admin only).
  /// When false, clients hide MM affordances (Go Live, donate, etc.) for
  /// this room while leaving the rest of MatrixMedia untouched.
  Future<Map<String, dynamic>> putRoomMmConfig(
    String roomId, {
    required bool mmEnabled,
  }) async {
    return _request(
      'PUT',
      '/rooms/${Uri.encodeComponent(roomId)}/mm-config',
      body: {'mm_enabled': mmEnabled},
    );
  }

  /// Update creator defaults. Pass `adsEnabled: false` to opt out of ads.
  Future<Map<String, dynamic>> updateCreatorDefaults({
    int? defaultStreamMinTier,
    int? defaultRecordingMinTier,
    bool? adsEnabled,
  }) async {
    // Server requires the full object; fetch then merge.
    final cur = await getCreatorDefaults();
    return _request(
      'PUT',
      '/creator/me/defaults',
      body: {
        'default_stream_min_tier':
            defaultStreamMinTier ?? cur['default_stream_min_tier'] ?? 0,
        'default_recording_min_tier':
            defaultRecordingMinTier ?? cur['default_recording_min_tier'] ?? 0,
        'ads_enabled': adsEnabled ?? cur['ads_enabled'] ?? true,
      },
    );
  }

  /// Get stream details.
  Future<MMStreamInfo> getStream(String streamId) async {
    final data = await _request('GET', '/streams/$streamId');
    return MMStreamInfo.fromJson(data);
  }

  /// Edit a stream's title, category, tags and language. Only the fields set
  /// on [changes] are sent. Returns the stream as the server now has it.
  Future<MMStreamInfo> updateStreamInfo(
    String streamId,
    MMStreamInfoChanges changes,
  ) async {
    final data = await _request(
      'PATCH',
      '/streams/$streamId',
      body: changes.toJson(),
    );
    return MMStreamInfo.fromJson(data);
  }

  /// Get this broadcast's captions opt-in (`{opt_in, wants_captions}`).
  Future<Map<String, dynamic>> getStreamCaptions(String streamId) async {
    return _request('GET', '/streams/$streamId/captions');
  }

  /// Override this broadcast's captions opt-in (`inherit`, `on`, `off`).
  /// Call after the stream exists; the server answers 410 once it has ended.
  Future<void> setStreamCaptions(String streamId, String optIn) async {
    await _request(
      'PUT',
      '/streams/$streamId/captions',
      body: {'opt_in': optIn},
    );
  }

  /// Get the broadcaster's default captions opt-in (`{default_opt_in}`).
  /// Drives the go-live default; a broadcast can override it per-stream.
  Future<Map<String, dynamic>> getCreatorCaptions() async {
    return _request('GET', '/creator/me/captions');
  }

  /// Join a stream as viewer.
  Future<MMJoinResult> joinStream(String streamId) async {
    final data = await _request(
      'POST',
      '/streams/$streamId/join',
      extraHeaders: {
        'Idempotency-Key': DateTime.now().microsecondsSinceEpoch.toString(),
      },
    );
    return MMJoinResult.fromJson(data);
  }

  /// Leave a stream.
  Future<void> leaveStream(String streamId) async {
    await _request('POST', '/streams/$streamId/leave');
  }

  /// End a stream (host only).
  Future<void> endStream(String streamId) async {
    await _request(
      'POST',
      '/streams/$streamId/end',
      extraHeaders: {
        'Idempotency-Key': DateTime.now().microsecondsSinceEpoch.toString(),
      },
    );
  }

  /// List active streams in a Matrix room.
  Future<List<MMStreamInfo>> listRoomStreams(String roomId) async {
    try {
      final data = await _request(
        'GET',
        '/rooms/${Uri.encodeComponent(roomId)}/streams',
      );
      final list = data['streams'] as List<dynamic>? ?? [];
      return list
          .map((e) => MMStreamInfo.fromJson(e as Map<String, dynamic>))
          .toList();
    } catch (e) {
      if (e is MMException && e.httpStatus == 404) return [];
      rethrow;
    }
  }

  /// List participants in a stream.
  Future<List<MMParticipant>> listParticipants(String streamId) async {
    final data = await _request('GET', '/streams/$streamId/participants');
    final list = data['participants'] as List<dynamic>? ?? [];
    return list
        .map((e) => MMParticipant.fromJson(e as Map<String, dynamic>))
        .toList();
  }

  /// Authenticated viewer count for a stream.
  ///
  /// Uses mm-core's fleet proxy (`/_mm/fleet/v1/...`) with the MM session
  /// token rather than the switch's direct viewer list. The direct endpoint
  /// requires the switch server role (and would otherwise return 401), while
  /// the proxy returns a per-stream count that never exposes viewer ids.
  Future<int> getStreamViewerCount(String streamId) async {
    final data = await _request(
      'GET',
      '/streams/$streamId/api/viewers',
      apiPrefix: '/_mm/fleet/v1',
    );
    final viewers = data['viewers'];
    if (viewers is int) return viewers;
    if (viewers is num) return viewers.toInt();
    throw MMException.network('Invalid viewer count response');
  }

  /// Short-lived credentials for this deployment's own TURN servers
  /// (`GET /turn-credentials`). Needs a signed-in session; the server answers
  /// 404 when it has no TURN configured. [streamId] ties the credential to
  /// that stream, so a server issuing per-call credentials revokes it when the
  /// stream ends. Callers treat any failure as "STUN only" — see
  /// `resolveIceServers`.
  Future<MMTurnCredentials> getTurnCredentials({String? streamId}) async {
    final data = await _request(
      'GET',
      '/turn-credentials',
      queryParameters: streamId == null || streamId.isEmpty
          ? null
          : {'stream_id': streamId},
    );
    return MMTurnCredentials.fromJson(data);
  }

  /// Rotate E2EE key (host only).
  Future<void> rotateKey(String streamId) async {
    await _request('POST', '/streams/$streamId/rotate-key');
  }

  // -----------------------------------------------------------------------
  // Recordings
  // -----------------------------------------------------------------------

  /// List recordings in a room.
  Future<List<MMRecording>> listRoomRecordings(
    String roomId, {
    int limit = 20,
  }) async {
    final data = await _request(
      'GET',
      '/rooms/${Uri.encodeComponent(roomId)}/recordings?limit=$limit',
    );
    final list = data['recordings'] as List<dynamic>? ?? [];
    return list
        .map((e) => MMRecording.fromJson(e as Map<String, dynamic>))
        .toList();
  }

  /// Get recording details.
  Future<MMRecording> getRecording(String recordingId) async {
    final data = await _request('GET', '/recordings/$recordingId');
    return MMRecording.fromJson(data);
  }

  // -----------------------------------------------------------------------
  // Donations
  // -----------------------------------------------------------------------

  /// Send a donation to a stream.
  /// Create a donation. Provider: "stripe" (default, USD cents) or "lightning" (sats).
  Future<Map<String, dynamic>> donate({
    required String streamId,
    required int amountCents,
    String? message,
    String provider = 'stripe',
  }) async {
    return _request(
      'POST',
      '/donations',
      body: {
        'stream_id': streamId,
        'amount_cents': amountCents,
        if (message != null && message.isNotEmpty) 'message': message,
        'payment_provider': provider,
      },
    );
  }

  /// Create a Lightning donation (amount in sats).
  /// Returns bolt11 invoice in checkout_url field; for the LNURL-pay path
  /// the response also carries an `invoice` object with bolt11 + payment_hash.
  Future<Map<String, dynamic>> donateLightning({
    required String streamId,
    required int amountSats,
    String? message,
  }) async {
    return _request(
      'POST',
      '/donations',
      body: {
        'stream_id': streamId,
        'amount_cents': amountSats, // For Lightning, cents field carries sats
        'payment_provider': 'lightning',
        if (message != null && message.isNotEmpty) 'message': message,
      },
    );
  }

  /// Update the authenticated creator's profile (LUD-16 Lightning Address).
  ///
  /// Pass an empty string or null to clear the address. The server validates
  /// LUD-16 format and returns 400 MM_INVALID_LIGHTNING_ADDRESS on bad input.
  Future<Map<String, dynamic>> updateMyCreatorProfile({
    String? lightningAddress,
  }) async {
    return _request(
      'PUT',
      '/creator/profile',
      body: {'lightning_address': lightningAddress},
    );
  }

  /// Read the authenticated user's creator profile, including any
  /// `lightning_address` they have published.
  Future<Map<String, dynamic>> getMyCreatorProfile() async {
    return _request('GET', '/creator/profile');
  }

  /// Submit a Lightning payment proof — the BOLT11 preimage the donor's
  /// wallet returns when settlement completes. Server hashes it
  /// (SHA-256) and compares to the payment_hash extracted from the
  /// BOLT11 at /donations time. On match → donation flips to `succeeded`.
  Future<Map<String, dynamic>> submitLightningProof({
    required String donationId,
    required String preimage,
  }) async {
    return _request(
      'POST',
      '/donations/$donationId/lightning-proof',
      body: {'preimage': preimage.trim()},
    );
  }

  /// Get donation feed for a stream.
  Future<List<Map<String, dynamic>>> getDonationFeed(String streamId) async {
    final data = await _request('GET', '/streams/$streamId/donations');
    return (data['donations'] as List<dynamic>? ?? [])
        .cast<Map<String, dynamic>>();
  }

  // -----------------------------------------------------------------------
  // Subscriptions & Tiers
  // -----------------------------------------------------------------------

  /// List tiers for a creator.
  Future<List<Map<String, dynamic>>> listCreatorTiers(
    String creatorUserId,
  ) async {
    final data = await _request(
      'GET',
      '/creators/${Uri.encodeComponent(creatorUserId)}/tiers',
    );
    return (data['tiers'] as List<dynamic>? ?? []).cast<Map<String, dynamic>>();
  }

  /// Subscribe to a tier.
  Future<Map<String, dynamic>> subscribe(String tierId) async {
    return _request('POST', '/subscriptions', body: {'tier_id': tierId});
  }

  /// Check entitlement for a creator.
  Future<Map<String, dynamic>> checkEntitlement(String creatorUserId) async {
    return _request(
      'GET',
      '/subscriptions/check?creator_user_id=${Uri.encodeComponent(creatorUserId)}',
    );
  }

  /// Create a subscription tier.
  Future<Map<String, dynamic>> createTier({
    required String name,
    required int tierLevel,
    required int priceCents,
    List<String> perks = const [],
  }) async {
    return _request(
      'POST',
      '/creator/tiers',
      body: {
        'name': name,
        'tier_level': tierLevel,
        'price_cents': priceCents,
        'perks': perks,
      },
    );
  }

  /// Onboard as creator.
  Future<Map<String, dynamic>> onboardCreator(String displayName) async {
    return _request(
      'POST',
      '/creator/onboard',
      body: {'display_name': displayName},
    );
  }

  /// Get creator profile.
  Future<Map<String, dynamic>?> getCreatorProfile() async {
    try {
      return await _request('GET', '/creator/profile');
    } catch (e) {
      if (e is MMException && (e.httpStatus == 404 || e.httpStatus == 412))
        return null;
      rethrow;
    }
  }

  // -----------------------------------------------------------------------
  // Discovery
  // -----------------------------------------------------------------------

  /// Get trending streams.
  Future<Map<String, dynamic>> discoverTrending() async {
    return _request('GET', '/discover/trending');
  }

  /// Get categories.
  Future<Map<String, dynamic>> discoverCategories() async {
    return _request('GET', '/discover/categories');
  }

  /// Search streams, recordings, channels, creators and categories.
  /// Returns `{results: [...], next_cursor}`; pass `next_cursor` back as
  /// [cursor]. Empty [q] with `type: 'live'` browses live now; empty [q]
  /// with [category] browses that category. A 429 surfaces as an
  /// [MMException] with `httpStatus == 429` (never retried here).
  Future<Map<String, dynamic>> discoverSearch({
    String q = '',
    String? type,
    String? category,
    int? limit,
    int? cursor,
  }) async {
    return _request(
      'GET',
      '/discover/search',
      queryParameters: {
        'q': q,
        if (type != null) 'type': type,
        if (category != null) 'category': category,
        if (limit != null) 'limit': '$limit',
        if (cursor != null) 'cursor': '$cursor',
      },
    );
  }

  /// Get creators list.
  Future<Map<String, dynamic>> discoverCreators() async {
    return _request('GET', '/discover/creators');
  }

  /// Follow a creator.
  Future<void> followCreator(String creatorUserId) async {
    await _request(
      'POST',
      '/discover/follow/${Uri.encodeComponent(creatorUserId)}',
    );
  }

  /// Get following list.
  Future<Map<String, dynamic>> discoverFollowing() async {
    return _request('GET', '/discover/following');
  }

  /// List user's subscriptions.
  Future<List<Map<String, dynamic>>> listSubscriptions() async {
    final data = await _request('GET', '/subscriptions');
    return (data['subscriptions'] as List<dynamic>? ?? [])
        .cast<Map<String, dynamic>>();
  }

  // -----------------------------------------------------------------------
  // Content Gates
  // -----------------------------------------------------------------------

  /// Create a content gate.
  Future<Map<String, dynamic>> createGate({
    required String contentType,
    required String contentId,
    required int minTierLevel,
    int previewSeconds = 120,
  }) async {
    return _request(
      'POST',
      '/gates',
      body: {
        'content_type': contentType,
        'content_id': contentId,
        'min_tier_level': minTierLevel,
        'preview_seconds': previewSeconds,
      },
    );
  }

  /// Get gate for content.
  Future<Map<String, dynamic>?> getGate(
    String contentType,
    String contentId,
  ) async {
    final data = await _request(
      'GET',
      '/gates/${Uri.encodeComponent(contentType)}/${Uri.encodeComponent(contentId)}',
    );
    if (data['gate'] == null && data['id'] == null) return null;
    return data;
  }

  /// Delete gate.
  Future<void> deleteGate(String contentType, String contentId) async {
    await _request(
      'DELETE',
      '/gates/${Uri.encodeComponent(contentType)}/${Uri.encodeComponent(contentId)}',
    );
  }

  // -----------------------------------------------------------------------
  // Recording
  // -----------------------------------------------------------------------

  /// Start server-side recording of a stream.
  Future<Map<String, dynamic>> startRecording(String streamId) async {
    return _request('POST', '/streams/$streamId/record');
  }

  /// Stop server-side recording of a stream.
  Future<Map<String, dynamic>> stopRecording(String streamId) async {
    return _request('DELETE', '/streams/$streamId/record');
  }

  // -----------------------------------------------------------------------
  // Advertising (Phase 9)
  // -----------------------------------------------------------------------

  /// Get an ad decision for a stream (pre-roll, mid-roll, etc.).
  Future<MMAdDecision> getAdDecision(
    String streamId, {
    String slot = 'pre_roll',
  }) async {
    final data = await _request(
      'GET',
      '/streams/$streamId/ad-decision?slot=$slot',
    );
    return MMAdDecision.fromJson(data);
  }

  /// Submit ad completion proof (HMAC challenge-response).
  Future<void> submitAdComplete(
    String streamId, {
    required String impressionToken,
    required String challengeResponse,
    required int timestamp,
  }) async {
    await _request(
      'POST',
      '/streams/$streamId/ad-complete',
      body: {
        'impression_token': impressionToken,
        'challenge_response': challengeResponse,
        'timestamp': timestamp,
      },
    );
  }

  /// Report an ad event (quartile progress, click, skip, error).
  Future<void> reportAdEvent({
    required String impressionToken,
    required String event,
    int? positionSecs,
  }) async {
    await _request(
      'POST',
      '/ads/events',
      body: {
        'impression_token': impressionToken,
        'event': event,
        if (positionSecs != null) 'position_secs': positionSecs,
      },
    );
  }

  /// Check if the viewer is currently in an ad break.
  Future<bool> getAdStatus(String streamId) async {
    final data = await _request('GET', '/streams/$streamId/ad-status');
    return data['in_ad_break'] == true;
  }

  /// Upload an ad creative.
  Future<MMAdCreative> uploadAd({
    required String title,
    required String placement,
    int durationSecs = 15,
    String? clickThroughUrl,
    List<String> categories = const [],
  }) async {
    final data = await _request(
      'POST',
      '/ads',
      body: {
        'title': title,
        'placement': placement,
        'duration_secs': durationSecs,
        if (clickThroughUrl != null) 'click_through_url': clickThroughUrl,
        'categories': categories,
      },
    );
    return MMAdCreative.fromJson(data);
  }

  /// List my ads.
  Future<List<MMAdCreative>> listMyAds() async {
    final data = await _request('GET', '/ads');
    return (data['ads'] as List<dynamic>? ?? [])
        .map((e) => MMAdCreative.fromJson(e as Map<String, dynamic>))
        .toList();
  }

  /// Delete an ad.
  Future<void> deleteAd(String adId) async {
    await _request('DELETE', '/ads/$adId');
  }

  /// Get ad statistics.
  Future<MMAdStats> getAdStats(String adId) async {
    final data = await _request('GET', '/ads/$adId/stats');
    return MMAdStats.fromJson(data);
  }

  /// Trigger mid-roll ad break (host only).
  Future<void> triggerAdBreak(String streamId) async {
    await _request('POST', '/streams/$streamId/ad-break');
  }

  // -----------------------------------------------------------------------
  // Share links (host only)
  // -----------------------------------------------------------------------

  /// Mint a share grant for a stream (host only). Pass
  /// `linkAccess: 'public'` to flip a members-only stream to public in
  /// the same call — a grant on a members-only stream authorizes no one.
  ///
  /// [shareType] is one of the 4 share-link types: `SHARE_FOR_ALL_FREE`
  /// / `SHARE_FOR_ALL_PAID` admit unlimited viewers, `SINGLE_SHARE_FREE`
  /// / `SINGLE_SHARE_PAID` admit exactly one connection and expire as
  /// soon as it connects. `*_PAID` viewers first settle the stream's
  /// Lightning paywall price; `*_FREE` viewers never pay. Omit it and
  /// the type follows the stream's price (priced: `SHARE_FOR_ALL_PAID`,
  /// unpriced: `SHARE_FOR_ALL_FREE`).
  ///
  /// [paywallPriceSats], when given, is applied as the stream's price
  /// in the same call — the one-call way to mint a `*_PAID` link for
  /// an unpriced stream.
  ///
  /// Returns the decoded response (`grant_id`, `stream_id`,
  /// `expires_at`, `link_access`, `share_type`, `paywall_price_sats`).
  Future<Map<String, dynamic>> createStreamShareGrant(
    String streamId, {
    int? ttlSecs,
    String? linkAccess,
    String? shareType,
    int? paywallPriceSats,
  }) async {
    return _request(
      'POST',
      '/streams/$streamId/share-grants',
      body: {
        if (ttlSecs != null) 'ttl_secs': ttlSecs,
        if (linkAccess != null) 'link_access': linkAccess,
        if (shareType != null) 'share_type': shareType,
        if (paywallPriceSats != null) 'paywall_price_sats': paywallPriceSats,
      },
    );
  }

  /// Revoke a stream share grant (host only). Revoking is idempotent;
  /// already-revoked or unknown grants succeed silently.
  Future<void> revokeStreamShareGrant(String streamId, String grantId) async {
    await _request('DELETE', '/streams/$streamId/share-grants/$grantId');
  }

  /// Anonymous viewer URL for a share grant. Derived from the API
  /// origin: the viewer is served at `/_mm/viewer` on the same host.
  String shareWatchUrl(String streamId, String grantId) {
    final origin = Uri.parse(baseUrl).origin;
    return '$origin/_mm/viewer/watch/${Uri.encodeComponent(streamId)}'
        '?grant=${Uri.encodeComponent(grantId)}';
  }
}
