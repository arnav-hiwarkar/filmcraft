//! Graphic clips: text and shape layers drawn as vectors straight into the output (no resampling),
//! with fill, up to two strokes (outer / centre / inner), a background box and a drop shadow.
//! Each layer is rasterised into a tight premultiplied linear-light image. A byte-capped cache
//! shares identical rasters across whole-pixel placements.
//!
//! [`item_layer_specs`] evaluates a graphic clip's layers the way they are shown: keyframes read
//! through Responsive Design – Time, per-character style runs, responsive pins resolved (pinned
//! layers move, pinned shapes resize), and the roll / crawl offset applied to every layer.

use std::collections::{HashMap, hash_map::DefaultHasher};
use std::fmt::{self, Write};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use filmcraft_geom::{Affine, Vec2};
use filmcraft_project::graphic::{LayerContent, LayerSpec, LinearGradient, ShapeProps, Stroke, StrokeStyle, TextProps, eval_layer};
use filmcraft_project::graphic_design::{GraphicMeta, PinNode, remap_time, resolve_pins, roll_offset};
use filmcraft_project::{EffectInstance, TrackItem};
use filmcraft_text::raster::{Xform, apply, fill_into, xform_scale};
use filmcraft_text::{Align, Caps, Layout, Mask, ParagraphStyle, StrokeKind, StyleRun, TextStyle, layout_rich, mask, render};
use filmcraft_time::Tick;
use rayon::prelude::*;

use crate::graphics::{premul_linear, premul_linear_lerp};
use crate::image::Image;

/// f64 affine → the text crate's f32 transform.
pub fn xform(a: &Affine) -> Xform {
    [a.a as f32, a.b as f32, a.c as f32, a.d as f32, a.e as f32, a.f as f32]
}

/// Layer pixels → graphic canvas pixels (position / anchor / scale / rotation).
pub fn layer_matrix(spec: &LayerSpec) -> Affine {
    let t = &spec.transform;
    Affine::motion(t.position, t.scale, t.rotation, t.anchor)
}

/// Text style + paragraph style of a text layer.
pub fn text_styles(t: &TextProps) -> (TextStyle, ParagraphStyle) {
    (
        TextStyle {
            family: if t.font.is_empty() { filmcraft_text::fonts::DEFAULT_FAMILY.into() } else { t.font.clone() },
            style: if t.style.is_empty() { "Regular".into() } else { t.style.clone() },
            size: t.size,
            tracking: t.tracking,
            kerning: t.kerning,
            ligatures: t.ligatures,
            baseline_shift: t.baseline_shift,
            faux_bold: t.faux_bold,
            faux_italic: t.faux_italic,
            caps: caps_of(t.caps),
            underline: t.underline,
            strikethrough: t.strikethrough,
        },
        ParagraphStyle {
            align: match t.align {
                1 => Align::Center,
                2 => Align::Right,
                3 => Align::Justify,
                _ => Align::Left,
            },
            leading: t.leading,
            width: (t.box_width > 0.0 && !t.vertical).then_some(t.box_width),
            height: (t.box_width > 0.0 && t.box_height > 0.0 && !t.vertical).then_some(t.box_height),
            rtl: None,
            vertical: t.vertical,
        },
    )
}

fn caps_of(c: u32) -> Caps {
    match c {
        1 => Caps::All,
        2 => Caps::Small,
        _ => Caps::Normal,
    }
}

/// The per-character style runs of a text layer as text-engine runs (overrides applied to the
/// layer's style).
pub fn text_runs(t: &TextProps, base: &TextStyle) -> Vec<StyleRun> {
    t.runs
        .iter()
        .map(|(r, c)| StyleRun {
            range: r.clone(),
            style: TextStyle {
                family: c.font.clone().filter(|f| !f.is_empty()).unwrap_or_else(|| base.family.clone()),
                style: c.font_style.clone().filter(|f| !f.is_empty()).unwrap_or_else(|| base.style.clone()),
                size: c.size.map_or(base.size, |s| s.max(0.1)),
                tracking: c.tracking.unwrap_or(base.tracking),
                baseline_shift: c.baseline_shift.unwrap_or(base.baseline_shift),
                faux_bold: c.faux_bold.unwrap_or(base.faux_bold),
                faux_italic: c.faux_italic.unwrap_or(base.faux_italic),
                caps: c.caps.map_or(base.caps, caps_of),
                underline: c.underline.unwrap_or(base.underline),
                strikethrough: c.strikethrough.unwrap_or(base.strikethrough),
                ..base.clone()
            },
        })
        .collect()
}

/// The laid-out text of a text layer (cached by the text engine).
pub fn text_layout(t: &TextProps) -> Arc<Layout> {
    let (st, ps) = text_styles(t);
    let runs = text_runs(t, &st);
    layout_rich(&t.text, &st, &runs, &ps)
}

/// A shape layer's outline in layer pixels (centred on the layer origin).
pub fn shape_path(s: &ShapeProps) -> filmcraft_text::Path {
    let (w, h) = (s.size.0 / 2.0, s.size.1 / 2.0);
    match s.shape {
        1 => filmcraft_text::Path::ellipse(0.0, 0.0, w, h),
        2 => {
            let n = s.sides.max(3);
            let pts: Vec<(f32, f32)> = (0..n)
                .map(|i| {
                    let a = std::f32::consts::TAU * i as f32 / n as f32 - std::f32::consts::FRAC_PI_2;
                    (a.cos() * w, a.sin() * h)
                })
                .collect();
            filmcraft_text::Path::polygon(&pts)
        }
        3 if s.points.len() >= 3 => filmcraft_text::Path::polygon(&s.points.iter().map(|p| (p[0], p[1])).collect::<Vec<_>>()),
        _ => filmcraft_text::Path::round_rect(-w, -h, w, h, s.corner_radius),
    }
}

/// Content bounds `[x0, y0, x1, y1]` of a layer in layer pixels (text box or shape box).
pub fn layer_local_bounds(spec: &LayerSpec) -> [f32; 4] {
    match &spec.content {
        LayerContent::Text(t) => text_layout(t).bounds,
        LayerContent::Shape(s) => match shape_path(s).bounds() {
            Some(b) => [b.0, b.1, b.2, b.3],
            None => [0.0; 4],
        },
    }
}

/// The four corners of a layer's content box in graphic canvas pixels (selection boxes, hit
/// testing, alignment), clockwise from the top-left.
pub fn layer_quad(spec: &LayerSpec) -> [Vec2; 4] {
    let b = layer_local_bounds(spec);
    let m = layer_matrix(spec);
    [Vec2::new(b[0] as f64, b[1] as f64), Vec2::new(b[2] as f64, b[1] as f64), Vec2::new(b[2] as f64, b[3] as f64), Vec2::new(b[0] as f64, b[3] as f64)]
        .map(|p| m.apply(p))
}

