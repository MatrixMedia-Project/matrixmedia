import { describe, it, expect, vi, afterEach, beforeEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/react';

vi.mock('../../api/CreatorApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../api/CreatorApiClient')>();
  return { ...actual, getIngestRecording: vi.fn(), putIngestRecording: vi.fn() };
});

import * as api from '../../api/CreatorApiClient';
import { CreatorApiError } from '../../api/CreatorApiClient';
import { INGEST_RECORDING_COPY, IngestRecordingCard } from './IngestRecordingCard';

const m = vi.mocked(api);

beforeEach(() => vi.resetAllMocks());
afterEach(cleanup);

const toggle = () => screen.getByRole('switch') as HTMLInputElement;

describe('IngestRecordingCard', () => {
  it('is off until the creator turns it on, and saves that at once', async () => {
    m.getIngestRecording.mockResolvedValue({ enabled: false, problem: null });
    m.putIngestRecording.mockResolvedValue({ enabled: true, problem: null });
    render(<IngestRecordingCard />);
    await waitFor(() => expect(toggle().checked).toBe(false));
    fireEvent.click(toggle());
    await waitFor(() => expect(screen.getByText(/next broadcast will be recorded/)).toBeTruthy());
    expect(m.putIngestRecording).toHaveBeenCalledWith(true);
    expect(toggle().checked).toBe(true);
  });

  it.each([
    ['b_frames', /Set B-frames to 0/],
    ['balance_too_low', /balance was too low/],
    ['a reason from a later server', /could not start the recording/],
  ])('says why the last broadcast was not recorded: %s', async (code, text) => {
    m.getIngestRecording.mockResolvedValue({ enabled: true, problem: { code, at: '2026-12-29T18:00:00Z' } });
    render(<IngestRecordingCard />);
    await waitFor(() => expect(screen.getByText(text)).toBeTruthy());
    expect(screen.getByText(text).textContent).toContain('was not recorded');
  });

  it('flips back and says so when the save fails', async () => {
    m.getIngestRecording.mockResolvedValue({ enabled: true, problem: null });
    m.putIngestRecording.mockRejectedValue(new CreatorApiError(500, 'Internal server error', 'MM_INTERNAL'));
    render(<IngestRecordingCard />);
    await waitFor(() => expect(toggle().checked).toBe(true));
    fireEvent.click(toggle());
    await waitFor(() => expect(screen.getByRole('alert').textContent).toBe(INGEST_RECORDING_COPY.saveFailed));
    expect(toggle().checked).toBe(true);
  });

  it('says that an older server has no such setting', async () => {
    m.getIngestRecording.mockRejectedValue(new CreatorApiError(404, 'HTTP 404', 'HTTP_404'));
    render(<IngestRecordingCard />);
    await waitFor(() => expect(screen.getByText(INGEST_RECORDING_COPY.unavailable)).toBeTruthy());
    expect(screen.queryByRole('switch')).toBeNull();
  });

  it('offers retry after a failed load', async () => {
    m.getIngestRecording
      .mockRejectedValueOnce(new TypeError('Failed to fetch'))
      .mockResolvedValueOnce({ enabled: true, problem: null });
    render(<IngestRecordingCard />);
    await waitFor(() => expect(screen.getByRole('alert').textContent).toBe(INGEST_RECORDING_COPY.loadFailed));
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    await waitFor(() => expect(toggle().checked).toBe(true));
  });
});
