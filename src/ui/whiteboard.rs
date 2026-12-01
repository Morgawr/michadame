//! Full-screen transparent drawing whiteboard layer (toggled with `H`).
//!
//! Covers the entire video viewport with a transparent drawing surface.
//! Renders above shaders, CRT borders, Niconico comments, OCR boxes, and OCR dictionary popups,
//! while staying beneath the Webcam overlay, Debug window, and Twitch chat overlay.
//! Supports freehand `Pen`, filled borderless `Square`, and `Eraser` tools with zero
//! anti-aliasing or smoothing, plus `Ctrl+Z` undo and `Ctrl+Y` redo history.

use crate::app::AppState;
use eframe::egui::{self, Color32, Pos2, Rect, Rounding, Sense, Stroke, TextureOptions, Vec2};
use std::collections::VecDeque;

/// Default pen/eraser brush diameter in pixels.
pub const DEFAULT_BRUSH_SIZE: u32 = 4;
/// Minimum brush diameter in pixels.
pub const MIN_BRUSH_SIZE: u32 = 1;
/// Maximum brush diameter in pixels.
pub const MAX_BRUSH_SIZE: u32 = 50;
/// Maximum number of canvas snapshots retained in the `Ctrl+Z` undo buffer.
pub const MAX_UNDO_STEPS: usize = 32;

/// Active drawing tool on the whiteboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum WhiteboardTool {
    #[default]
    Pen,
    Square,
    Eraser,
}

/// Basic palette colors available in the whiteboard toolbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum WhiteboardColor {
    Green,
    Red,
    Blue,
    Yellow,
    White,
    #[default]
    Black,
}

impl WhiteboardColor {
    /// All palette colors in toolbar display order.
    pub const ALL: [WhiteboardColor; 6] = [
        WhiteboardColor::Green,
        WhiteboardColor::Red,
        WhiteboardColor::Blue,
        WhiteboardColor::Yellow,
        WhiteboardColor::White,
        WhiteboardColor::Black,
    ];

    /// Exact RGBA bytes written to the raster canvas buffer when drawing with this color.
    #[inline]
    pub const fn to_rgba(self) -> [u8; 4] {
        match self {
            WhiteboardColor::Green => [22, 163, 74, 255],
            WhiteboardColor::Red => [220, 38, 38, 255],
            WhiteboardColor::Blue => [37, 99, 235, 255],
            WhiteboardColor::Yellow => [250, 204, 21, 255],
            WhiteboardColor::White => [255, 255, 255, 255],
            WhiteboardColor::Black => [0, 0, 0, 255],
        }
    }

    /// Converts the palette color to an `egui::Color32` for UI rendering.
    #[inline]
    pub const fn to_color32(self) -> Color32 {
        let [r, g, b, a] = self.to_rgba();
        Color32::from_rgba_premultiplied(r, g, b, a)
    }

    /// Human-readable name for hover tooltips.
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            WhiteboardColor::Green => "Green",
            WhiteboardColor::Red => "Red",
            WhiteboardColor::Blue => "Blue",
            WhiteboardColor::Yellow => "Yellow",
            WhiteboardColor::White => "White",
            WhiteboardColor::Black => "Black",
        }
    }
}

/// Canvas dimensions in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CanvasSize {
    pub width: u32,
    pub height: u32,
}

impl From<(u32, u32)> for CanvasSize {
    #[inline]
    fn from((width, height): (u32, u32)) -> Self {
        Self { width, height }
    }
}

impl CanvasSize {
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    #[inline]
    pub const fn byte_len(self) -> usize {
        (self.width as usize) * (self.height as usize) * 4
    }

    #[inline]
    pub fn max_with(self, other: Self) -> Self {
        Self {
            width: self.width.max(other.width),
            height: self.height.max(other.height),
        }
    }
}

/// Axis-aligned pixel rectangle `(x, y, width, height)` in canvas coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl PixelRect {
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.w == 0 || self.h == 0
    }

    #[inline]
    fn from_patch(patch: &UndoPatch) -> Self {
        Self {
            x: patch.x,
            y: patch.y,
            w: patch.w,
            h: patch.h,
        }
    }

    #[inline]
    fn contains_rect(self, other: Self) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.x + other.w <= self.x + self.w
            && other.y + other.h <= self.y + self.h
    }

    #[inline]
    fn union(self, other: Self) -> Self {
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = (self.x + self.w - 1).max(other.x + other.w - 1);
        let y1 = (self.y + self.h - 1).max(other.y + other.h - 1);
        Self {
            x: x0,
            y: y0,
            w: x1 - x0 + 1,
            h: y1 - y0 + 1,
        }
    }
}

/// Signed integer canvas pixel coordinate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GridPoint {
    pub x: i32,
    pub y: i32,
}

impl From<(i32, i32)> for GridPoint {
    #[inline]
    fn from((x, y): (i32, i32)) -> Self {
        Self { x, y }
    }
}

/// Inclusive pixel bounding box `[min_x..=max_x, min_y..=max_y]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirtyBounds {
    pub min_x: usize,
    pub min_y: usize,
    pub max_x: usize,
    pub max_y: usize,
}

impl DirtyBounds {
    #[inline]
    fn from_array([min_x, min_y, max_x, max_y]: [usize; 4]) -> Self {
        Self {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    #[inline]
    const fn to_array(self) -> [usize; 4] {
        [self.min_x, self.min_y, self.max_x, self.max_y]
    }

    #[inline]
    fn from_point(point: GridPoint) -> Option<Self> {
        if point.x < 0 || point.y < 0 {
            return None;
        }
        let (x, y) = (point.x as usize, point.y as usize);
        Some(Self {
            min_x: x,
            min_y: y,
            max_x: x,
            max_y: y,
        })
    }

    #[inline]
    fn clamp_to(self, size: CanvasSize) -> Option<Self> {
        let (cw, ch) = (size.width as usize, size.height as usize);
        if cw == 0
            || ch == 0
            || self.min_x > self.max_x
            || self.min_y > self.max_y
            || self.min_x >= cw
            || self.min_y >= ch
        {
            return None;
        }
        Some(Self {
            min_x: self.min_x,
            min_y: self.min_y,
            max_x: self.max_x.min(cw - 1),
            max_y: self.max_y.min(ch - 1),
        })
    }

    #[inline]
    fn merge(self, other: Self) -> Self {
        Self {
            min_x: self.min_x.min(other.min_x),
            min_y: self.min_y.min(other.min_y),
            max_x: self.max_x.max(other.max_x),
            max_y: self.max_y.max(other.max_y),
        }
    }

    #[inline]
    fn to_pixel_rect(self) -> PixelRect {
        PixelRect {
            x: self.min_x as u32,
            y: self.min_y as u32,
            w: (self.max_x - self.min_x + 1) as u32,
            h: (self.max_y - self.min_y + 1) as u32,
        }
    }
}

struct BresenhamIter {
    x: i32,
    y: i32,
    x1: i32,
    y1: i32,
    dx: i32,
    dy: i32,
    sx: i32,
    sy: i32,
    err: i32,
    done: bool,
}

impl BresenhamIter {
    fn new(from: GridPoint, to: GridPoint) -> Self {
        let dx = (to.x - from.x).abs();
        let dy = -(to.y - from.y).abs();
        Self {
            x: from.x,
            y: from.y,
            x1: to.x,
            y1: to.y,
            dx,
            dy,
            sx: if from.x < to.x { 1 } else { -1 },
            sy: if from.y < to.y { 1 } else { -1 },
            err: dx + dy,
            done: false,
        }
    }

    fn advance(&mut self) {
        let e2 = 2 * self.err;
        if e2 >= self.dy {
            if self.x == self.x1 {
                self.done = true;
                return;
            }
            self.err += self.dy;
            self.x += self.sx;
        }
        if e2 <= self.dx {
            if self.y == self.y1 {
                self.done = true;
                return;
            }
            self.err += self.dx;
            self.y += self.sy;
        }
    }
}

impl Iterator for BresenhamIter {
    type Item = GridPoint;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let point = GridPoint {
            x: self.x,
            y: self.y,
        };
        if self.x == self.x1 && self.y == self.y1 {
            self.done = true;
            return Some(point);
        }
        self.advance();
        Some(point)
    }
}

/// Compact bounding-box diff patch stored in the `Ctrl+Z` / `Ctrl+Y` history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoPatch {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub before_rgba: Vec<u8>,
    pub after_rgba: Vec<u8>,
}

/// Result of synchronizing `canvas_rgba` with the GPU texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhiteboardTextureUpload {
    /// No upload required this frame.
    None,
    /// Initial texture allocation or full-canvas upload (`load_texture` / `set`).
    Full { width: usize, height: usize },
    /// Sub-region upload via `TextureHandle::set_partial`.
    Partial {
        x: usize,
        y: usize,
        width: usize,
        height: usize,
    },
}

