# Google Calendar + aviso para grabar + hablantes — Plan de implementación

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Avisar en macOS antes de cada reunión de Google Calendar con un botón "Grabar", y etiquetar la transcripción por hablante: tu nombre / "Otros", luego "Hablante N", y por último el nombre del invitado reconocido por su voz.

**Architecture:** Nuevo módulo Rust `calendar/` (OAuth loopback+PKCE, cliente de Calendar API, programador de avisos) y una notificación nativa con acciones (`UNUserNotificationCenter`). En el pipeline de audio, el camino de transcripción pasa de un VAD sobre la mezcla a un VAD por canal; la mezcla para grabación no cambia. La fase 2 diariza la pista del sistema después de detener la grabación con sherpa-onnx.

**Tech Stack:** Tauri 2, Rust (tokio, reqwest 0.11, sqlx sqlite, chrono), nuevos crates: `keyring`, `sha2`, `base64`, `rand`, `url`, `objc2`, `objc2-foundation`, `objc2-user-notifications`, `block2` (solo macOS), `sherpa-rs` (fase 2). Frontend Next.js/React; tests con `bun test` (`frontend/tests/`), Rust con `cargo test` en `frontend/src-tauri`.

**Spec:** `docs/superpowers/specs/2026-12-17-google-calendar-y-hablantes-design.md`

## Global Constraints

- La grabación mezclada (mic+sistema) y su drain/flush al detener no cambian de comportamiento.
- Etiquetas exactas: el nombre del usuario (micrófono; `"Yo"` si no hay nombre), `"Otros"` (sistema), `"Hablante N"` (fase 2, N desde 1) y el nombre del invitado (fase 3; su `displayName` o, si no tiene, su email).
- Las huellas de voz (embeddings) se guardan solo en SQLite local, nunca salen de la Mac y se pueden borrar desde Ajustes.
- Scopes OAuth: `openid email profile https://www.googleapis.com/auth/calendar.readonly`; redirect `http://127.0.0.1:<puerto efímero>`; PKCE S256.
- Tokens solo en el Keychain (servicio `com.meetily.google-calendar`); nunca en logs, SQLite ni store.
- Poll de Calendar cada 5 min; aviso por defecto 1 min antes (configurable 0–10); un aviso por clave `event_id|start`.
- No hacer logs por chunk; usar `perf_debug!`/`perf_trace!` en el hot path. No hacer trabajo pesado en callbacks de audio.
- Usar las APIs de rutas de Tauri; nada de rutas fijas por plataforma. El código Objective‑C va bajo `#[cfg(target_os = "macos")]`.
- **No hacer commit ni push sin la autorización explícita del usuario** (AGENTS.md). Los pasos "Commit" significan "dejarlo listo y pedir permiso".
- No usar contenido real de reuniones en tests ni fixtures; solo datos sintéticos.

## Review Focus

1. **Parlantes en vez de audífonos:** el mic capta la voz remota. Se espera que no aparezca el mismo texto como "Yo" y "Otros" (test de eco en la Tarea 3).
2. **Detener la grabación a mitad de una frase en cualquiera de los dos canales:** se espera que el último segmento de cada canal se transcriba (test de flush en la Tarea 2).
3. **Token revocado, sin internet o expirado:** se espera el estado "Desconectado" en Ajustes, sin avisos repetidos ni pánicos (test en la Tarea 6).
4. **Evento movido, recurrente o en otra zona horaria; app abierta varias horas:** se espera exactamente un aviso a la hora correcta (test en la Tarea 7).
5. **Clic en "Grabar" con una grabación en curso o con la ventana cerrada:** se espera que no se inicie una segunda grabación y que la ventana se traiga al frente (test en la Tarea 8).

---

## FASE 1 — "Yo" / "Otros"

### Task 1: Persistir `speaker` de extremo a extremo

**Files:**
- Modify: `frontend/src-tauri/src/audio/transcription/worker.rs` (`TranscriptUpdate`)
- Modify: `frontend/src-tauri/src/database/models.rs` (`Transcript`), `frontend/src-tauri/src/api/api.rs` (`TranscriptSegment`)
- Modify: `frontend/src-tauri/src/database/repositories/transcript.rs`, `audio/import.rs`, `audio/retranscription.rs` (INSERT/SELECT)
- Modify: el tipo de transcripción del frontend que consumen `TranscriptView.tsx` / `VirtualizedTranscriptView.tsx`
- Test: `frontend/src-tauri/src/database/repositories/transcript.rs` (`#[cfg(test)]`, sqlite en memoria con migraciones)

