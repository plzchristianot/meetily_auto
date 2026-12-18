import React from 'react';
import { afterAll, afterEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';

const originals = await Promise.all(['framer-motion', '../../src/components/ui/tooltip', '../../src/components/RecordingStatusBar'].map(async path =>
  [path, { ...await import(path) }] as const));
afterAll(() => { for (const [path, exports] of originals) mock.module(path, () => exports); });

const Container = ({ children }: { children?: React.ReactNode }) => <div>{children}</div>;
mock.module('framer-motion', () => ({ motion: { div: Container }, AnimatePresence: Container }));
mock.module('../../src/components/ui/tooltip', () => ({ Tooltip: Container, TooltipTrigger: Container, TooltipContent: Container }));
mock.module('../../src/components/RecordingStatusBar', () => ({ RecordingStatusBar: () => null }));
const { VirtualizedTranscriptView } = await import('../../src/components/VirtualizedTranscriptView');
const { TranscriptView } = await import('../../src/components/TranscriptView');

let renderer: ReactTestRenderer | undefined;
afterEach(async () => {
  if (renderer) await act(async () => renderer!.unmount());
  renderer = undefined;
  Reflect.deleteProperty(globalThis, 'window');
  Reflect.deleteProperty(globalThis, 'localStorage');
});

const stubBrowser = () => {
  Object.defineProperty(globalThis, 'window', { configurable: true, value: { addEventListener() {}, removeEventListener() {} } });
  Object.defineProperty(globalThis, 'localStorage', { configurable: true, value: { getItem: () => null } });
};

const labels = () => renderer!.root
  .findAll(node => node.type === 'span' && node.props['data-speaker'] !== undefined);

const views = {
  VirtualizedTranscriptView: (speaker?: string) =>
    <VirtualizedTranscriptView segments={[{ id: '1', timestamp: 0, text: 'synthetic line', speaker }]} />,
  TranscriptView: (speaker?: string) =>
    <TranscriptView transcripts={[{ id: '1', timestamp: '00:00:00', text: 'synthetic line', speaker }]} />,
};

for (const [name, view] of Object.entries(views)) {
  test(`${name} renders speaker label before the text, with the microphone speaker distinct`, async () => {
    stubBrowser();
    await act(async () => { renderer = create(view('Otros')); });
    expect(labels().length).toBeGreaterThan(0);
    expect(labels()[0].children).toEqual(['Otros']);
    const othersClass = labels()[0].props.className;
    const rendered = JSON.stringify(renderer!.toJSON());
    expect(rendered.indexOf('Otros')).toBeLessThan(rendered.indexOf('synthetic line'));

    await act(async () => renderer!.update(view('Yo')));
    expect(labels()[0].children).toEqual(['Yo']);
    expect(labels()[0].props.className).not.toBe(othersClass);
  });

  test(`${name} renders no label without speaker`, async () => {
    stubBrowser();
    await act(async () => { renderer = create(view(undefined)); });
    expect(labels()).toHaveLength(0);
  });
}