/// Runtime state of the transparent drawing whiteboard.
pub struct WhiteboardState {
    /// Whether the transparent whiteboard layer is currently active/visible (toggled with `H`).
    pub open: bool,
    /// Currently selected tool (`Pen`, `Square`, or `Eraser`).
    pub tool: WhiteboardTool,
    /// Currently selected color for `Pen` and `Square`.
    pub color: WhiteboardColor,
    /// Diameter of the pen/eraser brush in pixels (`1..=50`).
    pub brush_size: u32,
    /// Backing RGBA pixel buffer (`[0, 0, 0, 0]` = unpainted/erased, `alpha = 255` = painted).
    pub canvas_rgba: Vec<u8>,
    /// Dimensions `(width, height)` of `canvas_rgba` in pixels.
    pub canvas_size: (u32, u32),
    /// Nearest-neighbor GPU texture uploaded from `canvas_rgba`.
    pub texture: Option<egui::TextureHandle>,
    /// Whether `canvas_rgba` has been modified since the last texture upload.
    pub texture_dirty: bool,
    /// Whether the entire `canvas_rgba` must be uploaded (initial create or canvas resize).
    pub texture_full_upload_needed: bool,
    /// Inclusive pixel bounding box `[min_x, min_y, max_x, max_y]` modified since last upload.
    pub dirty_rect: Option<[usize; 4]>,
    /// Whether the user is currently holding the primary mouse button for a `Pen`/`Eraser` stroke.
    pub is_drawing: bool,
    /// Previous integer canvas pixel position during an active stroke, for Bresenham interpolation.
    pub last_draw_pos: Option<(i32, i32)>,
    /// Anchor pixel `(x, y)` when dragging a filled `Square` shape.
    pub square_start: Option<(i32, i32)>,
    /// Current drag pixel `(x, y)` when dragging a filled `Square` shape.
    pub square_current: Option<(i32, i32)>,
    /// Undo history queue (`Ctrl+Z`) storing compact bounding-box diff patches.
    pub undo_stack: VecDeque<UndoPatch>,
    /// Redo history queue (`Ctrl+Y`) storing undone compact bounding-box diff patches.
    pub redo_stack: VecDeque<UndoPatch>,
    /// Whether the back entry of `undo_stack` is still accumulating modifications for an active stroke.
    active_patch_open: bool,
    /// Height of the top toolbar from the most recent frame.
    pub last_toolbar_height: f32,
}

impl Default for WhiteboardState {
    fn default() -> Self {
        Self {
            open: false,
            tool: WhiteboardTool::Pen,
            color: WhiteboardColor::Black,
            brush_size: DEFAULT_BRUSH_SIZE,
            canvas_rgba: Vec::new(),
            canvas_size: (0, 0),
            texture: None,
            texture_dirty: true,
            texture_full_upload_needed: true,
            dirty_rect: None,
            is_drawing: false,
            last_draw_pos: None,
            square_start: None,
            square_current: None,
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
            active_patch_open: false,
            last_toolbar_height: 36.0,
        }
    }
}

impl WhiteboardState {
    /// Toggles the transparent whiteboard layer on or off.
    pub fn toggle(&mut self) {
        self.open = !self.open;
        if !self.open {
            self.cancel_active_interaction();
        }
    }

    /// Cancels any in-progress stroke or square drag, sealing any already-drawn stroke patch.
    pub fn cancel_active_interaction(&mut self) {
        self.is_drawing = false;
        self.last_draw_pos = None;
        self.square_start = None;
        self.square_current = None;
        self.seal_active_patch();
    }

    /// Returns true if the whiteboard layer is currently active on screen.
    #[inline]
    pub fn is_visible(&self) -> bool {
        self.open
    }

    /// Returns true if the user is actively dragging a stroke or square on the whiteboard.
    #[inline]
    pub fn is_interacting(&self) -> bool {
        self.is_drawing || self.square_start.is_some()
    }

    /// Returns true if `pos` is inside the whiteboard when the whiteboard is open.
    #[inline]
    pub fn contains_pointer(&self, pos: Option<Pos2>, screen_rect: Rect) -> bool {
        self.open && pos.is_some_and(|p| screen_rect.contains(p))
    }

    #[inline]
    fn size(&self) -> CanvasSize {
        CanvasSize::from(self.canvas_size)
    }

    /// Expands `dirty_rect` to cover inclusive `bounds` and marks texture dirty.
    #[inline]
    fn mark_dirty_rect(&mut self, bounds: DirtyBounds) {
        let Some(clamped) = bounds.clamp_to(self.size()) else {
            return;
        };
        self.dirty_rect = Some(match self.dirty_rect {
            Some(existing) => DirtyBounds::from_array(existing).merge(clamped).to_array(),
            None => clamped.to_array(),
        });
        self.texture_dirty = true;
    }

    /// Copies a `PixelRect` sub-rectangle out of `self.canvas_rgba`.
    fn extract_rect_rgba(&self, rect: PixelRect) -> Vec<u8> {
        let (cw, ch) = (self.canvas_size.0 as usize, self.canvas_size.1 as usize);
        let (x, y, w, h) = (
            rect.x as usize,
            rect.y as usize,
            rect.w as usize,
            rect.h as usize,
        );
        if cw == 0 || ch == 0 || w == 0 || h == 0 || x >= cw || y >= ch {
            return Vec::new();
        }
        let copy_w = w.min(cw - x);
        let copy_h = h.min(ch - y);
        let mut out = vec![0u8; w * h * 4];
        let src_row_bytes = cw * 4;
        let dst_row_bytes = w * 4;
        let copy_bytes = copy_w * 4;
        for row in 0..copy_h {
            let src_start = (y + row) * src_row_bytes + x * 4;
            let dst_start = row * dst_row_bytes;
            out[dst_start..dst_start + copy_bytes]
                .copy_from_slice(&self.canvas_rgba[src_start..src_start + copy_bytes]);
        }
        out
    }

    /// Writes `patch_rgba` (`rect.w * rect.h * 4` bytes) back into `self.canvas_rgba` and marks dirty.
    fn apply_rect_rgba(&mut self, rect: PixelRect, patch_rgba: &[u8]) {
        let (cw, ch) = (self.canvas_size.0 as usize, self.canvas_size.1 as usize);
        let (x, y, w, h) = (
            rect.x as usize,
            rect.y as usize,
            rect.w as usize,
            rect.h as usize,
        );
        if cw == 0
            || ch == 0
            || w == 0
            || h == 0
            || x >= cw
            || y >= ch
            || patch_rgba.len() < w * h * 4
        {
            return;
        }
        let copy_w = w.min(cw - x);
        let copy_h = h.min(ch - y);
        let dst_row_bytes = cw * 4;
        let src_row_bytes = w * 4;
        let copy_bytes = copy_w * 4;
        for row in 0..copy_h {
            let src_start = row * src_row_bytes;
            let dst_start = (y + row) * dst_row_bytes + x * 4;
            self.canvas_rgba[dst_start..dst_start + copy_bytes]
                .copy_from_slice(&patch_rgba[src_start..src_start + copy_bytes]);
        }
        self.mark_dirty_rect(DirtyBounds {
            min_x: x,
            min_y: y,
            max_x: x + copy_w - 1,
            max_y: y + copy_h - 1,
        });
    }

    fn init_active_undo_patch(&mut self, rect: PixelRect) {
        let before = self.extract_rect_rgba(rect);
        if let Some(patch) = self.undo_stack.back_mut() {
            patch.x = rect.x;
            patch.y = rect.y;
            patch.w = rect.w;
            patch.h = rect.h;
            patch.before_rgba = before;
        }
    }

    fn expand_active_undo_patch(&mut self, old: PixelRect, union: PixelRect) {
        // Every pixel outside `old` is untouched since stroke start, so extract `union`
        // from `canvas_rgba` first and restore the prior sub-rect on top.
        let mut new_before = self.extract_rect_rgba(union);
        let Some(patch) = self.undo_stack.back_mut() else {
            return;
        };
        let dst_row_bytes = (union.w as usize) * 4;
        let src_row_bytes = (old.w as usize) * 4;
        let off_x = (old.x - union.x) as usize;
        let off_y = (old.y - union.y) as usize;
        for row in 0..old.h as usize {
            let src_start = row * src_row_bytes;
            let dst_start = (off_y + row) * dst_row_bytes + off_x * 4;
            new_before[dst_start..dst_start + src_row_bytes]
                .copy_from_slice(&patch.before_rgba[src_start..src_start + src_row_bytes]);
        }
        patch.x = union.x;
        patch.y = union.y;
        patch.w = union.w;
        patch.h = union.h;
        patch.before_rgba = new_before;
    }

    /// Ensures the active open `UndoPatch` covers inclusive `bounds` BEFORE pixels are mutated.
    fn prepare_undo_region(&mut self, bounds: DirtyBounds) {
        if !self.active_patch_open {
            return;
        }
        let Some(clamped) = bounds.clamp_to(self.size()) else {
            return;
        };
        let Some(old) = self.undo_stack.back().map(PixelRect::from_patch) else {
            self.active_patch_open = false;
            return;
        };
        let req = clamped.to_pixel_rect();
        if old.is_empty() {
            self.init_active_undo_patch(req);
        } else if !old.contains_rect(req) {
            self.expand_active_undo_patch(old, old.union(req));
        }
    }