**Interfaces:**
- Produces: `TranscriptUpdate.speaker: Option<String>`, `Transcript.speaker: Option<String>`, `TranscriptSegment.speaker: Option<String>` (`#[serde(skip_serializing_if = "Option::is_none")]`); TS `speaker?: string`.

- [ ] **Step 1:** Test `saves_and_reads_speaker`: guardar un segmento con `speaker: Some("Yo")` y otro con `None`; al leer, `Some("Yo")` y `None`.
- [ ] **Step 2:** `cargo test saves_and_reads_speaker` → FAIL (el campo no existe).
- [ ] **Step 3:** Agregar el campo y la columna `speaker` a los 3 INSERT y a los SELECT. La columna ya existe (migración `20251110000001_add_speaker_field.sql`).
- [ ] **Step 4:** `cargo test saves_and_reads_speaker` → PASS; `cargo check` sin errores.
- [ ] **Step 5:** Commit (con autorización): `feat(transcripts): persist speaker label`.

### Task 2: VAD por canal en el camino de transcripción

**Files:**
- Modify: `frontend/src-tauri/src/audio/pipeline.rs` (`emit_mixed_window`, `flush_remaining_audio`, constructor del procesador)
- Test: `frontend/src-tauri/src/audio/pipeline.rs` (`#[cfg(test)]`)

**Interfaces:**
- Produces: los `AudioChunk` hacia `transcription_sender` llevan `device_type` real (`Microphone` o `System`). `recording_sender_for_mixed` recibe exactamente lo mismo que antes.

- [ ] **Step 1:** Tests (con sustituto de VAD inyectable o señales sintéticas de "voz" que Silero detecte, como en los tests existentes de `vad.rs`):
  - `mic_only_speech_emits_microphone_chunk`: ventana con voz solo en el mic → todos los chunks son `DeviceType::Microphone`.
  - `system_only_speech_emits_system_chunk`: voz solo en el sistema → `DeviceType::System`.
  - `recording_receives_unchanged_mix`: los chunks de grabación son iguales a `mixer.mix_window(mic, sys)`.
  - `flush_emits_tail_of_both_channels`: voz activa en ambos canales al detener → `flush_remaining_audio` emite un segmento de cada canal.
- [ ] **Step 2:** `cargo test --lib audio::pipeline` → FAIL.
- [ ] **Step 3:** Reemplazar `vad_processor` por `mic_vad` y `sys_vad: ContinuousVadProcessor`. En `emit_mixed_window`, pasar `mic_window` y `sys_window` a su VAD correspondiente (antes de la mezcla) y extraer el envío en `fn send_segments(&mut self, segs: Vec<SpeechSegment>, device: DeviceType)`. `chunk_id_counter` es compartido. El flush recorre los dos.
- [ ] **Step 4:** `cargo test --lib audio::pipeline` → PASS.
- [ ] **Step 5:** Commit: `feat(audio): run VAD per channel for transcription`.

### Task 3: Supresión de eco mic↔sistema

**Files:**
- Create: `frontend/src-tauri/src/audio/echo_gate.rs` (registrar en `audio/mod.rs`)
- Modify: `frontend/src-tauri/src/audio/pipeline.rs` (búfer circular de ~5 s del sistema a 16 kHz; consultar antes de enviar un segmento del mic)
- Test: `echo_gate.rs` (`#[cfg(test)]`)

**Interfaces:**
- Produces: `pub fn is_echo(mic: &[f32], sys: &[f32], sample_rate: u32) -> bool`. Devuelve true si la correlación cruzada normalizada máxima, con un desfase de 0 a 300 ms, es ≥ `ECHO_CORR_THRESHOLD = 0.6` y además RMS(sys) > `0.001`.
- Produces: `struct SystemHistory { fn push(&mut self, samples: &[f32], start_ms: f64); fn slice(&self, start_ms: f64, end_ms: f64) -> Vec<f32> }`.

