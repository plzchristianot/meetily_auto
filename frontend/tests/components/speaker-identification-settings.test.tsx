import { afterAll, afterEach, beforeEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';

const paths = ['@tauri-apps/api/core', '@tauri-apps/api/event'];
const originals = await Promise.all(paths.map(async path => [path, { ...await import(path) }] as const));
afterAll(() => { for (const [path, exports] of originals) mock.module(path, () => exports); });

const TOTAL = 36_555_423;
let ready = false;
let downloading = false;
let finishDownload: ((error?: string) => void) | undefined;
let progressListener: ((event: { payload: unknown }) => void) | undefined;
const calls: string[] = [];
mock.module('@tauri-apps/api/core', () => ({
  invoke: async (command: string): Promise<unknown> => {
    calls.push(command);
    switch (command) {
      case 'diarization_models_status': return { ready, downloading, total_bytes: TOTAL };
      case 'download_diarization_models':
        downloading = true;
        return new Promise((resolve, reject) => {
          finishDownload = error => {
            downloading = false;
            if (error) reject(error);
            else { ready = true; resolve(null); }
          };
        });
      default: throw new Error(`Unexpected command: ${command}`);
    }
  },
}));
mock.module('@tauri-apps/api/event', () => ({
  listen: async (name: string, handler: typeof progressListener) => {
    if (name === 'diarization-models-progress') progressListener = handler;
    return () => { progressListener = undefined; };
  },
}));

const { SpeakerIdentificationSettings } = await import('../../src/components/SpeakerIdentificationSettings');

let renderer: ReactTestRenderer | undefined;
const render = () => act(async () => { renderer = create(<SpeakerIdentificationSettings />); });
const text = () => JSON.stringify(renderer!.toJSON());
const button = (label: string) => renderer!.root.findAll(
  n => n.type === 'button' && [n.props.children].flat().includes(label),
)[0];
const progress = (downloaded: number) => act(async () => {
  progressListener?.({ payload: { downloaded, total: TOTAL } });
});

beforeEach(() => {
  ready = false;
  downloading = false;
  finishDownload = undefined;
  progressListener = undefined;
  calls.length = 0;
});
afterEach(async () => {
  if (renderer) await act(async () => renderer!.unmount());
  renderer = undefined;
});

test('offers the download with its size when the models are missing', async () => {
  await render();
  expect(text()).toContain('Identificación de hablantes');
  expect(text()).toContain('37 MB');
  expect(button('Descargar modelos')).toBeDefined();
});

test('downloads with progress and then shows the models as ready', async () => {
  await render();
  await act(async () => { button('Descargar modelos').props.onClick(); });
  expect(calls).toContain('download_diarization_models');
  expect(text()).toContain('Descargando');

  await progress(TOTAL / 2);
  expect(text()).toContain('50 %');
  const bar = renderer!.root.find(n => n.props.role === 'progressbar');
  expect(bar.props['aria-valuenow']).toBe(50);

  await act(async () => { finishDownload!(); });
  expect(text()).toContain('Modelos descargados');
  expect(renderer!.root.findAll(n => n.type === 'button')).toHaveLength(0);
});

test('a failed download shows the error and can be retried', async () => {
  await render();
  await act(async () => { button('Descargar modelos').props.onClick(); });
  await act(async () => { finishDownload!('La descarga de los modelos está dañada. Inténtalo de nuevo.'); });

  const alert = renderer!.root.find(n => n.props.role === 'alert');
  expect(JSON.stringify(alert.props.children)).toContain('dañada');
  await act(async () => { button('Reintentar').props.onClick(); });
  expect(calls.filter(c => c === 'download_diarization_models')).toHaveLength(2);
});

test('picks up a download that is already running', async () => {
  downloading = true;
  await render();
  expect(text()).toContain('Descargando');
  expect(button('Descargar modelos')).toBeUndefined();

  // The other caller finishes: the final event refreshes the status.
  ready = true;
  downloading = false;
  await progress(TOTAL);
  expect(text()).toContain('Modelos descargados');
});

test('shows ready models without a download button', async () => {
  ready = true;
  await render();
  expect(text()).toContain('Modelos descargados');
  expect(button('Descargar modelos')).toBeUndefined();
});
