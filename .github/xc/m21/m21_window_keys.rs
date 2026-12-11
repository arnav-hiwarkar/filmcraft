//! Original FilmCraft generator fixture for M21. It measures keys without rendering or opening media.
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::hint::black_box;
use std::time::Instant;

use filmcraft_geom::Vec2;
use filmcraft_media::generators::GeneratorSource;
use filmcraft_media::{Generator, MediaSource};
use filmcraft_project::graphic::{TEXT_LAYER, new_text_layer};
use filmcraft_project::{
    ClipId, ItemId, ItemKind, Label, MediaClip, MediaRef, Param, ParamValue, Project, SequenceSettings, TrackItem, TrackKind, find_effect, resolve_auto_points,
};
use filmcraft_render::preview::{self, Segment};
use filmcraft_time::{FrameRate, Tick, TimeDisplay, TimeRange};
use serde_json::{Value, json};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const RATE: FrameRate = FrameRate::FPS_30;
const FPS: i64 = RATE.num;
const WIDTH: u32 = 3840;
const HEIGHT: u32 = 2160;
const LENGTH: i64 = 180 * FPS;
const CUTAWAY_FRAMES: i64 = 54 * FPS;
const INSERT_AT: i64 = 90 * FPS;
const KEY_AT: i64 = 9 * FPS;
const KEY_LEFT: i64 = 8 * FPS + 1;
const KEY_RIGHT: i64 = 10 * FPS - 1;
const BRIGHTNESS: &str = "brightness_contrast";

struct Fixture {
    project: Project,
    sequence: ItemId,
    first: ClipId,
    last: ClipId,
    cutaway: ClipId,
    cutaway_source: ItemId,
    title: ClipId,
    nest: ItemId,
    nest_outer: ClipId,
    nest_inner: ClipId,
    insert_source: ItemId,
}

fn media(name: &str, generator: Generator) -> MediaClip {
    let source = GeneratorSource::new(generator, WIDTH, HEIGHT, RATE, RATE.tick_of(LENGTH)).with_name(name);
    MediaClip {
        info: source.info().clone(),
        media: MediaRef::Generator(source.generator),
        interpret: Default::default(),
        mark_in: None,
        mark_out: None,
        markers: Vec::new(),
        offline: false,
        proxy: None,
        proxy_made_from: None,
        identity: None,
        last_read: None,
    }
}

fn add_source(p: &mut Project, name: &str, generator: Generator) -> ItemId {
    p.add_item(name, Label::Iris, ItemKind::Media(Box::new(media(name, generator))), None)
}

/// Fixed LCG and conversion for reproducible generator colors on both revisions.
fn matte(seed: &mut u64) -> Generator {
    let mut color = [1.0; 4];
    for channel in &mut color[..3] {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        *channel = 0.15 + ((*seed >> 56) as f32 / 255.0) * 0.7;
    }
    Generator::ColorMatte { color }
}

fn place(p: &mut Project, seq: ItemId, track: (TrackKind, usize), source: ItemId, start: i64, frames: i64) -> Result<ClipId> {
    let (kind, index) = track;
    let mut item = p.make_track_item(source, kind, RATE.tick_of(start), TimeRange::new(Tick::ZERO, RATE.tick_of(frames)), RATE).ok_or("missing source")?;
    for effect in &mut item.effects {
        resolve_auto_points(effect, (WIDTH, HEIGHT), (WIDTH, HEIGHT));
    }
    let id = item.id;
    let track = &mut p.sequence_mut(seq).ok_or("missing sequence")?.tracks_mut(kind)[index];
    track.items.push(item);
    track.sort();
    Ok(id)
}

fn clip(p: &mut Project, seq: ItemId, id: ClipId) -> Result<&mut TrackItem> {
    Ok(p.sequence_mut(seq).and_then(|seq| seq.find_item_mut(id)).ok_or("missing fixture clip")?.1)
}

fn brightness(clip: &mut TrackItem) -> Result<&mut Param> {
    clip.effect_mut(BRIGHTNESS).and_then(|effect| effect.param_mut("brightness")).ok_or_else(|| "missing brightness parameter".into())
}

