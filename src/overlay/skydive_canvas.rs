//! Skydive overlay drawing and ink primitives rendered through `tiny-skia`.
//!
//! Implements the 14 drawing primitives aligned with the Skydive protocol
//! (`SKYDIVE_ALIGNMENT_SPEC.md` §3 item 5): `box`, `fill`, `rect`, `line`,
//! `platter`, `circle`, `arc`, `polyline`, `label`, `canvas`, `ink`, `angle`,
//! `canvasList` (strict 32-entry cap) and `clearAnnotations`.

use cosmic_text::{Align, Color as TextColor, FontSystem, SwashCache, Weight};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tiny_skia::{
    BlendMode, FillRule, FilterQuality, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap,
    PixmapPaint, PixmapRef, Stroke, Transform,
};

use super::render::{draw_text, font_system, measure_text};

/// Maximum number of named Skydive canvases. The 33rd distinct canvas is rejected
/// with `CanvasLimitExceeded` ("Canvas list exceeds 32 entries.").
pub const MAX_CANVASES: usize = 32;

/// Rendering side limit protects against accidental huge allocations.
const MAX_RENDER_SIDE: u32 = 16_384;

/// RGBA color for Skydive primitives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkydiveColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl SkydiveColor {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    pub fn scaled_alpha(self, factor: f32) -> Self {
        let alpha = (self.a as f32) * factor;
        let a = if alpha <= 0.0 {
            0
        } else if alpha >= 255.0 {
            255
        } else {
            alpha as u8
        };
        Self { a, ..self }
    }

    fn to_text_color(self) -> TextColor {
        TextColor::rgba(self.r, self.g, self.b, self.a)
    }
}

impl Default for SkydiveColor {
    fn default() -> Self {
        Self::rgb(244, 241, 234)
    }
}

const DARK_BACKING: SkydiveColor = SkydiveColor::rgba(20, 21, 24, 235);

/// Skydive ink tools (`pen`, `pen2..pen7`, `eraser`, `selection`, `text1`, `label`, `bg`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InkTool {
    Pen,
    Pen2,
    Pen3,
    Pen4,
    Pen5,
    Pen6,
    Pen7,
    Eraser,
    Selection,
    Text1,
    Label,
    Bg,
}

impl InkTool {
    pub const ALL: [InkTool; 12] = [
        InkTool::Pen,
        InkTool::Pen2,
        InkTool::Pen3,
        InkTool::Pen4,
        InkTool::Pen5,
        InkTool::Pen6,
        InkTool::Pen7,
        InkTool::Eraser,
        InkTool::Selection,
        InkTool::Text1,
        InkTool::Label,
        InkTool::Bg,
    ];

    pub const fn default_width(self) -> f32 {
        match self {
            InkTool::Pen => 2.5,
            InkTool::Pen2 => 3.5,
            InkTool::Pen3 => 5.0,
            InkTool::Pen4 => 7.0,
            InkTool::Pen5 => 9.0,
            InkTool::Pen6 => 12.0,
            InkTool::Pen7 => 16.0,
            InkTool::Eraser => 18.0,
            InkTool::Selection => 2.0,
            InkTool::Text1 => 3.0,
            InkTool::Label => 2.0,
            InkTool::Bg => 1.0,
        }
    }

    pub fn from_wire_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| {
            let wire = match tool {
                InkTool::Pen => "pen",
                InkTool::Pen2 => "pen2",
                InkTool::Pen3 => "pen3",
                InkTool::Pen4 => "pen4",
                InkTool::Pen5 => "pen5",
                InkTool::Pen6 => "pen6",
                InkTool::Pen7 => "pen7",
                InkTool::Eraser => "eraser",
                InkTool::Selection => "selection",
                InkTool::Text1 => "text1",
                InkTool::Label => "label",
                InkTool::Bg => "bg",
            };
            wire == name
        })
    }
}

/// The 14 Skydive overlay drawing/ink primitives.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SkydivePrimitive {
    /// Rounded outline box.
    Box {
        origin: (f32, f32),
        size: (f32, f32),
        radius: f32,
        stroke_width: f32,
        color: SkydiveColor,
    },
    /// Filled rectangle.
    Fill {
        origin: (f32, f32),
        size: (f32, f32),
        color: SkydiveColor,
    },
    /// Sharp rectangle outline.
    Rect {
        origin: (f32, f32),
        size: (f32, f32),
        stroke_width: f32,
        color: SkydiveColor,
    },
    /// Line segment between two points.
    Line {
        from: (f32, f32),
        to: (f32, f32),
        stroke_width: f32,
        color: SkydiveColor,
    },
    /// Filled rounded backing panel with padding on every side.
    Platter {
        origin: (f32, f32),
        size: (f32, f32),
        padding: f32,
        stroke_width: f32,
        color: SkydiveColor,
    },
    /// Circle outline.
    Circle {
        center: (f32, f32),
        radius: f32,
        stroke_width: f32,
        color: SkydiveColor,
    },
    /// Circular arc swept from `start_degrees` to `end_degrees`.
    Arc {
        center: (f32, f32),
        radius: f32,
        start_degrees: f32,
        end_degrees: f32,
        stroke_width: f32,
        color: SkydiveColor,
    },
    /// Connected line segments.
    Polyline {
        points: Vec<(f32, f32)>,
        stroke_width: f32,
        color: SkydiveColor,
    },
    /// Crisp label with a dark rounded backing.
    Label {
        at: (f32, f32),
        text: String,
        font_size: f32,
        color: SkydiveColor,
        backing: SkydiveColor,
    },
    /// Named annotation canvas; registers the canvas (32 max) and draws its frame.
    Canvas {
        name: String,
        origin: (f32, f32),
        size: (f32, f32),
        stroke_width: f32,
        color: SkydiveColor,
    },
    /// Ink stroke using one of the Skydive ink tools.
    Ink {
        tool: InkTool,
        points: Vec<(f32, f32)>,
        stroke_width: f32,
        color: SkydiveColor,
        #[serde(default)]
        text: String,
    },
    /// Filled angle sector with rays and arc outline.
    Angle {
        origin: (f32, f32),
        radius: f32,
        start_degrees: f32,
        end_degrees: f32,
        stroke_width: f32,
        color: SkydiveColor,
    },
    /// Query the registered canvases (`{"canvases":[...]}`).
    CanvasList,
    /// Clear every annotation immediately.
    ClearAnnotations,
}

