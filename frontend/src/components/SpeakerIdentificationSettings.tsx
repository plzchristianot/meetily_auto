'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import { diarizationService, type DiarizationModelsStatus } from '@/services/diarizationService';

const CARD = 'bg-white rounded-lg border border-gray-200 p-6 shadow-sm';
const BUTTON = 'px-4 py-2 text-sm rounded-md transition-colors disabled:opacity-50 disabled:cursor-not-allowed';

const megabytes = (bytes: number) => `${Math.round(bytes / 1_000_000)} MB`;
const errorText = (error: unknown) =>
  typeof error === 'string' ? error : 'No se pudo descargar los modelos. Inténtalo de nuevo.';

/** Downloads the local models that split "Otros" into "Hablante N". */
export function SpeakerIdentificationSettings() {
  const [status, setStatus] = useState<DiarizationModelsStatus | null>(null);
  const [percent, setPercent] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);
  const mounted = useRef(true);

  const refresh = useCallback(async () => {
    try {
      const next = await diarizationService.modelsStatus();
      if (!mounted.current) return;
      setStatus(next);
      if (!next.downloading) setPercent(null);
    } catch (e) {
      if (mounted.current) setError(errorText(e));
    }
  }, []);

  useEffect(() => {
    mounted.current = true;
    let unlisten: (() => void) | undefined;
    diarizationService
      .onModelsProgress(({ downloaded, total }) => {
        if (!mounted.current || total <= 0) return;
        setPercent(Math.floor((downloaded / total) * 100));
        // A download started from another window ends here too.
        if (downloaded >= total) void refresh();
      })
      .then(stop => { if (mounted.current) unlisten = stop; else stop(); })
      .catch(() => {});
    void refresh();
    return () => {
      mounted.current = false;
      unlisten?.();
    };
  }, [refresh]);

  const download = async () => {
    setError(null);
    setPercent(0);
    setStatus(current => current && { ...current, downloading: true });
    try {
      await diarizationService.downloadModels();
    } catch (e) {
      if (mounted.current) setError(errorText(e));
    }
    await refresh();
  };

  const downloading = status?.downloading ?? false;

  return (
    <div className={`${CARD} mt-6`}>
      <h3 className="text-lg font-semibold text-gray-900 mb-2">Identificación de hablantes</h3>
      <p className="text-sm text-gray-600 mb-4">
        Al guardar una reunión, separa lo que se oye como «Otros» en «Hablante 1», «Hablante 2»… según la
        voz. Todo se procesa en tu Mac.
      </p>
      {!status ? (
        <p className="text-sm text-gray-600">Comprobando los modelos…</p>
      ) : status.ready ? (
        <p role="status" className="text-sm text-green-700">Modelos descargados.</p>
      ) : downloading ? (
        <div className="space-y-2">
          <p role="status" className="text-sm text-gray-700">
            Descargando…{percent !== null && ` ${percent} %`}
          </p>
          <div
            role="progressbar"
            aria-label="Descarga de los modelos"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={percent ?? 0}
            className="h-2 w-full max-w-sm rounded bg-gray-200 overflow-hidden"
          >
            <div className="h-full bg-blue-600 transition-all" style={{ width: `${percent ?? 0}%` }} />
          </div>
        </div>
      ) : (
        <div className="flex flex-wrap items-center gap-3">
          <p className="text-sm text-gray-700">
            Hace falta descargar los modelos una vez ({megabytes(status.total_bytes)}).
          </p>
          <button
            className={`${BUTTON} bg-blue-600 text-white hover:bg-blue-700`}
            onClick={download}
          >
            {error ? 'Reintentar' : 'Descargar modelos'}
          </button>
        </div>
      )}
      {error && <p role="alert" className="mt-3 text-sm text-red-600">{error}</p>}
    </div>
  );
}
