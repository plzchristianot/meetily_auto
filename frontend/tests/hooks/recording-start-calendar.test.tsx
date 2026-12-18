import React from 'react';
import { afterAll, afterEach, beforeEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';

const paths = [
  '@tauri-apps/api/core',
  '../../src/contexts/TranscriptContext',
  '../../src/components/Sidebar/SidebarProvider',
  '../../src/contexts/ConfigContext',
  '../../src/contexts/RecordingStateContext',
  '../../src/lib/analytics',
  '../../src/lib/recordingNotification',
  'sonner',
];
const originals = await Promise.all(paths.map(async path => [path, { ...await import(path) }] as const));
afterAll(() => { for (const [path, exports] of originals) mock.module(path, () => exports); });

let pending: string | null = null;
let modelReady = true;
let startError: string | null = null;
const cancelled: unknown[] = [];
const started: Array<Record<string, unknown>> = [];
const invoke = mock(async (command: string, args?: Record<string, unknown>): Promise<unknown> => {
  switch (command) {
    case 'calendar_take_pending_start': {
      const title = pending;
      pending = null;
      return title;
    }
    case 'api_get_transcript_config': return { provider: 'parakeet' };
    case 'parakeet_init': return null;
    case 'parakeet_has_available_models': return modelReady;
    case 'parakeet_get_available_models': return [];
    case 'start_recording_with_devices_and_meeting':
      if (startError) throw new Error(startError);
      started.push(args!); return null;
    case 'calendar_cancel_pending_start': cancelled.push(args!.title); return null;
    default: throw new Error(`Unexpected command: ${command}`);
  }
});
mock.module('@tauri-apps/api/core', () => ({ invoke }));
const setMeetingTitle = mock((_: string) => {});
const clearTranscripts = mock(() => {});
mock.module('../../src/contexts/TranscriptContext', () => ({
  useTranscripts: () => ({ clearTranscripts, setMeetingTitle }),
}));
mock.module('../../src/components/Sidebar/SidebarProvider', () => ({
  useSidebar: () => ({ setIsMeetingActive: () => {} }),
}));
mock.module('../../src/contexts/ConfigContext', () => ({ useConfig: () => ({ selectedDevices: null }) }));
mock.module('../../src/contexts/RecordingStateContext', () => ({
  useRecordingState: () => ({ setStatus: () => {} }),
  RecordingStatus: { IDLE: 'idle', STARTING: 'starting', RECORDING: 'recording', ERROR: 'error' },
}));
mock.module('../../src/lib/analytics', () => ({ default: { trackButtonClick: () => {} } }));
mock.module('../../src/lib/recordingNotification', () => ({ showRecordingNotification: async () => {} }));
const notify = () => {};
mock.module('sonner', () => ({ toast: { info: notify, error: notify, success: notify, warning: notify } }));

const { useRecordingStart } = await import('../../src/hooks/useRecordingStart');

let renderer: ReactTestRenderer | undefined;
const setIsRecording = mock((_: boolean) => {});
function Home() {
  useRecordingStart(false, setIsRecording);
  return null;
}
const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
const storage = new Map<string, string>();
beforeEach(() => {
  Object.defineProperty(globalThis, 'window', { configurable: true, value: new EventTarget() });
  Object.defineProperty(globalThis, 'sessionStorage', {
    configurable: true,
    value: { getItem: (k: string) => storage.get(k) ?? null, removeItem: (k: string) => storage.delete(k) },
  });
  started.length = 0;
  pending = null;
  modelReady = true;
  startError = null;
  cancelled.length = 0;
  setMeetingTitle.mockClear();
  clearTranscripts.mockClear();
});
afterEach(async () => {
  if (renderer) await act(async () => renderer!.unmount());
  renderer = undefined;
  if (originalWindow) Object.defineProperty(globalThis, 'window', originalWindow);
  else delete (globalThis as { window?: unknown }).window;
  delete (globalThis as { sessionStorage?: unknown }).sessionStorage;
});

test('a reminder click pending at mount starts with the event title', async () => {
  pending = 'Reunión <sintética> "x"';
  await act(async () => { renderer = create(<Home />); });
  expect(started).toHaveLength(1);
  expect(started[0].meetingName).toBe('Reunión <sintética> "x"');
  expect(setMeetingTitle).toHaveBeenCalledWith('Reunión <sintética> "x"');
  expect(clearTranscripts).toHaveBeenCalled();
});

test('the open home page starts when Rust dispatches calendar-start-requested', async () => {
  await act(async () => { renderer = create(<Home />); });
  expect(started).toHaveLength(0);
  pending = 'Reunión sintética';
  await act(async () => { window.dispatchEvent(new CustomEvent('calendar-start-requested')); });
  expect(started.map(a => a.meetingName)).toEqual(['Reunión sintética']);
  // Nothing pending any more: a second dispatch starts nothing.
  await act(async () => { window.dispatchEvent(new CustomEvent('calendar-start-requested')); });
  expect(started).toHaveLength(1);
});

test('a started reminder recording keeps the armed event', async () => {
  pending = 'Reunión sintética';
  await act(async () => { renderer = create(<Home />); });
  expect(cancelled).toEqual([]);
});

test('a model that is not ready clears the armed calendar start', async () => {
  modelReady = false;
  pending = 'Reunión sintética';
  await act(async () => { renderer = create(<Home />); });
  expect(started).toHaveLength(0);
  expect(cancelled).toEqual(['Reunión sintética']);
});

test('a start error clears the armed calendar start', async () => {
  startError = 'device unavailable';
  Object.defineProperty(globalThis, 'alert', { configurable: true, value: () => {} });
  pending = 'Reunión sintética';
  await act(async () => { renderer = create(<Home />); });
  expect(cancelled).toEqual(['Reunión sintética']);
  delete (globalThis as { alert?: unknown }).alert;
});
