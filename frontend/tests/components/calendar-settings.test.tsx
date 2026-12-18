import { afterAll, afterEach, beforeEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';

const paths = ['@tauri-apps/api/core', '@tauri-apps/api/event', '@tauri-apps/plugin-store', '../../src/components/ui/switch', 'sonner'];
const originals = await Promise.all(paths.map(async path => [path, { ...await import(path) }] as const));
afterAll(() => { for (const [path, exports] of originals) mock.module(path, () => exports); });

const EMAIL = 'ana@example.com';
const calendars = [
  { id: EMAIL, name: 'Principal', primary: true },
  { id: 'equipo@example.com', name: 'Equipo', primary: false },
];
const defaults = { enabled: true, calendar_ids: [] as string[], lead_minutes: 1, only_with_link: true };

let connected = false;
let settings = { ...defaults };
let failSave = false;
let finishConnect: ((ok: boolean) => void) | undefined;
let statusListener: ((event: { payload: unknown }) => void) | undefined;
const calls: Array<[string, any]> = [];
mock.module('@tauri-apps/api/core', () => ({
  invoke: async (command: string, args?: any): Promise<unknown> => {
    calls.push([command, args]);
    switch (command) {
      case 'calendar_status': return { connected, email: connected ? EMAIL : null };
      case 'calendar_get_settings': return settings;
      case 'calendar_set_settings':
        // Bounded so a retry loop fails the test instead of hanging it.
        if (failSave && calls.filter(([c]) => c === command).length < 20) throw 'No se pudo guardar.';
        settings = args.settings; return null;
      case 'calendar_list_calendars': return calendars;
      case 'calendar_disconnect': connected = false; return null;
      case 'calendar_connect':
        return new Promise((resolve, reject) => {
          finishConnect = ok => {
            connected = ok;
            if (ok) resolve({ connected: true, email: EMAIL });
            else reject('Se agotó el tiempo de espera.');
          };
        });
      default: throw new Error(`Unexpected command: ${command}`);
    }
  },
}));
mock.module('@tauri-apps/api/event', () => ({
  listen: async (name: string, handler: typeof statusListener) => {
    if (name === 'calendar-status-changed') statusListener = handler;
    return () => { statusListener = undefined; };
  },
}));
const prefs = new Map<string, unknown>();
let saves = 0;
mock.module('@tauri-apps/plugin-store', () => ({
  Store: {
    load: async () => ({
      get: async (key: string) => prefs.get(key),
      set: async (key: string, value: unknown) => { prefs.set(key, value); },
      save: async () => { saves++; },
    }),
  },
}));
mock.module('../../src/components/ui/switch', () => ({
  Switch: (props: any) => <button role="switch" {...props} />,
}));
mock.module('sonner', () => ({ toast: { error: () => {}, success: () => {}, info: () => {} } }));

const { CalendarSettings } = await import('../../src/components/CalendarSettings');

let renderer: ReactTestRenderer | undefined;
const render = () => act(async () => { renderer = create(<CalendarSettings />); });
const unmount = async () => { if (renderer) await act(async () => renderer!.unmount()); renderer = undefined; };
const text = () => JSON.stringify(renderer!.toJSON());
const byLabel = (label: string) => renderer!.root.findAll(n => typeof n.type === 'string' && n.props['aria-label'] === label)[0];
const button = (label: string) => renderer!.root.findAll(
  n => n.type === 'button' && [n.props.children].flat().includes(label),
)[0];
const sent = (command: string) => calls.filter(([c]) => c === command);

beforeEach(() => {
  connected = false;
  settings = { ...defaults };
  calls.length = 0;
  prefs.clear();
  saves = 0;
  failSave = false;
  finishConnect = undefined;
});
afterEach(unmount);

test('disconnected shows the connect button and no account', async () => {
  await render();
  expect(button('Conectar Google')).toBeDefined();
  expect(button('Desconectar')).toBeUndefined();
  expect(sent('calendar_list_calendars')).toHaveLength(0);
});

test('connected shows the email, the calendars and the lead selector', async () => {
  connected = true;
  await render();
  expect(text()).toContain(EMAIL);
  expect(text()).toContain('Avisar');
  expect(text()).toContain('min antes');
  expect(byLabel('Minutos de antelación').props.value).toBe(1);
  expect(renderer!.root.findAll(n => n.type === 'option').map(o => o.props.value)).toEqual([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
  // No selection stored means the primary calendar is watched: show it so.
  expect(byLabel('Principal').props.checked).toBe(true);
  expect(byLabel('Principal').props.disabled).toBe(true);
  expect(byLabel('Equipo').props.checked).toBe(false);
});

test('checking a calendar saves its id and keeps the primary', async () => {
  connected = true;
  await render();
  await act(async () => { byLabel('Equipo').props.onChange(); });
  expect(sent('calendar_set_settings').at(-1)![1].settings.calendar_ids).toEqual([EMAIL, 'equipo@example.com']);
  await act(async () => { byLabel('Principal').props.onChange(); });
  expect(settings.calendar_ids).toEqual(['equipo@example.com']);
  // Unchecking the last one falls back to the primary.
  await act(async () => { byLabel('Equipo').props.onChange(); });
  expect(settings.calendar_ids).toEqual([]);
  expect(byLabel('Principal').props.checked).toBe(true);
});

test('a selection that no longer exists is reset to the primary', async () => {
  connected = true;
  settings = { ...defaults, calendar_ids: ['viejo@example.com'] };
  await render();
  expect(settings.calendar_ids).toEqual([]);
  expect(byLabel('Principal').props.checked).toBe(true);
});

test('lead time and toggles are saved', async () => {
  connected = true;
  await render();
  await act(async () => { byLabel('Minutos de antelación').props.onChange({ target: { value: '0' } }); });
  expect(settings.lead_minutes).toBe(0);
  await act(async () => { byLabel('Avisos de reuniones').props.onCheckedChange(false); });
  await act(async () => { byLabel('Solo reuniones con enlace').props.onCheckedChange(false); });
  expect(settings).toEqual({ ...defaults, lead_minutes: 0, enabled: false, only_with_link: false });
});

test('connecting waits, blocks a second attempt and survives leaving the section', async () => {
  await render();
  await act(async () => { button('Conectar Google').props.onClick(); });
  const waiting = () => {
    expect(text()).toContain('Esperando');
    expect(button('Conectar Google').props.disabled).toBe(true);
    expect(button('Desconectar').props.disabled).toBe(true);
  };
  waiting();
  await unmount();
  await render();
  waiting();
  expect(sent('calendar_connect')).toHaveLength(1);
  prefs.set('user_display_name', 'Ana Sintética');
  await act(async () => { finishConnect!(true); });
  expect(text()).toContain(EMAIL);
  expect(byLabel('Equipo')).toBeDefined();
  expect(byLabel('Tu nombre').props.value).toBe('Ana Sintética');
});

test('a failed connection shows its message and allows retrying', async () => {
  await render();
  await act(async () => { button('Conectar Google').props.onClick(); });
  await act(async () => { finishConnect!(false); });
  expect(text()).toContain('Se agotó el tiempo de espera.');
  expect(button('Conectar Google').props.disabled).toBe(false);
});

test('disconnecting returns to the disconnected state', async () => {
  connected = true;
  await render();
  await act(async () => { button('Desconectar').props.onClick(); });
  expect(text()).not.toContain(EMAIL);
  expect(button('Conectar Google')).toBeDefined();
});

test('a revocation event never shows the stale email', async () => {
  connected = true;
  await render();
  connected = false;
  await act(async () => { statusListener!({ payload: { connected: false, email: EMAIL } }); });
  expect(text()).not.toContain(EMAIL);
  expect(button('Conectar Google')).toBeDefined();
});

test('the user name is read from and written to the preferences store', async () => {
  prefs.set('user_display_name', 'Ana');
  await render();
  const input = () => byLabel('Tu nombre');
  expect(input().props.value).toBe('Ana');
  await act(async () => { input().props.onBlur(); });
  expect(saves).toBe(0);
  await act(async () => { input().props.onChange({ target: { value: '  Beto ' } }); });
  await act(async () => { input().props.onBlur(); });
  expect(prefs.get('user_display_name')).toBe('Beto');
  expect(saves).toBe(1);
});

test('a typed name is saved when the section is left without blurring', async () => {
  await render();
  await act(async () => { byLabel('Tu nombre').props.onChange({ target: { value: ' Beto ' } }); });
  await unmount();
  expect(prefs.get('user_display_name')).toBe('Beto');
  expect(saves).toBe(1);
});

test('leaving the section without typing writes nothing', async () => {
  prefs.set('user_display_name', 'Ana');
  await render();
  await unmount();
  expect(saves).toBe(0);
});

test('a failing reset of a stale selection is tried only once', async () => {
  connected = true;
  failSave = true;
  settings = { ...defaults, calendar_ids: ['viejo@example.com'] };
  await render();
  expect(sent('calendar_set_settings')).toHaveLength(1);
});
