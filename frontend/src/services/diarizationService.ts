/**
 * Diarization Service
 *
 * Tauri calls for local speaker identification ("Hablante N"). 1-to-1 wrapper.
 */

import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

/** Field names as Rust serializes them. */
export interface DiarizationModelsStatus {
  ready: boolean;
  downloading: boolean;
  total_bytes: number;
}

export interface DiarizationModelsProgress {
  downloaded: number;
  total: number;
}

export interface DiarizationProgress {
  meeting_id: string;
  stage: 'running' | 'done' | 'error';
  progress: number;
  speakers: number | null;
  error: string | null;
}

export const diarizationService = {
  modelsStatus: () => invoke<DiarizationModelsStatus>('diarization_models_status'),
  downloadModels: () => invoke<void>('download_diarization_models'),
  /** Splits the "Otros" segments of a saved meeting; resolves to the number of speakers. */
  diarizeMeeting: (meetingId: string) => invoke<number>('diarize_meeting', { meetingId }),
  onModelsProgress: (handler: (progress: DiarizationModelsProgress) => void) =>
    listen<DiarizationModelsProgress>('diarization-models-progress', event => handler(event.payload)),
  onProgress: (handler: (progress: DiarizationProgress) => void) =>
    listen<DiarizationProgress>('diarization-progress', event => handler(event.payload)),
};
