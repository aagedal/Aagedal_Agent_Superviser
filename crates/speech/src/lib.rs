//! Local cross-platform speech transcription (Whisper + Parakeet V3), Silero VAD silence
//! filtering, pure-Rust audio decoding/resampling, and live meeting audio capture.

pub mod capture;
pub mod catalog;
pub mod chimes;
pub mod coreml_parakeet;
pub mod coreml_whisper;
pub mod decode;
pub mod detect;
pub mod diarize;
pub mod dsp;
pub mod engine;
pub mod playback;

pub use capture::{
    CaptureMeters, CaptureSource, CapturedChunk, InputDeviceInfo, LiveCapture, list_input_devices,
    system_audio_supported,
};
pub use playback::{AudioPlayer, PlaybackState};
pub use chimes::{ChimeKind, play_chime, synthesize_chime};
pub use catalog::{
    BUNDLED_SILERO_VAD_V4, COHERE_TRANSCRIBE_2_ID, COHERE_TRANSCRIBE_2_LANGUAGES,
    COHERE_TRANSCRIBE_2_NANO_ID, DiscoveredSpeechModel, KB_WHISPER_LANGUAGES,
    KB_WHISPER_LARGE_Q5_COREML_ID, KB_WHISPER_LARGE_Q5_ID, KB_WHISPER_MEDIUM_Q5_COREML_ID,
    KB_WHISPER_MEDIUM_Q5_ID, KB_WHISPER_SMALL_Q5_COREML_ID, KB_WHISPER_SMALL_Q5_ID, LANGUAGES,
    LanguageOption, MISKAL_EN_LM_ID, ModelArtifact, NB_WHISPER_LANGUAGES,
    NB_WHISPER_LARGE_Q5_COREML_ID, NB_WHISPER_LARGE_Q5_ID, NB_WHISPER_LARGE_VERBATIM_Q5_COREML_ID,
    NB_WHISPER_LARGE_VERBATIM_Q5_ID, NB_WHISPER_MEDIUM_Q5_COREML_ID, NB_WHISPER_MEDIUM_Q5_ID,
    NB_WHISPER_SMALL_Q5_COREML_ID, NB_WHISPER_SMALL_Q5_ID,
    PARAKEET_V3_COREML_ID, PARAKEET_V3_ID, PARAKEET_V3_LANGUAGES, ResolvedSpeechModel,
    SILERO_VAD_ID, SILERO_VAD_SPEC, SPEECH_MODELS, SpeechBackend, SpeechDownloadProgress,
    SpeechModelSource, SpeechModelSpec, SpeechRunner, VOXTRAL_MINI_4B_REALTIME_LANGUAGES,
    VOXTRAL_MINI_4B_REALTIME_Q4_ID, VOXTRAL_MINI_4B_REALTIME_Q5_ID,
    VOXTRAL_MINI_4B_REALTIME_Q8_ID, WHISPER_ALL_LANGUAGES,
    WHISPER_BASE_COREML_ID, WHISPER_MEDIUM_Q5_COREML_ID, WHISPER_SMALL_Q5_COREML_ID,
    WHISPER_TURBO_Q5_COREML_ID, WHISPER_TURBO_Q5_ID, delete_model,
    discover_external_speech_models, discover_external_speech_models_in, download_model,
    ensure_bundled_silero_vad, external_speech_model_dirs, extract_mlmodelc_zip, find_language,
    find_model, language_label, models_for_language, models_for_language_and_runner,
};
pub use coreml_whisper::{
    WhisperCoreMlLayout, WhisperCoreMlModel, WhisperServerInfo, expected_coreml_encoder_path,
    resolve_whisper_server,
};
pub use decode::{
    DecodedAudio, DecodedStereoAudio, SUPPORTED_AUDIO_EXTENSIONS, StreamingWavWriter,
    TARGET_SAMPLE_RATE, decode_audio_file_to_16k_mono, decode_wav_stereo_16k,
    downmix_interleaved_to_mono, is_supported_audio_file, resample_linear, resample_mono_f32,
    write_wav_16k_mono,
};
pub use detect::{
    CallStartDetector, detect_active_call_app, detect_call_app_from_process_names,
};
pub use diarize::{DiarizationConfig, DiarizationSummary, diarize_segments};
pub use dsp::{AcousticEchoCanceller, normalize_speech_chunk};
pub use engine::{
    FileTranscription, LiveChannelStream, LoadedSpeechModel, SpeakerChannel, SpeechModelLoadTarget,
    TranscriptSegment, TranscriptionConfig, build_vad, clean_transcript_text, format_timestamp,
    merge_continuation_segments, merge_into_paragraphs,
};
