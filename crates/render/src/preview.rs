//! Render-bar segments: where a sequence's video changes structure, what each stretch costs to
//! play, and a key that names the render preview of each window of it.
//!
//! # Segments
//! The timeline is cut at every edge of every clip and transition on the enabled video tracks
//! (snapped up to the sequence frame grid). Between two cuts the *structure* of the picture is
//! constant: the same clips and transitions are visible on the same tracks. Each such stretch with
//! at least one visible layer is split into windows of [`WINDOW_SECONDS`] from the stretch start
//! (the last one shorter), and each window is a [`Segment`]. Gaps produce no segment (no bar,
//! nothing to render). The windows of a stretch share its cost and need, so the bar shows no seams.
//!
//! # Window key
//! [`Segment::hash`] is a 128-bit FNV-1a hash of everything the window's pixels depend on,
//! expressed *relative to the window start*: [`HASH_VERSION`], the [`RenderIdentity`] (renderer
//! build, GPU or CPU compositing), the sequence settings that reach pixels, the frame count, and
//! for each visible layer (bottom to top, with its track index) what that clip shows in the window:
//! * the track item (source in, speed, reverse, frame hold, its offset from the window start) and
//!   its source (media identity and interpretation, subclip range, adjustment layer settings);
//! * each effect's settings, and of an animated parameter only the keyframes the window reads:
//!   those inside the window in effect time and the nearest one on each side;
//! * the clip's duration only where it reaches the picture: near the clip's end (frame
//!   interpolation looks one source frame ahead), on reversed clips and under effects that run
//!   across the whole clip (Grow, Move, Spin);
//! * of a nested sequence, only the clips and transitions in the nest range the window samples
//!   (both sides of a transition there, handles included);
//! * the content of the project LUTs (`lib:`) its effects use, and a stamp of the installed fonts
//!   (each face's bytes, or a font file's path, size and modification time) when it draws text.
//!
//! Effects that show other frames widen the window by their reach (`effect_reads`: Echo,
//! Posterize Time). A clip whose reads can't be bounded is keyed whole, start relative to the
//! window: an effect not on the audited list, Warp Stabilizer, Auto Reframe, Write-on, graphics,
//! multi-camera clips. Effects that read other tracks (Track Matte, Compound Blur, Gradient Wipe)
//! add every track of their sequence whole. When unsure, the key takes more: a stale preview is a
//! wrong picture, an extra miss is only a render.
//!
//! Ids, names, labels, markers, link/group membership, source In/Out marks, proxies and the
//! display-only sequence settings are left out because they don't change pixels (previews are
//! rendered from the original media). Because positions are relative, a ripple edit that moves a
//! stretch keeps its keys, and a local edit re-keys only the windows that read it. Effects that
//! print the sequence time (Timecode, Metadata & Timecode Burn-in) also hash the absolute window
//! start. The hash is computed from the serde JSON form of those values, so it is stable across
//! save/load and across processes.
//!
//! # Cost estimate (yellow vs red)
//! [`Segment::cost_ms`] estimates the milliseconds one frame takes on the playback path, at full
//! sequence resolution, as the sum over visible layers of:
//! * **decode**: per source codec at 1080p — H.264 3 ms, HEVC 6 ms, ProRes 2.5 ms, MJPEG 4 ms,
//!   other files 4 ms, stills/generators 1 ms — scaled by source pixels / 1080p pixels;
//! * **CPU layer path**: a layer with standard effects or a non-Normal blend mode leaves the GPU
//!   fast path and pays 10 ms (1080p) for linear conversion, transform and compositing;
//! * **effects**: per enabled standard effect, a measured tier cost at 1080p (6 / 20 / 50 ms, see
//!   [`effect_cost_ms`]), scaled by sequence pixels / 1080p pixels;
//! * **transitions**: dissolves/dips 1 ms (GPU), any other transition renders both sides on the
//!   CPU: 12 ms plus the CPU path of both layers;
//! * **adjustment layers**: whole-frame CPU render (10 ms) plus their effects.
//!
//! A segment is **red** when the estimate exceeds [`REALTIME_BUDGET`] × the frame duration,
//! **yellow** when it plays in real time but is not "native", and has **no bar** when it is a single
//! clip with no standard effects, untouched Motion/Opacity, normal speed, and a source whose frame
//! size and rate match the sequence. Green (a valid preview exists) is decided by the preview
//! store, which knows which hashes have files.

use std::sync::{Mutex, PoisonError};

use filmcraft_project::{
    ClipId, EffectInstance, ItemId, ItemKind, Keyframe, Param, ParamValue, Project, Sequence, SequenceSettings, TimeInterpolation, Track, TrackItem, TrackKind,
    Transition,
};
use filmcraft_time::{FrameRate, TICKS_PER_SECOND, Tick};
use serde::Serialize;

/// Bump when the key layout or the preview format changes (invalidates every preview).
pub const HASH_VERSION: &str = "filmcraft-preview-v2";

/// Windows are this long (the 2 s chunk grid of the export store).
pub const WINDOW_SECONDS: i64 = 2;

/// Nested sequences deeper than this are keyed whole (and stop at "deep").
const MAX_NEST_DEPTH: u32 = 8;

/// What a preview's pixels depend on besides the project (B85).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RenderIdentity {
    /// Renderer build: `CARGO_PKG_VERSION` plus `option_env!("FILMCRAFT_BUILD_SHA")` when the build
    /// sets it (nightly builds do; cargo rebuilds on a changed env!). One miss per app update.
    pub build: String,
    /// The preview render composites on the GPU (true) or the CPU (false).
    pub gpu: bool,
}

impl RenderIdentity {
    /// This build, on the given compositor path.
    pub fn current(gpu: bool) -> Self {
        let version = env!("CARGO_PKG_VERSION");
        let build = match option_env!("FILMCRAFT_BUILD_SHA") {
            Some(sha) => format!("{version}+{sha}"),
            None => version.to_string(),
        };
        Self { build, gpu }
    }
}