/// A rendered layer: premultiplied linear RGBA at device position (`x`, `y`).
#[derive(Debug)]
pub struct LayerRaster {
    pub x: i32,
    pub y: i32,
    pub img: Image,
}

fn stroke_kind(k: u32) -> StrokeKind {
    match k {
        1 => StrokeKind::Center,
        2 => StrokeKind::Inner,
        _ => StrokeKind::Outer,
    }
}

fn bbox_of(m: &Xform, b: [f32; 4], pad: f32) -> [f32; 4] {
    let pts = [(b[0] - pad, b[1] - pad), (b[2] + pad, b[1] - pad), (b[0] - pad, b[3] + pad), (b[2] + pad, b[3] + pad)];
    let mut o = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
    for (x, y) in pts {
        let (a, c) = apply(m, x, y);
        o = [o[0].min(a), o[1].min(c), o[2].max(a), o[3].max(c)];
    }
    o
}

fn union(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

/// Over-composite `c` (premultiplied) through `m` into `px` (premultiplied RGBA, same size).
fn over_mask(px: &mut [f32], m: &Mask, c: [f32; 4]) {
    if c[3] <= 0.0 || m.w == 0 {
        return;
    }
    px.par_chunks_mut(4 * m.w).zip(m.a.par_chunks(m.w)).for_each(|(row, mrow)| {
        for (p, &a) in row.as_chunks_mut::<4>().0.iter_mut().zip(mrow) {
            if a > 0.0 {
                let k = 1.0 - c[3] * a;
                for i in 0..4 {
                    p[i] = c[i] * a + p[i] * k;
                }
            }
        }
    });
}

fn invert_xform(m: &Xform) -> Option<Xform> {
    let det = m[0] * m[3] - m[1] * m[2];
    if det.abs() < 1e-8 {
        return None;
    }
    let inv = 1.0 / det;
    let a = m[3] * inv;
    let b = -m[1] * inv;
    let c = -m[2] * inv;
    let d = m[0] * inv;
    Some([a, b, c, d, -(a * m[4] + c * m[5]), -(b * m[4] + d * m[5])])
}

/// Paint `grad` through `msk`. 0° runs left to right across `lb` in layer space; the angle is
/// clockwise on screen and turns with `inv` (the device→layer transform).
fn over_linear_gradient(px: &mut [f32], msk: &Mask, grad: &LinearGradient, lb: [f32; 4], inv: &Xform, origin: (i32, i32)) {
    if msk.w == 0 {
        return;
    }
    let (cx, cy) = ((lb[0] + lb[2]) * 0.5, (lb[1] + lb[3]) * 0.5);
    let (sin, cos) = grad.angle.to_radians().sin_cos();
    let (ax, ay) = (cos, sin);
    let corners = [(lb[0], lb[1]), (lb[2], lb[1]), (lb[0], lb[3]), (lb[2], lb[3])];
    let half = corners.iter().map(|(x, y)| ((x - cx) * ax + (y - cy) * ay).abs()).fold(1e-3_f32, f32::max);
    let w = msk.w;
    let (start, end) = (grad.start, grad.end);
    let center = 1.0 - grad.offset / 50.0;
    px.par_chunks_mut(4 * w).enumerate().for_each(|(row, dest)| {
        let py = origin.1 as f32 + row as f32 + 0.5;
        let mrow = &msk.a[row * w..(row + 1) * w];
        for (col, (p, &cov)) in dest.as_chunks_mut::<4>().0.iter_mut().zip(mrow).enumerate() {
            if cov <= 0.0 {
                continue;
            }
            let (lx, ly) = apply(inv, origin.0 as f32 + col as f32 + 0.5, py);
            let t = (((((lx - cx) * ax + (ly - cy) * ay) / half) + center) * 0.5).clamp(0.0, 1.0);
            let c = premul_linear_lerp(start, end, t);
            let k = 1.0 - c[3] * cov;
            for i in 0..4 {
                p[i] = c[i] * cov + p[i] * k;
            }
        }
    });
}

/// The style runs that own at least one glyph or decoration (run 0, the base style, always counts).
/// Runs without any cannot paint, so they must not cost a colour group and its full-size mask.
fn used_runs(layout: &Layout) -> Vec<bool> {
    let mut used = vec![false; layout.glyphs.iter().map(|g| g.run).chain(layout.underline_runs.iter().copied()).max().map_or(1, |m| m as usize + 1)];
    used[0] = true;
    for r in layout.glyphs.iter().map(|g| g.run).chain(layout.underline_runs.iter().copied()) {
        used[r as usize] = true;
    }
    used
}

/// Most colour groups (each a full-size mask and a pass over it) painted for one layer: about a
/// billion pixel visits. Groups past it are not painted.
fn max_groups(cover: &Mask) -> usize {
    ((1usize << 30) / cover.w.saturating_mul(cover.h).max(1)).max(1)
}

/// Group text runs by their effective colour, including unstyled text (run 0). Only `used` runs
/// are grouped, at most `max` groups.
fn color_groups(color: [f32; 4], overrides: &[Option<[f32; 4]>], used: &[bool], max: usize) -> Vec<([f32; 4], Vec<u16>)> {
    let mut groups: Vec<([f32; 4], Vec<u16>)> = Vec::new();
    let mut index: HashMap<[u32; 4], usize> = HashMap::new();
    for (r, col) in std::iter::once(color).chain(overrides.iter().map(|c| c.unwrap_or(color))).enumerate() {
        let Ok(run) = u16::try_from(r) else { break };
        if !used.get(r).copied().unwrap_or(false) {
            continue;
        }
        match index.get(&col.map(f32::to_bits)) {
            Some(&g) => groups[g].1.push(run),
            None if groups.len() < max => {
                index.insert(col.map(f32::to_bits), groups.len());
                groups.push((col, vec![run]));
            }
            None => {}
        }
    }
    groups
}

/// Solid fill, one mask per distinct colour when text runs carry their own.
fn paint_solid(px: &mut [f32], cover: &Mask, color: [f32; 4], text: Option<&Layout>, m: &Xform, run_fills: &[Option<[f32; 4]>], origin: (i32, i32)) {
    let Some(layout) = text.filter(|_| run_fills.iter().any(Option::is_some)) else {
        over_mask(px, cover, premul_linear(color));
        return;
    };
    for (col, runs) in color_groups(color, run_fills, &used_runs(layout), max_groups(cover)) {
        let mut m_run = Mask::new(cover.w, cover.h);
        for r in runs {
            render::draw_run(layout, m, &mut m_run, origin, Some(r));
        }
        over_mask(px, &m_run, premul_linear(col));
    }
}

/// Shared coverage and coordinates for both strokes. Colour groups are rasterised one at a time,
/// keeping memory bounded even when every character has a distinct stroke colour.
struct StrokeCoverage<'a> {
    cover: &'a Mask,
    text: Option<&'a Layout>,
    transform: &'a Xform,
    origin: (i32, i32),
    scale: f32,
    filled: bool,
}