impl SkydivePrimitive {
    pub fn is_query(&self) -> bool {
        matches!(self, SkydivePrimitive::CanvasList)
    }

    pub fn is_clear(&self) -> bool {
        matches!(self, SkydivePrimitive::ClearAnnotations)
    }
}

/// Outcome of applying one Skydive primitive to [`SkydiveCanvasState`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SkydiveCanvasOutcome {
    Drawn,
    CanvasSelected { name: String, created: bool },
    CanvasList { canvases: Vec<String> },
    Cleared,
}

/// Errors from canvas bookkeeping.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum SkydiveCanvasError {
    #[error("Canvas list exceeds {max} entries.")]
    CanvasLimitExceeded { max: usize },
}

#[derive(Clone, Debug, Default)]
struct NamedCanvas {
    name: String,
    primitives: Vec<SkydivePrimitive>,
}

/// Premultiplied RGBA raster layer produced by `freefall`'s `Ink` renderer and
/// composited directly into the native HUD surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkydiveRasterLayer {
    pub width: u32,
    pub height: u32,
    pub rgba_premul: Vec<u8>,
    /// Optional target display rectangle in virtual desktop coordinates.
    /// When `Some`, the raster is mapped into `target_rect` relative to the
    /// rendered virtual desktop workspace instead of stretching across every
    /// attached monitor.
    pub target_rect: Option<crate::desktop::Rect>,
}

/// Drawing state for Skydive overlay primitives: named canvases (≤32), drawing
/// mutations, annotation clearing and rasterization to a `tiny-skia` pixmap.
#[derive(Clone, Debug, Default)]
pub struct SkydiveCanvasState {
    root: Vec<SkydivePrimitive>,
    canvases: Vec<NamedCanvas>,
    active: Option<usize>,
    raster: Option<SkydiveRasterLayer>,
    revision: u64,
}

