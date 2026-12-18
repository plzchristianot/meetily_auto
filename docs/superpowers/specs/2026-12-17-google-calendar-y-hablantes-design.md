# Diseño: Google Calendar + aviso para grabar + identificación de hablantes

Fecha: 2026-12-17 · Estado: aprobado por el usuario

> **Cambio de alcance (2026-12-17):** el usuario canceló el reconocimiento de voces (objetivos 5 y 6).
> Lo que abajo menciona diarización, "Hablante N" o perfiles de voz ya no aplica.

> **Cambio de fuente de calendario (2026-12-17, aprobado):** se reemplaza la conexión OAuth con Google por
> la lectura de los calendarios de macOS (EventKit), que ya sincroniza la cuenta de Google del usuario.
> Los objetivos 1 y 2 se leen así: dar permiso de Calendario desde Ajustes y elegir calendarios.
> Lo relativo a OAuth, tokens y Keychain ya no aplica.

## Intención

Uso personal en macOS. Conectar la cuenta de Google para que Meetily avise poco antes de cada
reunión y permita empezar a grabar con un clic desde el aviso. La transcripción debe indicar
quién habla.

## Objetivos

1. Conectar/desconectar Google (OAuth en el navegador) desde Ajustes.
2. Leer eventos próximos de los calendarios elegidos y avisar 1–2 min antes (configurable) a las
   reuniones que tengan link (Meet/Zoom/Teams).
3. Notificación nativa de macOS con acciones **Grabar** / **Ignorar**; "Grabar" inicia la grabación
   con el título del evento como nombre de reunión y guarda los invitados.
4. Fase 1: cada segmento de transcripción etiquetado **"Yo"** (micrófono) u **"Otros"** (sistema).
5. Fase 2: separar "Otros" en **Hablante 1..N** con diarización local y permitir asignarles un
   invitado del evento.
6. Fase 3: al asignar un hablante a un invitado se guarda su huella de voz local; en reuniones futuras
   donde esa persona esté invitada se le reconoce y nombra automáticamente. "Yo" se muestra con el nombre
   del usuario (de su cuenta de Google o de Ajustes).

## No-objetivos

- Distribuir públicamente (requeriría la verificación de Google para el scope de calendario).
- Calendarios de Outlook/iCloud.
- Grabación automática sin clic.
- Entrar a la reunión (abrir el link es opcional, no requisito).

## Anti-objetivos (aunque funcione, sería un fallo)

- Romper la grabación mezclada (WAV/MP4) o su flush al detener.
- Mandar audio, transcripciones o tokens fuera de la Mac (salvo llamadas a la API de Google Calendar).
- Duplicar texto cuando el micrófono capta lo que suena por los parlantes.
- Guardar o enviar huellas de voz fuera de la Mac, o no poder borrarlas.
- Poner un nombre equivocado con seguridad: ante la duda se deja "Hablante N".
- Bloquear callbacks de audio o tareas async con la diarización.

## Restricciones encontradas en el código

- `tauri-plugin-notification` (ya presente) no expone acciones ni eventos de clic en el escritorio de macOS.
- No hay OAuth ni almacenamiento seguro de secretos.
- `pipeline.rs::emit_mixed_window` mezcla mic + sistema **antes** del VAD; todos los chunks salen
  con `DeviceType::Microphone`. Para distinguir hablantes hay que separar el camino de transcripción.
- La tabla `transcripts` ya tiene la columna `speaker TEXT` (sin uso); `TranscriptUpdate` tiene `source`
  fijo en `"Audio"`. Los INSERT (`repositories/transcript.rs`, `import.rs`, `retranscription.rs`) no la escriben.
- Comandos existentes: `start_recording_with_meeting_name(app, Option<String>)`.

## Enfoques considerados

**Aviso clicable**
- A) Notificación nativa con `UNUserNotificationCenter` vía `objc2-user-notifications` y una categoría
  con acciones. **Elegido**: es lo que pidió el usuario ("click ahí mismo").
- B) Ventana flotante propia de Tauri, sin bordes y siempre encima. Es el plan B si macOS restringe A
  (requiere bundle firmado; en `tauri dev` puede no funcionar).
- C) Notificación del plugin + clic que solo abre la app. Descartado: no inicia la grabación.

**Hablantes**
- A) Dos VAD (mic y sistema) → chunks etiquetados por canal. **Fase 1.**
- B) Diarización por embeddings de voz (sherpa-onnx: segmentación pyannote + embeddings 3D-Speaker/
  WeSpeaker, ONNX local) sobre el canal del sistema. **Fase 2, encima de A.**
- C) Diarización sobre el audio mezclado. Descartado: pierde la certeza de "Yo" y es menos preciso.

**Nombres automáticos**
- A) Perfiles de voz locales, aprendidos al asignar a mano y comparados solo con los invitados del evento. **Elegido.**
- B) Leer el indicador de "quién habla" de Meet o Zoom. Descartado: es frágil y depende de cada plataforma.

**OAuth**
- Loopback `http://127.0.0.1:<puerto aleatorio>` + PKCE, cliente "Desktop app" propio del usuario,
  scopes `openid email profile calendar.readonly`. Refresh token en el Keychain (crate `keyring`). Única opción razonable
  para una app de escritorio.

## Decisiones del builder (marcadas como decisión propia)

- Poll de Calendar cada 5 min; programación local de avisos con `tokio::time`; un aviso por evento (dedupe por `event_id`+`start`).
- Si ya se está grabando, no se muestra el aviso.
- Client ID/secret de Google en un `.env` de build o en Ajustes (lo que sea más simple); nunca commiteados.
- Eco mic↔sistema: se descarta un segmento del mic si se solapa en el tiempo con uno del sistema y
  su correlación/energía indica eco (heurística simple y ajustable; con audífonos no aplica).
- Fase 2 corre **después** de detener la grabación (post-proceso sobre el audio del sistema guardado), no en vivo.
