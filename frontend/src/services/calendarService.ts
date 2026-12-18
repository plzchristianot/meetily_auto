/**
 * Calendar Service
 *
 * Tauri calls for the Google Calendar settings. 1-to-1 wrapper, except that a
 * sign-in in progress is remembered so it outlives the settings section.
 */

import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

export interface CalendarStatus {
  connected: boolean;
  email: string | null;
}

export interface CalendarInfo {
  id: string;
  name: string;
  primary: boolean;
}

/** Field names as Rust serializes them. */
export interface CalendarPreferences {
  enabled: boolean;
  /** Empty means the primary calendar only. */
  calendar_ids: string[];
  lead_minutes: number;
  only_with_link: boolean;
}

let pendingConnect: Promise<CalendarStatus> | null = null;

export const calendarService = {
  /** Resolves once the browser sign-in ends, which can take 5 minutes. */
  connect(): Promise<CalendarStatus> {
    pendingConnect ??= invoke<CalendarStatus>('calendar_connect').finally(() => {
      pendingConnect = null;
    });
    return pendingConnect;
  },
  pendingConnect: () => pendingConnect,
  disconnect: () => invoke<void>('calendar_disconnect'),
  status: () => invoke<CalendarStatus>('calendar_status'),
  listCalendars: () => invoke<CalendarInfo[]>('calendar_list_calendars'),
  getSettings: () => invoke<CalendarPreferences>('calendar_get_settings'),
  setSettings: (settings: CalendarPreferences) =>
    invoke<void>('calendar_set_settings', { settings }),
  onStatusChanged: (handler: (status: CalendarStatus) => void) =>
    listen<CalendarStatus>('calendar-status-changed', event => handler(event.payload)),
};