- [ ] **Step 1:** Tests: `delayed_copy_is_echo` (mic = sys retrasado 120 ms × 0.3 + ruido leve → true), `independent_signals_not_echo` (dos ruidos con semillas distintas → false), `silent_system_not_echo` → false, `history_slice_returns_window`.
- [ ] **Step 2:** `cargo test --lib audio::echo_gate` → FAIL.
- [ ] **Step 3:** Implementar. Para no cargar el hilo del pipeline, la correlación se calcula sobre señales submuestreadas a 4 kHz. Si `is_echo`, el segmento del mic se descarta y suma `log_stats.echo_dropped` (que va al resumen agregado, no por chunk).
- [ ] **Step 4:** `cargo test --lib audio` → PASS.
- [ ] **Step 5:** Commit: `feat(audio): drop mic segments that echo system audio`.

### Task 4: Etiquetas en el worker y en la UI

**Files:**
- Modify: `frontend/src-tauri/src/audio/transcription/worker.rs` (al construir `TranscriptUpdate`, línea ~275)
- Modify: `frontend/src/components/TranscriptView.tsx`, `VirtualizedTranscriptView.tsx` y el guardado en `src/services/transcriptService.ts`
- Test: `frontend/src-tauri/src/audio/transcription/worker.rs`; `frontend/tests/components/transcript-speaker-label.test.tsx`

**Interfaces:**
- Produces: `pub fn speaker_label(d: &DeviceType, user_name: Option<&str>) -> String` (`Microphone`→`user_name` o `"Yo"`, `System`→`"Otros"`); `source` toma el mismo valor. `user_name` se lee al iniciar la grabación de la clave `user_display_name` del store `preferences` (la llena la Tarea 5; en Ajustes se puede editar).

- [ ] **Step 1:** Tests: `speaker_label_maps_devices` (con `Some("Christian")` → "Christian"; con `None` o `Some("")` → "Yo"; `System` → "Otros"). En bun: `renders speaker label` (un segmento con `speaker:"Otros"` muestra "Otros"; uno sin `speaker` no muestra etiqueta).
- [ ] **Step 2:** `cargo test speaker_label` y `bun test tests/components/transcript-speaker-label.test.tsx` → FAIL.
- [ ] **Step 3:** Implementar. La etiqueta se muestra antes del texto y "Yo" se distingue con un color. El servicio envía `speaker` al guardar.
- [ ] **Step 4:** Ambos → PASS.
- [ ] **Step 5:** Verificación manual con `pnpm run tauri:dev`: una llamada de prueba con audífonos y otra con parlantes. Anotar los resultados.
- [ ] **Step 6:** Commit: `feat(transcript): show Yo/Otros speaker labels`.

---

## FASE 1b — Google Calendar y aviso para grabar

### Task 5: OAuth (loopback + PKCE) y Keychain

**Files:**
- Create: `frontend/src-tauri/src/calendar/{mod.rs, oauth.rs, token_store.rs, commands.rs}`
- Modify: `frontend/src-tauri/Cargo.toml` (`keyring = "3"`, `sha2`, `base64`, `rand`, `url`), `src/lib.rs` (registrar comandos)
- Test: `oauth.rs` (`#[cfg(test)]`)

**Interfaces:**
- Produces: `pub fn pkce_pair() -> (String /*verifier*/, String /*challenge*/)`; `pub fn auth_url(client_id: &str, redirect: &str, challenge: &str, state: &str) -> String`; `pub fn parse_callback(query: &str, expected_state: &str) -> Result<String /*code*/, OAuthError>`; `pub async fn exchange_code(...) -> Result<Tokens>`; `pub async fn access_token(app) -> Result<String>` (refresca si faltan menos de 60 s); `TokenStore::{save, load, clear}`.
- Al conectar se lee el `name` y el `email` del `id_token` (o de `https://openidconnect.googleapis.com/v1/userinfo`) y se guarda `user_display_name` si estaba vacío.
- Comandos Tauri: `calendar_connect() -> Result<CalendarStatus, String>`, `calendar_disconnect()`, `calendar_status() -> CalendarStatus { connected: bool, email: Option<String> }`.
- El client ID y el secret se leen de las variables de build `GOOGLE_CLIENT_ID` y `GOOGLE_CLIENT_SECRET` (`option_env!`). Si faltan, `calendar_connect` devuelve un error claro.