struct StrokeGroup {
    style: StrokeStyle,
    runs: Vec<u16>,
}

struct StrokePlan {
    groups: Vec<StrokeGroup>,
    /// A uniform layer keeps the existing one-mask fast path.
    whole: Option<Mask>,
}

impl StrokeCoverage<'_> {
    fn mask(&self, source: &Mask, stroke: &StrokeStyle) -> Mask {
        let mut sm = mask::stroke(source, stroke.width * self.scale, stroke_kind(stroke.kind));
        // Outer coverage includes the glyph for a seamless fill. With Fill off, retain only
        // the ring outside all glyphs, including neighbours with another stroke colour.
        if !self.filled && stroke.kind != 1 && stroke.kind != 2 {
            sm.a.iter_mut().zip(&self.cover.a).for_each(|(v, c)| *v = v.min(1.0 - c));
        }
        sm
    }

    fn prepare(&self, stroke: &Stroke) -> StrokePlan {
        if self.text.is_none() || stroke.runs.iter().all(|s| *s == stroke.style) {
            return StrokePlan { groups: vec![StrokeGroup { style: stroke.style, runs: Vec::new() }], whole: Some(self.mask(self.cover, &stroke.style)) };
        }
        let mut groups: Vec<StrokeGroup> = Vec::new();
        let used = self.text.map(used_runs).unwrap_or_default();
        let max = max_groups(self.cover);
        for (r, style) in std::iter::once(stroke.style).chain(stroke.runs.iter().copied()).enumerate() {
            let Ok(run) = u16::try_from(r) else { break };
            if !style.active() || !used.get(r).copied().unwrap_or(false) {
                continue;
            }
            match groups.iter().position(|g| g.style == style) {
                Some(g) => groups[g].runs.push(run),
                None if groups.len() < max => groups.push(StrokeGroup { style, runs: vec![run] }),
                None => {}
            }
        }
        StrokePlan { groups, whole: None }
    }

    /// Visit one coverage mask at a time, grouping independently of unrelated fill/font runs.
    fn visit(&self, plan: &StrokePlan, keep: impl Fn(u32) -> bool, mut paint: impl FnMut(&Mask, StrokeStyle)) {
        for group in &plan.groups {
            if !group.style.active() || !keep(group.style.kind) {
                continue;
            }
            if let Some(whole) = &plan.whole {
                paint(whole, group.style);
                continue;
            }
            let Some(layout) = self.text else { continue };
            let mut coverage = Mask::new(self.cover.w, self.cover.h);
            for &run in &group.runs {
                render::draw_run(layout, self.transform, &mut coverage, self.origin, Some(run));
            }
            paint(&self.mask(&coverage, &group.style), group.style);
        }
    }
}

/// Gradient for runs that have no fill of their own; runs with a fill stay that solid colour.
struct MixedGradient<'a> {
    px: &'a mut [f32],
    cover: &'a Mask,
    grad: &'a LinearGradient,
    bounds: [f32; 4],
    inverse: &'a Xform,
    origin: (i32, i32),
    layout: &'a Layout,
    transform: &'a Xform,
    run_fills: &'a [Option<[f32; 4]>],
}

fn paint_mixed_gradient(input: MixedGradient<'_>) {
    let MixedGradient { px, cover, grad, bounds, inverse, origin, layout, transform, run_fills } = input;
    let mut grad_mask = Mask::new(cover.w, cover.h);
    render::draw_run(layout, transform, &mut grad_mask, origin, Some(0));
    let mut solids: Vec<([f32; 4], Vec<u16>)> = Vec::new();
    let used = used_runs(layout);
    let max = max_groups(cover);
    for (i, fill) in run_fills.iter().enumerate() {
        let Ok(run) = u16::try_from(i + 1) else { break };
        if !used.get(i + 1).copied().unwrap_or(false) {
            continue; // owns no glyph: nothing to paint
        }
        if let Some(col) = fill {
            match solids.iter().position(|g| g.0 == *col) {
                Some(g) => solids[g].1.push(run),
                None if solids.len() < max => solids.push((*col, vec![run])),
                None => {}
            }
        } else {
            render::draw_run(layout, transform, &mut grad_mask, origin, Some(run));
        }
    }
    over_linear_gradient(px, &grad_mask, grad, bounds, inverse, origin);
    for (col, runs) in solids {
        let mut m_run = Mask::new(cover.w, cover.h);
        for r in runs {
            render::draw_run(layout, transform, &mut m_run, origin, Some(r));
        }
        over_mask(px, &m_run, premul_linear(col));
    }
}

struct RasterPlan {
    origin: (i32, i32),
    size: (usize, usize),
    scale: f32,
    bounds: [f32; 4],
    text: Option<Arc<Layout>>,
    shape: Option<filmcraft_text::Path>,
    background: Option<filmcraft_text::Path>,
    shadow_dev: (f32, f32),
}