/// Multiple of the frame duration a frame may take before a segment is marked red. Playback
/// renders ahead on several worker threads (2–6), so a frame can take somewhat longer than its
/// display duration and still keep up.
///
/// Calibration (M4 Pro, shared with other jobs; 1080p 23.976 sequence, Full playback resolution,
/// 8 s of playback ≈ 192 frames, counted by the Program monitor's dropped-frame stats):
/// * 1080p H.264 High clip, no effects (no bar, est. 3.5 ms): 11 dropped;
/// * same clip + Color Grading, Sharpen, Levels, Tint (red, est. 183 ms): 189–191 dropped, ≤ 17 on time;
/// * after Render Effects In to Out (green; ProRes preview rendered at ~3 fps): 25–46 dropped on
///   the first play right after the render (frame workers still busy with live renders queued
///   before it), then 0–1 dropped on every later play.
pub const REALTIME_BUDGET: f64 = 1.5;

const HD_PIXELS: f64 = 1920.0 * 1080.0;

/// How a segment plays without a preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Need {
    /// Plays natively (no bar).
    None,
    /// Should play in real time (yellow).
    Realtime,
    /// Probably drops frames (red).
    Render,
}

/// A window of a stretch of the timeline with a constant set of visible layers.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Segment {
    /// First frame (sequence frame index) and number of frames.
    pub first_frame: i64,
    pub frames: i64,
    /// Timeline range (frame-aligned).
    pub start: Tick,
    pub end: Tick,
    /// Window key (32 hex digits) naming the preview file.
    pub hash: String,
    pub need: Need,
    /// Estimated per-frame playback cost at full resolution, in milliseconds.
    pub cost_ms: f64,
    /// Visible clips (including both sides of transitions), for Render Selection.
    pub clips: Vec<ClipId>,
}

/// First frame whose start is at or after `t`.
fn frame_ceil(rate: FrameRate, t: Tick) -> i64 {
    let f = rate.frame_at(t);
    if rate.tick_of(f) < t { f + 1 } else { f }
}

enum Layer<'a> {
    Item(usize, &'a TrackItem),
    Transition(usize, &'a Transition, Option<&'a TrackItem>, Option<&'a TrackItem>),
}

fn layers_at<'a>(seq: &'a Sequence, t: Tick) -> Vec<Layer<'a>> {
    let mut out = Vec::new();
    for (ti, tr) in seq.video_tracks.iter().enumerate() {
        if !tr.enabled {
            continue;
        }
        if let Some(x) = tr.transitions.iter().find(|x| x.range().contains(t)) {
            let a = x.from.and_then(|id| tr.item(id)).filter(|i| i.enabled);
            let b = x.to.and_then(|id| tr.item(id)).filter(|i| i.enabled);
            if a.is_some() || b.is_some() {
                out.push(Layer::Transition(ti, x, a, b));
            }
            continue;
        }
        if let Some(it) = tr.item_at(t).filter(|i| i.enabled) {
            out.push(Layer::Item(ti, it));
        }
    }
    out
}

fn cut_points<'a>(tracks: impl Iterator<Item = &'a Track>, ceil: impl Fn(Tick) -> i64) -> Vec<i64> {
    let mut cuts = Vec::new();
    for track in tracks {
        for item in &track.items {
            cuts.extend([ceil(item.start), ceil(item.end())]);
        }
        for transition in &track.transitions {
            cuts.extend([ceil(transition.start), ceil(transition.end())]);
        }
    }
    cuts.sort_unstable();
    cuts.dedup();
    cuts
}

/// Frames in one window at `rate` (24 / 23.976 fps: 48, 25: 50, 29.97 / 30: 60).
fn window_frames(rate: FrameRate) -> i64 {
    frame_ceil(rate, Tick(WINDOW_SECONDS * TICKS_PER_SECOND)).max(1)
}

/// Compute the render-bar segments (windows) of sequence `seq_id`, keyed for renderer `id`.
pub fn video_segments(project: &Project, seq_id: ItemId, id: &RenderIdentity) -> Vec<Segment> {
    let Some(seq) = project.sequence(seq_id) else { return Vec::new() };
    let rate = seq.settings.frame_rate;
    let frame = rate.frame_duration();
    let seq_name = project.item(seq_id).map_or("", |p| p.name.as_str());
    let cuts = cut_points(seq.video_tracks.iter().filter(|tr| tr.enabled), |t| frame_ceil(rate, t));
    let step = window_frames(rate);
    let mut base = Fnv128::new();
    base.json(&HASH_VERSION);
    base.json(id);
    base.json(&pixel_settings(&seq.settings));
    let mut fonts: Option<String> = None;
    let mut out = Vec::new();
    for w in cuts.windows(2) {
        let (fa, fb) = (w[0], w[1]);
        let t = rate.tick_of(fa);
        let layers = layers_at(seq, t);
        if layers.is_empty() {
            continue;
        }
        // what each layer reads, and the part of its key no window changes: once per stretch
        let keys = stretch_keys(project, &layers, seq_name);
        let clips: Vec<ClipId> = keys.iter().flatten().flatten().map(|k| k.it.id).collect();
        let cost_ms = estimate_cost(project, seq, &layers);
        let budget = frame.seconds() * 1000.0 * REALTIME_BUDGET;
        let need = if cost_ms > budget {
            Need::Render
        } else if layers.len() == 1 && matches!(layers[0], Layer::Item(_, it) if native(project, seq, it)) {
            Need::None
        } else {
            Need::Realtime
        };
        let mut f0 = fa;
        while f0 < fb {
            let f1 = (f0 + step).min(fb);
            let (a, b) = (rate.tick_of(f0), rate.tick_of(f1));
            let mut h = Fnv128(base.0);
            h.json(&(f1 - f0));
            if window_layers(&mut h, project, seq, &layers, &keys, (a, rate.tick_of(f1 - 1))) {
                h.json(&("fonts", &*fonts.get_or_insert_with(font_stamp)));
            }
            out.push(Segment { first_frame: f0, frames: f1 - f0, start: a, end: b, hash: h.hex(), need, cost_ms, clips: clips.clone() });
            f0 = f1;
        }
    }
    out
}

