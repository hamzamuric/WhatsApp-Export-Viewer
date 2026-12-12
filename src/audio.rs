//! Voice-note playback: pure-Rust Ogg/Opus decoding and a small `cpal`
//! output engine (macOS, Windows, Linux). Independent of the UI.

use std::{
    collections::HashMap,
    io::Cursor,
    sync::{Arc, Mutex, MutexGuard, OnceLock, mpsc},
    time::Duration,
};

use cpal::{
    FromSample, SampleFormat, SizedSample,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use opus_decoder::OpusDecoder;

/// Opus always decodes at 48 kHz here.
const OPUS_RATE: u32 = 48_000;
/// Longest Opus frame (120 ms) in samples per channel at 48 kHz.
const MAX_FRAME: usize = 5760;

// ---------------------------------------------------------------- clips ----

/// Decoded audio, interleaved f32.
pub struct Clip {
    pub channels: usize,
    pub rate: u32,
    pub samples: Vec<f32>,
}

impl Clip {
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels.max(1)
    }

    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.frames() as f64 / self.rate as f64)
    }
}

struct OpusHead {
    channels: usize,
    pre_skip: usize,
    gain_q8: i16,
    mapping_family: u8,
}

fn parse_head(data: &[u8]) -> Option<OpusHead> {
    if data.len() < 19 || &data[..8] != b"OpusHead" {
        return None;
    }
    Some(OpusHead {
        channels: data[9] as usize,
        pre_skip: u16::from_le_bytes([data[10], data[11]]) as usize,
        gain_q8: i16::from_le_bytes([data[16], data[17]]),
        mapping_family: data[18],
    })
}

fn extension(file: &str) -> String {
    file.rsplit('.').next().unwrap_or("").to_ascii_lowercase()
}

/// Whether the file name looks like an Ogg Opus voice note.
pub fn is_opus(file: &str) -> bool {
    extension(file) == "opus"
}

/// Audio formats that can be played in the app.
pub fn is_playable(file: &str) -> bool {
    matches!(
        extension(file).as_str(),
        "opus" | "ogg" | "oga" | "mp3" | "m4a" | "aac" | "wav" | "flac"
    )
}

/// Ogg files can hold Opus or Vorbis; look at the stream header.
fn is_opus_stream(bytes: &[u8]) -> bool {
    bytes.windows(8).take(512).any(|w| w == b"OpusHead")
}

/// Decodes any supported audio file (voice notes, mp3, m4a, wav, flac, ogg…).
pub fn decode_any(bytes: &[u8], file: &str) -> Result<Clip, String> {
    if is_opus(file) || is_opus_stream(bytes) {
        decode_opus(bytes)
    } else {
        decode_symphonia(bytes, file)
    }
}

/// Length without decoding, when the file header says it.
pub fn duration_hint(bytes: &[u8], file: &str) -> Option<Duration> {
    if is_opus(file) || is_opus_stream(bytes) {
        return opus_duration(bytes);
    }
    let probed = probe(bytes, file).ok()?;
    let track = probed.format.default_track()?;
    let rate = track.codec_params.sample_rate?;
    let frames = track.codec_params.n_frames?;
    Some(Duration::from_secs_f64(frames as f64 / rate as f64))
}

fn probe(bytes: &[u8], file: &str) -> Result<symphonia::core::probe::ProbeResult, String> {
    use symphonia::core::{
        formats::FormatOptions, io::MediaSourceStream, meta::MetadataOptions, probe::Hint,
    };
    let source = MediaSourceStream::new(Box::new(Cursor::new(bytes.to_vec())), Default::default());
    let mut hint = Hint::new();
    hint.with_extension(&extension(file));
    symphonia::default::get_probe()
        .format(&hint, source, &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| format!("unsupported audio: {e}"))
}