    /// Finalizes `after_rgba` for the currently open `UndoPatch` on the back of `undo_stack`.
    pub fn seal_active_patch(&mut self) {
        if !self.active_patch_open {
            return;
        }
        self.active_patch_open = false;
        let Some(rect) = self.undo_stack.back().map(PixelRect::from_patch) else {
            return;
        };
        if rect.is_empty() {
            self.undo_stack.pop_back();
            return;
        }
        let after = self.extract_rect_rgba(rect);
        if let Some(patch) = self.undo_stack.back_mut() {
            patch.after_rgba = after;
        }
    }

    /// Begins recording a compact `UndoPatch` on the `Ctrl+Z` undo stack and clears `redo_stack`.
    pub fn save_undo_snapshot(&mut self) {
        if self.canvas_rgba.is_empty() || self.size().is_empty() {
            return;
        }
        self.seal_active_patch();
        if self.undo_stack.len() >= MAX_UNDO_STEPS {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(UndoPatch {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            before_rgba: Vec::new(),
            after_rgba: Vec::new(),
        });
        self.active_patch_open = true;
        self.redo_stack.clear();
    }

    /// Undoes the most recent drawing operation (`Ctrl+Z`), moving the patch to `redo_stack`.
    /// Returns `true` if an undo patch was restored.
    pub fn undo(&mut self) -> bool {
        self.cancel_active_interaction();
        let Some(patch) = self.undo_stack.pop_back() else {
            return false;
        };
        self.apply_rect_rgba(PixelRect::from_patch(&patch), &patch.before_rgba);
        if self.redo_stack.len() >= MAX_UNDO_STEPS {
            self.redo_stack.pop_front();
        }
        self.redo_stack.push_back(patch);
        true
    }

    /// Repeats/redoes the most recently undone drawing operation (`Ctrl+Y`).
    /// Returns `true` if a redo patch was restored.
    pub fn redo(&mut self) -> bool {
        self.cancel_active_interaction();
        let Some(patch) = self.redo_stack.pop_back() else {
            return false;
        };
        self.apply_rect_rgba(PixelRect::from_patch(&patch), &patch.after_rgba);
        if self.undo_stack.len() >= MAX_UNDO_STEPS {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(patch);
        true
    }

    /// Resizes a raw RGBA buffer from `old_size` to `new_size`, preserving top-left pixels.
    fn resize_rgba_buffer(buf: &[u8], old_size: CanvasSize, new_size: CanvasSize) -> Vec<u8> {
        let mut new_rgba = vec![0u8; new_size.byte_len()];
        if !old_size.is_empty() && buf.len() == old_size.byte_len() {
            let copy_row_bytes = (old_size.width.min(new_size.width) * 4) as usize;
            let old_row_bytes = (old_size.width * 4) as usize;
            let new_row_bytes = (new_size.width * 4) as usize;
            for y in 0..old_size.height.min(new_size.height) as usize {
                let src_start = y * old_row_bytes;
                let dst_start = y * new_row_bytes;
                new_rgba[dst_start..dst_start + copy_row_bytes]
                    .copy_from_slice(&buf[src_start..src_start + copy_row_bytes]);
            }
        }
        new_rgba
    }

    /// Ensures the backing RGBA pixel buffer is at least `min_size`, ignoring 0-sized
    /// transient resize frames and preserving existing pixels and compact undo/redo patches.
    pub fn ensure_canvas_size(&mut self, min_size: CanvasSize) {
        if min_size.is_empty() {
            return;
        }
        let current = self.size();
        if current.width >= min_size.width
            && current.height >= min_size.height
            && self.canvas_rgba.len() == current.byte_len()
        {
            return;
        }
        if !self.is_drawing {
            self.seal_active_patch();
        }

        let next = current.max_with(min_size);
        self.canvas_rgba = Self::resize_rgba_buffer(&self.canvas_rgba, current, next);
        self.canvas_size = (next.width, next.height);
        self.texture_full_upload_needed = true;
        self.dirty_rect = None;
        self.texture_dirty = true;
    }

    fn find_painted_bounds(&self) -> Option<DirtyBounds> {
        let (cw, ch) = (self.canvas_size.0 as usize, self.canvas_size.1 as usize);
        if cw == 0 || ch == 0 || self.canvas_rgba.len() != cw * ch * 4 {
            return None;
        }
        let mut min_x = cw;
        let mut min_y = ch;
        let mut max_x = 0usize;
        let mut max_y = 0usize;
        let row_bytes = cw * 4;
        for y in 0..ch {
            let row = &self.canvas_rgba[y * row_bytes..(y + 1) * row_bytes];
            if !row.iter().any(|&b| b != 0) {
                continue;
            }
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            for (x, px) in row.as_chunks::<4>().0.iter().enumerate() {
                if *px != [0, 0, 0, 0] {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                }
            }
        }
        (min_x <= max_x && min_y <= max_y).then_some(DirtyBounds {
            min_x,
            min_y,
            max_x,
            max_y,
        })
    }

    /// Clears all drawn pixels on the canvas back to transparent (`[0, 0, 0, 0]`), recording
    /// a compact bounding-box undo patch only for the painted region.
    pub fn clear_canvas(&mut self) {
        let Some(bounds) = self.find_painted_bounds() else {
            self.seal_active_patch();
            return;
        };
        let row_bytes = (self.canvas_size.0 as usize) * 4;
        self.save_undo_snapshot();
        self.prepare_undo_region(bounds);
        let clear_span = (bounds.max_x - bounds.min_x + 1) * 4;
        for y in bounds.min_y..=bounds.max_y {
            let start = y * row_bytes + bounds.min_x * 4;
            self.canvas_rgba[start..start + clear_span].fill(0);
        }
        self.seal_active_patch();
        self.mark_dirty_rect(bounds);
    }

    fn active_brush_rgba(&self) -> [u8; 4] {
        match self.tool {
            WhiteboardTool::Pen | WhiteboardTool::Square => self.color.to_rgba(),
            WhiteboardTool::Eraser => [0, 0, 0, 0],
        }
    }

    fn stamp_single_pixel(&mut self, center: GridPoint, rgba: [u8; 4]) {
        let (w, h) = (self.canvas_size.0 as i32, self.canvas_size.1 as i32);
        if center.x < 0 || center.x >= w || center.y < 0 || center.y >= h {
            return;
        }
        let Some(bounds) = DirtyBounds::from_point(center) else {
            return;
        };
        self.prepare_undo_region(bounds);
        let idx = ((center.y * w + center.x) * 4) as usize;
        self.canvas_rgba[idx..idx + 4].copy_from_slice(&rgba);
        self.mark_dirty_rect(bounds);
    }

    fn stamp_circle_brush(&mut self, center: GridPoint, size: i32, rgba: [u8; 4]) {
        let (w, h) = (self.canvas_size.0 as i32, self.canvas_size.1 as i32);
        let r_sq_four = size * size;
        let min_offset = -(size / 2);
        let max_offset = min_offset + size - 1;
        let center_shift = if size % 2 == 0 { 1 } else { 0 };

        let bx0 = (center.x + min_offset).max(0);
        let by0 = (center.y + min_offset).max(0);
        let bx1 = (center.x + max_offset).min(w - 1);
        let by1 = (center.y + max_offset).min(h - 1);
        if bx0 > bx1 || by0 > by1 {
            return;
        }
        let bounds = DirtyBounds {
            min_x: bx0 as usize,
            min_y: by0 as usize,
            max_x: bx1 as usize,
            max_y: by1 as usize,
        };
        self.prepare_undo_region(bounds);

        for py in by0..=by1 {
            let dy_twice = 2 * (py - center.y) + center_shift;
            for px in bx0..=bx1 {
                let dx_twice = 2 * (px - center.x) + center_shift;
                if dx_twice * dx_twice + dy_twice * dy_twice <= r_sq_four {
                    let idx = ((py * w + px) * 4) as usize;
                    self.canvas_rgba[idx..idx + 4].copy_from_slice(&rgba);
                }
            }
        }
        self.mark_dirty_rect(bounds);
    }

    /// Stamps a hard, un-aliased brush footprint centered at `center` using the current tool.
    pub fn stamp_brush(&mut self, center: GridPoint) {
        if self.size().is_empty() {
            return;
        }
        let rgba = self.active_brush_rgba();
        let size = self.brush_size.clamp(MIN_BRUSH_SIZE, MAX_BRUSH_SIZE) as i32;
        if size <= 1 {
            self.stamp_single_pixel(center, rgba);
        } else {
            self.stamp_circle_brush(center, size, rgba);
        }
    }

    fn reserve_stroke_undo_bounds(&mut self, from: GridPoint, to: GridPoint) {
        if !self.active_patch_open {
            return;
        }
        let (w, h) = (self.canvas_size.0 as i32, self.canvas_size.1 as i32);
        let size = self.brush_size.clamp(MIN_BRUSH_SIZE, MAX_BRUSH_SIZE) as i32;
        let min_offset = -(size / 2);
        let max_offset = min_offset + size - 1;
        let sx0 = (from.x.min(to.x) + min_offset).max(0);
        let sy0 = (from.y.min(to.y) + min_offset).max(0);
        let sx1 = (from.x.max(to.x) + max_offset).min(w - 1);
        let sy1 = (from.y.max(to.y) + max_offset).min(h - 1);
        if sx0 <= sx1 && sy0 <= sy1 {
            self.prepare_undo_region(DirtyBounds {
                min_x: sx0 as usize,
                min_y: sy0 as usize,
                max_x: sx1 as usize,
                max_y: sy1 as usize,
            });
        }
    }

    /// Rasterizes a continuous, un-smoothed integer Bresenham line from `from` to `to`.
    pub fn draw_stroke_line(&mut self, from: GridPoint, to: GridPoint) {
        if self.size().is_empty() {
            return;
        }
        // Pre-reserve the full line segment bounds once so per-step `stamp_brush` calls never reallocate.
        self.reserve_stroke_undo_bounds(from, to);
        for point in BresenhamIter::new(from, to) {
            self.stamp_brush(point);
        }
    }

    /// Fills a solid axis-aligned rectangle between `from` and `to` (inclusive) with the active
    /// `WhiteboardColor` and no border.
    pub fn fill_rect(&mut self, from: GridPoint, to: GridPoint) {
        let (w, h) = (self.canvas_size.0 as i32, self.canvas_size.1 as i32);
        if w <= 0 || h <= 0 {
            return;
        }
        let x0 = from.x.min(to.x).clamp(0, w - 1);
        let x1 = from.x.max(to.x).clamp(0, w - 1);
        let y0 = from.y.min(to.y).clamp(0, h - 1);
        let y1 = from.y.max(to.y).clamp(0, h - 1);
        let bounds = DirtyBounds {
            min_x: x0 as usize,
            min_y: y0 as usize,
            max_x: x1 as usize,
            max_y: y1 as usize,
        };

        self.prepare_undo_region(bounds);
        let rgba = self.color.to_rgba();
        for y in y0..=y1 {
            let row_offset = (y * w) as usize;
            for x in x0..=x1 {
                let idx = (row_offset + x as usize) * 4;
                self.canvas_rgba[idx..idx + 4].copy_from_slice(&rgba);
            }
        }
        self.mark_dirty_rect(bounds);
    }

    /// Apply a pointer sample at `point` in canvas coordinates, connecting from `last_draw_pos`
    /// if a stroke is already active.
    pub fn apply_pointer_sample(&mut self, point: GridPoint) {
        if let Some(prev) = self.last_draw_pos {
            self.draw_stroke_line(GridPoint::from(prev), point);
        } else {
            self.stamp_brush(point);
        }
        self.last_draw_pos = Some((point.x, point.y));
    }

    fn upload_full_texture(&mut self, ctx: &egui::Context) -> WhiteboardTextureUpload {
        let (cw, ch) = (self.canvas_size.0 as usize, self.canvas_size.1 as usize);
        let image = egui::ColorImage::from_rgba_unmultiplied([cw, ch], &self.canvas_rgba);
        if let Some(tex) = &mut self.texture {
            tex.set(image, TextureOptions::NEAREST);
        } else {
            self.texture =
                Some(ctx.load_texture("whiteboard_canvas_texture", image, TextureOptions::NEAREST));
        }
        self.texture_dirty = false;
        self.texture_full_upload_needed = false;
        self.dirty_rect = None;
        WhiteboardTextureUpload::Full {
            width: cw,
            height: ch,
        }
    }

    fn build_partial_image(&self, bounds: DirtyBounds) -> egui::ColorImage {
        let cw = self.canvas_size.0 as usize;
        let sub_w = bounds.max_x - bounds.min_x + 1;
        let sub_h = bounds.max_y - bounds.min_y + 1;
        let row_stride = cw * 4;
        if bounds.min_x == 0 && sub_w == cw {
            let slice =
                &self.canvas_rgba[bounds.min_y * row_stride..(bounds.max_y + 1) * row_stride];
            return egui::ColorImage::from_rgba_unmultiplied([sub_w, sub_h], slice);
        }
        let sub_row_bytes = sub_w * 4;
        let mut sub_rgba = vec![0u8; sub_w * sub_h * 4];
        for row in 0..sub_h {
            let src_start = (bounds.min_y + row) * row_stride + bounds.min_x * 4;
            let dst_start = row * sub_row_bytes;
            sub_rgba[dst_start..dst_start + sub_row_bytes]
                .copy_from_slice(&self.canvas_rgba[src_start..src_start + sub_row_bytes]);
        }
        egui::ColorImage::from_rgba_unmultiplied([sub_w, sub_h], &sub_rgba)
    }

    fn upload_partial_texture(&mut self, bounds: DirtyBounds) -> WhiteboardTextureUpload {
        let sub_w = bounds.max_x - bounds.min_x + 1;
        let sub_h = bounds.max_y - bounds.min_y + 1;
        let sub_image = self.build_partial_image(bounds);
        if let Some(tex) = &mut self.texture {
            tex.set_partial(
                [bounds.min_x, bounds.min_y],
                sub_image,
                TextureOptions::NEAREST,
            );
        }
        self.texture_dirty = false;
        WhiteboardTextureUpload::Partial {
            x: bounds.min_x,
            y: bounds.min_y,
            width: sub_w,
            height: sub_h,
        }
    }

    /// Synchronizes modified pixels in `canvas_rgba` to the nearest-neighbor GPU texture,
    /// using `TextureHandle::set_partial` whenever only a sub-rectangle changed.
    pub fn sync_texture(&mut self, ctx: &egui::Context) -> WhiteboardTextureUpload {
        let size = self.size();
        if size.is_empty() || self.canvas_rgba.len() != size.byte_len() {
            return WhiteboardTextureUpload::None;
        }
        let (cw, ch) = (size.width as usize, size.height as usize);
        let needs_full = self.texture_full_upload_needed
            || self
                .texture
                .as_ref()
                .is_none_or(|tex| tex.size() != [cw, ch]);
        if needs_full {
            return self.upload_full_texture(ctx);
        }
        if !self.texture_dirty {
            return WhiteboardTextureUpload::None;
        }
        if let Some(bounds) = self
            .dirty_rect
            .take()
            .and_then(|arr| DirtyBounds::from_array(arr).clamp_to(size))
        {
            return self.upload_partial_texture(bounds);
        }
        // Fallback if `texture_dirty` was set externally without `dirty_rect`.
        self.upload_full_texture(ctx)
    }
}

/// Returns true if `pos` is currently occluded by a UI layer above the whiteboard
/// (Webcam overlay, Twitch chat overlay, Debug window, Video controls, or system modal dialogs).
fn is_pointer_occluded_by_higher_ui(
    state: &AppState,
    ctx: &egui::Context,
    pos: Pos2,
    whiteboard_layer_id: egui::LayerId,
) -> bool {
    if state.ui.show_quit_dialog
        || state.ui.show_stop_stream_dialog
        || state.ui.show_first_run_dialog
        || (state.config_load_error.is_some() && !state.ui.dismissed_config_error)
    {
        return true;
    }

    if state.twitch.overlay_contains(pos) {
        return true;
    }

    if state.webcam.config.enabled
        && (state.webcam.is_dragging
            || state.webcam.resizing_corner.is_some()
            || state
                .webcam
                .last_outer_rect
                .is_some_and(|r| r.contains(pos)))
    {
        return true;
    }

    if let Some(top_layer) = ctx.layer_id_at(pos) {
        if top_layer != whiteboard_layer_id && top_layer.order > whiteboard_layer_id.order {
            return true;
        }
    }

    false
}

struct PointerInput {
    pos: Option<Pos2>,
    primary_pressed: bool,
    primary_down: bool,
    occluded: bool,
}

struct WhiteboardLayout {
    panel_rect: Rect,
    toolbar_rect: Rect,
    canvas_rect: Rect,
}

impl WhiteboardLayout {
    fn canvas_contains(&self, pos: Pos2) -> bool {
        self.canvas_rect.contains(pos) && !self.toolbar_rect.contains(pos)
    }

    fn to_grid_point(&self, pos: Pos2) -> GridPoint {
        GridPoint {
            x: (pos.x - self.panel_rect.min.x).floor() as i32,
            y: (pos.y - self.panel_rect.min.y).floor() as i32,
        }
    }

    fn to_clamped_square_point(&self, pos: Pos2) -> GridPoint {
        let min_y = self.canvas_rect.min.y - self.panel_rect.min.y;
        GridPoint {
            x: (pos.x - self.panel_rect.min.x).floor() as i32,
            y: (pos.y - self.panel_rect.min.y).max(min_y).floor() as i32,
        }
    }
}

#[derive(Clone, Copy)]
enum MineButtonKind {
    Mine,
    Clip,
}

struct MineButtonVisuals {
    text: Color32,
    fill: Color32,
    stroke: Color32,
}

fn handle_undo_redo_shortcuts(wb: &mut WhiteboardState, ctx: &egui::Context) {
    if ctx.wants_keyboard_input() {
        return;
    }
    let undo_pressed = ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Z));
    if undo_pressed && wb.undo() {
        ctx.request_repaint();
    }
    let redo_pressed = ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Y));
    if redo_pressed && wb.redo() {
        ctx.request_repaint();
    }
}

