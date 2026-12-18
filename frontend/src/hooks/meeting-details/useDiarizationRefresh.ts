import { useEffect, useRef } from 'react';
import { diarizationService } from '@/services/diarizationService';

/** Reloads the transcript when speaker identification relabels this meeting. */
export function useDiarizationRefresh(meetingId: string | null, refetch: () => unknown) {
  const latest = useRef(refetch);
  latest.current = refetch;

  useEffect(() => {
    if (!meetingId) return;
    let active = true;
    let unlisten: (() => void) | undefined;
    diarizationService
      .onProgress(({ meeting_id, stage, speakers }) => {
        if (active && meeting_id === meetingId && stage === 'done' && (speakers ?? 0) > 0) {
          void latest.current();
        }
      })
      .then(stop => { if (active) unlisten = stop; else stop(); })
      // Outside Tauri (tests, plain browser) there are no events.
      .catch(() => {});
    return () => {
      active = false;
      unlisten?.();
    };
  }, [meetingId]);
}