/// The layer keys of a stretch: one per item, two (or none) per transition.
fn stretch_keys<'a>(project: &'a Project, layers: &[Layer<'a>], seq_name: &'a str) -> Vec<Vec<Option<LayerKey<'a>>>> {
    layers
        .iter()
        .map(|l| match l {
            Layer::Item(_, it) => vec![Some(layer_key(project, it, seq_name, 0))],
            Layer::Transition(_, _, a, b) => [*a, *b].into_iter().map(|s| s.map(|it| layer_key(project, it, seq_name, 0))).collect(),
        })
        .collect()
}

/// Hash the layers of the top-level window that starts at `a` and samples its last frame at
/// `last`; returns whether it draws text.
fn window_layers(h: &mut Fnv128, project: &Project, seq: &Sequence, layers: &[Layer], keys: &[Vec<Option<LayerKey>>], (a, last): (Tick, Tick)) -> bool {
    let frame = seq.settings.frame_rate.frame_duration();
    let mut reach = Reach::default();
    for (l, ks) in layers.iter().zip(keys) {
        match l {
            Layer::Item(ti, _) => h.json(&("item", ti)),
            Layer::Transition(ti, x, _, _) => h.json(&("transition", ti, &transition_key(x, a, false))),
        }
        for k in ks {
            match k {
                Some(k) => reach.merge(key_window(h, project, k, a, (a, last), frame)),
                None => h.json(&"none"),
            }
        }
    }
    finish_window(h, project, seq, reach, a)
}

/// The segment containing frame `f` (segments are sorted and disjoint).
pub fn segment_at(segments: &[Segment], f: i64) -> Option<&Segment> {
    let i = segments.partition_point(|s| s.first_frame <= f);
    i.checked_sub(1).map(|i| &segments[i]).filter(|s| f < s.first_frame + s.frames)
}

/// A stretch of sequence audio with constant structure (Render Audio), in sequence samples.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AudioSegment {
    pub first_sample: i64,
    pub samples: i64,
    pub hash: String,
}

/// Audio segments of sequence `seq_id`: cut at every audio clip and audio transition edge. The
/// hash covers the mix-wide state (master volume/effects, every track's mute/solo/volume/pan/
/// effects) and, per track, the clip or transition heard, relative to the segment start. Effect
/// tails (delay, reverb) carried across a cut from the previous segment are not part of the hash.
pub fn audio_segments(project: &Project, seq_id: ItemId, id: &RenderIdentity) -> Vec<AudioSegment> {
    let Some(seq) = project.sequence(seq_id) else { return Vec::new() };
    let sr = seq.settings.sample_rate.max(1) as i64;
    let ceil = |t: Tick| {
        let s = t.to_units_floor(sr);
        if Tick::from_units(s, sr) < t { s + 1 } else { s }
    };
    let cuts = cut_points(seq.audio_tracks.iter(), ceil);
    let any_solo = seq.audio_tracks.iter().any(|t| t.solo);
    let mut global = Fnv128::new();
    global.json(&(HASH_VERSION, "audio", &id.build, sr, seq.master_volume_db, &seq.master_effects, &seq.master_mixer, any_solo));
    for (ti, tr) in seq.audio_tracks.iter().enumerate() {
        global.json(&(ti, tr.muted, tr.solo, tr.volume_db, tr.pan, tr.channels, &tr.effects, &tr.mixer));
    }
    // submixes (routing, inserts, automation) affect every segment
    global.json(&seq.submix_tracks);
    let mut out = Vec::new();
    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        let t = Tick::from_units(a, sr);
        let mut h = Fnv128(global.0);
        h.json(&(b - a));
        let mut heard = false;
        for (ti, tr) in seq.audio_tracks.iter().enumerate() {
            if tr.muted || (any_solo && !tr.solo) {
                continue;
            }
            if let Some(x) = tr.transitions.iter().find(|x| x.range().contains(t)) {
                h.json(&("transition", ti, &transition_key(x, t, false)));
                for side in [x.from, x.to] {
                    match side.and_then(|id| tr.item(id)).filter(|i| i.enabled) {
                        Some(it) => {
                            hash_item(&mut h, project, it, t, TrackKind::Audio, 0);
                            heard = true;
                        }
                        None => h.json(&"none"),
                    }
                }
            } else if let Some(it) = tr.item_at(t).filter(|i| i.enabled) {
                h.json(&("item", ti));
                hash_item(&mut h, project, it, t, TrackKind::Audio, 0);
                heard = true;
            }
        }
        if heard {
            out.push(AudioSegment { first_sample: a, samples: b - a, hash: h.hex() });
        }
    }
    out
}

/// A transition as it affects pixels: without its id, with its start relative to `origin`, and
/// without its sides unless `sides` (callers that hash each side drop them).
fn transition_key(x: &Transition, origin: Tick, sides: bool) -> Transition {
    let mut xc = x.clone();
    xc.id = Default::default();
    xc.start -= origin;
    if !sides {
        xc.from = None;
        xc.to = None;
    }
    xc
}

/// Hash a clip and its source as heard (`kind` Audio) or seen (`kind` Video): a nested sequence
/// contributes only the tracks of that kind, so editing its picture keeps its sound's previews.
fn hash_item(h: &mut Fnv128, project: &Project, it: &TrackItem, origin: Tick, kind: TrackKind, depth: u32) {
    let mut c = item_part(it, false);
    c.start -= origin;
    h.json(&c);
    hash_luts(h, project, it);
    hash_source(h, project, it.item, kind, depth);
}