- [ ] **Step 1:** Tests: `pkce_challenge_matches_rfc7636` (verifier `dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk` → challenge `E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM`); `auth_url_has_required_params` (`response_type=code`, scope, `code_challenge_method=S256`, `access_type=offline`, `prompt=consent`); `callback_rejects_wrong_state`; `callback_returns_error_param`.
- [ ] **Step 2:** `cargo test --lib calendar::oauth` → FAIL.
- [ ] **Step 3:** Implementar. Escuchar en `TcpListener` sobre `127.0.0.1:0`, abrir el navegador con `tauri-plugin-opener`/`open`, aceptar una sola conexión con timeout de 5 min y responder un HTML de "Ya puedes cerrar esta pestaña".
- [ ] **Step 4:** Tests → PASS. Verificación manual: conectar con un cliente OAuth "Desktop" en modo prueba y comprobar que aparece la entrada en "Acceso a Llaveros".
- [ ] **Step 5:** Commit: `feat(calendar): Google OAuth with PKCE and keychain storage`.

### Task 6: Cliente de Google Calendar

**Files:**
- Create: `frontend/src-tauri/src/calendar/google_api.rs`, `calendar/model.rs`
- Create fixtures: `frontend/src-tauri/tests/fixtures/calendar/{events_mixed.json, calendar_list.json}` (sintéticos)
- Test: `google_api.rs` (`#[cfg(test)]`)

**Interfaces:**
- Produces: `struct CalendarEvent { id: String, calendar_id: String, title: String, start: DateTime<Utc>, end: DateTime<Utc>, meeting_url: Option<String>, attendees: Vec<Attendee { email: String, name: Option<String> }> }`.
- `pub fn parse_events(json: &serde_json::Value, calendar_id: &str) -> Vec<CalendarEvent>`; `pub fn extract_meeting_url(event: &serde_json::Value) -> Option<String>`; `pub async fn list_calendars(token) -> Result<Vec<CalendarInfo>>`; `pub async fn list_upcoming(token, calendar_id, now, horizon: Duration) -> Result<Vec<CalendarEvent>>` (`singleEvents=true&orderBy=startTime&timeMin&timeMax`).

- [ ] **Step 1:** Tests sobre el fixture: excluye eventos de todo el día, `status=cancelled` y los rechazados por uno mismo (`self:true, responseStatus=declined`); toma la URL de `hangoutLink`, luego de `conferenceData.entryPoints[type=video]` y luego aplica un regex sobre `location`/`description` (`zoom.us/j/`, `teams.microsoft.com/l/meetup-join`); el evento sin link queda con `meeting_url: None`. Además, `http_401_maps_to_unauthorized` (la respuesta 401 → `CalendarError::Unauthorized`).
- [ ] **Step 2:** `cargo test --lib calendar::google_api` → FAIL.
- [ ] **Step 3:** Implementar con `reqwest`. Si el refresh devuelve `invalid_grant`, borrar el token y emitir `calendar-status-changed { connected: false }`.
- [ ] **Step 4:** Tests → PASS.
- [ ] **Step 5:** Commit: `feat(calendar): fetch upcoming events with meeting links`.

### Task 7: Programador de avisos

**Files:**
- Create: `frontend/src-tauri/src/calendar/scheduler.rs`, `calendar/settings.rs` (tauri-plugin-store, clave `calendar`)
- Modify: `src/lib.rs` (arrancar el programador en `setup` si hay token)
- Test: `scheduler.rs`

**Interfaces:**
- Produces: `struct CalendarSettings { enabled: bool, calendar_ids: Vec<String>, lead_minutes: u32 /*default 1*/, only_with_link: bool /*default true*/ }`; `pub fn due_reminders(events: &[CalendarEvent], now: DateTime<Utc>, lead: Duration, notified: &HashSet<String>) -> Vec<CalendarEvent>` (con la clave `format!("{}|{}", id, start.to_rfc3339())`); `pub fn spawn_scheduler(app: AppHandle)`, que hace poll cada 300 s y tick cada 15 s, y omite el aviso si `is_recording()`.
- Emite: `calendar-reminder { event: CalendarEvent }`, que consume la Tarea 8.