fn decode_symphonia(bytes: &[u8], file: &str) -> Result<Clip, String> {
    use symphonia::core::{
        audio::SampleBuffer,
        codecs::{CODEC_TYPE_NULL, DecoderOptions},
        errors::Error as SymError,
    };

    let mut format = probe(bytes, file)?.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or("no audio track")?;
    let track_id = track.id;
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("unsupported codec: {e}"))?;

    let mut samples: Vec<f32> = Vec::new();
    let (mut channels, mut rate) = (0usize, 0u32);

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            // End of stream (symphonia reports it as an I/O error) or a damaged tail.
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(decoded) => {
                let spec = *decoded.spec();
                let mut buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
                buf.copy_interleaved_ref(decoded);
                channels = spec.channels.count();
                rate = spec.rate;
                samples.extend_from_slice(buf.samples());
            }
            // Skip a corrupt packet.
            Err(SymError::DecodeError(_)) => continue,
            Err(_) => break,
        }
    }

    if samples.is_empty() || channels == 0 || rate == 0 {
        return Err("no audio decoded".into());
    }
    Ok(Clip { channels, rate, samples })
}

/// Duration of an Ogg Opus file without decoding it (last page's granule
/// position minus the pre-skip, at 48 kHz).
pub fn opus_duration(bytes: &[u8]) -> Option<Duration> {
    let head_at = bytes.windows(8).take(512).position(|w| w == b"OpusHead")?;
    let head = parse_head(&bytes[head_at..])?;
    let last_page = bytes.windows(4).rposition(|w| w == b"OggS")?;
    let granule = u64::from_le_bytes(bytes.get(last_page + 6..last_page + 14)?.try_into().ok()?);
    // All-ones means "no packet finishes on this page".
    if granule == u64::MAX {
        return None;
    }
    let frames = granule.checked_sub(head.pre_skip as u64)?;
    Some(Duration::from_secs_f64(frames as f64 / OPUS_RATE as f64))
}

/// Decodes a mono/stereo Ogg Opus file (WhatsApp voice notes).
pub fn decode_opus(bytes: &[u8]) -> Result<Clip, String> {
    let mut reader = ogg::PacketReader::new(Cursor::new(bytes));

    let first = reader
        .read_packet()
        .map_err(|e| format!("not an Ogg file: {e}"))?
        .ok_or("empty file")?;
    let head = parse_head(&first.data).ok_or("not an Opus stream")?;
    if head.mapping_family != 0 || !(1..=2).contains(&head.channels) {
        return Err("unsupported Opus channel layout".into());
    }
    let ch = head.channels;

    let mut decoder = OpusDecoder::new(OPUS_RATE, ch).map_err(|e| format!("decoder: {e:?}"))?;
    let mut frame = vec![0f32; MAX_FRAME * ch];
    let mut samples: Vec<f32> = Vec::new();
    let mut last_granule: Option<u64> = None;

    loop {
        let packet = match reader.read_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            // A damaged tail still leaves the earlier audio playable.
            Err(_) if !samples.is_empty() => break,
            Err(e) => return Err(format!("read error: {e}")),
        };
        if packet.data.starts_with(b"OpusTags") {
            continue;
        }
        // A corrupt packet is skipped rather than failing the whole note.
        if let Ok(n) = decoder.decode_float(&packet.data, &mut frame, false) {
            samples.extend_from_slice(&frame[..n * ch]);
        }
        let g = packet.absgp_page();
        if g != u64::MAX && g != 0 {
            last_granule = Some(g);
        }
    }

    // Drop the encoder delay at the start and any padding past the final granule.
    let skip = (head.pre_skip * ch).min(samples.len());
    samples.drain(..skip);
    if let Some(g) = last_granule {
        let valid = (g as usize).saturating_sub(head.pre_skip) * ch;
        samples.truncate(valid.min(samples.len()));
    }

    if head.gain_q8 != 0 {
        let gain = 10f32.powf(head.gain_q8 as f32 / 256.0 / 20.0);
        samples.iter_mut().for_each(|s| *s *= gain);
    }

    if samples.is_empty() {
        return Err("no audio decoded".into());
    }
    Ok(Clip { channels: ch, rate: OPUS_RATE, samples })
}

// -------------------------------------------------------------- mixing ----

/// What is loaded in the output and how far it has played.
#[derive(Default)]
struct Playback {
    key: Option<String>,
    clip: Option<Arc<Clip>>,
    /// Position in source frames.
    pos: f64,
    playing: bool,
}