fn raster_plan(spec: &LayerSpec, m: &Xform, cw: usize, ch: usize) -> Option<RasterPlan> {
    if !spec.enabled || spec.transform.opacity <= 0.0 {
        return None;
    }
    let s = xform_scale(m).max(1e-6);
    let ap = &spec.appearance;
    let text = match &spec.content {
        LayerContent::Text(t) => {
            let l = text_layout(t);
            if l.glyphs.is_empty() && l.underlines.is_empty() && ap.background.is_none() {
                return None;
            }
            Some(l)
        }
        LayerContent::Shape(_) => None,
    };
    let mut shape = match &spec.content {
        LayerContent::Shape(sh) => Some(shape_path(sh)),
        _ => None,
    };
    let lb = match &text {
        Some(l) => l.bounds,
        None => shape.as_ref().and_then(filmcraft_text::Path::bounds).map_or([0.0; 4], |(x0, y0, x1, y1)| [x0, y0, x1, y1]),
    };
    let stroke_out = ap
        .strokes
        .iter()
        .flat_map(|stroke| std::iter::once(stroke.style).chain(stroke.runs.iter().copied()))
        .filter(StrokeStyle::active)
        .map(|stroke| {
            if stroke.kind == 2 {
                0.0
            } else if stroke.kind == 1 {
                stroke.width / 2.0
            } else {
                stroke.width
            }
        })
        .fold(0.0f32, f32::max);
    let overhang = text.as_ref().map_or(0.0, |l| l.glyphs.iter().map(|g| g.size).fold(0.0f32, f32::max) * 0.35);
    let mut bb = bbox_of(m, lb, overhang + stroke_out + 2.0 / s);
    if let Some((_, pad, _)) = ap.background {
        bb = union(bb, bbox_of(m, lb, pad + 1.0 / s));
    }
    let mut shadow_dev = (0.0f32, 0.0f32);
    if let Some(sh) = &ap.shadow {
        // the offset is in layer space, so it turns and scales with the layer
        shadow_dev = (m[0] * sh.offset.0 + m[2] * sh.offset.1, m[1] * sh.offset.0 + m[3] * sh.offset.1);
        let grow = (sh.size + sh.blur) * s + 2.0;
        bb = union(bb, [bb[0] + shadow_dev.0 - grow, bb[1] + shadow_dev.1 - grow, bb[2] + shadow_dev.0 + grow, bb[3] + shadow_dev.1 + grow]);
    }
    // clip to the canvas, keeping enough margin for blur to read content just outside it
    let margin = ap.shadow.as_ref().map_or(2.0, |sh| (sh.blur + sh.size) * s + shadow_dev.0.abs().max(shadow_dev.1.abs()) + 2.0);
    let x0 = bb[0].floor().max(-margin) as i32;
    let y0 = bb[1].floor().max(-margin) as i32;
    let x1 = bb[2].ceil().min(cw as f32 + margin) as i32;
    let y1 = bb[3].ceil().min(ch as f32 + margin) as i32;
    if x1 <= x0 || y1 <= y0 || x1 <= 0 || y1 <= 0 || x0 >= cw as i32 || y0 >= ch as i32 {
        return None;
    }
    let (w, h) = ((x1 - x0) as usize, (y1 - y0) as usize);
    if w * h > 64 << 20 {
        return None;
    }
    if let Some(p) = &mut shape {
        p.transform(m);
    }
    let background = ap.background.map(|(_, pad, r)| filmcraft_text::Path::round_rect(lb[0] - pad, lb[1] - pad, lb[2] + pad, lb[3] + pad, r).transformed(m));
    Some(RasterPlan { origin: (x0, y0), size: (w, h), scale: s, bounds: lb, text, shape, background, shadow_dev })
}

/// Rasterise one layer with layer→device transform `m`, clipped to a `cw`×`ch` canvas.
pub fn raster_layer(spec: &LayerSpec, m: &Xform, cw: usize, ch: usize) -> Option<LayerRaster> {
    let plan = raster_plan(spec, m, cw, ch)?;
    Some(raster_from_plan(spec, m, plan))
}

fn raster_from_plan(spec: &LayerSpec, m: &Xform, plan: RasterPlan) -> LayerRaster {
    let RasterPlan { origin: (x0, y0), size: (w, h), scale: s, bounds: lb, text, shape, background, shadow_dev } = plan;
    let ap = &spec.appearance;
    let mut cover = Mask::new(w, h);
    if let Some(l) = &text {
        render::draw(l, m, &mut cover, (x0, y0));
    }
    if let Some(p) = &shape {
        fill_into(p, &mut cover, -x0 as f32, -y0 as f32);
    }
    let stroke_cover = StrokeCoverage { cover: &cover, text: text.as_deref(), transform: m, origin: (x0, y0), scale: s, filled: ap.fill.is_some() };
    let strokes: Vec<_> = ap.strokes.iter().map(|stroke| stroke_cover.prepare(stroke)).collect();
    let outer = |k: u32| k != 1 && k != 2;
    let bg = background.zip(ap.background).map(|(p, (c, _, _))| {
        let mut bm = Mask::new(w, h);
        fill_into(&p, &mut bm, -x0 as f32, -y0 as f32);
        (bm, c)
    });
    let mut px = vec![0.0f32; w * h * 4];
    if let Some(sh) = &ap.shadow {
        let mut u = if ap.fill.is_some() { cover.clone() } else { Mask::new(w, h) };
        for stroke in &strokes {
            stroke_cover.visit(stroke, |_| true, |sm, _| u.max_with(sm));
        }
        if let Some((bm, _)) = &bg {
            u.max_with(bm);
        }
        if sh.size > 0.0 {
            u = mask::stroke(&u, sh.size * s, StrokeKind::Outer);
        }
        let u = mask::offset(&u, shadow_dev.0.round() as i32, shadow_dev.1.round() as i32);
        let u = mask::blur(&u, sh.blur * s / 3.0);
        over_mask(&mut px, &u, premul_linear(sh.color));
    }
    if let Some((bm, c)) = &bg {
        over_mask(&mut px, bm, premul_linear(*c));
    }
    // outer strokes sit under the fill; centre and inner strokes are drawn over it
    for stroke in strokes.iter().rev() {
        stroke_cover.visit(stroke, outer, |sm, style| over_mask(&mut px, sm, premul_linear(style.color)));
    }
    let run_fills: Vec<Option<[f32; 4]>> = match &spec.content {
        LayerContent::Text(t) => t.runs.iter().map(|(_, s)| s.fill).collect(),
        _ => Vec::new(),
    };
    if let Some(grad) = &ap.gradient
        && let Some(inv) = invert_xform(m)
    {
        if run_fills.iter().any(Option::is_some)
            && let Some(layout) = &text
        {
            paint_mixed_gradient(MixedGradient {
                px: &mut px,
                cover: &cover,
                grad,
                bounds: lb,
                inverse: &inv,
                origin: (x0, y0),
                layout,
                transform: m,
                run_fills: &run_fills,
            });
        } else {
            over_linear_gradient(&mut px, &cover, grad, lb, &inv, (x0, y0));
        }
    } else if let Some(c) = ap.fill {
        paint_solid(&mut px, &cover, c, text.as_deref(), m, &run_fills, (x0, y0));
    }
    for stroke in strokes.iter().rev() {
        stroke_cover.visit(stroke, |k| !outer(k), |sm, style| over_mask(&mut px, sm, premul_linear(style.color)));
    }
    let op = spec.transform.opacity;
    if op < 1.0 {
        px.iter_mut().for_each(|v| *v *= op);
    }
    LayerRaster { x: x0, y: y0, img: Image { w, h, px } }
}

// Allow full-canvas 4K rasters to stay cached. In-flight renders and caller
// references to evicted pixels have their own lifetimes.
const RASTER_CACHE_BYTES: usize = 256 << 20;
const RASTER_CACHE_ENTRIES: usize = 96;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum RasterKey {
    Exact(u64),
    Relative(u64),
}

type CachedRaster = Option<Arc<LayerRaster>>;

struct RasterEntry {
    last_used: u64,
    raster: CachedRaster,
    exact_placement: Option<RasterKey>,
}

#[derive(Clone, Copy)]
struct RasterPlacement {
    raster_key: RasterKey,
    origin: (i32, i32),
}

struct RasterCache {
    entries: HashMap<RasterKey, RasterEntry>,
    placements: HashMap<RasterKey, RasterPlacement>,
    bytes: usize,
    budget: usize,
    clock: u64,
}

impl RasterCache {
    fn new(budget: usize) -> Self {
        Self { entries: HashMap::new(), placements: HashMap::new(), bytes: 0, budget, clock: 0 }
    }