- [ ] **Step 1:** Tests: `fires_within_lead_window` (el evento empieza en 60 s con lead 1 min → se avisa); `not_before_window`; `not_twice` (clave ya en `notified`); `moved_event_fires_again_at_new_time` (mismo id, otro start); `skips_started_more_than_5min_ago`; `utc_comparison_ignores_local_tz` (un evento con offset `-05:00`).
- [ ] **Step 2:** `cargo test --lib calendar::scheduler` → FAIL.
- [ ] **Step 3:** Implementar. `notified` vive en memoria y se poda al pasar `end`. Los errores de red se reintentan en el siguiente poll, sin bucle apretado.
- [ ] **Step 4:** Tests → PASS.
- [ ] **Step 5:** Commit: `feat(calendar): schedule meeting reminders`.

### Task 8: Notificación nativa con "Grabar" e inicio de la grabación

**Files:**
- Create: `frontend/src-tauri/src/notifications/actionable_macos.rs` (`#[cfg(target_os="macos")]`), `frontend/src-tauri/src/calendar/start_from_event.rs`
- Modify: `Cargo.toml` (crates `objc2*` y `block2` en la sección macOS), `notifications/mod.rs`, `lib.rs`
- Create migración: `frontend/src-tauri/migrations/20261217000000_calendar_meetings.sql` (`ALTER TABLE meetings ADD COLUMN calendar_event_id TEXT;` y `CREATE TABLE meeting_attendees (meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE, email TEXT NOT NULL, display_name TEXT, PRIMARY KEY (meeting_id, email));`)
- Test: `start_from_event.rs`

**Interfaces:**
- Produces: `pub fn register_categories()` (categoría `MEETING_START` con las acciones `RECORD` "Grabar" (foreground) y `DISMISS` "Ignorar"); `pub fn show_meeting_reminder(event: &CalendarEvent)` (el `userInfo` lleva `event_id`, `title` y los attendees en JSON); un delegado que, al recibir `RECORD` o el clic por defecto, manda `ReminderAction::Record(event)` por un `tokio::mpsc` al runtime de Tauri.
- `pub async fn start_from_event<R: Runtime>(app: AppHandle<R>, event: CalendarEvent) -> Result<StartOutcome, String>`, con `enum StartOutcome { Started, AlreadyRecording }`. Si ya hay grabación, devuelve `AlreadyRecording` y solo trae la ventana al frente. Si no, llama a `start_recording_with_meeting_name(app, Some(event.title))`, guarda `calendar_event_id` y los attendees, y muestra y enfoca la ventana principal.
- Comando de prueba manual: `calendar_test_reminder()`.
- Plan B (si `requestAuthorization` falla en dev o sin firma): la Tarea 8b crea una ventana Tauri flotante `reminder` (sin bordes, siempre encima, en la esquina superior derecha) que reacciona al evento `calendar-reminder` y usa los mismos botones y el mismo `start_from_event`.

- [ ] **Step 1:** Tests: `already_recording_does_not_start_second` (con un recorder simulado detrás de un trait `RecordingControl`) y `attendees_saved_for_meeting` (sqlite en memoria).
- [ ] **Step 2:** `cargo test --lib calendar::start_from_event` → FAIL.
- [ ] **Step 3:** Implementar `start_from_event` y la migración. Después, el puente con ObjC: el delegado se registra una sola vez en `setup` y las actualizaciones de UI van en el hilo principal.
- [ ] **Step 4:** Tests → PASS.
- [ ] **Step 5:** Verificación manual en un build firmado (`pnpm run tauri:build`): `calendar_test_reminder` → aparece la notificación con "Grabar" → clic → la grabación empieza con el título correcto. Repetir con la app oculta y con una grabación en curso. Registrar si `tauri:dev` lo permite; si no, implementar la Tarea 8b.
- [ ] **Step 6:** Commit: `feat(calendar): actionable reminder starts recording`.

### Task 9: Ajustes → Calendario

**Files:**
- Create: `frontend/src/components/CalendarSettings.tsx`, `frontend/src/services/calendarService.ts`
- Modify: `frontend/src/components/SettingTabs.tsx`; comandos `calendar_list_calendars()`, `calendar_get_settings()` y `calendar_set_settings(settings)` en `calendar/commands.rs`
- Test: `frontend/tests/components/calendar-settings.test.tsx`