fn add_brightness(clip: &mut TrackItem, value: f64) -> Result<&mut Param> {
    clip.effects.push(find_effect(BRIGHTNESS).ok_or("missing brightness effect")?.instance());
    let param = brightness(clip)?;
    param.value = ParamValue::Float(value);
    Ok(param)
}

fn fixture(mut seed: u64) -> Result<Fixture> {
    let mut p = Project::new("M21");
    let settings = SequenceSettings { width: WIDTH, height: HEIGHT, frame_rate: RATE, preset: "M21 4K30".into(), ..Default::default() };
    let sequence = p.new_sequence("M21 timeline", settings.clone(), 3, 1, None);
    let nest = p.new_sequence("Composite stand-in", settings, 2, 0, None);
    let bed = add_source(&mut p, "Tone bed", Generator::Tone { hz: 220.0, db: -24.0 });
    let insert_source = add_source(&mut p, "Insert", matte(&mut seed));

    let mut a_roll = Vec::new();
    for block in 0..6 {
        let start = block * 30 * FPS;
        let source = add_source(&mut p, &format!("A-roll {}", block + 1), matte(&mut seed));
        let id = place(&mut p, sequence, (TrackKind::Video, 0), source, start, 30 * FPS)?;
        a_roll.push(id);
        let param = add_brightness(clip(&mut p, sequence, id)?, 10.0)?;
        for (index, second) in (0..30).step_by(5).enumerate() {
            if block == 0 && second == 10 {
                continue;
            }
            param.put_keyframe(RATE.tick_of(second * FPS), ParamValue::Float(4.0 + index as f64 * 3.0));
        }
        if block == 0 {
            // Isolate a short linear-keyframe edit inside one 2 s window on otherwise 5 s-spaced A-roll.
            for (frame, value) in [(KEY_LEFT, 8.0), (KEY_AT, 20.0), (KEY_RIGHT, 11.0)] {
                param.put_keyframe(RATE.tick_of(frame), ParamValue::Float(value));
            }
        }
    }

    let nest_bed = add_source(&mut p, "Composite background", matte(&mut seed));
    let nest_detail = add_source(&mut p, "Composite detail", matte(&mut seed));
    place(&mut p, nest, (TrackKind::Video, 0), nest_bed, 0, 8 * FPS)?;
    let nest_inner = place(&mut p, nest, (TrackKind::Video, 1), nest_detail, 4 * FPS + 1, 2 * FPS - 2)?;
    add_brightness(clip(&mut p, nest, nest_inner)?, 5.0)?;
    let nest_outer = place(&mut p, sequence, (TrackKind::Video, 1), nest, 95 * FPS, 8 * FPS)?;

    let cutaway_source = add_source(&mut p, "Cutaway for relink", matte(&mut seed));
    let cutaway = place(&mut p, sequence, (TrackKind::Video, 1), cutaway_source, 13 * FPS, 2 * FPS)?;
    add_brightness(clip(&mut p, sequence, cutaway)?, 5.0)?;
    for block in 0..6 {
        // Each 30 s block has 9 s of V2. Block 3 has the 8 s nest and a 1 s cutaway.
        let cuts: &[(i64, i64)] = match block {
            0 => &[(17, 3), (26, 4)],
            3 => &[(25, 1)],
            _ => &[(13, 2), (17, 3), (26, 4)],
        };
        for &(offset, seconds) in cuts {
            let source = add_source(&mut p, &format!("Cutaway {block}-{offset}"), matte(&mut seed));
            place(&mut p, sequence, (TrackKind::Video, 1), source, (block * 30 + offset) * FPS, seconds * FPS)?;
        }
    }

    let graphic = p.add_item("Graphic", Label::Rose, ItemKind::Graphic { width: WIDTH, height: HEIGHT, rate: RATE }, None);
    let title = place(&mut p, sequence, (TrackKind::Video, 2), graphic, 22 * FPS, 45)?;
    clip(&mut p, sequence, title)?.effects.push(new_text_layer("A morning on the coast", Vec2::new(320.0, 1700.0), 96.0));

    // Use a synthesized audio bed because the cell has no media inputs. Split at the insert point.
    place(&mut p, sequence, (TrackKind::Audio, 0), bed, 0, INSERT_AT)?;
    place(&mut p, sequence, (TrackKind::Audio, 0), bed, INSERT_AT, LENGTH - INSERT_AT)?;

    let project = p;
    Ok(Fixture { project, sequence, first: a_roll[0], last: a_roll[5], cutaway, cutaway_source, title, nest, nest_outer, nest_inner, insert_source })
}