    fn get(&mut self, key: RasterKey) -> Option<CachedRaster> {
        let entry = self.entries.get_mut(&key)?;
        self.clock += 1;
        entry.last_used = self.clock;
        Some(entry.raster.clone())
    }

    fn get_placement(&mut self, exact: RasterKey, allow_move: bool) -> Option<Option<PlacedRaster>> {
        if allow_move && let Some(placement) = self.placements.get(&exact).copied() {
            return self.get(placement.raster_key).map(|hit| hit.map(|raster| PlacedRaster { origin: placement.origin, raster }));
        }
        self.get(exact).map(|hit| hit.map(|raster| PlacedRaster { origin: (raster.x, raster.y), raster }))
    }

    // Remember only the most recent exact placement of each relative entry. A stationary
    // layer can then skip planning, and the alias never owns a second pixel allocation.
    fn remember_placement(&mut self, exact: RasterKey, key: RasterKey, origin: (i32, i32)) {
        let Some(entry) = self.entries.get_mut(&key) else { return };
        if let Some(old) = entry.exact_placement.replace(exact) {
            self.placements.remove(&old);
        }
        self.placements.insert(exact, RasterPlacement { raster_key: key, origin });
    }

    fn admit(&mut self, key: RasterKey, raster: CachedRaster) -> CachedRaster {
        // A different caller may have filled this key while we drew. Keep the first allocation.
        if let Some(hit) = self.get(key) {
            return hit;
        }
        let bytes = raster_bytes(&raster);
        if bytes > self.budget {
            return raster;
        }
        while bytes > self.budget - self.bytes || self.entries.len() >= RASTER_CACHE_ENTRIES {
            let Some(key) = self.entries.iter().min_by_key(|(_, entry)| entry.last_used).map(|(&key, _)| key) else { break };
            if let Some(old) = self.entries.remove(&key) {
                if let Some(exact) = old.exact_placement {
                    self.placements.remove(&exact);
                }
                self.bytes -= raster_bytes(&old.raster);
            }
        }
        self.clock += 1;
        self.bytes += bytes;
        self.entries.insert(key, RasterEntry { last_used: self.clock, raster: raster.clone(), exact_placement: None });
        raster
    }
}

fn raster_bytes(raster: &CachedRaster) -> usize {
    raster.as_ref().map_or(0, |r| r.img.px.capacity() * size_of::<f32>())
}

fn raster_cache() -> &'static Mutex<RasterCache> {
    static CACHE: OnceLock<Mutex<RasterCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(RasterCache::new(RASTER_CACHE_BYTES)))
}

struct DebugHash<'a>(&'a mut DefaultHasher);

impl Write for DebugHash<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.write(s.as_bytes());
        Ok(())
    }
}

fn appearance_hash(spec: &LayerSpec, m: &Xform) -> DefaultHasher {
    let mut hash = DefaultHasher::new();
    // The supplied transform already includes the layer motion. Only opacity is read separately.
    let _ = write!(DebugHash(&mut hash), "{:?}{:?}", spec.content, spec.appearance);
    spec.transform.opacity.to_bits().hash(&mut hash);
    m[..4].iter().for_each(|v| v.to_bits().hash(&mut hash));
    hash
}

fn exact_key(mut hash: DefaultHasher, m: &Xform, cw: usize, ch: usize) -> RasterKey {
    (m[4].to_bits(), m[5].to_bits(), cw, ch).hash(&mut hash);
    RasterKey::Exact(hash.finish())
}

impl RasterPlan {
    fn relative_key(&self, mut hash: DefaultHasher, m: &Xform) -> Option<RasterKey> {
        let (x0, y0) = self.origin;
        let phase = [m[4] - m[4].floor(), m[5] - m[5].floor()].map(f32::to_bits);
        phase.hash(&mut hash);
        // Clipping sets the mask dimensions used by strokes and blur, even off the canvas.
        self.size.hash(&mut hash);
        // Hash the actual mask-space vertices produced after the device-space f32 transform.
        // Equal translation phases alone cannot prove that the two additions rounded alike.
        for path in [&self.shape, &self.background].into_iter().flatten() {
            path.contours.len().hash(&mut hash);
            for contour in &path.contours {
                contour.len().hash(&mut hash);
                for &(x, y) in contour {
                    ((x + (-x0 as f32)).to_bits(), (y + (-y0 as f32)).to_bits()).hash(&mut hash);
                }
            }
        }
        if let Some(layout) = &self.text {
            if !render::is_axis_uniform(m) || !layout.underlines.is_empty() {
                return None;
            }
            for g in &layout.glyphs {
                if g.size * m[0] < 0.5 {
                    continue;
                }
                // Match draw_run's glyph placement after absolute rounding (including ties).
                let (x, y) = apply(m, g.x, g.y);
                let xi = x.floor();
                (i64::from(xi as i32) - i64::from(x0), i64::from(y.round() as i32) - i64::from(y0), (x - xi).to_bits()).hash(&mut hash);
            }
        }
        Some(RasterKey::Relative(hash.finish()))
    }

    fn has_only_glyph_masks(&self, m: &Xform) -> bool {
        self.text.as_ref().is_none_or(|layout| {
            layout.glyphs.iter().all(|g| {
                let px = g.size * m[0];
                let (x, _) = apply(m, g.x, g.y);
                px < 0.5 || render::glyph_mask(g, px, x - x.floor()).is_some()
            })
        })
    }
}

/// [`raster_layer`] through a byte-capped cache, with the raster at its original device origin.
pub fn raster_layer_cached(spec: &LayerSpec, m: &Xform, cw: usize, ch: usize) -> Option<Arc<LayerRaster>> {
    cached_raster(raster_cache(), spec, m, (cw, ch), false).map(|placed| placed.raster)
}

struct PlacedRaster {
    origin: (i32, i32),
    raster: Arc<LayerRaster>,
}

fn cached_raster(cache: &Mutex<RasterCache>, spec: &LayerSpec, m: &Xform, (cw, ch): (usize, usize), allow_move: bool) -> Option<PlacedRaster> {
    if !spec.enabled || spec.transform.opacity <= 0.0 {
        return None;
    }
    let hash = appearance_hash(spec, m);
    let exact = exact_key(hash.clone(), m, cw, ch);
    if let Some(hit) = cache.lock().unwrap_or_else(PoisonError::into_inner).get_placement(exact, allow_move) {
        return hit;
    }
    let Some(plan) = raster_plan(spec, m, cw, ch) else {
        cache.lock().unwrap_or_else(PoisonError::into_inner).admit(exact, None);
        return None;
    };
    let origin = plan.origin;
    let mut key = exact;
    // Gradients sample absolute f32 pixel centres under the inverse transform.
    if allow_move
        && spec.appearance.gradient.is_none()
        && m.iter().all(|v| v.is_finite())
        && let Some(relative) = plan.relative_key(hash, m)
    {
        {
            let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(hit) = cache.get(relative) {
                cache.remember_placement(exact, relative, origin);
                return hit.map(|raster| PlacedRaster { origin, raster });
            }
        }
        // Oversized glyphs draw absolute outline curves. Only share entries whose keys describe
        // every glyph mask that was used.
        if plan.has_only_glyph_masks(m) {
            key = relative;
        }
    }
    let raster = Arc::new(raster_from_plan(spec, m, plan));
    let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
    let raster = cache.admit(key, Some(raster))?;
    if key != exact {
        cache.remember_placement(exact, key, origin);
    }
    Some(PlacedRaster { origin, raster })
}