fn hash_source(h: &mut Fnv128, project: &Project, id: ItemId, kind: TrackKind, depth: u32) {
    let Some(pi) = project.item(id) else {
        h.json(&"missing");
        return;
    };
    if depth > MAX_NEST_DEPTH {
        h.json(&"deep");
        return;
    }
    match &pi.kind {
        ItemKind::Media(m) => {
            h.json(&("media", m.content()));
            if matches!(m.media, filmcraft_project::MediaRef::Generator(_)) {
                // generators may draw their name (demo footage)
                h.json(&pi.name);
            }
        }
        ItemKind::Subclip { parent, range, .. } => {
            h.json(&("subclip", range));
            hash_source(h, project, *parent, kind, depth + 1);
        }
        ItemKind::AdjustmentLayer { .. } => h.json(&("adjustment", &pi.kind)),
        ItemKind::Graphic { .. } => h.json(&("graphic", &pi.kind)),
        ItemKind::Script(_) => h.json(&"script-not-media"),
        ItemKind::Sequence(s) => {
            h.json(&("sequence", pixel_settings(&s.settings)));
            if kind == TrackKind::Audio {
                // the nest's sound is the nested sequence's whole mix (see `audio_segments`)
                h.json(&("mix", s.master_volume_db, &s.master_effects, &s.master_mixer, &s.submix_tracks, &s.multicam));
                for (ti, tr) in s.audio_tracks.iter().enumerate() {
                    h.json(&("track", ti, tr.muted, tr.solo, tr.volume_db, tr.pan, tr.channels, &tr.effects, &tr.mixer, tr.items.len()));
                    for it in &tr.items {
                        hash_item(h, project, it, Tick::ZERO, kind, depth + 1);
                    }
                    for x in &tr.transitions {
                        h.json(&transition_key(x, Tick::ZERO, true));
                    }
                }
                return;
            }
            // a nested sequence's captions are drawn into its picture
            h.json(&("captions", &s.caption_tracks));
            for (ti, tr) in s.video_tracks.iter().enumerate() {
                h.json(&("track", ti, tr.enabled, tr.items.len()));
                for it in &tr.items {
                    hash_item(h, project, it, Tick::ZERO, kind, depth + 1);
                }
                for x in &tr.transitions {
                    h.json(&transition_key(x, Tick::ZERO, true));
                }
            }
        }
    }
}

// ---------------------------------------------------------------- window key

/// What an effect reads besides the frame at its own time (audited in `crates/render/src/vfx*`
/// and `effects.rs`: every `FxEnv` call, every `FxCtx` field and every keyframe read).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EffectReads {
    /// Only this frame and parameters at its effect time (`cx.seconds` is clip-relative, which
    /// the relative start covers).
    Instant,
    /// Draws text: the installed fonts reach the picture.
    Text,
    /// Draws the sequence time (Timecode): text, and the absolute window position.
    Time,
    /// Draws the sequence time, the source and sequence names (Metadata & Timecode Burn-in).
    Burnin,
    /// Echo: frames `time` × `count` away.
    Echo,
    /// Posterize Time: a frame up to 1 / `rate` back.
    PosterizeTime,
    /// Runs across the whole clip (`clip_progress`): reads the clip's duration.
    Duration,
    /// Reads another track at this time (`FxEnv::track`).
    Tracks,
    /// Reads the whole clip (analysis over all frames, a stroke history from the clip start).
    Whole,
    /// Not audited: keyed as [`EffectReads::Whole`].
    Unaudited,
}

/// How `id` reads time; ids not listed here are [`EffectReads::Unaudited`].
pub(crate) fn effect_reads(id: &str) -> EffectReads {
    match id {
        "echo" => EffectReads::Echo,
        "posterize_time" => EffectReads::PosterizeTime,
        // distort.rs clip_progress / clip_seconds
        "grow" | "shrink" | "move" | "spin" => EffectReads::Duration,
        // vfx/color.rs track_matte, vfx/blur.rs compound, vfx/stylize.rs gradient_wipe
        "track_matte" | "compound_blur" | "gradient_wipe_legacy" => EffectReads::Tracks,
        // temporal.rs: stabilizer_path / auto_reframe analyse every frame of the clip;
        // stylize.rs write_on reads the brush keyframes from the clip start
        "warp_stabilizer" | "auto_reframe" | "write_on" => EffectReads::Whole,
        "metadata_burnin" => EffectReads::Burnin,
        "timecode" => EffectReads::Time,
        "clip_name" | "simple_text" | "graphic_text" => EffectReads::Text,
        "motion"
        | "opacity"
        | "time_remap"
        | "graphic_shape"
        | "brightness_contrast"
        | "tint"
        | "color_balance"
        | "three_way_color"
        | "leave_color"
        | "change_to_color"
        | "lumetri"
        | "gaussian_blur"
        | "directional_blur"
        | "sharpen"
        | "unsharp_mask"
        | "camera_blur"
        | "black_white"
        | "color_pass"
        | "gamma_correction"
        | "invert"
        | "levels"
        | "proc_amp"
        | "extract"
        | "posterize"
        | "mosaic"
        | "find_edges"
        | "emboss"
        | "replicate"
        | "strobe"
        | "noise"
        | "median"
        | "crop"
        | "horizontal_flip"
        | "vertical_flip"
        | "edge_feather"
        | "transform"
        | "mirror"
        | "offset"
        | "lens_distortion"
        | "twirl"
        | "wave_warp"
        | "basic_3d"
        | "drop_shadow"
        | "bevel_alpha"
        | "ultra_key"
        | "color_key"
        | "luma_key"
        | "four_color_gradient"
        | "ramp"
        | "circle"
        | "grid"
        | "lens_flare"
        | "lighting_effects"
        | "bokeh_blur"
        | "channel_blur"
        | "focus_blur"
        | "reduce_interlace_flicker"
        | "asc_cdl"
        | "video_limiter"
        | "vignette"
        | "corner_pin"
        | "magnify"
        | "spherize"
        | "turbulent_displace"
        | "gradient"
        | "channel_mix"
        | "color_replace"
        | "rounded_crop"
        | "alpha_adjust"
        | "logo_cutout"
        | "echo_glow"
        | "edge_glow"
        | "glint"
        | "light_leaks"
        | "rgb_split"
        | "volumetric_rays"
        | "wonder_glow"
        | "long_shadow"
        | "brush_strokes"
        | "color_emboss"
        | "roughen_edges"
        | "rotate_3d"
        | "camera_shake"
        | "spacer"
        | "wiggle"
        | "auto_align"
        | "cineon_converter"
        | "clone"
        | "stroke"
        | "lightning"
        | "cell_pattern"
        | "checkerboard"
        | "ellipse"
        | "paint_bucket"
        | "alpha_glow"
        | "block_dissolve"
        | "directional_blur_legacy"
        | "gaussian_blur_legacy"
        | "linear_wipe_legacy"
        | "magnify_legacy"
        | "mosaic_legacy"
        | "noise_legacy"
        | "twirl_legacy"
        | "vr_blur"
        | "vr_rotate_sphere"
        | "vr_sharpen"
        | "vr_chromatic_aberrations"
        | "vr_color_gradients"
        | "vr_denoise"
        | "vr_digital_glitch"
        | "vr_fractal_noise"
        | "vr_glow"
        | "vr_plane_to_sphere"
        | "vr_projection" => EffectReads::Instant,
        _ => EffectReads::Unaudited,
    }
}