fn make_tool_button(label: &'static str, active: bool) -> egui::Button<'static> {
    let text_color = if active {
        Color32::WHITE
    } else {
        Color32::from_rgb(190, 190, 190)
    };
    let fill = if active {
        Color32::from_rgb(21, 60, 102)
    } else {
        Color32::from_rgb(44, 44, 44)
    };
    let border = if active {
        Color32::from_rgb(66, 133, 244)
    } else {
        Color32::from_rgb(72, 72, 72)
    };
    egui::Button::new(
        egui::RichText::new(label)
            .monospace()
            .size(11.0)
            .strong()
            .color(text_color),
    )
    .fill(fill)
    .stroke(Stroke::new(1.0_f32, border))
    .rounding(Rounding::ZERO)
}

fn draw_tool_buttons(wb: &mut WhiteboardState, ui: &mut egui::Ui) {
    const TOOLS: [(WhiteboardTool, &str, &str); 3] = [
        (WhiteboardTool::Pen, "Pen", "Freehand pixel pen"),
        (
            WhiteboardTool::Square,
            "Square",
            "Drag to draw a solid filled rectangle (no border)",
        ),
        (
            WhiteboardTool::Eraser,
            "Eraser",
            "Erase pixels back to transparent",
        ),
    ];
    for (tool_variant, label, tip) in TOOLS {
        let btn = make_tool_button(label, wb.tool == tool_variant);
        if ui.add(btn).on_hover_text(tip).clicked() {
            wb.tool = tool_variant;
        }
    }
}

fn draw_color_palette(wb: &mut WhiteboardState, ui: &mut egui::Ui, pointer_pos: Option<Pos2>) {
    for palette_color in WhiteboardColor::ALL {
        let is_selected = wb.color == palette_color && wb.tool != WhiteboardTool::Eraser;
        let (swatch_rect, swatch_resp) =
            ui.allocate_exact_size(Vec2::new(18.0, 18.0), Sense::click());
        if swatch_resp.clicked() {
            wb.color = palette_color;
            if wb.tool == WhiteboardTool::Eraser {
                wb.tool = WhiteboardTool::Pen;
            }
        }
        swatch_resp.on_hover_text(palette_color.label());

        let painter = ui.painter();
        painter.rect_filled(swatch_rect, Rounding::ZERO, palette_color.to_color32());
        let border_stroke = if is_selected {
            Stroke::new(2.0_f32, Color32::from_rgb(80, 180, 255))
        } else if swatch_rect.contains(pointer_pos.unwrap_or(Pos2::new(-999.0, -999.0))) {
            Stroke::new(1.5_f32, Color32::WHITE)
        } else {
            Stroke::new(1.0_f32, Color32::from_rgb(90, 90, 90))
        };
        painter.rect_stroke(swatch_rect, Rounding::ZERO, border_stroke);
    }
}

fn draw_brush_size_slider(wb: &mut WhiteboardState, ui: &mut egui::Ui) {
    ui.label(
        egui::RichText::new("Size:")
            .monospace()
            .size(11.0)
            .color(Color32::from_rgb(190, 190, 190)),
    );
    ui.scope(|ui| {
        ui.spacing_mut().slider_width = 80.0;
        ui.add(egui::Slider::new(&mut wb.brush_size, MIN_BRUSH_SIZE..=MAX_BRUSH_SIZE).suffix("px"));
    });
}

fn make_history_button(label: &'static str, enabled: bool) -> egui::Button<'static> {
    let color = if enabled {
        Color32::from_rgb(208, 208, 208)
    } else {
        Color32::from_rgb(100, 100, 100)
    };
    egui::Button::new(
        egui::RichText::new(label)
            .monospace()
            .size(11.0)
            .color(color),
    )
    .rounding(Rounding::ZERO)
}

fn draw_history_and_clear_buttons(wb: &mut WhiteboardState, ui: &mut egui::Ui) {
    let can_undo = !wb.undo_stack.is_empty();
    if ui
        .add_enabled(can_undo, make_history_button("Undo", can_undo))
        .on_hover_text("Undo (Ctrl+Z)")
        .clicked()
    {
        wb.undo();
    }

    let can_redo = !wb.redo_stack.is_empty();
    if ui
        .add_enabled(can_redo, make_history_button("Redo", can_redo))
        .on_hover_text("Redo (Ctrl+Y)")
        .clicked()
    {
        wb.redo();
    }

    let clear_btn = egui::Button::new(
        egui::RichText::new("Clear")
            .monospace()
            .size(11.0)
            .color(Color32::from_rgb(230, 200, 200)),
    )
    .fill(Color32::from_rgb(56, 28, 28))
    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(96, 48, 48)))
    .rounding(Rounding::ZERO);
    if ui
        .add(clear_btn)
        .on_hover_text("Clear all drawings from the whiteboard")
        .clicked()
    {
        wb.clear_canvas();
    }
}