/// Over-composite a raster at (`r.x` + `dx`, `r.y` + `dy`) onto `img`.
pub fn composite_raster(img: &mut Image, r: &LayerRaster, dx: i32, dy: i32) {
    composite_at(img, &r.img, r.x + dx, r.y + dy);
}

fn composite_at(img: &mut Image, raster: &Image, rx: i32, ry: i32) {
    let (w, h) = (img.w as i32, img.h as i32);
    let ys = ry.max(0)..(ry + raster.h as i32).min(h);
    let xs = rx.max(0)..(rx + raster.w as i32).min(w);
    if ys.is_empty() || xs.is_empty() {
        return;
    }
    let iw = img.w;
    img.px[ys.start as usize * iw * 4..ys.end as usize * iw * 4].par_chunks_mut(iw * 4).enumerate().for_each(|(row_i, row)| {
        let sy = (ys.start + row_i as i32 - ry) as usize;
        for x in xs.clone() {
            let si = (sy * raster.w + (x - rx) as usize) * 4;
            let s = &raster.px[si..si + 4];
            if s[3] <= 0.0 {
                continue;
            }
            let d = &mut row[x as usize * 4..x as usize * 4 + 4];
            let k = 1.0 - s[3];
            for c in 0..4 {
                d[c] = s[c] + d[c] * k;
            }
        }
    });
}

/// Axis-aligned bounds `[x0, y0, x1, y1]` of a layer's content box in canvas pixels.
pub fn layer_bounds(spec: &LayerSpec) -> [f64; 4] {
    let q = layer_quad(spec);
    let mut b = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
    for p in q {
        b = [b[0].min(p.x), b[1].min(p.y), b[2].max(p.x), b[3].max(p.y)];
    }
    b
}

/// Resolve responsive pins of evaluated layers in place: pinned layers move, shapes pinned on
/// opposite edges resize.
pub fn apply_pins(specs: &mut [LayerSpec], canvas: (u32, u32)) {
    if !specs.iter().any(|s| s.pin.is_some()) {
        return;
    }
    let nodes: Vec<PinNode> = specs
        .iter()
        .map(|s| PinNode { uid: s.uid, pin: s.pin.clone(), bounds: layer_bounds(s), resizable: matches!(s.content, LayerContent::Shape(_)) })
        .collect();
    let out = resolve_pins(&nodes, [0.0, 0.0, canvas.0 as f64, canvas.1 as f64]);
    for ((s, n), b) in specs.iter_mut().zip(&nodes).zip(out) {
        if b == n.bounds {
            continue;
        }
        let (ow, oh) = (n.bounds[2] - n.bounds[0], n.bounds[3] - n.bounds[1]);
        let (nw, nh) = (b[2] - b[0], b[3] - b[1]);
        if let LayerContent::Shape(sh) = &mut s.content {
            let kx = if ow > 1e-9 { nw / ow } else { 1.0 };
            let ky = if oh > 1e-9 { nh / oh } else { 1.0 };
            if (kx - 1.0).abs() > 1e-12 || (ky - 1.0).abs() > 1e-12 {
                sh.size = ((sh.size.0 as f64 * kx) as f32, (sh.size.1 as f64 * ky) as f32);
                sh.points.iter_mut().for_each(|p| *p = [(p[0] as f64 * kx) as f32, (p[1] as f64 * ky) as f32]);
            }
        }
        let now = layer_bounds(s);
        s.transform.position = Vec2::new(s.transform.position.x + b[0] - now[0], s.transform.position.y + b[1] - now[1]);
    }
}

/// Evaluated layers of a graphic clip's effect list at clip time `t`, in paint order, with pins
/// resolved.
pub fn graphic_specs(effects: &[EffectInstance], t: Tick, canvas: (u32, u32)) -> Vec<LayerSpec> {
    let mut v: Vec<LayerSpec> = effects.iter().filter(|e| filmcraft_project::graphic::is_layer(e)).filter_map(|e| eval_layer(e, t, canvas)).collect();
    apply_pins(&mut v, canvas);
    v
}

/// The media time at which a graphic clip's layers are read at media time `mt` (Responsive Design
/// – Time), and the clip-relative time and clip length (media time) for rolls.
pub fn graphic_time(item: &TrackItem, mt: Tick) -> (Tick, Tick, Tick) {
    let u = mt - item.source_in;
    let d = Tick((item.duration.0 as f64 * item.speed.abs().max(1e-9)).round() as i64);
    let t = match item.graphic.as_deref() {
        Some(m) if m.has_responsive_time() => remap_time(m, u, d),
        _ => mt,
    };
    (t, u, d)
}

/// Union of the layers' bounds (with background padding) for rolls and crawls.
fn content_bounds(specs: &[LayerSpec]) -> Option<[f64; 4]> {
    let mut b: Option<[f64; 4]> = None;
    for s in specs.iter().filter(|s| s.enabled) {
        let mut lb = layer_bounds(s);
        if let Some((_, pad, _)) = s.appearance.background {
            let k = s.transform.scale.x.abs().max(s.transform.scale.y.abs());
            let p = pad as f64 * k;
            lb = [lb[0] - p, lb[1] - p, lb[2] + p, lb[3] + p];
        }
        b = Some(match b {
            Some(a) => [a[0].min(lb[0]), a[1].min(lb[1]), a[2].max(lb[2]), a[3].max(lb[3])],
            None => lb,
        });
    }
    b
}

/// A graphic clip's layers at media time `mt` as shown: `(effect index, layer)` in paint order,
/// with Responsive Design – Time, pins and the roll / crawl offset applied. Includes hidden
/// layers (their `enabled` is false).
pub fn item_layer_specs(item: &TrackItem, mt: Tick, canvas: (u32, u32)) -> Vec<(usize, LayerSpec)> {
    let (t, u, d) = graphic_time(item, mt);
    let mut idx = Vec::new();
    let mut specs = Vec::new();
    for (i, e) in item.effects.iter().enumerate() {
        if filmcraft_project::graphic::is_layer(e)
            && let Some(s) = eval_layer(e, t, canvas)
        {
            idx.push(i);
            specs.push(s);
        }
    }
    apply_pins(&mut specs, canvas);
    if let Some(meta) = item.graphic.as_deref() {
        apply_roll(meta, &mut specs, u, d, canvas);
    }
    idx.into_iter().zip(specs).collect()
}

