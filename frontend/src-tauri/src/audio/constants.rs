/// Supported audio file extensions for import and retranscription.
///
/// Includes native Symphonia formats (MP4, M4A, WAV, MP3, FLAC, OGG, AAC)
/// and FFmpeg-backed formats (MKV, WebM, WMA).
pub const AUDIO_EXTENSIONS: &[&str] = &[
    "mp4", "m4a", "wav", "mp3", "flac", "ogg", "aac", "mkv", "webm", "wma"
];

/// System audio alone (16 kHz mono WAV), saved beside the mixed recording to tell
/// remote speakers apart later. It is never the meeting's recording.
pub const SYSTEM_TRACK_FILE: &str = "system_16k.wav";
