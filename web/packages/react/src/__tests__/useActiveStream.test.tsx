import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, act } from "@testing-library/react";
import type { MMClient, StreamSummary } from "@matrixmedia/client";
import { MMProvider } from "../MMProvider";
import { useActiveStream } from "../hooks/useActiveStream";

const ended: StreamSummary = {
  id: "s1",
  roomId: "!r:hs",
  hostUserId: "@h:hs",
  mediaType: "video",
  status: "ended",
  participantCount: 0,
  startedAt: "2026-01-01T00:00:00Z",
  isLive: false,
};
const live: StreamSummary = {
  ...ended,
  id: "s2",
  status: "active",
  isLive: true,
};

function setHidden(hidden: boolean) {
  Object.defineProperty(document, "hidden", { value: hidden, configurable: true });
  document.dispatchEvent(new Event("visibilitychange"));
}

function Probe() {
  const { stream } = useActiveStream("!r:hs", { pollMs: 5000 });
  return <div>active: {stream ? stream.id : "none"}</div>;
}

describe("useActiveStream polling", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    // No random part in the waits: these tests count them exactly.
    vi.spyOn(Math, "random").mockReturnValue(0);
  });
  afterEach(() => {
    setHidden(false);
    vi.mocked(Math.random).mockRestore();
    vi.useRealTimers();
  });

  const run = (ms: number) =>
    act(async () => {
      await vi.advanceTimersByTimeAsync(ms);
    });
  const renderProbe = (listRoomStreams: () => Promise<StreamSummary[]>) =>
    render(
      <MMProvider client={{ listRoomStreams } as unknown as MMClient}>
        <Probe />
      </MMProvider>,
    );

  it("asks once a minute in a hidden tab, and at once when it is visible again", async () => {
    const listRoomStreams = vi.fn().mockResolvedValue([live]);
    renderProbe(listRoomStreams);
    await run(0);
    setHidden(true);
    await run(59_999);
    expect(listRoomStreams).toHaveBeenCalledTimes(1);
    await run(1);
    expect(listRoomStreams).toHaveBeenCalledTimes(2);
    setHidden(false);
    await run(0);
    expect(listRoomStreams).toHaveBeenCalledTimes(3);
  });

  it("never has two requests at once", async () => {
    const listRoomStreams = vi.fn(() => new Promise<StreamSummary[]>(() => {}));
    renderProbe(listRoomStreams);
    await run(60_000);
    expect(listRoomStreams).toHaveBeenCalledTimes(1);
  });

  it("re-queries after pollMs and surfaces a stream once it goes live", async () => {
    const listRoomStreams = vi
      .fn()
      .mockResolvedValueOnce([ended])
      .mockResolvedValue([ended, live]);
    const client = { listRoomStreams } as unknown as MMClient;

    render(
      <MMProvider client={client}>
        <Probe />
      </MMProvider>,
    );

    // First poll: nothing live.
    await act(async () => {
      await Promise.resolve();
    });
    expect(screen.getByText("active: none")).toBeTruthy();
    expect(listRoomStreams).toHaveBeenCalledTimes(1);

    // Advance one interval -> second poll returns a live stream.
    await act(async () => {
      vi.advanceTimersByTime(5000);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(listRoomStreams).toHaveBeenCalledTimes(2);
    expect(screen.getByText("active: s2")).toBeTruthy();
  });
});