type AffectedFrames = Option<(i64, i64)>;

/// What an edit must and must not invalidate, in frames of the edited timeline.
#[derive(Clone, Copy, Default)]
struct Expect {
    /// Frames whose pixels the edit changes: every window overlapping them must get a new key.
    dependent: AffectedFrames,
    /// A ripple: windows from `.0` on moved by `.1` frames and must keep their keys.
    moved: Option<(i64, i64)>,
}

fn frame_range(item: &TrackItem) -> (i64, i64) {
    (RATE.frame_at(item.start), RATE.frame_at(item.end()))
}

enum Edit {
    Nudge(i64),
    AddKeyframe,
    TailTrim,
    CutawayEffect,
    TitleText,
    NestedEffect,
    RippleInsert,
    Relink,
    Display,
}

impl Edit {
    fn name(&self) -> String {
        match self {
            Self::Nudge(frames) => return format!("Keyframe nudge {frames:+} frames"),
            Self::AddKeyframe => "Add keyframe",
            Self::TailTrim => "Tail trim",
            Self::CutawayEffect => "Cutaway effect parameter",
            Self::TitleText => "Title text",
            Self::NestedEffect => "Edit inside nest",
            Self::RippleInsert => "Ripple insert",
            Self::Relink => "Relink one cutaway",
            Self::Display => "Display format",
        }
        .into()
    }

    fn apply(&self, f: &Fixture, p: &mut Project) -> Result<Expect> {
        let seq = f.sequence;
        let range = match *self {
            Self::Nudge(delta) => {
                let item = clip(p, seq, f.first)?;
                let start = RATE.frame_at(item.start);
                let param = brightness(item)?;
                let old_time = RATE.tick_of(KEY_AT);
                let value = param.value_at(old_time);
                if !param.remove_keyframe_at(old_time) {
                    return Err("fixture nudge target is missing".into());
                }
                param.put_keyframe(RATE.tick_of(KEY_AT + delta), value);
                // Linear interpolation changes between the enclosing keys, excluding their samples.
                (start + KEY_LEFT + 1, start + KEY_RIGHT)
            }
            Self::AddKeyframe => {
                let item = clip(p, seq, f.first)?;
                let start = RATE.frame_at(item.start);
                brightness(item)?.put_keyframe(RATE.tick_of(KEY_AT + 12), ParamValue::Float(27.0));
                (start + KEY_AT + 1, start + KEY_RIGHT)
            }
            Self::TailTrim => {
                let item = clip(p, seq, f.last)?;
                let end = RATE.frame_at(item.end());
                item.duration -= RATE.tick_of(10);
                (RATE.frame_at(item.end()), end)
            }
            Self::CutawayEffect => {
                let item = clip(p, seq, f.cutaway)?;
                brightness(item)?.value = ParamValue::Float(30.0);
                frame_range(item)
            }
            Self::TitleText => {
                let title = clip(p, seq, f.title)?;
                title.effect_mut(TEXT_LAYER).and_then(|layer| layer.param_mut("text")).ok_or("missing title text")?.value =
                    ParamValue::Text("An evening on the coast".into());
                frame_range(title)
            }
            Self::NestedEffect => {
                let item = clip(p, f.nest, f.nest_inner)?;
                brightness(item)?.value = ParamValue::Float(35.0);
                let (start, end) = frame_range(item);
                let outer = clip(p, seq, f.nest_outer)?;
                // The nest is played forward at 1x, so the inner edit translates by the outer offset.
                let offset = RATE.frame_at(outer.start - outer.source_in);
                (start + offset, end + offset)
            }
            Self::RippleInsert => {
                let at = RATE.tick_of(INSERT_AT);
                let shift = RATE.tick_of(FPS);
                let q = p.sequence_mut(seq).ok_or("missing sequence")?;
                for track in q.video_tracks.iter_mut().chain(q.audio_tracks.iter_mut()) {
                    for item in track.items.iter_mut().filter(|item| item.start >= at) {
                        item.start += shift;
                    }
                }
                place(p, seq, (TrackKind::Video, 0), f.insert_source, INSERT_AT, FPS)?;
                // Nothing straddles the insert point: only the inserted second is new, the rest moves.
                return Ok(Expect { dependent: Some((INSERT_AT, INSERT_AT + FPS)), moved: Some((INSERT_AT, FPS)) });
            }
            Self::Relink => {
                let source = p.item_mut(f.cutaway_source).and_then(|item| item.as_media_mut()).ok_or("missing cutaway source")?;
                *source = media("Relinked cutaway", Generator::ColorMatte { color: [0.95, 0.85, 0.15, 1.0] });
                frame_range(clip(p, seq, f.cutaway)?)
            }
            Self::Display => {
                p.sequence_mut(seq).ok_or("missing sequence")?.settings.display = TimeDisplay::Frames;
                return Ok(Expect::default());
            }
        };
        Ok(Expect { dependent: Some(range), moved: None })
    }
}