/// Move every layer by the roll / crawl offset at clip time `u` of a clip `d` long.
pub fn apply_roll(meta: &GraphicMeta, specs: &mut [LayerSpec], u: Tick, d: Tick, canvas: (u32, u32)) {
    if meta.roll.mode == filmcraft_project::RollMode::Off {
        return;
    }
    let Some(cb) = content_bounds(specs) else { return };
    let (dx, dy) = roll_offset(&meta.roll, u, d, canvas, cb);
    for s in specs.iter_mut() {
        s.transform.position = Vec2::new(s.transform.position.x + dx, s.transform.position.y + dy);
    }
}

/// Draw all layers of a graphic clip at media time `mt` onto `out`; `m` maps graphic canvas
/// pixels to `out` pixels.
pub fn render_graphic(item: &TrackItem, mt: Tick, canvas: (u32, u32), m: &Affine, out: &mut Image) {
    let specs: Vec<LayerSpec> = item_layer_specs(item, mt, canvas).into_iter().map(|(_, s)| s).collect();
    draw_specs(&specs, m, out);
}

/// Draw a graphic's layers (an effect list, without clip settings) at time `t` onto `out`.
pub fn render_graphic_layers(effects: &[EffectInstance], t: Tick, canvas: (u32, u32), m: &Affine, out: &mut Image) {
    draw_specs(&graphic_specs(effects, t, canvas), m, out);
}

fn draw_specs(specs: &[LayerSpec], m: &Affine, out: &mut Image) {
    for spec in specs {
        let lm = xform(&m.then_apply(&layer_matrix(spec)));
        if let Some(r) = cached_raster(raster_cache(), spec, &lm, (out.w, out.h), true) {
            composite_at(out, &r.raster.img, r.origin.0, r.origin.1);
        }
    }
}