/// How far in time a layer reads around the frame it shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reads {
    Instant,
    /// Other frames up to this far (timeline time) on either side.
    Radius(Tick),
    /// Unbounded: the clip is keyed whole.
    WholeItem,
}

/// What a window's layers need beyond their own keys.
#[derive(Clone, Copy, Default)]
struct Reach {
    /// The absolute window position (a layer prints the sequence time).
    absolute: bool,
    /// The installed fonts (a layer draws text).
    text: bool,
    /// Every track of the sequence (a layer reads another track).
    tracks: bool,
}

impl Reach {
    fn merge(&mut self, o: Reach) {
        self.absolute |= o.absolute;
        self.text |= o.text;
        self.tracks |= o.tracks;
    }
}

/// A layer's read class and the part of its key that no window changes.
struct LayerKey<'a> {
    it: &'a TrackItem,
    reads: Reads,
    /// Item and source, minus keyframes, start and (unless read everywhere) duration.
    fixed: String,
    /// How close to the clip's end a window must come for the duration to reach it.
    tail: Tick,
    /// Whether the end dependency needs slack past the last frame read.
    end_slack: bool,
    /// A nested sequence keyed by the range the window shows (None: not a nest, or keyed whole).
    nest: Option<(&'a Sequence, &'a str)>,
    reach: Reach,
    depth: u32,
}

/// The values a parameter takes: its static value and every keyframe value.
fn param_values<'a>(e: &'a EffectInstance, name: &str) -> impl Iterator<Item = f64> + 'a {
    e.params.get(name).into_iter().flat_map(|p| std::iter::once(&p.value).chain(p.keyframes.iter().map(|k| &k.value))).filter_map(ParamValue::as_f64)
}

/// The farthest an effect reads from its own time, or None when it can't be bounded.
fn effect_radius(e: &EffectInstance, reads: EffectReads) -> Option<Tick> {
    let max = |name: &str| param_values(e, name).map(f64::abs).reduce(f64::max);
    let secs = match reads {
        // echo: `env.frame(time * k)` for k in 1..=count (count clamped to 30)
        EffectReads::Echo => max("time")? * max("count")?.clamp(0.0, 30.0),
        // posterize_time: back to the last multiple of 1 / rate (rate at least 0.01)
        EffectReads::PosterizeTime => 1.0 / param_values(e, "rate").reduce(f64::min)?.max(0.01),
        _ => 0.0,
    };
    secs.is_finite().then(|| Tick::from_seconds_f64(secs))
}

/// What the enabled effects of a clip read.
#[derive(Default)]
struct EffectScan {
    reach: Reach,
    radius: Tick,
    /// Some effect's reads can't be bounded.
    whole: bool,
    /// Some effect reads the clip's duration.
    duration: bool,
    /// Some effect draws the source and sequence names.
    names: bool,
}

fn scan_effects(it: &TrackItem) -> EffectScan {
    let mut s = EffectScan::default();
    for e in it.effects.iter().filter(|e| e.enabled) {
        let reads = effect_reads(&e.effect);
        match reads {
            EffectReads::Instant => {}
            EffectReads::Text => s.reach.text = true,
            EffectReads::Time | EffectReads::Burnin => {
                s.reach.text = true;
                s.reach.absolute = true;
                s.names |= reads == EffectReads::Burnin;
            }
            EffectReads::Echo | EffectReads::PosterizeTime => match effect_radius(e, reads) {
                Some(r) => s.radius = s.radius.max(r),
                None => s.whole = true,
            },
            EffectReads::Duration => s.duration = true,
            EffectReads::Tracks => s.reach.tracks = true,
            EffectReads::Whole | EffectReads::Unaudited => s.whole = true,
        }
    }
    s
}

/// The read class and window-independent key of item `it` (in a sequence named `seq_name`).
fn layer_key<'a>(project: &'a Project, it: &'a TrackItem, seq_name: &'a str, depth: u32) -> LayerKey<'a> {
    let source = project.item(it.item);
    let mut scan = scan_effects(it);
    let nest = match source.map(|p| (&p.kind, p.name.as_str())) {
        Some((ItemKind::Sequence(s), name)) if it.multicam_angle(s).is_none() && depth < MAX_NEST_DEPTH && !scan.whole => Some((&**s, name)),
        // a multi-camera clip shows one angle track, switching where its cuts say; graphics remap
        // their own time (Responsive Design – Time, rolls): both keyed whole
        Some((ItemKind::Sequence(_) | ItemKind::Graphic { .. }, _)) => {
            scan.whole = true;
            None
        }
        _ => None,
    };
    if scan.whole {
        scan.reach.text |= source_draws_text(project, it.item, depth);
    }
    let mut h = Fnv128::new();
    let mut c = item_part(it, scan.names);
    c.start = Tick::ZERO;
    if !scan.whole {
        // reversed clips map every frame through their duration (`moving_source_time_at`)
        if !scan.duration && !it.reverse {
            c.duration = Tick::ZERO;
        }
        for p in c.effects.iter_mut().flat_map(|e| e.params.values_mut()) {
            p.keyframes.clear();
        }
    }
    h.json(&c);
    hash_luts(&mut h, project, it);
    if scan.names {
        h.json(&("names", source.map(|p| &p.name), seq_name));
    }
    match nest {
        Some((s, _)) => h.json(&("sequence", pixel_settings(&s.settings))),
        None => hash_source(&mut h, project, it.item, TrackKind::Video, depth),
    }
    // Frame Blending / Optical Flow mix in the next source frame unless it lies past the source
    // out (`interpolation_blend`), so the duration reaches back that far from the end
    let tail = if it.time_interpolation != TimeInterpolation::FrameSampling && it.frame_hold.is_none() {
        Tick::from_seconds_f64(project.item_rate(it.item).frame_duration().seconds() / it.speed.abs().max(0.01))
    } else {
        Tick::ZERO
    };
    let reads = if scan.whole {
        Reads::WholeItem
    } else if scan.radius > Tick::ZERO {
        Reads::Radius(scan.radius)
    } else {
        Reads::Instant
    };
    let speed_ramp = it.effect("time_remap").is_some_and(|e| e.enabled && e.param("speed").is_some_and(Param::is_animated));
    let end_slack = nest.is_some() || matches!(reads, Reads::Radius(_)) || !it.time_interpolation.is_default() || speed_ramp || it.reverse;
    LayerKey { it, reads, fixed: h.hex(), tail, end_slack, nest, reach: scan.reach, depth }
}