fn bind<I>(identity: I, segment: fn(&Project, ItemId, &I) -> Vec<Segment>) -> impl Fn(&Project, ItemId) -> Vec<Segment> {
    move |project, sequence| segment(project, sequence, &identity)
}

fn measure(project: &Project, sequence: ItemId, segments: impl Fn(&Project, ItemId) -> Vec<Segment>, reps: usize) -> (Vec<Segment>, f64) {
    let windows = segments(project, sequence);
    let mut times: Vec<_> = (0..reps)
        .map(|_| {
            let start = Instant::now();
            let measured = black_box(segments(black_box(project), sequence));
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            drop(measured);
            ms
        })
        .collect();
    times.sort_unstable_by(f64::total_cmp);
    (windows, times[reps / 2])
}

fn dirty_minimum(before: &[Segment], after: &[Segment], affected: AffectedFrames) -> usize {
    let Some((start, end)) = affected else { return 0 };
    let overlaps = |s: &&Segment, start, end| start < end && s.first_frame < end && start < s.first_frame + s.frames;
    let before_end = before.last().map_or(0, |s| s.first_frame + s.frames);
    // Use the original grid (including removed tail frames). For newly appended frames, use the
    // new grid. This fixture has a continuous original timeline with no internal gaps.
    before.iter().filter(|s| overlaps(s, start, end)).count() + after.iter().filter(|s| overlaps(s, start.max(before_end), end)).count()
}

/// Window by window, whether the edit invalidated what it must and kept what it must.
///
/// * dependent: overlaps the edited frames; must not reuse any earlier key.
/// * unaffected: the earlier timeline had a window with the same bounds (after undoing a ripple);
///   must keep that window's key.
/// * regridded: the edit changed the window's bounds (a trimmed stretch); its frame count is part
///   of the key, and it must not reuse any earlier key either.
/// * removed: earlier windows that no window of the edited timeline maps back to.
fn checks(before: &[Segment], after: &[Segment], expect: Expect) -> Value {
    let before_keys: HashSet<&str> = before.iter().map(|s| s.hash.as_str()).collect();
    let before_at: HashMap<(i64, i64), &str> = before.iter().map(|s| ((s.first_frame, s.frames), s.hash.as_str())).collect();
    let origin = |frame: i64| match expect.moved {
        Some((from, shift)) if frame >= from + shift => frame - shift,
        _ => frame,
    };
    let overlaps = |s: &Segment| expect.dependent.is_some_and(|(start, end)| start < end && s.first_frame < end && start < s.first_frame + s.frames);
    let (mut dependent, mut unaffected, mut regridded) = (0, 0, 0);
    let (mut missed, mut changed) = (Vec::new(), Vec::new());
    let mut mapped = HashSet::new();
    for s in after {
        let earlier = (!overlaps(s)).then(|| before_at.get(&(origin(s.first_frame), s.frames))).flatten();
        match earlier {
            Some(&old) => {
                unaffected += 1;
                mapped.insert((origin(s.first_frame), s.frames));
                if old != s.hash {
                    changed.push(s.first_frame);
                }
            }
            None => {
                if overlaps(s) {
                    dependent += 1;
                } else {
                    regridded += 1;
                }
                if before_keys.contains(s.hash.as_str()) {
                    missed.push(s.first_frame);
                }
            }
        }
    }
    let removed = before.iter().filter(|s| !mapped.contains(&(s.first_frame, s.frames)) && !overlaps(s)).count();
    json!({
        "dependent_windows": dependent,
        "dependent_kept_key": missed,
        "unaffected_windows": unaffected,
        "unaffected_changed_key": changed,
        "regridded_windows": regridded,
        "removed_windows": removed
    })
}