impl SkydiveCanvasState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Construct a canvas state carrying a premultiplied RGBA raster layer
    /// (for example directly from `cua_brain::skydive::Ink::render_pixmap`).
    pub fn from_raster(width: u32, height: u32, rgba_premul: Vec<u8>) -> Option<Self> {
        let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
        if width == 0 || height == 0 || rgba_premul.len() != expected {
            return None;
        }
        Some(Self {
            raster: Some(SkydiveRasterLayer {
                width,
                height,
                rgba_premul,
                target_rect: None,
            }),
            revision: 1,
            ..Self::default()
        })
    }

    /// Construct a canvas state carrying a premultiplied RGBA raster layer
    /// anchored to the captured display's `target_rect` in virtual desktop
    /// coordinates.
    pub fn from_raster_in_rect(
        width: u32,
        height: u32,
        rgba_premul: Vec<u8>,
        target_rect: crate::desktop::Rect,
    ) -> Option<Self> {
        if target_rect.width == 0 || target_rect.height == 0 {
            return None;
        }
        let mut state = Self::from_raster(width, height, rgba_premul)?;
        if let Some(layer) = state.raster.as_mut() {
            layer.target_rect = Some(target_rect);
        }
        Some(state)
    }

    /// Attached premultiplied RGBA raster layer, if any.
    pub fn raster_layer(&self) -> Option<&SkydiveRasterLayer> {
        self.raster.as_ref()
    }

    /// Monotonic state revision, bumped on every mutation.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Names of registered canvases in registration order.
    pub fn canvas_names(&self) -> Vec<String> {
        self.canvases.iter().map(|c| c.name.clone()).collect()
    }

    pub fn canvas_count(&self) -> usize {
        self.canvases.len()
    }

    pub fn active_canvas(&self) -> Option<&str> {
        self.active
            .and_then(|idx| self.canvases.get(idx))
            .map(|canvas| canvas.name.as_str())
    }

    /// All primitives in paint order (root layer followed by named canvases).
    pub fn primitives(&self) -> impl Iterator<Item = &SkydivePrimitive> {
        self.root
            .iter()
            .chain(self.canvases.iter().flat_map(|c| c.primitives.iter()))
    }

    /// `canvas.list` output as `{"canvases":[...]}`.
    pub fn canvas_list_json(&self) -> serde_json::Value {
        serde_json::json!({ "canvases": self.canvas_names() })
    }

    /// Register a named canvas, enforcing the strict 32-entry cap.
    pub fn register_canvas(&mut self, name: impl Into<String>) -> Result<usize, SkydiveCanvasError> {
        let name = name.into();
        if let Some(index) = self.canvases.iter().position(|c| c.name == name) {
            return Ok(index);
        }
        if self.canvases.len() >= MAX_CANVASES {
            return Err(SkydiveCanvasError::CanvasLimitExceeded {
                max: MAX_CANVASES,
            });
        }
        self.canvases.push(NamedCanvas {
            name,
            primitives: Vec::new(),
        });
        Ok(self.canvases.len() - 1)
    }

    /// Clear every annotation, leaving registered canvas names intact.
    pub fn clear_annotations(&mut self) {
        self.root.clear();
        for canvas in &mut self.canvases {
            canvas.primitives.clear();
        }
        self.raster = None;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Apply one Skydive primitive: register/select canvases, answer
    /// `canvasList`, clear annotations, or append a drawing mutation.
    pub fn apply(
        &mut self,
        primitive: SkydivePrimitive,
    ) -> Result<SkydiveCanvasOutcome, SkydiveCanvasError> {
        match &primitive {
            SkydivePrimitive::Canvas { name, .. } => {
                let name = name.clone();
                let created = !self.canvases.iter().any(|c| c.name == name);
                let index = self.register_canvas(name.clone())?;
                self.active = Some(index);
                if let Some(canvas) = self.canvases.get_mut(index) {
                    canvas.primitives.push(primitive);
                }
                self.revision = self.revision.wrapping_add(1);
                Ok(SkydiveCanvasOutcome::CanvasSelected { name, created })
            }
            SkydivePrimitive::CanvasList => Ok(SkydiveCanvasOutcome::CanvasList {
                canvases: self.canvas_names(),
            }),
            SkydivePrimitive::ClearAnnotations => {
                self.clear_annotations();
                Ok(SkydiveCanvasOutcome::Cleared)
            }
            _ => {
                if let Some(canvas) = self.active.and_then(|idx| self.canvases.get_mut(idx)) {
                    canvas.primitives.push(primitive);
                } else {
                    self.root.push(primitive);
                }
                self.revision = self.revision.wrapping_add(1);
                Ok(SkydiveCanvasOutcome::Drawn)
            }
        }
    }

    /// Alias for [`Self::apply`] used by drawing mutation call sites.
    pub fn push(
        &mut self,
        primitive: SkydivePrimitive,
    ) -> Result<SkydiveCanvasOutcome, SkydiveCanvasError> {
        self.apply(primitive)
    }

    /// Render the current annotation state to a premultiplied RGBA pixmap.
    pub fn render_to_pixmap(&self, width: u32, height: u32) -> Pixmap {
        self.render_in_workspace(crate::desktop::Rect {
            x: 0,
            y: 0,
            width,
            height,
        })
    }

    /// Render the current annotation state against an explicit virtual desktop
    /// `workspace` rectangle (supporting negative left-monitor origins).
    pub fn render_in_workspace(&self, workspace: crate::desktop::Rect) -> Pixmap {
        let mut fonts = font_system();
        let mut cache = SwashCache::new();
        self.render_in_workspace_with(workspace, &mut fonts, &mut cache)
    }

    pub(super) fn render_with(
        &self,
        width: u32,
        height: u32,
        fonts: &mut FontSystem,
        cache: &mut SwashCache,
    ) -> Pixmap {
        self.render_in_workspace_with(
            crate::desktop::Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            fonts,
            cache,
        )
    }

    pub(super) fn render_in_workspace_with(
        &self,
        workspace: crate::desktop::Rect,
        fonts: &mut FontSystem,
        cache: &mut SwashCache,
    ) -> Pixmap {
        let width = workspace.width.clamp(1, MAX_RENDER_SIDE);
        let height = workspace.height.clamp(1, MAX_RENDER_SIDE);
        let Some(mut pixmap) = Pixmap::new(width, height) else {
            std::process::abort();
        };
        if let Some(layer) = &self.raster
            && let Some(src) = PixmapRef::from_bytes(&layer.rgba_premul, layer.width, layer.height)
        {
            let transform = match layer.target_rect {
                Some(target) if target.width > 0 && target.height > 0 => {
                    let sx = target.width as f32 / layer.width as f32;
                    let sy = target.height as f32 / layer.height as f32;
                    let tx = (target.x - workspace.x) as f32;
                    let ty = (target.y - workspace.y) as f32;
                    Transform::from_row(sx, 0.0, 0.0, sy, tx, ty)
                }
                _ => {
                    let sx = width as f32 / layer.width as f32;
                    let sy = height as f32 / layer.height as f32;
                    Transform::from_scale(sx, sy)
                }
            };
            pixmap.draw_pixmap(
                0,
                0,
                src,
                &PixmapPaint {
                    opacity: 1.0,
                    blend_mode: BlendMode::SourceOver,
                    quality: FilterQuality::Bilinear,
                },
                transform,
                None,
            );
        }
        {
            let mut ctx = RenderContext {
                pixmap: &mut pixmap,
                fonts,
                cache,
                width: width as f32,
                height: height as f32,
            };
            for primitive in self.primitives() {
                ctx.draw(primitive);
            }
        }
        pixmap
    }
}