fn mine_button_hovers(info: Option<&(crate::bank::MineStatus, String)>) -> (String, String) {
    match info {
        Some((crate::bank::MineStatus::Available, term)) => (
            format!("Add '{term}' to mining bank (+)"),
            format!("Add '{term}' to mining bank and create 20s Twitch clip (++)"),
        ),
        Some((crate::bank::MineStatus::Pending, _)) => {
            ("Saving…".to_string(), "Saving…".to_string())
        }
        Some((crate::bank::MineStatus::Mined, term)) => (
            format!("'{term}' is already in the mining bank"),
            format!("'{term}' is already in the mining bank"),
        ),
        None => (
            "No OCR dictionary popup is currently open".to_string(),
            "No OCR dictionary popup is currently open".to_string(),
        ),
    }
}

fn mine_button_visuals(
    status: Option<crate::bank::MineStatus>,
    kind: MineButtonKind,
) -> MineButtonVisuals {
    match status {
        Some(crate::bank::MineStatus::Available) => match kind {
            MineButtonKind::Mine => MineButtonVisuals {
                text: Color32::from_rgb(248, 250, 252),
                fill: Color32::from_rgb(14, 116, 144),
                stroke: Color32::from_rgb(56, 189, 248),
            },
            MineButtonKind::Clip => MineButtonVisuals {
                text: Color32::from_rgb(248, 250, 252),
                fill: Color32::from_rgb(107, 33, 168),
                stroke: Color32::from_rgb(168, 85, 247),
            },
        },
        Some(crate::bank::MineStatus::Mined) => MineButtonVisuals {
            text: Color32::from_rgb(94, 234, 212),
            fill: Color32::from_rgb(19, 78, 74),
            stroke: Color32::from_rgb(20, 184, 166),
        },
        _ => MineButtonVisuals {
            text: Color32::from_rgb(100, 100, 100),
            fill: Color32::from_rgb(36, 36, 36),
            stroke: Color32::from_rgb(64, 64, 64),
        },
    }
}

fn make_mine_button(label: &'static str, visuals: MineButtonVisuals) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(label)
            .monospace()
            .size(11.0)
            .strong()
            .color(visuals.text),
    )
    .fill(visuals.fill)
    .stroke(Stroke::new(1.0_f32, visuals.stroke))
    .rounding(Rounding::ZERO)
}

fn draw_mining_buttons(state: &mut AppState, ctx: &egui::Context, ui: &mut egui::Ui) {
    let popup_mine_info = crate::ocr::overlay::top_popup_entry_mine_info(state);
    let status = popup_mine_info.as_ref().map(|(s, _)| *s);
    let can_mine = status == Some(crate::bank::MineStatus::Available);
    let (mine_hover, clip_hover) = mine_button_hovers(popup_mine_info.as_ref());

    let mine_btn = make_mine_button("+", mine_button_visuals(status, MineButtonKind::Mine));
    if ui
        .add_enabled(can_mine, mine_btn)
        .on_hover_text(&mine_hover)
        .on_disabled_hover_text(&mine_hover)
        .clicked()
    {
        crate::ocr::overlay::execute_popup_mine_action(state, ctx, 0, false);
    }

    if state.steam_deck.is_none() {
        let clip_btn = make_mine_button("++", mine_button_visuals(status, MineButtonKind::Clip));
        if ui
            .add_enabled(can_mine, clip_btn)
            .on_hover_text(&clip_hover)
            .on_disabled_hover_text(&clip_hover)
            .clicked()
        {
            crate::ocr::overlay::execute_popup_mine_action(state, ctx, 0, true);
        }
    }
}

