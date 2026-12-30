import { describe, it, expect, vi } from "vitest";
import { MMClient } from "../MMClient";
import { MMError } from "../types";

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

describe("MMClient", () => {
  // A realistic StreamResponse wire row (snake_case, numeric room_id).
  const streamRow = (over: Record<string, unknown> = {}) => ({
    id: "s1",
    room_id: 42,
    host_user_id: "@h:hs",
    media_type: "video",
    title: "Live now",
    status: "active",
    participant_count: 3,
    started_at: "2026-06-07T00:00:00Z",
    ended_at: null,
    state_event_id: "$evt",
    min_tier_level: null,
    ...over,
  });

  it("listRoomStreams hits the prefixed path with auth", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValue(jsonResponse({ streams: [streamRow()] }));
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: async () => "tok",
      fetch: fetchMock,
    });
    const out = await c.listRoomStreams("!r:hs");
    expect(out[0].id).toBe("s1");
    expect(out[0].roomId).toBe("42");
    expect(out[0].isLive).toBe(true);
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toContain("/_mm/client/v1/rooms/");
    expect(init.headers.Authorization).toBe("Bearer tok");
  });

  it("getStream maps id, stringified room_id, and optional fields", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse(
        streamRow({ id: "s7", room_id: 99, status: "ended", ended_at: "2026-06-07T01:00:00Z" }),
      ),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    const out = await c.getStream("s7");
    expect(out.id).toBe("s7");
    expect(out.roomId).toBe("99");
    expect(out.isLive).toBe(false);
    expect(out.endedAt).toBe("2026-06-07T01:00:00Z");
    expect(out.stateEventId).toBe("$evt");
  });

  it("updateStreamInfo sends PATCH with only the given keys and null for clears", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse(
        streamRow({ title: "New", category_id: null, tags: ["a"], language: null }),
      ),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    const out = await c.updateStreamInfo("s1", {
      title: "New",
      category_id: null,
      tags: ["a"],
    });
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe("https://x/_mm/client/v1/streams/s1");
    expect(init.method).toBe("PATCH");
    expect(JSON.parse(init.body)).toEqual({
      title: "New",
      category_id: null,
      tags: ["a"],
    });
    expect(out.title).toBe("New");
    expect(out.tags).toEqual(["a"]);
    expect(out.categoryId).toBeUndefined();
  });

  it("updateStreamInfo hands a 429 to the caller at once instead of retrying", async () => {
    // Every edit counts against the stream's limit: a retry would only spend
    // another one, so the caller gets MM_RATE_LIMITED (and the hint) at once.
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        jsonResponse(
          {
            error: "MM_RATE_LIMITED",
            message: "too many changes to this stream; try again in a minute",
            retry_after_ms: 1,
          },
          429,
        ),
      )
      .mockResolvedValue(jsonResponse(streamRow({ title: "New" })));
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
      retryBaseMs: 0,
    });
    await expect(c.updateStreamInfo("s1", { title: "New" })).rejects.toMatchObject({
      status: 429,
      code: "rate_limited",
      serverCode: "MM_RATE_LIMITED",
      retryAfterMs: 1,
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("maps an empty state_event_id to undefined", async () => {
    // create/resume answer "" when the marker write failed; the row can carry it too.
    const fetchMock = vi
      .fn()
      .mockImplementation(async () => jsonResponse(streamRow({ state_event_id: "" })));
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    expect((await c.getStream("s1")).stateEventId).toBeUndefined();
    expect((await c.updateStreamInfo("s1", { title: "T" })).stateEventId).toBeUndefined();
  });

  it("listRoomStreams URL-encodes the room id in the path", async () => {
    const fetchMock = vi.fn().mockResolvedValue(jsonResponse({ streams: [] }));
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    await c.listRoomStreams("!room:hs.example");
    const [url] = fetchMock.mock.calls[0];
    expect(url).toContain(encodeURIComponent("!room:hs.example"));
    // The raw, un-encoded id must NOT appear verbatim in the path.
    expect(url).not.toContain("/rooms/!room:hs.example/");
  });

  it("listRoomStreams accepts a bare array body too", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValue(jsonResponse([streamRow({ id: "s9", room_id: 9 })]));
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    const out = await c.listRoomStreams("!r:hs");
    expect(out[0].id).toBe("s9");
    expect(out[0].roomId).toBe("9");
  });

  it("resumeStream issues POST .../streams/{id}/resume and maps CreateStreamResponse", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        stream_id: "s1",
        sfu_url: "wss://sfu",
        sfu_token: "jwt",
        state_event_id: "$evt",
      }),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    const out = await c.resumeStream("s1");
    expect(out.streamId).toBe("s1");
    expect(out.sfuUrl).toBe("wss://sfu");
    expect(out.sfuToken).toBe("jwt");
    expect(out.stateEventId).toBe("$evt");
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe("https://x/_mm/client/v1/streams/s1/resume");
    expect(init.method).toBe("POST");
    expect(init.headers.Authorization).toBe("Bearer tok");
  });

  it("throws MMError with .code from body and .status on non-2xx", async () => {
    // The envelope exactly as mm-core sends it: an MM_* code and HTTP 410. An
    // earlier version of this test mocked `{ error: "stream_ended" }` — a shape no
    // server produces — so it passed while every real error mapped to "unknown".
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({ error: "MM_STREAM_ENDED", message: "stream has ended" }, 410),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    await expect(c.resumeStream("s1")).rejects.toMatchObject({
      code: "stream_ended",
      serverCode: "MM_STREAM_ENDED",
      status: 410,
      message: "stream has ended",
    });
    await expect(c.resumeStream("s1")).rejects.toBeInstanceOf(MMError);
  });

  it("maps unknown error codes to 'unknown'", async () => {
    // Unrecognised code AND a status that says nothing specific.
    const fetchMock = vi
      .fn()
      .mockResolvedValue(jsonResponse({ error: "some_weird_thing" }, 500));
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    await expect(c.getStream("s1")).rejects.toMatchObject({
      code: "unknown",
      status: 500,
    });
  });

  it("createStream POSTs /streams with snake_case body and maps response", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        stream_id: "s2",
        sfu_url: "wss://sfu",
        sfu_token: "jwt",
        state_event_id: "$evt",
      }),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    const out = await c.createStream("!r:hs", { title: "t", mediaType: "audio" });
    expect(out.streamId).toBe("s2");
    expect(out.sfuToken).toBe("jwt");
    expect(out.stateEventId).toBe("$evt");
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe("https://x/_mm/client/v1/streams");
    expect(init.method).toBe("POST");
    const body = JSON.parse(init.body);
    expect(body.room_id).toBe("!r:hs");
    expect(body.media_type).toBe("audio");
    expect(init.headers["Content-Type"]).toBe("application/json");
  });

  it("createStream maps e2ee and switch credentials when present", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        stream_id: "s3",
        sfu_url: "wss://sfu",
        sfu_token: "jwt",
        state_event_id: "$evt",
        e2ee: {
          enabled: true,
          algorithm: "aes-gcm",
          key_id: "k1",
          key_generation: 2,
          key_b64: "AAAA",
        },
        switch_url: "https://switch",
        switch_source_id: "src1",
        switch_publisher_token: "ptok",
      }),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    const out = await c.createStream("!r:hs");
    expect(out.e2ee?.keyB64).toBe("AAAA");
    expect(out.e2ee?.keyGeneration).toBe(2);
    expect(out.switchUrl).toBe("https://switch");
    expect(out.switchSourceId).toBe("src1");
    expect(out.switchPublisherToken).toBe("ptok");
  });

  it("exchangeOpenIdToken posts /auth/token without requiring a prior token", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        mm_token: "mm",
        refresh_token: "rt",
        user_id: "@u:hs",
        expires_in: 3600,
      }),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "",
      fetch: fetchMock,
    });
    const out = await c.exchangeOpenIdToken({
      access_token: "a",
      token_type: "Bearer",
      matrix_server_name: "hs",
      expires_in: 60,
    });
    expect(out.mmToken).toBe("mm");
    const [url] = fetchMock.mock.calls[0];
    expect(url).toBe("https://x/_mm/client/v1/auth/token");
  });

  it("joinStream POSTs and maps sfu fields", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        sfu_url: "wss://sfu",
        sfu_token: "jwt",
        participant_id: "p1",
      }),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    const out = await c.joinStream("s1");
    expect(out.sfuUrl).toBe("wss://sfu");
    expect(out.participantId).toBe("p1");
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe("https://x/_mm/client/v1/streams/s1/join");
    expect(init.method).toBe("POST");
  });

  it("joinStream maps the mm-switch fields when the server returns them", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        sfu_url: "wss://sfu",
        sfu_token: "jwt",
        participant_id: "p1",
        switch_url: "https://hs/_mm/switch",
        switch_source_id: "stream-s1",
        switch_viewer_id: "viewer-s1--u-hs",
        switch_viewer_token: "hmac-token",
      }),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    const out = await c.joinStream("s1");
    expect(out.switchUrl).toBe("https://hs/_mm/switch");
    expect(out.switchSourceId).toBe("stream-s1");
    expect(out.switchViewerId).toBe("viewer-s1--u-hs");
    expect(out.switchViewerToken).toBe("hmac-token");
    // LiveKit credentials still mapped alongside.
    expect(out.sfuUrl).toBe("wss://sfu");
    expect(out.sfuToken).toBe("jwt");
  });

  it("publicJoinStream POSTs grant_id to public-join and maps sfu fields", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        sfu_url: "wss://sfu",
        sfu_token: "jwt",
        participant_id: "p1",
        switch_url: "https://hs/_mm/switch",
        switch_source_id: "stream-s1",
        switch_viewer_id: "viewer-s1--guest",
        switch_viewer_token: "hmac-token",
      }),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      // No session token: the grant id is the credential.
      getToken: () => "",
      fetch: fetchMock,
    });
    const out = await c.publicJoinStream("s1", "grant-abc");
    expect(out.sfuUrl).toBe("wss://sfu");
    expect(out.participantId).toBe("p1");
    expect(out.switchUrl).toBe("https://hs/_mm/switch");
    expect(out.switchViewerId).toBe("viewer-s1--guest");
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe("https://x/_mm/client/v1/streams/s1/public-join");
    expect(init.method).toBe("POST");
    expect(JSON.parse(init.body)).toEqual({ grant_id: "grant-abc" });
    expect(init.headers.Authorization).toBeUndefined();
  });

  it("publicLeaveStream POSTs the viewer token and outlives the page", async () => {
    const fetchMock = vi.fn().mockResolvedValue(jsonResponse({ ok: true }));
    const c = new MMClient({ baseUrl: "https://x", getToken: () => "", fetch: fetchMock });
    await c.publicLeaveStream("s1", "hmac-token");
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe("https://x/_mm/client/v1/streams/s1/public-leave");
    expect(init.method).toBe("POST");
    expect(JSON.parse(init.body)).toEqual({ viewer_token: "hmac-token" });
    expect(init.keepalive).toBe(true);
  });

  it("publicLeaveStream of a closing page hands the request to the browser at once", async () => {
    const fetchMock = vi.fn().mockImplementation(async () => jsonResponse({ ok: true }));
    const beacon = vi.fn().mockReturnValue(true);
    vi.stubGlobal("navigator", { sendBeacon: beacon });
    vi.stubGlobal("location", new URL("https://x/watch/s1"));
    try {
      const c = new MMClient({ baseUrl: "https://x", getToken: () => "", fetch: fetchMock });
      // Not awaited: a closing page does not come back to a promise.
      void c.publicLeaveStream("s1", "hmac-token", { closing: true });
      expect(beacon).toHaveBeenCalledTimes(1);
      const [url, body] = beacon.mock.calls[0];
      expect(url).toBe("https://x/_mm/client/v1/streams/s1/public-leave");
      expect(body.type).toBe("application/json");
      expect(JSON.parse(await body.text())).toEqual({ viewer_token: "hmac-token" });
      expect(fetchMock).not.toHaveBeenCalled();

      // Refused by the browser, or a server on another origin: the request that needs an answer.
      beacon.mockReturnValue(false);
      await c.publicLeaveStream("s1", "hmac-token", { closing: true });
      expect(fetchMock).toHaveBeenCalledTimes(1);
      beacon.mockClear();
      const other = new MMClient({ baseUrl: "https://y", getToken: () => "", fetch: fetchMock });
      await other.publicLeaveStream("s1", "hmac-token", { closing: true });
      expect(beacon).not.toHaveBeenCalled();
      expect(fetchMock).toHaveBeenCalledTimes(2);
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("publicJoinStream sends access_token when a paywall token is given", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        sfu_url: "wss://sfu",
        sfu_token: "jwt",
        participant_id: "p1",
      }),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "",
      fetch: fetchMock,
    });
    await c.publicJoinStream("s1", "grant-abc", "tok-123");
    const [, init] = fetchMock.mock.calls[0];
    expect(JSON.parse(init.body)).toEqual({
      grant_id: "grant-abc",
      access_token: "tok-123",
    });
  });

  it("publicViewStream POSTs grant_id to public-view and maps an ended stream", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse(
        streamRow({ id: "s7", room_id: 99, status: "ended", ended_at: "2026-06-07T01:00:00Z" }),
      ),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "",
      fetch: fetchMock,
    });
    const out = await c.publicViewStream("s7", "grant-abc");
    expect(out.id).toBe("s7");
    expect(out.roomId).toBe("99");
    expect(out.isLive).toBe(false);
    expect(out.endedAt).toBe("2026-06-07T01:00:00Z");
    expect(out.stateEventId).toBe("$evt");
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe("https://x/_mm/client/v1/streams/s7/public-view");
    expect(init.method).toBe("POST");
    expect(JSON.parse(init.body)).toEqual({ grant_id: "grant-abc" });
  });

  it("publicViewStream surfaces a dead grant as a 404 MMError", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({ error: "MM_NOT_FOUND", message: "stream not found" }, 404),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "",
      fetch: fetchMock,
    });
    await expect(c.publicViewStream("s1", "dead-grant")).rejects.toMatchObject({
      status: 404,
    });
    await expect(c.publicViewStream("s1", "dead-grant")).rejects.toBeInstanceOf(MMError);
  });

  it("joinStream leaves switch fields undefined when absent (LiveKit fallback)", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        sfu_url: "wss://sfu",
        sfu_token: "jwt",
        participant_id: "p1",
      }),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    const out = await c.joinStream("s1");
    expect(out.switchUrl).toBeUndefined();
    expect(out.switchSourceId).toBeUndefined();
    expect(out.switchViewerId).toBeUndefined();
    expect(out.switchViewerToken).toBeUndefined();
    // The LiveKit path is untouched.
    expect(out.sfuUrl).toBe("wss://sfu");
    expect(out.sfuToken).toBe("jwt");
    expect(out.participantId).toBe("p1");
  });

  it("listRoomRecordings maps snake_case recording rows", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        recordings: [
          {
            id: "rec1",
            stream_id: "s1",
            host_user_id: "@h:hs",
            media_type: "video",
            title: "Last show",
            status: "ready",
            duration_ms: 1000,
            size_bytes: 2048,
            playback_url: "https://cdn/rec1.mp4",
            mxc_url: "mxc://hs/abc",
            thumbnail_url: "https://cdn/rec1.jpg",
            created_at: "2026-06-07T00:00:00Z",
            min_tier_level: null,
          },
        ],
        has_more: false,
      }),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    const out = await c.listRoomRecordings("!r:hs");
    expect(out[0].id).toBe("rec1");
    expect(out[0].streamId).toBe("s1");
    expect(out[0].durationMs).toBe(1000);
    expect(out[0].playbackUrl).toBe("https://cdn/rec1.mp4");
    expect(out[0].thumbnailUrl).toBe("https://cdn/rec1.jpg");
  });

  it("listCreatorTiers maps tiers", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        tiers: [
          {
            id: "t1",
            creator_user_id: "@creator:hs",
            room_id: null,
            name: "Gold",
            description: "Top tier",
            tier_level: 2,
            price_cents: 500,
            currency: "usd",
            stripe_price_id: "price_123",
            perks: ["ad_free", "vod"],
            permissions: {
              can_read: true,
              can_send: true,
              can_react: true,
              can_comment: true,
              can_watch_recordings: true,
              can_join_live: true,
              can_tip: true,
              can_manage_room: false,
            },
            active: true,
            created_at: "2026-06-07T00:00:00Z",
          },
        ],
      }),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    const out = await c.listCreatorTiers("@creator:hs");
    expect(out[0].id).toBe("t1");
    expect(out[0].name).toBe("Gold");
    expect(out[0].tierLevel).toBe(2);
    expect(out[0].priceCents).toBe(500);
    expect(out[0].perks).toEqual(["ad_free", "vod"]);
    expect(out[0].permissions.can_join_live).toBe(true);
    const [url] = fetchMock.mock.calls[0];
    expect(url).toContain(
      `/creators/${encodeURIComponent("@creator:hs")}/tiers`,
    );
  });

  it("donate POSTs to /donations with stream_id in the body and maps result", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({ donation_id: "d1", checkout_url: "https://pay" }),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    const out = await c.donate("s1", { amountCents: 500, message: "hi" });
    expect(out.donationId).toBe("d1");
    expect(out.checkoutUrl).toBe("https://pay");
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe("https://x/_mm/client/v1/donations");
    const body = JSON.parse(init.body);
    expect(body.stream_id).toBe("s1");
    expect(body.amount_cents).toBe(500);
  });

  it.each([
    ["https://advertiser/offer?a=1", "https://advertiser/offer?a=1"],
    ["http://advertiser", null],
    ["javascript:void(0)", null],
    [" JavaScript:void(0)", null],
    ["java\nscript:void(0)", null],
    ["data:text/html,hi", null],
    ["/offer", null],
    ["", null],
    [null, null],
  ])("adDecision passes on only an https link: %j", async (link, expected) => {
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: vi.fn().mockResolvedValue(
        jsonResponse({
          type: "serve_ad",
          ad: { ad_id: "ad1", title: "Ad", media_url: "https://c/ad.mp4", click_through_url: link },
        }),
      ),
    });
    const out = await c.adDecision("s1", "pre_roll");
    if (out.type !== "serve_ad") throw new Error("expected serve_ad");
    expect(out.ad.clickThroughUrl).toBe(expected);
  });

  it("adDecision maps a serve_ad tagged-union response", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        type: "serve_ad",
        ad: {
          ad_id: "ad1",
          title: "Buy stuff",
          media_url: "https://c/ad.mp4",
          duration_secs: 15,
          click_through_url: "https://advertiser",
          owner_type: "platform",
        },
        impression_token: "imp",
        challenge: "ch",
        viewer_secret: "vs",
        slot: "pre_roll",
        enforcement: "sfu",
        skip_after_secs: 5,
      }),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    const out = await c.adDecision("s1", "pre_roll");
    expect(out.type).toBe("serve_ad");
    if (out.type !== "serve_ad") throw new Error("expected serve_ad");
    expect(out.ad.id).toBe("ad1");
    expect(out.ad.mediaUrl).toBe("https://c/ad.mp4");
    expect(out.ad.durationSecs).toBe(15);
    expect(out.ad.clickThroughUrl).toBe("https://advertiser");
    expect(out.impressionToken).toBe("imp");
    expect(out.skipAfterSecs).toBe(5);
    const [url] = fetchMock.mock.calls[0];
    expect(url).toContain("/streams/s1/ad-decision?slot=pre_roll");
  });

  it("adDecision maps a no_ad tagged-union response", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({ type: "no_ad", reason: "creator_opt_out" }),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
    });
    const out = await c.adDecision("s1");
    expect(out.type).toBe("no_ad");
    if (out.type !== "no_ad") throw new Error("expected no_ad");
    expect(out.reason).toBe("creator_opt_out");
  });

  it("default fetch falls back to global fetch", async () => {
    const globalSpy = vi
      .spyOn(globalThis, "fetch")
      .mockResolvedValue(jsonResponse({ streams: [] }));
    const c = new MMClient({ baseUrl: "https://x", getToken: () => "tok" });
    await c.listRoomStreams("!r:hs");
    expect(globalSpy).toHaveBeenCalled();
    globalSpy.mockRestore();
  });
});