- [ ] **Step 1:** Tests bun (con `invoke` simulado, como en `tests/lib/audio-devices.test.ts`): desconectado → botón "Conectar Google"; conectado → muestra el email, los checkboxes de calendarios y el selector "Avisar X min antes"; al marcar un calendario se llama `calendar_set_settings` con su id.
- [ ] **Step 2:** `bun test tests/components/calendar-settings.test.tsx` → FAIL.
- [ ] **Step 3:** Implementar y escuchar `calendar-status-changed`.
- [ ] **Step 4:** Tests → PASS. Probar en `tauri:dev` el ciclo completo: conectar, elegir calendario, crear un evento de prueba para 2 min después y recibir el aviso.
- [ ] **Step 5:** Commit: `feat(settings): calendar connection and reminder preferences`.

---

## FASE 2 — Hablante 1..N

### Task 10: Guardar la pista del sistema durante la grabación

**Files:**
- Modify: `frontend/src-tauri/src/audio/pipeline.rs` (sender extra opcional `system_track_sender`), `audio/recording_saver.rs` (escribe `system_16k.wav` mono en la carpeta de la reunión y lo cierra en el flush)
- Test: `recording_saver.rs`

- [ ] **Step 1:** Test `system_track_written_and_finalized`: al enviar chunks del sistema y detener, el WAV es válido, tiene 16 kHz y la duración esperada ±50 ms. Además, `mixed_recording_unchanged`.
- [ ] **Step 2–4:** FAIL → implementar (reutilizando `AudioBufferPool`) → PASS.
- [ ] **Step 5:** Commit: `feat(audio): save system-only track for diarization`.

### Task 11: Diarización local y asignación a segmentos

**Files:**
- Create: `frontend/src-tauri/src/audio/diarization/{mod.rs, engine.rs, assign.rs}`; descarga de modelos (segmentación pyannote ONNX + embeddings 3D-Speaker) siguiendo el patrón de `parakeet_engine` para descargar y gestionar modelos
- Modify: `Cargo.toml` (`sherpa-rs`), `lib.rs` (comando `diarize_meeting(meeting_id) -> Result<u32 /*speakers*/, String>`, que se lanza automáticamente al terminar la grabación si los modelos están presentes y emite `diarization-progress`)
- Test: `assign.rs`

**Interfaces:**
- Produces: `struct Turn { start: f64, end: f64, speaker: u32 }`; `struct DiarizationResult { turns: Vec<Turn>, centroids: HashMap<u32, Vec<f32>> }` (el embedding promedio, normalizado L2, de cada hablante; lo consume la Tarea 13); `pub fn assign_speakers(segments: &[(String /*id*/, f64, f64)], turns: &[Turn]) -> Vec<(String, String /*"Hablante N"*/)>`, que asigna a cada segmento "Otros" el turno con mayor solapamiento y renumera a los hablantes por orden de aparición desde 1. Los segmentos "Yo" no se tocan.

- [ ] **Step 1:** Tests: `assigns_max_overlap`, `renumbers_by_first_appearance` (los ids 7 y 2 → "Hablante 1" y "Hablante 2"), `no_overlap_keeps_otros`, `yo_segments_untouched`.
- [ ] **Step 2–4:** FAIL → implementar `assign` y `engine` (`spawn_blocking`) → PASS.
- [ ] **Step 5:** Verificación manual con una grabación sintética de 2 o 3 voces (TTS). Anotar el resultado.
- [ ] **Step 6:** Commit: `feat(diarization): label remote speakers after recording`.

### Task 12: Renombrar hablantes con los invitados

**Files:**
- Modify: `frontend/src-tauri/src/database/repositories/transcript.rs` (`rename_speaker(meeting_id, from, to) -> u64`), comandos `rename_speaker` y `get_meeting_attendees`
- Modify: la vista de detalle de reunión (`frontend/src/components/MeetingDetails/`): al hacer clic en una etiqueta se abre un menú con los invitados y texto libre
- Test: repositorio (Rust) y `frontend/tests/components/rename-speaker.test.tsx`

- Produces: `rename_speaker(meeting_id, from, to, attendee_email: Option<String>)`. Si viene `attendee_email`, también llama a `voice_profiles::learn` (Tarea 13) con el centroide de ese hablante, guardado en la tabla `meeting_speakers` (Tarea 13).

- [ ] **Step 1:** Tests: `rename_updates_only_that_meeting_and_label`; en bun, `choosing attendee calls rename_speaker`.
- [ ] **Step 2–4:** FAIL → implementar → PASS.
- [ ] **Step 5:** Commit: `feat(transcript): rename speakers to attendees`.