fn draw_toolbar(
    state: &mut AppState,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    pointer_pos: Option<Pos2>,
) -> Rect {
    let toolbar_response = egui::Frame::none()
        .fill(Color32::from_rgb(24, 24, 24))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(56, 56, 56)))
        .inner_margin(egui::Margin::symmetric(8.0, 5.0))
        .rounding(Rounding::ZERO)
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                draw_tool_buttons(&mut state.whiteboard, ui);
                ui.separator();
                draw_color_palette(&mut state.whiteboard, ui, pointer_pos);
                ui.separator();
                draw_brush_size_slider(&mut state.whiteboard, ui);
                ui.separator();
                draw_history_and_clear_buttons(&mut state.whiteboard, ui);
                ui.separator();
                draw_mining_buttons(state, ctx, ui);
            });
        });

    let rect = toolbar_response.response.rect;
    state.whiteboard.last_toolbar_height = rect.height();
    rect
}

fn collect_stroke_samples(ctx: &egui::Context, fallback: Option<Pos2>) -> Vec<Pos2> {
    let mut samples: Vec<Pos2> = ctx.input(|i| {
        i.events
            .iter()
            .filter_map(|ev| match ev {
                egui::Event::PointerMoved(p) => Some(*p),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    ..
                } => Some(*pos),
                _ => None,
            })
            .collect()
    });
    if samples.is_empty() {
        if let Some(pos) = fallback {
            samples.push(pos);
        }
    }
    samples
}

fn handle_freehand_input(
    wb: &mut WhiteboardState,
    ctx: &egui::Context,
    layout: &WhiteboardLayout,
    pointer: &PointerInput,
) {
    wb.square_start = None;
    wb.square_current = None;

    let can_start = pointer.primary_pressed
        && wb.open
        && !pointer.occluded
        && pointer.pos.is_some_and(|p| layout.canvas_contains(p));
    if can_start {
        wb.save_undo_snapshot();
        wb.is_drawing = true;
        wb.last_draw_pos = None;
    }

    if !wb.is_drawing {
        return;
    }
    if pointer.primary_down && !pointer.occluded {
        for pos in collect_stroke_samples(ctx, pointer.pos) {
            wb.apply_pointer_sample(layout.to_grid_point(pos));
        }
    } else {
        wb.is_drawing = false;
        wb.last_draw_pos = None;
        wb.seal_active_patch();
    }
}

fn handle_square_input(
    wb: &mut WhiteboardState,
    layout: &WhiteboardLayout,
    pointer: &PointerInput,
) {
    wb.is_drawing = false;
    wb.last_draw_pos = None;
    wb.seal_active_patch();

    let start_pos = pointer.pos.filter(|&p| {
        pointer.primary_pressed && wb.open && !pointer.occluded && layout.canvas_contains(p)
    });
    if let Some(pos) = start_pos {
        let pt = layout.to_grid_point(pos);
        wb.square_start = Some((pt.x, pt.y));
        wb.square_current = Some((pt.x, pt.y));
    }

    if wb.square_start.is_none() {
        return;
    }
    if pointer.primary_down && !pointer.occluded {
        if let Some(pos) = pointer.pos {
            let pt = layout.to_clamped_square_point(pos);
            wb.square_current = Some((pt.x, pt.y));
        }
    } else if let (Some(start), Some(end)) = (wb.square_start.take(), wb.square_current.take()) {
        wb.save_undo_snapshot();
        wb.fill_rect(GridPoint::from(start), GridPoint::from(end));
        wb.seal_active_patch();
    }
}

fn handle_canvas_input(
    wb: &mut WhiteboardState,
    ctx: &egui::Context,
    layout: &WhiteboardLayout,
    pointer: &PointerInput,
) {
    match wb.tool {
        WhiteboardTool::Pen | WhiteboardTool::Eraser => {
            handle_freehand_input(wb, ctx, layout, pointer);
        }
        WhiteboardTool::Square => handle_square_input(wb, layout, pointer),
    }
}

fn paint_canvas_texture(wb: &WhiteboardState, painter: &egui::Painter, layout: &WhiteboardLayout) {
    let Some(tex) = &wb.texture else {
        return;
    };
    let (cw, ch) = wb.canvas_size;
    if cw == 0 || ch == 0 || !layout.canvas_rect.is_positive() {
        return;
    }
    let y0 = (layout.canvas_rect.min.y - layout.panel_rect.min.y).max(0.0);
    let y1 = (layout.canvas_rect.max.y - layout.panel_rect.min.y).max(y0);
    let uv = Rect::from_min_max(
        Pos2::new(0.0, y0 / ch as f32),
        Pos2::new(layout.canvas_rect.width() / cw as f32, y1 / ch as f32),
    );
    painter.with_clip_rect(layout.canvas_rect).image(
        tex.id(),
        layout.canvas_rect,
        uv,
        Color32::WHITE,
    );
}

fn paint_square_preview(wb: &WhiteboardState, painter: &egui::Painter, layout: &WhiteboardLayout) {
    let (Some(start), Some(curr)) = (wb.square_start, wb.square_current) else {
        return;
    };
    let x_min = layout.panel_rect.min.x + start.0.min(curr.0) as f32;
    let x_max = layout.panel_rect.min.x + (start.0.max(curr.0) + 1) as f32;
    let y_min = layout.panel_rect.min.y + start.1.min(curr.1) as f32;
    let y_max = layout.panel_rect.min.y + (start.1.max(curr.1) + 1) as f32;
    let preview_rect = Rect::from_min_max(Pos2::new(x_min, y_min), Pos2::new(x_max, y_max));
    painter.with_clip_rect(layout.canvas_rect).rect_filled(
        preview_rect,
        Rounding::ZERO,
        wb.color.to_color32(),
    );
}

fn paint_brush_cursor_preview(
    wb: &WhiteboardState,
    painter: &egui::Painter,
    layout: &WhiteboardLayout,
    pointer: &PointerInput,
) {
    if !wb.open || pointer.occluded || wb.tool == WhiteboardTool::Square {
        return;
    }
    let Some(pos) = pointer.pos.filter(|&p| layout.canvas_contains(p)) else {
        return;
    };
    let radius = (wb.brush_size as f32 * 0.5).max(1.0);
    painter.with_clip_rect(layout.canvas_rect).circle_stroke(
        pos,
        radius,
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(200, 200, 200, 180)),
    );
}

fn resolve_whiteboard_layout(
    state: &mut AppState,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    pointer_pos: Option<Pos2>,
) -> WhiteboardLayout {
    let panel_rect = ui.clip_rect();
    // Top toolbar (hidden on the single frame when a mining screenshot is captured)
    let toolbar_rect = if state.bank.has_pending() {
        Rect::from_min_size(
            panel_rect.min,
            Vec2::new(panel_rect.width(), state.whiteboard.last_toolbar_height),
        )
    } else {
        draw_toolbar(state, ctx, ui, pointer_pos)
    };
    let canvas_rect = Rect::from_min_max(
        Pos2::new(panel_rect.min.x, toolbar_rect.max.y),
        panel_rect.max,
    );
    WhiteboardLayout {
        panel_rect,
        toolbar_rect,
        canvas_rect,
    }
}

fn draw_whiteboard_area(
    state: &mut AppState,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    pointer: &PointerInput,
) {
    let is_mining_capture = state.bank.has_pending();
    let layout = resolve_whiteboard_layout(state, ctx, ui, pointer.pos);

    // Reserve interaction over the canvas on Order::PanelResizeLine so clicks/double-clicks
    // do not pass through to CentralPanel (Order::Background) underneath.
    if !pointer.occluded && layout.canvas_rect.is_positive() {
        ui.interact(
            layout.canvas_rect,
            ui.id().with("whiteboard_canvas_surface"),
            Sense::click_and_drag(),
        );
    }

    handle_canvas_input(&mut state.whiteboard, ctx, &layout, pointer);
    let _ = state.whiteboard.sync_texture(ctx);

    let painter = ui.painter().with_clip_rect(layout.panel_rect);
    paint_canvas_texture(&state.whiteboard, &painter, &layout);
    paint_square_preview(&state.whiteboard, &painter, &layout);
    if !is_mining_capture {
        paint_brush_cursor_preview(&state.whiteboard, &painter, &layout, pointer);
    }
}