describe("MMClient timeout + retry", () => {
  const okStream = () => ({
    id: "s1",
    room_id: 1,
    host_user_id: "@h:hs",
    media_type: "video",
    title: "t",
    status: "active",
    participant_count: 0,
    started_at: "2026-06-07T00:00:00Z",
    ended_at: null,
    state_event_id: "$e",
    min_tier_level: null,
  });

  it("retries an idempotent GET on 503 and then succeeds", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse({ error: "unknown" }, 503))
      .mockResolvedValueOnce(jsonResponse(okStream(), 200));
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
      retryBaseMs: 0,
    });
    const out = await c.getStream("s1");
    expect(out.id).toBe("s1");
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("does NOT retry a POST on 503 (no duplicate side effect)", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValue(jsonResponse({ error: "unknown" }, 503));
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
      retryBaseMs: 0,
    });
    await expect(c.createStream("!r:hs")).rejects.toMatchObject({
      status: 503,
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("does NOT retry a GET on plain 500", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValue(jsonResponse({ error: "boom" }, 500));
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
      retryBaseMs: 0,
    });
    await expect(c.getStream("s1")).rejects.toMatchObject({ status: 500 });
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("honors the server retry_after_ms on 429 instead of local backoff", async () => {
    // A huge retryBaseMs would make backoff ~unbounded; if the client honors
    // the 5ms server hint the test resolves fast, otherwise it exceeds the
    // per-test timeout.
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        jsonResponse({ error: "MM_RATE_LIMITED", retry_after_ms: 5 }, 429),
      )
      .mockResolvedValueOnce(jsonResponse(okStream(), 200));
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
      retryBaseMs: 100000,
      maxRetries: 1,
      timeoutMs: 0,
    });
    const out = await c.getStream("s1");
    expect(out.id).toBe("s1");
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("retries a 429 on a non-idempotent POST too (server rejected pre-action)", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        jsonResponse({ error: "MM_RATE_LIMITED", retry_after_ms: 1 }, 429),
      )
      .mockResolvedValueOnce(
        jsonResponse({ donation_id: "d1", checkout_url: "https://pay" }, 200),
      );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
      retryBaseMs: 0,
    });
    const out = await c.donate("s1", { amountCents: 100 });
    expect(out.donationId).toBe("d1");
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("aborts a hung request at the timeout with code 'timeout'", async () => {
    // Signal-aware mock: never resolves, rejects only when the client aborts.
    const fetchMock = vi.fn(
      (_url: string, init: RequestInit) =>
        new Promise<Response>((_resolve, reject) => {
          init.signal?.addEventListener("abort", () =>
            reject(new DOMException("Aborted", "AbortError")),
          );
        }),
    );
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock as unknown as typeof fetch,
      timeoutMs: 20,
      maxRetries: 0,
    });
    await expect(c.getStream("s1")).rejects.toMatchObject({ code: "timeout" });
  });

  it("does not retry when maxRetries is 0", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValue(jsonResponse({ error: "unknown" }, 503));
    const c = new MMClient({
      baseUrl: "https://x",
      getToken: () => "tok",
      fetch: fetchMock,
      maxRetries: 0,
      retryBaseMs: 0,
    });
    await expect(c.getStream("s1")).rejects.toMatchObject({ status: 503 });
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });
});