fn paint(color: SkydiveColor) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(color.r, color.g, color.b, color.a);
    paint.anti_alias = true;
    paint
}

fn stroke_style(width: f32) -> Stroke {
    let width = if width.is_finite() && width > 0.0 {
        width.min(256.0)
    } else {
        2.0
    };
    Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    }
}

fn finite_rect(origin: (f32, f32), size: (f32, f32)) -> Option<(f32, f32, f32, f32)> {
    let (x, y) = origin;
    let (w, h) = size;
    if x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
        Some((x, y, w, h))
    } else {
        None
    }
}

fn sharp_rect_path(x: f32, y: f32, w: f32, h: f32) -> Option<Path> {
    if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()) || w <= 0.0 || h <= 0.0 {
        return None;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(x, y);
    pb.line_to(x + w, y);
    pb.line_to(x + w, y + h);
    pb.line_to(x, y + h);
    pb.close();
    pb.finish()
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
    if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()) || w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = if radius.is_finite() {
        radius.max(0.0).min(w.min(h) * 0.5)
    } else {
        0.0
    };
    if r < 0.01 {
        return sharp_rect_path(x, y, w, h);
    }
    let mut pb = PathBuilder::new();
    let d = r * 0.447_715_25;
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - d, y, x + w, y + d, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - d, x + w - d, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + d, y + h, x, y + h - d, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + d, x + d, y, x + r, y);
    pb.close();
    pb.finish()
}