/// Hash layer `k` as a window shows it: positions relative to `origin`, frames sampled at
/// timeline times `first..=last`; `frame` is the frame duration of the layer's sequence.
fn key_window(h: &mut Fnv128, project: &Project, k: &LayerKey, origin: Tick, (first, last): (Tick, Tick), frame: Tick) -> Reach {
    let it = k.it;
    h.json(&(&k.fixed, it.start - origin));
    let r = match k.reads {
        Reads::WholeItem => return k.reach,
        Reads::Instant => Tick::ZERO,
        Reads::Radius(r) => r,
    };
    let (ra, rb) = (first - r, last + r);
    // A forward, frame-sampled layer only needs its end in the key when the read range reaches it.
    // Keep the conservative slack for nests, temporal effects and time interpolation or remapping.
    let end_reach = if k.end_slack { rb + frame + frame + k.tail } else { rb };
    if it.end() <= end_reach {
        h.json(&("end", it.end() - origin));
    }
    // keyframes are read at effect time (`effect_time_at`, linear in timeline time); one frame of
    // slack each side covers Transform's shutter, which reads them up to half a frame away
    let (e0, e1) = (it.effect_time_at(ra), it.effect_time_at(rb));
    let (lo, hi) = (e0.min(e1) - frame, e0.max(e1) + frame);
    for (i, e) in it.effects.iter().enumerate() {
        for (name, p) in e.params.iter().filter(|(_, p)| p.is_animated()) {
            h.json(&("keys", i, name, keyframes_read(p, lo, hi)));
        }
    }
    let mut reach = k.reach;
    if let Some((s, name)) = k.nest {
        // the nest frames shown, plus the next one that Frame Blending / Optical Flow mix in
        // (`interpolation_blend` reads one nest frame later, whichever way the clip plays)
        let (n0, n1) = (it.source_time_at(ra), it.source_time_at(rb));
        let next = if k.tail > Tick::ZERO { s.settings.frame_rate.frame_duration() } else { Tick::ZERO };
        reach.merge(nest_window(h, project, s, name, n0.min(n1), n0.max(n1) + next, k.depth + 1));
    }
    reach
}

/// The keyframes that decide `p` over effect times `lo..=hi`: those inside and the nearest one on
/// each side (`Param::value_at` interpolates between neighbours only).
fn keyframes_read(p: &Param, lo: Tick, hi: Tick) -> &[Keyframe] {
    let k = &p.keyframes;
    let i = k.partition_point(|kf| kf.time <= lo).saturating_sub(1);
    let j = (k.partition_point(|kf| kf.time < hi) + 1).min(k.len());
    &k[i..j.max(i)]
}

/// Hash what nested sequence `s` (named `name`) shows when sampled at nest times `na..=nb`: its
/// clips and transitions there, each keyed over that range.
fn nest_window(h: &mut Fnv128, project: &Project, s: &Sequence, name: &str, na: Tick, nb: Tick, depth: u32) -> Reach {
    let frame = s.settings.frame_rate.frame_duration();
    // a nested sequence's captions are drawn into its picture: whole
    h.json(&("captions", &s.caption_tracks));
    let mut reach = Reach { text: !s.caption_tracks.is_empty(), ..Reach::default() };
    for (ti, tr) in s.video_tracks.iter().enumerate() {
        h.json(&("track", ti, tr.enabled));
        if !tr.enabled {
            continue;
        }
        // a transition draws both enabled sides over its whole range, past their own spans into
        // the handles (`seq_canvas`): its sides are keyed over the range even where they don't
        // overlap it
        let mut sides = Vec::new();
        for x in tr.transitions.iter().filter(|x| x.start <= nb && x.end() > na) {
            h.json(&transition_key(x, na, true));
            sides.extend(x.from.into_iter().chain(x.to));
        }
        // items cover `[start, end)` (`Track::item_at`)
        for it in tr.items.iter().filter(|i| i.enabled && ((i.start <= nb && i.end() > na) || sides.contains(&i.id))) {
            h.json(&("item", ti));
            let k = layer_key(project, it, name, depth);
            reach.merge(key_window(h, project, &k, na, (na, nb), frame));
        }
    }
    let text = finish_window(h, project, s, reach, na);
    Reach { text, ..Reach::default() }
}

/// Add what `reach` asks of sequence `seq` at window start `origin`; returns whether the window
/// draws text (the caller adds the font stamp once).
fn finish_window(h: &mut Fnv128, project: &Project, seq: &Sequence, reach: Reach, origin: Tick) -> bool {
    if reach.absolute || reach.tracks {
        h.json(&("absolute", origin));
    }
    let mut text = reach.text;
    if reach.tracks {
        // a track matte or blur layer may be a hidden track: every track, whole
        for (ti, tr) in seq.video_tracks.iter().enumerate() {
            h.json(&("matte track", ti, tr.enabled));
            for it in &tr.items {
                hash_item(h, project, it, Tick::ZERO, TrackKind::Video, 1);
                text |= item_draws_text(project, it, 1);
            }
            for x in &tr.transitions {
                h.json(&transition_key(x, Tick::ZERO, true));
            }
        }
    }
    text
}

/// Hash the content of every project LUT (`lib:<id>`) an effect of `it` names (B85).
fn hash_luts(h: &mut Fnv128, project: &Project, it: &TrackItem) {
    for p in it.effects.iter().flat_map(|e| e.params.values()) {
        for v in std::iter::once(&p.value).chain(p.keyframes.iter().map(|k| &k.value)) {
            if let ParamValue::Text(s) = v
                && let Some(id) = s.trim().strip_prefix("lib:")
            {
                let lut = project.luts.iter().find(|l| l.id == id);
                h.json(&("lut", id, lut.map(|l| (&l.format, &*l.text))));
            }
        }
    }
}