---

## FASE 3 — Reconocimiento automático de invitados por voz

### Task 13: Perfiles de voz y asignación automática

**Files:**
- Create: `frontend/src-tauri/src/audio/diarization/voice_profiles.rs`
- Create migración: `frontend/src-tauri/migrations/20261217000001_voice_profiles.sql`:
  `CREATE TABLE voice_profiles (email TEXT PRIMARY KEY, display_name TEXT, embedding BLOB NOT NULL, samples INTEGER NOT NULL, updated_at TEXT NOT NULL);` y
  `CREATE TABLE meeting_speakers (meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE, label TEXT NOT NULL, embedding BLOB NOT NULL, PRIMARY KEY (meeting_id, label));`
- Modify: `diarization/mod.rs` (tras `assign_speakers`, guardar los centroides en `meeting_speakers` y ejecutar `match_attendees`), `CalendarSettings.tsx` (sección "Perfiles de voz": lista y botón "Borrar todos" / borrar uno), comandos `list_voice_profiles`, `delete_voice_profile(email)` y `delete_all_voice_profiles`
- Test: `voice_profiles.rs` (`#[cfg(test)]`, sqlite en memoria)

**Interfaces:**
- Consumes: `DiarizationResult.centroids` (Tarea 11), `meeting_attendees` (Tarea 8), `rename_speaker` (Tarea 12).
- Produces:
  - `pub const MATCH_THRESHOLD: f32 = 0.70;` y `pub const MATCH_MARGIN: f32 = 0.05;`
  - `pub fn cosine(a: &[f32], b: &[f32]) -> f32`
  - `pub fn match_attendees(speakers: &HashMap<String /*"Hablante N"*/, Vec<f32>>, candidates: &[(String /*email*/, String /*nombre*/, Vec<f32>)]) -> HashMap<String /*"Hablante N"*/, String /*nombre*/>`: asignación uno a uno de forma voraz, en orden de similitud descendente. Un par solo se acepta si la similitud es ≥ `MATCH_THRESHOLD` y supera por al menos `MATCH_MARGIN` a la segunda mejor opción de ese hablante.
  - `pub async fn learn(pool, email: &str, name: &str, embedding: &[f32])`: el perfil nuevo se crea con `samples=1`; si ya existe, se actualiza con un promedio móvil `(e*n + x)/(n+1)`, se renormaliza en L2 y `samples` se limita a 20.
  - Los candidatos son solo los invitados de esa reunión que tienen perfil y no son el usuario. Las etiquetas que se renombran en la base de datos pasan por el mismo `rename_speaker`.

- [ ] **Step 1:** Tests:
  - `cosine_identical_is_one`, `cosine_orthogonal_is_zero`.
  - `matches_above_threshold`: Hablante 1 ≈ Ana (0.9) → "Ana".
  - `below_threshold_stays_unnamed`: 0.6 → no se asigna.
  - `ambiguous_margin_stays_unnamed`: Ana 0.80 y Beto 0.78 para el mismo hablante → no se asigna.
  - `one_to_one`: dos hablantes parecidos a Ana → solo el mejor se llama Ana.
  - `only_meeting_attendees_considered`: un perfil de alguien que no fue invitado nunca se usa.
  - `learn_creates_then_averages`: dos llamadas → `samples=2` y un embedding normalizado igual al promedio.
  - `delete_all_removes_profiles`.
- [ ] **Step 2:** `cargo test --lib audio::diarization::voice_profiles` → FAIL.
- [ ] **Step 3:** Implementar. Los embeddings se guardan como BLOB `f32` little-endian. Los logs solo registran conteos, nunca nombres ni emails.
- [ ] **Step 4:** Tests → PASS.
- [ ] **Step 5:** Verificación manual con voces sintéticas (TTS):
  - Reunión A: asignar "Hablante 1 → Ana" a mano.
  - Reunión B con Ana invitada: debe salir "Ana" automáticamente.
  - Reunión C sin Ana invitada: debe salir "Hablante N".
  - Borrar los perfiles en Ajustes y repetir B: debe salir "Hablante N".
- [ ] **Step 6:** Commit: `feat(diarization): recognize attendees by voice profile`.
