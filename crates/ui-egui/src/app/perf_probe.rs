//! The UI-pass probe behind `perf.stats.ui`: counts, separately, the repaint requests the main
//! window received (by call site), the UI passes that completed, the distinct pictures the
//! Program monitor showed and the GPU composites, over a window that runs from launch or from
//! the last `perf.stats {"reset": true}`.
//!
//! Requests are read at the beginning of the app's logic (`FilmcraftApp::logic_inner`,
//! which every host runs first in a UI pass and alone in a hidden window's logic-only tick) from
//! egui's own record ([`egui::Context::repaint_causes`]: every `request_repaint*` call since the
//! previous pass began), so several requests one pass satisfies count as several requests and one
//! pass. Every root UI pass counts, with its time, when its logic began inside the window: a pass
//! egui discards and runs again held the UI thread as long as any other, so a slow first pass is
//! never hidden by a fast replay (the replay is timed from the end of the discarded one). The
//! boundary is the app's root UI submission, not a frame the display showed.

use std::collections::{BTreeMap, VecDeque};

use serde_json::{Value, json};

use crate::frames::{FrameKey, Target};

/// Distinct request causes kept; later new causes are counted under `otherCauses`.
const MAX_CAUSES: usize = 128;
/// Most recent times kept per series (about two minutes at 120 passes a second); the percentiles
/// cover these, `max` covers the whole window.
const MAX_SAMPLES: usize = 16_384;

#[derive(Default)]
pub(crate) struct PerfProbe {
    started_at: f64,
    requests: u64,
    by_cause: BTreeMap<String, u64>,
    other_causes: u64,
    passes: u64,
    discarded: u64,
    viewer_frames: u64,
    /// The Program monitor's last picture as (target, frame, revision): a new preview size or
    /// draft decode of the same picture is not a new frame, another sequence at the same frame is.
    last_picture: Option<(Target, i64, u64)>,
    last_composite: Option<FrameKey>,
    pass_ms: Samples,
    composite_ms: Samples,
    tick_started: Option<web_time::Instant>,
}

/// Times in ms: the most recent [`MAX_SAMPLES`] plus the count and the maximum of all of them.
#[derive(Default)]
struct Samples {
    recent: VecDeque<f32>,
    count: u64,
    max: Option<f32>,
}

impl Samples {
    fn push(&mut self, ms: f32) {
        if self.recent.len() == MAX_SAMPLES {
            self.recent.pop_front();
        }
        self.recent.push_back(ms);
        self.count += 1;
        self.max = Some(self.max.map_or(ms, |m| m.max(ms)));
    }

    fn to_json(&self) -> Value {
        let mut sorted: Vec<f32> = self.recent.iter().copied().collect();
        sorted.sort_by(f32::total_cmp);
        json!({
            "samples": sorted.len(),
            "dropped": self.count - sorted.len() as u64,
            "p50": nearest_rank(&sorted, 50),
            "p95": nearest_rank(&sorted, 95),
            "max": self.max,
        })
    }
}

impl PerfProbe {
    /// Start a new window at app time `now`. The pass that asks is not counted in it; the last
    /// picture and composite are kept, so an unchanged picture is not a new frame.
    pub(crate) fn reset(&mut self, now: f64) {
        *self = PerfProbe { started_at: now, last_picture: self.last_picture, last_composite: self.last_composite, ..PerfProbe::default() };
    }

    /// The app's logic began (in a UI pass or logic-only): count the requests that led to it and
    /// time the pass from here.
    pub(crate) fn begin_tick(&mut self, ctx: &egui::Context) {
        if ctx.viewport_id() != egui::ViewportId::ROOT {
            return;
        }
        self.tick_started = Some(web_time::Instant::now());
        for cause in ctx.repaint_causes() {
            self.requests += 1;
            let key = cause_key(&cause);
            if let Some(n) = self.by_cause.get_mut(&key) {
                *n += 1;
            } else if self.by_cause.len() < MAX_CAUSES {
                self.by_cause.insert(key, 1);
            } else {
                self.other_causes += 1;
            }
        }
    }

    /// A root UI pass ended with the Program monitor showing `picture` and the GPU's last
    /// composite `composite` (its key and ms). Not counted when its logic did not begin in this
    /// window. A pass egui will discard counts and is timed like any other (it held the UI thread),
    /// but what it showed does not: the replay that follows is timed from here.
    pub(crate) fn end_pass(&mut self, ctx: &egui::Context, picture: Option<FrameKey>, composite: Option<(FrameKey, f32)>) {
        if ctx.viewport_id() != egui::ViewportId::ROOT {
            return;
        }
        let Some(t0) = self.tick_started.take() else { return };
        self.passes += 1;
        self.pass_ms.push(t0.elapsed().as_secs_f32() * 1000.0);
        if ctx.will_discard() {
            self.discarded += 1;
            self.tick_started = Some(web_time::Instant::now());
            return;
        }
        let picture = picture.map(|k| (k.target, k.frame, k.revision));
        if picture.is_some() && picture != self.last_picture {
            self.viewer_frames += 1;
            self.last_picture = picture;
        }
        if let Some((key, ms)) = composite
            && Some(key) != self.last_composite
        {
            self.composite_ms.push(ms);
            self.last_composite = Some(key);
        }
    }