/// Fills `out` (interleaved, `out_ch` channels at `out_rate`) from the clip,
/// resampling linearly. Advances `pb.pos`; stops at the end of the clip.
fn render(pb: &mut Playback, out: &mut [f32], out_ch: usize, out_rate: u32) {
    out.fill(0.0);
    let Some(clip) = pb.clip.clone() else { return };
    if !pb.playing || out_ch == 0 {
        return;
    }
    let frames = clip.frames();
    let step = clip.rate as f64 / out_rate as f64;
    let src_ch = clip.channels;

    for frame in out.chunks_mut(out_ch) {
        let i0 = pb.pos as usize;
        if i0 >= frames {
            pb.playing = false;
            pb.pos = frames as f64;
            return;
        }
        let i1 = (i0 + 1).min(frames - 1);
        let t = (pb.pos - i0 as f64) as f32;
        let sample = |i: usize, c: usize| clip.samples[i * src_ch + c];
        let lerp = |c: usize| sample(i0, c) + (sample(i1, c) - sample(i0, c)) * t;

        for (c, slot) in frame.iter_mut().enumerate() {
            *slot = if src_ch == 1 {
                lerp(0)
            } else if out_ch == 1 {
                (lerp(0) + lerp(1)) * 0.5
            } else {
                lerp(c.min(src_ch - 1))
            };
        }
        pb.pos += step;
    }
}

// -------------------------------------------------------------- engine ----

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub key: Option<String>,
    pub playing: bool,
    pub position: Duration,
    pub duration: Duration,
}

impl Snapshot {
    /// Played to the end and stopped.
    pub fn finished(&self) -> bool {
        !self.playing && !self.duration.is_zero() && self.position + Duration::from_millis(50) >= self.duration
    }
}

/// Handle to the (single) audio output. Only one clip plays at a time.
pub struct Engine {
    state: Arc<Mutex<Playback>>,
}

static ENGINE: OnceLock<Result<Engine, String>> = OnceLock::new();

/// Opens the default output device on first use.
pub fn engine() -> Result<&'static Engine, String> {
    ENGINE.get_or_init(Engine::start).as_ref().map_err(Clone::clone)
}

/// Whether something is playing right now (never opens the device).
pub fn is_playing() -> bool {
    matches!(ENGINE.get(), Some(Ok(e)) if e.lock().playing)
}

