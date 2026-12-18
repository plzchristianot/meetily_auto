import { afterAll, afterEach, beforeEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';

const paths = ['@tauri-apps/api/core', '@tauri-apps/plugin-store', '../../src/components/ui/switch', 'sonner'];
const originals = await Promise.all(paths.map(async path => [path, { ...await import(path) }] as const));
afterAll(() => { for (const [path, exports] of originals) mock.module(path, () => exports); });

const calendars = [
  { id: 'cal-trabajo', title: 'Trabajo', source: 'ana@example.com' },
  { id: 'cal-casa', title: 'Casa', source: 'iCloud' },
];
const defaults = { enabled: true, calendar_ids: [] as string[], lead_minutes: 1, only_with_link: true };

let permission = 'not_determined';
let answer = 'granted';
let settings = { ...defaults };
let failSave = false;
const calls: Array<[string, any]> = [];
mock.module('@tauri-apps/api/core', () => ({
  invoke: async (command: string, args?: any): Promise<unknown> => {
    calls.push([command, args]);
    switch (command) {
      case 'calendar_status': return { permission };
      case 'calendar_request_access': permission = answer; return { permission };
      case 'calendar_get_settings': return settings;
      case 'calendar_set_settings':
        // Bounded so a retry loop fails the test instead of hanging it.
        if (failSave && calls.filter(([c]) => c === command).length < 20) throw 'No se pudo guardar.';
        settings = args.settings; return null;
      case 'calendar_list_calendars':
        if (permission !== 'granted') throw 'Meetily no tiene permiso para leer tus calendarios.';
        return calendars;
      default: throw new Error(`Unexpected command: ${command}`);
    }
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
  permission = 'not_determined';
  answer = 'granted';
  settings = { ...defaults };
  calls.length = 0;
  prefs.clear();
  saves = 0;
  failSave = false;
});
afterEach(unmount);

test('without a decision it offers the access button and lists nothing', async () => {
  await render();
  expect(button('Permitir acceso al Calendario')).toBeDefined();
  expect(sent('calendar_request_access')).toHaveLength(0);
  expect(sent('calendar_list_calendars')).toHaveLength(0);
  expect(text()).not.toContain('Avisar');
});

test('granting access shows the calendars and the preferences', async () => {
  await render();
  await act(async () => { button('Permitir acceso al Calendario').props.onClick(); });
  expect(sent('calendar_request_access')).toHaveLength(1);
  expect(button('Permitir acceso al Calendario')).toBeUndefined();
  expect(byLabel('Trabajo')).toBeDefined();
  expect(text()).toContain('ana@example.com');
});

test('denied access explains how to enable it in System Settings', async () => {
  await render();
  answer = 'denied';
  await act(async () => { button('Permitir acceso al Calendario').props.onClick(); });
  expect(text()).toContain('Ajustes del Sistema');
  expect(text()).toContain('Calendarios');
  expect(button('Permitir acceso al Calendario')).toBeUndefined();
  expect(byLabel('Trabajo')).toBeUndefined();
  // Enabled later in System Settings: checking again picks it up.
  permission = 'granted';
  await act(async () => { button('Comprobar de nuevo').props.onClick(); });
  expect(byLabel('Trabajo')).toBeDefined();
});

test('unavailable says so without an access button', async () => {
  permission = 'unavailable';
  await render();
  expect(text()).toContain('no está disponible');
  expect(button('Permitir acceso al Calendario')).toBeUndefined();
});

test('granted shows every calendar checked and the lead selector', async () => {
  permission = 'granted';
  await render();
  expect(text()).toContain('Avisar');
  expect(text()).toContain('min antes');
  expect(byLabel('Minutos de antelación').props.value).toBe(1);
  expect(renderer!.root.findAll(n => n.type === 'option').map(o => o.props.value)).toEqual([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
  // No selection stored means every calendar is watched: show it so.
  expect(byLabel('Trabajo').props.checked).toBe(true);
  expect(byLabel('Casa').props.checked).toBe(true);
});

test('unchecking narrows the selection and the last one cannot be unchecked', async () => {
  permission = 'granted';
  await render();
  await act(async () => { byLabel('Casa').props.onChange(); });
  expect(settings.calendar_ids).toEqual(['cal-trabajo']);
  expect(byLabel('Casa').props.checked).toBe(false);
  expect(byLabel('Trabajo').props.disabled).toBe(true);
  // Checking everything again stores the empty selection (= all).
  await act(async () => { byLabel('Casa').props.onChange(); });
  expect(settings.calendar_ids).toEqual([]);
  expect(byLabel('Trabajo').props.disabled).toBe(false);
});

test('a selection that no longer exists is reset to every calendar', async () => {
  permission = 'granted';
  settings = { ...defaults, calendar_ids: ['ana@example.com'] };
  await render();
  expect(settings.calendar_ids).toEqual([]);
  expect(byLabel('Trabajo').props.checked).toBe(true);
});

test('lead time and toggles are saved', async () => {
  permission = 'granted';
  await render();
  await act(async () => { byLabel('Minutos de antelación').props.onChange({ target: { value: '0' } }); });
  expect(settings.lead_minutes).toBe(0);
  await act(async () => { byLabel('Avisos de reuniones').props.onCheckedChange(false); });
  await act(async () => { byLabel('Solo reuniones con enlace').props.onCheckedChange(false); });
  expect(settings).toEqual({ ...defaults, lead_minutes: 0, enabled: false, only_with_link: false });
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
  permission = 'granted';
  failSave = true;
  settings = { ...defaults, calendar_ids: ['viejo'] };
  await render();
  expect(sent('calendar_set_settings')).toHaveLength(1);
});