/// Renders the full-screen transparent whiteboard overlay onto `egui::Order::PanelResizeLine`.
pub fn draw_whiteboard(state: &mut AppState, ctx: &egui::Context, screen_rect: Rect) {
    if !state.whiteboard.open || screen_rect.width() <= 1.0 || screen_rect.height() <= 1.0 {
        return;
    }
    handle_undo_redo_shortcuts(&mut state.whiteboard, ctx);

    // Ensure backing pixel buffer covers the full screen dimensions.
    state.whiteboard.ensure_canvas_size(CanvasSize {
        width: (screen_rect.width().ceil() as u32).max(1),
        height: (screen_rect.height().ceil() as u32).max(1),
    });

    let layer_id = egui::LayerId::new(
        egui::Order::PanelResizeLine,
        egui::Id::new("whiteboard_overlay"),
    );
    let pointer_pos = ctx.input(|i| i.pointer.latest_pos());
    let pointer = PointerInput {
        pos: pointer_pos,
        primary_pressed: ctx.input(|i| i.pointer.primary_pressed()),
        primary_down: ctx.input(|i| i.pointer.primary_down()),
        occluded: pointer_pos
            .is_some_and(|p| is_pointer_occluded_by_higher_ui(state, ctx, p, layer_id)),
    };

    egui::Area::new(layer_id.id)
        .order(layer_id.order)
        .fixed_pos(screen_rect.min)
        .constrain(false)
        .movable(false)
        .show(ctx, |ui| {
            ui.set_clip_rect(screen_rect);
            ui.set_min_size(screen_rect.size());
            ui.set_max_size(screen_rect.size());
            draw_whiteboard_area(state, ctx, ui, &pointer);
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_whiteboard_defaults_and_toggle() {
        let mut wb = WhiteboardState::default();
        assert!(!wb.open);
        assert!(!wb.is_visible());
        assert_eq!(wb.tool, WhiteboardTool::Pen);
        assert_eq!(wb.color, WhiteboardColor::Black);
        assert_eq!(wb.brush_size, DEFAULT_BRUSH_SIZE);
        assert!(wb.undo_stack.is_empty());
        assert!(wb.redo_stack.is_empty());

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0));
        assert!(!wb.contains_pointer(Some(Pos2::new(500.0, 400.0)), screen));

        wb.toggle();
        assert!(wb.open);
        assert!(wb.is_visible());
        assert!(wb.contains_pointer(Some(Pos2::new(500.0, 400.0)), screen));

        wb.toggle();
        assert!(!wb.open);
        assert!(!wb.is_visible());
    }

    #[test]
    fn test_unaliased_drawing_erasing_and_square_fill() {
        let mut wb = WhiteboardState::default();
        wb.ensure_canvas_size(CanvasSize {
            width: 100,
            height: 100,
        });
        wb.brush_size = 5;

        // 1. Draw with Red pen
        wb.tool = WhiteboardTool::Pen;
        wb.color = WhiteboardColor::Red;
        wb.draw_stroke_line(GridPoint { x: 10, y: 10 }, GridPoint { x: 20, y: 10 });

        let mut painted_count = 0;
        for px in wb.canvas_rgba.as_chunks::<4>().0 {
            if px[3] != 0 {
                assert_eq!(*px, WhiteboardColor::Red.to_rgba());
                painted_count += 1;
            } else {
                assert_eq!(*px, [0, 0, 0, 0]);
            }
        }
        assert!(painted_count > 0);

        // 2. Draw filled Square (no border) with Yellow
        wb.clear_canvas();
        wb.tool = WhiteboardTool::Square;
        wb.color = WhiteboardColor::Yellow;
        wb.fill_rect(GridPoint { x: 30, y: 40 }, GridPoint { x: 35, y: 44 }); // 6x5 = 30 pixels

        let mut yellow_count = 0;
        for y in 0..100 {
            for x in 0..100 {
                let idx = ((y * 100 + x) * 4) as usize;
                let px = &wb.canvas_rgba[idx..idx + 4];
                if (30..=35).contains(&x) && (40..=44).contains(&y) {
                    assert_eq!(px, &WhiteboardColor::Yellow.to_rgba());
                    yellow_count += 1;
                } else {
                    assert_eq!(px, &[0, 0, 0, 0]);
                }
            }
        }
        assert_eq!(yellow_count, 30);

        // 3. Erase inside the square -> resets pixels back to transparent [0, 0, 0, 0]
        wb.tool = WhiteboardTool::Eraser;
        wb.brush_size = 1;
        wb.stamp_brush(GridPoint { x: 32, y: 42 });
        let erased_idx = ((42 * 100 + 32) * 4) as usize;
        assert_eq!(&wb.canvas_rgba[erased_idx..erased_idx + 4], &[0, 0, 0, 0]);
    }

    #[test]
    fn test_undo_and_redo_buffer() {
        let mut wb = WhiteboardState::default();
        wb.ensure_canvas_size(CanvasSize {
            width: 32,
            height: 32,
        });
        wb.brush_size = 1;
        wb.tool = WhiteboardTool::Pen;

        // Operation 1: Paint pixel (5, 5) Green
        wb.save_undo_snapshot();
        wb.color = WhiteboardColor::Green;
        wb.stamp_brush(GridPoint { x: 5, y: 5 });
        let idx1 = ((5 * 32 + 5) * 4) as usize;
        assert_eq!(
            &wb.canvas_rgba[idx1..idx1 + 4],
            &WhiteboardColor::Green.to_rgba()
        );

        // Operation 2: Fill square (10, 10)..=(12, 12) Blue
        wb.save_undo_snapshot();
        wb.color = WhiteboardColor::Blue;
        wb.fill_rect(GridPoint { x: 10, y: 10 }, GridPoint { x: 12, y: 12 });
        let idx2 = ((11 * 32 + 11) * 4) as usize;
        assert_eq!(
            &wb.canvas_rgba[idx2..idx2 + 4],
            &WhiteboardColor::Blue.to_rgba()
        );

        // Ctrl+Z (undo #1) -> removes Blue square, keeps Green pixel
        assert!(wb.undo());
        assert_eq!(&wb.canvas_rgba[idx2..idx2 + 4], &[0, 0, 0, 0]);
        assert_eq!(
            &wb.canvas_rgba[idx1..idx1 + 4],
            &WhiteboardColor::Green.to_rgba()
        );

        // Ctrl+Z (undo #2) -> removes Green pixel, canvas is completely empty
        assert!(wb.undo());
        assert_eq!(&wb.canvas_rgba[idx1..idx1 + 4], &[0, 0, 0, 0]);
        assert!(!wb.undo()); // nothing left to undo

        // Ctrl+R (redo #1) -> restores Green pixel
        assert!(wb.redo());
        assert_eq!(
            &wb.canvas_rgba[idx1..idx1 + 4],
            &WhiteboardColor::Green.to_rgba()
        );
        assert_eq!(&wb.canvas_rgba[idx2..idx2 + 4], &[0, 0, 0, 0]);

        // Ctrl+R (redo #2) -> restores Blue square
        assert!(wb.redo());
        assert_eq!(
            &wb.canvas_rgba[idx2..idx2 + 4],
            &WhiteboardColor::Blue.to_rgba()
        );
        assert!(!wb.redo()); // nothing left to redo
    }

    #[test]
    fn test_canvas_resize_preserves_existing_drawing_and_undo_stack() {
        let mut wb = WhiteboardState::default();
        wb.ensure_canvas_size(CanvasSize {
            width: 64,
            height: 64,
        });
        wb.brush_size = 1;
        wb.tool = WhiteboardTool::Pen;
        wb.color = WhiteboardColor::Green;
        wb.save_undo_snapshot();
        wb.stamp_brush(GridPoint { x: 12, y: 34 });

        // Transient 0x0 resize frames must be ignored without wiping pixels or history
        wb.ensure_canvas_size(CanvasSize {
            width: 0,
            height: 0,
        });
        assert_eq!(wb.canvas_size, (64, 64));

        // Expand canvas to 128x128
        wb.ensure_canvas_size(CanvasSize {
            width: 128,
            height: 128,
        });
        assert_eq!(wb.canvas_size, (128, 128));
        assert!(wb.texture_full_upload_needed);
        let idx = ((34 * 128 + 12) * 4) as usize;
        assert_eq!(
            &wb.canvas_rgba[idx..idx + 4],
            &WhiteboardColor::Green.to_rgba()
        );
        assert_eq!(wb.undo_stack.len(), 1);
        assert_eq!(
            (
                wb.undo_stack[0].x,
                wb.undo_stack[0].y,
                wb.undo_stack[0].w,
                wb.undo_stack[0].h,
            ),
            (12, 34, 1, 1)
        );
        assert!(wb.undo());
        assert_eq!(&wb.canvas_rgba[idx..idx + 4], &[0, 0, 0, 0]);
        assert!(wb.redo());
        assert_eq!(
            &wb.canvas_rgba[idx..idx + 4],
            &WhiteboardColor::Green.to_rgba()
        );
    }

    #[test]
    fn test_whiteboard_dirty_rect_and_patch_undo_redo_roundtrip() {
        let ctx = egui::Context::default();
        let mut wb = WhiteboardState::default();

        // 0-sized transient frame before first allocation must not allocate a 1x1 buffer
        wb.ensure_canvas_size(CanvasSize {
            width: 0,
            height: 0,
        });
        assert_eq!(wb.canvas_size, (0, 0));
        assert!(wb.canvas_rgba.is_empty());

        wb.ensure_canvas_size(CanvasSize {
            width: 120,
            height: 90,
        });
        let full_bytes = 120 * 90 * 4;
        let state_0 = wb.canvas_rgba.clone();

        // Initial texture sync uploads the full canvas; an immediate second sync is a no-op.
        assert_eq!(
            wb.sync_texture(&ctx),
            WhiteboardTextureUpload::Full {
                width: 120,
                height: 90
            }
        );
        assert_eq!(wb.sync_texture(&ctx), WhiteboardTextureUpload::None);

        // 1. Pen multi-segment stroke
        wb.tool = WhiteboardTool::Pen;
        wb.color = WhiteboardColor::Red;
        wb.brush_size = 5;
        wb.save_undo_snapshot();
        wb.apply_pointer_sample(GridPoint { x: 20, y: 25 });
        wb.apply_pointer_sample(GridPoint { x: 45, y: 35 });
        wb.apply_pointer_sample(GridPoint { x: 50, y: 20 });
        wb.last_draw_pos = None;
        wb.seal_active_patch();
        let state_1_pen = wb.canvas_rgba.clone();
        assert_ne!(state_1_pen, state_0);
        assert_eq!(wb.undo_stack.len(), 1);
        assert!(wb.undo_stack[0].before_rgba.len() < full_bytes / 4);
        assert_eq!(
            wb.sync_texture(&ctx),
            WhiteboardTextureUpload::Partial {
                x: 18,
                y: 18,
                width: 35,
                height: 20,
            }
        );

        // 2. Filled Square overlapping part of the Pen stroke
        wb.tool = WhiteboardTool::Square;
        wb.color = WhiteboardColor::Blue;
        wb.save_undo_snapshot();
        wb.fill_rect(GridPoint { x: 30, y: 22 }, GridPoint { x: 60, y: 48 });
        wb.seal_active_patch();
        let state_2_square = wb.canvas_rgba.clone();
        assert_ne!(state_2_square, state_1_pen);
        assert_eq!(
            wb.sync_texture(&ctx),
            WhiteboardTextureUpload::Partial {
                x: 30,
                y: 22,
                width: 31,
                height: 27,
            }
        );

        // 3. Eraser stroke cutting across both the Pen stroke and Square
        wb.tool = WhiteboardTool::Eraser;
        wb.brush_size = 4;
        wb.save_undo_snapshot();
        wb.draw_stroke_line(GridPoint { x: 18, y: 26 }, GridPoint { x: 62, y: 40 });
        wb.seal_active_patch();
        let state_3_eraser = wb.canvas_rgba.clone();
        assert_ne!(state_3_eraser, state_2_square);
        assert!(matches!(
            wb.sync_texture(&ctx),
            WhiteboardTextureUpload::Partial { .. }
        ));

        // 4. Clear canvas -> captures only tight non-zero bounding box, zeroes canvas
        wb.clear_canvas();
        let state_4_clear = wb.canvas_rgba.clone();
        assert_eq!(state_4_clear, state_0);
        assert_eq!(wb.undo_stack.len(), 4);
        assert!(wb.undo_stack[3].before_rgba.len() < full_bytes / 2);
        assert!(matches!(
            wb.sync_texture(&ctx),
            WhiteboardTextureUpload::Partial { .. }
        ));

        // Undo all 4 operations in reverse and assert exact pixel-for-pixel equivalence
        assert!(wb.undo());
        assert_eq!(wb.canvas_rgba, state_3_eraser);
        assert!(matches!(
            wb.sync_texture(&ctx),
            WhiteboardTextureUpload::Partial { .. }
        ));

        assert!(wb.undo());
        assert_eq!(wb.canvas_rgba, state_2_square);
        assert!(matches!(
            wb.sync_texture(&ctx),
            WhiteboardTextureUpload::Partial { .. }
        ));

        assert!(wb.undo());
        assert_eq!(wb.canvas_rgba, state_1_pen);
        assert!(matches!(
            wb.sync_texture(&ctx),
            WhiteboardTextureUpload::Partial { .. }
        ));

        assert!(wb.undo());
        assert_eq!(wb.canvas_rgba, state_0);
        assert!(matches!(
            wb.sync_texture(&ctx),
            WhiteboardTextureUpload::Partial { .. }
        ));
        assert!(!wb.undo());

        // Redo all 4 operations forward and assert exact pixel-for-pixel equivalence
        assert!(wb.redo());
        assert_eq!(wb.canvas_rgba, state_1_pen);
        assert!(matches!(
            wb.sync_texture(&ctx),
            WhiteboardTextureUpload::Partial { .. }
        ));

        assert!(wb.redo());
        assert_eq!(wb.canvas_rgba, state_2_square);
        assert!(matches!(
            wb.sync_texture(&ctx),
            WhiteboardTextureUpload::Partial { .. }
        ));

        assert!(wb.redo());
        assert_eq!(wb.canvas_rgba, state_3_eraser);
        assert!(matches!(
            wb.sync_texture(&ctx),
            WhiteboardTextureUpload::Partial { .. }
        ));

        assert!(wb.redo());
        assert_eq!(wb.canvas_rgba, state_4_clear);
        assert!(matches!(
            wb.sync_texture(&ctx),
            WhiteboardTextureUpload::Partial { .. }
        ));
        assert!(!wb.redo());

        // Verify MAX_UNDO_STEPS VecDeque eviction bound
        wb.tool = WhiteboardTool::Pen;
        wb.color = WhiteboardColor::Yellow;
        wb.brush_size = 1;
        for x in 0..(MAX_UNDO_STEPS + 8) as i32 {
            wb.save_undo_snapshot();
            wb.stamp_brush(GridPoint { x, y: 10 });
            wb.seal_active_patch();
        }
        assert_eq!(wb.undo_stack.len(), MAX_UNDO_STEPS);
    }

    #[test]
    fn test_draw_whiteboard_renders_and_draws_on_panel_resize_line() {
        let mut state = AppState::default();
        state.whiteboard.open = true;
        state.whiteboard.color = WhiteboardColor::Blue;
        state.whiteboard.brush_size = 3;

        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 600.0));

        let mut raw_input = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let draw_pos = Pos2::new(120.0, 200.0);
        raw_input.events.push(egui::Event::PointerMoved(draw_pos));
        raw_input.events.push(egui::Event::PointerButton {
            pos: draw_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });

        let _ = ctx.run(raw_input, |ctx| {
            draw_whiteboard(&mut state, ctx, screen);
        });

        assert!(state.whiteboard.is_drawing);
        assert_eq!(state.whiteboard.undo_stack.len(), 1);
        let idx = ((200 * 1000 + 120) * 4) as usize;
        assert_eq!(
            &state.whiteboard.canvas_rgba[idx..idx + 4],
            &WhiteboardColor::Blue.to_rgba()
        );
    }

    #[test]
    fn test_whiteboard_toolbar_mines_top_popup_entry() {
        let mut state = AppState::default();
        state.whiteboard.open = true;

        // When no popup is open, top_popup_entry_mine_info returns None
        assert!(crate::ocr::overlay::top_popup_entry_mine_info(&state).is_none());

        let now = std::time::Instant::now();
        let entry1 = crate::dict::models::TermEntry {
            term: "魔法".to_string(),
            reading: "まほう".to_string(),
            definition_tags: None,
            rules: String::new(),
            score: 100.0,
            glossary: Vec::new(),
            sequence: 1,
            term_tags: None,
            inflection_reasons: Vec::new(),
            frequency: None,
            pitches: Vec::new(),
            custom_name_id: None,
            custom_tag: None,
        };
        let entry2 = crate::dict::models::TermEntry {
            term: "魔".to_string(),
            reading: "ま".to_string(),
            ..entry1.clone()
        };

        state.dict.popup = Some(crate::dict::models::DictPopupState {
            matched_term: "魔法".to_string(),
            source_text: "これは魔法の力だ。".to_string(),
            char_range: (3, 5),
            word_rect: Rect::from_min_size(Pos2::new(100.0, 100.0), Vec2::new(40.0, 20.0)),
            extra_word_rects: Vec::new(),
            box_rect: Rect::from_min_size(Pos2::new(80.0, 90.0), Vec2::new(200.0, 40.0)),
            entries: vec![entry1, entry2],
            last_hover_time: now,
            last_word_hover_time: now,
            popup_rect: None,
            is_popup_hovered: false,
            child: None,
        });

        let info = crate::ocr::overlay::top_popup_entry_mine_info(&state);
        assert_eq!(
            info,
            Some((crate::bank::MineStatus::Available, "魔法".to_string()))
        );

        let ctx = egui::Context::default();
        assert!(crate::ocr::overlay::execute_popup_mine_action(
            &mut state, &ctx, 0, false
        ));
        assert!(state.bank.has_pending());
        assert_eq!(
            crate::ocr::overlay::top_popup_entry_mine_info(&state),
            Some((crate::bank::MineStatus::Pending, "魔法".to_string()))
        );
        // Popup stays open in state
        assert!(state.dict.popup.is_some());
    }
}
