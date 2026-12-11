//! AAC in MPEG-4 (the movie's audio track and AAC Audio `.m4a`) carries its encoder delay as the
//! audio edit's media time and every access unit in one `roll` sample group of distance -1, and our
//! own decoder, dropping that delay, hears a click on the very sample it was placed on, for a whole
//! sequence and a trimmed range. Other audio (PCM, FLAC-in-MP4, raw ADTS) gets no sample group.
//!
//! With `FILMCRAFT_M10_OUT=<dir>` set, the AAC cases also leave `<dir>/<case>/export.<ext>` and
//! `<dir>/<case>/expected.json` for the M10 player check.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use filmcraft_export::{AudioCodec, AudioSettings, ExportSettings, Format, Multiplexer, Progress, SampleFormat, export, write_wav};
use filmcraft_isobmff::{CodecConfig, FourCc, Mp4File, Track};
use filmcraft_media::generators::GeneratorSource;
use filmcraft_media::{Generator, MediaSource};
use filmcraft_project::{ItemId, ItemKind, Label, MediaClip, MediaRef, Project, SequenceSettings, TrackKind};
use filmcraft_render::SourceMap;
use filmcraft_time::{FrameRate, TICKS_PER_SECOND, Tick, TimeRange};

const RATE: u32 = 48_000;
/// Source frames of the one-sample clicks: off the 1024-sample AAC grid, and at least 2400 frames
/// inside both the whole sequence and the trimmed range.
const CLICKS: [u64; 2] = [4801, 30_011];
/// The trimmed range starts one 24 fps sequence frame in: 2000 samples.
const TRIM_START: u64 = 2000;

