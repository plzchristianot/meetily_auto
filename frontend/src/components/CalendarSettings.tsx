'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import { Store } from '@tauri-apps/plugin-store';
import { toast } from 'sonner';
import { Switch } from './ui/switch';
import {
  calendarService,
  type CalendarInfo,
  type CalendarPermission,
  type CalendarPreferences,
} from '@/services/calendarService';

const LEAD_OPTIONS = Array.from({ length: 11 }, (_, minutes) => minutes);
/** Where transcription reads the microphone speaker label from. */
const NAME_STORE = 'preferences.json';
const NAME_KEY = 'user_display_name';
const CARD = 'bg-white rounded-lg border border-gray-200 p-6 shadow-sm';
const BUTTON = 'px-4 py-2 text-sm rounded-md transition-colors disabled:opacity-50 disabled:cursor-not-allowed';

async function writeName(value: string) {
  try {
    const store = await Store.load(NAME_STORE);
    await store.set(NAME_KEY, value);
    await store.save();
    return true;
  } catch {
    toast.error('No se pudo guardar tu nombre');
    return false;
  }
}

const SYSTEM_SETTINGS_HINT =
  'Para activarlo, abre Ajustes del Sistema › Privacidad y seguridad › Calendarios y activa Meetily.';

export function CalendarSettings() {
  const [permission, setPermission] = useState<CalendarPermission | null>(null);
  const [requesting, setRequesting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [calendars, setCalendars] = useState<CalendarInfo[] | null>(null);
  const [listError, setListError] = useState<string | null>(null);
  const [listAttempt, setListAttempt] = useState(0);
  const [settings, setSettings] = useState<CalendarPreferences | null>(null);
  const [name, setName] = useState('');
  /** The typed name until it is saved. */
  const unsavedName = useRef<string | null>(null);
  /** The calendar list a stale selection was already reset for. */
  const resetFor = useRef<CalendarInfo[] | null>(null);
  const mounted = useRef(true);
  const settingsRef = useRef<CalendarPreferences | null>(null);

  const refreshStatus = useCallback(async () => {
    setError(null);
    try {
      const next = await calendarService.status();
      if (mounted.current) setPermission(next.permission);
    } catch {
      if (mounted.current) {
        setPermission('unavailable');
        setError('No se pudo consultar el acceso al Calendario.');
      }
    }
  }, []);

  const loadName = useCallback(async () => {
    try {
      const store = await Store.load(NAME_STORE);
      const saved = await store.get<string>(NAME_KEY);
      if (mounted.current && unsavedName.current === null) setName(saved ?? '');
    } catch {
      console.error('Failed to load the display name');
    }
  }, []);

  const saveName = async () => {
    const typed = unsavedName.current;
    if (typed === null) return;
    const value = typed.trim();
    if (await writeName(value) && unsavedName.current === typed) {
      unsavedName.current = null;
      setName(value);
    }
  };

  // Switching tabs removes the input without a blur: save what was typed.
  useEffect(() => () => {
    if (unsavedName.current !== null) writeName(unsavedName.current.trim());
  }, []);

  useEffect(() => {
    mounted.current = true;
    refreshStatus();
    loadName();
    calendarService.getSettings().then(
      loaded => {
        settingsRef.current = loaded;
        if (mounted.current) setSettings(loaded);
      },
      () => setError('No se pudieron cargar las preferencias del calendario.'),
    );
    return () => { mounted.current = false; };
  }, [loadName, refreshStatus]);

  const granted = permission === 'granted';

  useEffect(() => {
    setCalendars(null);
    setListError(null);
    if (!granted) return;
    let current = true;
    calendarService.listCalendars().then(
      list => { if (current) setCalendars(list); },
      failure => { if (current) setListError(String(failure)); },
    );
    return () => { current = false; };
  }, [granted, listAttempt]);

  const requestAccess = async () => {
    setRequesting(true);
    setError(null);
    try {
      const next = await calendarService.requestAccess();
      if (mounted.current) setPermission(next.permission);
    } catch (failure) {
      if (mounted.current) setError(String(failure));
    } finally {
      if (mounted.current) setRequesting(false);
    }
  };

  const update = useCallback(async (changes: Partial<CalendarPreferences>) => {
    const previous = settingsRef.current;
    if (!previous) return;
    const next = { ...previous, ...changes };
    settingsRef.current = next;
    setSettings(next);
    try {
      await calendarService.setSettings(next);
    } catch (failure) {
      if (settingsRef.current === next) {
        settingsRef.current = previous;
        setSettings(previous);
      }
      toast.error(String(failure));
    }
  }, []);

  // A selection of removed calendars (or saved by an older version) would
  // watch every calendar while nothing shows as checked: clear it.
  useEffect(() => {
    const ids = settings?.calendar_ids;
    // Once per list: a failed save restores the selection and would loop.
    if (calendars?.length && ids?.length && resetFor.current !== calendars
      && !calendars.some(c => ids.includes(c.id))) {
      resetFor.current = calendars;
      update({ calendar_ids: [] });
    }
  }, [calendars, settings, update]);

  /** An empty selection means every calendar. */
  const selected = (() => {
    const all = calendars?.map(c => c.id) ?? [];
    const known = settings?.calendar_ids.filter(id => all.includes(id)) ?? [];
    return known.length ? known : all;
  })();

  const toggleCalendar = (id: string) => {
    const next = selected.includes(id) ? selected.filter(other => other !== id) : [...selected, id];
    if (!next.length) return;
    update({ calendar_ids: next.length === calendars?.length ? [] : next });
  };

  return (
    <div className="space-y-6">
      <div className={CARD}>
        <h3 className="text-lg font-semibold text-gray-900 mb-2">Calendario</h3>
        <p className="text-sm text-gray-600 mb-4">
          Recibe un aviso antes de cada reunión para empezar a grabar. Meetily lee los calendarios de
          la app Calendario de tu Mac, incluidas las cuentas de Google que tengas añadidas en ella.
        </p>
        {permission === null ? (
          <p className="text-sm text-gray-600">Cargando…</p>
        ) : permission === 'granted' ? (
          <p className="text-sm text-gray-900">Acceso al Calendario permitido.</p>
        ) : permission === 'not_determined' ? (
          <button
            className={`${BUTTON} bg-blue-600 text-white hover:bg-blue-700`}
            disabled={requesting}
            onClick={requestAccess}
          >
            Permitir acceso al Calendario
          </button>
        ) : permission === 'denied' ? (
          <div className="space-y-3">
            <p className="text-sm text-gray-900">
              Meetily no tiene acceso a tus calendarios. {SYSTEM_SETTINGS_HINT}
            </p>
            <button
              className={`${BUTTON} border border-gray-300 hover:bg-gray-100`}
              onClick={refreshStatus}
            >
              Comprobar de nuevo
            </button>
          </div>
        ) : (
          <p className="text-sm text-gray-600">
            El Calendario de macOS no está disponible en esta versión de Meetily.
          </p>
        )}
        {requesting && (
          <p role="status" className="mt-3 text-sm text-gray-600">
            Responde al aviso de macOS para continuar.
          </p>
        )}
        {error && <p role="alert" className="mt-3 text-sm text-red-600">{error}</p>}
      </div>

      <div className={CARD}>
        <label htmlFor="calendar-user-name" className="block text-lg font-semibold text-gray-900 mb-2">
          Tu nombre
        </label>
        <p className="text-sm text-gray-600 mb-3">
          Identifica en la transcripción lo que se oye por tu micrófono. Si lo dejas vacío se usa «Yo».
        </p>
        <input
          id="calendar-user-name"
          aria-label="Tu nombre"
          type="text"
          value={name}
          placeholder="Yo"
          className="w-full max-w-sm px-3 py-2 text-sm border border-gray-300 rounded-md"
          onChange={event => {
            unsavedName.current = event.target.value;
            setName(event.target.value);
          }}
          onBlur={saveName}
          onKeyDown={event => { if (event.key === 'Enter') saveName(); }}
        />
      </div>

      {granted && settings && (
        <>
          <div className={`${CARD} space-y-4`}>
            <div className="flex items-center justify-between">
              <h3 className="text-lg font-semibold text-gray-900">Avisos de reuniones</h3>
              <Switch
                aria-label="Avisos de reuniones"
                checked={settings.enabled}
                onCheckedChange={enabled => update({ enabled })}
              />
            </div>
            <label className="flex items-center gap-2 text-sm text-gray-700">
              Avisar
              <select
                aria-label="Minutos de antelación"
                value={settings.lead_minutes}
                disabled={!settings.enabled}
                className="px-2 py-1 border border-gray-300 rounded-md bg-white"
                onChange={event => update({ lead_minutes: Number(event.target.value) })}
              >
                {LEAD_OPTIONS.map(minutes => <option key={minutes} value={minutes}>{minutes}</option>)}
              </select>
              min antes
            </label>
            <div className="flex items-center justify-between">
              <span className="text-sm text-gray-700">Solo reuniones con enlace de videollamada</span>
              <Switch
                aria-label="Solo reuniones con enlace"
                checked={settings.only_with_link}
                disabled={!settings.enabled}
                onCheckedChange={only_with_link => update({ only_with_link })}
              />
            </div>
          </div>

          <div className={CARD}>
            <h3 className="text-lg font-semibold text-gray-900 mb-2">Calendarios</h3>
            <p className="text-sm text-gray-600 mb-4">
              Elige de qué calendarios quieres recibir avisos.
            </p>
            {listError ? (
              <div className="flex flex-wrap items-center gap-3">
                <p role="alert" className="text-sm text-red-600">{listError}</p>
                <button
                  className={`${BUTTON} border border-gray-300 hover:bg-gray-100`}
                  onClick={() => setListAttempt(attempt => attempt + 1)}
                >
                  Reintentar
                </button>
              </div>
            ) : !calendars ? (
              <p className="text-sm text-gray-600">Cargando calendarios…</p>
            ) : (
              <div className="space-y-2">
                {calendars.map(calendar => (
                  <label key={calendar.id} className="flex items-center gap-2 text-sm text-gray-900">
                    <input
                      type="checkbox"
                      aria-label={calendar.title}
                      checked={selected.includes(calendar.id)}
                      // At least one calendar stays watched.
                      disabled={selected.length === 1 && selected[0] === calendar.id}
                      onChange={() => toggleCalendar(calendar.id)}
                    />
                    {calendar.title}
                    {calendar.source && <span className="text-gray-500">· {calendar.source}</span>}
                  </label>
                ))}
              </div>
            )}
          </div>
        </>
      )}
    </div>
  );
}
