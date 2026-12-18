import { afterAll, afterEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';

const originalEvent = { ...await import('@tauri-apps/api/event') };
afterAll(() => { mock.module('@tauri-apps/api/event', () => originalEvent); });

let listener: ((event: { payload: unknown }) => void) | undefined;
let unlistened = 0;
mock.module('@tauri-apps/api/event', () => ({
  listen: async (name: string, handler: typeof listener) => {
    if (name === 'diarization-progress') listener = handler;
    return () => { unlistened++; listener = undefined; };
  },
}));

const { useDiarizationRefresh } = await import('../../src/hooks/meeting-details/useDiarizationRefresh');

let renderer: ReactTestRenderer | undefined;
afterEach(async () => {
  if (renderer) await act(async () => renderer!.unmount());
  renderer = undefined;
});

function Probe({ meetingId, refetch }: { meetingId: string; refetch: () => void }) {
  useDiarizationRefresh(meetingId, refetch);
  return null;
}

const send = (payload: object) => act(async () => {
  listener?.({ payload: { progress: 1, speakers: null, error: null, ...payload } });
});

test('reloads the transcript when its meeting gets speakers', async () => {
  const refetch = mock(() => {});
  await act(async () => { renderer = create(<Probe meetingId="m1" refetch={refetch} />); });

  await send({ meeting_id: 'm1', stage: 'running', progress: 0.5 });
  await send({ meeting_id: 'm2', stage: 'done', speakers: 2 });
  await send({ meeting_id: 'm1', stage: 'done', speakers: 0 });
  await send({ meeting_id: 'm1', stage: 'error', error: 'x' });
  expect(refetch).toHaveBeenCalledTimes(0);

  await send({ meeting_id: 'm1', stage: 'done', speakers: 2 });
  expect(refetch).toHaveBeenCalledTimes(1);

  await act(async () => renderer!.unmount());
  renderer = undefined;
  expect(unlistened).toBe(1);
});