/// A scratch directory under the system temp dir, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("fc-aac-priming-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Scratch(d)
    }
    fn path(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().to_string()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A 64×36 24 fps sequence, one second long: a matte, and a 48 kHz 16-bit stereo WAV that is
/// silent but for full-scale (0.9) one-sample clicks on both channels at [`CLICKS`].
fn project(dir: &Scratch) -> (Arc<Project>, ItemId, SourceMap) {
    let mut p = Project::new("aac-priming");
    let r = FrameRate::FPS_24;
    let mut m = SourceMap::default();
    let mut add = |p: &mut Project, media: MediaRef, src: Arc<dyn MediaSource>| {
        let info = src.info().clone();
        let clip = MediaClip {
            media,
            info: info.clone(),
            interpret: Default::default(),
            mark_in: None,
            mark_out: None,
            markers: vec![],
            offline: false,
            proxy: None,
            proxy_made_from: None,
            identity: None,
            last_read: None,
        };
        let id = p.add_item(&info.name, Label::Iris, ItemKind::Media(Box::new(clip)), None);
        m.0.insert(id, src);
        id
    };
    let g = GeneratorSource::new(Generator::ColorMatte { color: [0.2, 0.4, 0.6, 1.0] }, 64, 36, r, Tick(2 * TICKS_PER_SECOND));
    let v = add(&mut p, MediaRef::Generator(g.generator.clone()), Arc::new(g) as Arc<dyn MediaSource>);

    let mut interleaved = vec![0.0f32; RATE as usize * 2];
    for c in CLICKS {
        interleaved[c as usize * 2] = 0.9;
        interleaved[c as usize * 2 + 1] = 0.9;
    }
    let wav = dir.path("clicks.wav");
    let bytes = write_wav(&interleaved, 2, RATE, SampleFormat::Int16).unwrap();
    std::fs::write(&wav, &bytes).unwrap();
    let src = filmcraft_codecs::open_bytes("clicks.wav", bytes.into()).unwrap();
    let a = add(&mut p, MediaRef::File { path: wav }, src);

    let seq = p.new_sequence("s", SequenceSettings { width: 64, height: 36, frame_rate: r, ..Default::default() }, 1, 1, None);
    let one_second = TimeRange::new(Tick::ZERO, r.tick_of(24));
    let vi = p.make_track_item(v, TrackKind::Video, Tick::ZERO, one_second, r).unwrap();
    let ai = p.make_track_item(a, TrackKind::Audio, Tick::ZERO, one_second, r).unwrap();
    let s = p.sequence_mut(seq).unwrap();
    s.video_tracks[0].items.push(vi);
    s.audio_tracks[0].items.push(ai);
    (Arc::new(p), seq, m)
}

/// The trimmed export range: from [`TRIM_START`] to the end of the sequence.
fn trimmed() -> TimeRange {
    let r = FrameRate::FPS_24;
    TimeRange::new(r.tick_of(1), r.tick_of(23))
}

fn open(path: &str) -> (Vec<u8>, Mp4File) {
    let bytes = std::fs::read(path).unwrap();
    let file = filmcraft_isobmff::open(bytes.clone()).unwrap();
    (bytes, file)
}

fn audio_track(file: &Mp4File) -> usize {
    file.tracks.iter().position(|t| t.kind == filmcraft_isobmff::TrackKind::Audio).expect("an audio track")
}

/// Frames where `x` peaks: at least half the loudest sample, and the loudest within 512 frames.
fn peaks(x: &[f32]) -> Vec<u64> {
    let top = x.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    let mut out = Vec::new();
    for (i, v) in x.iter().enumerate() {
        let window = &x[i.saturating_sub(512)..(i + 513).min(x.len())];
        if v.abs() >= top * 0.5 && window.iter().all(|w| w.abs() <= v.abs()) && out.last().is_none_or(|&l: &u64| i as u64 - l > 512) {
            out.push(i as u64);
        }
    }
    out
}

/// Check an AAC track in MPEG-4 and return (edit media time, peaks of our own decode on the output
/// timeline, roll group count).
fn check_aac_track(what: &str, bytes: &[u8], file: &Mp4File, start: u64) -> (i64, Vec<u64>, usize) {
    let ti = audio_track(file);
    let t: &Track = &file.tracks[ti];
    let CodecConfig::Aac(cfg) = &t.entries[0].codec else { panic!("{what}: not AAC: {:?}", t.entries[0].codec) };

    assert_eq!(t.edits.len(), 1, "{what}: one audio edit");
    let media_time = t.edits[0].media_time;
    assert!(media_time > 0, "{what}: the edit skips the encoder delay ({media_time})");

    let rolls: Vec<_> = t.sample_groups.iter().filter(|g| g.grouping_type == FourCc(*b"roll")).collect();
    assert_eq!((t.sample_groups.len(), rolls.len()), (1, 1), "{what}: exactly one sample group, `roll`");
    let g = rolls[0];
    assert_eq!(g.descriptions, vec![(-1i16).to_be_bytes().to_vec()], "{what}: one description, roll distance -1");
    assert!(g.runs.iter().all(|&(_, d)| d == 1), "{what}: every run on description 1");
    assert_eq!(g.runs.iter().map(|&(n, _)| u64::from(n)).sum::<u64>(), t.samples.len() as u64, "{what}: every sample in the group");

    let mut dec = craft_audio::aac::Decoder::new(&cfg.asc).unwrap();
    let mut pcm: Vec<Vec<f32>> = Vec::new();
    for i in 0..t.samples.len() {
        let out = dec.decode(&file.read_sample(bytes, ti, i).unwrap()).unwrap();
        pcm.resize(out.len(), Vec::new());
        pcm.iter_mut().zip(out).for_each(|(a, b)| a.extend(b));
    }
    assert_eq!(pcm.len(), 2, "{what}: stereo");
    let skip = usize::try_from(media_time).unwrap();
    let left = peaks(&pcm[0][skip..]);
    assert_eq!(left, peaks(&pcm[1][skip..]), "{what}: both channels click together");
    let expected: Vec<u64> = CLICKS.iter().filter(|&&c| c >= start + 2400).map(|c| c - start).collect();
    assert_eq!(left, expected, "{what}: each click sounds on its own output frame");
    (media_time, left, rolls.len())
}

/// Copy the export and its expectations to `$FILMCRAFT_M10_OUT/<case>/` when that is set.
fn m10_out(case: &str, path: &str, ext: &str, start: u64, media_time: i64, native: &[u64], rolls: usize) {
    let Some(root) = std::env::var_os("FILMCRAFT_M10_OUT").filter(|v| !v.is_empty()) else { return };
    let dir = Path::new(&root).join(case);
    std::fs::create_dir_all(&dir).unwrap();
    let file = format!("export.{ext}");
    std::fs::copy(path, dir.join(&file)).unwrap();
    let clicks: Vec<u64> = CLICKS.iter().filter(|&&c| c >= start + 2400).map(|c| c - start).collect();
    let expected = serde_json::json!({
        "case": case,
        "file": file,
        "rate": RATE,
        "clicks": clicks,
        "edit_media_time": media_time,
        "native_peaks": native,
        "roll_groups": rolls,
    });
    std::fs::write(dir.join("expected.json"), format!("{expected}\n")).unwrap();
}

#[test]
fn aac_in_mpeg4_has_a_roll_group_and_clicks_land_on_their_frames() {
    let _pool = crate::hold_frame_pool();
    let dir = Scratch::new("aac");
    let (p, seq, m) = project(&dir);
    for (case, format, ext, range) in [
        ("movie", Format::H264, "mp4", None),
        ("movie-trim", Format::H264, "mp4", Some(trimmed())),
        ("m4a", Format::Aac, "m4a", None),
        ("m4a-trim", Format::Aac, "m4a", Some(trimmed())),
    ] {
        let path = dir.path(&format!("{case}.{ext}"));
        let s = ExportSettings { format, path: path.clone(), range, ..Default::default() };
        assert_eq!((s.audio_codec(), s.extension()), (AudioCodec::Aac, ext), "{case}");
        export(&p, seq, &s, &m, &Progress::default()).unwrap();
        let start = if range.is_some() { TRIM_START } else { 0 };
        let (bytes, file) = open(&path);
        let (media_time, native, rolls) = check_aac_track(case, &bytes, &file, start);
        m10_out(case, &path, ext, start, media_time, &native, rolls);
    }
}

#[test]
fn pcm_flac_and_adts_audio_get_no_roll_group() {
    let _pool = crate::hold_frame_pool();
    let dir = Scratch::new("other");
    let (p, seq, m) = project(&dir);

    let flac = AudioSettings { codec: AudioCodec::Flac, bits: 24, ..Default::default() };
    for (name, format, audio, codec) in
        [("pcm.mov", Format::ProRes, AudioSettings::default(), AudioCodec::Pcm), ("flac.mp4", Format::H264, flac, AudioCodec::Flac)]
    {
        let path = dir.path(name);
        let s = ExportSettings { format, multiplexer: Multiplexer::Mp4, path: path.clone(), audio, ..Default::default() };
        assert_eq!(s.audio_codec(), codec, "{name}");
        export(&p, seq, &s, &m, &Progress::default()).unwrap();
        let (_, file) = open(&path);
        let t = &file.tracks[audio_track(&file)];
        assert!(t.sample_groups.is_empty(), "{name}: {:?}", t.sample_groups);
    }

    let path = dir.path("raw.aac");
    export(&p, seq, &ExportSettings { format: Format::Aac, path: path.clone(), ..Default::default() }, &m, &Progress::default()).unwrap();
    let b = std::fs::read(&path).unwrap();
    assert_eq!((b[0], b[1] & 0xF6), (0xFF, 0xF0), "ADTS sync word at 0");
    assert_ne!(&b[4..8], b"ftyp", "no MPEG-4 file type box");
}
