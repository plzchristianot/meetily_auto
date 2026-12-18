import { afterEach, expect, test } from 'bun:test';
import { StrictMode } from 'react';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
import { useTranscriptStreaming } from '../../src/hooks/useTranscriptStreaming';
import type { TranscriptSegmentData } from '../../src/types';

const segment = (id: string, timestamp: number): TranscriptSegmentData => ({
  id, timestamp, text: `${id} `.repeat(30),
});
let renderer: ReactTestRenderer | undefined;
let shown: Record<string, string> = {};
function View({ segments }: { segments: TranscriptSegmentData[] }) {
  const { getDisplayText } = useTranscriptStreaming(segments, true, true);
  shown = Object.fromEntries(segments.map(s => [s.id, getDisplayText(s)]));
  return null;
}
afterEach(async () => {
  if (renderer) await act(async () => renderer!.unmount());
  renderer = undefined;
});
const finishTyping = () => act(() => new Promise(resolve => setTimeout(resolve, 1500)));

test('the typing line completes when an earlier-starting segment arrives', async () => {
  const later = segment('later', 10);
  await act(async () => { renderer = create(<View segments={[later]} />); });
  expect(shown.later.length).toBeLessThan(later.text.length);
  await act(async () => renderer!.update(<View segments={[segment('earlier', 5), later]} />));
  await finishTyping();
  expect(shown.later).toBe(later.text);
});

test('the typing line completes when effects are mounted twice', async () => {
  const only = segment('only', 1);
  await act(async () => { renderer = create(<StrictMode><View segments={[only]} /></StrictMode>); });
  await finishTyping();
  expect(shown.only).toBe(only.text);
});