    /// The window's counts at app time `now`.
    pub(crate) fn snapshot(&self, now: f64) -> Value {
        let elapsed = now - self.started_at;
        json!({
            "elapsedS": elapsed,
            "repaintRequests": {"total": self.requests, "byCause": self.by_cause, "otherCauses": self.other_causes},
            "uiPasses": self.passes,
            "discardedPasses": self.discarded,
            "passesPerS": if elapsed > 0.0 { self.passes as f64 / elapsed } else { 0.0 },
            "viewerFrames": self.viewer_frames,
            "passMs": self.pass_ms.to_json(),
            "compositeMs": self.composite_ms.to_json(),
        })
    }
}

/// `file:line` of the request (`file:line reason` when it gives one). Workspace files keep their
/// relative path; an absolute path is cut to `<crate dir>/src/...`, or to its file name when it
/// has no `src` directory, so no machine path leaves the app.
fn cause_key(cause: &egui::RepaintCause) -> String {
    let file = cause.file.replace('\\', "/");
    let file = if file.starts_with('/') || file.contains(":/") {
        match file.rfind("/src/") {
            Some(src) => file[file[..src].rfind('/').map_or(0, |i| i + 1)..].to_string(),
            None => file.rsplit('/').next().unwrap_or_default().to_string(),
        }
    } else {
        file
    };
    if cause.reason.is_empty() { format!("{file}:{}", cause.line) } else { format!("{file}:{} {}", cause.line, cause.reason) }
}

/// The nearest-rank percentile `p` of ascending `sorted`; `None` when empty.
fn nearest_rank(sorted: &[f32], p: usize) -> Option<f32> {
    let rank = (p * sorted.len()).div_ceil(100).max(1);
    sorted.get(rank - 1).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank_picks_a_sample_at_or_above_the_rank() {
        let sorted: Vec<f32> = (1..=20).map(|i| i as f32).collect();
        assert_eq!(nearest_rank(&sorted, 50), Some(10.0));
        assert_eq!(nearest_rank(&sorted, 95), Some(19.0));
        assert_eq!(nearest_rank(&[7.0], 95), Some(7.0));
        assert_eq!(nearest_rank(&[], 50), None);
    }

    #[test]
    fn no_absolute_path_leaves_the_app() {
        let at = |file| cause_key(&egui::RepaintCause { file, line: 7, reason: "".into() });
        assert_eq!(at("/home/ci/.cargo/git/checkouts/egui-1/b977/crates/egui/src/context.rs"), "egui/src/context.rs:7");
        assert_eq!(at("C:\\Users\\ci\\.cargo\\registry\\src\\x\\winit-1\\src\\lib.rs"), "winit-1/src/lib.rs:7");
        assert_eq!(at("/Users/someone/build/generated.rs"), "generated.rs:7");
        assert_eq!(at("crates/ui-egui/src/app/frame.rs"), "crates/ui-egui/src/app/frame.rs:7");
    }

    /// A pass egui discards and runs again counts as a pass of its own, with its own time, so a
    /// slow first pass is not hidden behind a fast replay.
    #[test]
    fn a_discarded_pass_counts_and_is_timed() {
        let ctx = egui::Context::default();
        let mut probe = PerfProbe::default();
        let mut first = true;
        // As the app does: its logic begins each pass; the first pass asks to be discarded.
        ctx.run_ui(egui::RawInput::default(), |ui| {
            probe.begin_tick(ui.ctx());
            if std::mem::take(&mut first) {
                ui.ctx().request_discard("test");
            }
            probe.end_pass(ui.ctx(), None, None);
        })
        .drop_without_applying_deltas();
        let v = probe.snapshot(1.0);
        assert_eq!(v["uiPasses"], 2, "{v}");
        assert_eq!(v["discardedPasses"], 1, "{v}");
        assert_eq!(v["passMs"]["samples"], 2, "both passes are timed: {v}");
    }

    /// Past the kept samples the oldest go, but the maximum is of the whole window.
    #[test]
    fn the_window_max_outlives_the_kept_samples() {
        let mut s = Samples::default();
        s.push(500.0);
        for _ in 0..MAX_SAMPLES {
            s.push(1.0);
        }
        let v = s.to_json();
        assert_eq!(v["samples"].as_u64().unwrap() + v["dropped"].as_u64().unwrap(), s.count);
        assert!(v["max"].as_f64().unwrap() > v["p95"].as_f64().unwrap(), "{v}");
    }
}