fn row(name: &str, before: &[Segment], after: &[Segment], dirty: usize, expect: Expect, ms: f64) -> Result<Value> {
    if after.is_empty() {
        return Err(format!("{name}: empty video segments").into());
    }
    let before_keys: HashSet<&str> = before.iter().map(|s| s.hash.as_str()).collect();
    let rekeyed: Vec<_> = after.iter().filter(|s| !before_keys.contains(s.hash.as_str())).collect();
    Ok(json!({
        "edit": name,
        "affected_frames": expect.dependent,
        "moved": expect.moved,
        "checks": checks(before, after, expect),
        "counts": {
            "segments": after.len(),
            "rekeyed": rekeyed.len(),
            "dirty_minimum": dirty,
            "rekeyed_frames": rekeyed.iter().map(|s| s.frames).sum::<i64>()
        },
        "median_ms": ms,
        "ms_per_segment": ms / after.len() as f64
    }))
}

fn main() -> Result<()> {
    let [sha, seed, reps, output]: [String; 4] =
        std::env::args().skip(1).collect::<Vec<_>>().try_into().map_err(|_| "usage: m21_window_keys SHA SEED ODD_REPS OUTPUT")?;
    let seed = seed.parse::<u64>()?;
    let reps = reps.parse::<usize>()?;
    if reps % 2 != 1 {
        return Err("repetitions must be positive and odd".into());
    }

    // The workflow replaces this one line on the fixed, pre-FC1 baseline checkout.
    let (scheme, segments) = ("windowed", bind(preview::RenderIdentity::current(false), preview::video_segments));

    let f = fixture(seed)?;
    let (before, ms) = measure(&f.project, f.sequence, &segments, reps);
    let mut rows = vec![row("Unedited", &before, &before, 0, Expect::default(), ms)?];
    let edits = [
        Edit::Nudge(-1),
        Edit::Nudge(1),
        Edit::Nudge(-10),
        Edit::Nudge(10),
        Edit::AddKeyframe,
        Edit::TailTrim,
        Edit::CutawayEffect,
        Edit::TitleText,
        Edit::NestedEffect,
        Edit::RippleInsert,
        Edit::Relink,
        Edit::Display,
    ];
    for edit in edits {
        let mut p = f.project.clone();
        let expect = edit.apply(&f, &mut p)?;
        let (after, ms) = measure(&p, f.sequence, &segments, reps);
        rows.push(row(&edit.name(), &before, &after, dirty_minimum(&before, &after, expect.dependent), expect, ms)?);
    }
    let report = json!({
        "inputs": {
            "sha": sha, "seed": seed, "reps": reps, "warmup_calls": 1, "profile": "release", "gpu": false, "key_scheme": scheme,
            "fixture": "M21 generated F1 shape", "width": WIDTH, "height": HEIGHT, "fps": FPS, "frames": LENGTH, "v2_cutaway_frames": CUTAWAY_FRAMES
        },
        "labels": {
            "affected_frames": "I", "moved": "I", "dirty_minimum": "I",
            "dependent_windows": "I", "unaffected_windows": "I",
            "segments": "M", "rekeyed": "M", "rekeyed_frames": "M",
            "dependent_kept_key": "M", "unaffected_changed_key": "M",
            "regridded_windows": "M", "removed_windows": "M",
            "median_ms": "M (whole sequence)", "ms_per_segment": "M (amortized)"
        },
        "rows": rows
    });
    std::fs::write(output, serde_json::to_vec_pretty(&report)?)?;
    Ok(())
}