/// Whether item `it` draws text (fonts reach its pixels).
fn item_draws_text(project: &Project, it: &TrackItem, depth: u32) -> bool {
    it.effects.iter().any(|e| e.enabled && matches!(effect_reads(&e.effect), EffectReads::Text | EffectReads::Time | EffectReads::Burnin))
        || source_draws_text(project, it.item, depth)
}

/// Whether source `id` draws text: graphics, and nests with text or captions (deep ones: yes).
fn source_draws_text(project: &Project, id: ItemId, depth: u32) -> bool {
    if depth > MAX_NEST_DEPTH {
        return true;
    }
    match project.item(id).map(|p| &p.kind) {
        Some(ItemKind::Graphic { .. }) => true,
        Some(ItemKind::Subclip { parent, .. }) => source_draws_text(project, *parent, depth + 1),
        Some(ItemKind::Sequence(s)) => {
            !s.caption_tracks.is_empty() || s.video_tracks.iter().flat_map(|t| t.items.iter()).any(|it| item_draws_text(project, it, depth + 1))
        }
        _ => false,
    }
}

/// The installed-font revision: the font database only grows (a system scan, a picked font file,
/// a graphics template's fonts), so its face count changes on every registration. Caches of
/// [`video_segments`] results key on it next to the project.
pub fn font_revision() -> usize {
    filmcraft_text::fonts::all_faces().len()
}

/// A stamp of the faces the text renderer resolves from (family, style, and the face's bytes or
/// a font file's path, size and modification time). Recomputed when faces are added.
fn font_stamp() -> String {
    static STAMP: Mutex<Option<(usize, String)>> = Mutex::new(None);
    // `fonts::resolve` scans the system folders on the first family it lacks; scan now, so the
    // faces don't change after the stamp is taken
    filmcraft_text::fonts::scan_system();
    let faces = filmcraft_text::fonts::all_faces();
    let mut stamp = STAMP.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((n, s)) = stamp.as_ref()
        && *n == faces.len()
    {
        return s.clone();
    }
    let mut rows: Vec<_> = faces
        .iter()
        .map(|f| {
            let i = &f.info;
            (i.family.clone(), i.style.clone(), i.weight, i.italic, i.index, i.origin, face_source_stamp(&i.data))
        })
        .collect();
    rows.sort();
    let mut h = Fnv128::new();
    h.json(&rows);
    let s = h.hex();
    *stamp = Some((faces.len(), s.clone()));
    s
}

/// What a face's bytes are: a content hash for faces held in memory (hashed once per buffer), and
/// for a font file read on first use its path, size and modification time.
fn face_source_stamp(data: &filmcraft_text::fonts::FaceData) -> String {
    use filmcraft_text::fonts::FaceData;
    static HASHED: Mutex<Vec<((usize, usize), String)>> = Mutex::new(Vec::new());
    let bytes: &[u8] = match data {
        FaceData::Static(b) => b,
        FaceData::Shared(b) => b.as_slice(),
        FaceData::File(p) => {
            let meta = std::fs::metadata(p).ok();
            let modified = meta.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos());
            return format!("file {} {:?} {:?}", p.display(), meta.map(|m| m.len()), modified);
        }
    };
    // the database keeps every buffer alive, so its address and length name it for the process
    let at = (bytes.as_ptr() as usize, bytes.len());
    let mut hashed = HASHED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, s)) = hashed.iter().find(|(k, _)| *k == at) {
        return s.clone();
    }
    let mut h = Fnv128::new();
    for c in bytes.chunks(8) {
        let mut w = [0u8; 8];
        w[..c.len()].copy_from_slice(c);
        h.0 ^= u64::from_le_bytes(w) as u128;
        h.0 = h.0.wrapping_mul(Fnv128::PRIME);
    }
    let s = format!("bytes {} {}", bytes.len(), h.hex());
    hashed.push((at, s.clone()));
    s
}

/// Sequence settings without the display-only fields (B86): no renderer reads the time display
/// format, the preset name, the preview codec name or the working-space label (`color` is
/// authoritative).
fn pixel_settings(s: &SequenceSettings) -> SequenceSettings {
    SequenceSettings { display: Default::default(), preset: String::new(), preview_codec: String::new(), working_space: String::new(), ..s.clone() }
}

/// A clip as it affects pixels: no id, label, markers, link or group, start relative to the
/// caller's origin; the name only when an effect draws it.
fn item_part(it: &TrackItem, keep_name: bool) -> TrackItem {
    let mut c = it.clone();
    c.id = Default::default();
    c.label = filmcraft_project::Label::ALL[0];
    c.custom_label_color = None;
    c.markers.clear();
    c.link = None;
    c.group = None;
    if !keep_name && !c.effects.iter().any(|e| e.effect == "clip_name") {
        c.name.clear();
    }
    c
}

// ---------------------------------------------------------------- cost

/// Estimated cost of one standard video effect on a 1080p frame (CPU reference), in ms.
///
/// Three tiers from timing every effect at its defaults on a 1920×1080 frame on an M4 Pro
/// (`cargo test -p filmcraft-render --release -- --ignored effect_costs --nocapture` prints the
/// table): heavy ≥ 30 ms (blurs/sharpen at real radii, Color Grading, Levels, keyers…), medium 10–30 ms,
/// light < 10 ms. Unknown ids count as medium.
pub fn effect_cost_ms(id: &str) -> f64 {
    match id {
        "sharpen"
        | "unsharp_mask"
        | "posterize"
        | "leave_color"
        | "levels"
        | "drop_shadow"
        | "emboss"
        | "invert"
        | "ultra_key"
        | "four_color_gradient"
        | "lumetri"
        | "color_balance"
        | "gamma_correction"
        | "wave_warp"
        | "gaussian_blur"
        | "directional_blur"
        | "camera_blur"
        | "median"
        // M5.11 (multi-pass, multi-frame or analysis effects)
        | "bokeh_blur"
        | "compound_blur"
        | "focus_blur"
        | "channel_blur"
        | "turbulent_displace"
        | "warp_stabilizer"
        | "auto_reframe"
        | "echo"
        | "echo_glow"
        | "glint"
        | "wonder_glow"
        | "edge_glow"
        | "volumetric_rays"
        | "brush_strokes"
        | "roughen_edges"
        | "lighting_effects"
        | "vr_blur"
        | "vr_glow"
        | "vr_denoise"
        | "vr_sharpen" => 50.0,
        "vertical_flip" | "horizontal_flip" | "crop" | "timecode" | "black_white" | "extract" | "clip_name" | "strobe" | "mosaic" | "mirror"
        | "simple_text" | "track_matte" => 6.0,
        _ => 20.0,
    }
}

