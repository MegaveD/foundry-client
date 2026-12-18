//! Интеграционные тесты сжатия аудио (mp3/wav → ogg/opus) и связи с манифестом.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use fc_master::assets::build_manifest;
use fc_master::media::{compress_audio, ffmpeg_version, media_stats, CompressOptions, OPT_DIR};

/// Сгенерировать валидный PCM WAV-файл (стерео 44100 Гц, 16-бит, `secs` секунд).
fn make_wav(secs: u32) -> Vec<u8> {
    let sample_rate: u32 = 44100;
    let channels: u16 = 2;
    let bits: u16 = 16;
    let num_samples = sample_rate * secs;
    let data_len = num_samples * channels as u32 * (bits as u32 / 8);
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * channels as u32 * (bits as u32 / 8)).to_le_bytes());
    out.extend_from_slice(&(channels * (bits / 8)).to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..num_samples {
        // Простая синусоида 440 Гц.
        let t = i as f32 / sample_rate as f32;
        let v = ((t * 440.0 * std::f32::consts::TAU).sin() * 12000.0) as i16;
        out.extend_from_slice(&v.to_le_bytes());
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

#[test]
fn compress_wav_to_opus_and_manifest_links_it() {
    if ffmpeg_version(None).is_err() {
        // Если на CI/другой машине нет ffmpeg в PATH, тест пропускаем.
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let audio_dir = dir.path().join("Data").join("modules").join("demo").join("audio");
    std::fs::create_dir_all(&audio_dir).unwrap();
    let wav_path = audio_dir.join("theme.wav");
    let wav_bytes = make_wav(2); // ~352 КБ
    std::fs::write(&wav_path, &wav_bytes).unwrap();

    let st_before = media_stats(dir.path(), 100 * 1024).unwrap();
    assert_eq!(st_before.source_files, 1);
    assert_eq!(st_before.compressible_files, 1);
    assert_eq!(st_before.optimized_files, 0);

    let cancel = Arc::new(AtomicBool::new(false));
    let opts = CompressOptions {
        ffmpeg_path: None,
        bitrate_kbps: 64,
        min_size_bytes: 100 * 1024,
        concurrency: 1,
    };
    let p1 = compress_audio(dir.path(), opts.clone(), cancel.clone(), |_| {}).unwrap();
    assert_eq!(p1.total_files, 1);
    assert_eq!(p1.compressed_files, 1);
    assert_eq!(p1.errors, 0);
    assert!(p1.opt_bytes > 0 && p1.opt_bytes < wav_bytes.len() as u64 / 4);

    // Оригинал не тронут, а сжатый файл — валидный Ogg.
    assert_eq!(std::fs::metadata(&wav_path).unwrap().len(), wav_bytes.len() as u64);
    let ogg_path = dir.path().join("Data").join(OPT_DIR).join("modules/demo/audio/theme.wav.ogg");
    let ogg_bytes = std::fs::read(&ogg_path).unwrap();
    assert!(ogg_bytes.starts_with(b"OggS"));

    // Манифест содержит 1 запись (не дублирует fc-media-opt) с заполненным opt_path.
    let manifest = build_manifest(dir.path(), None).unwrap();
    assert_eq!(manifest.entries.len(), 1);
    let e = &manifest.entries[0];
    assert_eq!(e.path, "modules/demo/audio/theme.wav");
    assert!(e.is_optimized());
    assert_eq!(e.opt_path.as_deref(), Some("fc-media-opt/modules/demo/audio/theme.wav.ogg"));
    assert_eq!(e.effective_size(), ogg_bytes.len() as u64);

    // Повторный проход пропускает уже сжатый файл.
    let p2 = compress_audio(dir.path(), opts, cancel, |_| {}).unwrap();
    assert_eq!(p2.compressed_files, 0);
    assert_eq!(p2.skipped_files, 1);
}