// ---------------------------------------------------------------------------
// Server-parity gaps: endpoints mm-core exposes that the client lacked.
// Wire shapes below are transcribed from crates/mm-api/src/client.rs.
// ---------------------------------------------------------------------------

describe("MMClient server-parity endpoints", () => {
  const client = (fetchMock: unknown) =>
    new MMClient({
      baseUrl: "https://x",
      getToken: async () => "tok",
      fetch: fetchMock as typeof fetch,
      maxRetries: 0,
      retryBaseMs: 0,
    });

  it("listActiveMine reads the active_streams envelope, not streams", async () => {
    // ActiveStreamsResponse { active_streams: Vec<ActiveStreamEntry> }
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        active_streams: [
          {
            stream_id: "s9",
            room_id: "!r:hs",
            title: "Live",
            host_user_id: "@h:hs",
            participant_count: 4,
            started_at: "2026-08-14T00:00:00Z",
          },
        ],
      }),
    );
    const out = await client(fetchMock).listActiveMine();
    expect(out).toHaveLength(1);
    expect(out[0].id).toBe("s9");
    expect(out[0].roomId).toBe("!r:hs");
    expect(out[0].hostUserId).toBe("@h:hs");
    expect(out[0].participantCount).toBe(4);
    expect(out[0].startedAt).toBe("2026-08-14T00:00:00Z");
    expect(out[0].title).toBe("Live");
    expect(fetchMock.mock.calls[0][0]).toContain(
      "/_mm/client/v1/streams/active-mine",
    );
  });

  it("getTurnCredentials maps ttl_secs and returns ICE material", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        urls: ["turn:t.example:3478"],
        username: "1760000000:abc",
        credential: "c2ln",
        ttl_secs: 3600,
      }),
    );
    const out = await client(fetchMock).getTurnCredentials();
    expect(out.urls).toEqual(["turn:t.example:3478"]);
    expect(out.username).toBe("1760000000:abc");
    expect(out.credential).toBe("c2ln");
    expect(out.ttlSecs).toBe(3600);
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toMatch(/\/_mm\/client\/v1\/turn-credentials$/);
    expect(init.method).toBe("GET");
  });

  it("getTurnCredentials ties the credential to a stream when given one", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({ urls: [], username: "u", credential: "c", ttl_secs: 60 }),
    );
    await client(fetchMock).getTurnCredentials("s 1/x");
    const [url] = fetchMock.mock.calls[0];
    expect(url).toMatch(/\/_mm\/client\/v1\/turn-credentials\?stream_id=s%201%2Fx$/);
  });

  it("getTurnCredentials surfaces 404 when the server has no TURN secret", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValue(jsonResponse({ error: "not_found" }, 404));
    await expect(client(fetchMock).getTurnCredentials()).rejects.toBeInstanceOf(
      MMError,
    );
  });

  it("listParticipants maps snake_case participant rows", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        participants: [
          {
            id: "p1",
            user_id: "@v:hs",
            role: "viewer",
            joined_at: "2026-08-14T00:01:00Z",
          },
        ],
      }),
    );
    const out = await client(fetchMock).listParticipants("s1");
    expect(out).toHaveLength(1);
    expect(out[0].id).toBe("p1");
    expect(out[0].userId).toBe("@v:hs");
    expect(out[0].role).toBe("viewer");
    expect(out[0].joinedAt).toBe("2026-08-14T00:01:00Z");
    expect(fetchMock.mock.calls[0][0]).toContain(
      "/_mm/client/v1/streams/s1/participants",
    );
  });

  it("startRecording POSTs and maps the egress ids", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        recording_id: "r1",
        egress_id: "EG_1",
        status: "starting",
        segment: 0,
      }),
    );
    const out = await client(fetchMock).startRecording("s1");
    expect(out.recordingId).toBe("r1");
    expect(out.egressId).toBe("EG_1");
    expect(out.status).toBe("starting");
    expect(out.segment).toBe(0);
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toContain("/_mm/client/v1/streams/s1/record");
    expect(init.method).toBe("POST");
  });

  it("stopRecording issues DELETE against the same path", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValue(
        jsonResponse({ ok: true, egress_id: "EG_1", status: "ready" }),
      );
    const out = await client(fetchMock).stopRecording("s1");
    expect(out.ok).toBe(true);
    expect(out.egressId).toBe("EG_1");
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toContain("/_mm/client/v1/streams/s1/record");
    expect(init.method).toBe("DELETE");
  });

  it("rotateStreamKey returns the new E2EE generation", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse({
        stream_id: "s1",
        e2ee: {
          enabled: true,
          algorithm: "A256GCM",
          key_id: "k2",
          key_generation: 2,
          key_b64: "QUJD",
        },
      }),
    );
    const out = await client(fetchMock).rotateStreamKey("s1");
    expect(out.streamId).toBe("s1");
    expect(out.e2ee.keyGeneration).toBe(2);
    expect(out.e2ee.keyId).toBe("k2");
    expect(out.e2ee.keyB64).toBe("QUJD");
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toContain("/_mm/client/v1/streams/s1/rotate-key");
    expect(init.method).toBe("POST");
  });

  it("path segments are URL-encoded", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValue(jsonResponse({ participants: [] }));
    await client(fetchMock).listParticipants("s 1/x");
    expect(fetchMock.mock.calls[0][0]).toContain("s%201%2Fx/participants");
  });

  it("default (uninjected) fetch runs with the global receiver", async () => {
    // Regression: the client stored `globalThis.fetch` unbound and called
    // it as `this.fetchImpl(...)`, so browsers threw
    // "'fetch' called on an object that does not implement interface
    // Window" before any request left the page — breaking public joins
    // (and member joins) in the web viewer. A strict-receiver stub
    // reproduces the browser check.
    const originalFetch = globalThis.fetch;
    let receiver: unknown = undefined;
    globalThis.fetch = function (this: unknown) {
      receiver = this;
      if (this !== globalThis) {
        throw new TypeError(
          "'fetch' called on an object that does not implement interface Window.",
        );
      }
      return Promise.resolve(
        jsonResponse({
          sfu_url: "wss://sfu.example",
          sfu_token: "t",
          participant_id: "guest:g",
        }),
      );
    } as unknown as typeof fetch;
    try {
      const c = new MMClient({
        baseUrl: "https://mm.example",
        getToken: () => "mm-token",
      });
      const out = await c.publicJoinStream("s1", "grant-abc");
      expect(out.sfuToken).toBe("t");
      expect(receiver).toBe(globalThis);
    } finally {
      globalThis.fetch = originalFetch;
    }
  });
});