impl Engine {
    fn start() -> Result<Engine, String> {
        let state = Arc::new(Mutex::new(Playback::default()));
        let (tx, rx) = mpsc::channel::<Result<(), String>>();

        // The stream is not `Send` on every platform, so a dedicated thread
        // owns it for the lifetime of the process.
        let shared = state.clone();
        std::thread::Builder::new()
            .name("wev-audio".into())
            .spawn(move || match open_stream(shared) {
                Ok(stream) => {
                    let _ = tx.send(Ok(()));
                    let _keep_alive = stream;
                    loop {
                        std::thread::park();
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
            })
            .map_err(|e| e.to_string())?;

        rx.recv().map_err(|e| e.to_string())??;
        Ok(Engine { state })
    }

    fn lock(&self) -> MutexGuard<'_, Playback> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Replaces whatever is loaded; starts playing from the beginning if asked.
    pub fn load(&self, key: &str, clip: Arc<Clip>, play: bool) {
        let mut pb = self.lock();
        pb.key = Some(key.to_string());
        pb.clip = Some(clip);
        pb.pos = 0.0;
        pb.playing = play;
    }

    pub fn pause(&self) {
        self.lock().playing = false;
    }

    /// Unloads the current note (the player bar's close button).
    pub fn stop(&self) {
        *self.lock() = Playback::default();
    }

    /// Resumes; restarts from the beginning if the clip had finished.
    pub fn resume(&self) {
        let mut pb = self.lock();
        let Some(clip) = pb.clip.clone() else { return };
        if pb.pos >= clip.frames() as f64 {
            pb.pos = 0.0;
        }
        pb.playing = true;
    }

    /// Jumps to `fraction` (0..=1) of the loaded clip.
    pub fn seek_fraction(&self, fraction: f32) {
        let mut pb = self.lock();
        let Some(clip) = pb.clip.clone() else { return };
        let frames = clip.frames() as f64;
        pb.pos = (fraction.clamp(0.0, 1.0) as f64 * frames).min(frames - 1.0).max(0.0);
    }

    pub fn snapshot(&self) -> Snapshot {
        let pb = self.lock();
        match &pb.clip {
            Some(clip) => Snapshot {
                key: pb.key.clone(),
                playing: pb.playing,
                position: Duration::from_secs_f64(pb.pos / clip.rate as f64),
                duration: clip.duration(),
            },
            None => Snapshot::default(),
        }
    }
}

// ------------------------------------------------------------- library ----

/// Decoding a voice note takes a moment, so it happens on a worker thread.
enum Slot {
    Loading,
    Ready(Arc<Clip>),
    Failed,
}

#[derive(Default)]
struct Library {
    slots: HashMap<String, Slot>,
    /// Note to start as soon as it has been decoded.
    autoplay: Option<String>,
}

static LIBRARY: OnceLock<Mutex<Library>> = OnceLock::new();

fn library() -> MutexGuard<'static, Library> {
    LIBRARY
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceStatus {
    NotLoaded,
    Loading,
    Ready,
    Failed,
}

pub fn status(key: &str) -> VoiceStatus {
    match library().slots.get(key) {
        None => VoiceStatus::NotLoaded,
        Some(Slot::Loading) => VoiceStatus::Loading,
        Some(Slot::Ready(_)) => VoiceStatus::Ready,
        Some(Slot::Failed) => VoiceStatus::Failed,
    }
}

/// Whether a decode is running (the UI keeps refreshing while this is true).
pub fn is_loading() -> bool {
    library().slots.values().any(|s| matches!(s, Slot::Loading))
}

/// State of the output, without opening the device.
pub fn snapshot() -> Option<Snapshot> {
    match ENGINE.get() {
        Some(Ok(e)) => Some(e.snapshot()),
        _ => None,
    }
}

/// Play button: toggles pause/resume for the note that is loaded, otherwise
/// decodes `key` (reading its bytes with `fetch` on a worker thread) and
/// plays it as soon as it is ready. Starting a note stops the previous one.
pub fn toggle(
    key: &str,
    file: &str,
    fetch: impl FnOnce() -> Result<Vec<u8>, String> + Send + 'static,
) -> Result<(), String> {
    let engine = engine()?;
    let snap = engine.snapshot();

    if snap.key.as_deref() == Some(key) {
        if snap.playing {
            engine.pause();
        } else {
            engine.resume();
        }
        return Ok(());
    }

    let mut lib = library();
    match lib.slots.get(key) {
        Some(Slot::Ready(clip)) => {
            engine.load(key, clip.clone(), true);
            lib.autoplay = None;
        }
        Some(Slot::Loading) => {
            // Press again while loading: cancel / re-arm the autoplay.
            lib.autoplay = if lib.autoplay.as_deref() == Some(key) { None } else { Some(key.to_string()) };
        }
        _ => {
            lib.slots.insert(key.to_string(), Slot::Loading);
            lib.autoplay = Some(key.to_string());
            let key = key.to_string();
            let file = file.to_string();
            std::thread::spawn(move || {
                let result = fetch().and_then(|bytes| decode_any(&bytes, &file)).map(Arc::new);
                let mut lib = library();
                match result {
                    Ok(clip) => {
                        lib.slots.insert(key.clone(), Slot::Ready(clip.clone()));
                        if lib.autoplay.as_deref() == Some(key.as_str()) {
                            lib.autoplay = None;
                            if let Ok(engine) = self::engine() {
                                engine.load(&key, clip, true);
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("wev: cannot play {key}: {e}");
                        lib.slots.insert(key.clone(), Slot::Failed);
                        if lib.autoplay.as_deref() == Some(key.as_str()) {
                            lib.autoplay = None;
                        }
                    }
                }
            });
        }
    }
    Ok(())
}

/// Pause/resume whatever is loaded (player bar).
pub fn toggle_current() {
    if let Some(Ok(engine)) = ENGINE.get() {
        if engine.snapshot().playing {
            engine.pause();
        } else {
            engine.resume();
        }
    }
}

/// Seeks whatever is loaded (player bar).
pub fn seek_current(fraction: f32) {
    if let Some(Ok(engine)) = ENGINE.get() {
        engine.seek_fraction(fraction);
    }
}

/// Stops and unloads the current note, and cancels a pending autoplay.
pub fn stop() {
    library().autoplay = None;
    if let Some(Ok(engine)) = ENGINE.get() {
        engine.stop();
    }
}

/// Scrubbing: seeks the loaded note, or loads an already decoded one paused
/// at that position. Does nothing for notes that were never played.
pub fn seek(key: &str, fraction: f32) {
    let Ok(engine) = engine() else { return };
    if engine.snapshot().key.as_deref() != Some(key) {
        let clip = match library().slots.get(key) {
            Some(Slot::Ready(clip)) => clip.clone(),
            _ => return,
        };
        engine.load(key, clip, false);
    }
    engine.seek_fraction(fraction);
}

fn open_stream(state: Arc<Mutex<Playback>>) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or("no audio output device")?;
    let config = device.default_output_config().map_err(|e| e.to_string())?;
    let format = config.sample_format();
    let config: cpal::StreamConfig = config.into();

    let stream = match format {
        SampleFormat::F32 => build::<f32>(&device, config, state),
        SampleFormat::F64 => build::<f64>(&device, config, state),
        SampleFormat::I16 => build::<i16>(&device, config, state),
        SampleFormat::U16 => build::<u16>(&device, config, state),
        SampleFormat::I32 => build::<i32>(&device, config, state),
        other => Err(format!("unsupported sample format {other}")),
    }?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    state: Arc<Mutex<Playback>>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let out_ch = config.channels as usize;
    let out_rate = config.sample_rate;
    let mut scratch: Vec<f32> = Vec::new();

    device
        .build_output_stream(
            config,
            move |data: &mut [T], _| {
                scratch.resize(data.len(), 0.0);
                match state.try_lock() {
                    Ok(mut pb) => render(&mut pb, &mut scratch, out_ch, out_rate),
                    // The UI holds the lock for microseconds; skip one buffer.
                    Err(_) => scratch.fill(0.0),
                }
                for (dst, src) in data.iter_mut().zip(&scratch) {
                    *dst = T::from_sample(*src);
                }
            },
            |err| eprintln!("wev: audio stream error: {err}"),
            None,
        )
        .map_err(|e| e.to_string())
}

// --------------------------------------------------------------- tests ----

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(frames: usize, channels: usize, rate: u32) -> Arc<Clip> {
        let samples = (0..frames * channels).map(|i| (i / channels) as f32).collect();
        Arc::new(Clip { channels, rate, samples })
    }

    #[test]
    fn render_same_rate_mono_to_stereo() {
        let mut pb = Playback { clip: Some(ramp(10, 1, 48_000)), playing: true, ..Default::default() };
        let mut out = [0f32; 8];
        render(&mut pb, &mut out, 2, 48_000);
        assert_eq!(out, [0., 0., 1., 1., 2., 2., 3., 3.]);
        assert_eq!(pb.pos, 4.0);
    }

    #[test]
    fn render_resamples_and_stops_at_end() {
        // 24 kHz clip on a 48 kHz device: every source frame plays twice (interpolated).
        let mut pb = Playback { clip: Some(ramp(2, 1, 24_000)), playing: true, ..Default::default() };
        let mut out = [9f32; 8];
        render(&mut pb, &mut out, 1, 48_000);
        assert_eq!(&out[..3], &[0.0, 0.5, 1.0]);
        assert!(!pb.playing);
        assert_eq!(out[4], 0.0, "silence after the end");
    }

    #[test]
    fn render_paused_is_silent() {
        let mut pb = Playback { clip: Some(ramp(10, 1, 48_000)), playing: false, ..Default::default() };
        let mut out = [1f32; 4];
        render(&mut pb, &mut out, 1, 48_000);
        assert_eq!(out, [0.; 4]);
        assert_eq!(pb.pos, 0.0);
    }

    #[test]
    fn stereo_downmix() {
        let clip = Arc::new(Clip { channels: 2, rate: 48_000, samples: vec![1.0, 3.0, 1.0, 3.0] });
        let mut pb = Playback { clip: Some(clip), playing: true, ..Default::default() };
        let mut out = [0f32; 2];
        render(&mut pb, &mut out, 1, 48_000);
        assert_eq!(out, [2.0, 2.0]);
    }

    /// A 16-bit mono PCM WAV with `frames` samples.
    fn wav(frames: u32, rate: u32) -> Vec<u8> {
        let data_len = frames * 2;
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&(36 + data_len).to_le_bytes());
        v.extend_from_slice(b"WAVEfmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes()); // PCM
        v.extend_from_slice(&1u16.to_le_bytes()); // mono
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&(rate * 2).to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&16u16.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..frames {
            v.extend_from_slice(&(((i % 100) as i16 - 50) * 300).to_le_bytes());
        }
        v
    }

    #[test]
    fn decodes_wav_through_symphonia() {
        let bytes = wav(4000, 8000);
        let clip = decode_any(&bytes, "note.wav").expect("wav decodes");
        assert_eq!((clip.channels, clip.rate, clip.frames()), (1, 8000, 4000));
        assert_eq!(duration_hint(&bytes, "note.wav"), Some(Duration::from_millis(500)));
        assert!(is_playable("x.MP3") && is_playable("x.m4a") && !is_playable("x.amr"));
        assert!(decode_any(b"garbage", "x.mp3").is_err());
    }

    #[test]
    fn finished_snapshot() {
        let s = |playing, pos, dur| Snapshot {
            key: Some("k".into()),
            playing,
            position: Duration::from_secs(pos),
            duration: Duration::from_secs(dur),
        };
        assert!(s(false, 10, 10).finished());
        assert!(!s(true, 10, 10).finished());
        assert!(!s(false, 4, 10).finished());
    }

    #[test]
    fn opus_detection() {
        assert!(is_opus("00000020-AUDIO-2026.opus"));
        assert!(is_opus("x.OPUS"));
        assert!(!is_opus("x.mp3"));
        assert!(decode_opus(b"not ogg at all").is_err());
        assert!(opus_duration(b"nope").is_none());
    }

    /// Decodes the real voice notes from the example zip when present.
    #[test]
    fn decodes_example_voice_notes() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for p in rd.flatten().map(|e| e.path()) {
            if p.extension().and_then(|e| e.to_str()) != Some("zip") {
                continue;
            }
            let file = std::fs::File::open(&p).unwrap();
            let mut zip = zip::ZipArchive::new(file).unwrap();
            let mut n = 0;
            for i in 0..zip.len() {
                let mut entry = zip.by_index(i).unwrap();
                let name = entry.name().unwrap().to_string();
                if !is_opus(&name) {
                    continue;
                }
                let mut bytes = Vec::new();
                std::io::Read::read_to_end(&mut entry, &mut bytes).unwrap();

                let t0 = std::time::Instant::now();
                let clip = decode_opus(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
                let took = t0.elapsed();
                let header = opus_duration(&bytes).expect("header duration");
                let diff = (clip.duration().as_secs_f64() - header.as_secs_f64()).abs();
                let rms = (clip.samples.iter().map(|s| s * s).sum::<f32>() / clip.samples.len() as f32).sqrt();
                let peak = clip.samples.iter().fold(0f32, |m, s| m.max(s.abs()));
                eprintln!(
                    "{name}: {:.2}s (header {:.2}s) ch={} rms={rms:.4} peak={peak:.3} decoded in {took:?}",
                    clip.duration().as_secs_f64(),
                    header.as_secs_f64(),
                    clip.channels
                );
                assert!(diff < 0.05, "duration mismatch for {name}");
                assert!(rms > 0.001 && peak <= 1.5, "implausible audio for {name}");
                n += 1;
            }
            assert!(n > 0, "example zip should contain voice notes");
        }
    }
}