/// All layers composed into one tight image (for the GPU plan): `(image, x, y)` in output pixels.
pub fn render_graphic_tight(item: &TrackItem, mt: Tick, canvas: (u32, u32), m: &Affine, w: usize, h: usize) -> Option<(Image, i32, i32)> {
    let rasters: Vec<_> = item_layer_specs(item, mt, canvas)
        .iter()
        .filter_map(|(_, spec)| cached_raster(raster_cache(), spec, &xform(&m.then_apply(&layer_matrix(spec))), (w, h), true))
        .collect();
    let x0 = rasters.iter().map(|r| r.origin.0).min()?.max(0);
    let y0 = rasters.iter().map(|r| r.origin.1).min()?.max(0);
    let x1 = rasters.iter().map(|r| r.origin.0 + r.raster.img.w as i32).max()?.min(w as i32);
    let y1 = rasters.iter().map(|r| r.origin.1 + r.raster.img.h as i32).max()?.min(h as i32);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let mut img = Image::new((x1 - x0) as usize, (y1 - y0) as usize);
    for r in &rasters {
        composite_at(&mut img, &r.raster.img, r.origin.0 - x0, r.origin.1 - y0);
    }
    Some((img, x0, y0))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod raster_cache_tests {
    use super::*;
    use filmcraft_project::graphic::{Shadow, new_shape_layer, new_text_layer};

    const CANVAS: (usize, usize) = (96, 64);

    fn assert_matches_original(cache: &Mutex<RasterCache>, spec: &LayerSpec, m: &Xform) -> PlacedRaster {
        let (w, h) = CANVAS;
        let expected = raster_layer(spec, m, w, h).unwrap();
        let actual = cached_raster(cache, spec, m, CANVAS, true).unwrap();
        assert_eq!(actual.origin, (expected.x, expected.y));
        assert_eq!((actual.raster.img.w, actual.raster.img.h), (expected.img.w, expected.img.h));
        assert_eq!(actual.raster.img.px, expected.img.px);

        let mut reference_frame = Image::new(w, h);
        let mut cached_frame = Image::new(w, h);
        composite_raster(&mut reference_frame, &expected, 0, 0);
        composite_at(&mut cached_frame, &actual.raster.img, actual.origin.0, actual.origin.1);
        assert!(reference_frame.px.iter().any(|&v| v > 0.0));
        assert_eq!(cached_frame.px, reference_frame.px);
        actual
    }

    #[test]
    fn whole_pixel_motion_preserves_rasters_and_composited_pixels_at_both_edges() {
        let cache = Mutex::new(RasterCache::new(RASTER_CACHE_BYTES));
        let layer = new_shape_layer(0, Vec2::new(0.0, 0.0), Vec2::new(30.0, 18.0), Vec::new());
        let mut spec = eval_layer(&layer, Tick::ZERO, (96, 64)).unwrap();
        spec.appearance.shadow = Some(Shadow { color: [0.0, 0.0, 0.0, 0.7], offset: (5.0, 3.0), size: 2.0, blur: 6.0 });
        let mut m = [1.0, 0.0, 0.0, 1.0, 32.25, 32.25];
        let start = assert_matches_original(&cache, &spec, &m);
        m[4] += 8.0;
        let moved = assert_matches_original(&cache, &spec, &m);
        assert!(Arc::ptr_eq(&start.raster, &moved.raster));
        assert_ne!(start.origin, moved.origin);
        let exact = exact_key(appearance_hash(&spec, &m), &m, CANVAS.0, CANVAS.1);
        let stationary = cache.lock().unwrap().get_placement(exact, true).flatten().unwrap();
        assert_eq!(stationary.origin, moved.origin);
        assert!(Arc::ptr_eq(&stationary.raster, &start.raster));
        for x in [1.25, 94.25] {
            m[4] = x;
            let edge = assert_matches_original(&cache, &spec, &m);
            let hit = assert_matches_original(&cache, &spec, &m);
            assert!(Arc::ptr_eq(&edge.raster, &hit.raster));
        }

        // A rotated gradient samples absolute coordinates and takes the exact-position path.
        spec.appearance.gradient = Some(LinearGradient { start: [1.0, 0.0, 0.0, 1.0], end: [0.0, 0.5, 1.0, 1.0], angle: 33.0, offset: 18.0 });
        let left = assert_matches_original(&cache, &spec, &[1.0, 0.23, -0.23, 1.0, 1.25, 32.25]);
        let right = assert_matches_original(&cache, &spec, &[1.0, 0.23, -0.23, 1.0, 94.25, 32.25]);
        assert!(!Arc::ptr_eq(&left.raster, &right.raster));
    }

    #[test]
    fn whole_pixel_phase_does_not_hide_absolute_vertex_rounding() {
        let cache = Mutex::new(RasterCache::new(RASTER_CACHE_BYTES));
        let layer = new_shape_layer(3, Vec2::new(0.0, 0.0), Vec2::new(30.0, 18.0), vec![[0.1, -8.0], [12.0, 0.0], [0.1, 8.0]]);
        let spec = eval_layer(&layer, Tick::ZERO, (96, 64)).unwrap();
        let first = assert_matches_original(&cache, &spec, &[1.0, 0.0, 0.0, 1.0, 12.25, 32.25]);
        let second = assert_matches_original(&cache, &spec, &[1.0, 0.0, 0.0, 1.0, 72.25, 32.25]);
        assert!(!Arc::ptr_eq(&first.raster, &second.raster));
    }

    fn assert_cache_accounting(cache: &RasterCache) {
        assert_eq!(cache.bytes, cache.entries.values().map(|entry| raster_bytes(&entry.raster)).sum::<usize>());
        assert!(cache.bytes <= cache.budget);
        assert!(cache.entries.len() <= RASTER_CACHE_ENTRIES);
        assert!(cache.placements.len() <= cache.entries.len());
        for (exact, placement) in &cache.placements {
            assert!(cache.entries.get(&placement.raster_key).is_some_and(|entry| entry.exact_placement == Some(*exact)));
        }
    }

    #[test]
    fn animated_title_stays_within_the_cache_budget() {
        let layer = new_text_layer("Title", Vec2::new(0.0, 0.0), 18.0);
        let mut spec = eval_layer(&layer, Tick::ZERO, (96, 64)).unwrap();
        let mut m = [1.0, 0.0, 0.0, 1.0, 8.25, 32.0];
        let first = raster_layer(&spec, &m, CANVAS.0, CANVAS.1).unwrap();
        let budget = 3 * first.img.px.capacity() * size_of::<f32>();
        let cache = Mutex::new(RasterCache::new(budget));

        for frame in 0..16 {
            m[4] = 8.25 + frame as f32 * 0.5;
            spec.transform.opacity = 1.0 - frame as f32 / 32.0;
            let actual = assert_matches_original(&cache, &spec, &m);
            let cache = cache.lock().unwrap();
            assert!(cache.bytes >= actual.raster.img.px.capacity() * size_of::<f32>());
            assert_cache_accounting(&cache);
        }
        assert!(cache.lock().unwrap().entries.len() < 16);

        let first = assert_matches_original(&cache, &spec, &[1.0, 0.0, 0.0, 1.0, 8.25, 24.0]);
        let moved = assert_matches_original(&cache, &spec, &[1.0, 0.0, 0.0, 1.0, 8.25, 32.0]);
        assert!(Arc::ptr_eq(&first.raster, &moved.raster));
        for x in [-3.75, 87.25] {
            assert_matches_original(&cache, &spec, &[1.0, 0.0, 0.0, 1.0, x, 32.0]);
        }
        assert_cache_accounting(&cache.lock().unwrap());
    }

    /// A title animated half across each canvas edge in turn, with sub-pixel and whole-pixel
    /// steps: every frame's raster and composited pixels equal the uncached raster, and the
    /// cache-owned bytes stay within a budget of two full rasters.
    #[test]
    fn title_moving_across_every_canvas_edge_matches_uncached_pixels_within_budget() {
        let layer = new_text_layer("Title", Vec2::new(0.0, 0.0), 18.0);
        let spec = eval_layer(&layer, Tick::ZERO, (96, 64)).unwrap();
        let [x0, y0, x1, y1] = layer_local_bounds(&spec);
        let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        let (w, h) = (CANVAS.0 as f32, CANVAS.1 as f32);
        let centre = [w / 2.0 - cx, h / 2.0 - cy];
        let budget = 2 * raster_layer(&spec, &[1.0, 0.0, 0.0, 1.0, centre[0], centre[1]], CANVAS.0, CANVAS.1).unwrap().img.px.capacity() * size_of::<f32>();
        let cache = Mutex::new(RasterCache::new(budget));

        // Text centred on the left, top, right and bottom edge.
        let edges = [[-cx, centre[1]], [centre[0], -cy], [w - cx, centre[1]], [centre[0], h - cy]];
        for [ex, ey] in edges {
            for (dx, dy) in [(0.25, 0.25), (1.25, 0.25), (0.25, 1.25), (-0.75, -0.75), (0.6, 0.35)] {
                let m = [1.0, 0.0, 0.0, 1.0, ex + dx, ey + dy];
                assert_matches_original(&cache, &spec, &m);
                assert_cache_accounting(&cache.lock().unwrap());
            }
        }
    }

    fn raster_with_capacity(capacity: usize) -> Arc<LayerRaster> {
        let mut px = Vec::with_capacity(capacity);
        px.extend([0.0; 4]);
        Arc::new(LayerRaster { x: 0, y: 0, img: Image { w: 1, h: 1, px } })
    }

    #[test]
    fn a_full_4k_raster_allocation_can_be_reused() {
        let mut cache = RasterCache::new(RASTER_CACHE_BYTES);
        // Reserve a 4K float raster's storage without touching every page.
        let raster = raster_with_capacity(4096 * 2160 * 4);
        let key = RasterKey::Exact(1);
        cache.admit(key, Some(raster.clone()));
        assert!(Arc::ptr_eq(&cache.get(key).flatten().unwrap(), &raster));
        assert_cache_accounting(&cache);
    }

    #[test]
    fn cache_admission_charges_capacity_and_deduplicates_concurrent_fills() {
        use std::sync::Barrier;

        let budget = 64 * size_of::<f32>();
        let cache = Mutex::new(RasterCache::new(budget));
        let barrier = Barrier::new(2);
        let key = RasterKey::Exact(1);
        let (a, b) = std::thread::scope(|scope| {
            let fill = || {
                assert!(cache.lock().unwrap().get(key).is_none());
                let raster = raster_with_capacity(48);
                barrier.wait();
                cache.lock().unwrap().admit(key, Some(raster)).unwrap()
            };
            let a = scope.spawn(fill);
            let b = scope.spawn(fill);
            (a.join().unwrap(), b.join().unwrap())
        });
        assert!(Arc::ptr_eq(&a, &b));

        let mut cache = cache.lock().unwrap();
        assert_eq!(cache.bytes, a.img.px.capacity() * size_of::<f32>());
        let oversized = RasterKey::Exact(2);
        assert!(cache.admit(oversized, Some(raster_with_capacity(96))).is_some());
        assert!(cache.get(oversized).is_none());
        assert!(cache.get(key).is_some());
        assert_cache_accounting(&cache);

        cache.admit(RasterKey::Exact(3), Some(raster_with_capacity(48)));
        assert!(cache.get(key).is_none());
        assert_cache_accounting(&cache);
        for key in 4..(4 + RASTER_CACHE_ENTRIES as u64 * 2) {
            cache.admit(RasterKey::Exact(key), None);
            assert_cache_accounting(&cache);
        }
    }
}