fn fill_shape(pixmap: &mut Pixmap, path: &Path, color: SkydiveColor) {
    pixmap.fill_path(
        path,
        &paint(color),
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

fn stroke_shape(pixmap: &mut Pixmap, path: &Path, color: SkydiveColor, width: f32) {
    pixmap.stroke_path(
        path,
        &paint(color),
        &stroke_style(width),
        Transform::identity(),
        None,
    );
}

fn fill_rectangle(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, color: SkydiveColor) {
    let Some(path) = sharp_rect_path(x, y, w, h) else {
        return;
    };
    fill_shape(pixmap, &path, color);
}

fn stroke_rectangle(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    color: SkydiveColor,
    width: f32,
) {
    let Some(path) = sharp_rect_path(x, y, w, h) else {
        return;
    };
    stroke_shape(pixmap, &path, color, width);
}

fn stroke_dot(pixmap: &mut Pixmap, at: (f32, f32), radius: f32, color: SkydiveColor) {
    if !at.0.is_finite() || !at.1.is_finite() {
        return;
    }
    let radius = if radius.is_finite() && radius > 0.0 {
        radius.min(256.0)
    } else {
        1.5
    };
    if let Some(circle) = PathBuilder::from_circle(at.0, at.1, radius) {
        fill_shape(pixmap, &circle, color);
    }
}

fn stroke_points(
    pixmap: &mut Pixmap,
    points: &[(f32, f32)],
    width: f32,
    color: SkydiveColor,
    blend: BlendMode,
) {
    let pts: Vec<(f32, f32)> = points
        .iter()
        .copied()
        .filter(|(x, y)| x.is_finite() && y.is_finite())
        .collect();
    if pts.is_empty() {
        return;
    }
    let width = if width.is_finite() && width > 0.0 {
        width.min(256.0)
    } else {
        2.0
    };
    if pts.len() == 1 {
        if blend == BlendMode::Clear {
            if let Some(circle) = PathBuilder::from_circle(pts[0].0, pts[0].1, width * 0.5) {
                let clear = Paint {
                    blend_mode: BlendMode::Clear,
                    anti_alias: true,
                    ..Paint::default()
                };
                pixmap.fill_path(
                    &circle,
                    &clear,
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );
            }
            return;
        }
        stroke_dot(pixmap, pts[0], width * 0.5, color);
        return;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(pts[0].0, pts[0].1);
    for &(x, y) in &pts[1..] {
        pb.line_to(x, y);
    }
    let Some(path) = pb.finish() else {
        return;
    };
    let mut paint = paint(color);
    paint.blend_mode = blend;
    pixmap.stroke_path(
        &path,
        &paint,
        &stroke_style(width),
        Transform::identity(),
        None,
    );
}

fn points_bounds(points: &[(f32, f32)]) -> Option<(f32, f32, f32, f32)> {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut seen = false;
    for &(x, y) in points {
        if x.is_finite() && y.is_finite() {
            seen = true;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    if !seen {
        return None;
    }
    Some((
        min_x,
        min_y,
        (max_x - min_x).max(1.0),
        (max_y - min_y).max(1.0),
    ))
}

fn draw_arc(
    pixmap: &mut Pixmap,
    center: (f32, f32),
    radius: f32,
    start_degrees: f32,
    end_degrees: f32,
    stroke_width: f32,
    color: SkydiveColor,
) {
    if !center.0.is_finite() || !center.1.is_finite() || !radius.is_finite() || radius <= 0.0 {
        stroke_dot(pixmap, center, stroke_width.max(1.5) * 0.5, color);
        return;
    }
    let start = if start_degrees.is_finite() {
        start_degrees
    } else {
        0.0
    };
    let end = if end_degrees.is_finite() {
        end_degrees
    } else {
        start + 360.0
    };
    let sweep = (end - start).clamp(-360.0, 360.0);
    if sweep.abs() < 0.5 {
        let angle = start.to_radians();
        let point = (
            center.0 + radius * angle.cos(),
            center.1 + radius * angle.sin(),
        );
        stroke_dot(pixmap, point, stroke_width.max(1.5) * 0.5, color);
        return;
    }
    let steps = ((sweep.abs() / 4.0).ceil() as usize).clamp(8, 180);
    let mut points = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let fraction = i as f32 / steps as f32;
        let angle = (start + sweep * fraction).to_radians();
        points.push((
            center.0 + radius * angle.cos(),
            center.1 + radius * angle.sin(),
        ));
    }
    stroke_points(pixmap, &points, stroke_width, color, BlendMode::SourceOver);
}

fn draw_sector(
    pixmap: &mut Pixmap,
    origin: (f32, f32),
    radius: f32,
    start_degrees: f32,
    end_degrees: f32,
    stroke_width: f32,
    color: SkydiveColor,
) {
    if !origin.0.is_finite()
        || !origin.1.is_finite()
        || !radius.is_finite()
        || radius <= 0.0
    {
        stroke_dot(pixmap, origin, stroke_width.max(1.5) * 0.5, color);
        return;
    }
    let start = if start_degrees.is_finite() {
        start_degrees
    } else {
        0.0
    };
    let end = if end_degrees.is_finite() {
        end_degrees
    } else {
        start + 360.0
    };
    let sweep = (end - start).clamp(-360.0, 360.0);
    let steps = ((sweep.abs() / 4.0).ceil() as usize).clamp(8, 180);
    let mut pb = PathBuilder::new();
    pb.move_to(origin.0, origin.1);
    for i in 0..=steps {
        let fraction = i as f32 / steps as f32;
        let angle = (start + sweep * fraction).to_radians();
        pb.line_to(
            origin.0 + radius * angle.cos(),
            origin.1 + radius * angle.sin(),
        );
    }
    pb.close();
    let Some(path) = pb.finish() else {
        return;
    };
    let fill_alpha = ((color.a as u16 * 72) / 255).max(1) as u8;
    fill_shape(pixmap, &path, color.with_alpha(fill_alpha.min(color.a.max(1))));
    stroke_shape(pixmap, &path, color, stroke_width);
}

#[expect(
    clippy::too_many_arguments,
    reason = "label rendering receives pixmap, font handles, position, text, size, and foreground/backing colors"
)]
fn draw_label(
    pixmap: &mut Pixmap,
    fonts: &mut FontSystem,
    cache: &mut SwashCache,
    at: (f32, f32),
    text: &str,
    font_size: f32,
    color: SkydiveColor,
    backing: SkydiveColor,
) {
    if !at.0.is_finite() || !at.1.is_finite() {
        return;
    }
    let font_size = if font_size.is_finite() && font_size >= 4.0 {
        font_size.min(256.0)
    } else {
        14.0
    };
    let scale = font_size / 14.0;
    let (text_width, text_height) = if text.is_empty() {
        (0, 0)
    } else {
        measure_text(fonts, text, None, scale, Weight::NORMAL)
    };
    let pad = (6.0 * scale).round().max(3.0);
    let width = (text_width as f32 + pad * 2.0).max(font_size * 0.6).max(6.0);
    let height = (text_height as f32 + pad).max(font_size * 1.15).max(6.0);
    if let Some(path) = rounded_rect_path(at.0, at.1, width, height, (height * 0.25).min(8.0)) {
        fill_shape(pixmap, &path, backing);
        stroke_shape(pixmap, &path, color, 1.0);
    }
    if text.is_empty() {
        return;
    }
    let label_rect = crate::desktop::Rect {
        x: (at.0 + pad).round() as i32,
        y: (at.1 + pad * 0.5).round() as i32,
        width: width.ceil().max(1.0) as u32,
        height: height.ceil().max(1.0) as u32,
    };
    draw_text(
        (fonts, cache),
        pixmap,
        label_rect,
        text,
        color.to_text_color(),
        (font_size, Weight::SEMIBOLD, Align::Left),
        false,
    );
}

fn draw_selection(
    pixmap: &mut Pixmap,
    points: &[(f32, f32)],
    stroke_width: f32,
    color: SkydiveColor,
) {
    let Some((x, y, w, h)) = points_bounds(points) else {
        stroke_dot(pixmap, (4.0, 4.0), 3.0, color);
        return;
    };
    let pad = 6.0;
    let (x, y, w, h) = (x - pad, y - pad, w + pad * 2.0, h + pad * 2.0);
    if let Some(path) = rounded_rect_path(x, y, w, h, 4.0) {
        fill_shape(pixmap, &path, color.scaled_alpha(0.22));
        stroke_shape(pixmap, &path, color, stroke_width.max(1.0));
    }
}

struct RenderContext<'a> {
    pixmap: &'a mut Pixmap,
    fonts: &'a mut FontSystem,
    cache: &'a mut SwashCache,
    width: f32,
    height: f32,
}

impl RenderContext<'_> {
    fn draw(&mut self, primitive: &SkydivePrimitive) {
        match primitive {
            SkydivePrimitive::Box {
                origin,
                size,
                radius,
                stroke_width,
                color,
            } => {
                if let Some((x, y, w, h)) = finite_rect(*origin, *size)
                    && let Some(path) = rounded_rect_path(x, y, w, h, *radius)
                {
                    stroke_shape(self.pixmap, &path, *color, *stroke_width);
                }
            }
            SkydivePrimitive::Fill {
                origin,
                size,
                color,
            } => {
                if let Some((x, y, w, h)) = finite_rect(*origin, *size) {
                    fill_rectangle(self.pixmap, x, y, w, h, *color);
                }
            }
            SkydivePrimitive::Rect {
                origin,
                size,
                stroke_width,
                color,
            } => {
                if let Some((x, y, w, h)) = finite_rect(*origin, *size) {
                    stroke_rectangle(self.pixmap, x, y, w, h, *color, *stroke_width);
                }
            }
            SkydivePrimitive::Line {
                from,
                to,
                stroke_width,
                color,
            } => {
                stroke_points(
                    self.pixmap,
                    &[*from, *to],
                    *stroke_width,
                    *color,
                    BlendMode::SourceOver,
                );
            }
            SkydivePrimitive::Platter {
                origin,
                size,
                padding,
                stroke_width,
                color,
            } => {
                let Some((x, y, w, h)) = finite_rect(*origin, *size) else {
                    return;
                };
                let pad = if padding.is_finite() {
                    padding.max(0.0)
                } else {
                    0.0
                };
                if let Some(path) = rounded_rect_path(
                    x - pad,
                    y - pad,
                    w + pad * 2.0,
                    h + pad * 2.0,
                    (h * 0.25).min(12.0),
                ) {
                    fill_shape(self.pixmap, &path, *color);
                    stroke_shape(self.pixmap, &path, *color, *stroke_width);
                }
            }
            SkydivePrimitive::Circle {
                center,
                radius,
                stroke_width,
                color,
            } => {
                if center.0.is_finite()
                    && center.1.is_finite()
                    && radius.is_finite()
                    && *radius > 0.0
                {
                    if let Some(path) = PathBuilder::from_circle(center.0, center.1, *radius) {
                        stroke_shape(self.pixmap, &path, *color, *stroke_width);
                    }
                } else {
                    stroke_dot(self.pixmap, *center, stroke_width.max(1.5) * 0.5, *color);
                }
            }
            SkydivePrimitive::Arc {
                center,
                radius,
                start_degrees,
                end_degrees,
                stroke_width,
                color,
            } => draw_arc(
                self.pixmap,
                *center,
                *radius,
                *start_degrees,
                *end_degrees,
                *stroke_width,
                *color,
            ),
            SkydivePrimitive::Polyline {
                points,
                stroke_width,
                color,
            } => stroke_points(
                self.pixmap,
                points,
                *stroke_width,
                *color,
                BlendMode::SourceOver,
            ),
            SkydivePrimitive::Label {
                at,
                text,
                font_size,
                color,
                backing,
            } => draw_label(
                self.pixmap,
                self.fonts,
                self.cache,
                *at,
                text,
                *font_size,
                *color,
                *backing,
            ),
            SkydivePrimitive::Canvas {
                name,
                origin,
                size,
                stroke_width,
                color,
            } => {
                let Some((x, y, w, h)) = finite_rect(*origin, *size) else {
                    stroke_dot(self.pixmap, *origin, 3.0, *color);
                    return;
                };
                if let Some(path) = rounded_rect_path(x, y, w, h, 8.0) {
                    stroke_shape(self.pixmap, &path, *color, *stroke_width);
                }
                let header = if name.is_empty() {
                    "canvas".to_owned()
                } else {
                    name.clone()
                };
                draw_label(
                    self.pixmap,
                    self.fonts,
                    self.cache,
                    (x + 6.0, y + 6.0),
                    &header,
                    (11.0_f32).min((h * 0.3).max(8.0)),
                    *color,
                    DARK_BACKING,
                );
            }
            SkydivePrimitive::Ink {
                tool,
                points,
                stroke_width,
                color,
                text,
            } => {
                let width = if stroke_width.is_finite() && *stroke_width > 0.0 {
                    *stroke_width
                } else {
                    tool.default_width()
                };
                match tool {
                    InkTool::Pen
                    | InkTool::Pen2
                    | InkTool::Pen3
                    | InkTool::Pen4
                    | InkTool::Pen5
                    | InkTool::Pen6
                    | InkTool::Pen7 => stroke_points(
                        self.pixmap,
                        points,
                        width,
                        *color,
                        BlendMode::SourceOver,
                    ),
                    InkTool::Eraser => stroke_points(
                        self.pixmap,
                        points,
                        width,
                        *color,
                        BlendMode::Clear,
                    ),
                    InkTool::Selection => draw_selection(self.pixmap, points, width, *color),
                    InkTool::Text1 | InkTool::Label => {
                        let at = points
                            .iter()
                            .copied()
                            .find(|(x, y)| x.is_finite() && y.is_finite())
                            .unwrap_or((8.0, 8.0));
                        let font_size = (width * 5.0).clamp(12.0, 72.0);
                        if text.is_empty() {
                            if let Some(path) = rounded_rect_path(
                                at.0,
                                at.1,
                                font_size * 0.8,
                                font_size * 0.8,
                                3.0,
                            ) {
                                fill_shape(self.pixmap, &path, *color);
                            }
                        } else {
                            draw_label(
                                self.pixmap,
                                self.fonts,
                                self.cache,
                                at,
                                text,
                                font_size,
                                *color,
                                DARK_BACKING,
                            );
                        }
                    }
                    InkTool::Bg => match points_bounds(points) {
                        Some((x, y, w, h)) => fill_rectangle(self.pixmap, x, y, w, h, *color),
                        None => fill_rectangle(
                            self.pixmap,
                            0.0,
                            0.0,
                            self.width,
                            self.height,
                            *color,
                        ),
                    },
                }
            }
            SkydivePrimitive::Angle {
                origin,
                radius,
                start_degrees,
                end_degrees,
                stroke_width,
                color,
            } => draw_sector(
                self.pixmap,
                *origin,
                *radius,
                *start_degrees,
                *end_degrees,
                *stroke_width,
                *color,
            ),
            SkydivePrimitive::CanvasList | SkydivePrimitive::ClearAnnotations => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visible(pixmap: &Pixmap) -> usize {
        let mut count = 0usize;
        for y in 0..pixmap.height() {
            for x in 0..pixmap.width() {
                if pixmap.pixel(x, y).is_some_and(|p| p.alpha() > 0) {
                    count += 1;
                }
            }
        }
        count
    }

    fn render_one(
        primitive: SkydivePrimitive,
    ) -> Result<Pixmap, Box<dyn std::error::Error>> {
        let mut state = SkydiveCanvasState::new();
        let outcome = state.apply(primitive)?;
        if !matches!(
            outcome,
            SkydiveCanvasOutcome::Drawn | SkydiveCanvasOutcome::CanvasSelected { .. }
        ) {
            return Err(format!("expected drawing outcome, got {outcome:?}").into());
        }
        Ok(state.render_to_pixmap(160, 120))
    }

    #[test]
    fn every_drawing_primitive_paints_pixels() -> Result<(), Box<dyn std::error::Error>> {
        let color = SkydiveColor::rgb(255, 190, 40);
        let cases = vec![
            SkydivePrimitive::Box {
                origin: (20.0, 20.0),
                size: (100.0, 60.0),
                radius: 10.0,
                stroke_width: 4.0,
                color,
            },
            SkydivePrimitive::Fill {
                origin: (10.0, 10.0),
                size: (60.0, 40.0),
                color,
            },
            SkydivePrimitive::Rect {
                origin: (25.0, 20.0),
                size: (80.0, 50.0),
                stroke_width: 4.0,
                color,
            },
            SkydivePrimitive::Line {
                from: (10.0, 10.0),
                to: (140.0, 100.0),
                stroke_width: 5.0,
                color,
            },
            SkydivePrimitive::Platter {
                origin: (50.0, 40.0),
                size: (50.0, 30.0),
                padding: 10.0,
                stroke_width: 2.0,
                color,
            },
            SkydivePrimitive::Circle {
                center: (80.0, 60.0),
                radius: 30.0,
                stroke_width: 4.0,
                color,
            },
            SkydivePrimitive::Arc {
                center: (80.0, 60.0),
                radius: 40.0,
                start_degrees: 0.0,
                end_degrees: 180.0,
                stroke_width: 4.0,
                color,
            },
            SkydivePrimitive::Polyline {
                points: vec![(10.0, 100.0), (60.0, 20.0), (150.0, 90.0)],
                stroke_width: 4.0,
                color,
            },
            SkydivePrimitive::Label {
                at: (10.0, 20.0),
                text: "Skydive label".into(),
                font_size: 18.0,
                color: SkydiveColor::rgb(250, 250, 250),
                backing: DARK_BACKING,
            },
            SkydivePrimitive::Canvas {
                name: "board".into(),
                origin: (10.0, 10.0),
                size: (130.0, 90.0),
                stroke_width: 3.0,
                color,
            },
            SkydivePrimitive::Ink {
                tool: InkTool::Pen,
                points: vec![(10.0, 90.0), (70.0, 20.0), (140.0, 80.0)],
                stroke_width: 5.0,
                color,
                text: String::new(),
            },
            SkydivePrimitive::Angle {
                origin: (80.0, 60.0),
                radius: 40.0,
                start_degrees: 0.0,
                end_degrees: 90.0,
                stroke_width: 3.0,
                color,
            },
        ];
        for (index, primitive) in cases.into_iter().enumerate() {
            let pixmap = render_one(primitive)?;
            assert!(visible(&pixmap) > 0, "case {index} rendered nothing");
        }
        Ok(())
    }

    #[test]
    fn ink_tools_and_eraser_and_canvas_cap_work() -> Result<(), Box<dyn std::error::Error>> {
        for tool in [
            InkTool::Pen,
            InkTool::Pen2,
            InkTool::Pen3,
            InkTool::Pen4,
            InkTool::Pen5,
            InkTool::Pen6,
            InkTool::Pen7,
            InkTool::Selection,
            InkTool::Text1,
            InkTool::Label,
            InkTool::Bg,
        ] {
            let pixmap = render_one(SkydivePrimitive::Ink {
                tool,
                points: vec![(20.0, 60.0), (130.0, 80.0)],
                stroke_width: 4.0,
                color: SkydiveColor::rgb(255, 40, 40),
                text: "ink".into(),
            })?;
            assert!(visible(&pixmap) > 0, "{tool:?} rendered nothing");
        }

        let mut state = SkydiveCanvasState::new();
        state.apply(SkydivePrimitive::Fill {
            origin: (10.0, 10.0),
            size: (140.0, 100.0),
            color: SkydiveColor::rgb(30, 200, 60),
        })?;
        state.apply(SkydivePrimitive::Ink {
            tool: InkTool::Eraser,
            points: vec![(30.0, 60.0), (130.0, 60.0)],
            stroke_width: 12.0,
            color: SkydiveColor::rgb(255, 255, 255),
            text: String::new(),
        })?;
        let erased = state.render_to_pixmap(160, 120);
        assert_eq!(erased.pixel(80, 60).map_or(255, |p| p.alpha()), 0);
        assert!(erased.pixel(15, 15).is_some_and(|p| p.alpha() > 0));

        let mut state = SkydiveCanvasState::new();
        for index in 0..MAX_CANVASES {
            state.apply(SkydivePrimitive::Canvas {
                name: format!("canvas-{index}"),
                origin: (5.0, 5.0),
                size: (80.0, 50.0),
                stroke_width: 2.0,
                color: SkydiveColor::rgb(20, 220, 230),
            })?;
        }
        let overflow = state.apply(SkydivePrimitive::Canvas {
            name: "canvas-32".into(),
            origin: (5.0, 5.0),
            size: (80.0, 50.0),
            stroke_width: 2.0,
            color: SkydiveColor::rgb(20, 220, 230),
        });
        assert!(matches!(
            overflow,
            Err(SkydiveCanvasError::CanvasLimitExceeded { max: 32 })
        ));
        let list = state.apply(SkydivePrimitive::CanvasList)?;
        assert!(matches!(
            list,
            SkydiveCanvasOutcome::CanvasList { canvases } if canvases.len() == MAX_CANVASES
        ));
        assert!(visible(&state.render_to_pixmap(160, 120)) > 0);
        assert_eq!(
            state.apply(SkydivePrimitive::ClearAnnotations)?,
            SkydiveCanvasOutcome::Cleared
        );
        assert_eq!(visible(&state.render_to_pixmap(160, 120)), 0);
        Ok(())
    }

    #[test]
    fn raster_layer_target_rect_stays_aligned_across_single_right_and_left_monitors() {
        let mut src = Pixmap::new(1280, 720).expect("1280x720 source pixmap");
        let paint = paint(SkydiveColor::rgb(255, 136, 0));
        if let Some(rect) = tiny_skia::Rect::from_ltrb(950.0, 300.0, 1050.0, 380.0) {
            src.fill_rect(rect, &paint, Transform::identity(), None);
        }
        let primary = crate::desktop::Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let state = SkydiveCanvasState::from_raster_in_rect(
            1280,
            720,
            src.data().to_vec(),
            primary,
        )
        .expect("anchored raster state");

        let x_bounds = |pixmap: &Pixmap| -> (u32, u32, usize) {
            let mut min_x = u32::MAX;
            let mut max_x = 0u32;
            let mut count = 0usize;
            for y in 0..pixmap.height() {
                for x in 0..pixmap.width() {
                    if pixmap.pixel(x, y).is_some_and(|p| p.alpha() > 0) {
                        min_x = min_x.min(x);
                        max_x = max_x.max(x);
                        count += 1;
                    }
                }
            }
            (min_x, max_x, count)
        };

        let single = state.render_to_pixmap(1920, 1080);
        let dual_right = state.render_to_pixmap(3840, 1080);
        let dual_left = state.render_in_workspace(crate::desktop::Rect {
            x: -1920,
            y: 0,
            width: 3840,
            height: 1080,
        });

        let (s_min, s_max, s_cnt) = x_bounds(&single);
        let (r_min, r_max, r_cnt) = x_bounds(&dual_right);
        let (l_min, l_max, l_cnt) = x_bounds(&dual_left);

        assert!(s_cnt > 0);
        assert_eq!((s_min, s_max, s_cnt), (r_min, r_max, r_cnt));
        assert!(r_max < 1920, "right secondary monitor must stay empty: max_x={r_max}");
        assert_eq!(l_min, s_min + 1920);
        assert_eq!(l_max, s_max + 1920);
        assert_eq!(l_cnt, s_cnt);
    }
}