/// Source references [`decode_cost_ms`] follows before giving up (nested sequences stop at 8).
const MAX_COST_DEPTH: u32 = 64;

fn decode_cost_ms(project: &Project, id: ItemId, depth: u32) -> f64 {
    // every source kind, not only sequences: subclip parents can form a cycle in a damaged project
    if depth > MAX_COST_DEPTH {
        return 0.0;
    }
    let Some(pi) = project.item(id) else { return 0.0 };
    match &pi.kind {
        ItemKind::Media(m) => {
            let Some(v) = &m.info.video else { return 0.0 };
            let px = (v.width as f64 * v.height as f64) / HD_PIXELS;
            let c = v.codec.to_ascii_lowercase();
            let base = if matches!(m.info.kind, filmcraft_media::MediaKind::Still | filmcraft_media::MediaKind::Synthetic)
                || matches!(m.media, filmcraft_project::MediaRef::Generator(_))
            {
                1.0
            } else if c.contains("264") || c.contains("avc") {
                3.0
            } else if c.contains("hevc") || c.contains("265") {
                6.0
            } else if c.contains("prores") {
                2.5
            } else {
                // MJPEG and anything else
                4.0
            };
            base * px
        }
        ItemKind::Subclip { parent, .. } => decode_cost_ms(project, *parent, depth + 1),
        ItemKind::AdjustmentLayer { .. } => 0.0,
        ItemKind::Script(_) => 0.0,
        // vector layers are drawn on the CPU (cached while static)
        ItemKind::Graphic { .. } => 1.5,
        ItemKind::Sequence(s) => {
            if depth > 8 {
                return 0.0;
            }
            // a nested sequence renders its worst segment on the CPU
            let id_cost = s
                .video_tracks
                .iter()
                .filter(|t| t.enabled)
                .flat_map(|t| t.items.iter())
                .map(|it| decode_cost_ms(project, it.item, depth + 1) + item_fx_cost(it, 1.0))
                .fold(0.0, f64::max);
            10.0 + id_cost
        }
    }
}

fn item_fx_cost(it: &TrackItem, px: f64) -> f64 {
    it.effects.iter().filter(|e| e.enabled && e.def().is_some_and(|d| !d.intrinsic)).map(|e| effect_cost_ms(&e.effect) * px).sum()
}

fn cpu_layer(project: &Project, it: &TrackItem) -> bool {
    let fx = it.effects.iter().any(|e| e.enabled && e.def().is_some_and(|d| !d.intrinsic)) || it.has_opacity_masks();
    let blend = crate::opacity_blend(it, it.source_in).1 != crate::Blend::Normal;
    let nested = project.item(it.item).is_some_and(|p| matches!(p.kind, ItemKind::Sequence(_)));
    fx || blend || nested
}

fn layer_cost(project: &Project, it: &TrackItem, px: f64, force_cpu: bool) -> f64 {
    if project.item(it.item).is_some_and(|p| matches!(p.kind, ItemKind::AdjustmentLayer { .. })) {
        return 10.0 * px + item_fx_cost(it, px);
    }
    let decode = decode_cost_ms(project, it.item, 0);
    let path = if force_cpu || cpu_layer(project, it) { 10.0 * px } else { 0.5 };
    decode + path + item_fx_cost(it, px)
}

fn estimate_cost(project: &Project, seq: &Sequence, layers: &[Layer]) -> f64 {
    let px = (seq.settings.width as f64 * seq.settings.height as f64) / HD_PIXELS;
    let mut total = 0.0;
    for l in layers {
        total += match l {
            Layer::Item(_, it) => layer_cost(project, it, px, false),
            Layer::Transition(_, x, a, b) => {
                let simple = matches!(x.effect.effect.as_str(), "cross_dissolve" | "dip_to_black" | "dip_to_white" | "non_additive_dissolve");
                let sides: f64 = [a, b].iter().filter_map(|s| s.map(|it| layer_cost(project, it, px, !simple))).sum();
                sides + if simple { 1.0 } else { 12.0 * px }
            }
        };
    }
    total
}

/// A single clip that plays natively: no standard effects, untouched fixed effects, normal speed,
/// source frame size and rate equal to the sequence's.
fn native(project: &Project, seq: &Sequence, it: &TrackItem) -> bool {
    if it.has_standard_effects() || it.has_modified_intrinsics() || (it.speed - 1.0).abs() > 1e-9 || it.reverse || it.frame_hold.is_some() {
        return false;
    }
    match project.item(it.item).map(|p| &p.kind) {
        Some(ItemKind::Media(m)) => {
            m.info.video.as_ref().is_some_and(|v| v.width == seq.settings.width && v.height == seq.settings.height && m.frame_rate() == seq.settings.frame_rate)
        }
        _ => false,
    }
}

// ---------------------------------------------------------------- hashing

/// 128-bit FNV-1a over the serde JSON form of values.
struct Fnv128(u128);

impl Fnv128 {
    const OFFSET: u128 = 0x6c62272e07bb014262b821756295c58d;
    const PRIME: u128 = 0x0000000001000000000000000000013B;
    fn new() -> Self {
        Self(Self::OFFSET)
    }
    fn json<T: Serialize + ?Sized>(&mut self, v: &T) {
        let _ = serde_json::to_writer(&mut *self, v);
        self.0 ^= 0xff; // value separator
        self.0 = self.0.wrapping_mul(Self::PRIME);
    }
    fn hex(&self) -> String {
        format!("{:032x}", self.0)
    }
}

impl std::io::Write for Fnv128 {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        for &b in buf {
            self.0 ^= b as u128;
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
