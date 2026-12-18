/**
 * Calendar Service
 *
 * Tauri calls for the macOS calendar access and the reminder preferences.
 */

import { invoke } from '@tauri-apps/api/core';

export type CalendarPermission = 'granted' | 'denied' | 'not_determined' | 'unavailable';

export interface CalendarStatus {
  permission: CalendarPermission;
}

export interface CalendarInfo {
  id: string;
  title: string;
  /** The account it belongs to, such as "iCloud" or a Google address. */
  source: string;
}

/** Field names as Rust serializes them. */
export interface CalendarPreferences {
  enabled: boolean;
  /** Empty means every calendar. */
  calendar_ids: string[];
  lead_minutes: number;
  only_with_link: boolean;
}

export const calendarService = {
  status: () => invoke<CalendarStatus>('calendar_status'),
  /** Shows the system prompt; resolves once the user answers it. */
  requestAccess: () => invoke<CalendarStatus>('calendar_request_access'),
  listCalendars: () => invoke<CalendarInfo[]>('calendar_list_calendars'),
  getSettings: () => invoke<CalendarPreferences>('calendar_get_settings'),
  setSettings: (settings: CalendarPreferences) =>
    invoke<void>('calendar_set_settings', { settings }),
};
