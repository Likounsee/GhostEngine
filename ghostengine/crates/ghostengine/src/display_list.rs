//! Ordered CPU display lists.
//!
//! Applications record drawing commands first, then replay them into a
//! framebuffer. Each command captures the active clip rectangle, so later
//! clip-stack changes cannot affect commands that were already recorded.

use crate::clip_mask::{ClipFillRule, ClipMask};
use crate::path::{
    fill_flattened_path_even_odd_aa_clipped, fill_flattened_path_even_odd_clipped,
    fill_flattened_path_non_zero_aa_clipped, fill_flattened_path_non_zero_clipped, FlattenedPath,
    Path, PathError,
};
use crate::rasterizer::{
    draw_line, draw_line_aa_clipped, fill_rects_clipped,
    fill_transformed_rect_conic_gradient_clipped, fill_transformed_rect_linear_gradient_clipped,
    fill_transformed_rect_radial_gradient_clipped, Gradient,
};
use crate::shaping::{ShapedText, ShapingError};
#[cfg(feature = "gpu-wgpu")]
use crate::stroke::StrokeCap;
use crate::stroke::{
    stroke_prepared_path_aa_clipped_with_scratch, stroke_prepared_path_clipped_with_scratch,
    StrokeError, StrokeScratch, StrokeStyle,
};
use crate::text::{
    draw_text_box_transformed_clipped, draw_text_shaped_transformed_clipped,
    prepare_bidi_shaped_text_box, prepare_shaped_text_box, FontFace, FontFamily, TextLayoutOptions,
};
use crate::texture::{
    draw_texture_clipped_with_scratch, draw_texture_nine_slice_clipped_with_scratch,
    draw_texture_region_clipped_with_scratch, draw_texture_transformed_clipped, NineSliceMargins,
    Texture, TextureDrawScratch, TextureFilter,
};
use crate::{Color, Framebuffer, Point, Rect, Transform2D};
use std::sync::Arc;

#[cfg(feature = "gpu-wgpu")]
fn gpu_rectangular_path_clip(
    path: &Path,
    transform: Transform2D,
    tolerance: f32,
    width: u32,
    height: u32,
) -> Option<Rect> {
    if !transform.is_finite() || !tolerance.is_finite() || tolerance <= 0.0 {
        return None;
    }
    let flattened = path.try_flatten(tolerance).ok()?;
    if flattened.subpaths.len() != 1 {
        return None;
    }
    let contour = &flattened.subpaths[0];
    if !contour.closed || contour.points.len() != 4 {
        return None;
    }
    let snap_near_integer = |value: f32| {
        let nearest = value.round();
        if (value - nearest).abs() <= 0.0001 {
            nearest
        } else {
            value
        }
    };
    let points = contour
        .points
        .iter()
        .copied()
        .map(|point| {
            let transformed = transform.transform_point(point);
            crate::Vector::new(
                snap_near_integer(transformed.x),
                snap_near_integer(transformed.y),
            )
        })
        .collect::<Vec<_>>();
    if points
        .iter()
        .any(|point| !point.x.is_finite() || !point.y.is_finite())
    {
        return None;
    }
    for index in 0..4 {
        let a = points[index];
        let b = points[(index + 1) % 4];
        if !((a.y == b.y && a.x != b.x) || (a.x == b.x && a.y != b.y)) {
            return None;
        }
    }
    let left = points
        .iter()
        .map(|point| point.x)
        .fold(f32::INFINITY, f32::min);
    let right = points
        .iter()
        .map(|point| point.x)
        .fold(f32::NEG_INFINITY, f32::max);
    let top = points
        .iter()
        .map(|point| point.y)
        .fold(f32::INFINITY, f32::min);
    let bottom = points
        .iter()
        .map(|point| point.y)
        .fold(f32::NEG_INFINITY, f32::max);
    if [left, right, top, bottom]
        .iter()
        .any(|value| value.fract() != 0.0)
        || left >= right
        || top >= bottom
    {
        return None;
    }
    let x0 = left.max(0.0).min(width as f32) as u32;
    let x1 = right.max(0.0).min(width as f32) as u32;
    let y0 = top.max(0.0).min(height as f32) as u32;
    let y1 = bottom.max(0.0).min(height as f32) as u32;
    let mut corner_mask = 0_u8;
    for point in &points {
        let x_corner = if point.x == left {
            0
        } else if point.x == right {
            1
        } else {
            return None;
        };
        let y_corner = if point.y == top {
            0
        } else if point.y == bottom {
            1
        } else {
            return None;
        };
        let bit = 1_u8 << (x_corner + 2 * y_corner);
        if corner_mask & bit != 0 {
            return None;
        }
        corner_mask |= bit;
    }
    if corner_mask != 0b1111 {
        return None;
    }
    Some(Rect::new(
        x0,
        y0,
        x1.saturating_sub(x0),
        y1.saturating_sub(y0),
    ))
}
#[derive(Clone)]
struct SharedFont(Arc<FontFace>);

impl std::fmt::Debug for SharedFont {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SharedFont(..)")
    }
}

impl PartialEq for SharedFont {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathFillRule {
    EvenOdd,
    NonZero,
    EvenOddAntialiased,
    NonZeroAntialiased,
}

#[derive(Debug, Clone, PartialEq)]
enum Command {
    Clear(Color),
    FillRects {
        rectangles: Vec<Rect>,
        color: Color,
        clip: Rect,
    },
    PushClipPath {
        path: Path,
        transform: Transform2D,
        tolerance: f32,
        fill_rule: ClipFillRule,
    },
    PopClipPath,
    StrokeRect {
        geometry: FlattenedPath,
        color: Color,
        clip: Rect,
    },
    Line {
        start: Point,
        end: Point,
        color: Color,
        antialias: bool,
        clip: Rect,
    },
    FillPath {
        geometry: FlattenedPath,
        color: Color,
        fill_rule: PathFillRule,
        clip: Rect,
    },
    StrokePath {
        geometry: FlattenedPath,
        style: StrokeStyle,
        color: Color,
        antialias: bool,
        clip: Rect,
    },
    DrawText {
        font: SharedFont,
        text: String,
        baseline: Point,
        transform: Transform2D,
        pixel_size: f32,
        color: Color,
        options: TextLayoutOptions,
        clip: Rect,
    },
    DrawShapedText {
        font: SharedFont,
        shaped: ShapedText,
        baseline: Point,
        transform: Transform2D,
        pixel_size: f32,
        color: Color,
        clip: Rect,
    },
    DrawTexture {
        texture: Arc<Texture>,
        destination: Rect,
        transform: Transform2D,
        filter: TextureFilter,
        clip: Rect,
    },
    DrawTextureRegion {
        texture: Arc<Texture>,
        source: Rect,
        destination: Rect,
        filter: TextureFilter,
        clip: Rect,
    },
    DrawNineSliceTexture {
        texture: Arc<Texture>,
        source: Rect,
        destination: Rect,
        margins: NineSliceMargins,
        filter: TextureFilter,
        clip: Rect,
    },
    LinearGradient {
        rect: Rect,
        start: crate::Vector,
        end: crate::Vector,
        transform: Transform2D,
        gradient: Gradient,
        clip: Rect,
    },
    RadialGradient {
        rect: Rect,
        center: crate::Vector,
        radius: f32,
        transform: Transform2D,
        gradient: Gradient,
        clip: Rect,
    },
    ConicGradient {
        rect: Rect,
        center: crate::Vector,
        start_angle: f32,
        transform: Transform2D,
        gradient: Gradient,
        clip: Rect,
    },
}

impl Command {
    fn clip(&self) -> Option<Rect> {
        match self {
            Self::Clear(_) | Self::PushClipPath { .. } | Self::PopClipPath => None,
            Self::FillRects { clip, .. }
            | Self::StrokeRect { clip, .. }
            | Self::Line { clip, .. }
            | Self::FillPath { clip, .. }
            | Self::StrokePath { clip, .. }
            | Self::DrawText { clip, .. }
            | Self::DrawShapedText { clip, .. }
            | Self::DrawTexture { clip, .. }
            | Self::DrawTextureRegion { clip, .. }
            | Self::DrawNineSliceTexture { clip, .. }
            | Self::LinearGradient { clip, .. }
            | Self::RadialGradient { clip, .. }
            | Self::ConicGradient { clip, .. } => Some(*clip),
        }
    }
}

/// Errors returned by fallible display-list capacity operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayListError {
    /// The requested command capacity cannot be represented or allocated.
    AllocationFailed,
    /// A transform contains non-finite values or composes to a non-finite matrix.
    InvalidTransform,
    /// A path clip has an invalid transform or flattening tolerance.
    InvalidClipPath,
}

impl std::fmt::Display for DisplayListError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AllocationFailed => {
                formatter.write_str("could not reserve display-list command storage")
            }
            Self::InvalidTransform => {
                formatter.write_str("display-list transform must contain finite values")
            }
            Self::InvalidClipPath => {
                formatter.write_str("clip path requires a finite transform and positive tolerance")
            }
        }
    }
}

impl std::error::Error for DisplayListError {}

/// Summary of commands executed by one display-list replay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RenderStats {
    pub commands_submitted: usize,
    pub commands_executed: usize,
    pub commands_skipped: usize,
}

/// Reusable replay context for applications that render display lists every frame.
///
/// The context retains texture-sampling workspace between calls. Keep one
/// instance alongside an application's render loop and use it to replay
/// successive display lists without rebuilding those temporary allocations.
#[derive(Debug, Default)]
pub struct DisplayListRenderer {
    texture_scratch: TextureDrawScratch,
    stroke_scratch: StrokeScratch,
}

impl DisplayListRenderer {
    /// Creates a replay context with empty reusable workspace.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns logical bytes held by reusable texture-sampling buffers.
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.texture_scratch
            .allocated_bytes()
            .saturating_add(self.stroke_scratch.allocated_bytes())
    }

    /// Drops retained texture-sampling allocations.
    pub fn release(&mut self) {
        self.texture_scratch.release();
        self.stroke_scratch.release();
    }

    /// Releases retained sampling allocations when they exceed a budget.
    pub fn trim_to_budget(&mut self, budget_bytes: usize) -> usize {
        let texture_released = self.texture_scratch.trim_to_budget(budget_bytes);
        let remaining_budget = budget_bytes.saturating_sub(self.texture_scratch.allocated_bytes());
        let stroke_released = self.stroke_scratch.trim_to_budget(remaining_budget);
        texture_released.saturating_add(stroke_released)
    }

    /// Replays a display list into a framebuffer, retaining temporary storage.
    pub fn replay(&mut self, list: &DisplayList, target: &mut Framebuffer) -> RenderStats {
        let _profile_scope = crate::profile_scope!("display_list::renderer_replay");
        list.replay_with_workspaces(target, &mut self.texture_scratch, &mut self.stroke_scratch)
    }
}

/// A reusable, ordered list of CPU drawing operations.
///
/// The list owns no framebuffer or platform resources. Recording and replay
/// are separate, which makes command generation testable without opening a
/// window and allows applications to rebuild only the lists that changed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DisplayList {
    commands: Vec<Command>,
    clips: Vec<Rect>,
    transforms: Vec<Transform2D>,
    path_clip_depth: usize,
}

impl DisplayList {
    /// Creates an empty list with no explicit clip restriction.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            commands: Vec::new(),
            clips: Vec::new(),
            transforms: Vec::new(),
            path_clip_depth: 0,
        }
    }

    /// Creates an empty display list with room for at least the requested
    /// number of drawing commands, reporting capacity/allocation failures.
    pub fn try_with_capacity(command_capacity: usize) -> Result<Self, DisplayListError> {
        let mut commands = Vec::new();
        commands
            .try_reserve_exact(command_capacity)
            .map_err(|_| DisplayListError::AllocationFailed)?;
        Ok(Self {
            commands,
            clips: Vec::new(),
            transforms: Vec::new(),
            path_clip_depth: 0,
        })
    }

    /// Creates an empty display list with room for at least the requested
    /// number of drawing commands.
    #[must_use]
    pub fn with_capacity(command_capacity: usize) -> Self {
        Self {
            commands: Vec::with_capacity(command_capacity),
            clips: Vec::new(),
            transforms: Vec::new(),
            path_clip_depth: 0,
        }
    }

    /// Fallibly reserves room for additional drawing commands.
    ///
    /// On failure, the existing command list remains unchanged.
    pub fn try_reserve_commands(&mut self, additional: usize) -> Result<(), DisplayListError> {
        self.commands
            .try_reserve(additional)
            .map_err(|_| DisplayListError::AllocationFailed)
    }

    /// Fallibly reserves additional clip and transform stack entries.
    ///
    /// Reserve these before recording deeply nested drawing state when the
    /// maximum nesting depth is known. On failure, the active stack contents
    /// remain unchanged (either capacity may already have increased).
    pub fn try_reserve_stacks(
        &mut self,
        additional_clips: usize,
        additional_transforms: usize,
    ) -> Result<(), DisplayListError> {
        self.clips
            .try_reserve(additional_clips)
            .map_err(|_| DisplayListError::AllocationFailed)?;
        self.transforms
            .try_reserve(additional_transforms)
            .map_err(|_| DisplayListError::AllocationFailed)?;
        Ok(())
    }

    /// Returns the number of clip-stack entries that can be stored without
    /// growing the backing allocation.
    #[must_use]
    pub fn clip_stack_capacity(&self) -> usize {
        self.clips.capacity()
    }

    /// Returns the number of transform-stack entries that can be stored
    /// without growing the backing allocation.
    #[must_use]
    pub fn transform_stack_capacity(&self) -> usize {
        self.transforms.capacity()
    }

    /// Reserves room for at least the requested number of additional drawing
    /// commands without reallocating the command buffer.
    ///
    /// Call this before recording a frame when the approximate command count
    /// is known. The reservation is retained by clear() for later frames.
    pub fn reserve_commands(&mut self, additional: usize) {
        self.commands.reserve(additional);
    }

    /// Returns the number of drawing commands that can be recorded before
    /// the command buffer needs to grow.
    #[must_use]
    pub fn command_capacity(&self) -> usize {
        self.commands.capacity()
    }

    /// Returns logical bytes held by the three display-list backing vectors.
    /// This excludes heap allocations owned by individual commands.
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.commands
            .capacity()
            .saturating_mul(core::mem::size_of::<Command>())
            .saturating_add(
                self.clips
                    .capacity()
                    .saturating_mul(core::mem::size_of::<Rect>()),
            )
            .saturating_add(
                self.transforms
                    .capacity()
                    .saturating_mul(core::mem::size_of::<Transform2D>()),
            )
    }

    /// Returns bytes retained by fill, path-stroke, and rectangle-outline geometry.
    ///
    /// The count uses each geometry buffer's allocated capacity, not only its
    /// initialized elements. It is reported separately from `allocated_bytes`,
    /// which accounts only for the display list's command and state-stack buffers.
    #[must_use]
    pub fn prepared_path_geometry_bytes(&self) -> usize {
        self.commands.iter().fold(0_usize, |total, command| {
            let geometry_bytes = match command {
                Command::FillPath { geometry, .. }
                | Command::StrokePath { geometry, .. }
                | Command::StrokeRect { geometry, .. } => geometry.allocated_bytes(),
                _ => 0,
            };
            total.saturating_add(geometry_bytes)
        })
    }

    /// Removes all commands and clip state while retaining allocated capacity.
    pub fn clear(&mut self) {
        self.commands.clear();
        self.clips.clear();
        self.transforms.clear();
        self.path_clip_depth = 0;
    }

    /// Drops all retained command and stack allocations.
    pub fn release(&mut self) {
        self.clear();
        self.commands.shrink_to_fit();
        self.clips.shrink_to_fit();
        self.transforms.shrink_to_fit();
    }

    /// Releases all display-list backing storage when its logical footprint exceeds budget.
    pub fn trim_to_budget(&mut self, budget_bytes: usize) -> usize {
        let before = self.allocated_bytes();
        if before <= budget_bytes {
            return 0;
        }
        self.release();
        before.saturating_sub(self.allocated_bytes())
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.commands.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    /// Adds a clip rectangle. Nested clips are intersected with their parent.
    /// An empty intersection remains empty until the matching pop.
    pub fn push_clip(&mut self, clip: Rect) {
        let effective = self
            .clips
            .last()
            .map_or(Some(clip), |parent| parent.intersection(clip));
        self.clips.push(effective.unwrap_or_default());
    }

    /// Fallibly pushes a clip rectangle without changing the stack on failure.
    ///
    /// Nested clips are intersected with their parent. An empty intersection
    /// remains empty until the matching pop.
    pub fn try_push_clip(&mut self, clip: Rect) -> Result<(), DisplayListError> {
        let effective = self
            .clips
            .last()
            .map_or(Some(clip), |parent| parent.intersection(clip));
        self.clips
            .try_reserve(1)
            .map_err(|_| DisplayListError::AllocationFailed)?;
        self.clips.push(effective.unwrap_or_default());
        Ok(())
    }

    /// Removes the most recently pushed clip. Returns false for an empty stack.
    pub fn pop_clip(&mut self) -> bool {
        self.clips.pop().is_some()
    }

    /// Records a non-rectangular path clip for subsequent CPU replay commands.
    /// The clip is rasterized at replay time for the destination dimensions.
    /// Nested path clips intersect their antialiased coverage. GPU translation
    /// currently uses a full-frame CPU-composited texture fallback for lists
    /// containing path clips; this preserves semantics but is not GPU-native
    /// mask sampling.
    pub fn push_clip_path(
        &mut self,
        path: Path,
        transform: Transform2D,
        tolerance: f32,
        fill_rule: ClipFillRule,
    ) -> Result<(), DisplayListError> {
        if !transform.is_finite() || !tolerance.is_finite() || tolerance <= 0.0 {
            return Err(DisplayListError::InvalidClipPath);
        }
        let transform = transform.then(self.active_transform());
        if !transform.is_finite() {
            return Err(DisplayListError::InvalidTransform);
        }
        self.commands
            .try_reserve(1)
            .map_err(|_| DisplayListError::AllocationFailed)?;
        self.path_clip_depth = self.path_clip_depth.saturating_add(1);
        self.commands.push(Command::PushClipPath {
            path,
            transform,
            tolerance,
            fill_rule,
        });
        Ok(())
    }

    /// Ends the most recently recorded path clip.
    pub fn pop_clip_path(&mut self) -> bool {
        if self.path_clip_depth == 0 || self.commands.try_reserve(1).is_err() {
            return false;
        }
        self.path_clip_depth -= 1;
        self.commands.push(Command::PopClipPath);
        true
    }

    /// Pushes an affine transform for subsequent geometric drawing commands.
    /// Nested transforms are composed in push order:
    /// the existing transform is applied first, then the newly pushed transform.
    /// Non-finite matrices are rejected and leave the stack unchanged.
    pub fn push_transform(&mut self, transform: Transform2D) -> bool {
        if !transform.is_finite() {
            return false;
        }
        let combined = self
            .transforms
            .last()
            .copied()
            .unwrap_or(Transform2D::IDENTITY)
            .then(transform);
        if !combined.is_finite() {
            return false;
        }
        self.transforms.push(combined);
        true
    }

    /// Fallibly pushes a composed affine transform.
    ///
    /// Invalid transforms and allocation failures leave the active stack
    /// unchanged.
    pub fn try_push_transform(&mut self, transform: Transform2D) -> Result<(), DisplayListError> {
        if !transform.is_finite() {
            return Err(DisplayListError::InvalidTransform);
        }
        let combined = self
            .transforms
            .last()
            .copied()
            .unwrap_or(Transform2D::IDENTITY)
            .then(transform);
        if !combined.is_finite() {
            return Err(DisplayListError::InvalidTransform);
        }
        self.transforms
            .try_reserve(1)
            .map_err(|_| DisplayListError::AllocationFailed)?;
        self.transforms.push(combined);
        Ok(())
    }

    /// Removes the most recently pushed transform. Returns false for an empty stack.
    pub fn pop_transform(&mut self) -> bool {
        self.transforms.pop().is_some()
    }

    fn active_transform(&self) -> Transform2D {
        self.transforms
            .last()
            .copied()
            .unwrap_or(Transform2D::IDENTITY)
    }

    fn try_reserve_command_slot(&mut self) -> Result<(), DisplayListError> {
        self.commands
            .try_reserve(1)
            .map_err(|_| DisplayListError::AllocationFailed)
    }

    /// Fallibly records a full-framebuffer clear, ignoring the active clip.
    ///
    /// The display list is unchanged if command storage cannot be reserved.
    pub fn try_clear_color(&mut self, color: Color) -> Result<(), DisplayListError> {
        self.try_reserve_command_slot()?;
        self.commands.push(Command::Clear(color));
        Ok(())
    }

    /// Records a full-framebuffer clear. Clear deliberately ignores clip state. Clear deliberately ignores clip state.
    pub fn clear_color(&mut self, color: Color) {
        self.commands.push(Command::Clear(color));
    }

    /// Fallibly records a filled rectangle as a vector contour.
    pub fn try_fill_rect(&mut self, rect: Rect, color: Color) -> Result<(), PathError> {
        self.fill_path(rectangle_path(rect), Transform2D::IDENTITY, color, 0.25)
    }

    /// Records a filled rectangle as a transformed vector contour.
    /// Prefer try_fill_rect when allocation failures must be handled.
    pub fn fill_rect(&mut self, rect: Rect, color: Color) {
        let _ = self.try_fill_rect(rect, color);
    }

    /// Records multiple same-color rectangles as one batch command.
    ///
    /// Replay preserves the exact coverage of each rectangle while reducing
    /// display-list command dispatch for repeated UI primitives.
    pub fn fill_rects(&mut self, rectangles: &[Rect], color: Color) {
        if rectangles.is_empty() {
            return;
        }
        if let Some(clip) = self.active_clip() {
            self.commands.push(Command::FillRects {
                rectangles: rectangles.to_vec(),
                color,
                clip,
            });
        }
    }

    /// Fallibly records multiple same-color rectangles as one batch command.
    ///
    /// Both the command buffer and copied rectangle storage are reserved before
    /// the command is appended. If either reservation fails, the recorded
    /// display list remains unchanged.
    pub fn try_fill_rects(
        &mut self,
        rectangles: &[Rect],
        color: Color,
    ) -> Result<(), DisplayListError> {
        if rectangles.is_empty() {
            return Ok(());
        }
        let Some(clip) = self.active_clip() else {
            return Ok(());
        };

        self.commands
            .try_reserve(1)
            .map_err(|_| DisplayListError::AllocationFailed)?;

        let mut owned_rectangles = Vec::new();
        owned_rectangles
            .try_reserve_exact(rectangles.len())
            .map_err(|_| DisplayListError::AllocationFailed)?;
        owned_rectangles.extend_from_slice(rectangles);

        self.commands.push(Command::FillRects {
            rectangles: owned_rectangles,
            color,
            clip,
        });
        Ok(())
    }

    /// Fallibly records a one-pixel rectangle outline using the active transform.
    pub fn try_stroke_rect(&mut self, rect: Rect, color: Color) -> Result<(), StrokeError> {
        if rect.width == 0 || rect.height == 0 {
            return Ok(());
        }
        let Some(clip) = self.active_clip() else {
            return Ok(());
        };
        self.commands
            .try_reserve(1)
            .map_err(|_| StrokeError::AllocationFailed)?;
        let geometry = stroke_rectangle_path(rect)
            .flatten(0.25)?
            .transformed(self.active_transform())?;
        self.commands.push(Command::StrokeRect {
            geometry,
            color,
            clip,
        });
        Ok(())
    }

    /// Records a one-pixel rectangle outline using the active affine transform.
    /// Prefer try_stroke_rect when allocation failures must be handled.
    pub fn stroke_rect(&mut self, rect: Rect, color: Color) {
        let _ = self.try_stroke_rect(rect, color);
    }

    /// Records a filled triangle using the active transform and clip stack.
    pub fn fill_triangle(
        &mut self,
        a: Point,
        b: Point,
        c: Point,
        color: Color,
    ) -> Result<(), PathError> {
        self.fill_path(triangle_path(a, b, c), Transform2D::IDENTITY, color, 0.25)
    }

    /// Records a 4x4 supersampled antialiased triangle fill.
    pub fn fill_triangle_aa(
        &mut self,
        a: Point,
        b: Point,
        c: Point,
        color: Color,
    ) -> Result<(), PathError> {
        self.fill_path_aa(triangle_path(a, b, c), Transform2D::IDENTITY, color, 0.25)
    }

    /// Records a triangle outline using the active transform and clip stack.
    pub fn stroke_triangle(
        &mut self,
        a: Point,
        b: Point,
        c: Point,
        style: StrokeStyle,
        color: Color,
    ) -> Result<(), StrokeError> {
        self.stroke_path(
            triangle_path(a, b, c),
            Transform2D::IDENTITY,
            style,
            color,
            0.25,
        )
    }

    /// Records a 4x4 supersampled antialiased triangle outline.
    pub fn stroke_triangle_aa(
        &mut self,
        a: Point,
        b: Point,
        c: Point,
        style: StrokeStyle,
        color: Color,
    ) -> Result<(), StrokeError> {
        self.stroke_path_aa(
            triangle_path(a, b, c),
            Transform2D::IDENTITY,
            style,
            color,
            0.25,
        )
    }

    /// Fallibly records a one-pixel line. Its endpoints are transformed when recorded.
    ///
    /// The display list is unchanged if command storage cannot be reserved.
    pub fn try_line(
        &mut self,
        start: Point,
        end: Point,
        color: Color,
    ) -> Result<(), DisplayListError> {
        self.try_record_line(start, end, color, false)
    }

    /// Fallibly records a 4x supersampled antialiased line.
    pub fn try_line_aa(
        &mut self,
        start: Point,
        end: Point,
        color: Color,
    ) -> Result<(), DisplayListError> {
        self.try_record_line(start, end, color, true)
    }

    fn try_record_line(
        &mut self,
        start: Point,
        end: Point,
        color: Color,
        antialias: bool,
    ) -> Result<(), DisplayListError> {
        let Some(clip) = self.active_clip() else {
            return Ok(());
        };
        self.try_reserve_command_slot()?;
        let transform = self.active_transform();
        let start = transform.transform_point(crate::Vector::new(start.x as f32, start.y as f32));
        let end = transform.transform_point(crate::Vector::new(end.x as f32, end.y as f32));
        self.commands.push(Command::Line {
            start: Point::new(start.x.round() as i32, start.y.round() as i32),
            end: Point::new(end.x.round() as i32, end.y.round() as i32),
            color,
            antialias,
            clip,
        });
        Ok(())
    }

    /// Records a one-pixel line. Its endpoints are transformed when recorded.
    pub fn line(&mut self, start: Point, end: Point, color: Color) {
        if let Some(clip) = self.active_clip() {
            let transform = self.active_transform();
            let start =
                transform.transform_point(crate::Vector::new(start.x as f32, start.y as f32));
            let end = transform.transform_point(crate::Vector::new(end.x as f32, end.y as f32));
            self.commands.push(Command::Line {
                start: Point::new(start.x.round() as i32, start.y.round() as i32),
                end: Point::new(end.x.round() as i32, end.y.round() as i32),
                color,
                antialias: false,
                clip,
            });
        }
    }

    /// Records a one-pixel antialiased line using the active affine transform.
    /// Endpoints are transformed at record time, matching the regular line API.
    pub fn line_aa(&mut self, start: Point, end: Point, color: Color) {
        if let Some(clip) = self.active_clip() {
            let transform = self.active_transform();
            let start =
                transform.transform_point(crate::Vector::new(start.x as f32, start.y as f32));
            let end = transform.transform_point(crate::Vector::new(end.x as f32, end.y as f32));
            self.commands.push(Command::Line {
                start: Point::new(start.x.round() as i32, start.y.round() as i32),
                end: Point::new(end.x.round() as i32, end.y.round() as i32),
                color,
                antialias: true,
                clip,
            });
        }
    }

    /// Records a filled vector path. Geometry and transform are validated before
    /// the command is accepted, so replay does not silently discard invalid paths.
    pub fn fill_path(
        &mut self,
        path: Path,
        transform: Transform2D,
        color: Color,
        tolerance: f32,
    ) -> Result<(), PathError> {
        self.record_fill_path(path, transform, color, tolerance, PathFillRule::EvenOdd)
    }

    /// Records a filled path using the non-zero winding rule.
    ///
    /// Unlike even-odd filling, nested contours with the same winding direction
    /// remain filled. Geometry validation and active transforms match fill_path.
    pub fn fill_path_non_zero(
        &mut self,
        path: Path,
        transform: Transform2D,
        color: Color,
        tolerance: f32,
    ) -> Result<(), PathError> {
        self.record_fill_path(path, transform, color, tolerance, PathFillRule::NonZero)
    }

    /// Records a 4x4 supersampled antialiased path fill using even-odd coverage.
    pub fn fill_path_aa(
        &mut self,
        path: Path,
        transform: Transform2D,
        color: Color,
        tolerance: f32,
    ) -> Result<(), PathError> {
        self.record_fill_path(
            path,
            transform,
            color,
            tolerance,
            PathFillRule::EvenOddAntialiased,
        )
    }

    /// Records a 4x4 supersampled antialiased path fill using non-zero winding.
    pub fn fill_path_non_zero_aa(
        &mut self,
        path: Path,
        transform: Transform2D,
        color: Color,
        tolerance: f32,
    ) -> Result<(), PathError> {
        self.record_fill_path(
            path,
            transform,
            color,
            tolerance,
            PathFillRule::NonZeroAntialiased,
        )
    }

    fn record_fill_path(
        &mut self,
        path: Path,
        transform: Transform2D,
        color: Color,
        tolerance: f32,
        fill_rule: PathFillRule,
    ) -> Result<(), PathError> {
        let transform = transform.then(self.active_transform());
        let geometry = path.flatten(tolerance)?.try_transformed(transform)?;
        if let Some(clip) = self.active_clip() {
            self.commands
                .try_reserve(1)
                .map_err(|_| PathError::AllocationFailed)?;
            self.commands.push(Command::FillPath {
                geometry,
                color,
                fill_rule,
                clip,
            });
        }
        Ok(())
    }

    /// Records a filled ellipse. The curve is flattened to a 0.25-pixel tolerance.
    ///
    /// Ellipses use the same transform stack, clipping, and fill-rule behavior as paths.
    pub fn fill_ellipse(
        &mut self,
        center: Point,
        radius_x: u32,
        radius_y: u32,
        color: Color,
    ) -> Result<(), PathError> {
        if radius_x == 0 || radius_y == 0 {
            return Ok(());
        }
        self.fill_path(
            ellipse_path(center, radius_x, radius_y),
            Transform2D::IDENTITY,
            color,
            0.25,
        )
    }

    /// Records a 4x4 supersampled antialiased ellipse fill.
    pub fn fill_ellipse_aa(
        &mut self,
        center: Point,
        radius_x: u32,
        radius_y: u32,
        color: Color,
    ) -> Result<(), PathError> {
        if radius_x == 0 || radius_y == 0 {
            return Ok(());
        }
        self.fill_path_aa(
            ellipse_path(center, radius_x, radius_y),
            Transform2D::IDENTITY,
            color,
            0.25,
        )
    }

    /// Records a filled circle using the active transform and clip stack.
    pub fn fill_circle(
        &mut self,
        center: Point,
        radius: u32,
        color: Color,
    ) -> Result<(), PathError> {
        self.fill_ellipse(center, radius, radius, color)
    }

    /// Records a 4x4 supersampled antialiased circle fill.
    pub fn fill_circle_aa(
        &mut self,
        center: Point,
        radius: u32,
        color: Color,
    ) -> Result<(), PathError> {
        self.fill_ellipse_aa(center, radius, radius, color)
    }

    /// Records a filled rounded rectangle with a radius clamped to its dimensions.
    pub fn fill_rounded_rect(
        &mut self,
        rect: Rect,
        radius: u32,
        color: Color,
    ) -> Result<(), PathError> {
        if rect.width == 0 || rect.height == 0 {
            return Ok(());
        }
        if radius == 0 {
            self.fill_rect(rect, color);
            return Ok(());
        }
        self.fill_path(
            rounded_rect_path(rect, radius),
            Transform2D::IDENTITY,
            color,
            0.25,
        )
    }

    /// Records a 4x4 supersampled antialiased rounded-rectangle fill.
    pub fn fill_rounded_rect_aa(
        &mut self,
        rect: Rect,
        radius: u32,
        color: Color,
    ) -> Result<(), PathError> {
        if rect.width == 0 || rect.height == 0 {
            return Ok(());
        }
        if radius == 0 {
            self.fill_rect(rect, color);
            return Ok(());
        }
        self.fill_path_aa(
            rounded_rect_path(rect, radius),
            Transform2D::IDENTITY,
            color,
            0.25,
        )
    }

    /// Records an ellipse outline using the active transform and clip stack.
    pub fn stroke_ellipse(
        &mut self,
        center: Point,
        radius_x: u32,
        radius_y: u32,
        style: StrokeStyle,
        color: Color,
    ) -> Result<(), StrokeError> {
        if radius_x == 0 || radius_y == 0 {
            return Ok(());
        }
        self.stroke_path(
            ellipse_path(center, radius_x, radius_y),
            Transform2D::IDENTITY,
            style,
            color,
            0.25,
        )
    }

    /// Records an antialiased ellipse outline.
    pub fn stroke_ellipse_aa(
        &mut self,
        center: Point,
        radius_x: u32,
        radius_y: u32,
        style: StrokeStyle,
        color: Color,
    ) -> Result<(), StrokeError> {
        if radius_x == 0 || radius_y == 0 {
            return Ok(());
        }
        self.stroke_path_aa(
            ellipse_path(center, radius_x, radius_y),
            Transform2D::IDENTITY,
            style,
            color,
            0.25,
        )
    }

    /// Records a circle outline using the active transform and clip stack.
    pub fn stroke_circle(
        &mut self,
        center: Point,
        radius: u32,
        style: StrokeStyle,
        color: Color,
    ) -> Result<(), StrokeError> {
        self.stroke_ellipse(center, radius, radius, style, color)
    }

    /// Records an antialiased circle outline.
    pub fn stroke_circle_aa(
        &mut self,
        center: Point,
        radius: u32,
        style: StrokeStyle,
        color: Color,
    ) -> Result<(), StrokeError> {
        self.stroke_ellipse_aa(center, radius, radius, style, color)
    }

    /// Records a rounded-rectangle outline with its radius clamped to its dimensions.
    pub fn stroke_rounded_rect(
        &mut self,
        rect: Rect,
        radius: u32,
        style: StrokeStyle,
        color: Color,
    ) -> Result<(), StrokeError> {
        if rect.width == 0 || rect.height == 0 {
            return Ok(());
        }
        self.stroke_path(
            rounded_rect_path(rect, radius),
            Transform2D::IDENTITY,
            style,
            color,
            0.25,
        )
    }

    /// Records an antialiased rounded-rectangle outline.
    pub fn stroke_rounded_rect_aa(
        &mut self,
        rect: Rect,
        radius: u32,
        style: StrokeStyle,
        color: Color,
    ) -> Result<(), StrokeError> {
        if rect.width == 0 || rect.height == 0 {
            return Ok(());
        }
        self.stroke_path_aa(
            rounded_rect_path(rect, radius),
            Transform2D::IDENTITY,
            style,
            color,
            0.25,
        )
    }

    /// Records a stroked vector path. Stroke width is measured in framebuffer
    /// pixels after the combined local and active transforms are applied.
    pub fn stroke_path(
        &mut self,
        path: Path,
        transform: Transform2D,
        style: StrokeStyle,
        color: Color,
        tolerance: f32,
    ) -> Result<(), StrokeError> {
        self.record_stroke_path(path, transform, style, color, tolerance, false)
    }

    /// Records a 4x4 supersampled antialiased vector-path stroke.
    pub fn stroke_path_aa(
        &mut self,
        path: Path,
        transform: Transform2D,
        style: StrokeStyle,
        color: Color,
        tolerance: f32,
    ) -> Result<(), StrokeError> {
        self.record_stroke_path(path, transform, style, color, tolerance, true)
    }

    fn record_stroke_path(
        &mut self,
        path: Path,
        transform: Transform2D,
        style: StrokeStyle,
        color: Color,
        tolerance: f32,
        antialias: bool,
    ) -> Result<(), StrokeError> {
        if !style.width.is_finite() || style.width <= 0.0 {
            return Err(StrokeError::InvalidWidth);
        }
        let transform = transform.then(self.active_transform());
        if !transform.is_finite() {
            return Err(StrokeError::InvalidTransform);
        }
        let geometry = path.flatten(tolerance)?.transformed(transform)?;
        if let Some(clip) = self.active_clip() {
            self.commands
                .try_reserve(1)
                .map_err(|_| StrokeError::AllocationFailed)?;
            self.commands.push(Command::StrokePath {
                geometry,
                style,
                color,
                antialias,
                clip,
            });
        }
        Ok(())
    }

    /// Records a text run using a shared font face. OpenType shaping and paragraph-level
    /// bidirectional ordering are prepared while recording; replay rasterizes positioned
    /// glyph IDs with the active affine transform.
    /// Empty strings and invalid pixel sizes are ignored. Multiple commands can share one
    /// loaded font without copying its internal font data.
    pub fn draw_text(
        &mut self,
        font: Arc<FontFace>,
        text: impl Into<String>,
        baseline: Point,
        pixel_size: f32,
        color: Color,
    ) {
        self.draw_text_box(
            font,
            text,
            baseline,
            pixel_size,
            color,
            TextLayoutOptions::default(),
        );
    }

    /// Records a wrapped and aligned text block. OpenType shaping, bidirectional ordering,
    /// directional-run segmentation and line placement are prepared while recording. Replay only
    /// rasterizes the positioned glyph runs using the captured affine transform.
    pub fn draw_text_box(
        &mut self,
        font: Arc<FontFace>,
        text: impl Into<String>,
        baseline: Point,
        pixel_size: f32,
        color: Color,
        options: TextLayoutOptions,
    ) {
        let text = text.into();
        if text.is_empty()
            || !pixel_size.is_finite()
            || pixel_size <= 0.0
            || !options.line_spacing.is_finite()
            || options.line_spacing <= 0.0
            || options
                .max_width
                .is_some_and(|width| !width.is_finite() || width <= 0.0)
        {
            return;
        }
        if let Some(clip) = self.active_clip() {
            let transform = self.active_transform();
            if !transform.is_finite() || transform.inverse().is_none() {
                return;
            }

            // The normal display-list text API shapes and bidi-orders text while
            // recording. Replay therefore only rasterizes prepared glyph IDs and
            // never performs OpenType shaping in the frame loop.
            let family = FontFamily::new(Arc::clone(&font));
            match prepare_bidi_shaped_text_box(&family, &text, baseline, pixel_size, options) {
                Ok(prepared) if !prepared.lines.is_empty() => {
                    for line in prepared.lines {
                        for run in line.runs {
                            if run.shaped.glyphs.is_empty() {
                                continue;
                            }
                            let run_transform =
                                Transform2D::translation(run.offset_x, 0.0).then(transform);
                            self.commands.push(Command::DrawShapedText {
                                font: SharedFont(run.font),
                                shaped: run.shaped,
                                baseline: line.baseline,
                                transform: run_transform,
                                pixel_size,
                                color,
                                clip,
                            });
                        }
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    // Keep malformed/unsupported shaping from dropping visible
                    // text: retain the established scalar-glyph renderer as a
                    // compatibility fallback for this command.
                    self.commands.push(Command::DrawText {
                        font: SharedFont(font),
                        text,
                        baseline,
                        transform,
                        pixel_size,
                        color,
                        options,
                        clip,
                    });
                }
            }
        }
    }

    /// Shapes and records a single OpenType text run.
    ///
    /// Shaping is performed once, while recording; replay only rasterizes the
    /// resulting glyph IDs. Newlines and wrapping are intentionally handled by
    /// the text-layout API rather than this single-run method.
    pub fn draw_shaped_text(
        &mut self,
        font: Arc<FontFace>,
        text: &str,
        baseline: Point,
        pixel_size: f32,
        color: Color,
    ) -> Result<(), ShapingError> {
        if !pixel_size.is_finite() || pixel_size <= 0.0 {
            return Err(ShapingError::InvalidPixelSize);
        }
        if text.is_empty() {
            return Ok(());
        }
        let shaped = font.shape_text(text, pixel_size)?;
        if shaped.glyphs.is_empty() {
            return Ok(());
        }
        if let Some(clip) = self.active_clip() {
            let transform = self.active_transform();
            if transform.is_finite() && transform.inverse().is_some() {
                self.commands.push(Command::DrawShapedText {
                    font: SharedFont(font),
                    shaped,
                    baseline,
                    transform,
                    pixel_size,
                    color,
                    clip,
                });
            }
        }
        Ok(())
    }

    /// Shapes, wraps and records a fallback-font text block once.
    ///
    /// Each fallback run is converted to glyph IDs while recording. Replaying
    /// the display list only rasterizes those glyph IDs and never reshapes text.
    pub fn draw_shaped_text_box(
        &mut self,
        family: Arc<FontFamily>,
        text: &str,
        baseline: Point,
        pixel_size: f32,
        color: Color,
        options: TextLayoutOptions,
    ) -> Result<(), ShapingError> {
        let prepared = prepare_shaped_text_box(&family, text, baseline, pixel_size, options)?;
        if prepared.lines.is_empty() {
            return Ok(());
        }
        if let Some(clip) = self.active_clip() {
            let transform = self.active_transform();
            if !transform.is_finite() || transform.inverse().is_none() {
                return Ok(());
            }
            for line in prepared.lines {
                for run in line.runs {
                    if run.shaped.glyphs.is_empty() {
                        continue;
                    }
                    let run_transform = Transform2D::translation(run.offset_x, 0.0).then(transform);
                    self.commands.push(Command::DrawShapedText {
                        font: SharedFont(run.font),
                        shaped: run.shaped,
                        baseline: line.baseline,
                        transform: run_transform,
                        pixel_size,
                        color,
                        clip,
                    });
                }
            }
        }
        Ok(())
    }

    /// Shapes, bidi-orders, wraps and records a fallback-font text block once.
    ///
    /// Directional runs and fallback-font spans are resolved while recording.
    /// Replay only rasterizes the prepared glyph IDs.
    pub fn draw_bidi_shaped_text_box(
        &mut self,
        family: Arc<FontFamily>,
        text: &str,
        baseline: Point,
        pixel_size: f32,
        color: Color,
        options: TextLayoutOptions,
    ) -> Result<(), ShapingError> {
        let prepared = prepare_bidi_shaped_text_box(&family, text, baseline, pixel_size, options)?;
        if prepared.lines.is_empty() {
            return Ok(());
        }
        if let Some(clip) = self.active_clip() {
            let transform = self.active_transform();
            if !transform.is_finite() || transform.inverse().is_none() {
                return Ok(());
            }
            for line in prepared.lines {
                for run in line.runs {
                    if run.shaped.glyphs.is_empty() {
                        continue;
                    }
                    let run_transform = Transform2D::translation(run.offset_x, 0.0).then(transform);
                    self.commands.push(Command::DrawShapedText {
                        font: SharedFont(run.font),
                        shaped: run.shaped,
                        baseline: line.baseline,
                        transform: run_transform,
                        pixel_size,
                        color,
                        clip,
                    });
                }
            }
        }
        Ok(())
    }

    /// Records an image command with its sampling mode, active transform and clip.
    ///
    /// The texture is moved into a shared allocation. Use draw_shared_texture
    /// when the same image is submitted by multiple commands or display lists.
    pub fn draw_texture(&mut self, texture: Texture, destination: Rect, filter: TextureFilter) {
        self.draw_shared_texture(Arc::new(texture), destination, filter);
    }

    /// Records an image command using shared texture storage.
    ///
    /// Cloning the Arc is constant-time and does not copy the pixel buffer.
    /// This is useful for applications that keep a texture asset alive and
    /// reference it from many frames or display lists.
    pub fn draw_shared_texture(
        &mut self,
        texture: Arc<Texture>,
        destination: Rect,
        filter: TextureFilter,
    ) {
        let _ = self.try_draw_shared_texture(texture, destination, filter);
    }

    /// Fallibly records an image command using shared texture storage.
    pub fn try_draw_shared_texture(
        &mut self,
        texture: Arc<Texture>,
        destination: Rect,
        filter: TextureFilter,
    ) -> Result<(), DisplayListError> {
        let Some(clip) = self.active_clip() else {
            return Ok(());
        };
        self.try_reserve_command_slot()?;
        self.commands.push(Command::DrawTexture {
            texture,
            destination,
            transform: self.active_transform(),
            filter,
            clip,
        });
        Ok(())
    }

    /// Records a clipped atlas-region texture draw.
    /// Returns false for invalid source bounds, empty destinations, or transforms.
    pub fn draw_texture_region(
        &mut self,
        texture: Arc<Texture>,
        source: Rect,
        destination: Rect,
        filter: TextureFilter,
    ) -> bool {
        self.try_draw_texture_region(texture, source, destination, filter)
            .unwrap_or(false)
    }

    /// Fallibly records a clipped atlas-region texture draw.
    pub fn try_draw_texture_region(
        &mut self,
        texture: Arc<Texture>,
        source: Rect,
        destination: Rect,
        filter: TextureFilter,
    ) -> Result<bool, DisplayListError> {
        if self.active_transform() != Transform2D::IDENTITY
            || source.width == 0
            || source.height == 0
            || destination.width == 0
            || destination.height == 0
            || u64::from(source.x) + u64::from(source.width) > u64::from(texture.width())
            || u64::from(source.y) + u64::from(source.height) > u64::from(texture.height())
            || u64::from(destination.x) + u64::from(destination.width) > u64::from(u32::MAX)
            || u64::from(destination.y) + u64::from(destination.height) > u64::from(u32::MAX)
        {
            return Ok(false);
        }
        let Some(clip) = self.active_clip() else {
            return Ok(false);
        };
        self.try_reserve_command_slot()?;
        self.commands.push(Command::DrawTextureRegion {
            texture,
            source,
            destination,
            filter,
            clip,
        });
        Ok(true)
    }

    /// Records a nine-slice texture for resizable UI panels.
    ///
    /// Nine-slice patches are axis-aligned in framebuffer coordinates. The active
    /// clip is captured, but an active affine transform is rejected rather than
    /// silently producing incorrectly scaled borders. Returns false when a
    /// non-identity transform is active or no visible clip exists.
    pub fn draw_nine_slice_texture(
        &mut self,
        texture: Arc<Texture>,
        source: Rect,
        destination: Rect,
        margins: NineSliceMargins,
        filter: TextureFilter,
    ) -> bool {
        self.try_draw_nine_slice_texture(texture, source, destination, margins, filter)
            .unwrap_or(false)
    }

    /// Fallibly records a nine-slice texture for resizable UI panels.
    pub fn try_draw_nine_slice_texture(
        &mut self,
        texture: Arc<Texture>,
        source: Rect,
        destination: Rect,
        margins: NineSliceMargins,
        filter: TextureFilter,
    ) -> Result<bool, DisplayListError> {
        if self.active_transform() != Transform2D::IDENTITY {
            return Ok(false);
        }
        let Some(clip) = self.active_clip() else {
            return Ok(false);
        };
        self.try_reserve_command_slot()?;
        self.commands.push(Command::DrawNineSliceTexture {
            texture,
            source,
            destination,
            margins,
            filter,
            clip,
        });
        Ok(true)
    }

    /// Fallibly records a linear-gradient rectangle.
    ///
    /// The display list is unchanged if command storage cannot be reserved.
    pub fn try_fill_linear_gradient(
        &mut self,
        rect: Rect,
        start: crate::Vector,
        end: crate::Vector,
        gradient: Gradient,
    ) -> Result<(), DisplayListError> {
        let Some(clip) = self.active_clip() else {
            return Ok(());
        };
        self.try_reserve_command_slot()?;
        self.commands.push(Command::LinearGradient {
            rect,
            start,
            end,
            transform: self.active_transform(),
            gradient,
            clip,
        });
        Ok(())
    }

    /// Fallibly records a radial-gradient rectangle.
    pub fn try_fill_radial_gradient(
        &mut self,
        rect: Rect,
        center: crate::Vector,
        radius: f32,
        gradient: Gradient,
    ) -> Result<(), DisplayListError> {
        let Some(clip) = self.active_clip() else {
            return Ok(());
        };
        self.try_reserve_command_slot()?;
        self.commands.push(Command::RadialGradient {
            rect,
            center,
            radius,
            transform: self.active_transform(),
            gradient,
            clip,
        });
        Ok(())
    }

    /// Fallibly records a conic-gradient rectangle.
    pub fn try_fill_conic_gradient(
        &mut self,
        rect: Rect,
        center: crate::Vector,
        start_angle: f32,
        gradient: Gradient,
    ) -> Result<(), DisplayListError> {
        let Some(clip) = self.active_clip() else {
            return Ok(());
        };
        self.try_reserve_command_slot()?;
        self.commands.push(Command::ConicGradient {
            rect,
            center,
            start_angle,
            transform: self.active_transform(),
            gradient,
            clip,
        });
        Ok(())
    }

    /// Records a linear-gradient rectangle. The rectangle and gradient coordinates
    /// are local to the active affine transform; clipping does not alter sampling.
    pub fn fill_linear_gradient(
        &mut self,
        rect: Rect,
        start: crate::Vector,
        end: crate::Vector,
        gradient: Gradient,
    ) {
        if let Some(clip) = self.active_clip() {
            self.commands.push(Command::LinearGradient {
                rect,
                start,
                end,
                transform: self.active_transform(),
                gradient,
                clip,
            });
        }
    }

    /// Records a radial-gradient rectangle. The center and radius are local to the
    /// active affine transform. The radius must be finite and positive;
    /// invalid radii are ignored during replay, matching the rasterizer contract.
    pub fn fill_radial_gradient(
        &mut self,
        rect: Rect,
        center: crate::Vector,
        radius: f32,
        gradient: Gradient,
    ) {
        if let Some(clip) = self.active_clip() {
            self.commands.push(Command::RadialGradient {
                rect,
                center,
                radius,
                transform: self.active_transform(),
                gradient,
                clip,
            });
        }
    }

    /// Records a conic-gradient rectangle. The center and start angle are local
    /// to the active affine transform. Angles are measured clockwise in framebuffer
    /// coordinates, matching the rasterizer's conic-gradient convention.
    pub fn fill_conic_gradient(
        &mut self,
        rect: Rect,
        center: crate::Vector,
        start_angle: f32,
        gradient: Gradient,
    ) {
        if let Some(clip) = self.active_clip() {
            self.commands.push(Command::ConicGradient {
                rect,
                center,
                start_angle,
                transform: self.active_transform(),
                gradient,
                clip,
            });
        }
    }

    /// Executes commands in submission order and returns basic replay counters.
    ///
    /// A temporary texture workspace is created for this replay. Applications
    /// rendering many frames should prefer `replay_with_scratch` to retain its
    /// allocations between frames.
    pub fn replay(&self, target: &mut Framebuffer) -> RenderStats {
        let _profile_scope = crate::profile_scope!("display_list::replay");
        let mut texture_scratch = crate::texture::TextureDrawScratch::default();
        let mut stroke_scratch = StrokeScratch::default();
        self.replay_with_workspaces(target, &mut texture_scratch, &mut stroke_scratch)
    }

    /// Replays commands while reusing caller-owned texture sampling storage.
    ///
    /// The workspace can be shared by successive replays targeting different
    /// framebuffers. This avoids repeatedly allocating the scanline sampling
    /// buffers used by identity-transform texture commands. Transformed texture
    /// commands continue to use the affine sampling path.
    pub fn replay_with_scratch(
        &self,
        target: &mut Framebuffer,
        scratch: &mut TextureDrawScratch,
    ) -> RenderStats {
        let mut stroke_scratch = StrokeScratch::default();
        self.replay_with_workspaces(target, scratch, &mut stroke_scratch)
    }

    /// Replays commands while reusing texture and vector-stroke workspaces.
    fn replay_with_workspaces(
        &self,
        target: &mut Framebuffer,
        scratch: &mut TextureDrawScratch,
        stroke_scratch: &mut StrokeScratch,
    ) -> RenderStats {
        Self::replay_commands_with_workspaces(&self.commands, target, scratch, stroke_scratch)
    }

    fn replay_commands_with_workspaces(
        commands: &[Command],
        target: &mut Framebuffer,
        scratch: &mut TextureDrawScratch,
        stroke_scratch: &mut StrokeScratch,
    ) -> RenderStats {
        let mut stats = RenderStats {
            commands_submitted: commands.len(),
            ..RenderStats::default()
        };

        let target_bounds = Rect::new(0, 0, target.width(), target.height());
        let mut clip_masks: Vec<Option<ClipMask>> = Vec::new();
        // Allocate one reusable snapshot for the whole replay instead of
        // allocating a full framebuffer for every command inside a path clip.
        let mut masked_snapshot = if commands
            .iter()
            .any(|command| matches!(command, Command::PushClipPath { .. }))
        {
            target.try_clone().ok()
        } else {
            None
        };

        for command in commands {
            // Commands retain the clip that was active when they were recorded.
            // Reject clips outside the destination before dispatching to paths,
            // strokes, text, gradients or texture samplers.
            if command
                .clip()
                .is_some_and(|clip| clip.intersection(target_bounds).is_none())
            {
                stats.commands_skipped += 1;
                continue;
            }

            let mask_applies = !clip_masks.is_empty()
                && !matches!(
                    command,
                    Command::Clear(_) | Command::PushClipPath { .. } | Command::PopClipPath
                );
            if mask_applies && clip_masks.last().is_none_or(Option::is_none) {
                stats.commands_skipped += 1;
                continue;
            }
            let before_masked_draw = if mask_applies {
                if let Some(snapshot) = masked_snapshot.as_mut() {
                    if snapshot.copy_pixels_from(target.pixels()).is_ok() {
                        true
                    } else {
                        stats.commands_skipped += 1;
                        continue;
                    }
                } else {
                    stats.commands_skipped += 1;
                    continue;
                }
            } else {
                false
            };

            let executed = match command {
                Command::PushClipPath {
                    path,
                    transform,
                    tolerance,
                    fill_rule,
                } => {
                    let mut mask = ClipMask::from_path(
                        target.width(),
                        target.height(),
                        path,
                        *transform,
                        *tolerance,
                        *fill_rule,
                    )
                    .ok();
                    if let Some(parent) = clip_masks.last() {
                        if let (Some(parent), Some(current)) = (parent, mask.as_mut()) {
                            if current.intersect(parent).is_err() {
                                mask = None;
                            }
                        } else {
                            mask = None;
                        }
                    }
                    let valid = mask.is_some();
                    clip_masks.push(mask);
                    valid
                }
                Command::PopClipPath => clip_masks.pop().is_some(),
                Command::Clear(color) => {
                    target.clear(*color);
                    true
                }
                Command::FillRects {
                    rectangles,
                    color,
                    clip,
                } => {
                    fill_rects_clipped(target, rectangles, *color, *clip);
                    !rectangles.is_empty()
                }
                Command::StrokeRect {
                    geometry,
                    color,
                    clip,
                } => stroke_prepared_path_clipped_with_scratch(
                    target,
                    geometry,
                    StrokeStyle::new(1.0),
                    *color,
                    *clip,
                    stroke_scratch,
                )
                .is_ok(),
                Command::Line {
                    start,
                    end,
                    color,
                    antialias,
                    clip,
                } => {
                    if *antialias {
                        draw_line_aa_clipped(target, *start, *end, *clip, *color)
                    } else if let Some((start, end)) = clip_line(*start, *end, *clip) {
                        draw_line(target, start, end, *color);
                        true
                    } else {
                        false
                    }
                }
                Command::FillPath {
                    geometry,
                    color,
                    fill_rule,
                    clip,
                } => {
                    let result = match fill_rule {
                        PathFillRule::EvenOdd => {
                            fill_flattened_path_even_odd_clipped(target, geometry, *color, *clip)
                        }
                        PathFillRule::NonZero => {
                            fill_flattened_path_non_zero_clipped(target, geometry, *color, *clip)
                        }
                        PathFillRule::EvenOddAntialiased => {
                            fill_flattened_path_even_odd_aa_clipped(target, geometry, *color, *clip)
                        }
                        PathFillRule::NonZeroAntialiased => {
                            fill_flattened_path_non_zero_aa_clipped(target, geometry, *color, *clip)
                        }
                    };
                    result.is_ok()
                }
                Command::StrokePath {
                    geometry,
                    style,
                    color,
                    antialias,
                    clip,
                } => {
                    let result = if *antialias {
                        stroke_prepared_path_aa_clipped_with_scratch(
                            target,
                            geometry,
                            *style,
                            *color,
                            *clip,
                            stroke_scratch,
                        )
                    } else {
                        stroke_prepared_path_clipped_with_scratch(
                            target,
                            geometry,
                            *style,
                            *color,
                            *clip,
                            stroke_scratch,
                        )
                    };
                    result.is_ok()
                }
                Command::DrawText {
                    font,
                    text,
                    baseline,
                    transform,
                    pixel_size,
                    color,
                    options,
                    clip,
                } => {
                    draw_text_box_transformed_clipped(
                        target,
                        &font.0,
                        text,
                        *baseline,
                        *pixel_size,
                        *color,
                        *clip,
                        *options,
                        *transform,
                    )
                    .line_count
                        > 0
                }
                Command::DrawShapedText {
                    font,
                    shaped,
                    baseline,
                    transform,
                    pixel_size,
                    color,
                    clip,
                } => {
                    draw_text_shaped_transformed_clipped(
                        target,
                        &font.0,
                        shaped,
                        *baseline,
                        *pixel_size,
                        *color,
                        *clip,
                        *transform,
                    )
                    .line_count
                        > 0
                }
                Command::DrawTexture {
                    texture,
                    destination,
                    transform,
                    filter,
                    clip,
                } => {
                    if *transform == Transform2D::IDENTITY {
                        let target_bounds = Rect::new(0, 0, target.width(), target.height());
                        let visible = destination
                            .intersection(*clip)
                            .and_then(|rect| rect.intersection(target_bounds))
                            .is_some_and(|rect| rect.width > 0 && rect.height > 0);
                        if visible {
                            draw_texture_clipped_with_scratch(
                                target,
                                texture,
                                *destination,
                                *filter,
                                *clip,
                                scratch,
                            );
                        }
                        visible
                    } else {
                        draw_texture_transformed_clipped(
                            target,
                            texture,
                            *destination,
                            *transform,
                            *filter,
                            *clip,
                        )
                    }
                }
                Command::DrawTextureRegion {
                    texture,
                    source,
                    destination,
                    filter,
                    clip,
                } => {
                    let visible = destination.intersection(*clip).is_some_and(|rect| {
                        rect.intersection(Rect::new(0, 0, target.width(), target.height()))
                            .is_some()
                    });
                    if visible {
                        draw_texture_region_clipped_with_scratch(
                            target,
                            texture,
                            *source,
                            *destination,
                            *filter,
                            *clip,
                            scratch,
                        );
                    }
                    visible
                }
                Command::DrawNineSliceTexture {
                    texture,
                    source,
                    destination,
                    margins,
                    filter,
                    clip,
                } => {
                    let visible = destination.width > 0
                        && destination.height > 0
                        && destination.intersection(*clip).is_some_and(|rect| {
                            rect.intersection(Rect::new(0, 0, target.width(), target.height()))
                                .is_some()
                        });
                    if visible {
                        draw_texture_nine_slice_clipped_with_scratch(
                            target,
                            texture,
                            *source,
                            *destination,
                            *margins,
                            *filter,
                            *clip,
                            scratch,
                        );
                    }
                    visible
                }
                Command::LinearGradient {
                    rect,
                    start,
                    end,
                    transform,
                    gradient,
                    clip,
                } => fill_transformed_rect_linear_gradient_clipped(
                    target, *rect, *transform, *start, *end, gradient, *clip,
                ),
                Command::RadialGradient {
                    rect,
                    center,
                    radius,
                    transform,
                    gradient,
                    clip,
                } => fill_transformed_rect_radial_gradient_clipped(
                    target, *rect, *transform, *center, *radius, gradient, *clip,
                ),
                Command::ConicGradient {
                    rect,
                    center,
                    start_angle,
                    transform,
                    gradient,
                    clip,
                } => fill_transformed_rect_conic_gradient_clipped(
                    target,
                    *rect,
                    *transform,
                    *center,
                    *start_angle,
                    gradient,
                    *clip,
                ),
            };
            if before_masked_draw {
                if let (Some(snapshot), Some(Some(mask))) =
                    (masked_snapshot.as_ref(), clip_masks.last())
                {
                    let width = target.width() as usize;
                    for (index, (destination, original)) in target
                        .pixels_mut()
                        .iter_mut()
                        .zip(snapshot.pixels())
                        .enumerate()
                    {
                        let coverage = u16::from(
                            mask.coverage_at((index % width) as u32, (index / width) as u32)
                                .unwrap_or(0),
                        );
                        if coverage == 0 {
                            *destination = *original;
                            continue;
                        }
                        if coverage == 255 {
                            continue;
                        }
                        let inverse = 255 - coverage;
                        let blend = |old: u8, new: u8| {
                            ((u16::from(old) * inverse + u16::from(new) * coverage + 127) / 255)
                                as u8
                        };
                        destination.r = blend(original.r, destination.r);
                        destination.g = blend(original.g, destination.g);
                        destination.b = blend(original.b, destination.b);
                        destination.a = blend(original.a, destination.a);
                    }
                }
            }
            if executed {
                stats.commands_executed += 1;
            } else {
                stats.commands_skipped += 1;
            }
        }
        stats
    }

    #[cfg(feature = "gpu-wgpu")]
    #[allow(clippy::too_many_arguments)]
    #[rustfmt::skip]
    pub(crate) fn gpu_mixed_batches_into(
        &self,
        width: u32,
        height: u32,
        gpu_multisampling: bool,
        rectangles: &mut Vec<crate::gpu::GpuRectInstance>,
        triangles: &mut Vec<crate::gpu::GpuTriangle>,
        textures: &mut Vec<crate::gpu::GpuTextureDraw>,
        gradients: &mut Vec<crate::gpu::GpuGradientDraw>,
        batches: &mut Vec<crate::gpu::GpuDisplayListBatch>,
        tessellation_scratch: &mut crate::gpu_tessellation::TessellationScratch,
        antialias_scratch: &mut GpuAntialiasScratch,
        text_layer: &mut Option<Framebuffer>,
        text_layer_dirty_bounds: &mut Option<Rect>,
        retained_text_texture: &mut Option<Arc<Texture>>,
        text_texture_scratch: &mut TextureDrawScratch,
        text_stroke_scratch: &mut StrokeScratch,
    ) -> Result<crate::gpu::GpuColor, crate::gpu::GpuRenderError> {
        rectangles.clear();
        triangles.clear();
        textures.clear();
        gradients.clear();
        batches.clear();

        // Integral axis-aligned rectangular path clips are equivalent to
        // integer clip rectangles and can remain on the GPU. Complex path clips
        // retain the CPU mask fallback to preserve fractional edge coverage.
        let has_path_clips = self.commands.iter()
            .any(|command| matches!(command, Command::PushClipPath { .. }));
        let mut path_clip_overrides = Vec::new();
        let mut unsupported_path_clip = false;
        if has_path_clips {
            path_clip_overrides.try_reserve(self.commands.len()).map_err(|_| {
                crate::gpu::GpuRenderError::AllocationFailed {
                    requested_bytes: self.commands.len().saturating_mul(core::mem::size_of::<Option<Rect>>()),
                }
            })?;
            let path_clip_count = self.commands.iter()
                .filter(|command| matches!(command, Command::PushClipPath { .. })).count();
            let mut path_clip_stack = Vec::new();
            path_clip_stack.try_reserve(path_clip_count).map_err(|_| {
                crate::gpu::GpuRenderError::AllocationFailed {
                    requested_bytes: path_clip_count.saturating_mul(core::mem::size_of::<Option<Rect>>()),
                }
            })?;
            let mut active_path_clip: Option<Rect> = None;
            for command in &self.commands {
                match command {
                    Command::PushClipPath { path, transform, tolerance, .. } => {
                        path_clip_stack.push(active_path_clip);
                        let Some(rect) = gpu_rectangular_path_clip(path, *transform, *tolerance, width, height) else {
                            unsupported_path_clip = true;
                            break;
                        };
                        active_path_clip = Some(match active_path_clip {
                            Some(previous) => previous.intersection(rect).unwrap_or(Rect::new(0, 0, 0, 0)),
                            None => rect,
                        });
                    }
                    Command::PopClipPath => {
                        let Some(previous) = path_clip_stack.pop() else {
                            unsupported_path_clip = true;
                            break;
                        };
                        active_path_clip = previous;
                    }
                    _ => {}
                }
                path_clip_overrides.push(active_path_clip);
            }
        }
        // Complex path clips are replayed by the CPU into a texture, then
        // uploaded as one ordered GPU batch to preserve compositing semantics.
        if unsupported_path_clip {
            let mut framebuffer = Framebuffer::new(width, height, Color::TRANSPARENT)
                .map_err(|_| crate::gpu::GpuRenderError::AllocationFailed {
                    requested_bytes: (width as usize)
                        .saturating_mul(height as usize)
                        .saturating_mul(core::mem::size_of::<Color>()),
                })?;
            let mut renderer = DisplayListRenderer::new();
            renderer.replay(self, &mut framebuffer);
            // Transfer the CPU pixel allocation directly into the immutable
            // texture instead of copying a full frame a second time.
            let texture = Arc::new(Texture::from_framebuffer_owned(framebuffer));
            let target_bounds = Rect::new(0, 0, width, height);
            gpu_append_texture_draw(
                &texture,
                [0.0, 0.0, width as f32, height as f32],
                crate::gpu::GpuRect::new(0.0, 0.0, width as f32, height as f32),
                false,
                false,
                TextureFilter::Nearest,
                target_bounds,
                target_bounds,
                textures,
            )?;
            if !textures.is_empty() {
                gpu_record_display_list_batch(
                    batches,
                    crate::gpu::GpuDisplayListBatch::Textures {
                        start: 0,
                        count: textures.len(),
                        coverage: crate::gpu::GpuBatchCoverage::HardEdge,
                    },
                )?;
            }
            return Ok(crate::gpu::GpuColor::from(Color::TRANSPARENT));
        }

        // Pre-size the mixed replay streams from recorded command shapes.
        // Emitters still reserve fallibly for clipping and raster output whose
        // exact size depends on geometry.
        let mut rectangle_hint = 0_usize;
        let mut triangle_hint = 0_usize;
        let mut texture_hint = 0_usize;
        let mut gradient_hint = 0_usize;
        for command in &self.commands {
            let (rectangles_hint, triangles_hint, textures_hint, gradients_hint) =
                match command {
                    Command::FillRects { rectangles, .. } => (rectangles.len(), 0, 0, 0),
                    Command::Line {
                        start,
                        end,
                        antialias: false,
                        ..
                    } if start.x == end.x || start.y == end.y => (1, 0, 0, 0),
                    Command::FillPath {
                        geometry,
                        fill_rule,
                        ..
                    } if matches!(fill_rule, PathFillRule::EvenOdd | PathFillRule::NonZero)
                        || (gpu_multisampling
                            && matches!(
                                fill_rule,
                                PathFillRule::EvenOddAntialiased
                                    | PathFillRule::NonZeroAntialiased
                            )) => {
                        let points = geometry.subpaths.iter().fold(0_usize, |total, path| {
                            total.saturating_add(path.points.len())
                        });
                        (0, points.saturating_mul(2), 0, 0)
                    }
                    Command::StrokePath {
                        geometry,
                        style,
                        color,
                        antialias,
                        ..
                    } if (!*antialias || gpu_multisampling)
                        && style.width.is_finite()
                        && style.width > 0.0
                        && (style.join != crate::StrokeJoin::Miter
                            || (style.miter_limit.is_finite() && style.miter_limit >= 1.0)) =>
                    {
                        // Match the native stroke path's per-contour geometry
                        // so supported bends receive their full reservation.
                        let radius = style.width * 0.5;
                        let triangles = geometry.subpaths.iter().fold(0_usize, |total, path| {
                            if path.points.len() < 2
                                || gpu_stroke_subpath_is_degenerate(&path.points)
                            {
                                return total;
                            }
                            let count = if path.closed {
                                gpu_native_closed_stroke_triangle_count(
                                    &path.points,
                                    radius,
                                    *style,
                                    *color,
                                )
                                .unwrap_or(0)
                            } else if style.cap == StrokeCap::Round {
                                gpu_native_collinear_stroke_capsule_basis(&path.points, radius)
                                    .map_or(0, |_| gpu_round_cap_segments(radius) * 2 + 2)
                            } else if gpu_native_collinear_stroke_quad(
                                &path.points,
                                radius,
                                style.cap,
                            ).is_some() {
                                2
                            } else if color.a != u8::MAX {
                                // This is only a capacity hint. The native
                                // stroke path performs the exact tessellation
                                // once it has the persistent target workspace.
                                0
                            } else {
                                gpu_native_polyline_stroke_triangle_count(
                                    &path.points,
                                    radius,
                                    *style,
                                    *color,
                                )
                                .unwrap_or(0)
                            };
                            total.saturating_add(count)
                        });
                        (0, triangles, 0, 0)
                    }
                    Command::DrawTexture { .. } | Command::DrawTextureRegion { .. }
                    | Command::DrawText { .. } | Command::DrawShapedText { .. } => {
                        (0, 0, 1, 0)
                    }
                    Command::DrawNineSliceTexture { .. } => (0, 0, 9, 0),
                    Command::LinearGradient { .. }
                    | Command::RadialGradient { .. }
                    | Command::ConicGradient { .. } => (0, 0, 0, 1),
                    _ => (0, 0, 0, 0),
                };
            rectangle_hint = rectangle_hint.saturating_add(rectangles_hint);
            triangle_hint = triangle_hint.saturating_add(triangles_hint);
            texture_hint = texture_hint.saturating_add(textures_hint);
            gradient_hint = gradient_hint.saturating_add(gradients_hint);
        }
        let batch_hint = self.commands.len().saturating_mul(4);
        rectangles.try_reserve(rectangle_hint).map_err(|_| {
            crate::gpu::GpuRenderError::AllocationFailed {
                requested_bytes: rectangle_hint
                    .saturating_mul(core::mem::size_of::<crate::gpu::GpuRectInstance>()),
            }
        })?;
        triangles.try_reserve(triangle_hint).map_err(|_| {
            crate::gpu::GpuRenderError::AllocationFailed {
                requested_bytes: triangle_hint
                    .saturating_mul(core::mem::size_of::<crate::gpu::GpuTriangle>()),
            }
        })?;
        textures.try_reserve(texture_hint).map_err(|_| {
            crate::gpu::GpuRenderError::AllocationFailed {
                requested_bytes: texture_hint
                    .saturating_mul(core::mem::size_of::<crate::gpu::GpuTextureDraw>()),
            }
        })?;
        gradients.try_reserve(gradient_hint).map_err(|_| {
            crate::gpu::GpuRenderError::AllocationFailed {
                requested_bytes: gradient_hint
                    .saturating_mul(core::mem::size_of::<crate::gpu::GpuGradientDraw>()),
            }
        })?;
        batches.try_reserve(batch_hint).map_err(|_| {
            crate::gpu::GpuRenderError::AllocationFailed {
                requested_bytes: batch_hint
                    .saturating_mul(core::mem::size_of::<crate::gpu::GpuDisplayListBatch>()),
            }
        })?;

        let target_bounds = Rect::new(0, 0, width, height);
        let mut clear_color = Color::TRANSPARENT;

        for (command_index, command) in self.commands.iter().enumerate() {
            let gpu_path_clip = path_clip_overrides.get(command_index).copied().flatten().unwrap_or(target_bounds);
            let rectangle_start = rectangles.len();
            let triangle_start = triangles.len();
            let texture_start = textures.len();
            let gradient_start = gradients.len();
            let mut coverage = crate::gpu::GpuBatchCoverage::HardEdge;
            match command {
                Command::Clear(color) => {
                    clear_color = *color;
                    rectangles.clear();
                    triangles.clear();
                    textures.clear();
                    gradients.clear();
                    batches.clear();
                }
                Command::Line {
                    start,
                    end,
                    color,
                    antialias: false,
                    clip,
                } if start.x == end.x || start.y == end.y => {
                    let rect = if start.y == end.y {
                        if start.y < 0 || start.y as u32 >= height {
                            continue;
                        }
                        let left = start.x.min(end.x).max(0);
                        let right = start
                            .x
                            .max(end.x)
                            .min(width.saturating_sub(1).min(i32::MAX as u32) as i32);
                        if left > right {
                            continue;
                        }
                        Rect::new(
                            left as u32,
                            start.y as u32,
                            (i64::from(right) - i64::from(left) + 1) as u32,
                            1,
                        )
                    } else {
                        if start.x < 0 || start.x as u32 >= width {
                            continue;
                        }
                        let top = start.y.min(end.y).max(0);
                        let bottom = start
                            .y
                            .max(end.y)
                            .min(height.saturating_sub(1).min(i32::MAX as u32) as i32);
                        if top > bottom {
                            continue;
                        }
                        Rect::new(
                            start.x as u32,
                            top as u32,
                            1,
                            (i64::from(bottom) - i64::from(top) + 1) as u32,
                        )
                    };
                    if let Some(effective_clip) = clip.intersection(gpu_path_clip) {
                        if let Some(clipped) = rect.intersection(effective_clip) {
                            rectangles.try_reserve(1).map_err(|_| {
                                crate::gpu::GpuRenderError::AllocationFailed {
                                    requested_bytes: rectangles
                                        .len()
                                        .saturating_add(1)
                                        .saturating_mul(core::mem::size_of::<
                                            crate::gpu::GpuRectInstance,
                                        >(
                                        )),
                                }
                            })?;
                            rectangles.push(crate::gpu::GpuRectInstance::new(
                                crate::gpu::GpuRect::new(
                                    clipped.x as f32,
                                    clipped.y as f32,
                                    clipped.width as f32,
                                    clipped.height as f32,
                                ),
                                crate::gpu::GpuColor::from(*color),
                            ));
                        }
                    }
                }
                Command::Line {
                    start,
                    end,
                    color,
                    antialias,
                    clip,
                } => {
                    let Some(effective_clip) = clip.intersection(gpu_path_clip) else {
                        continue;
                    };
                    let native_multisample = *antialias
                        && gpu_multisampling
                        && gpu_append_native_antialiased_line(
                            *start,
                            *end,
                            *color,
                            effective_clip,
                            width,
                            height,
                            triangles,
                        )?;
                    if native_multisample {
                        coverage = crate::gpu::GpuBatchCoverage::GpuMultisample;
                    } else {
                        if *antialias {
                            coverage = crate::gpu::GpuBatchCoverage::CpuCoverage;
                        }
                        gpu_append_line_pixels(
                            *start,
                            *end,
                            *color,
                            *antialias,
                            effective_clip,
                            width,
                            height,
                            rectangles,
                        )?;
                    }
                }
                Command::FillRects {
                    rectangles: batch,
                    color,
                    clip,
                } => {
                    let Some(effective_clip) = clip.intersection(gpu_path_clip) else {
                        continue;
                    };
                    // Reserve the whole batch once (an upper bound: clipped-out
                    // rectangles simply leave spare capacity) instead of
                    // reserving per rectangle, and convert the color once.
                    rectangles.try_reserve(batch.len()).map_err(|_| {
                        crate::gpu::GpuRenderError::AllocationFailed {
                            requested_bytes: rectangles
                                .len()
                                .saturating_add(batch.len())
                                .saturating_mul(core::mem::size_of::<
                                    crate::gpu::GpuRectInstance,
                                >()),
                        }
                    })?;
                    let gpu_color = crate::gpu::GpuColor::from(*color);
                    for rect in batch {
                        if let Some(clipped) = rect.intersection(effective_clip) {
                            rectangles.push(crate::gpu::GpuRectInstance::new(
                                crate::gpu::GpuRect::new(
                                    clipped.x as f32,
                                    clipped.y as f32,
                                    clipped.width as f32,
                                    clipped.height as f32,
                                ),
                                gpu_color,
                            ));
                        }
                    }
                }
                Command::FillPath {
                    geometry,
                    color,
                    fill_rule,
                    clip,
                } => {
                    let Some(effective_clip) = clip.intersection(gpu_path_clip) else {
                        continue;
                    };
                    if matches!(
                        fill_rule,
                        PathFillRule::EvenOddAntialiased | PathFillRule::NonZeroAntialiased
                    ) && !gpu_multisampling
                    {
                        coverage = crate::gpu::GpuBatchCoverage::CpuCoverage;
                        // Preserve the established CPU coverage path when the
                        // adapter cannot multisample this target format.
                        gpu_append_antialiased_path(
                            geometry,
                            *fill_rule,
                            effective_clip,
                            *color,
                            width,
                            height,
                            rectangles,
                            antialias_scratch,
                        )?;
                    } else if matches!(
                        fill_rule,
                        PathFillRule::EvenOddAntialiased | PathFillRule::NonZeroAntialiased
                    ) {
                        coverage = crate::gpu::GpuBatchCoverage::GpuMultisample;
                        // 4x MSAA computes edge coverage during GPU rasterization.
                        // Keep the original fill-rule tessellation and clipping;
                        // only the coverage implementation changes.
                        let rule = match fill_rule {
                            PathFillRule::EvenOdd | PathFillRule::EvenOddAntialiased => {
                                crate::gpu_tessellation::FillRule::EvenOdd
                            }
                            PathFillRule::NonZero | PathFillRule::NonZeroAntialiased => {
                                crate::gpu_tessellation::FillRule::NonZero
                            }
                        };
                        let mesh = tessellation_scratch
                            .tessellate(geometry, rule)
                            .map_err(|error| crate::gpu::GpuRenderError::AllocationFailed {
                                requested_bytes: error.requested_bytes,
                            })?;
                        if effective_clip == target_bounds {
                            triangles.try_reserve(mesh.len()).map_err(|_| {
                                crate::gpu::GpuRenderError::AllocationFailed {
                                    requested_bytes: triangles
                                        .len()
                                        .saturating_add(mesh.len())
                                        .saturating_mul(core::mem::size_of::<
                                            crate::gpu::GpuTriangle,
                                        >()),
                                }
                            })?;
                            triangles.extend(mesh.iter().copied().map(|points| {
                                crate::gpu::GpuTriangle::new(
                                    points,
                                    crate::gpu::GpuColor::from(*color),
                                )
                            }));
                        } else {
                            gpu_append_clipped_mesh_triangles(
                                mesh,
                                effective_clip,
                                crate::gpu::GpuColor::from(*color),
                                triangles,
                            )?;
                        }
                    } else if let Some(rect) = gpu_axis_aligned_quad(geometry) {
                        let left = rect.x.max(effective_clip.x as f32);
                        let top = rect.y.max(effective_clip.y as f32);
                        let right = (rect.x + rect.width)
                            .min(effective_clip.x.saturating_add(effective_clip.width) as f32);
                        let bottom = (rect.y + rect.height)
                            .min(effective_clip.y.saturating_add(effective_clip.height) as f32);
                        if right > left && bottom > top {
                            rectangles.try_reserve(1).map_err(|_| {
                                crate::gpu::GpuRenderError::AllocationFailed {
                                    requested_bytes: rectangles
                                        .len()
                                        .saturating_add(1)
                                        .saturating_mul(core::mem::size_of::<
                                            crate::gpu::GpuRectInstance,
                                        >(
                                        )),
                                }
                            })?;
                            rectangles.push(crate::gpu::GpuRectInstance::new(
                                crate::gpu::GpuRect::new(left, top, right - left, bottom - top),
                                crate::gpu::GpuColor::from(*color),
                            ));
                        }
                    } else {
                        let rule = match fill_rule {
                            PathFillRule::EvenOdd => crate::gpu_tessellation::FillRule::EvenOdd,
                            PathFillRule::NonZero => crate::gpu_tessellation::FillRule::NonZero,
                            PathFillRule::EvenOddAntialiased | PathFillRule::NonZeroAntialiased => {
                                unreachable!()
                            }
                        };
                        let mesh = tessellation_scratch
                            .tessellate(geometry, rule)
                            .map_err(|error| crate::gpu::GpuRenderError::AllocationFailed {
                                requested_bytes: error.requested_bytes,
                            })?;
                        if effective_clip == target_bounds {
                            triangles.try_reserve(mesh.len()).map_err(|_| {
                                crate::gpu::GpuRenderError::AllocationFailed {
                                    requested_bytes: triangles
                                        .len()
                                        .saturating_add(mesh.len())
                                        .saturating_mul(core::mem::size_of::<
                                            crate::gpu::GpuTriangle,
                                        >(
                                        )),
                                }
                            })?;
                            triangles.extend(mesh.iter().copied().map(|points| {
                                crate::gpu::GpuTriangle::new(
                                    points,
                                    crate::gpu::GpuColor::from(*color),
                                )
                            }));
                        } else {
                            gpu_append_clipped_mesh_triangles(
                                mesh,
                                effective_clip,
                                crate::gpu::GpuColor::from(*color),
                                triangles,
                            )?;
                        }
                    }
                }
                Command::StrokeRect {
                    geometry,
                    color,
                    clip,
                } => {
                    let Some(effective_clip) = clip.intersection(gpu_path_clip) else {
                        continue;
                    };
                    for subpath in &geometry.subpaths {
                        let points = &subpath.points;
                        if points.len() < 2 {
                            continue;
                        }
                        // Axis-aligned outlines are emitted as non-overlapping
                        // runs: adjacent edges share corner pixels, and drawing
                        // both would blend translucent corners twice.
                        if subpath.closed && points.len() == 4 {
                            let pixel = |point: crate::Vector| {
                                Point::new(point.x.floor() as i32, point.y.floor() as i32)
                            };
                            let p = [
                                pixel(points[0]),
                                pixel(points[1]),
                                pixel(points[2]),
                                pixel(points[3]),
                            ];
                            let horizontal_first = p[0].y == p[1].y
                                && p[1].x == p[2].x
                                && p[2].y == p[3].y
                                && p[3].x == p[0].x;
                            let vertical_first = p[0].x == p[1].x
                                && p[1].y == p[2].y
                                && p[2].x == p[3].x
                                && p[3].y == p[0].y;
                            if horizontal_first || vertical_first {
                                let left = p.iter().map(|point| point.x).min().unwrap_or(0);
                                let right = p.iter().map(|point| point.x).max().unwrap_or(0);
                                let top = p.iter().map(|point| point.y).min().unwrap_or(0);
                                let bottom = p.iter().map(|point| point.y).max().unwrap_or(0);
                                let mut edges = [(Point::new(left, top), Point::new(right, top)); 4];
                                let mut count = 1;
                                if bottom > top {
                                    edges[count] =
                                        (Point::new(left, bottom), Point::new(right, bottom));
                                    count += 1;
                                }
                                if bottom - top >= 2 {
                                    edges[count] =
                                        (Point::new(left, top + 1), Point::new(left, bottom - 1));
                                    count += 1;
                                    if right > left {
                                        edges[count] = (
                                            Point::new(right, top + 1),
                                            Point::new(right, bottom - 1),
                                        );
                                        count += 1;
                                    }
                                }
                                for (start, end) in &edges[..count] {
                                    gpu_append_line_pixels(
                                        *start,
                                        *end,
                                        *color,
                                        false,
                                        effective_clip,
                                        width,
                                        height,
                                        rectangles,
                                    )?;
                                }
                                continue;
                            }
                        }
                        for index in 0..points.len().saturating_sub(1) {
                            let start = points[index];
                            let end = points[index + 1];
                            // Stroke-rectangle paths are centered on half-pixel
                            // coordinates (for example x + 0.5). Map those centers
                            // to their containing pixel; rounding would shift every
                            // untransformed one-pixel outline down/right by one pixel.
                            gpu_append_line_pixels(
                                Point::new(start.x.floor() as i32, start.y.floor() as i32),
                                Point::new(end.x.floor() as i32, end.y.floor() as i32),
                                *color,
                                false,
                                effective_clip,
                                width,
                                height,
                                rectangles,
                            )?;
                        }
                        if subpath.closed {
                            let start = points[points.len() - 1];
                            let end = points[0];
                            // The closing edge uses the same half-pixel to pixel
                            // mapping as the preceding segments.
                            gpu_append_line_pixels(
                                Point::new(start.x.floor() as i32, start.y.floor() as i32),
                                Point::new(end.x.floor() as i32, end.y.floor() as i32),
                                *color,
                                false,
                                effective_clip,
                                width,
                                height,
                                rectangles,
                            )?;
                        }
                    }
                }
                Command::DrawText { .. } | Command::DrawShapedText { .. } => {
                    // Glyph edge coverage is already stored in the CPU-rasterized
                    // atlas; do not classify these texture quads as MSAA geometry.
                    coverage = crate::gpu::GpuBatchCoverage::CpuCoverage;
                    // Adjacent text commands share one ordered glyph atlas where
                    // possible. Complex affine/fallback text retains the CPU path.
                    // The first command in a consecutive text run processes the
                    // entire run, including commands clipped fully outside the target.
                    // Visibility must not decide whether a previous text command has
                    // already been consumed, otherwise a hidden command makes the
                    // following visible commands get translated more than once.
                    let previous_is_text = command_index > 0
                        && self.commands.get(command_index - 1).is_some_and(|previous| {
                            matches!(
                                previous,
                                Command::DrawText { .. } | Command::DrawShapedText { .. }
                            )
                        });
                    if !previous_is_text {
                        let run_end = self.commands[command_index..]
                            .iter()
                            .position(|candidate| {
                                !matches!(
                                    candidate,
                                    Command::DrawText { .. } | Command::DrawShapedText { .. }
                                )
                            })
                            .map_or(self.commands.len(), |offset| command_index + offset);
                        let text_commands = &self.commands[command_index..run_end];
                        if !gpu_append_shaped_text_run(
                            text_commands,
                            gpu_path_clip,
                            target_bounds,
                            textures,
                            retained_text_texture,
                            text_texture_scratch,
                        )? {
                            gpu_append_cpu_rasterized_text_run(
                                text_commands,
                                width,
                                height,
                                gpu_path_clip,
                                target_bounds,
                                textures,
                                text_layer,
                                text_layer_dirty_bounds,
                                retained_text_texture,
                                text_texture_scratch,
                                text_stroke_scratch,
                            )?;
                        }
                    }
                }
                Command::DrawTexture {
                    texture,
                    destination,
                    transform,
                    filter,
                    clip,
                } => {
                    let Some(effective_clip) = clip.intersection(gpu_path_clip) else {
                        continue;
                    };
                    if let Some((transformed_destination, flip_x, flip_y)) =
                        gpu_axis_aligned_texture_destination(*destination, *transform)
                    {
                        gpu_append_texture_draw(
                            texture,
                            [0.0, 0.0, texture.width() as f32, texture.height() as f32],
                            transformed_destination,
                            flip_x,
                            flip_y,
                            *filter,
                            effective_clip,
                            target_bounds,
                            textures,
                        )?;
                    } else {
                        gpu_append_affine_texture_draw(
                            texture,
                            *destination,
                            *transform,
                            *filter,
                            effective_clip,
                            target_bounds,
                            textures,
                        )?;
                    }
                }
                Command::DrawTextureRegion {
                    texture,
                    source,
                    destination,
                    filter,
                    clip,
                } => {
                    let Some(effective_clip) = clip.intersection(gpu_path_clip) else {
                        continue;
                    };
                    gpu_append_texture_draw(
                        texture,
                        [source.x as f32, source.y as f32, source.width as f32, source.height as f32],
                        crate::gpu::GpuRect::new(
                            destination.x as f32,
                            destination.y as f32,
                            destination.width as f32,
                            destination.height as f32,
                        ),
                        false,
                        false,
                        *filter,
                        effective_clip,
                        target_bounds,
                        textures,
                    )?;
                }
                Command::DrawNineSliceTexture {
                    texture,
                    source,
                    destination,
                    margins,
                    filter,
                    clip,
                } => {
                    if source.width == 0
                        || source.height == 0
                        || destination.width == 0
                        || destination.height == 0
                        || source.x.checked_add(source.width).is_none_or(|right| right > texture.width())
                        || source.y.checked_add(source.height).is_none_or(|bottom| bottom > texture.height())
                        || margins.left.checked_add(margins.right).is_none_or(|sum| sum > source.width)
                        || margins.top.checked_add(margins.bottom).is_none_or(|sum| sum > source.height)
                    {
                        return Err(crate::gpu::GpuRenderError::InvalidRectangle);
                    }
                    let Some(effective_clip) = clip.intersection(gpu_path_clip) else {
                        continue;
                    };
                    let (patches, patch_count) = crate::gpu::build_nine_slice_regions(
                        *source,
                        crate::gpu::GpuRect::new(
                            destination.x as f32,
                            destination.y as f32,
                            destination.width as f32,
                            destination.height as f32,
                        ),
                        *margins,
                    );
                    for (source_x, source_y, source_width, source_height, patch_destination)
                        in patches[..patch_count].iter().copied()
                    {
                        gpu_append_texture_draw(
                            texture,
                            [source_x, source_y, source_width, source_height],
                            patch_destination,
                            false,
                            false,
                            *filter,
                            effective_clip,
                            target_bounds,
                            textures,
                        )?;
                    }
                }
                Command::LinearGradient {
                    rect,
                    start,
                    end,
                    transform,
                    gradient,
                    clip,
                } => {
                    let Some(effective_clip) = clip.intersection(gpu_path_clip) else {
                        continue;
                    };
                    let dx = end.x - start.x;
                    let dy = end.y - start.y;
                    let length_squared = dx * dx + dy * dy;
                    let native = dx.is_finite()
                        && dy.is_finite()
                        && length_squared.is_finite()
                        && gpu_append_gradient_draw(
                            *rect,
                            *transform,
                            effective_clip,
                            width,
                            height,
                            [start.x, start.y, end.x, end.y],
                            crate::gpu::GpuGradientKind::Linear,
                            gradient,
                            gradients,
                        )?;
                    if !native {
                        gpu_append_gradient_pixels(
                            *rect,
                            *transform,
                            effective_clip,
                            width,
                            height,
                            |point| {
                                let position = if length_squared <= f32::EPSILON {
                                    0.0
                                } else {
                                    (((point.x - start.x) * dx + (point.y - start.y) * dy)
                                        / length_squared)
                                        .clamp(0.0, 1.0)
                                };
                                Some(gradient.sample_raster(position))
                            },
                            rectangles,
                            antialias_scratch,
                        )?;
                    }
                }
                Command::RadialGradient {
                    rect,
                    center,
                    radius,
                    transform,
                    gradient,
                    clip,
                } => {
                    if !radius.is_finite() || *radius <= 0.0 {
                        continue;
                    }
                    let Some(effective_clip) = clip.intersection(gpu_path_clip) else {
                        continue;
                    };
                    let radius_squared = *radius * *radius;
                    let native = radius_squared.is_finite()
                        && center.x.is_finite()
                        && center.y.is_finite()
                        && gpu_append_gradient_draw(
                            *rect,
                            *transform,
                            effective_clip,
                            width,
                            height,
                            [center.x, center.y, radius_squared, 0.0],
                            crate::gpu::GpuGradientKind::Radial,
                            gradient,
                            gradients,
                        )?;
                    if !native {
                        gpu_append_gradient_pixels(
                            *rect,
                            *transform,
                            effective_clip,
                            width,
                            height,
                            |point| {
                                let dx = point.x - center.x;
                                let dy = point.y - center.y;
                                Some(gradient.sample_radial_raster(
                                    (dx * dx + dy * dy) / radius_squared,
                                ))
                            },
                            rectangles,
                            antialias_scratch,
                        )?;
                    }
                }
                Command::PushClipPath { .. } | Command::PopClipPath => {
                    // Their rectangular clip state was precomputed above and
                    // is applied to each drawable command through gpu_path_clip.
                }
                Command::ConicGradient {
                    rect,
                    center,
                    start_angle,
                    transform,
                    gradient,
                    clip,
                } => {
                    if !start_angle.is_finite() {
                        continue;
                    }
                    let Some(effective_clip) = clip.intersection(gpu_path_clip) else {
                        continue;
                    };
                    let native = center.x.is_finite()
                        && center.y.is_finite()
                        && gpu_append_gradient_draw(
                            *rect,
                            *transform,
                            effective_clip,
                            width,
                            height,
                            [center.x, center.y, *start_angle, 0.0],
                            crate::gpu::GpuGradientKind::Conic,
                            gradient,
                            gradients,
                        )?;
                    if !native {
                        gpu_append_gradient_pixels(
                            *rect,
                            *transform,
                            effective_clip,
                            width,
                            height,
                            |point| {
                                const TAU: f32 = core::f32::consts::TAU;
                                let angle = (point.y - center.y).atan2(point.x - center.x);
                                Some(gradient.sample_raster(
                                    (angle - start_angle).rem_euclid(TAU) / TAU,
                                ))
                            },
                            rectangles,
                            antialias_scratch,
                        )?;
                    }
                }
                Command::StrokePath {
                    geometry,
                    style,
                    color,
                    antialias,
                    clip,
                } => {
                    let Some(effective_clip) = clip.intersection(gpu_path_clip) else {
                        continue;
                    };
                    // The CPU stroke rasterizer applies analytic edge coverage
                    // even when a command does not request supersampling. Without
                    // target-wide MSAA, a native triangle mesh would turn those
                    // fractional edge pixels into hard edges, so retain the CPU
                    // coverage path for every stroke in single-sample mode.
                    let native_capsule = gpu_multisampling
                        && gpu_append_native_capsule_draw(
                            geometry, *style, *color, effective_clip, width, height, gradients,
                        )?;
                    let native_multisample = native_capsule
                        || (gpu_multisampling
                            && gpu_append_native_stroke_with_scratch(
                                geometry, *style, *color, false, effective_clip, width, height,
                                triangles, tessellation_scratch,
                            )?);
                    if native_multisample {
                        coverage = crate::gpu::GpuBatchCoverage::GpuMultisample;
                    } else {
                        coverage = crate::gpu::GpuBatchCoverage::CpuCoverage;
                        gpu_append_stroke_path(
                            geometry,
                            *style,
                            *color,
                            *antialias,
                            effective_clip,
                            width,
                            height,
                            rectangles,
                            antialias_scratch,
                        )?;
                    }
                }

            }

            // Most commands emit a single primitive kind; skip the empty
            // streams instead of building and discarding three batches.
            if rectangles.len() > rectangle_start {
                gpu_record_display_list_batch(
                    batches,
                    crate::gpu::GpuDisplayListBatch::Rectangles {
                        start: rectangle_start,
                        count: rectangles.len() - rectangle_start,
                        coverage,
                    },
                )?;
            }
            if triangles.len() > triangle_start {
                gpu_record_display_list_batch(
                    batches,
                    crate::gpu::GpuDisplayListBatch::Triangles {
                        start: triangle_start,
                        count: triangles.len() - triangle_start,
                        coverage,
                    },
                )?;
            }
            if textures.len() > texture_start {
                gpu_record_display_list_batch(
                    batches,
                    crate::gpu::GpuDisplayListBatch::Textures {
                        start: texture_start,
                        count: textures.len() - texture_start,
                        coverage,
                    },
                )?;
            }
            if gradients.len() > gradient_start {
                gpu_record_display_list_batch(
                    batches,
                    crate::gpu::GpuDisplayListBatch::Gradients {
                        start: gradient_start,
                        count: gradients.len() - gradient_start,
                        coverage,
                    },
                )?;
            }
        }

        Ok(crate::gpu::GpuColor::from(clear_color))
    }

    #[cfg(feature = "gpu-wgpu")]
    #[allow(dead_code)]
    pub(crate) fn gpu_rect_instances_into(
        &self,
        width: u32,
        height: u32,
        rectangles: &mut Vec<crate::gpu::GpuRectInstance>,
        antialias_scratch: &mut GpuAntialiasScratch,
    ) -> Result<crate::gpu::GpuColor, crate::gpu::GpuRenderError> {
        rectangles.clear();
        let target_bounds = Rect::new(0, 0, width, height);
        let mut clear_color = Color::TRANSPARENT;
        antialias_scratch.coverage_rectangles.clear();
        antialias_scratch.active_runs.clear();
        antialias_scratch.next_runs.clear();

        for command in &self.commands {
            match command {
                Command::Clear(color) => {
                    // A clear discards every earlier drawing command.
                    clear_color = *color;
                    rectangles.clear();
                }
                Command::Line {
                    start,
                    end,
                    color,
                    antialias: false,
                    clip,
                } if start.x == end.x || start.y == end.y => {
                    let rect = if start.y == end.y {
                        if start.y < 0 || start.y as u32 >= height {
                            continue;
                        }
                        let left = start.x.min(end.x).max(0);
                        let right = start
                            .x
                            .max(end.x)
                            .min(width.saturating_sub(1).min(i32::MAX as u32) as i32);
                        if left > right {
                            continue;
                        }
                        Rect::new(
                            left as u32,
                            start.y as u32,
                            (i64::from(right) - i64::from(left) + 1) as u32,
                            1,
                        )
                    } else {
                        if start.x < 0 || start.x as u32 >= width {
                            continue;
                        }
                        let top = start.y.min(end.y).max(0);
                        let bottom = start
                            .y
                            .max(end.y)
                            .min(height.saturating_sub(1).min(i32::MAX as u32) as i32);
                        if top > bottom {
                            continue;
                        }
                        Rect::new(
                            start.x as u32,
                            top as u32,
                            1,
                            (i64::from(bottom) - i64::from(top) + 1) as u32,
                        )
                    };
                    let Some(effective_clip) = clip.intersection(target_bounds) else {
                        continue;
                    };
                    if let Some(clipped) = rect.intersection(effective_clip) {
                        rectangles.try_reserve(1).map_err(|_| {
                            crate::gpu::GpuRenderError::AllocationFailed {
                                requested_bytes: rectangles.len().saturating_add(1).saturating_mul(
                                    core::mem::size_of::<crate::gpu::GpuRectInstance>(),
                                ),
                            }
                        })?;
                        rectangles.push(crate::gpu::GpuRectInstance::new(
                            crate::gpu::GpuRect::new(
                                clipped.x as f32,
                                clipped.y as f32,
                                clipped.width as f32,
                                clipped.height as f32,
                            ),
                            crate::gpu::GpuColor::from(*color),
                        ));
                    }
                }
                Command::Line { .. } => {
                    return Err(crate::gpu::GpuRenderError::UnsupportedDisplayListCommand);
                }
                Command::FillPath {
                    geometry,
                    color,
                    fill_rule,
                    clip,
                } => {
                    let Some(effective_clip) = clip.intersection(target_bounds) else {
                        continue;
                    };
                    if matches!(
                        fill_rule,
                        PathFillRule::EvenOddAntialiased | PathFillRule::NonZeroAntialiased
                    ) {
                        gpu_append_antialiased_path(
                            geometry,
                            *fill_rule,
                            effective_clip,
                            *color,
                            width,
                            height,
                            rectangles,
                            antialias_scratch,
                        )?;
                    } else if let Some(rect) = gpu_axis_aligned_quad(geometry) {
                        let left = rect.x.max(effective_clip.x as f32);
                        let top = rect.y.max(effective_clip.y as f32);
                        let right = (rect.x + rect.width)
                            .min(effective_clip.x.saturating_add(effective_clip.width) as f32);
                        let bottom = (rect.y + rect.height)
                            .min(effective_clip.y.saturating_add(effective_clip.height) as f32);
                        if right > left && bottom > top {
                            rectangles.try_reserve(1).map_err(|_| {
                                crate::gpu::GpuRenderError::AllocationFailed {
                                    requested_bytes: rectangles
                                        .len()
                                        .saturating_add(1)
                                        .saturating_mul(core::mem::size_of::<
                                            crate::gpu::GpuRectInstance,
                                        >(
                                        )),
                                }
                            })?;
                            rectangles.push(crate::gpu::GpuRectInstance::new(
                                crate::gpu::GpuRect::new(left, top, right - left, bottom - top),
                                crate::gpu::GpuColor::from(*color),
                            ));
                        }
                    } else {
                        gpu_append_path_scanlines(
                            geometry,
                            *fill_rule,
                            effective_clip,
                            *color,
                            rectangles,
                            antialias_scratch,
                        )?;
                    }
                }
                Command::FillRects {
                    rectangles: batch,
                    color,
                    clip,
                } => {
                    let Some(effective_clip) = clip.intersection(target_bounds) else {
                        continue;
                    };
                    for rect in batch {
                        let Some(clipped) = rect.intersection(effective_clip) else {
                            continue;
                        };
                        rectangles.try_reserve(1).map_err(|_| {
                            crate::gpu::GpuRenderError::AllocationFailed {
                                requested_bytes: rectangles.len().saturating_add(1).saturating_mul(
                                    core::mem::size_of::<crate::gpu::GpuRectInstance>(),
                                ),
                            }
                        })?;
                        rectangles.push(crate::gpu::GpuRectInstance::new(
                            crate::gpu::GpuRect::new(
                                clipped.x as f32,
                                clipped.y as f32,
                                clipped.width as f32,
                                clipped.height as f32,
                            ),
                            crate::gpu::GpuColor::from(*color),
                        ));
                    }
                }
                Command::StrokePath {
                    geometry,
                    style,
                    color,
                    antialias,
                    clip,
                } => {
                    let Some(effective_clip) = clip.intersection(target_bounds) else {
                        continue;
                    };
                    gpu_append_stroke_path(
                        geometry,
                        *style,
                        *color,
                        *antialias,
                        effective_clip,
                        width,
                        height,
                        rectangles,
                        antialias_scratch,
                    )?;
                }
                _ => return Err(crate::gpu::GpuRenderError::UnsupportedDisplayListCommand),
            }
        }

        Ok(crate::gpu::GpuColor::from(clear_color))
    }

    #[cfg(all(feature = "gpu-wgpu", test))]
    pub(crate) fn gpu_rect_instances(
        &self,
        width: u32,
        height: u32,
    ) -> Result<(crate::gpu::GpuColor, Vec<crate::gpu::GpuRectInstance>), crate::gpu::GpuRenderError>
    {
        let mut rectangles = Vec::new();
        let mut scratch = GpuAntialiasScratch::default();
        let clear = self.gpu_rect_instances_into(width, height, &mut rectangles, &mut scratch)?;
        Ok((clear, rectangles))
    }

    #[cfg(feature = "gpu-wgpu")]
    #[allow(dead_code)]
    pub(crate) fn gpu_triangles(
        &self,
        width: u32,
        height: u32,
    ) -> Result<(crate::gpu::GpuColor, Vec<crate::gpu::GpuTriangle>), crate::gpu::GpuRenderError>
    {
        let mut triangles = Vec::new();
        let clear_color = self.gpu_triangles_into(width, height, &mut triangles)?;
        Ok((clear_color, triangles))
    }

    #[cfg(feature = "gpu-wgpu")]
    #[allow(dead_code)]
    pub(crate) fn gpu_triangles_into(
        &self,
        width: u32,
        height: u32,
        triangles: &mut Vec<crate::gpu::GpuTriangle>,
    ) -> Result<crate::gpu::GpuColor, crate::gpu::GpuRenderError> {
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = GpuAntialiasScratch::default();
        self.gpu_triangles_into_with_scratch(
            width,
            height,
            triangles,
            &mut tessellation_scratch,
            &mut antialias_scratch,
        )
    }

    #[cfg(feature = "gpu-wgpu")]
    #[allow(dead_code)]
    pub(crate) fn gpu_triangles_into_with_scratch(
        &self,
        width: u32,
        height: u32,
        triangles: &mut Vec<crate::gpu::GpuTriangle>,
        tessellation_scratch: &mut crate::gpu_tessellation::TessellationScratch,
        antialias_scratch: &mut GpuAntialiasScratch,
    ) -> Result<crate::gpu::GpuColor, crate::gpu::GpuRenderError> {
        let target_bounds = Rect::new(0, 0, width, height);
        let mut clear_color = Color::TRANSPARENT;
        triangles.clear();

        for command in &self.commands {
            match command {
                Command::Clear(color) => {
                    clear_color = *color;
                    triangles.clear();
                }
                Command::Line {
                    start,
                    end,
                    color,
                    antialias: false,
                    clip,
                } if start.x == end.x || start.y == end.y => {
                    let rect = if start.y == end.y {
                        if start.y < 0 || start.y as u32 >= height {
                            continue;
                        }
                        let left = start.x.min(end.x).max(0);
                        let right = start
                            .x
                            .max(end.x)
                            .min(width.saturating_sub(1).min(i32::MAX as u32) as i32);
                        if left > right {
                            continue;
                        }
                        Rect::new(
                            left as u32,
                            start.y as u32,
                            (i64::from(right) - i64::from(left) + 1) as u32,
                            1,
                        )
                    } else {
                        if start.x < 0 || start.x as u32 >= width {
                            continue;
                        }
                        let top = start.y.min(end.y).max(0);
                        let bottom = start
                            .y
                            .max(end.y)
                            .min(height.saturating_sub(1).min(i32::MAX as u32) as i32);
                        if top > bottom {
                            continue;
                        }
                        Rect::new(
                            start.x as u32,
                            top as u32,
                            1,
                            (i64::from(bottom) - i64::from(top) + 1) as u32,
                        )
                    };
                    let Some(effective_clip) = clip.intersection(target_bounds) else {
                        continue;
                    };
                    if let Some(clipped) = rect.intersection(effective_clip) {
                        gpu_append_rect_triangles(
                            crate::gpu::GpuRect::new(
                                clipped.x as f32,
                                clipped.y as f32,
                                clipped.width as f32,
                                clipped.height as f32,
                            ),
                            crate::gpu::GpuColor::from(*color),
                            triangles,
                        )?;
                    }
                }
                Command::Line { .. } => {
                    return Err(crate::gpu::GpuRenderError::UnsupportedDisplayListCommand);
                }
                Command::FillPath {
                    geometry,
                    color,
                    fill_rule,
                    clip,
                } => {
                    let Some(effective_clip) = clip.intersection(target_bounds) else {
                        continue;
                    };
                    let gpu_color = crate::gpu::GpuColor::from(*color);
                    if matches!(
                        fill_rule,
                        PathFillRule::EvenOddAntialiased | PathFillRule::NonZeroAntialiased
                    ) {
                        let mut coverage =
                            core::mem::take(&mut antialias_scratch.coverage_rectangles);
                        coverage.clear();
                        let result = (|| {
                            gpu_append_antialiased_path(
                                geometry,
                                *fill_rule,
                                effective_clip,
                                *color,
                                width,
                                height,
                                &mut coverage,
                                antialias_scratch,
                            )?;
                            for rectangle in &coverage {
                                gpu_append_rect_triangles(
                                    rectangle.rect,
                                    rectangle.color,
                                    triangles,
                                )?;
                            }
                            Ok(())
                        })();
                        antialias_scratch.coverage_rectangles = coverage;
                        result?;
                    } else if let Some(rect) = gpu_axis_aligned_quad(geometry) {
                        let left = rect.x.max(effective_clip.x as f32);
                        let top = rect.y.max(effective_clip.y as f32);
                        let right = (rect.x + rect.width)
                            .min(effective_clip.x.saturating_add(effective_clip.width) as f32);
                        let bottom = (rect.y + rect.height)
                            .min(effective_clip.y.saturating_add(effective_clip.height) as f32);
                        if right > left && bottom > top {
                            gpu_append_rect_triangles(
                                crate::gpu::GpuRect::new(left, top, right - left, bottom - top),
                                gpu_color,
                                triangles,
                            )?;
                        }
                    } else {
                        let rule = match fill_rule {
                            PathFillRule::EvenOdd => crate::gpu_tessellation::FillRule::EvenOdd,
                            PathFillRule::NonZero => crate::gpu_tessellation::FillRule::NonZero,
                            PathFillRule::EvenOddAntialiased | PathFillRule::NonZeroAntialiased => {
                                unreachable!()
                            }
                        };
                        let mesh =
                            tessellation_scratch
                                .tessellate(geometry, rule)
                                .map_err(|error| crate::gpu::GpuRenderError::AllocationFailed {
                                    requested_bytes: error.requested_bytes,
                                })?;
                        if effective_clip == target_bounds {
                            triangles.try_reserve(mesh.len()).map_err(|_| {
                                crate::gpu::GpuRenderError::AllocationFailed {
                                    requested_bytes: triangles
                                        .len()
                                        .saturating_add(mesh.len())
                                        .saturating_mul(core::mem::size_of::<
                                            crate::gpu::GpuTriangle,
                                        >(
                                        )),
                                }
                            })?;
                            triangles.extend(
                                mesh.iter()
                                    .copied()
                                    .map(|points| crate::gpu::GpuTriangle::new(points, gpu_color)),
                            );
                        } else {
                            gpu_append_clipped_mesh_triangles(
                                mesh,
                                effective_clip,
                                gpu_color,
                                triangles,
                            )?;
                        }
                    }
                }
                Command::FillRects {
                    rectangles: batch,
                    color,
                    clip,
                } => {
                    let Some(effective_clip) = clip.intersection(target_bounds) else {
                        continue;
                    };
                    let gpu_color = crate::gpu::GpuColor::from(*color);
                    for rect in batch {
                        if let Some(clipped) = rect.intersection(effective_clip) {
                            gpu_append_rect_triangles(
                                crate::gpu::GpuRect::new(
                                    clipped.x as f32,
                                    clipped.y as f32,
                                    clipped.width as f32,
                                    clipped.height as f32,
                                ),
                                gpu_color,
                                triangles,
                            )?;
                        }
                    }
                }
                _ => return Err(crate::gpu::GpuRenderError::UnsupportedDisplayListCommand),
            }
        }

        Ok(crate::gpu::GpuColor::from(clear_color))
    }

    fn active_clip(&self) -> Option<Rect> {
        match self.clips.last().copied() {
            Some(clip) if clip.width == 0 || clip.height == 0 => None,
            Some(clip) => Some(clip),
            None => Some(Rect::new(0, 0, u32::MAX, u32::MAX)),
        }
    }
}

/// Emits supported non-antialiased strokes as native GPU triangles.
///
/// Open collinear strokes support all cap styles; opaque open polylines support
/// butt caps and native joins, while simple translucent polylines use one
/// tessellated union mesh. Simple opaque closed contours support native joins.
/// Unsupported geometry, and antialiasing without multisampling, retain the
/// coverage-rasterizer fallback.
#[cfg(feature = "gpu-wgpu")]
#[allow(dead_code, clippy::too_many_arguments)]
fn gpu_append_native_stroke(
    geometry: &FlattenedPath,
    style: StrokeStyle,
    color: Color,
    antialias: bool,
    clip: Rect,
    width: u32,
    height: u32,
    output: &mut Vec<crate::gpu::GpuTriangle>,
) -> Result<bool, crate::gpu::GpuRenderError> {
    let mut scratch = crate::gpu_tessellation::TessellationScratch::default();
    gpu_append_native_stroke_with_scratch(
        geometry,
        style,
        color,
        antialias,
        clip,
        width,
        height,
        output,
        &mut scratch,
    )
}

#[cfg(feature = "gpu-wgpu")]
const GPU_NATIVE_CAPSULE_MAX_SEGMENTS: usize = 4096;

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)]
fn gpu_append_native_capsule_draw(
    geometry: &FlattenedPath,
    style: StrokeStyle,
    color: Color,
    clip: Rect,
    width: u32,
    height: u32,
    output: &mut Vec<crate::gpu::GpuGradientDraw>,
) -> Result<bool, crate::gpu::GpuRenderError> {
    if !style.width.is_finite()
        || style.width <= 0.0
        || color.a == 0
        || geometry.subpaths.is_empty()
    {
        return Ok(false);
    }

    let radius = style.width * 0.5;
    let mut segments = Vec::new();
    let mut segment_capacity = 0_usize;

    // Bound per-command expansion before reserving memory. The analytic path
    // deliberately falls back for unusually large paths rather than creating
    // an unbounded number of GPU instances.
    for subpath in &geometry.subpaths {
        if subpath.points.len() < 2 || gpu_stroke_subpath_is_degenerate(&subpath.points) {
            continue;
        }
        let count = if subpath.closed {
            if subpath.points.len() < 3 {
                return Ok(false);
            }
            subpath.points.len()
        } else {
            subpath.points.len() - 1
        };
        segment_capacity = match segment_capacity.checked_add(count) {
            Some(value) if value <= GPU_NATIVE_CAPSULE_MAX_SEGMENTS => value,
            _ => return Ok(false),
        };
    }
    if segment_capacity == 0 {
        return Ok(false);
    }
    segments.try_reserve(segment_capacity).map_err(|_| {
        crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: segment_capacity
                .saturating_mul(core::mem::size_of::<(crate::Vector, crate::Vector)>()),
        }
    })?;

    for subpath in &geometry.subpaths {
        if subpath.points.len() < 2 || gpu_stroke_subpath_is_degenerate(&subpath.points) {
            continue;
        }

        // A straight open contour is represented by one capsule regardless
        // of how many collinear points it contains.
        if !subpath.closed {
            if let Some((start, end, _, _)) =
                gpu_native_collinear_stroke_capsule_basis(&subpath.points, radius)
            {
                if style.cap != StrokeCap::Round {
                    return Ok(false);
                }
                segments.push((start, end));
                continue;
            }
        }

        // A union of round-capped segment capsules is exactly a round-join
        // stroke for opaque geometry. Restrict this expansion to round joins;
        // miter/bevel joins and translucent overlaps keep the CPU reference.
        if style.join != crate::StrokeJoin::Round
            || (!subpath.closed && style.cap != StrokeCap::Round)
        {
            return Ok(false);
        }

        let point_count = subpath.points.len();
        let edge_count = if subpath.closed {
            point_count
        } else {
            point_count - 1
        };
        for index in 0..edge_count {
            let start = subpath.points[index];
            let end = subpath.points[(index + 1) % point_count];
            if gpu_native_collinear_stroke_capsule_basis(&[start, end], radius).is_none() {
                return Ok(false);
            }
            segments.push((start, end));
        }
    }

    // Drawing multiple overlapping capsules with alpha blending would apply
    // the same stroke color more than once at joins/intersections. Preserve
    // exact source-over semantics by limiting translucent commands to one
    // analytic capsule; all other cases use the CPU coverage fallback.
    if segments.is_empty() || (segments.len() > 1 && color.a != u8::MAX) {
        return Ok(false);
    }

    let target_bounds = Rect::new(0, 0, width, height);
    let Some(effective_clip) = clip.intersection(target_bounds) else {
        return Ok(true);
    };

    let lookup: std::sync::Arc<[Color]> = std::sync::Arc::from(vec![color]);
    output.try_reserve(segments.len()).map_err(|_| {
        crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: output
                .len()
                .saturating_add(segments.len())
                .saturating_mul(core::mem::size_of::<crate::gpu::GpuGradientDraw>()),
        }
    })?;

    for (start, end) in segments {
        gpu_append_native_capsule_segment(
            start,
            end,
            radius,
            effective_clip,
            width,
            height,
            &lookup,
            output,
        )?;
    }
    Ok(true)
}

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)]
fn gpu_append_native_capsule_segment(
    start: crate::Vector,
    end: crate::Vector,
    radius: f32,
    clip: Rect,
    width: u32,
    height: u32,
    lookup: &std::sync::Arc<[Color]>,
    output: &mut Vec<crate::gpu::GpuGradientDraw>,
) -> Result<(), crate::gpu::GpuRenderError> {
    let left = start.x.min(end.x) - radius;
    let top = start.y.min(end.y) - radius;
    let right = start.x.max(end.x) + radius;
    let bottom = start.y.max(end.y) + radius;
    let local_width = right - left;
    let local_height = bottom - top;
    if ![left, top, right, bottom, local_width, local_height]
        .into_iter()
        .all(f32::is_finite)
        || local_width <= 0.0
        || local_height <= 0.0
    {
        return Err(crate::gpu::GpuRenderError::InvalidRectangle);
    }

    let clip_right = clip.x.saturating_add(clip.width).min(width);
    let clip_bottom = clip.y.saturating_add(clip.height).min(height);
    let draw_left = left.floor().max(clip.x as f32).min(clip_right as f32);
    let draw_top = top.floor().max(clip.y as f32).min(clip_bottom as f32);
    let draw_right = right.ceil().max(clip.x as f32).min(clip_right as f32);
    let draw_bottom = bottom.ceil().max(clip.y as f32).min(clip_bottom as f32);
    if draw_right <= draw_left || draw_bottom <= draw_top {
        return Ok(());
    }

    output.push(crate::gpu::GpuGradientDraw {
        destination: crate::gpu::GpuRect::new(
            draw_left,
            draw_top,
            draw_right - draw_left,
            draw_bottom - draw_top,
        ),
        inverse_transform: Transform2D::IDENTITY,
        local_rect: [left, top, local_width, local_height],
        params: [start.x, start.y, end.x, end.y],
        kind: crate::gpu::GpuGradientKind::Capsule,
        lookup: lookup.clone(),
    });
    Ok(())
}

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)]
fn gpu_append_native_stroke_with_scratch(
    geometry: &FlattenedPath,
    style: StrokeStyle,
    color: Color,
    antialias: bool,
    clip: Rect,
    width: u32,
    height: u32,
    output: &mut Vec<crate::gpu::GpuTriangle>,
    tessellation_scratch: &mut crate::gpu_tessellation::TessellationScratch,
) -> Result<bool, crate::gpu::GpuRenderError> {
    if color.a == 0 || width == 0 || height == 0 || geometry.subpaths.is_empty() {
        return Ok(true);
    }
    let target_bounds = Rect::new(0, 0, width, height);
    let Some(effective_clip) = clip.intersection(target_bounds) else {
        return Ok(true);
    };
    if antialias
        || !matches!(
            style.cap,
            StrokeCap::Butt | StrokeCap::Square | StrokeCap::Round
        )
        || !style.width.is_finite()
        || style.width <= 0.0
        || (style.join == crate::StrokeJoin::Miter
            && (!style.miter_limit.is_finite() || style.miter_limit < 1.0))
    {
        return Ok(false);
    }

    let radius = style.width * 0.5;
    let output_start = output.len();
    let gpu_color = crate::gpu::GpuColor::from(color);
    let mut triangle_count = 0_usize;
    let mut drawable_subpaths = 0_usize;
    // Validate opaque subpaths before emitting them. Translucent polyline meshes
    // are emitted during this pass so their tessellation is performed only once;
    // any later unsupported subpath rolls the provisional output back.
    // Empty and zero-length contours have no visible geometry for these caps.
    for subpath in &geometry.subpaths {
        if subpath.points.len() < 2 || gpu_stroke_subpath_is_degenerate(&subpath.points) {
            continue;
        }
        let subpath_triangles = if subpath.closed {
            let triangles =
                gpu_native_closed_stroke_triangle_count(&subpath.points, radius, style, color);
            let Some(triangles) = triangles else {
                output.truncate(output_start);
                return Ok(false);
            };
            triangles
        } else if style.cap == StrokeCap::Round
            && gpu_native_collinear_stroke_capsule_basis(&subpath.points, radius).is_some()
        {
            gpu_round_cap_segments(radius) * 2 + 2
        } else if style.cap != StrokeCap::Round
            && gpu_native_collinear_stroke_quad(&subpath.points, radius, style.cap).is_some()
        {
            2
        } else if color.a != u8::MAX {
            if !gpu_append_native_translucent_polyline_stroke(
                &subpath.points,
                radius,
                style,
                effective_clip,
                target_bounds,
                gpu_color,
                output,
                tessellation_scratch,
            )? {
                output.truncate(output_start);
                return Ok(false);
            }
            0
        } else {
            // Opaque polylines are validated and emitted in one pass, so each
            // segment quad and bend is computed once; failure rolls back.
            if !gpu_try_append_native_polyline_stroke(
                &subpath.points,
                radius,
                style,
                effective_clip,
                target_bounds,
                gpu_color,
                output,
            )? {
                output.truncate(output_start);
                return Ok(false);
            }
            0
        };
        drawable_subpaths = drawable_subpaths.checked_add(1).ok_or(
            crate::gpu::GpuRenderError::AllocationFailed {
                requested_bytes: usize::MAX,
            },
        )?;
        triangle_count = triangle_count.checked_add(subpath_triangles).ok_or(
            crate::gpu::GpuRenderError::AllocationFailed {
                requested_bytes: usize::MAX,
            },
        )?;
    }
    if drawable_subpaths == 0 {
        return Ok(true);
    }

    let maximum_output = if effective_clip == target_bounds {
        triangle_count
    } else {
        triangle_count
            .checked_mul(5)
            .ok_or(crate::gpu::GpuRenderError::AllocationFailed {
                requested_bytes: usize::MAX,
            })?
    };
    output.try_reserve(maximum_output).map_err(|_| {
        crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: output
                .len()
                .saturating_add(maximum_output)
                .saturating_mul(core::mem::size_of::<crate::gpu::GpuTriangle>()),
        }
    })?;

    for subpath in &geometry.subpaths {
        if subpath.points.len() < 2 || gpu_stroke_subpath_is_degenerate(&subpath.points) {
            continue;
        }
        if subpath.closed {
            gpu_append_native_closed_stroke(
                &subpath.points,
                radius,
                style,
                gpu_color,
                effective_clip,
                target_bounds,
                output,
            )?;
        } else if !(style.cap == StrokeCap::Round
            && gpu_native_collinear_stroke_capsule_basis(&subpath.points, radius).is_some())
            && !(style.cap != StrokeCap::Round
                && gpu_native_collinear_stroke_quad(&subpath.points, radius, style.cap).is_some())
        {
            // Non-collinear polylines (opaque or translucent) were validated
            // and emitted during preflight so their geometry is built once.
            continue;
        } else if style.cap == StrokeCap::Round {
            if let Some((start, end, unit_x, unit_y)) =
                gpu_native_collinear_stroke_capsule_basis(&subpath.points, radius)
            {
                gpu_append_native_round_capsule(
                    start,
                    end,
                    unit_x,
                    unit_y,
                    radius,
                    effective_clip,
                    target_bounds,
                    gpu_color,
                    output,
                )?;
            }
        } else if let Some([a, b, c, d]) =
            gpu_native_collinear_stroke_quad(&subpath.points, radius, style.cap)
        {
            if effective_clip == target_bounds {
                output.push(crate::gpu::GpuTriangle::new([a, b, c], gpu_color));
                output.push(crate::gpu::GpuTriangle::new([c, b, d], gpu_color));
            } else {
                let mesh = [[a, b, c], [c, b, d]];
                gpu_append_clipped_mesh_triangles(&mesh, effective_clip, gpu_color, output)?;
            }
        }
    }
    Ok(true)
}

/// Counts a simple closed opaque contour mesh. Self-intersections and
/// degenerate edges deliberately retain the established coverage fallback.
#[cfg(feature = "gpu-wgpu")]
const GPU_NATIVE_CLOSED_STROKE_MAX_SEGMENTS: usize = 4096;

#[cfg(feature = "gpu-wgpu")]
fn gpu_native_closed_stroke_triangle_count(
    points: &[crate::Vector],
    radius: f32,
    style: StrokeStyle,
    color: Color,
) -> Option<usize> {
    let count = points.len();
    if !(3..=GPU_NATIVE_CLOSED_STROKE_MAX_SEGMENTS).contains(&count)
        || !radius.is_finite()
        || radius <= 0.0
        || color.a != u8::MAX
    {
        return None;
    }
    let mut triangles = count.checked_mul(2)?;
    let join_style = StrokeStyle::new(style.width)
        .with_join(style.join)
        .with_miter_limit(style.miter_limit);
    for index in 0..count {
        let next = (index + 1) % count;
        gpu_native_collinear_stroke_quad(&[points[index], points[next]], radius, StrokeCap::Butt)?;
    }
    if gpu_closed_contour_self_intersects(points) {
        return None;
    }
    for index in 0..count {
        let previous = (index + count - 1) % count;
        let next = (index + 1) % count;
        let bend_points = [points[previous], points[index], points[next]];
        if let Some(bend) = gpu_native_single_bend_stroke(&bend_points, radius, join_style, color) {
            triangles = triangles.checked_add(bend.triangle_count.checked_sub(4)?)?;
        } else if !gpu_native_straight_stroke_triplet(&bend_points) {
            return None;
        }
    }
    Some(triangles)
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_closed_contour_self_intersects(points: &[crate::Vector]) -> bool {
    let count = points.len();
    for first in 0..count {
        let first_next = (first + 1) % count;
        for second in first + 1..count {
            let second_next = (second + 1) % count;
            if first_next == second || second_next == first {
                continue;
            }
            if gpu_stroke_segments_intersect(
                points[first],
                points[first_next],
                points[second],
                points[second_next],
            ) {
                return true;
            }
        }
    }
    false
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_stroke_segments_intersect(
    a: crate::Vector,
    b: crate::Vector,
    c: crate::Vector,
    d: crate::Vector,
) -> bool {
    if a.x.max(b.x) < c.x.min(d.x)
        || c.x.max(d.x) < a.x.min(b.x)
        || a.y.max(b.y) < c.y.min(d.y)
        || c.y.max(d.y) < a.y.min(b.y)
    {
        return false;
    }
    let cross = |origin: crate::Vector, end: crate::Vector, point: crate::Vector| {
        (end.x - origin.x).mul_add(
            point.y - origin.y,
            -(end.y - origin.y) * (point.x - origin.x),
        )
    };
    let ab_c = cross(a, b, c);
    let ab_d = cross(a, b, d);
    let cd_a = cross(c, d, a);
    let cd_b = cross(c, d, b);
    if ![ab_c, ab_d, cd_a, cd_b]
        .iter()
        .all(|value| value.is_finite())
    {
        return true;
    }
    let scale = [
        (b.x - a.x).abs(),
        (b.y - a.y).abs(),
        (d.x - c.x).abs(),
        (d.y - c.y).abs(),
    ]
    .into_iter()
    .fold(1.0_f32, f32::max);
    let cross_epsilon = 1.0e-6 * scale * scale;
    let coordinate_epsilon = 1.0e-6 * scale;
    let opposite = |first: f32, second: f32| {
        (first > cross_epsilon && second < -cross_epsilon)
            || (first < -cross_epsilon && second > cross_epsilon)
    };
    if opposite(ab_c, ab_d) && opposite(cd_a, cd_b) {
        return true;
    }
    let on_segment = |start: crate::Vector, end: crate::Vector, point: crate::Vector| {
        point.x >= start.x.min(end.x) - coordinate_epsilon
            && point.x <= start.x.max(end.x) + coordinate_epsilon
            && point.y >= start.y.min(end.y) - coordinate_epsilon
            && point.y <= start.y.max(end.y) + coordinate_epsilon
    };
    (ab_c.abs() <= cross_epsilon && on_segment(a, b, c))
        || (ab_d.abs() <= cross_epsilon && on_segment(a, b, d))
        || (cd_a.abs() <= cross_epsilon && on_segment(c, d, a))
        || (cd_b.abs() <= cross_epsilon && on_segment(c, d, b))
}

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)]
fn gpu_append_native_closed_stroke(
    points: &[crate::Vector],
    radius: f32,
    style: StrokeStyle,
    color: crate::gpu::GpuColor,
    clip: Rect,
    target_bounds: Rect,
    output: &mut Vec<crate::gpu::GpuTriangle>,
) -> Result<(), crate::gpu::GpuRenderError> {
    let count = points.len();
    let join_style = StrokeStyle::new(radius * 2.0)
        .with_join(style.join)
        .with_miter_limit(style.miter_limit);
    for index in 0..count {
        let next = (index + 1) % count;
        let Some([a, b, c, d]) = gpu_native_collinear_stroke_quad(
            &[points[index], points[next]],
            radius,
            StrokeCap::Butt,
        ) else {
            unreachable!("all closed contour edges were validated before appending");
        };
        let mesh = [[a, b, c], [c, b, d]];
        if clip == target_bounds {
            output.push(crate::gpu::GpuTriangle::new(mesh[0], color));
            output.push(crate::gpu::GpuTriangle::new(mesh[1], color));
        } else {
            gpu_append_clipped_mesh_triangles(&mesh, clip, color, output)?;
        }
    }
    for index in 0..count {
        let previous = (index + count - 1) % count;
        let next = (index + 1) % count;
        let bend_points = [points[previous], points[index], points[next]];
        if let Some(bend) =
            gpu_native_single_bend_stroke(&bend_points, radius, join_style, Color::WHITE)
        {
            gpu_append_native_bend_stroke(&bend_points, bend, clip, target_bounds, color, output)?;
        }
    }
    Ok(())
}

/// Counts an opaque open polyline mesh with one triangle pair per segment,
/// native joins, and optional round-cap fans. Straight subdivisions are allowed;
/// reversals and degenerate segments retain the coverage-rasterizer fallback.
#[cfg(feature = "gpu-wgpu")]
fn gpu_native_polyline_stroke_triangle_count(
    points: &[crate::Vector],
    radius: f32,
    style: StrokeStyle,
    color: Color,
) -> Option<usize> {
    let mut scratch = crate::gpu_tessellation::TessellationScratch::default();
    gpu_native_polyline_stroke_triangle_count_with_scratch(
        points,
        radius,
        style,
        color,
        &mut scratch,
    )
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_native_polyline_stroke_triangle_count_with_scratch(
    points: &[crate::Vector],
    radius: f32,
    style: StrokeStyle,
    color: Color,
    scratch: &mut crate::gpu_tessellation::TessellationScratch,
) -> Option<usize> {
    if points.len() < 3 || !radius.is_finite() || radius <= 0.0 {
        return None;
    }
    if color.a != u8::MAX {
        return gpu_with_native_translucent_polyline_mesh(points, radius, style, scratch, |mesh| {
            mesh.len()
        });
    }
    let mut triangles = points.len().checked_sub(1)?.checked_mul(2)?;
    let last_segment = points.len() - 2;
    let square_extension = if style.cap == StrokeCap::Square {
        radius
    } else {
        0.0
    };
    for (index, segment) in points.windows(2).enumerate() {
        let start_extension = if index == 0 { square_extension } else { 0.0 };
        let end_extension = if index == last_segment {
            square_extension
        } else {
            0.0
        };
        gpu_native_polyline_segment_quad(segment, radius, start_extension, end_extension)?;
    }
    if style.cap == StrokeCap::Round
        && (!gpu_native_round_cap_bounds_are_finite(points[0], radius)
            || !gpu_native_round_cap_bounds_are_finite(*points.last()?, radius))
    {
        return None;
    }
    let join_style = StrokeStyle::new(style.width)
        .with_join(style.join)
        .with_miter_limit(style.miter_limit);
    for bend_points in points.windows(3) {
        if let Some(bend) = gpu_native_single_bend_stroke(bend_points, radius, join_style, color) {
            triangles = triangles.checked_add(bend.triangle_count.checked_sub(4)?)?;
        } else if !gpu_native_straight_stroke_triplet(bend_points) {
            return None;
        }
    }
    if style.cap == StrokeCap::Round {
        triangles = triangles.checked_add(gpu_round_cap_segments(radius).checked_mul(2)?)?;
    }
    Some(triangles)
}

/// Builds one non-overlapping mesh for a simple translucent open stroke.
///
/// The outline is assembled from the two offset sides, with the selected join
/// and cap geometry, then tessellated as one non-zero-winding contour. This
/// avoids source-over accumulation where independent segment quads overlap.
#[cfg(feature = "gpu-wgpu")]
fn gpu_with_native_translucent_polyline_mesh<R>(
    points: &[crate::Vector],
    radius: f32,
    style: StrokeStyle,
    scratch: &mut crate::gpu_tessellation::TessellationScratch,
    consume: impl FnOnce(&[[crate::Vector; 3]]) -> R,
) -> Option<R> {
    const MAX_SEGMENTS: usize = 4096;
    if points.len() < 3
        || points.len() > MAX_SEGMENTS + 1
        || !radius.is_finite()
        || radius <= 0.0
        || (style.join == crate::StrokeJoin::Miter
            && (!style.miter_limit.is_finite() || style.miter_limit < 1.0))
        || points
            .iter()
            .any(|point| !point.x.is_finite() || !point.y.is_finite())
    {
        return None;
    }
    if gpu_stroke_polyline_has_intersections(points, false, &mut scratch.stroke_intersection_bounds)
    {
        return None;
    }

    let mut geometry = core::mem::take(&mut scratch.stroke_geometry);
    if geometry.subpaths.is_empty() {
        if geometry.subpaths.try_reserve(1).is_err() {
            scratch.stroke_geometry = geometry;
            return None;
        }
        geometry.subpaths.push(crate::path::FlattenedSubpath {
            points: Vec::new(),
            closed: false,
        });
    } else {
        geometry.subpaths.truncate(1);
    }

    let result = (|| {
        let directions = &mut scratch.stroke_directions;
        directions.clear();
        directions.try_reserve(points.len() - 1).ok()?;
        for segment in points.windows(2) {
            let dx = segment[1].x - segment[0].x;
            let dy = segment[1].y - segment[0].y;
            let length_squared = dx.mul_add(dx, dy * dy);
            if !length_squared.is_finite() || length_squared <= f32::EPSILON {
                return None;
            }
            let inverse_length = length_squared.sqrt().recip();
            let direction = (dx * inverse_length, dy * inverse_length);
            if let Some(previous) = directions.last().copied() {
                let cross = previous
                    .0
                    .mul_add(direction.1, -previous.1 * direction.0)
                    .abs();
                let dot = previous.0.mul_add(direction.0, previous.1 * direction.1);
                // A tiny but non-zero turn makes the inner offset-line
                // intersection grow inversely with the angle. Keep these
                // numerically ill-conditioned joins on CPU coverage instead
                // of emitting very distant, technically finite GPU vertices.
                if cross > 1.0e-5 && cross <= 1.0e-3 && dot > 0.0 {
                    return None;
                }
            }
            directions.push(direction);
        }

        let left = &mut scratch.stroke_left;
        let right = &mut scratch.stroke_right;
        left.clear();
        right.clear();
        left.try_reserve(points.len()).ok()?;
        right.try_reserve(points.len()).ok()?;
        gpu_append_translucent_stroke_side(points, directions, radius, style, 1.0, left)?;
        gpu_append_translucent_stroke_side(points, directions, radius, style, -1.0, right)?;
        if left.len() < 2 || right.len() < 2 {
            return None;
        }

        let outline = &mut scratch.stroke_outline;
        outline.clear();
        outline
            .try_reserve(left.len().saturating_add(right.len()).saturating_add(
                if style.cap == StrokeCap::Round {
                    gpu_round_cap_segments(radius).saturating_mul(2)
                } else {
                    0
                },
            ))
            .ok()?;
        for point in left.iter().copied() {
            gpu_push_stroke_outline_point(outline, point)?;
        }
        if style.cap == StrokeCap::Round {
            let end = *points.last()?;
            let (ux, uy) = *directions.last()?;
            gpu_append_translucent_stroke_arc(
                outline,
                end,
                radius,
                ux.atan2(-uy),
                -core::f32::consts::PI,
                gpu_round_cap_segments(radius),
            )?;
        } else {
            gpu_push_stroke_outline_point(outline, *right.last()?)?;
        }
        for point in right.iter().rev().skip(1).copied() {
            gpu_push_stroke_outline_point(outline, point)?;
        }
        if style.cap == StrokeCap::Round {
            let (ux, uy) = directions[0];
            gpu_append_translucent_stroke_arc(
                outline,
                points[0],
                radius,
                (-ux).atan2(uy),
                -core::f32::consts::PI,
                gpu_round_cap_segments(radius),
            )?;
        }
        if outline.len() < 3 {
            return None;
        }
        if outline.first() == outline.last() {
            outline.pop();
        }
        if !gpu_stroke_outline_is_simple(outline, &mut scratch.stroke_intersection_bounds) {
            return None;
        }

        let subpath = &mut geometry.subpaths[0];
        subpath.points.clear();
        core::mem::swap(&mut subpath.points, outline);
        subpath.closed = true;
        let result = scratch
            .tessellate(&geometry, crate::gpu_tessellation::FillRule::NonZero)
            .ok()
            .filter(|mesh| !mesh.is_empty())
            .map(consume);
        core::mem::swap(
            &mut geometry.subpaths[0].points,
            &mut scratch.stroke_outline,
        );
        geometry.subpaths[0].closed = false;
        result
    })();
    scratch.stroke_geometry = geometry;
    result
}
#[cfg(feature = "gpu-wgpu")]
fn gpu_push_stroke_outline_point(
    output: &mut Vec<crate::Vector>,
    point: crate::Vector,
) -> Option<()> {
    if !point.x.is_finite() || !point.y.is_finite() {
        return None;
    }
    if output.last().is_some_and(|last| *last == point) {
        return Some(());
    }
    output.try_reserve(1).ok()?;
    output.push(point);
    Some(())
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_append_translucent_stroke_arc(
    output: &mut Vec<crate::Vector>,
    center: crate::Vector,
    radius: f32,
    start_angle: f32,
    sweep: f32,
    segments: usize,
) -> Option<()> {
    for step in 1..=segments {
        let angle = start_angle + sweep * step as f32 / segments as f32;
        let (sin, cos) = angle.sin_cos();
        gpu_push_stroke_outline_point(
            output,
            crate::Vector::new(center.x + radius * cos, center.y + radius * sin),
        )?;
    }
    Some(())
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_append_translucent_stroke_side(
    points: &[crate::Vector],
    directions: &[(f32, f32)],
    radius: f32,
    style: StrokeStyle,
    side: f32,
    output: &mut Vec<crate::Vector>,
) -> Option<()> {
    let square_extension = if style.cap == StrokeCap::Square {
        radius
    } else {
        0.0
    };
    let (first_ux, first_uy) = *directions.first()?;
    let first = points[0];
    gpu_push_stroke_outline_point(
        output,
        crate::Vector::new(
            first.x - first_ux * square_extension - first_uy * radius * side,
            first.y - first_uy * square_extension + first_ux * radius * side,
        ),
    )?;

    for index in 1..points.len() - 1 {
        let corner = points[index];
        let (ux0, uy0) = directions[index - 1];
        let (ux1, uy1) = directions[index];
        let cross = ux0.mul_add(uy1, -uy0 * ux1);
        let dot = ux0.mul_add(ux1, uy0 * uy1).clamp(-1.0, 1.0);
        if !cross.is_finite() || !dot.is_finite() || dot <= -0.9999 {
            return None;
        }
        let normal0 = (-uy0 * side, ux0 * side);
        let normal1 = (-uy1 * side, ux1 * side);
        let offset0 =
            crate::Vector::new(corner.x + normal0.0 * radius, corner.y + normal0.1 * radius);
        let offset1 =
            crate::Vector::new(corner.x + normal1.0 * radius, corner.y + normal1.1 * radius);

        if cross.abs() <= 1.0e-5 {
            gpu_push_stroke_outline_point(output, offset1)?;
            continue;
        }

        let outer = cross * side < 0.0;
        if !outer {
            let intersection =
                gpu_stroke_offset_intersection(offset0, (ux0, uy0), offset1, (ux1, uy1))?;
            gpu_push_stroke_outline_point(output, intersection)?;
            continue;
        }

        match style.join {
            crate::StrokeJoin::Bevel => {
                gpu_push_stroke_outline_point(output, offset0)?;
                gpu_push_stroke_outline_point(output, offset1)?;
            }
            crate::StrokeJoin::Miter => {
                let miter =
                    gpu_stroke_offset_intersection(offset0, (ux0, uy0), offset1, (ux1, uy1))?;
                let dx = miter.x - corner.x;
                let dy = miter.y - corner.y;
                let length = dx.mul_add(dx, dy * dy).sqrt();
                if !length.is_finite() {
                    return None;
                }
                if length <= radius * style.miter_limit {
                    gpu_push_stroke_outline_point(output, miter)?;
                } else {
                    gpu_push_stroke_outline_point(output, offset0)?;
                    gpu_push_stroke_outline_point(output, offset1)?;
                }
            }
            crate::StrokeJoin::Round => {
                gpu_push_stroke_outline_point(output, offset0)?;
                let start_angle = (offset0.y - corner.y).atan2(offset0.x - corner.x);
                let sweep = cross.atan2(dot);
                let segments = ((sweep.abs() / core::f32::consts::PI)
                    * gpu_round_cap_segments(radius) as f32)
                    .ceil()
                    .max(1.0) as usize;
                gpu_append_translucent_stroke_arc(
                    output,
                    corner,
                    radius,
                    start_angle,
                    sweep,
                    segments,
                )?;
            }
        }
    }

    let last_index = points.len() - 1;
    let (last_ux, last_uy) = *directions.last()?;
    let last = points[last_index];
    gpu_push_stroke_outline_point(
        output,
        crate::Vector::new(
            last.x + last_ux * square_extension - last_uy * radius * side,
            last.y + last_uy * square_extension + last_ux * radius * side,
        ),
    )?;
    Some(())
}

/// Rejects stroke outlines whose non-adjacent edges cross or touch.
///
/// A centerline can be simple while its offset contour folds over itself when
/// the stroke is wider than a tight bend. Feeding such a contour to the
/// non-zero tessellator can fill the wrong winding regions, so keep those
/// cases on the CPU coverage path.
#[cfg(feature = "gpu-wgpu")]
fn gpu_stroke_outline_is_simple(
    outline: &[crate::Vector],
    bounds: &mut Vec<(f32, f32, f32, f32, usize)>,
) -> bool {
    outline.len() >= 3 && !gpu_stroke_polyline_has_intersections(outline, true, bounds)
}

/// Selects the sweep axis with the lower estimated interval density.
#[cfg(feature = "gpu-wgpu")]
fn gpu_stroke_intersection_sort_x(points: &[crate::Vector], segment_count: usize) -> bool {
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut total_x = 0.0_f64;
    let mut total_y = 0.0_f64;

    for index in 0..segment_count {
        let start = points[index];
        let end = points[(index + 1) % points.len()];
        let start_x = f64::from(start.x);
        let end_x = f64::from(end.x);
        let start_y = f64::from(start.y);
        let end_y = f64::from(end.y);
        min_x = min_x.min(start_x);
        max_x = max_x.max(start_x);
        min_y = min_y.min(start_y);
        max_y = max_y.max(start_y);
        total_x += (end_x - start_x).abs();
        total_y += (end_y - start_y).abs();
    }

    // Lower summed interval density means fewer candidate pairs are expected
    // to overlap on that axis. Use f64 so finite f32 endpoints cannot overflow
    // while computing extents or accumulated segment lengths.
    let x_extent = max_x - min_x;
    let y_extent = max_y - min_y;
    let x_density = if x_extent > 0.0 {
        total_x / x_extent
    } else {
        f64::INFINITY
    };
    let y_density = if y_extent > 0.0 {
        total_y / y_extent
    } else {
        f64::INFINITY
    };
    x_density <= y_density
}

/// Broad-phase segment intersection check.
///
/// Chooses the sweep axis using estimated interval density, then performs
/// exact intersection tests only while the primary intervals overlap.
/// Allocation failure is conservative: callers retain the CPU coverage path.
#[cfg(feature = "gpu-wgpu")]
fn gpu_stroke_polyline_has_intersections(
    points: &[crate::Vector],
    closed: bool,
    bounds: &mut Vec<(f32, f32, f32, f32, usize)>,
) -> bool {
    let segment_count = if closed {
        points.len()
    } else {
        points.len().saturating_sub(1)
    };
    if segment_count < 2 {
        return false;
    }
    if points
        .iter()
        .any(|point| !point.x.is_finite() || !point.y.is_finite())
    {
        return true;
    }

    let sort_x = gpu_stroke_intersection_sort_x(points, segment_count);

    // (minimum primary, maximum primary, minimum secondary,
    //  maximum secondary, original segment index)
    bounds.clear();
    if bounds.try_reserve(segment_count).is_err() {
        return true;
    }
    for index in 0..segment_count {
        let start = points[index];
        let end = points[(index + 1) % points.len()];
        let (primary_min, primary_max, secondary_min, secondary_max) = if sort_x {
            (
                start.x.min(end.x),
                start.x.max(end.x),
                start.y.min(end.y),
                start.y.max(end.y),
            )
        } else {
            (
                start.y.min(end.y),
                start.y.max(end.y),
                start.x.min(end.x),
                start.x.max(end.x),
            )
        };
        bounds.push((
            primary_min,
            primary_max,
            secondary_min,
            secondary_max,
            index,
        ));
    }
    bounds.sort_unstable_by(|first, second| first.0.total_cmp(&second.0));

    for first in 0..bounds.len() {
        let a = bounds[first];
        for b in bounds.iter().skip(first + 1) {
            if b.0 > a.1 {
                break;
            }
            if b.2 > a.3 || a.2 > b.3 {
                continue;
            }
            let distance = a.4.abs_diff(b.4);
            if distance == 1 || (closed && distance == segment_count - 1) {
                continue;
            }
            let first_start = points[a.4];
            let first_end = points[(a.4 + 1) % points.len()];
            let second_start = points[b.4];
            let second_end = points[(b.4 + 1) % points.len()];
            if gpu_stroke_segments_intersect(first_start, first_end, second_start, second_end) {
                return true;
            }
        }
    }
    false
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_stroke_offset_intersection(
    first: crate::Vector,
    first_direction: (f32, f32),
    second: crate::Vector,
    second_direction: (f32, f32),
) -> Option<crate::Vector> {
    let dx = second.x - first.x;
    let dy = second.y - first.y;
    let denominator = first_direction
        .0
        .mul_add(second_direction.1, -first_direction.1 * second_direction.0);
    if !denominator.is_finite() || denominator.abs() <= 1.0e-6 {
        return None;
    }
    let distance = dx.mul_add(second_direction.1, -dy * second_direction.0) / denominator;
    let point = crate::Vector::new(
        first.x + first_direction.0 * distance,
        first.y + first_direction.1 * distance,
    );
    (point.x.is_finite() && point.y.is_finite()).then_some(point)
}

/// Builds one segment quad, extending only the true open-contour endpoints.
/// This preserves square caps without expanding every intermediate join.
#[cfg(feature = "gpu-wgpu")]
fn gpu_native_round_cap_bounds_are_finite(center: crate::Vector, radius: f32) -> bool {
    [
        center.x - radius,
        center.x + radius,
        center.y - radius,
        center.y + radius,
    ]
    .iter()
    .all(|coordinate| coordinate.is_finite())
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_native_polyline_segment_quad(
    segment: &[crate::Vector],
    radius: f32,
    start_extension: f32,
    end_extension: f32,
) -> Option<[crate::Vector; 4]> {
    let mut quad = gpu_native_collinear_stroke_quad(segment, radius, StrokeCap::Butt)?;
    let start = *segment.first()?;
    let end = *segment.last()?;
    let dx = end.x - start.x;
    let dy = end.y - start.y;
    let length_squared = dx.mul_add(dx, dy * dy);
    if !length_squared.is_finite() || length_squared <= f32::EPSILON {
        return None;
    }
    let inverse_length = length_squared.sqrt().recip();
    let unit_x = dx * inverse_length;
    let unit_y = dy * inverse_length;
    for point in &mut quad[..2] {
        point.x -= unit_x * start_extension;
        point.y -= unit_y * start_extension;
    }
    for point in &mut quad[2..] {
        point.x += unit_x * end_extension;
        point.y += unit_y * end_extension;
    }
    quad.iter()
        .all(|point| point.x.is_finite() && point.y.is_finite())
        .then_some(quad)
}

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)]
fn gpu_append_native_translucent_polyline_stroke(
    points: &[crate::Vector],
    radius: f32,
    style: StrokeStyle,
    clip: Rect,
    target_bounds: Rect,
    color: crate::gpu::GpuColor,
    output: &mut Vec<crate::gpu::GpuTriangle>,
    scratch: &mut crate::gpu_tessellation::TessellationScratch,
) -> Result<bool, crate::gpu::GpuRenderError> {
    let Some(result) =
        gpu_with_native_translucent_polyline_mesh(points, radius, style, scratch, |mesh| {
            let maximum_output = mesh
                .len()
                .checked_mul(if clip == target_bounds { 1 } else { 5 })
                .ok_or(crate::gpu::GpuRenderError::AllocationFailed {
                    requested_bytes: usize::MAX,
                })?;
            output.try_reserve(maximum_output).map_err(|_| {
                crate::gpu::GpuRenderError::AllocationFailed {
                    requested_bytes: output
                        .len()
                        .saturating_add(maximum_output)
                        .saturating_mul(core::mem::size_of::<crate::gpu::GpuTriangle>()),
                }
            })?;
            for triangle in mesh.iter().copied() {
                gpu_append_native_stroke_triangle(triangle, clip, target_bounds, color, output)?;
            }
            Ok(())
        })
    else {
        return Ok(false);
    };
    result?;
    Ok(true)
}

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)]
fn gpu_try_append_native_polyline_stroke(
    points: &[crate::Vector],
    radius: f32,
    style: StrokeStyle,
    clip: Rect,
    target_bounds: Rect,
    color: crate::gpu::GpuColor,
    output: &mut Vec<crate::gpu::GpuTriangle>,
) -> Result<bool, crate::gpu::GpuRenderError> {
    debug_assert_eq!(
        color.alpha, 1.0,
        "translucent strokes are emitted during preflight"
    );
    // Validation is interleaved with emission so each segment quad and bend is
    // computed once. Any `Ok(false)` leaves partial output that the caller
    // must roll back.
    if points.len() < 3 || !radius.is_finite() || radius <= 0.0 {
        return Ok(false);
    }
    if style.cap == StrokeCap::Round
        && (!gpu_native_round_cap_bounds_are_finite(points[0], radius)
            || !gpu_native_round_cap_bounds_are_finite(points[points.len() - 1], radius))
    {
        return Ok(false);
    }
    let last_segment = points.len() - 2;
    let square_extension = if style.cap == StrokeCap::Square {
        radius
    } else {
        0.0
    };
    for (index, segment) in points.windows(2).enumerate() {
        let start_extension = if index == 0 { square_extension } else { 0.0 };
        let end_extension = if index == last_segment {
            square_extension
        } else {
            0.0
        };
        let Some([a, b, c, d]) =
            gpu_native_polyline_segment_quad(segment, radius, start_extension, end_extension)
        else {
            return Ok(false);
        };
        let mesh = [[a, b, c], [c, b, d]];
        if clip == target_bounds {
            output.push(crate::gpu::GpuTriangle::new(mesh[0], color));
            output.push(crate::gpu::GpuTriangle::new(mesh[1], color));
        } else {
            gpu_append_clipped_mesh_triangles(&mesh, clip, color, output)?;
        }
    }

    let join_style = StrokeStyle::new(radius * 2.0)
        .with_join(style.join)
        .with_miter_limit(style.miter_limit);
    for bend_points in points.windows(3) {
        if let Some(bend) =
            gpu_native_single_bend_stroke(bend_points, radius, join_style, Color::WHITE)
        {
            gpu_append_native_bend_stroke(bend_points, bend, clip, target_bounds, color, output)?;
        } else if !gpu_native_straight_stroke_triplet(bend_points) {
            return Ok(false);
        }
    }

    if style.cap == StrokeCap::Round {
        let first = points[0];
        let second = points[1];
        let before_last = points[points.len() - 2];
        let last = points[points.len() - 1];
        let start_dx = second.x - first.x;
        let start_dy = second.y - first.y;
        let end_dx = last.x - before_last.x;
        let end_dy = last.y - before_last.y;
        let start_length = start_dx.mul_add(start_dx, start_dy * start_dy).sqrt();
        let end_length = end_dx.mul_add(end_dx, end_dy * end_dy).sqrt();
        let start_unit = (start_dx / start_length, start_dy / start_length);
        let end_unit = (end_dx / end_length, end_dy / end_length);
        gpu_append_native_round_cap(
            first,
            start_unit.0,
            start_unit.1,
            radius,
            true,
            clip,
            target_bounds,
            color,
            output,
        )?;
        gpu_append_native_round_cap(
            last,
            end_unit.0,
            end_unit.1,
            radius,
            false,
            clip,
            target_bounds,
            color,
            output,
        )?;
    }
    Ok(true)
}

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)]
fn gpu_append_native_round_cap(
    center: crate::Vector,
    unit_x: f32,
    unit_y: f32,
    radius: f32,
    is_start: bool,
    clip: Rect,
    target_bounds: Rect,
    color: crate::gpu::GpuColor,
    output: &mut Vec<crate::gpu::GpuTriangle>,
) -> Result<(), crate::gpu::GpuRenderError> {
    let normal_x = -unit_y;
    let normal_y = unit_x;
    let first_angle = if is_start {
        core::f32::consts::FRAC_PI_2
    } else {
        -core::f32::consts::FRAC_PI_2
    };
    let segments = gpu_round_cap_segments(radius);
    let point_at = |angle: f32| {
        let (sin, cos) = angle.sin_cos();
        crate::Vector::new(
            center.x + radius * (unit_x * cos + normal_x * sin),
            center.y + radius * (unit_y * cos + normal_y * sin),
        )
    };
    let mut previous = point_at(first_angle);
    for step in 1..=segments {
        let angle = first_angle + core::f32::consts::PI * step as f32 / segments as f32;
        let current = point_at(angle);
        gpu_append_native_stroke_triangle(
            [center, previous, current],
            clip,
            target_bounds,
            color,
            output,
        )?;
        previous = current;
    }
    Ok(())
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_native_straight_stroke_triplet(points: &[crate::Vector]) -> bool {
    if points.len() != 3 {
        return false;
    }
    let first = crate::Vector::new(points[1].x - points[0].x, points[1].y - points[0].y);
    let second = crate::Vector::new(points[2].x - points[1].x, points[2].y - points[1].y);
    let first_length = first.x.mul_add(first.x, first.y * first.y).sqrt();
    let second_length = second.x.mul_add(second.x, second.y * second.y).sqrt();
    if !first_length.is_finite()
        || !second_length.is_finite()
        || first_length <= f32::EPSILON
        || second_length <= f32::EPSILON
    {
        return false;
    }
    let first_x = first.x / first_length;
    let first_y = first.y / first_length;
    let second_x = second.x / second_length;
    let second_y = second.y / second_length;
    let cross = first_x.mul_add(second_y, -first_y * second_x);
    let dot = first_x.mul_add(second_x, first_y * second_y);
    cross.is_finite() && dot.is_finite() && cross.abs() <= 1.0e-4 && dot > 0.0
}

#[cfg(feature = "gpu-wgpu")]
#[derive(Clone, Copy)]
struct GpuNativeStrokeBend {
    outer_start: crate::Vector,
    outer_end: crate::Vector,
    miter: crate::Vector,
    turn_angle: f32,
    join_style: crate::StrokeJoin,
    join_segments: usize,
    triangle_count: usize,
}

/// Reduces an open polyline with exactly one direction change to its
/// three geometric control points. Intermediate collinear vertices are accepted;
/// reversals and additional bends are handled by the multi-bend path or fallback.
#[cfg(feature = "gpu-wgpu")]
fn gpu_native_single_bend_points(
    points: &[crate::Vector],
) -> Option<(crate::Vector, crate::Vector, crate::Vector)> {
    if points.len() < 3 {
        return None;
    }
    let start = *points.first()?;
    if !start.x.is_finite() || !start.y.is_finite() {
        return None;
    }

    let mut first_direction = None;
    for point in points.iter().copied().skip(1) {
        if !point.x.is_finite() || !point.y.is_finite() {
            return None;
        }
        let dx = point.x - start.x;
        let dy = point.y - start.y;
        let length_squared = dx.mul_add(dx, dy * dy);
        if !length_squared.is_finite() {
            return None;
        }
        if length_squared > f32::EPSILON {
            let inverse = length_squared.sqrt().recip();
            first_direction = Some((dx * inverse, dy * inverse));
            break;
        }
    }
    let (first_x, first_y) = first_direction?;
    let mut previous_projection = 0.0_f32;
    let mut corner_index = None;

    for (index, point) in points.iter().copied().enumerate().skip(1) {
        let dx = point.x - start.x;
        let dy = point.y - start.y;
        let projection = dx.mul_add(first_x, dy * first_y);
        let cross = dx.mul_add(first_y, -dy * first_x);
        let tolerance = 1.0e-4 * (1.0 + projection.abs());
        if !projection.is_finite() || !cross.is_finite() {
            return None;
        }
        if cross.abs() <= tolerance {
            if projection + tolerance < previous_projection {
                return None;
            }
            previous_projection = previous_projection.max(projection);
        } else {
            corner_index = Some(index - 1);
            break;
        }
    }

    let corner = *points.get(corner_index?)?;
    if corner_index? == 0 {
        return None;
    }
    let mut second_direction = None;
    for point in points.iter().copied().skip(corner_index? + 1) {
        let dx = point.x - corner.x;
        let dy = point.y - corner.y;
        let length_squared = dx.mul_add(dx, dy * dy);
        if !length_squared.is_finite() {
            return None;
        }
        if length_squared > f32::EPSILON {
            let inverse = length_squared.sqrt().recip();
            second_direction = Some((dx * inverse, dy * inverse));
            break;
        }
    }
    let (second_x, second_y) = second_direction?;
    let mut last_projection = 0.0_f32;
    let mut end = corner;
    for point in points.iter().copied().skip(corner_index? + 1) {
        let dx = point.x - corner.x;
        let dy = point.y - corner.y;
        let projection = dx.mul_add(second_x, dy * second_y);
        let cross = dx.mul_add(second_y, -dy * second_x);
        let tolerance = 1.0e-4 * (1.0 + projection.abs());
        if !projection.is_finite()
            || !cross.is_finite()
            || cross.abs() > tolerance
            || projection + tolerance < last_projection
        {
            return None;
        }
        if projection > last_projection {
            last_projection = projection;
            end = point;
        }
    }
    (last_projection > f32::EPSILON).then_some((start, corner, end))
}

/// Builds the join mesh for one open, three-point bend. Segment quads are
/// emitted separately so multi-bend paths can share each segment exactly once.
/// The fast path is limited to opaque butt-capped strokes to avoid alpha
/// compounding where adjacent segment quads overlap.
#[cfg(feature = "gpu-wgpu")]
fn gpu_native_single_bend_stroke(
    points: &[crate::Vector],
    radius: f32,
    style: StrokeStyle,
    color: Color,
) -> Option<GpuNativeStrokeBend> {
    if style.cap != StrokeCap::Butt || color.a != u8::MAX || !radius.is_finite() || radius <= 0.0 {
        return None;
    }
    let (start, corner, end) = gpu_native_single_bend_points(points)?;
    let dx0 = corner.x - start.x;
    let dy0 = corner.y - start.y;
    let dx1 = end.x - corner.x;
    let dy1 = end.y - corner.y;
    let length0 = dx0.mul_add(dx0, dy0 * dy0).sqrt();
    let length1 = dx1.mul_add(dx1, dy1 * dy1).sqrt();
    if !length0.is_finite()
        || !length1.is_finite()
        || length0 <= f32::EPSILON
        || length1 <= f32::EPSILON
    {
        return None;
    }
    let inverse0 = length0.recip();
    let inverse1 = length1.recip();
    let (ux0, uy0) = (dx0 * inverse0, dy0 * inverse0);
    let (ux1, uy1) = (dx1 * inverse1, dy1 * inverse1);
    let cross = ux0.mul_add(uy1, -uy0 * ux1);
    let dot = ux0.mul_add(ux1, uy0 * uy1).clamp(-1.0, 1.0);
    if !cross.is_finite() || cross.abs() <= 1.0e-4 || dot <= -0.9999 {
        return None;
    }

    let normal0 = crate::Vector::new(-uy0, ux0);
    let normal1 = crate::Vector::new(-uy1, ux1);
    let outer_sign = if cross > 0.0 { -1.0 } else { 1.0 };
    let outer_start = crate::Vector::new(
        corner.x + normal0.x * radius * outer_sign,
        corner.y + normal0.y * radius * outer_sign,
    );
    let outer_end = crate::Vector::new(
        corner.x + normal1.x * radius * outer_sign,
        corner.y + normal1.y * radius * outer_sign,
    );
    let denominator = 1.0 + dot;
    if !denominator.is_finite() || denominator <= 1.0e-5 {
        return None;
    }
    let miter_scale = outer_sign * radius / denominator;
    let miter = crate::Vector::new(
        corner.x + (normal0.x + normal1.x) * miter_scale,
        corner.y + (normal0.y + normal1.y) * miter_scale,
    );
    if !miter.x.is_finite() || !miter.y.is_finite() {
        return None;
    }
    let miter_length = ((miter.x - corner.x).powi(2) + (miter.y - corner.y).powi(2)).sqrt();
    let turn_angle = cross.atan2(dot);
    if !miter_length.is_finite() || !turn_angle.is_finite() {
        return None;
    }
    let (join_segments, join_triangles) = match style.join {
        crate::StrokeJoin::Bevel => (1, 1),
        crate::StrokeJoin::Miter => {
            if !style.miter_limit.is_finite()
                || style.miter_limit < 1.0
                || miter_length > radius * style.miter_limit
            {
                return None;
            }
            (1, 2)
        }
        crate::StrokeJoin::Round => {
            let segments = ((turn_angle.abs() / core::f32::consts::PI)
                * gpu_round_cap_segments(radius) as f32)
                .ceil()
                .max(1.0) as usize;
            (segments, segments)
        }
    };
    Some(GpuNativeStrokeBend {
        outer_start,
        outer_end,
        miter,
        turn_angle,
        join_style: style.join,
        join_segments,
        triangle_count: 4 + join_triangles,
    })
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_append_native_bend_stroke(
    points: &[crate::Vector],
    bend: GpuNativeStrokeBend,
    clip: Rect,
    target_bounds: Rect,
    color: crate::gpu::GpuColor,
    output: &mut Vec<crate::gpu::GpuTriangle>,
) -> Result<(), crate::gpu::GpuRenderError> {
    let corner = points[1];
    match bend.join_style {
        crate::StrokeJoin::Bevel => {
            gpu_append_native_stroke_triangle(
                [corner, bend.outer_start, bend.outer_end],
                clip,
                target_bounds,
                color,
                output,
            )?;
        }
        crate::StrokeJoin::Miter => {
            gpu_append_native_stroke_triangle(
                [corner, bend.outer_start, bend.miter],
                clip,
                target_bounds,
                color,
                output,
            )?;
            gpu_append_native_stroke_triangle(
                [corner, bend.miter, bend.outer_end],
                clip,
                target_bounds,
                color,
                output,
            )?;
        }
        crate::StrokeJoin::Round => {
            let first_angle = (bend.outer_start.y - corner.y).atan2(bend.outer_start.x - corner.x);
            let radius = ((bend.outer_start.x - corner.x).powi(2)
                + (bend.outer_start.y - corner.y).powi(2))
            .sqrt();
            for step in 0..bend.join_segments {
                let angle0 =
                    first_angle + bend.turn_angle * step as f32 / bend.join_segments as f32;
                let angle1 =
                    first_angle + bend.turn_angle * (step + 1) as f32 / bend.join_segments as f32;
                let point0 = crate::Vector::new(
                    corner.x + radius * angle0.cos(),
                    corner.y + radius * angle0.sin(),
                );
                let point1 = crate::Vector::new(
                    corner.x + radius * angle1.cos(),
                    corner.y + radius * angle1.sin(),
                );
                gpu_append_native_stroke_triangle(
                    [corner, point0, point1],
                    clip,
                    target_bounds,
                    color,
                    output,
                )?;
            }
        }
    }
    Ok(())
}

/// Returns whether a finite contour has no measurable extent.
#[cfg(feature = "gpu-wgpu")]
fn gpu_stroke_subpath_is_degenerate(points: &[crate::Vector]) -> bool {
    let Some(first) = points.first().copied() else {
        return true;
    };
    if !first.x.is_finite() || !first.y.is_finite() {
        return false;
    }
    points.iter().all(|point| {
        point.x.is_finite() && point.y.is_finite() && point.x == first.x && point.y == first.y
    })
}

#[cfg(feature = "gpu-wgpu")]
const GPU_ROUND_CAP_MIN_SEGMENTS: usize = 4;
#[cfg(feature = "gpu-wgpu")]
const GPU_ROUND_CAP_MAX_SEGMENTS: usize = 64;

/// Selects a semicircle tessellation from its radius, targeting at most
/// quarter-pixel chord error while bounding the worst-case GPU geometry.
#[cfg(feature = "gpu-wgpu")]
fn gpu_round_cap_segments(radius: f32) -> usize {
    if !radius.is_finite() || radius <= 0.0 {
        return GPU_ROUND_CAP_MIN_SEGMENTS;
    }
    let radius = f64::from(radius);
    let half_step_cosine = (1.0 - 0.25 / radius).clamp(-1.0, 1.0);
    let step = 2.0 * half_step_cosine.acos();
    if !step.is_finite() || step <= 0.0 {
        return GPU_ROUND_CAP_MAX_SEGMENTS;
    }
    (core::f64::consts::PI / step).ceil().clamp(
        GPU_ROUND_CAP_MIN_SEGMENTS as f64,
        GPU_ROUND_CAP_MAX_SEGMENTS as f64,
    ) as usize
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_native_collinear_stroke_capsule_basis(
    points: &[crate::Vector],
    radius: f32,
) -> Option<(crate::Vector, crate::Vector, f32, f32)> {
    if !radius.is_finite() || radius <= 0.0 {
        return None;
    }
    let (start, end) = gpu_collinear_stroke_endpoints(points, false)?;
    let dx = end.x - start.x;
    let dy = end.y - start.y;
    let length_squared = dx.mul_add(dx, dy * dy);
    if !length_squared.is_finite() || length_squared <= f32::EPSILON {
        return None;
    }
    let inverse_length = length_squared.sqrt().recip();
    let unit_x = dx * inverse_length;
    let unit_y = dy * inverse_length;
    let normal_x = -unit_y * radius;
    let normal_y = unit_x * radius;
    let finite = [
        start.x + normal_x,
        start.y + normal_y,
        start.x - normal_x,
        start.y - normal_y,
        end.x + normal_x,
        end.y + normal_y,
        end.x - normal_x,
        end.y - normal_y,
        start.x + unit_x * radius,
        start.y + unit_y * radius,
        start.x - unit_x * radius,
        start.y - unit_y * radius,
        end.x + unit_x * radius,
        end.y + unit_y * radius,
        end.x - unit_x * radius,
        end.y - unit_y * radius,
    ]
    .iter()
    .all(|value| value.is_finite());
    finite.then_some((start, end, unit_x, unit_y))
}

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)]
fn gpu_append_native_round_capsule(
    start: crate::Vector,
    end: crate::Vector,
    unit_x: f32,
    unit_y: f32,
    radius: f32,
    clip: Rect,
    target_bounds: Rect,
    color: crate::gpu::GpuColor,
    output: &mut Vec<crate::gpu::GpuTriangle>,
) -> Result<(), crate::gpu::GpuRenderError> {
    let center = crate::Vector::new(
        start.x + (end.x - start.x) * 0.5,
        start.y + (end.y - start.y) * 0.5,
    );
    let normal_x = -unit_y;
    let normal_y = unit_x;
    let point_on_cap = |origin: crate::Vector, angle: f32| {
        let (sin, cos) = angle.sin_cos();
        crate::Vector::new(
            origin.x + radius * (unit_x * cos + normal_x * sin),
            origin.y + radius * (unit_y * cos + normal_y * sin),
        )
    };
    let segments = gpu_round_cap_segments(radius);
    // Trace the end cap from its upper tangent to its lower tangent. The
    // semicircle is centered on the endpoint, not on the stroke's longitudinal
    // axis: starting at angle zero would cover only the lower half of the
    // capsule and leave its upper interior transparent.
    let mut previous = point_on_cap(end, -core::f32::consts::FRAC_PI_2);
    for step in 1..=segments {
        let angle =
            -core::f32::consts::FRAC_PI_2 + core::f32::consts::PI * step as f32 / segments as f32;
        let current = point_on_cap(end, angle);
        gpu_append_native_stroke_triangle(
            [center, previous, current],
            clip,
            target_bounds,
            color,
            output,
        )?;
        previous = current;
    }
    // Bridge the lower tangent between the two semicircles.
    let lower_start = point_on_cap(start, core::f32::consts::FRAC_PI_2);
    gpu_append_native_stroke_triangle(
        [center, previous, lower_start],
        clip,
        target_bounds,
        color,
        output,
    )?;
    previous = lower_start;
    for step in 1..=segments {
        let angle =
            core::f32::consts::FRAC_PI_2 + core::f32::consts::PI * step as f32 / segments as f32;
        let current = point_on_cap(start, angle);
        gpu_append_native_stroke_triangle(
            [center, previous, current],
            clip,
            target_bounds,
            color,
            output,
        )?;
        previous = current;
    }
    // Close the convex fan along the upper tangent.
    let upper_end = point_on_cap(end, -core::f32::consts::FRAC_PI_2);
    gpu_append_native_stroke_triangle(
        [center, previous, upper_end],
        clip,
        target_bounds,
        color,
        output,
    )?;
    Ok(())
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_append_native_stroke_triangle(
    triangle: [crate::Vector; 3],
    clip: Rect,
    target_bounds: Rect,
    color: crate::gpu::GpuColor,
    output: &mut Vec<crate::gpu::GpuTriangle>,
) -> Result<(), crate::gpu::GpuRenderError> {
    if clip == target_bounds {
        output.push(crate::gpu::GpuTriangle::new(triangle, color));
    } else {
        gpu_append_clipped_mesh_triangles(&[triangle], clip, color, output)?;
    }
    Ok(())
}

/// Builds finite native GPU quad vertices for a collinear stroke.
#[cfg(feature = "gpu-wgpu")]
fn gpu_native_collinear_stroke_quad(
    points: &[crate::Vector],
    radius: f32,
    cap: StrokeCap,
) -> Option<[crate::Vector; 4]> {
    let (start, end) = gpu_collinear_stroke_endpoints(points, cap == StrokeCap::Butt)?;
    let dx = end.x - start.x;
    let dy = end.y - start.y;
    let length_squared = dx.mul_add(dx, dy * dy);
    if !length_squared.is_finite() || length_squared <= f32::EPSILON {
        return None;
    }
    let inverse_length = length_squared.sqrt().recip();
    let unit_x = dx * inverse_length;
    let unit_y = dy * inverse_length;
    let cap_extension = if cap == StrokeCap::Square {
        radius
    } else {
        0.0
    };
    let start = crate::Vector::new(
        start.x - unit_x * cap_extension,
        start.y - unit_y * cap_extension,
    );
    let end = crate::Vector::new(
        end.x + unit_x * cap_extension,
        end.y + unit_y * cap_extension,
    );
    let normal_x = -unit_y * radius;
    let normal_y = unit_x * radius;
    let quad = [
        crate::Vector::new(start.x + normal_x, start.y + normal_y),
        crate::Vector::new(start.x - normal_x, start.y - normal_y),
        crate::Vector::new(end.x + normal_x, end.y + normal_y),
        crate::Vector::new(end.x - normal_x, end.y - normal_y),
    ];
    quad.iter()
        .all(|point| point.x.is_finite() && point.y.is_finite())
        .then_some(quad)
}

/// Returns the extreme endpoints of a connected collinear polyline.
///
/// Projecting every point onto the first non-degenerate segment handles
/// intermediate points and duplicate vertices without allocating. Retracing is
/// permitted only for butt caps: square and round caps belong at the actual path
/// endpoints, not at an intermediate reversal.
#[cfg(feature = "gpu-wgpu")]
fn gpu_collinear_stroke_endpoints(
    points: &[crate::Vector],
    allow_reversals: bool,
) -> Option<(crate::Vector, crate::Vector)> {
    let origin = *points.first()?;
    if !origin.x.is_finite() || !origin.y.is_finite() {
        return None;
    }
    let mut direction = None;
    for point in points.iter().copied().skip(1) {
        if !point.x.is_finite() || !point.y.is_finite() {
            return None;
        }
        let dx = point.x - origin.x;
        let dy = point.y - origin.y;
        let length_squared = dx.mul_add(dx, dy * dy);
        if !length_squared.is_finite() {
            return None;
        }
        if length_squared > f32::EPSILON {
            let inverse_length = length_squared.sqrt().recip();
            direction = Some((dx * inverse_length, dy * inverse_length));
            break;
        }
    }
    let (unit_x, unit_y) = direction?;
    let mut minimum = 0.0_f32;
    let mut maximum = 0.0_f32;
    let mut previous_projection = 0.0_f32;
    for point in points.iter().copied() {
        let dx = point.x - origin.x;
        let dy = point.y - origin.y;
        let projection = dx.mul_add(unit_x, dy * unit_y);
        let cross = dx.mul_add(unit_y, -dy * unit_x);
        let tolerance = 1.0e-4 * (1.0 + projection.abs());
        if !projection.is_finite()
            || !cross.is_finite()
            || cross.abs() > tolerance
            || (!allow_reversals && projection + tolerance < previous_projection)
        {
            return None;
        }
        previous_projection = previous_projection.max(projection);
        minimum = minimum.min(projection);
        maximum = maximum.max(projection);
    }
    if maximum - minimum <= f32::EPSILON {
        return None;
    }
    Some((
        crate::Vector::new(
            unit_x.mul_add(minimum, origin.x),
            unit_y.mul_add(minimum, origin.y),
        ),
        crate::Vector::new(
            unit_x.mul_add(maximum, origin.x),
            unit_y.mul_add(maximum, origin.y),
        ),
    ))
}

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)]
fn gpu_append_stroke_path(
    geometry: &FlattenedPath,
    style: StrokeStyle,
    color: Color,
    antialias: bool,
    clip: Rect,
    width: u32,
    height: u32,
    output: &mut Vec<crate::gpu::GpuRectInstance>,
    scratch: &mut GpuAntialiasScratch,
) -> Result<(), crate::gpu::GpuRenderError> {
    if color.a == 0 || width == 0 || height == 0 || clip.width == 0 || clip.height == 0 {
        return Ok(());
    }
    if !style.width.is_finite()
        || style.width <= 0.0
        || (style.join == crate::StrokeJoin::Miter
            && (!style.miter_limit.is_finite() || style.miter_limit < 1.0))
    {
        return Err(crate::gpu::GpuRenderError::UnsupportedDisplayListCommand);
    }

    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for subpath in &geometry.subpaths {
        for point in &subpath.points {
            if !point.x.is_finite() || !point.y.is_finite() {
                return Err(crate::gpu::GpuRenderError::UnsupportedDisplayListCommand);
            }
            min_x = min_x.min(point.x);
            min_y = min_y.min(point.y);
            max_x = max_x.max(point.x);
            max_y = max_y.max(point.y);
        }
    }
    if !min_x.is_finite() {
        return Ok(());
    }

    // Miter joins can extend beyond half the stroke width. Include the
    // configured miter limit so the temporary coverage surface cannot clip
    // valid join geometry; square caps remain bounded by the half-width.
    let radius = style.width * 0.5;
    let extent = if style.join == crate::StrokeJoin::Miter {
        radius * style.miter_limit
    } else {
        radius
    };
    if !extent.is_finite() {
        return Err(crate::gpu::GpuRenderError::UnsupportedDisplayListCommand);
    }
    let margin = extent.ceil() + 1.0;
    let clip_right = clip.x.saturating_add(clip.width).min(width);
    let clip_bottom = clip.y.saturating_add(clip.height).min(height);
    let left = (min_x - margin)
        .floor()
        .max(clip.x as f32)
        .min(clip_right as f32) as u32;
    let top = (min_y - margin)
        .floor()
        .max(clip.y as f32)
        .min(clip_bottom as f32) as u32;
    let right = (max_x + margin)
        .ceil()
        .max(clip.x as f32)
        .min(clip_right as f32) as u32;
    let bottom = (max_y + margin)
        .ceil()
        .max(clip.y as f32)
        .min(clip_bottom as f32) as u32;
    if left >= right || top >= bottom {
        return Ok(());
    }

    geometry
        .try_transformed_into(
            Transform2D::translation(-(left as f32), -(top as f32)),
            &mut scratch.transformed_geometry,
        )
        .map_err(|_| crate::gpu::GpuRenderError::UnsupportedDisplayListCommand)?;
    let local_clip = Rect::new(0, 0, right - left, bottom - top);
    let requested_bytes = (local_clip.width as usize)
        .checked_mul(local_clip.height as usize)
        .and_then(|pixels| pixels.checked_mul(core::mem::size_of::<Color>()))
        .ok_or(crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: usize::MAX,
        })?;
    let coverage = match scratch.coverage.as_mut() {
        Some(coverage) => {
            coverage
                .resize_and_clear(local_clip.width, local_clip.height, Color::TRANSPARENT)
                .map_err(|_| crate::gpu::GpuRenderError::AllocationFailed { requested_bytes })?;
            coverage
        }
        None => {
            scratch.coverage = Some(
                Framebuffer::new(local_clip.width, local_clip.height, Color::TRANSPARENT).map_err(
                    |_| crate::gpu::GpuRenderError::AllocationFailed { requested_bytes },
                )?,
            );
            scratch
                .coverage
                .as_mut()
                .ok_or(crate::gpu::GpuRenderError::AllocationFailed { requested_bytes })?
        }
    };
    let stroke_result = if antialias {
        stroke_prepared_path_aa_clipped_with_scratch(
            coverage,
            &scratch.transformed_geometry,
            style,
            color,
            local_clip,
            &mut scratch.stroke,
        )
    } else {
        stroke_prepared_path_clipped_with_scratch(
            coverage,
            &scratch.transformed_geometry,
            style,
            color,
            local_clip,
            &mut scratch.stroke,
        )
    };
    stroke_result.map_err(|error| match error {
        StrokeError::InvalidWidth => crate::gpu::GpuRenderError::InvalidRectangle,
        StrokeError::AllocationFailed => {
            crate::gpu::GpuRenderError::AllocationFailed { requested_bytes }
        }
        StrokeError::InvalidTransform
        | StrokeError::WorkerPanicked
        | StrokeError::WorkerSpawnFailed
        | StrokeError::Path(_) => crate::gpu::GpuRenderError::UnsupportedDisplayListCommand,
    })?;

    // Merge identical horizontal coverage runs across consecutive rows.
    // Antialiasing can produce different alpha at edges, so only runs with
    // identical position, width and alpha are extended vertically.
    type ActiveRun = (usize, usize, u8, usize);
    scratch.active_runs.clear();
    scratch.next_runs.clear();
    let active_runs = &mut scratch.active_runs;
    let next_runs = &mut scratch.next_runs;
    let row_width = local_clip.width as usize;

    for (row_index, row) in coverage.pixels().chunks_exact(row_width).enumerate() {
        next_runs.clear();
        let mut run_start = 0_usize;
        let mut run_alpha = 0_u8;
        let mut active_index = 0_usize;

        for x in 0..=row_width {
            let alpha = row.get(x).map_or(0, |pixel| pixel.a);
            if alpha == run_alpha {
                continue;
            }

            if run_alpha != 0 {
                let run_width = x - run_start;
                while active_index < active_runs.len() && active_runs[active_index].0 < run_start {
                    active_index += 1;
                }
                let matching_output = active_runs.get(active_index).and_then(
                    |(start, width, alpha, output_index)| {
                        (*start == run_start && *width == run_width && *alpha == run_alpha)
                            .then_some(*output_index)
                    },
                );
                if let Some(output_index) = matching_output {
                    output[output_index].rect.height += 1.0;
                    next_runs.push((run_start, run_width, run_alpha, output_index));
                } else {
                    let pixel = row[run_start];
                    output.try_reserve(1).map_err(|_| {
                        crate::gpu::GpuRenderError::AllocationFailed {
                            requested_bytes:
                                output
                                    .len()
                                    .saturating_add(1)
                                    .saturating_mul(
                                        core::mem::size_of::<crate::gpu::GpuRectInstance>(),
                                    ),
                        }
                    })?;
                    let output_index = output.len();
                    output.push(crate::gpu::GpuRectInstance::new(
                        crate::gpu::GpuRect::new(
                            (left + run_start as u32) as f32,
                            (top + row_index as u32) as f32,
                            run_width as f32,
                            1.0,
                        ),
                        crate::gpu::GpuColor::from(pixel),
                    ));
                    next_runs.try_reserve(1).map_err(|_| {
                        crate::gpu::GpuRenderError::AllocationFailed {
                            requested_bytes: next_runs
                                .len()
                                .saturating_add(1)
                                .saturating_mul(core::mem::size_of::<ActiveRun>()),
                        }
                    })?;
                    next_runs.push((run_start, run_width, run_alpha, output_index));
                }
            }

            run_start = x;
            run_alpha = alpha;
        }
        core::mem::swap(active_runs, next_runs);
    }

    Ok(())
}

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)]
fn gpu_append_gradient_draw(
    rect: Rect,
    transform: Transform2D,
    clip: Rect,
    width: u32,
    height: u32,
    params: [f32; 4],
    kind: crate::gpu::GpuGradientKind,
    gradient: &Gradient,
    output: &mut Vec<crate::gpu::GpuGradientDraw>,
) -> Result<bool, crate::gpu::GpuRenderError> {
    let lookup = match kind {
        crate::gpu::GpuGradientKind::Radial => gradient.gpu_radial_lookup_table(),
        crate::gpu::GpuGradientKind::Linear
        | crate::gpu::GpuGradientKind::Conic
        | crate::gpu::GpuGradientKind::Capsule => gradient.gpu_lookup_table(),
    };
    let Some(lookup) = lookup else {
        return Ok(false);
    };
    if rect.width == 0 || rect.height == 0 || !params.iter().all(|value| value.is_finite()) {
        return Ok(false);
    }
    let Some(inverse) = transform.inverse() else {
        return Ok(false);
    };
    let left_local = rect.x as f32;
    let top_local = rect.y as f32;
    let right_local = rect.x.saturating_add(rect.width) as f32;
    let bottom_local = rect.y.saturating_add(rect.height) as f32;
    let corners = [
        transform.transform_point(crate::Vector::new(left_local, top_local)),
        transform.transform_point(crate::Vector::new(right_local, top_local)),
        transform.transform_point(crate::Vector::new(right_local, bottom_local)),
        transform.transform_point(crate::Vector::new(left_local, bottom_local)),
    ];
    if corners
        .iter()
        .any(|point| !point.x.is_finite() || !point.y.is_finite())
    {
        return Ok(false);
    }
    let min_x = corners
        .iter()
        .map(|point| point.x)
        .fold(f32::INFINITY, f32::min);
    let min_y = corners
        .iter()
        .map(|point| point.y)
        .fold(f32::INFINITY, f32::min);
    let max_x = corners
        .iter()
        .map(|point| point.x)
        .fold(f32::NEG_INFINITY, f32::max);
    let max_y = corners
        .iter()
        .map(|point| point.y)
        .fold(f32::NEG_INFINITY, f32::max);
    let clip_right = clip.x.saturating_add(clip.width).min(width);
    let clip_bottom = clip.y.saturating_add(clip.height).min(height);
    let left = min_x.floor().max(clip.x as f32).min(clip_right as f32);
    let top = min_y.floor().max(clip.y as f32).min(clip_bottom as f32);
    let right = max_x.ceil().max(clip.x as f32).min(clip_right as f32);
    let bottom = max_y.ceil().max(clip.y as f32).min(clip_bottom as f32);
    if right <= left || bottom <= top {
        return Ok(true);
    }
    if output.len() == output.capacity() {
        output
            .try_reserve(1)
            .map_err(|_| crate::gpu::GpuRenderError::AllocationFailed {
                requested_bytes: output
                    .len()
                    .saturating_add(1)
                    .saturating_mul(core::mem::size_of::<crate::gpu::GpuGradientDraw>()),
            })?;
    }
    output.push(crate::gpu::GpuGradientDraw {
        destination: crate::gpu::GpuRect::new(left, top, right - left, bottom - top),
        inverse_transform: inverse,
        local_rect: [left_local, top_local, rect.width as f32, rect.height as f32],
        params,
        kind,
        lookup,
    });
    Ok(true)
}

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)]
fn gpu_flush_gradient_run(
    output: &mut Vec<crate::gpu::GpuRectInstance>,
    active_runs: &[(u32, u32, Color, usize)],
    active_cursor: &mut usize,
    next_runs: &mut Vec<(u32, u32, Color, usize)>,
    y: u32,
    start_x: u32,
    width: u32,
    color: Color,
) -> Result<(), crate::gpu::GpuRenderError> {
    if width == 0 || color.a == 0 {
        return Ok(());
    }

    while *active_cursor < active_runs.len() && active_runs[*active_cursor].0 < start_x {
        *active_cursor += 1;
    }
    let output_index = if let Some((_, _, _, output_index)) = active_runs
        .get(*active_cursor)
        .filter(|(x, run_width, run_color, _)| {
            *x == start_x && *run_width == width && *run_color == color
        }) {
        let rectangle = &mut output[*output_index].rect;
        rectangle.height += 1.0;
        *active_cursor += 1;
        *output_index
    } else {
        if output.len() == output.capacity() {
            output
                .try_reserve(1)
                .map_err(|_| crate::gpu::GpuRenderError::AllocationFailed {
                    requested_bytes: output
                        .len()
                        .saturating_add(1)
                        .saturating_mul(core::mem::size_of::<crate::gpu::GpuRectInstance>()),
                })?;
        }
        output.push(crate::gpu::GpuRectInstance::new(
            crate::gpu::GpuRect::new(start_x as f32, y as f32, width as f32, 1.0),
            crate::gpu::GpuColor::from(color),
        ));
        output.len() - 1
    };

    if next_runs.len() == next_runs.capacity() {
        next_runs
            .try_reserve(1)
            .map_err(|_| crate::gpu::GpuRenderError::AllocationFailed {
                requested_bytes: next_runs
                    .len()
                    .saturating_add(1)
                    .saturating_mul(core::mem::size_of::<(u32, u32, Color, usize)>()),
            })?;
    }
    next_runs.push((start_x, width, color, output_index));
    Ok(())
}

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)]
fn gpu_append_gradient_pixels(
    rect: Rect,
    transform: Transform2D,
    clip: Rect,
    width: u32,
    height: u32,
    mut sample: impl FnMut(crate::Vector) -> Option<Color>,
    output: &mut Vec<crate::gpu::GpuRectInstance>,
    scratch: &mut GpuAntialiasScratch,
) -> Result<(), crate::gpu::GpuRenderError> {
    if rect.width == 0 || rect.height == 0 {
        return Ok(());
    }
    let Some(inverse) = transform.inverse() else {
        return Ok(());
    };
    let left_local = rect.x as f32;
    let top_local = rect.y as f32;
    let right_local = rect.x.saturating_add(rect.width) as f32;
    let bottom_local = rect.y.saturating_add(rect.height) as f32;
    let corners = [
        transform.transform_point(crate::Vector::new(left_local, top_local)),
        transform.transform_point(crate::Vector::new(right_local, top_local)),
        transform.transform_point(crate::Vector::new(right_local, bottom_local)),
        transform.transform_point(crate::Vector::new(left_local, bottom_local)),
    ];
    if corners
        .iter()
        .any(|point| !point.x.is_finite() || !point.y.is_finite())
    {
        return Ok(());
    }
    let min_x = corners
        .iter()
        .map(|point| point.x)
        .fold(f32::INFINITY, f32::min);
    let min_y = corners
        .iter()
        .map(|point| point.y)
        .fold(f32::INFINITY, f32::min);
    let max_x = corners
        .iter()
        .map(|point| point.x)
        .fold(f32::NEG_INFINITY, f32::max);
    let max_y = corners
        .iter()
        .map(|point| point.y)
        .fold(f32::NEG_INFINITY, f32::max);
    let clip_right = clip.x.saturating_add(clip.width).min(width);
    let clip_bottom = clip.y.saturating_add(clip.height).min(height);
    let left = min_x.floor().max(clip.x as f32).min(clip_right as f32) as u32;
    let top = min_y.floor().max(clip.y as f32).min(clip_bottom as f32) as u32;
    let right = max_x.ceil().max(clip.x as f32).min(clip_right as f32) as u32;
    let bottom = max_y.ceil().max(clip.y as f32).min(clip_bottom as f32) as u32;
    if left >= right || top >= bottom {
        return Ok(());
    }
    // Reserve only when a visible, non-transparent sample is emitted.
    // Reserving the entire transformed bounds here can allocate width * height
    // instances even when most samples are transparent or outside the shape.
    let local_x_step = inverse.transform_vector(crate::Vector::new(1.0, 0.0));
    scratch.gradient_active_runs.clear();
    scratch.gradient_next_runs.clear();
    for y in top..bottom {
        scratch.gradient_next_runs.clear();
        let mut active_cursor = 0;
        let mut local =
            inverse.transform_point(crate::Vector::new(left as f32 + 0.5, y as f32 + 0.5));
        let mut run_start = left;
        let mut run_width = 0_u32;
        let mut run_color = None;

        for x in left..right {
            let color = if local.x >= left_local
                && local.y >= top_local
                && local.x < right_local
                && local.y < bottom_local
            {
                sample(local).filter(|color| color.a != 0)
            } else {
                None
            };

            match (run_color, color) {
                (Some(previous), Some(current)) if previous == current => {
                    run_width = run_width.saturating_add(1);
                }
                (previous, current) => {
                    if let Some(previous) = previous {
                        gpu_flush_gradient_run(
                            output,
                            &scratch.gradient_active_runs,
                            &mut active_cursor,
                            &mut scratch.gradient_next_runs,
                            y,
                            run_start,
                            run_width,
                            previous,
                        )?;
                    }
                    run_start = x;
                    run_width = u32::from(current.is_some());
                    run_color = current;
                }
            }

            local.x += local_x_step.x;
            local.y += local_x_step.y;
        }

        if let Some(color) = run_color {
            gpu_flush_gradient_run(
                output,
                &scratch.gradient_active_runs,
                &mut active_cursor,
                &mut scratch.gradient_next_runs,
                y,
                run_start,
                run_width,
                color,
            )?;
        }
        core::mem::swap(
            &mut scratch.gradient_active_runs,
            &mut scratch.gradient_next_runs,
        );
    }
    Ok(())
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_append_line_pixel(
    x: i64,
    y: i64,
    color: Color,
    coverage: f64,
    output: &mut Vec<crate::gpu::GpuRectInstance>,
) -> Result<(), crate::gpu::GpuRenderError> {
    let alpha = (f64::from(color.a) * coverage.clamp(0.0, 1.0)).round() as u8;
    if alpha == 0 {
        return Ok(());
    }
    output.push(crate::gpu::GpuRectInstance::new(
        crate::gpu::GpuRect::new(x as f32, y as f32, 1.0, 1.0),
        crate::gpu::GpuColor::from(Color::rgba(color.r, color.g, color.b, alpha)),
    ));
    Ok(())
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_append_native_antialiased_line(
    start: Point,
    end: Point,
    color: Color,
    clip: Rect,
    width: u32,
    height: u32,
    output: &mut Vec<crate::gpu::GpuTriangle>,
) -> Result<bool, crate::gpu::GpuRenderError> {
    // The CPU Wu rasterizer gives axis-aligned lines full pixel coverage. Keep
    // those on the exact rectangle path; MSAA geometry is useful for diagonals.
    // Restrict this approximation to opaque colors so sample-level blending
    // cannot change the ordering semantics of translucent line commands.
    if color.a != u8::MAX || start.x == end.x || start.y == end.y {
        return Ok(false);
    }
    // f32 cannot represent half-pixel centers accurately for very large
    // coordinates. Such lines retain the integer CPU-coverage implementation.
    const MAX_HALF_PIXEL_COORDINATE: i64 = 4_194_304;
    if [
        i64::from(start.x),
        i64::from(start.y),
        i64::from(end.x),
        i64::from(end.y),
    ]
    .into_iter()
    .any(|coordinate| coordinate.abs() > MAX_HALF_PIXEL_COORDINATE)
    {
        return Ok(false);
    }

    let target_bounds = Rect::new(0, 0, width, height);
    let Some(effective_clip) = clip.intersection(target_bounds) else {
        return Ok(true);
    };
    let points = [
        crate::Vector::new(start.x as f32 + 0.5, start.y as f32 + 0.5),
        crate::Vector::new(end.x as f32 + 0.5, end.y as f32 + 0.5),
    ];
    let Some([a, b, c, d]) = gpu_native_collinear_stroke_quad(&points, 0.5, StrokeCap::Square)
    else {
        return Ok(false);
    };
    let mesh = [[a, b, c], [c, b, d]];
    let gpu_color = crate::gpu::GpuColor::from(color);
    if effective_clip == target_bounds {
        output
            .try_reserve(2)
            .map_err(|_| crate::gpu::GpuRenderError::AllocationFailed {
                requested_bytes: output
                    .len()
                    .saturating_add(2)
                    .saturating_mul(core::mem::size_of::<crate::gpu::GpuTriangle>()),
            })?;
        output.push(crate::gpu::GpuTriangle::new(mesh[0], gpu_color));
        output.push(crate::gpu::GpuTriangle::new(mesh[1], gpu_color));
    } else {
        gpu_append_clipped_mesh_triangles(&mesh, effective_clip, gpu_color, output)?;
    }
    Ok(true)
}

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)]
fn gpu_append_line_pixels(
    start: Point,
    end: Point,
    color: Color,
    antialias: bool,
    clip: Rect,
    width: u32,
    height: u32,
    output: &mut Vec<crate::gpu::GpuRectInstance>,
) -> Result<(), crate::gpu::GpuRenderError> {
    if color.a == 0 || clip.width == 0 || clip.height == 0 {
        return Ok(());
    }

    // The CPU display-list renderer clips aliased line endpoints before
    // running Bresenham. Rasterizing the original segment and merely masking
    // pixels afterward changes tie-breaking at the clip boundary.
    let (start, end) = if antialias {
        (start, end)
    } else {
        let Some((clipped_start, clipped_end)) = clip_line(start, end, clip) else {
            return Ok(());
        };
        (clipped_start, clipped_end)
    };

    // Axis-aligned lines produce a contiguous run of fully covered pixels.
    // Represent that run as one rectangle instead of one instance per pixel.
    // This is exact for both the aliased and antialiased line paths.
    if start.x == end.x || start.y == end.y {
        let target = Rect::new(0, 0, width, height);
        let Some(effective_clip) = clip.intersection(target) else {
            return Ok(());
        };
        let left = i64::from(effective_clip.x);
        let top = i64::from(effective_clip.y);
        let right = left + i64::from(effective_clip.width);
        let bottom = top + i64::from(effective_clip.height);
        let (x, y, rect_width, rect_height) = if start.y == end.y {
            let y = i64::from(start.y);
            let first = i64::from(start.x).min(i64::from(end.x)).max(left);
            let last = i64::from(start.x).max(i64::from(end.x)).min(right - 1);
            if y < top || y >= bottom || first > last {
                return Ok(());
            }
            (first, y, last - first + 1, 1)
        } else {
            let x = i64::from(start.x);
            let first = i64::from(start.y).min(i64::from(end.y)).max(top);
            let last = i64::from(start.y).max(i64::from(end.y)).min(bottom - 1);
            if x < left || x >= right || first > last {
                return Ok(());
            }
            (x, first, 1, last - first + 1)
        };
        output
            .try_reserve(1)
            .map_err(|_| crate::gpu::GpuRenderError::AllocationFailed {
                requested_bytes: output
                    .len()
                    .saturating_add(1)
                    .saturating_mul(core::mem::size_of::<crate::gpu::GpuRectInstance>()),
            })?;
        output.push(crate::gpu::GpuRectInstance::new(
            crate::gpu::GpuRect::new(x as f32, y as f32, rect_width as f32, rect_height as f32),
            crate::gpu::GpuColor::from(color),
        ));
        return Ok(());
    }

    // Reserve the complete clipped line in one operation. The pixel emitter
    // below is then allocation-free, avoiding one capacity check per pixel.
    let reserve_count = if antialias {
        let steep = (i64::from(end.y) - i64::from(start.y)).abs()
            > (i64::from(end.x) - i64::from(start.x)).abs();
        let (major_start, major_end, clip_start, clip_length) = if steep {
            (
                i64::from(start.y).min(i64::from(end.y)),
                i64::from(start.y).max(i64::from(end.y)),
                i64::from(clip.y),
                i64::from(clip.height),
            )
        } else {
            (
                i64::from(start.x).min(i64::from(end.x)),
                i64::from(start.x).max(i64::from(end.x)),
                i64::from(clip.x),
                i64::from(clip.width),
            )
        };
        let first = major_start.max(clip_start);
        let last = major_end.min(clip_start.saturating_add(clip_length).saturating_sub(1));
        usize::try_from(last.saturating_sub(first).saturating_add(1).max(0))
            .unwrap_or(usize::MAX)
            .saturating_mul(2)
    } else {
        let Some((x0, y0, x1, y1)) = crate::rasterizer::clip_line(width, height, start, end) else {
            return Ok(());
        };
        usize::try_from(
            (x1 - x0)
                .abs()
                .saturating_add((y1 - y0).abs())
                .saturating_add(1),
        )
        .unwrap_or(usize::MAX)
    };
    output.try_reserve(reserve_count).map_err(|_| {
        crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: output
                .len()
                .saturating_add(reserve_count)
                .saturating_mul(core::mem::size_of::<crate::gpu::GpuRectInstance>()),
        }
    })?;

    if !antialias {
        let Some((mut x0, mut y0, mut x1, mut y1)) =
            crate::rasterizer::clip_line(width, height, start, end)
        else {
            return Ok(());
        };
        if (x0, y0) > (x1, y1) {
            core::mem::swap(&mut x0, &mut x1);
            core::mem::swap(&mut y0, &mut y1);
        }
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut error = dx + dy;
        let clip_left = i64::from(clip.x);
        let clip_top = i64::from(clip.y);
        let clip_right = clip_left + i64::from(clip.width);
        let clip_bottom = clip_top + i64::from(clip.height);
        loop {
            if x0 >= clip_left && x0 < clip_right && y0 >= clip_top && y0 < clip_bottom {
                gpu_append_line_pixel(x0, y0, color, 1.0, output)?;
            }
            if x0 == x1 && y0 == y1 {
                break;
            }
            let doubled_error = 2 * error;
            if doubled_error >= dy {
                error += dy;
                x0 += sx;
            }
            if doubled_error <= dx {
                error += dx;
                y0 += sy;
            }
        }
        return Ok(());
    }

    let (mut x0, mut y0, mut x1, mut y1) = (
        i64::from(start.x),
        i64::from(start.y),
        i64::from(end.x),
        i64::from(end.y),
    );
    let steep = (y1 - y0).abs() > (x1 - x0).abs();
    if steep {
        core::mem::swap(&mut x0, &mut y0);
        core::mem::swap(&mut x1, &mut y1);
    }
    if x0 > x1 {
        core::mem::swap(&mut x0, &mut x1);
        core::mem::swap(&mut y0, &mut y1);
    }
    if x0 == x1 {
        let (px, py) = if steep { (y0, x0) } else { (x0, y0) };
        let left = i64::from(clip.x);
        let top = i64::from(clip.y);
        if px >= left
            && py >= top
            && px < left + i64::from(clip.width)
            && py < top + i64::from(clip.height)
        {
            gpu_append_line_pixel(px, py, color, 1.0, output)?;
        }
        return Ok(());
    }

    let (major_min, major_max, minor_min, minor_max) = if steep {
        (
            i64::from(clip.y),
            i64::from(clip.y) + i64::from(clip.height) - 1,
            i64::from(clip.x),
            i64::from(clip.x) + i64::from(clip.width) - 1,
        )
    } else {
        (
            i64::from(clip.x),
            i64::from(clip.x) + i64::from(clip.width) - 1,
            i64::from(clip.y),
            i64::from(clip.y) + i64::from(clip.height) - 1,
        )
    };
    let first_x = x0.max(major_min);
    let last_x = x1.min(major_max);
    if first_x > last_x {
        return Ok(());
    }
    let gradient = (y1 - y0) as f64 / (x1 - x0) as f64;
    let mut y = y0 as f64 + gradient * (first_x - x0) as f64;
    for x in first_x..=last_x {
        let lower = y.floor();
        let upper_coverage = y - lower;
        for (minor, coverage) in [
            (lower as i64, 1.0 - upper_coverage),
            (lower as i64 + 1, upper_coverage),
        ] {
            if minor < minor_min || minor > minor_max {
                continue;
            }
            let (px, py) = if steep { (minor, x) } else { (x, minor) };
            gpu_append_line_pixel(px, py, color, coverage, output)?;
        }
        y += gradient;
    }
    Ok(())
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_axis_aligned_texture_destination(
    destination: Rect,
    transform: Transform2D,
) -> Option<(crate::gpu::GpuRect, bool, bool)> {
    // The affine matrix maps x/y independently only when its off-diagonal
    // terms are zero. Checking the matrix directly avoids relying on exact
    // equality between separately transformed corner coordinates.
    if destination.width == 0
        || destination.height == 0
        || !transform.is_finite()
        || transform.m12 != 0.0
        || transform.m21 != 0.0
        || transform.m11 == 0.0
        || transform.m22 == 0.0
    {
        return None;
    }

    let left = destination.x as f32;
    let top = destination.y as f32;
    let right = left + destination.width as f32;
    let bottom = top + destination.height as f32;
    let top_left = transform.transform_point(crate::Vector::new(left, top));
    let bottom_right = transform.transform_point(crate::Vector::new(right, bottom));
    if ![top_left.x, top_left.y, bottom_right.x, bottom_right.y]
        .into_iter()
        .all(f32::is_finite)
    {
        return None;
    }

    let transformed = crate::gpu::GpuRect::new(
        top_left.x.min(bottom_right.x),
        top_left.y.min(bottom_right.y),
        (bottom_right.x - top_left.x).abs(),
        (bottom_right.y - top_left.y).abs(),
    );
    transformed
        .is_valid()
        .then_some((transformed, transform.m11 < 0.0, transform.m22 < 0.0))
}

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)] // Keeps the translated draw's inputs explicit at this internal boundary.
#[rustfmt::skip]
fn gpu_append_texture_draw(
    texture: &Arc<Texture>,
    source: [f32; 4],
    destination: crate::gpu::GpuRect,
    flip_x: bool,
    flip_y: bool,
    filter: TextureFilter,
    clip: Rect,
    target_bounds: Rect,
    output: &mut Vec<crate::gpu::GpuTextureDraw>,
) -> Result<(), crate::gpu::GpuRenderError> {
    if !destination.is_valid() {
        return Err(crate::gpu::GpuRenderError::InvalidRectangle);
    }
    let Some(effective_clip) = clip.intersection(target_bounds) else {
        return Ok(());
    };
    let clip_left = effective_clip.x as f32;
    let clip_top = effective_clip.y as f32;
    let clip_right = effective_clip.x.saturating_add(effective_clip.width) as f32;
    let clip_bottom = effective_clip.y.saturating_add(effective_clip.height) as f32;
    let left = destination.x.max(clip_left);
    let top = destination.y.max(clip_top);
    let right = (destination.x + destination.width).min(clip_right);
    let bottom = (destination.y + destination.height).min(clip_bottom);
    if right <= left || bottom <= top {
        return Ok(());
    }
    let [source_x, source_y, source_width, source_height] = source;
    if ![source_x, source_y, source_width, source_height]
        .into_iter()
        .all(f32::is_finite)
        || source_x < 0.0
        || source_y < 0.0
        || source_width <= 0.0
        || source_height <= 0.0
        || source_x + source_width > texture.width() as f32
        || source_y + source_height > texture.height() as f32
    {
        return Err(crate::gpu::GpuRenderError::InvalidRectangle);
    }
    let scale_x = source_width / destination.width;
    let scale_y = source_height / destination.height;
    let clipped_source = [
        source_x + (if flip_x { destination.x + destination.width - right } else { left - destination.x }) * scale_x,
        source_y + (if flip_y { destination.y + destination.height - bottom } else { top - destination.y }) * scale_y,
        (right - left) * scale_x,
        (bottom - top) * scale_y,
    ];
    output.try_reserve(1).map_err(|_| crate::gpu::GpuRenderError::AllocationFailed {
        requested_bytes: output.len().saturating_add(1)
            .saturating_mul(core::mem::size_of::<crate::gpu::GpuTextureDraw>()),
    })?;
    let [clipped_x, clipped_y, clipped_width, clipped_height] = clipped_source;
    let (mut u0, mut u1, mut v0, mut v1) = (
        clipped_x / texture.width() as f32,
        (clipped_x + clipped_width) / texture.width() as f32,
        clipped_y / texture.height() as f32,
        (clipped_y + clipped_height) / texture.height() as f32,
    );
    if flip_x { core::mem::swap(&mut u0, &mut u1); }
    if flip_y { core::mem::swap(&mut v0, &mut v1); }
    let x1 = right;
    let y1 = bottom;
    let vertices = [
        [left, top, u0, v0], [x1, top, u1, v0], [left, y1, u0, v1],
        [left, y1, u0, v1], [x1, top, u1, v0], [x1, y1, u1, v1],
    ];
    let mut packed_vertices = [[0.0; 4]; 18];
    packed_vertices[..6].copy_from_slice(&vertices);
    output.push(crate::gpu::GpuTextureDraw {
        texture: Arc::clone(texture),
        source: clipped_source,
        sampling_bounds: source,
        affine_params: [0.0; 12],
        destination: crate::gpu::GpuRect::new(left, top, right - left, bottom - top),
        vertices: packed_vertices,
        vertex_count: 6,
        filter,
    });
    Ok(())
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_crop_text_layer(
    layer: &Framebuffer,
    cached_texture: Option<&Arc<Texture>>,
) -> Result<Option<(u32, u32, Arc<Texture>)>, crate::gpu::GpuRenderError> {
    let width = layer.width();
    let mut bounds = None::<(u32, u32, u32, u32)>;
    for (index, pixel) in layer.pixels().iter().enumerate() {
        if pixel.a == 0 {
            continue;
        }
        let x = (index % width as usize) as u32;
        let y = (index / width as usize) as u32;
        bounds = Some(match bounds {
            Some((left, top, right, bottom)) => {
                (left.min(x), top.min(y), right.max(x + 1), bottom.max(y + 1))
            }
            None => (x, y, x + 1, y + 1),
        });
    }
    let Some((left, top, right, bottom)) = bounds else {
        return Ok(None);
    };
    let cropped_width = right - left;
    let cropped_height = bottom - top;
    let source_width = width as usize;

    // Compare rows directly against the retained immutable texture before
    // allocating a new crop. Static text therefore avoids both CPU pixel-copy
    // allocation and a redundant GPU upload on subsequent frames.
    if let Some(cached) = cached_texture
        .filter(|texture| texture.width() == cropped_width && texture.height() == cropped_height)
    {
        let mut matches = true;
        for y in 0..cropped_height {
            let start = ((top + y) as usize) * source_width + left as usize;
            let end = start + cropped_width as usize;
            let cached_start = (y as usize) * cropped_width as usize;
            let cached_end = cached_start + cropped_width as usize;
            if layer.pixels()[start..end] != cached.pixels()[cached_start..cached_end] {
                matches = false;
                break;
            }
        }
        if matches {
            return Ok(Some((left, top, Arc::clone(cached))));
        }
    }

    let pixel_count = (cropped_width as usize)
        .checked_mul(cropped_height as usize)
        .ok_or(crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: usize::MAX,
        })?;
    let mut pixels = Vec::new();
    pixels.try_reserve_exact(pixel_count).map_err(|_| {
        crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: pixel_count.saturating_mul(core::mem::size_of::<Color>()),
        }
    })?;
    for y in top..bottom {
        let start = (y as usize) * source_width + left as usize;
        let end = start + cropped_width as usize;
        pixels.extend_from_slice(&layer.pixels()[start..end]);
    }
    // Transfer the cropped allocation directly into the immutable texture.
    // The previous borrowed-slice constructor copied every glyph pixel again.
    let cropped =
        Framebuffer::from_pixels(cropped_width, cropped_height, pixels).map_err(|_| {
            crate::gpu::GpuRenderError::AllocationFailed {
                requested_bytes: pixel_count.saturating_mul(core::mem::size_of::<Color>()),
            }
        })?;
    let texture = Arc::new(Texture::from_framebuffer_owned(cropped));
    Ok(Some((left, top, texture)))
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_append_shaped_text_run(
    commands: &[Command],
    path_clip: Rect,
    target_bounds: Rect,
    output: &mut Vec<crate::gpu::GpuTextureDraw>,
    retained_text_texture: &mut Option<Arc<Texture>>,
    texture_scratch: &mut TextureDrawScratch,
) -> Result<bool, crate::gpu::GpuRenderError> {
    let (placements, pixels) = texture_scratch.gpu_atlas_scratch_mut();
    placements.clear();
    let mut bounds = None::<(u32, u32, u32, u32)>;

    for command in commands {
        let Command::DrawShapedText {
            font,
            shaped,
            baseline,
            transform,
            pixel_size,
            color,
            clip,
        } = command
        else {
            return Ok(false);
        };
        // The direct glyph path deliberately handles untransformed runs only.
        // Rotated, scaled and sheared text keeps the established CPU reference path.
        if *transform != Transform2D::IDENTITY
            || !pixel_size.is_finite()
            || *pixel_size <= 0.0
            || !shaped.advance_x.is_finite()
            || !shaped.advance_y.is_finite()
            // Combining-mark placement has not yet reached pixel parity in the
            // direct atlas builder. Keep those runs on the proven CPU fallback.
            || shaped
                .glyphs
                .iter()
                .any(|glyph| glyph.x_offset != 0.0 || glyph.y_offset != 0.0)
        {
            return Ok(false);
        }
        let Some(effective_clip) = clip
            .intersection(target_bounds)
            .and_then(|clip| clip.intersection(path_clip))
        else {
            continue;
        };

        let mut pen_x = f64::from(baseline.x);
        let mut pen_y = f64::from(baseline.y);
        for shaped_glyph in &shaped.glyphs {
            if !shaped_glyph.x_advance.is_finite()
                || !shaped_glyph.y_advance.is_finite()
                || !shaped_glyph.x_offset.is_finite()
                || !shaped_glyph.y_offset.is_finite()
            {
                return Ok(false);
            }
            let Ok(glyph_index) = u16::try_from(shaped_glyph.glyph_id) else {
                pen_x += f64::from(shaped_glyph.x_advance);
                pen_y -= f64::from(shaped_glyph.y_advance);
                continue;
            };
            let Some(glyph) = font.0.rasterize_glyph_index(glyph_index, *pixel_size) else {
                return Ok(false);
            };
            let left = pen_x + f64::from(shaped_glyph.x_offset) + f64::from(glyph.xmin);
            let top = pen_y
                - f64::from(shaped_glyph.y_offset)
                - f64::from(glyph.ymin)
                - glyph.height as f64;
            if !left.is_finite()
                || !top.is_finite()
                || left < f64::from(i32::MIN)
                || left > f64::from(i32::MAX)
                || top < f64::from(i32::MIN)
                || top > f64::from(i32::MAX)
            {
                return Ok(false);
            }
            if glyph.width > i32::MAX as usize || glyph.height > i32::MAX as usize {
                return Ok(false);
            }

            if glyph.width > 0 && glyph.height > 0 && color.a != 0 {
                let glyph_left = left.round() as i32;
                let glyph_top = top.round() as i32;
                let x0 = i64::from(glyph_left)
                    .max(i64::from(effective_clip.x))
                    .max(0);
                let y0 = i64::from(glyph_top).max(i64::from(effective_clip.y)).max(0);
                let x1 = (i64::from(glyph_left) + glyph.width as i64)
                    .min(i64::from(
                        effective_clip.x.saturating_add(effective_clip.width),
                    ))
                    .min(i64::from(
                        target_bounds.x.saturating_add(target_bounds.width),
                    ));
                let y1 = (i64::from(glyph_top) + glyph.height as i64)
                    .min(i64::from(
                        effective_clip.y.saturating_add(effective_clip.height),
                    ))
                    .min(i64::from(
                        target_bounds.y.saturating_add(target_bounds.height),
                    ));
                if x1 > x0 && y1 > y0 {
                    let visible = (x0 as u32, y0 as u32, x1 as u32, y1 as u32);
                    bounds = Some(match bounds {
                        Some((left, top, right, bottom)) => (
                            left.min(visible.0),
                            top.min(visible.1),
                            right.max(visible.2),
                            bottom.max(visible.3),
                        ),
                        None => visible,
                    });
                    placements.try_reserve(1).map_err(|_| {
                        crate::gpu::GpuRenderError::AllocationFailed {
                            requested_bytes: placements.len().saturating_add(1).saturating_mul(
                                core::mem::size_of::<crate::texture::GpuAtlasGlyphPlacement>(),
                            ),
                        }
                    })?;
                    placements.push(crate::texture::GpuAtlasGlyphPlacement {
                        glyph,
                        left: glyph_left,
                        top: glyph_top,
                        visible,
                        color: *color,
                    });
                }
            }
            pen_x += f64::from(shaped_glyph.x_advance);
            pen_y -= f64::from(shaped_glyph.y_advance);
            if !pen_x.is_finite() || !pen_y.is_finite() {
                return Ok(false);
            }
        }
    }

    let Some((left, top, right, bottom)) = bounds else {
        return Ok(true);
    };
    let width = right - left;
    let height = bottom - top;
    let pixel_count = (width as usize).checked_mul(height as usize).ok_or(
        crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: usize::MAX,
        },
    )?;
    pixels.clear();
    pixels.try_reserve_exact(pixel_count).map_err(|_| {
        crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: pixel_count.saturating_mul(core::mem::size_of::<Color>()),
        }
    })?;
    pixels.resize(pixel_count, Color::TRANSPARENT);

    // Composite coverage in command/glyph order so overlapping marks retain
    // the same source-over behavior as the CPU glyph renderer.
    for placement in placements.iter() {
        let (x0, y0, x1, y1) = placement.visible;
        for y in y0..y1 {
            let source_y = (y as i64 - i64::from(placement.top)) as usize;
            for x in x0..x1 {
                let source_x = (x as i64 - i64::from(placement.left)) as usize;
                let coverage = placement.glyph.bitmap[source_y * placement.glyph.width + source_x];
                let alpha =
                    ((u16::from(placement.color.a) * u16::from(coverage) + 127) / 255) as u8;
                if alpha == 0 {
                    continue;
                }
                let destination_index = ((y - top) as usize) * width as usize + (x - left) as usize;
                let foreground = Color::rgba(
                    placement.color.r,
                    placement.color.g,
                    placement.color.b,
                    alpha,
                );
                pixels[destination_index] = foreground.blend_over(pixels[destination_index]);
            }
        }
    }

    let texture = if let Some(cached) = retained_text_texture.as_ref().filter(|cached| {
        cached.width() == width && cached.height() == height && cached.pixels() == pixels.as_slice()
    }) {
        Arc::clone(cached)
    } else {
        Arc::new(
            Texture::try_from_pixels(width, height, pixels).map_err(|error| match error {
                crate::texture::TextureError::AllocationFailed => {
                    crate::gpu::GpuRenderError::AllocationFailed {
                        requested_bytes: pixel_count.saturating_mul(core::mem::size_of::<Color>()),
                    }
                }
                _ => crate::gpu::GpuRenderError::InvalidRectangle,
            })?,
        )
    };
    *retained_text_texture = Some(Arc::clone(&texture));
    gpu_append_texture_draw(
        &texture,
        [0.0, 0.0, width as f32, height as f32],
        crate::gpu::GpuRect::new(left as f32, top as f32, width as f32, height as f32),
        false,
        false,
        TextureFilter::Nearest,
        target_bounds,
        target_bounds,
        output,
    )?;
    Ok(true)
}

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)] // Reuses independent renderer workspaces without bundling unrelated state.
fn gpu_append_cpu_rasterized_text_run(
    commands: &[Command],
    width: u32,
    height: u32,
    path_clip: Rect,
    target_bounds: Rect,
    output: &mut Vec<crate::gpu::GpuTextureDraw>,
    reusable_layer: &mut Option<Framebuffer>,
    reusable_layer_dirty_bounds: &mut Option<Rect>,
    retained_text_texture: &mut Option<Arc<Texture>>,
    texture_scratch: &mut TextureDrawScratch,
    stroke_scratch: &mut StrokeScratch,
) -> Result<(), crate::gpu::GpuRenderError> {
    if commands.is_empty() {
        return Ok(());
    }
    if let Some(layer) = reusable_layer.as_mut() {
        if layer.width() != width || layer.height() != height {
            layer
                .resize_and_clear(width, height, Color::TRANSPARENT)
                .map_err(|_| crate::gpu::GpuRenderError::AllocationFailed {
                    requested_bytes: (width as usize)
                        .saturating_mul(height as usize)
                        .saturating_mul(core::mem::size_of::<Color>()),
                })?;
            *reusable_layer_dirty_bounds = None;
        } else if let Some(previous_bounds) = reusable_layer_dirty_bounds.take() {
            // Only pixels touched by the previous text run can contain stale
            // glyph data. Clearing that rectangle avoids a full-target fill
            // for small UI labels while preserving transparent compositing.
            layer.fill_rect(previous_bounds, Color::TRANSPARENT);
        }
    } else {
        *reusable_layer = Some(Framebuffer::new(width, height, Color::TRANSPARENT).map_err(
            |_| {
                crate::gpu::GpuRenderError::AllocationFailed {
                    requested_bytes: (width as usize)
                        .saturating_mul(height as usize)
                        .saturating_mul(core::mem::size_of::<Color>()),
                }
            },
        )?);
        *reusable_layer_dirty_bounds = None;
    }
    let layer = reusable_layer
        .as_mut()
        .expect("text layer initialized above");
    // Replay borrowed commands into retained frame and raster workspaces. This
    // avoids reallocating a full target and texture/stroke scratch for each run.
    DisplayList::replay_commands_with_workspaces(commands, layer, texture_scratch, stroke_scratch);

    // Keep only the glyph pixels' bounding rectangle. This avoids uploading a
    // full-target transparent texture for ordinary text while preserving the
    // exact CPU shaping, hinting, transform and clipping implementation.
    let Some((left, top, texture)) = gpu_crop_text_layer(layer, retained_text_texture.as_ref())?
    else {
        *reusable_layer_dirty_bounds = None;
        return Ok(());
    };
    let cropped_width = texture.width();
    let cropped_height = texture.height();
    // Keep the latest immutable text texture alive across frames. The crop
    // helper already reused it when the dimensions and pixels were unchanged.
    *retained_text_texture = Some(Arc::clone(&texture));
    gpu_append_texture_draw(
        &texture,
        [0.0, 0.0, cropped_width as f32, cropped_height as f32],
        crate::gpu::GpuRect::new(
            left as f32,
            top as f32,
            cropped_width as f32,
            cropped_height as f32,
        ),
        false,
        false,
        TextureFilter::Nearest,
        target_bounds
            .intersection(path_clip)
            .unwrap_or(Rect::new(0, 0, 0, 0)),
        target_bounds,
        output,
    )?;
    *reusable_layer_dirty_bounds = Some(Rect::new(left, top, cropped_width, cropped_height));
    Ok(())
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_append_affine_texture_draw(
    texture: &Arc<Texture>,
    destination: Rect,
    transform: Transform2D,
    filter: TextureFilter,
    clip: Rect,
    target_bounds: Rect,
    output: &mut Vec<crate::gpu::GpuTextureDraw>,
) -> Result<(), crate::gpu::GpuRenderError> {
    if destination.width == 0 || destination.height == 0 || !transform.is_finite() {
        return Err(crate::gpu::GpuRenderError::InvalidRectangle);
    }
    let Some(inverse) = transform.inverse() else {
        return Ok(());
    };
    let Some(effective_clip) = clip.intersection(target_bounds) else {
        return Ok(());
    };
    let clip_left = effective_clip.x as f32;
    let clip_top = effective_clip.y as f32;
    let clip_right = effective_clip.x.saturating_add(effective_clip.width) as f32;
    let clip_bottom = effective_clip.y.saturating_add(effective_clip.height) as f32;
    let x0 = destination.x as f32;
    let y0 = destination.y as f32;
    let x1 = x0 + destination.width as f32;
    let y1 = y0 + destination.height as f32;
    let source_right = texture.width() as f32;
    let source_bottom = texture.height() as f32;
    if source_right < 1.0 || source_bottom < 1.0 {
        return Err(crate::gpu::GpuRenderError::InvalidRectangle);
    }
    // Nearest sampling follows the CPU affine path's floor(local_offset)
    // rule, so its UVs span the full texel edges. Bilinear sampling instead
    // maps the quad edges to the outer texel centers to avoid sampling outside
    // the source image.
    let (u0, v0, u1, v1) = match filter {
        TextureFilter::Nearest => (0.0, 0.0, 1.0, 1.0),
        TextureFilter::Bilinear => (
            0.5 / source_right,
            0.5 / source_bottom,
            (source_right - 0.5) / source_right,
            (source_bottom - 0.5) / source_bottom,
        ),
    };
    let corners = [
        crate::Vector::new(x0, y0),
        crate::Vector::new(x1, y0),
        crate::Vector::new(x1, y1),
        crate::Vector::new(x0, y1),
    ];
    // A convex quad clipped by an axis-aligned rectangle has at most eight
    // vertices. Keep both clipping buffers on the stack to avoid per-draw heap
    // allocation in the affine texture path.
    let mut polygon = [[0.0; 4]; 8];
    let mut polygon_len = 4;
    for (index, (point, uv)) in corners
        .into_iter()
        .zip([[u0, v0], [u1, v0], [u1, v1], [u0, v1]])
        .enumerate()
    {
        let transformed = transform.transform_point(point);
        if !transformed.x.is_finite() || !transformed.y.is_finite() {
            return Err(crate::gpu::GpuRenderError::InvalidRectangle);
        }
        polygon[index] = [transformed.x, transformed.y, uv[0], uv[1]];
    }
    // Sutherland–Hodgman clipping interpolates both position and UV at every
    // intersection, preserving the source mapping for rotated and sheared quads.
    for (axis, boundary, keep_greater) in [
        (0_usize, clip_left, true),
        (0, clip_right, false),
        (1, clip_top, true),
        (1, clip_bottom, false),
    ] {
        if polygon_len == 0 {
            break;
        }
        let mut clipped = [[0.0; 4]; 8];
        let mut clipped_len = 0;
        let inside = |point: &[f32; 4]| {
            if keep_greater {
                point[axis] >= boundary
            } else {
                point[axis] <= boundary
            }
        };
        let mut previous = polygon[polygon_len - 1];
        let mut previous_inside = inside(&previous);
        for current in polygon[..polygon_len].iter().copied() {
            let current_inside = inside(&current);
            if current_inside != previous_inside {
                let denominator = current[axis] - previous[axis];
                if denominator != 0.0 {
                    let t = (boundary - previous[axis]) / denominator;
                    let mut intersection = [0.0; 4];
                    for component in 0..4 {
                        intersection[component] =
                            previous[component] + (current[component] - previous[component]) * t;
                    }
                    intersection[axis] = boundary;
                    if clipped_len == clipped.len() {
                        return Err(crate::gpu::GpuRenderError::UnsupportedDisplayListCommand);
                    }
                    clipped[clipped_len] = intersection;
                    clipped_len += 1;
                }
            }
            if current_inside {
                if clipped_len == clipped.len() {
                    return Err(crate::gpu::GpuRenderError::UnsupportedDisplayListCommand);
                }
                clipped[clipped_len] = current;
                clipped_len += 1;
            }
            previous = current;
            previous_inside = current_inside;
        }
        polygon = clipped;
        polygon_len = clipped_len;
    }
    if polygon_len < 3 {
        return Ok(());
    }
    let clipped_polygon = &polygon[..polygon_len];
    let min_x = clipped_polygon
        .iter()
        .map(|p| p[0])
        .fold(f32::INFINITY, f32::min);
    let min_y = clipped_polygon
        .iter()
        .map(|p| p[1])
        .fold(f32::INFINITY, f32::min);
    let max_x = clipped_polygon
        .iter()
        .map(|p| p[0])
        .fold(f32::NEG_INFINITY, f32::max);
    let max_y = clipped_polygon
        .iter()
        .map(|p| p[1])
        .fold(f32::NEG_INFINITY, f32::max);
    let bounds = crate::gpu::GpuRect::new(min_x, min_y, max_x - min_x, max_y - min_y);
    if !bounds.is_valid() {
        return Ok(());
    }
    let triangle_vertices = (polygon_len - 2) * 3;
    let mut vertices = [[0.0; 4]; 18];
    let mut cursor = 0;
    for index in 1..polygon_len - 1 {
        for point in [polygon[0], polygon[index], polygon[index + 1]] {
            vertices[cursor] = point;
            cursor += 1;
        }
    }
    output
        .try_reserve(1)
        .map_err(|_| crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: output
                .len()
                .saturating_add(1)
                .saturating_mul(core::mem::size_of::<crate::gpu::GpuTextureDraw>()),
        })?;
    output.push(crate::gpu::GpuTextureDraw {
        texture: Arc::clone(texture),
        source: [0.0, 0.0, source_right, source_bottom],
        sampling_bounds: [0.0, 0.0, source_right, source_bottom],
        affine_params: [
            inverse.m11,
            inverse.m12,
            inverse.m21,
            inverse.m22,
            inverse.tx,
            inverse.ty,
            x0,
            y0,
            destination.width as f32,
            destination.height as f32,
            source_right,
            1.0,
        ],
        destination: bounds,
        vertices,
        vertex_count: triangle_vertices as u8,
        filter,
    });
    Ok(())
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_record_display_list_batch(
    batches: &mut Vec<crate::gpu::GpuDisplayListBatch>,
    batch: crate::gpu::GpuDisplayListBatch,
) -> Result<(), crate::gpu::GpuRenderError> {
    use crate::gpu::GpuDisplayListBatch as Batch;

    match batch {
        Batch::Rectangles { count: 0, .. }
        | Batch::Triangles { count: 0, .. }
        | Batch::Textures { count: 0, .. }
        | Batch::Gradients { count: 0, .. } => return Ok(()),
        _ => {}
    }

    if let Some(previous) = batches.last_mut() {
        let merged = match (previous, batch) {
            (
                Batch::Rectangles {
                    start,
                    count,
                    coverage,
                },
                Batch::Rectangles {
                    start: next_start,
                    count: next_count,
                    coverage: next_coverage,
                },
            ) if *coverage == next_coverage
                && *coverage != crate::gpu::GpuBatchCoverage::CpuCoverage
                && start.checked_add(*count) == Some(next_start) =>
            {
                *count = count.checked_add(next_count).ok_or(
                    crate::gpu::GpuRenderError::AllocationFailed {
                        requested_bytes: usize::MAX,
                    },
                )?;
                true
            }
            (
                Batch::Triangles {
                    start,
                    count,
                    coverage,
                },
                Batch::Triangles {
                    start: next_start,
                    count: next_count,
                    coverage: next_coverage,
                },
            ) if *coverage == next_coverage
                && *coverage != crate::gpu::GpuBatchCoverage::CpuCoverage
                && start.checked_add(*count) == Some(next_start) =>
            {
                *count = count.checked_add(next_count).ok_or(
                    crate::gpu::GpuRenderError::AllocationFailed {
                        requested_bytes: usize::MAX,
                    },
                )?;
                true
            }
            (
                Batch::Textures {
                    start,
                    count,
                    coverage,
                },
                Batch::Textures {
                    start: next_start,
                    count: next_count,
                    coverage: next_coverage,
                },
            ) if *coverage == next_coverage
                && *coverage != crate::gpu::GpuBatchCoverage::CpuCoverage
                && start.checked_add(*count) == Some(next_start) =>
            {
                *count = count.checked_add(next_count).ok_or(
                    crate::gpu::GpuRenderError::AllocationFailed {
                        requested_bytes: usize::MAX,
                    },
                )?;
                true
            }
            (
                Batch::Gradients {
                    start,
                    count,
                    coverage,
                },
                Batch::Gradients {
                    start: next_start,
                    count: next_count,
                    coverage: next_coverage,
                },
            ) if *coverage == next_coverage
                && *coverage != crate::gpu::GpuBatchCoverage::CpuCoverage
                && start.checked_add(*count) == Some(next_start) =>
            {
                *count = count.checked_add(next_count).ok_or(
                    crate::gpu::GpuRenderError::AllocationFailed {
                        requested_bytes: usize::MAX,
                    },
                )?;
                true
            }
            _ => false,
        };
        if merged {
            return Ok(());
        }
    }

    batches
        .try_reserve(1)
        .map_err(|_| crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: batches
                .len()
                .saturating_add(1)
                .saturating_mul(core::mem::size_of::<crate::gpu::GpuDisplayListBatch>()),
        })?;
    batches.push(batch);
    Ok(())
}
#[cfg(feature = "gpu-wgpu")]
fn gpu_append_clipped_mesh_triangles(
    mesh: &[[crate::Vector; 3]],
    clip: Rect,
    color: crate::gpu::GpuColor,
    output: &mut Vec<crate::gpu::GpuTriangle>,
) -> Result<(), crate::gpu::GpuRenderError> {
    let left = clip.x as f32;
    let top = clip.y as f32;
    let right = clip.x.saturating_add(clip.width) as f32;
    let bottom = clip.y.saturating_add(clip.height) as f32;
    // A triangle clipped against a rectangle has at most seven vertices.
    // Fixed-size scratch keeps this hot path allocation-free per triangle.
    for triangle in mesh {
        let mut polygon = [crate::Vector::new(0.0, 0.0); 8];
        let mut polygon_len = 3;
        polygon[..3].copy_from_slice(triangle);

        for boundary in 0..4 {
            if polygon_len == 0 {
                break;
            }
            let mut next = [crate::Vector::new(0.0, 0.0); 8];
            let mut next_len = 0;
            let inside = |point: crate::Vector| match boundary {
                0 => point.x >= left,
                1 => point.x <= right,
                2 => point.y >= top,
                _ => point.y <= bottom,
            };
            let intersect = |start: crate::Vector, end: crate::Vector| {
                if boundary < 2 {
                    let x = if boundary == 0 { left } else { right };
                    let delta = end.x - start.x;
                    let t = if delta == 0.0 {
                        0.0
                    } else {
                        (x - start.x) / delta
                    };
                    crate::Vector::new(x, start.y + (end.y - start.y) * t)
                } else {
                    let y = if boundary == 2 { top } else { bottom };
                    let delta = end.y - start.y;
                    let t = if delta == 0.0 {
                        0.0
                    } else {
                        (y - start.y) / delta
                    };
                    crate::Vector::new(start.x + (end.x - start.x) * t, y)
                }
            };

            let mut previous = polygon[polygon_len - 1];
            let mut previous_inside = inside(previous);
            for current in polygon[..polygon_len].iter().copied() {
                let current_inside = inside(current);
                if current_inside != previous_inside && next_len < next.len() {
                    next[next_len] = intersect(previous, current);
                    next_len += 1;
                }
                if current_inside && next_len < next.len() {
                    next[next_len] = current;
                    next_len += 1;
                }
                previous = current;
                previous_inside = current_inside;
            }
            polygon = next;
            polygon_len = next_len;
        }

        if polygon_len >= 3 {
            output.try_reserve(polygon_len - 2).map_err(|_| {
                crate::gpu::GpuRenderError::AllocationFailed {
                    requested_bytes: output
                        .len()
                        .saturating_add(polygon_len - 2)
                        .saturating_mul(core::mem::size_of::<crate::gpu::GpuTriangle>()),
                }
            })?;
            let first = polygon[0];
            for index in 1..(polygon_len - 1) {
                let points = [first, polygon[index], polygon[index + 1]];
                if points
                    .iter()
                    .all(|point| point.x.is_finite() && point.y.is_finite())
                {
                    output.push(crate::gpu::GpuTriangle::new(points, color));
                }
            }
        }
    }
    Ok(())
}

#[cfg(feature = "gpu-wgpu")]
#[allow(dead_code)]
fn gpu_append_rect_triangles(
    rect: crate::gpu::GpuRect,
    color: crate::gpu::GpuColor,
    output: &mut Vec<crate::gpu::GpuTriangle>,
) -> Result<(), crate::gpu::GpuRenderError> {
    let left = rect.x;
    let top = rect.y;
    let right = rect.x + rect.width;
    let bottom = rect.y + rect.height;
    let top_left = crate::Vector::new(left, top);
    let top_right = crate::Vector::new(right, top);
    let bottom_right = crate::Vector::new(right, bottom);
    let bottom_left = crate::Vector::new(left, bottom);

    output
        .try_reserve(2)
        .map_err(|_| crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: output
                .len()
                .saturating_add(2)
                .saturating_mul(core::mem::size_of::<crate::gpu::GpuTriangle>()),
        })?;
    output.push(crate::gpu::GpuTriangle::new(
        [top_left, top_right, bottom_right],
        color,
    ));
    output.push(crate::gpu::GpuTriangle::new(
        [top_left, bottom_right, bottom_left],
        color,
    ));
    Ok(())
}

/// Converts a flattened vector fill into pixel-row spans for the initial GPU
/// path backend. Curves are already flattened by DisplayList recording; this
/// scan conversion handles concavity, multiple contours, and both fill rules.
#[cfg(feature = "gpu-wgpu")]
#[allow(dead_code)]
fn gpu_append_path_scanlines(
    geometry: &FlattenedPath,
    fill_rule: PathFillRule,
    clip: Rect,
    color: Color,
    output: &mut Vec<crate::gpu::GpuRectInstance>,
    scratch: &mut GpuAntialiasScratch,
) -> Result<(), crate::gpu::GpuRenderError> {
    let edge_capacity = geometry
        .subpaths
        .iter()
        .filter(|subpath| subpath.closed && subpath.points.len() >= 3)
        .try_fold(0_usize, |total, subpath| {
            total.checked_add(subpath.points.len())
        })
        .ok_or(crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: usize::MAX,
        })?;
    let edges = &mut scratch.scanline_edges;
    edges.clear();
    edges.try_reserve_exact(edge_capacity).map_err(|_| {
        crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: edge_capacity.saturating_mul(core::mem::size_of::<(
                f64,
                f64,
                f64,
                f64,
                i32,
            )>()),
        }
    })?;

    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for subpath in geometry
        .subpaths
        .iter()
        .filter(|subpath| subpath.closed && subpath.points.len() >= 3)
    {
        for index in 0..subpath.points.len() {
            let a = subpath.points[index];
            let b = subpath.points[(index + 1) % subpath.points.len()];
            if !a.x.is_finite() || !a.y.is_finite() || !b.x.is_finite() || !b.y.is_finite() {
                return Err(crate::gpu::GpuRenderError::UnsupportedDisplayListCommand);
            }
            min_y = min_y.min(a.y).min(b.y);
            max_y = max_y.max(a.y).max(b.y);
            if a.y == b.y {
                continue;
            }
            let (lower, upper) = if a.y < b.y { (a, b) } else { (b, a) };
            let slope = (f64::from(upper.x) - f64::from(lower.x))
                / (f64::from(upper.y) - f64::from(lower.y));
            edges.push((
                f64::from(lower.y),
                f64::from(upper.y),
                f64::from(lower.x),
                slope,
                if a.y < b.y { 1 } else { -1 },
            ));
        }
    }
    if edges.is_empty() {
        return Ok(());
    }

    let clip_bottom = clip.y.saturating_add(clip.height);
    let clip_right = clip.x.saturating_add(clip.width);
    let first_y = (min_y.floor().max(clip.y as f32).min(clip_bottom as f32)) as u32;
    let last_y = (max_y.ceil().max(clip.y as f32).min(clip_bottom as f32)) as u32;
    let intersections = &mut scratch.scanline_intersections;
    intersections.clear();
    intersections.try_reserve_exact(edges.len()).map_err(|_| {
        crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: edges
                .len()
                .saturating_mul(core::mem::size_of::<(f64, i32)>()),
        }
    })?;
    let gpu_color = crate::gpu::GpuColor::from(color);
    let spans = &mut scratch.scanline_spans;
    spans.clear();
    spans.try_reserve_exact(edges.len() / 2 + 1).map_err(|_| {
        crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: edges
                .len()
                .saturating_mul(core::mem::size_of::<(f64, f64)>()),
        }
    })?;

    // Merge identical spans on adjacent rows so large path interiors become
    // taller GPU instances instead of one rectangle per scanline.
    type ActiveSpan = (u32, u32, usize);
    let active_spans = &mut scratch.active_spans;
    let next_spans = &mut scratch.next_spans;
    active_spans.clear();
    next_spans.clear();

    for y in first_y..last_y {
        let sample_y = f64::from(y) + 0.5;
        intersections.clear();
        spans.clear();
        for &(edge_min_y, edge_max_y, min_x, slope, winding) in edges.iter() {
            if edge_min_y <= sample_y && sample_y < edge_max_y {
                intersections.push((min_x + (sample_y - edge_min_y) * slope, winding));
            }
        }
        intersections.sort_unstable_by(|left, right| left.0.total_cmp(&right.0));

        match fill_rule {
            PathFillRule::EvenOdd => {
                for pair in intersections.chunks_exact(2) {
                    spans.push((pair[0].0, pair[1].0));
                }
            }
            PathFillRule::NonZero => {
                let mut winding = 0_i32;
                let mut span_start = None;
                let mut index = 0;
                while index < intersections.len() {
                    let x = intersections[index].0;
                    let previous = winding;
                    while index < intersections.len() && intersections[index].0 == x {
                        winding += intersections[index].1;
                        index += 1;
                    }
                    if previous == 0 && winding != 0 {
                        span_start = Some(x);
                    } else if previous != 0 && winding == 0 {
                        if let Some(start) = span_start.take() {
                            spans.push((start, x));
                        }
                    }
                }
            }
            PathFillRule::EvenOddAntialiased | PathFillRule::NonZeroAntialiased => {
                return Err(crate::gpu::GpuRenderError::UnsupportedDisplayListCommand);
            }
        }

        next_spans.clear();
        let mut active_index = 0_usize;
        for &(span_left, span_right) in spans.iter() {
            let left = ((span_left - 0.5).ceil().max(f64::from(clip.x))) as u32;
            let right = ((span_right - 0.5).ceil().max(f64::from(clip.x))) as u32;
            let left = left.min(clip_right);
            let right = right.min(clip_right);
            if left >= right {
                continue;
            }

            while active_index < active_spans.len() && active_spans[active_index].0 < left {
                active_index += 1;
            }
            let matching_output = active_spans.get(active_index).and_then(
                |(active_left, active_right, output_index)| {
                    (*active_left == left && *active_right == right).then_some(*output_index)
                },
            );
            if let Some(output_index) = matching_output {
                output[output_index].rect.height += 1.0;
                next_spans.try_reserve(1).map_err(|_| {
                    crate::gpu::GpuRenderError::AllocationFailed {
                        requested_bytes: next_spans
                            .len()
                            .saturating_add(1)
                            .saturating_mul(core::mem::size_of::<ActiveSpan>()),
                    }
                })?;
                next_spans.push((left, right, output_index));
            } else {
                output.try_reserve(1).map_err(|_| {
                    crate::gpu::GpuRenderError::AllocationFailed {
                        requested_bytes: output
                            .len()
                            .saturating_add(1)
                            .saturating_mul(core::mem::size_of::<crate::gpu::GpuRectInstance>()),
                    }
                })?;
                let output_index = output.len();
                output.push(crate::gpu::GpuRectInstance::new(
                    crate::gpu::GpuRect::new(left as f32, y as f32, (right - left) as f32, 1.0),
                    gpu_color,
                ));
                next_spans.try_reserve(1).map_err(|_| {
                    crate::gpu::GpuRenderError::AllocationFailed {
                        requested_bytes: next_spans
                            .len()
                            .saturating_add(1)
                            .saturating_mul(core::mem::size_of::<ActiveSpan>()),
                    }
                })?;
                next_spans.push((left, right, output_index));
            }
        }
        core::mem::swap(active_spans, next_spans);
    }
    Ok(())
}

#[cfg(feature = "gpu-wgpu")]
fn gpu_axis_aligned_quad(geometry: &FlattenedPath) -> Option<crate::gpu::GpuRect> {
    if geometry.subpaths.len() != 1 {
        return None;
    }
    let subpath = &geometry.subpaths[0];
    if !subpath.closed || subpath.points.len() != 4 {
        return None;
    }

    // Fast path for the contour shape recorded by `fill_rect`: consecutive
    // points alternate between sharing a y and an x (or the mirrored order),
    // so the opposite corners alone define the rectangle. This accepts exactly
    // the four-distinct-adjacent-corner contours the general path accepts.
    let p = &subpath.points;
    let horizontal_first =
        p[0].y == p[1].y && p[1].x == p[2].x && p[2].y == p[3].y && p[3].x == p[0].x;
    let vertical_first =
        p[0].x == p[1].x && p[1].y == p[2].y && p[2].x == p[3].x && p[3].y == p[0].y;
    if horizontal_first || vertical_first {
        let (x0, y0, x1, y1) = (p[0].x, p[0].y, p[2].x, p[2].y);
        if x0.is_finite()
            && y0.is_finite()
            && x1.is_finite()
            && y1.is_finite()
            && x0 != x1
            && y0 != y1
        {
            let (min_x, max_x) = if x0 < x1 { (x0, x1) } else { (x1, x0) };
            let (min_y, max_y) = if y0 < y1 { (y0, y1) } else { (y1, y0) };
            return Some(crate::gpu::GpuRect::new(
                min_x,
                min_y,
                max_x - min_x,
                max_y - min_y,
            ));
        }
    }

    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for point in &subpath.points {
        if !point.x.is_finite() || !point.y.is_finite() {
            return None;
        }
        min_x = min_x.min(point.x);
        min_y = min_y.min(point.y);
        max_x = max_x.max(point.x);
        max_y = max_y.max(point.y);
    }
    if max_x <= min_x || max_y <= min_y {
        return None;
    }

    let mut corners = [false; 4];
    let mut order = [0_usize; 4];
    for (index, point) in subpath.points.iter().enumerate() {
        let corner = if point.x == min_x && point.y == min_y {
            0
        } else if point.x == max_x && point.y == min_y {
            1
        } else if point.x == min_x && point.y == max_y {
            2
        } else if point.x == max_x && point.y == max_y {
            3
        } else {
            return None;
        };
        if corners[corner] {
            return None;
        }
        corners[corner] = true;
        order[index] = corner;
    }
    if !corners.into_iter().all(|present| present)
        || (0..4).any(|index| (order[index] ^ order[(index + 1) % 4]) == 3)
    {
        return None;
    }

    Some(crate::gpu::GpuRect::new(
        min_x,
        min_y,
        max_x - min_x,
        max_y - min_y,
    ))
}

fn triangle_path(a: Point, b: Point, c: Point) -> Path {
    let mut path = Path::new();
    path.move_to(crate::Vector::new(a.x as f32, a.y as f32))
        .line_to(crate::Vector::new(b.x as f32, b.y as f32))
        .line_to(crate::Vector::new(c.x as f32, c.y as f32))
        .close();
    path
}

fn rectangle_path(rect: Rect) -> Path {
    let left = rect.x as f32;
    let top = rect.y as f32;
    let right = rect.x.saturating_add(rect.width) as f32;
    let bottom = rect.y.saturating_add(rect.height) as f32;
    let mut path = Path::new();
    path.move_to(crate::Vector::new(left, top))
        .line_to(crate::Vector::new(right, top))
        .line_to(crate::Vector::new(right, bottom))
        .line_to(crate::Vector::new(left, bottom))
        .close();
    path
}

fn stroke_rectangle_path(rect: Rect) -> Path {
    let left = rect.x as f32 + 0.5;
    let top = rect.y as f32 + 0.5;
    let right = rect.x.saturating_add(rect.width) as f32 - 0.5;
    let bottom = rect.y.saturating_add(rect.height) as f32 - 0.5;
    let mut path = Path::new();
    path.move_to(crate::Vector::new(left, top))
        .line_to(crate::Vector::new(right, top))
        .line_to(crate::Vector::new(right, bottom))
        .line_to(crate::Vector::new(left, bottom))
        .close();
    path
}

fn clip_line(start: Point, end: Point, clip: Rect) -> Option<(Point, Point)> {
    if clip.width == 0 || clip.height == 0 {
        return None;
    }
    let left = f64::from(clip.x);
    let top = f64::from(clip.y);
    let right = (u64::from(clip.x) + u64::from(clip.width) - 1) as f64;
    let bottom = (u64::from(clip.y) + u64::from(clip.height) - 1) as f64;
    let (x0, y0) = (f64::from(start.x), f64::from(start.y));
    let (dx, dy) = (f64::from(end.x) - x0, f64::from(end.y) - y0);
    let p = [-dx, dx, -dy, dy];
    let q = [x0 - left, right - x0, y0 - top, bottom - y0];
    let (mut enter, mut leave) = (0.0_f64, 1.0_f64);

    for index in 0..4 {
        if p[index] == 0.0 {
            if q[index] < 0.0 {
                return None;
            }
            continue;
        }
        let ratio = q[index] / p[index];
        if p[index] < 0.0 {
            enter = enter.max(ratio);
        } else {
            leave = leave.min(ratio);
        }
        if enter > leave {
            return None;
        }
    }

    let point = |amount: f64| {
        Point::new(
            (x0 + amount * dx).round().clamp(left, right) as i32,
            (y0 + amount * dy).round().clamp(top, bottom) as i32,
        )
    };
    Some((point(enter), point(leave)))
}

const CURVE_KAPPA: f32 = 0.552_284_8;

fn ellipse_path(center: Point, radius_x: u32, radius_y: u32) -> Path {
    let cx = center.x as f32;
    let cy = center.y as f32;
    let rx = radius_x as f32;
    let ry = radius_y as f32;
    let kx = rx * CURVE_KAPPA;
    let ky = ry * CURVE_KAPPA;
    let mut path = Path::new();
    path.move_to(crate::Vector::new(cx + rx, cy))
        .cubic_to(
            crate::Vector::new(cx + rx, cy + ky),
            crate::Vector::new(cx + kx, cy + ry),
            crate::Vector::new(cx, cy + ry),
        )
        .cubic_to(
            crate::Vector::new(cx - kx, cy + ry),
            crate::Vector::new(cx - rx, cy + ky),
            crate::Vector::new(cx - rx, cy),
        )
        .cubic_to(
            crate::Vector::new(cx - rx, cy - ky),
            crate::Vector::new(cx - kx, cy - ry),
            crate::Vector::new(cx, cy - ry),
        )
        .cubic_to(
            crate::Vector::new(cx + kx, cy - ry),
            crate::Vector::new(cx + rx, cy - ky),
            crate::Vector::new(cx + rx, cy),
        )
        .close();
    path
}

fn rounded_rect_path(rect: Rect, radius: u32) -> Path {
    let left = rect.x as f32;
    let top = rect.y as f32;
    let right = (u64::from(rect.x) + u64::from(rect.width)) as f32;
    let bottom = (u64::from(rect.y) + u64::from(rect.height)) as f32;
    let radius = radius.min(rect.width.min(rect.height) / 2) as f32;
    let k = radius * CURVE_KAPPA;
    let mut path = Path::new();
    path.move_to(crate::Vector::new(left + radius, top))
        .line_to(crate::Vector::new(right - radius, top))
        .cubic_to(
            crate::Vector::new(right - radius + k, top),
            crate::Vector::new(right, top + radius - k),
            crate::Vector::new(right, top + radius),
        )
        .line_to(crate::Vector::new(right, bottom - radius))
        .cubic_to(
            crate::Vector::new(right, bottom - radius + k),
            crate::Vector::new(right - radius + k, bottom),
            crate::Vector::new(right - radius, bottom),
        )
        .line_to(crate::Vector::new(left + radius, bottom))
        .cubic_to(
            crate::Vector::new(left + radius - k, bottom),
            crate::Vector::new(left, bottom - radius + k),
            crate::Vector::new(left, bottom - radius),
        )
        .line_to(crate::Vector::new(left, top + radius))
        .cubic_to(
            crate::Vector::new(left, top + radius - k),
            crate::Vector::new(left + radius - k, top),
            crate::Vector::new(left + radius, top),
        )
        .close();
    path
}

#[cfg(feature = "gpu-wgpu")]
#[allow(dead_code)]
#[derive(Default)]
pub(crate) struct GpuAntialiasScratch {
    coverage: Option<Framebuffer>,
    transformed_geometry: FlattenedPath,
    active_runs: Vec<(usize, usize, u8, usize)>,
    next_runs: Vec<(usize, usize, u8, usize)>,
    scanline_edges: Vec<(f64, f64, f64, f64, i32)>,
    scanline_intersections: Vec<(f64, i32)>,
    scanline_spans: Vec<(f64, f64)>,
    active_spans: Vec<(u32, u32, usize)>,
    next_spans: Vec<(u32, u32, usize)>,
    coverage_rectangles: Vec<crate::gpu::GpuRectInstance>,
    gradient_active_runs: Vec<(u32, u32, Color, usize)>,
    gradient_next_runs: Vec<(u32, u32, Color, usize)>,
    stroke: StrokeScratch,
}

#[cfg(feature = "gpu-wgpu")]
impl GpuAntialiasScratch {
    /// Drops retained CPU coverage, geometry and scan-conversion scratch.
    pub(crate) fn release(&mut self) {
        *self = Self::default();
    }
}

#[cfg(feature = "gpu-wgpu")]
#[allow(clippy::too_many_arguments)]
fn gpu_append_antialiased_path(
    geometry: &FlattenedPath,
    fill_rule: PathFillRule,
    clip: Rect,
    color: Color,
    width: u32,
    height: u32,
    output: &mut Vec<crate::gpu::GpuRectInstance>,
    scratch: &mut GpuAntialiasScratch,
) -> Result<(), crate::gpu::GpuRenderError> {
    if width == 0 || height == 0 || clip.width == 0 || clip.height == 0 || color.a == 0 {
        return Ok(());
    }

    // Restrict the temporary CPU coverage surface to the path's clipped bounds.
    // Small paths should not require a target-sized allocation.
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut has_closed_contour = false;
    for subpath in geometry
        .subpaths
        .iter()
        .filter(|subpath| subpath.closed && subpath.points.len() >= 3)
    {
        has_closed_contour = true;
        for point in &subpath.points {
            if !point.x.is_finite() || !point.y.is_finite() {
                return Err(crate::gpu::GpuRenderError::UnsupportedDisplayListCommand);
            }
            min_x = min_x.min(point.x);
            min_y = min_y.min(point.y);
            max_x = max_x.max(point.x);
            max_y = max_y.max(point.y);
        }
    }
    if !has_closed_contour {
        return Ok(());
    }

    let clip_right = clip.x.saturating_add(clip.width);
    let clip_bottom = clip.y.saturating_add(clip.height);
    let left = min_x.floor().max(clip.x as f32).min(clip_right as f32) as u32;
    let top = min_y.floor().max(clip.y as f32).min(clip_bottom as f32) as u32;
    let right = max_x.ceil().max(clip.x as f32).min(clip_right as f32) as u32;
    let bottom = max_y.ceil().max(clip.y as f32).min(clip_bottom as f32) as u32;
    if left >= right || top >= bottom {
        return Ok(());
    }

    geometry
        .try_transformed_into(
            Transform2D::translation(-(left as f32), -(top as f32)),
            &mut scratch.transformed_geometry,
        )
        .map_err(|_| crate::gpu::GpuRenderError::UnsupportedDisplayListCommand)?;
    let local_geometry = &scratch.transformed_geometry;
    let local_clip = Rect::new(0, 0, right - left, bottom - top);
    let requested_bytes = (local_clip.width as usize)
        .saturating_mul(local_clip.height as usize)
        .saturating_mul(core::mem::size_of::<Color>());
    let coverage = match scratch.coverage.as_mut() {
        Some(coverage) => {
            coverage
                .resize_and_clear(local_clip.width, local_clip.height, Color::TRANSPARENT)
                .map_err(|_| crate::gpu::GpuRenderError::AllocationFailed { requested_bytes })?;
            coverage
        }
        None => {
            scratch.coverage = Some(
                Framebuffer::new(local_clip.width, local_clip.height, Color::TRANSPARENT).map_err(
                    |_| crate::gpu::GpuRenderError::AllocationFailed { requested_bytes },
                )?,
            );
            scratch
                .coverage
                .as_mut()
                .ok_or(crate::gpu::GpuRenderError::AllocationFailed { requested_bytes })?
        }
    };

    let result = match fill_rule {
        PathFillRule::EvenOddAntialiased => {
            fill_flattened_path_even_odd_aa_clipped(coverage, local_geometry, color, local_clip)
        }
        PathFillRule::NonZeroAntialiased => {
            fill_flattened_path_non_zero_aa_clipped(coverage, local_geometry, color, local_clip)
        }
        PathFillRule::EvenOdd | PathFillRule::NonZero => {
            return Err(crate::gpu::GpuRenderError::UnsupportedDisplayListCommand);
        }
    };
    result.map_err(|_| crate::gpu::GpuRenderError::AllocationFailed { requested_bytes })?;

    // Merge identical horizontal coverage runs on consecutive rows into
    // taller rectangles. This keeps large flat interiors compact in the GPU
    // batch while preserving per-pixel alpha transitions along curved edges.
    type ActiveRun = (usize, usize, u8, usize);
    scratch.active_runs.clear();
    scratch.next_runs.clear();
    let active_runs = &mut scratch.active_runs;
    let next_runs = &mut scratch.next_runs;
    let row_width = local_clip.width as usize;
    // A row of N pixels contains at most ceil(N / 2) non-empty runs.
    // Reserve that bound once per workspace instead of asking Vec to reserve
    // for every individual run in the hot scanline loop.
    let max_row_runs = row_width.saturating_add(1) / 2;
    active_runs.try_reserve(max_row_runs).map_err(|_| {
        crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: max_row_runs.saturating_mul(core::mem::size_of::<ActiveRun>()),
        }
    })?;
    next_runs.try_reserve(max_row_runs).map_err(|_| {
        crate::gpu::GpuRenderError::AllocationFailed {
            requested_bytes: max_row_runs.saturating_mul(core::mem::size_of::<ActiveRun>()),
        }
    })?;

    for (y, row) in coverage.pixels().chunks_exact(row_width).enumerate() {
        next_runs.clear();
        let mut run_start = 0_usize;
        let mut run_alpha = 0_u8;
        let mut active_index = 0_usize;

        for x in 0..=row_width {
            let alpha = row.get(x).map_or(0, |pixel| pixel.a);
            if alpha == run_alpha {
                continue;
            }

            if run_alpha != 0 {
                let run_width = x - run_start;
                while active_index < active_runs.len() && active_runs[active_index].0 < run_start {
                    active_index += 1;
                }
                let matching_output = active_runs.get(active_index).and_then(
                    |(start, width, alpha, output_index)| {
                        (*start == run_start && *width == run_width && *alpha == run_alpha)
                            .then_some(*output_index)
                    },
                );
                if let Some(output_index) = matching_output {
                    output[output_index].rect.height += 1.0;
                    next_runs.push((run_start, run_width, run_alpha, output_index));
                } else {
                    output.try_reserve(1).map_err(|_| {
                        crate::gpu::GpuRenderError::AllocationFailed {
                            requested_bytes:
                                output
                                    .len()
                                    .saturating_add(1)
                                    .saturating_mul(
                                        core::mem::size_of::<crate::gpu::GpuRectInstance>(),
                                    ),
                        }
                    })?;
                    let output_index = output.len();
                    output.push(crate::gpu::GpuRectInstance::new(
                        crate::gpu::GpuRect::new(
                            left.saturating_add(run_start as u32) as f32,
                            top.saturating_add(y as u32) as f32,
                            run_width as f32,
                            1.0,
                        ),
                        crate::gpu::GpuColor::from(Color::rgba(
                            color.r, color.g, color.b, run_alpha,
                        )),
                    ));
                    next_runs.push((run_start, run_width, run_alpha, output_index));
                }
            }

            run_start = x;
            run_alpha = alpha;
        }

        core::mem::swap(active_runs, next_runs);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "gpu-wgpu")]
    use super::gpu_crop_text_layer;
    use super::DisplayList;
    #[cfg(feature = "gpu-wgpu")]
    use crate::rasterizer::Gradient;
    #[cfg(feature = "gpu-wgpu")]
    use crate::texture::TextureDrawScratch;
    #[cfg(feature = "gpu-wgpu")]
    use crate::Path;
    use crate::{ClipFillRule, Color, Framebuffer, Point, Rect, StrokeStyle, Transform2D};

    #[test]
    fn path_clip_limits_recorded_draws_and_restores_parent_state() {
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(1.0, 1.0))
            .line_to(crate::Vector::new(7.0, 1.0))
            .line_to(crate::Vector::new(1.0, 7.0))
            .close();

        let mut list = DisplayList::new();
        list.fill_rect(Rect::new(0, 0, 8, 8), Color::BLUE);
        list.push_clip_path(path, Transform2D::IDENTITY, 0.1, ClipFillRule::EvenOdd)
            .unwrap();
        list.fill_rect(Rect::new(0, 0, 8, 8), Color::RED);
        assert!(list.pop_clip_path());
        list.fill_rect(Rect::new(0, 0, 1, 1), Color::GREEN);

        let mut target = Framebuffer::new(8, 8, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(stats.commands_skipped, 0);
        assert_eq!(target.get_pixel(2, 2), Some(Color::RED));
        assert_eq!(target.get_pixel(7, 7), Some(Color::BLUE));
        assert_eq!(target.get_pixel(0, 0), Some(Color::GREEN));
    }

    #[test]
    fn path_clip_rejects_invalid_tolerance_and_unmatched_pop() {
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(1.0, 1.0))
            .line_to(crate::Vector::new(5.0, 1.0))
            .line_to(crate::Vector::new(1.0, 5.0))
            .close();
        let mut list = DisplayList::new();
        assert!(!list.pop_clip_path());
        assert!(matches!(
            list.push_clip_path(path, Transform2D::IDENTITY, 0.0, ClipFillRule::EvenOdd),
            Err(super::DisplayListError::InvalidClipPath)
        ));
        assert!(list.is_empty());
    }

    #[test]
    fn borrowed_command_replay_matches_display_list_replay() {
        let mut list = DisplayList::new();
        list.fill_rect(Rect::new(1, 1, 4, 3), Color::RED);
        list.fill_rect(Rect::new(3, 2, 3, 3), Color::BLUE);

        let mut regular_target = Framebuffer::new(8, 8, Color::BLACK).unwrap();
        let regular_stats = list.replay(&mut regular_target);

        let mut borrowed_target = Framebuffer::new(8, 8, Color::BLACK).unwrap();
        let mut texture_scratch = super::TextureDrawScratch::default();
        let mut stroke_scratch = super::StrokeScratch::default();
        let borrowed_stats = DisplayList::replay_commands_with_workspaces(
            &list.commands,
            &mut borrowed_target,
            &mut texture_scratch,
            &mut stroke_scratch,
        );

        assert_eq!(regular_stats, borrowed_stats);
        for y in 0..8 {
            for x in 0..8 {
                assert_eq!(
                    regular_target.get_pixel(x, y),
                    borrowed_target.get_pixel(x, y),
                    "borrowed replay differs at ({x}, {y})",
                );
            }
        }
    }

    #[test]
    fn fallible_rect_and_texture_recording_preserves_order_and_rejects_invalid_regions() {
        use crate::{Texture, TextureFilter};
        use std::sync::Arc;
        let mut list = DisplayList::try_with_capacity(4).unwrap();
        list.try_fill_rect(Rect::new(1, 1, 3, 3), Color::RED)
            .unwrap();
        list.try_stroke_rect(Rect::new(0, 0, 6, 6), Color::WHITE)
            .unwrap();
        let texture = Arc::new(Texture::try_from_pixels(2, 2, &[Color::BLUE; 4]).unwrap());
        assert!(list
            .try_draw_texture_region(
                Arc::clone(&texture),
                Rect::new(0, 0, 2, 2),
                Rect::new(4, 4, 2, 2),
                TextureFilter::Nearest
            )
            .unwrap());
        assert!(!list
            .try_draw_texture_region(
                Arc::clone(&texture),
                Rect::new(1, 1, 2, 2),
                Rect::new(4, 4, 2, 2),
                TextureFilter::Nearest
            )
            .unwrap());
        let mut target = Framebuffer::new(8, 8, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(stats.commands_submitted, 3);
        assert_eq!(stats.commands_executed, 3);
        assert_eq!(target.get_pixel(2, 2), Some(Color::RED));
        assert_eq!(target.get_pixel(4, 4), Some(Color::BLUE));
    }

    #[test]
    fn replay_skips_commands_whose_recorded_clip_misses_target() {
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(100, 100, 20, 20));
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(100.0, 100.0))
            .line_to(crate::Vector::new(120.0, 100.0))
            .line_to(crate::Vector::new(120.0, 120.0))
            .close();
        list.fill_path(path, Transform2D::IDENTITY, Color::RED, 0.1)
            .unwrap();
        list.pop_clip();

        let mut target = Framebuffer::new(16, 16, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(stats.commands_submitted, 1);
        assert_eq!(stats.commands_executed, 0);
        assert_eq!(stats.commands_skipped, 1);
        assert!(target.pixels().iter().all(|pixel| *pixel == Color::BLACK));
    }

    #[test]
    fn display_list_capacity_is_reused_between_frames() {
        let mut list = DisplayList::with_capacity(8);
        assert!(list.command_capacity() >= 8);
        let initial_capacity = list.command_capacity();

        for index in 0..8 {
            list.fill_rect(Rect::new(index, 0, 1, 1), Color::WHITE);
        }
        assert_eq!(list.len(), 8);
        assert_eq!(list.command_capacity(), initial_capacity);

        list.clear();
        assert_eq!(list.len(), 0);
        assert_eq!(list.command_capacity(), initial_capacity);

        list.reserve_commands(16);
        assert!(list.command_capacity() >= 16);
    }

    #[test]
    fn fallible_stack_reservation_reuses_clip_and_transform_storage() {
        let mut list = DisplayList::new();
        list.try_reserve_stacks(4, 3).unwrap();

        let clip_capacity = list.clip_stack_capacity();
        let transform_capacity = list.transform_stack_capacity();
        assert!(clip_capacity >= 4);
        assert!(transform_capacity >= 3);

        for _ in 0..4 {
            list.push_clip(Rect::new(0, 0, 8, 8));
        }
        for _ in 0..3 {
            list.push_transform(Transform2D::translation(1.0, 1.0));
        }
        assert_eq!(list.clip_stack_capacity(), clip_capacity);
        assert_eq!(list.transform_stack_capacity(), transform_capacity);

        list.clear();
        assert_eq!(list.clip_stack_capacity(), clip_capacity);
        assert_eq!(list.transform_stack_capacity(), transform_capacity);
    }

    #[test]
    fn fallible_stack_pushes_preserve_state_and_reject_invalid_transforms() {
        let mut list = DisplayList::new();
        list.try_reserve_stacks(2, 2).unwrap();

        list.try_push_clip(Rect::new(0, 0, 10, 10)).unwrap();
        list.try_push_clip(Rect::new(5, 5, 10, 10)).unwrap();
        assert!(list.clip_stack_capacity() >= 2);

        list.try_push_transform(Transform2D::translation(2.0, 3.0))
            .unwrap();
        let before = list.transform_stack_capacity();
        assert_eq!(
            list.try_push_transform(Transform2D::new(f32::NAN, 0.0, 0.0, 1.0, 0.0, 0.0)),
            Err(super::DisplayListError::InvalidTransform)
        );
        assert_eq!(list.transform_stack_capacity(), before);
        assert!(list.pop_clip());
        assert!(list.pop_clip());
        assert!(!list.pop_clip());
    }

    #[test]
    fn fallible_path_and_stroke_recording_reuse_reserved_command_storage() {
        let mut list = DisplayList::try_with_capacity(2).unwrap();
        let initial_capacity = list.command_capacity();

        list.fill_triangle(
            Point::new(1, 1),
            Point::new(7, 1),
            Point::new(4, 7),
            Color::RED,
        )
        .unwrap();
        list.stroke_triangle(
            Point::new(1, 1),
            Point::new(7, 1),
            Point::new(4, 7),
            StrokeStyle::new(1.5),
            Color::WHITE,
        )
        .unwrap();

        assert_eq!(list.len(), 2);
        assert_eq!(list.command_capacity(), initial_capacity);

        let mut target = Framebuffer::new(9, 9, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(stats.commands_submitted, 2);
        assert_eq!(stats.commands_executed, 2);
        assert!(target.pixels().contains(&Color::RED));
        assert!(target.pixels().contains(&Color::WHITE));
    }

    #[test]
    fn fallible_path_recording_rejects_invalid_geometry_without_partial_command() {
        let mut list = DisplayList::new();
        let mut invalid = crate::Path::new();
        invalid
            .move_to(crate::Vector::new(f32::NAN, 0.0))
            .line_to(crate::Vector::new(4.0, 4.0));

        assert!(list
            .fill_path(invalid, Transform2D::IDENTITY, Color::RED, 0.25)
            .is_err());
        assert!(list.is_empty());
    }

    #[test]
    fn fallible_stroke_recording_rejects_invalid_style_without_partial_command() {
        let mut list = DisplayList::new();
        let result = list.stroke_triangle(
            Point::new(1, 1),
            Point::new(7, 1),
            Point::new(4, 7),
            StrokeStyle::new(f32::NAN),
            Color::WHITE,
        );

        assert_eq!(result, Err(super::StrokeError::InvalidWidth));
        assert!(list.is_empty());
    }

    #[test]
    fn fallible_clear_and_line_commands_reuse_reserved_storage_and_replay() {
        let mut list = DisplayList::try_with_capacity(3).unwrap();
        let capacity = list.command_capacity();

        list.try_clear_color(Color::BLACK).unwrap();
        list.try_line(Point::new(1, 1), Point::new(6, 1), Color::RED)
            .unwrap();
        list.try_line_aa(Point::new(1, 3), Point::new(6, 3), Color::WHITE)
            .unwrap();

        assert_eq!(list.len(), 3);
        assert_eq!(list.command_capacity(), capacity);

        let mut target = Framebuffer::new(8, 6, Color::GREEN).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(stats.commands_submitted, 3);
        assert_eq!(stats.commands_executed, 3);
        assert_eq!(target.get_pixel(3, 1), Some(Color::RED));
        assert_eq!(target.get_pixel(3, 3), Some(Color::WHITE));
        assert_eq!(target.get_pixel(0, 0), Some(Color::BLACK));
    }

    #[test]
    fn fallible_gradient_commands_record_all_gradient_kinds_in_order() {
        use crate::{Gradient, GradientStop, Vector};

        let gradient = || {
            Gradient::new(vec![
                GradientStop {
                    position: 0.0,
                    color: Color::RED,
                },
                GradientStop {
                    position: 1.0,
                    color: Color::BLUE,
                },
            ])
            .unwrap()
        };
        let mut list = DisplayList::try_with_capacity(3).unwrap();
        let capacity = list.command_capacity();
        let rect = Rect::new(0, 0, 8, 8);

        list.try_fill_linear_gradient(
            rect,
            Vector::new(0.0, 0.0),
            Vector::new(8.0, 0.0),
            gradient(),
        )
        .unwrap();
        list.try_fill_radial_gradient(rect, Vector::new(4.0, 4.0), 4.0, gradient())
            .unwrap();
        list.try_fill_conic_gradient(rect, Vector::new(4.0, 4.0), 0.0, gradient())
            .unwrap();

        assert_eq!(list.len(), 3);
        assert_eq!(list.command_capacity(), capacity);

        let mut target = Framebuffer::new(8, 8, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(stats.commands_submitted, 3);
        assert_eq!(stats.commands_executed, 3);
        assert_ne!(target.get_pixel(4, 4), Some(Color::BLACK));
    }

    #[test]
    fn fallible_recording_is_a_no_op_without_an_active_clip() {
        let mut list = DisplayList::new();
        list.try_push_clip(Rect::new(0, 0, 0, 0)).unwrap();

        list.try_line(Point::new(0, 0), Point::new(4, 4), Color::RED)
            .unwrap();
        list.try_line_aa(Point::new(0, 0), Point::new(4, 4), Color::RED)
            .unwrap();
        list.try_fill_linear_gradient(
            Rect::new(0, 0, 4, 4),
            crate::Vector::new(0.0, 0.0),
            crate::Vector::new(4.0, 0.0),
            crate::Gradient::new(vec![
                crate::GradientStop {
                    position: 0.0,
                    color: Color::RED,
                },
                crate::GradientStop {
                    position: 1.0,
                    color: Color::BLUE,
                },
            ])
            .unwrap(),
        )
        .unwrap();
        list.try_clear_color(Color::BLACK).unwrap();

        assert_eq!(list.len(), 1, "clear is not affected by clip state");
    }

    #[test]
    fn rectangle_batches_replay_as_one_command_and_merge_overlap() {
        let mut list = DisplayList::new();
        list.fill_rects(&[Rect::new(1, 1, 3, 3), Rect::new(2, 2, 3, 3)], Color::RED);
        assert_eq!(list.len(), 1);

        let mut target = Framebuffer::new(8, 8, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(stats.commands_submitted, 1);
        assert_eq!(stats.commands_executed, 1);
        assert_eq!(target.get_pixel(1, 1), Some(Color::RED));
        assert_eq!(target.get_pixel(4, 4), Some(Color::RED));
        assert_eq!(target.get_pixel(4, 1), Some(Color::BLACK));
        assert_eq!(target.get_pixel(1, 4), Some(Color::BLACK));
        assert_eq!(target.get_pixel(5, 5), Some(Color::BLACK));
    }

    #[test]
    fn commands_replay_in_submission_order() {
        let mut list = DisplayList::new();
        list.clear_color(Color::BLACK);
        list.fill_rect(Rect::new(1, 1, 4, 4), Color::RED);
        list.fill_rect(Rect::new(2, 2, 2, 2), Color::BLUE);

        let mut target = Framebuffer::new(8, 8, Color::WHITE).unwrap();
        let stats = list.replay(&mut target);

        assert_eq!(target.get_pixel(1, 1), Some(Color::RED));
        assert_eq!(target.get_pixel(2, 2), Some(Color::BLUE));
        assert_eq!(target.get_pixel(0, 0), Some(Color::BLACK));
        assert_eq!(stats.commands_submitted, 3);
        assert_eq!(stats.commands_executed, 3);
        assert_eq!(stats.commands_skipped, 0);
    }

    #[test]
    fn nested_clips_intersect_and_are_captured_per_command() {
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(1, 1, 6, 6));
        list.fill_rect(Rect::new(0, 0, 8, 8), Color::RED);
        list.push_clip(Rect::new(3, 3, 2, 2));
        list.fill_rect(Rect::new(0, 0, 8, 8), Color::BLUE);
        assert!(list.pop_clip());
        list.fill_rect(Rect::new(0, 0, 8, 8), Color::GREEN);

        let mut target = Framebuffer::new(8, 8, Color::BLACK).unwrap();
        list.replay(&mut target);

        assert_eq!(target.get_pixel(1, 1), Some(Color::GREEN));
        assert_eq!(target.get_pixel(2, 2), Some(Color::GREEN));
        assert_eq!(target.get_pixel(3, 3), Some(Color::GREEN));
        assert_eq!(target.get_pixel(0, 0), Some(Color::BLACK));
        assert_eq!(target.get_pixel(7, 7), Some(Color::BLACK));
    }

    #[test]
    fn empty_nested_clip_skips_drawing() {
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(1, 1, 2, 2));
        list.push_clip(Rect::new(6, 6, 2, 2));
        list.fill_rect(Rect::new(0, 0, 8, 8), Color::RED);

        let mut target = Framebuffer::new(8, 8, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);

        assert_eq!(stats.commands_submitted, 0);
        assert!(target.pixels().iter().all(|pixel| *pixel == Color::BLACK));
    }

    #[test]
    fn line_is_clipped_to_active_viewport() {
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(2, 2, 3, 3));
        list.line(Point::new(0, 3), Point::new(7, 3), Color::WHITE);

        let mut target = Framebuffer::new(8, 8, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);

        assert_eq!(target.get_pixel(1, 3), Some(Color::BLACK));
        assert_eq!(target.get_pixel(2, 3), Some(Color::WHITE));
        assert_eq!(target.get_pixel(4, 3), Some(Color::WHITE));
        assert_eq!(target.get_pixel(5, 3), Some(Color::BLACK));
        assert_eq!(stats.commands_executed, 1);
    }

    #[test]
    fn rectangle_outline_respects_clip_and_avoids_duplicate_edges() {
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(3, 0, 2, 5));
        list.stroke_rect(Rect::new(1, 1, 6, 3), Color::RED);

        let mut target = Framebuffer::new(8, 5, Color::BLACK).unwrap();
        list.replay(&mut target);

        assert_eq!(target.get_pixel(3, 1), Some(Color::RED));
        assert_eq!(target.get_pixel(4, 1), Some(Color::RED));
        assert_eq!(target.get_pixel(3, 2), Some(Color::BLACK));
        assert_eq!(target.get_pixel(4, 2), Some(Color::BLACK));
        assert_eq!(target.get_pixel(3, 3), Some(Color::RED));
        assert_eq!(target.get_pixel(2, 1), Some(Color::BLACK));
    }

    #[test]
    fn filled_rectangle_uses_active_rotation_transform() {
        let mut list = DisplayList::new();
        assert!(list.push_transform(crate::Transform2D::rotation(std::f32::consts::FRAC_PI_2)));
        assert!(list.push_transform(crate::Transform2D::translation(5.0, 1.0)));
        list.fill_rect(Rect::new(0, 0, 3, 2), Color::GREEN);
        let mut target = Framebuffer::new(10, 10, Color::BLACK).unwrap();
        list.replay(&mut target);
        assert_eq!(target.get_pixel(3, 2), Some(Color::GREEN));
        assert_eq!(target.get_pixel(6, 2), Some(Color::BLACK));
        assert_eq!(target.get_pixel(4, 3), Some(Color::GREEN));
        assert_eq!(target.get_pixel(4, 4), Some(Color::BLACK));
    }

    #[test]
    fn rectangle_outline_uses_active_transform() {
        let mut list = DisplayList::new();
        assert!(list.push_transform(crate::Transform2D::translation(3.0, 2.0)));
        list.stroke_rect(Rect::new(0, 0, 4, 3), Color::RED);
        let mut target = Framebuffer::new(9, 8, Color::BLACK).unwrap();
        list.replay(&mut target);
        assert_eq!(target.get_pixel(3, 2), Some(Color::RED));
        assert_eq!(target.get_pixel(5, 2), Some(Color::RED));
        assert_eq!(target.get_pixel(4, 3), Some(Color::BLACK));
        assert_eq!(target.get_pixel(0, 0), Some(Color::BLACK));
    }

    #[test]
    fn line_uses_active_transform_when_recorded() {
        let mut list = DisplayList::new();
        assert!(list.push_transform(crate::Transform2D::translation(2.0, 1.0)));
        list.line(Point::new(1, 2), Point::new(5, 2), Color::WHITE);
        assert!(list.pop_transform());
        let mut target = Framebuffer::new(9, 6, Color::BLACK).unwrap();
        list.replay(&mut target);
        assert_eq!(target.get_pixel(3, 3), Some(Color::WHITE));
        assert_eq!(target.get_pixel(1, 2), Some(Color::BLACK));
    }

    #[test]
    fn vector_path_is_replayed_with_transform_and_clip() {
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(0.0, 0.0))
            .line_to(crate::Vector::new(6.0, 0.0))
            .line_to(crate::Vector::new(6.0, 6.0))
            .line_to(crate::Vector::new(0.0, 6.0))
            .close();
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(4, 3, 2, 2));
        list.fill_path(
            path,
            crate::Transform2D::translation(2.0, 1.0),
            Color::GREEN,
            0.25,
        )
        .unwrap();
        let mut target = Framebuffer::new(10, 10, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(target.get_pixel(4, 3), Some(Color::GREEN));
        assert_eq!(target.get_pixel(3, 3), Some(Color::BLACK));
        assert_eq!(target.get_pixel(6, 3), Some(Color::BLACK));
        assert_eq!(stats.commands_executed, 1);
    }

    #[test]
    fn prepared_path_geometry_memory_is_reported_and_cleared() {
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(1.0, 1.0))
            .cubic_to(
                crate::Vector::new(2.0, 9.0),
                crate::Vector::new(8.0, 9.0),
                crate::Vector::new(9.0, 1.0),
            )
            .line_to(crate::Vector::new(1.0, 1.0))
            .close();

        let mut list = DisplayList::new();
        list.fill_path(path.clone(), Transform2D::IDENTITY, Color::WHITE, 0.1)
            .unwrap();
        list.stroke_path(
            path,
            Transform2D::translation(1.0, 0.0),
            StrokeStyle::new(1.5),
            Color::RED,
            0.1,
        )
        .unwrap();
        let geometry_bytes = list.prepared_path_geometry_bytes();
        assert!(geometry_bytes > 0);
        let list_allocated_bytes = list.allocated_bytes();
        assert!(list_allocated_bytes > 0);

        let cloned = list.clone();
        assert_eq!(cloned, list);
        assert!(cloned.prepared_path_geometry_bytes() > 0);
        assert!(cloned.allocated_bytes() > 0);

        list.clear();
        assert_eq!(list.prepared_path_geometry_bytes(), 0);
        assert_eq!(list.allocated_bytes(), list_allocated_bytes);
        assert!(cloned.prepared_path_geometry_bytes() > 0);
    }

    #[test]
    fn prepared_display_list_strokes_match_path_apis_for_regular_and_aa_modes() {
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(1.25, 4.0))
            .cubic_to(
                crate::Vector::new(3.0, -1.0),
                crate::Vector::new(9.0, 11.0),
                crate::Vector::new(13.5, 5.0),
            )
            .line_to(crate::Vector::new(16.0, 9.0));
        let transform =
            crate::Transform2D::rotation(0.09).then(crate::Transform2D::translation(3.0, 2.0));
        let clip = Rect::new(2, 1, 15, 13);
        let style = StrokeStyle::new(2.4)
            .with_cap(crate::StrokeCap::Round)
            .with_join(crate::StrokeJoin::Miter)
            .with_miter_limit(3.5);
        let color = Color::rgba(70, 190, 245, 177);

        for antialias in [false, true] {
            let mut list = DisplayList::new();
            list.push_clip(clip);
            list.push_transform(transform);
            if antialias {
                list.stroke_path_aa(path.clone(), Transform2D::IDENTITY, style, color, 0.16)
                    .unwrap();
            } else {
                list.stroke_path(path.clone(), Transform2D::IDENTITY, style, color, 0.16)
                    .unwrap();
            }

            let mut actual = Framebuffer::new(22, 18, Color::BLACK).unwrap();
            let mut expected = Framebuffer::new(22, 18, Color::BLACK).unwrap();
            let result = if antialias {
                crate::stroke_path_aa_clipped(
                    &mut expected,
                    &path,
                    transform,
                    style,
                    color,
                    0.16,
                    clip,
                )
            } else {
                crate::stroke_path_clipped(
                    &mut expected,
                    &path,
                    transform,
                    style,
                    color,
                    0.16,
                    clip,
                )
            };
            result.unwrap();

            let stats = list.replay(&mut actual);
            assert_eq!(stats.commands_executed, 1);
            assert_eq!(actual.pixels(), expected.pixels(), "antialias={antialias}");
        }
    }

    #[test]
    fn prepared_display_list_fills_match_path_apis_for_all_fill_modes() {
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(1.0, 1.0))
            .line_to(crate::Vector::new(12.0, 1.0))
            .cubic_to(
                crate::Vector::new(15.0, 3.0),
                crate::Vector::new(14.0, 10.0),
                crate::Vector::new(9.0, 12.0),
            )
            .line_to(crate::Vector::new(1.0, 10.0))
            .close()
            .move_to(crate::Vector::new(4.0, 4.0))
            .line_to(crate::Vector::new(8.0, 4.0))
            .line_to(crate::Vector::new(8.0, 8.0))
            .line_to(crate::Vector::new(4.0, 8.0))
            .close();

        let transform =
            crate::Transform2D::rotation(0.11).then(crate::Transform2D::translation(3.0, 2.0));
        let clip = Rect::new(2, 2, 13, 12);
        let color = Color::rgba(220, 90, 40, 173);
        let tolerance = 0.18;

        for mode in 0..4 {
            let mut list = DisplayList::new();
            list.push_clip(clip);
            list.push_transform(transform);
            match mode {
                0 => list.fill_path(path.clone(), crate::Transform2D::IDENTITY, color, tolerance),
                1 => list.fill_path_non_zero(
                    path.clone(),
                    crate::Transform2D::IDENTITY,
                    color,
                    tolerance,
                ),
                2 => {
                    list.fill_path_aa(path.clone(), crate::Transform2D::IDENTITY, color, tolerance)
                }
                _ => list.fill_path_non_zero_aa(
                    path.clone(),
                    crate::Transform2D::IDENTITY,
                    color,
                    tolerance,
                ),
            }
            .unwrap();

            let mut actual = Framebuffer::new(20, 18, Color::BLACK).unwrap();
            let mut expected = Framebuffer::new(20, 18, Color::BLACK).unwrap();
            match mode {
                0 => crate::fill_transformed_path_even_odd_clipped(
                    &mut expected,
                    &path,
                    transform,
                    color,
                    tolerance,
                    clip,
                ),
                1 => crate::fill_transformed_path_non_zero_clipped(
                    &mut expected,
                    &path,
                    transform,
                    color,
                    tolerance,
                    clip,
                ),
                2 => crate::fill_transformed_path_even_odd_aa_clipped(
                    &mut expected,
                    &path,
                    transform,
                    color,
                    tolerance,
                    clip,
                ),
                _ => crate::fill_transformed_path_non_zero_aa_clipped(
                    &mut expected,
                    &path,
                    transform,
                    color,
                    tolerance,
                    clip,
                ),
            }
            .unwrap();

            let first_stats = list.replay(&mut actual);
            assert_eq!(first_stats.commands_executed, 1);
            assert_eq!(actual.pixels(), expected.pixels(), "fill mode {mode}");

            let mut second = Framebuffer::new(20, 18, Color::BLACK).unwrap();
            let second_stats = list.replay(&mut second);
            assert_eq!(second_stats, first_stats);
            assert_eq!(
                second.pixels(),
                expected.pixels(),
                "second replay mode {mode}"
            );
        }
    }

    #[test]
    fn display_list_supports_non_zero_path_fill_rule() {
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(1.0, 1.0))
            .line_to(crate::Vector::new(7.0, 1.0))
            .line_to(crate::Vector::new(7.0, 7.0))
            .line_to(crate::Vector::new(1.0, 7.0))
            .close()
            .move_to(crate::Vector::new(3.0, 3.0))
            .line_to(crate::Vector::new(5.0, 3.0))
            .line_to(crate::Vector::new(5.0, 5.0))
            .line_to(crate::Vector::new(3.0, 5.0))
            .close();

        let mut even_odd = DisplayList::new();
        even_odd
            .fill_path(path.clone(), crate::Transform2D::IDENTITY, Color::RED, 0.25)
            .unwrap();
        let mut non_zero = DisplayList::new();
        non_zero
            .fill_path_non_zero(path, crate::Transform2D::IDENTITY, Color::RED, 0.25)
            .unwrap();

        let mut even_target = Framebuffer::new(9, 9, Color::BLACK).unwrap();
        let mut non_zero_target = Framebuffer::new(9, 9, Color::BLACK).unwrap();
        even_odd.replay(&mut even_target);
        non_zero.replay(&mut non_zero_target);

        assert_eq!(even_target.get_pixel(4, 4), Some(Color::BLACK));
        assert_eq!(non_zero_target.get_pixel(4, 4), Some(Color::RED));
        assert_eq!(non_zero_target.get_pixel(2, 2), Some(Color::RED));
    }

    #[test]
    fn display_list_supports_antialiased_path_strokes() {
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(1.25, 3.5))
            .line_to(crate::Vector::new(7.25, 3.5));

        let mut list = DisplayList::new();
        list.stroke_path_aa(
            path,
            crate::Transform2D::IDENTITY,
            StrokeStyle::new(1.0),
            Color::WHITE,
            0.25,
        )
        .unwrap();

        let mut target = Framebuffer::new(9, 7, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        let row = (0..9)
            .filter_map(|x| target.get_pixel(x, 3))
            .collect::<Vec<_>>();
        assert!(row.iter().any(|pixel| *pixel != Color::BLACK));
        assert!(row
            .iter()
            .any(|pixel| *pixel != Color::BLACK && *pixel != Color::WHITE));
        assert_eq!(stats.commands_executed, 1);
    }

    #[test]
    fn display_list_fills_ellipse_with_active_transform() {
        let mut list = DisplayList::new();
        list.push_transform(Transform2D::translation(2.0, 1.0));
        list.fill_ellipse(Point::new(4, 4), 2, 2, Color::RED)
            .unwrap();
        list.pop_transform();

        let mut target = Framebuffer::new(10, 9, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(target.get_pixel(6, 5), Some(Color::RED));
        assert_eq!(stats.commands_executed, 1);
    }

    #[test]
    fn display_list_supports_antialiased_ellipse_and_rounded_rect_strokes() {
        let mut list = DisplayList::new();
        let style = StrokeStyle::new(1.5);
        list.stroke_ellipse_aa(Point::new(5, 4), 3, 2, style, Color::WHITE)
            .unwrap();
        list.stroke_rounded_rect_aa(Rect::new(1, 1, 8, 6), 2, style, Color::RED)
            .unwrap();

        let mut target = Framebuffer::new(12, 9, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert!(target.pixels().iter().any(|pixel| {
            *pixel != Color::BLACK && *pixel != Color::WHITE && *pixel != Color::RED
        }));
        assert_eq!(stats.commands_executed, 2);
    }

    #[test]
    fn display_list_fills_rounded_rect_and_antialiased_edges() {
        let mut list = DisplayList::new();
        list.fill_rounded_rect_aa(Rect::new(1, 1, 8, 6), 2, Color::WHITE)
            .unwrap();

        let mut target = Framebuffer::new(10, 8, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(target.get_pixel(4, 3), Some(Color::WHITE));
        assert!(target
            .pixels()
            .iter()
            .any(|pixel| { *pixel != Color::BLACK && *pixel != Color::WHITE }));
        assert_eq!(stats.commands_executed, 1);
    }

    #[test]
    fn display_list_supports_antialiased_path_fills() {
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(1.5, 1.5))
            .line_to(crate::Vector::new(6.5, 1.5))
            .line_to(crate::Vector::new(6.5, 6.5))
            .line_to(crate::Vector::new(1.5, 6.5))
            .close();

        let mut list = DisplayList::new();
        list.fill_path_aa(
            path.clone(),
            crate::Transform2D::IDENTITY,
            Color::WHITE,
            0.25,
        )
        .unwrap();
        list.fill_path_non_zero_aa(
            path,
            crate::Transform2D::translation(1.0, 0.0),
            Color::WHITE,
            0.25,
        )
        .unwrap();

        let mut target = Framebuffer::new(10, 9, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        let edge = target.get_pixel(1, 3).unwrap();
        assert_ne!(edge, Color::BLACK);
        assert_ne!(edge, Color::WHITE);
        assert_eq!(target.get_pixel(3, 3), Some(Color::WHITE));
        assert_eq!(stats.commands_executed, 2);
    }

    #[test]
    fn invalid_path_is_rejected_before_recording() {
        let mut path = crate::Path::new();
        path.line_to(crate::Vector::new(1.0, 1.0));
        let mut list = DisplayList::new();
        assert_eq!(
            list.fill_path(path, crate::Transform2D::IDENTITY, Color::RED, 0.25),
            Err(crate::PathError::MissingCurrentPoint),
        );
        assert!(list.is_empty());
    }

    #[test]
    fn stroked_vector_path_uses_active_transform_and_clip() {
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(1.0, 2.0))
            .line_to(crate::Vector::new(6.0, 2.0));
        let mut list = DisplayList::new();
        assert!(list.push_transform(crate::Transform2D::translation(2.0, 1.0)));
        list.push_clip(Rect::new(3, 1, 3, 3));
        list.stroke_path(
            path,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(2.0),
            Color::WHITE,
            0.25,
        )
        .unwrap();
        let mut target = Framebuffer::new(9, 6, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(target.get_pixel(2, 2), Some(Color::BLACK));
        assert_eq!(target.get_pixel(3, 2), Some(Color::WHITE));
        assert_eq!(target.get_pixel(5, 2), Some(Color::WHITE));
        assert_eq!(target.get_pixel(6, 2), Some(Color::BLACK));
        assert_eq!(stats.commands_executed, 1);
    }

    #[test]
    fn invalid_stroke_is_rejected_before_recording() {
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(0.0, 0.0))
            .line_to(crate::Vector::new(2.0, 0.0));
        let mut list = DisplayList::new();
        assert_eq!(
            list.stroke_path(
                path,
                crate::Transform2D::IDENTITY,
                crate::StrokeStyle::new(0.0),
                Color::RED,
                0.25,
            ),
            Err(crate::StrokeError::InvalidWidth),
        );
        assert!(list.is_empty());
    }

    #[test]
    fn replay_with_reusable_scratch_matches_standard_replay() {
        let texture = crate::Texture::new(
            3,
            2,
            vec![
                Color::rgba(240, 30, 20, 255),
                Color::rgba(20, 220, 80, 180),
                Color::TRANSPARENT,
                Color::rgba(30, 60, 240, 90),
                Color::WHITE,
                Color::rgba(240, 180, 20, 255),
            ],
        )
        .unwrap();
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(1, 0, 6, 5));
        list.draw_texture(
            texture.clone(),
            Rect::new(0, 0, 7, 5),
            crate::TextureFilter::Bilinear,
        );
        list.draw_texture(
            texture,
            Rect::new(2, 1, 4, 3),
            crate::TextureFilter::Nearest,
        );

        let mut expected = Framebuffer::new(8, 6, Color::rgb(12, 24, 36)).unwrap();
        crate::draw_texture_clipped(
            &mut expected,
            match &list.commands[0] {
                super::Command::DrawTexture { texture, .. } => texture,
                _ => panic!("expected first texture command"),
            },
            Rect::new(0, 0, 7, 5),
            crate::TextureFilter::Bilinear,
            Rect::new(1, 0, 6, 5),
        );
        crate::draw_texture_clipped(
            &mut expected,
            match &list.commands[1] {
                super::Command::DrawTexture { texture, .. } => texture,
                _ => panic!("expected second texture command"),
            },
            Rect::new(2, 1, 4, 3),
            crate::TextureFilter::Nearest,
            Rect::new(1, 0, 6, 5),
        );

        let mut actual = Framebuffer::new(8, 6, Color::rgb(12, 24, 36)).unwrap();
        let mut scratch = crate::TextureDrawScratch::default();

        for _ in 0..3 {
            actual.clear(Color::rgb(12, 24, 36));
            let actual_stats = list.replay_with_scratch(&mut actual, &mut scratch);
            assert_eq!(actual_stats.commands_submitted, 2);
            assert_eq!(actual_stats.commands_executed, 2);
            assert_eq!(actual_stats.commands_skipped, 0);
            assert_eq!(actual.pixels(), expected.pixels());
        }
    }

    #[test]
    fn reusable_renderer_replays_successive_frames_consistently() {
        let texture = crate::Texture::new(
            2,
            2,
            vec![
                Color::RED,
                Color::rgba(0, 255, 0, 128),
                Color::BLUE,
                Color::WHITE,
            ],
        )
        .unwrap();
        let mut list = DisplayList::new();
        list.draw_texture(
            texture,
            Rect::new(0, 0, 8, 8),
            crate::TextureFilter::Bilinear,
        );

        let mut renderer = super::DisplayListRenderer::new();
        let mut first = Framebuffer::new(10, 10, Color::BLACK).unwrap();
        let first_stats = renderer.replay(&list, &mut first);
        let first_pixels = first.pixels().to_vec();

        let mut second = Framebuffer::new(10, 10, Color::BLACK).unwrap();
        let second_stats = renderer.replay(&list, &mut second);

        assert_eq!(first_stats, second_stats);
        assert_eq!(first_pixels, second.pixels());
        assert_eq!(first_stats.commands_submitted, 1);
        assert_eq!(first_stats.commands_executed, 1);
    }

    #[test]
    fn fallible_rectangle_batch_records_owned_geometry_and_replays() {
        let rectangles = [Rect::new(0, 0, 2, 1), Rect::new(2, 0, 2, 1)];
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(1, 0, 2, 1));
        list.try_fill_rects(&rectangles, Color::GREEN).unwrap();

        let mut target = Framebuffer::new(4, 1, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);

        assert_eq!(
            target.pixels(),
            &[Color::BLACK, Color::GREEN, Color::GREEN, Color::BLACK]
        );
        assert_eq!(stats.commands_submitted, 1);
        assert_eq!(stats.commands_executed, 1);
    }

    #[test]
    fn fallible_rectangle_batch_without_explicit_clip_uses_unbounded_default_clip() {
        let mut list = DisplayList::new();
        list.try_fill_rects(&[Rect::new(0, 0, 2, 2)], Color::WHITE)
            .unwrap();

        let mut target = Framebuffer::new(3, 3, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);

        assert_eq!(target.get_pixel(0, 0), Some(Color::WHITE));
        assert_eq!(target.get_pixel(1, 1), Some(Color::WHITE));
        assert_eq!(target.get_pixel(2, 2), Some(Color::BLACK));
        assert_eq!(stats.commands_submitted, 1);
        assert_eq!(stats.commands_executed, 1);
    }

    #[test]
    fn texture_command_keeps_sampling_and_clip_in_order() {
        let texture = crate::Texture::new(2, 1, vec![Color::RED, Color::BLUE]).unwrap();
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(2, 0, 2, 1));
        list.draw_texture(
            texture,
            Rect::new(1, 0, 4, 1),
            crate::TextureFilter::Nearest,
        );
        let mut target = Framebuffer::new(6, 1, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(target.get_pixel(1, 0), Some(Color::BLACK));
        assert_eq!(target.get_pixel(2, 0), Some(Color::RED));
        assert_eq!(target.get_pixel(3, 0), Some(Color::BLUE));
        assert_eq!(target.get_pixel(4, 0), Some(Color::BLACK));
        assert_eq!(stats.commands_executed, 1);
    }

    #[test]
    fn shared_texture_commands_reuse_the_same_pixel_storage() {
        let texture =
            std::sync::Arc::new(crate::Texture::new(2, 1, vec![Color::RED, Color::BLUE]).unwrap());
        let mut list = DisplayList::new();
        list.draw_shared_texture(
            std::sync::Arc::clone(&texture),
            Rect::new(0, 0, 2, 1),
            crate::TextureFilter::Nearest,
        );
        list.draw_shared_texture(
            std::sync::Arc::clone(&texture),
            Rect::new(2, 0, 2, 1),
            crate::TextureFilter::Nearest,
        );

        let first = match &list.commands[0] {
            super::Command::DrawTexture { texture, .. } => texture,
            _ => panic!("expected first texture command"),
        };
        let second = match &list.commands[1] {
            super::Command::DrawTexture { texture, .. } => texture,
            _ => panic!("expected second texture command"),
        };
        assert!(std::sync::Arc::ptr_eq(first, second));
        assert!(std::sync::Arc::ptr_eq(first, &texture));

        let mut target = Framebuffer::new(4, 1, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(
            target.pixels(),
            &[Color::RED, Color::BLUE, Color::RED, Color::BLUE]
        );
        assert_eq!(stats.commands_executed, 2);
    }

    #[test]
    fn texture_uses_active_transform_when_recorded() {
        let texture = crate::Texture::new(2, 1, vec![Color::RED, Color::BLUE]).unwrap();
        let mut list = DisplayList::new();
        assert!(list.push_transform(crate::Transform2D::translation(2.0, 1.0)));
        list.draw_texture(
            texture,
            Rect::new(0, 0, 2, 1),
            crate::TextureFilter::Nearest,
        );
        assert!(list.pop_transform());
        let mut target = Framebuffer::new(6, 4, Color::BLACK).unwrap();
        list.replay(&mut target);
        assert_eq!(target.get_pixel(2, 1), Some(Color::RED));
        assert_eq!(target.get_pixel(3, 1), Some(Color::BLUE));
        assert_eq!(target.get_pixel(0, 0), Some(Color::BLACK));
    }

    #[test]
    fn singular_texture_transform_is_counted_as_skipped() {
        let texture = crate::Texture::new(1, 1, vec![Color::WHITE]).unwrap();
        let mut list = DisplayList::new();
        assert!(list.push_transform(crate::Transform2D::scale(0.0, 1.0)));
        list.draw_texture(
            texture,
            Rect::new(0, 0, 1, 1),
            crate::TextureFilter::Nearest,
        );
        let mut target = Framebuffer::new(3, 3, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(stats.commands_submitted, 1);
        assert_eq!(stats.commands_executed, 0);
        assert_eq!(stats.commands_skipped, 1);
        assert!(target.pixels().iter().all(|pixel| *pixel == Color::BLACK));
    }

    #[test]
    fn nested_transforms_are_composed_and_captured_when_recording() {
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(0.0, 0.0))
            .line_to(crate::Vector::new(2.0, 0.0))
            .line_to(crate::Vector::new(2.0, 2.0))
            .line_to(crate::Vector::new(0.0, 2.0))
            .close();

        let mut list = DisplayList::new();
        assert!(list.push_transform(crate::Transform2D::translation(2.0, 1.0)));
        assert!(list.push_transform(crate::Transform2D::translation(1.0, 2.0)));
        list.fill_path(
            path.clone(),
            crate::Transform2D::IDENTITY,
            Color::GREEN,
            0.25,
        )
        .unwrap();
        assert!(list.pop_transform());
        assert!(list.pop_transform());
        list.fill_path(path, crate::Transform2D::IDENTITY, Color::RED, 0.25)
            .unwrap();

        let mut target = Framebuffer::new(8, 8, Color::BLACK).unwrap();
        list.replay(&mut target);
        assert_eq!(target.get_pixel(3, 3), Some(Color::GREEN));
        assert_eq!(target.get_pixel(1, 1), Some(Color::RED));
        assert_eq!(target.get_pixel(2, 1), Some(Color::BLACK));
    }

    #[test]
    fn invalid_transform_is_rejected_without_changing_stack() {
        let mut list = DisplayList::new();
        let invalid = crate::Transform2D::new(f32::NAN, 0.0, 0.0, 1.0, 0.0, 0.0);
        assert!(!list.push_transform(invalid));
        assert!(!list.pop_transform());
        assert!(list.push_transform(crate::Transform2D::translation(2.0, 0.0)));
        assert!(list.pop_transform());
    }

    #[test]
    fn clear_resets_transform_stack() {
        let mut list = DisplayList::new();
        assert!(list.push_transform(crate::Transform2D::translation(4.0, 0.0)));
        list.clear();
        assert!(!list.pop_transform());
    }

    fn black_to_white_gradient() -> crate::Gradient {
        crate::Gradient::new(vec![
            crate::GradientStop {
                position: 0.0,
                color: Color::BLACK,
            },
            crate::GradientStop {
                position: 1.0,
                color: Color::WHITE,
            },
        ])
        .unwrap()
    }

    #[test]
    fn linear_gradient_replays_with_original_coordinates_and_clip() {
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(2, 0, 2, 1));
        list.fill_linear_gradient(
            Rect::new(0, 0, 4, 1),
            crate::Vector::new(0.0, 0.5),
            crate::Vector::new(4.0, 0.5),
            black_to_white_gradient(),
        );
        let mut target = Framebuffer::new(4, 1, Color::RED).unwrap();
        let stats = list.replay(&mut target);

        assert_eq!(target.get_pixel(0, 0), Some(Color::RED));
        assert_eq!(target.get_pixel(1, 0), Some(Color::RED));
        assert_eq!(target.get_pixel(2, 0), Some(Color::rgb(159, 159, 159)));
        assert_eq!(target.get_pixel(3, 0), Some(Color::rgb(223, 223, 223)));
        assert_eq!(stats.commands_executed, 1);
    }

    #[test]
    fn radial_gradient_respects_nested_clip() {
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(0, 0, 4, 4));
        list.push_clip(Rect::new(1, 1, 2, 2));
        list.fill_radial_gradient(
            Rect::new(0, 0, 4, 4),
            crate::Vector::new(1.5, 1.5),
            2.0,
            black_to_white_gradient(),
        );
        let mut target = Framebuffer::new(4, 4, Color::RED).unwrap();
        list.replay(&mut target);

        assert_eq!(target.get_pixel(0, 0), Some(Color::RED));
        assert_eq!(target.get_pixel(1, 1), Some(Color::BLACK));
        assert_eq!(target.get_pixel(2, 2), Some(Color::rgb(180, 180, 180)));
        assert_eq!(target.get_pixel(3, 3), Some(Color::RED));
    }

    #[test]
    fn linear_gradient_uses_active_affine_transform() {
        let mut list = DisplayList::new();
        assert!(list.push_transform(crate::Transform2D::rotation(std::f32::consts::FRAC_PI_2,)));
        assert!(list.push_transform(crate::Transform2D::translation(4.0, 1.0)));
        list.fill_linear_gradient(
            Rect::new(0, 0, 4, 1),
            crate::Vector::new(0.0, 0.5),
            crate::Vector::new(4.0, 0.5),
            black_to_white_gradient(),
        );
        let mut target = Framebuffer::new(6, 6, Color::RED).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(target.get_pixel(3, 1), Some(Color::rgb(32, 32, 32)));
        assert_eq!(target.get_pixel(3, 4), Some(Color::rgb(223, 223, 223)));
        assert_eq!(target.get_pixel(4, 1), Some(Color::RED));
        assert_eq!(stats.commands_executed, 1);
    }

    #[test]
    fn radial_gradient_uses_active_affine_transform_and_clip() {
        let mut list = DisplayList::new();
        assert!(list.push_transform(crate::Transform2D::translation(2.0, 1.0)));
        list.push_clip(Rect::new(2, 1, 3, 3));
        list.fill_radial_gradient(
            Rect::new(0, 0, 4, 4),
            crate::Vector::new(2.0, 2.0),
            2.0,
            black_to_white_gradient(),
        );
        let mut target = Framebuffer::new(7, 7, Color::RED).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(target.get_pixel(4, 3), Some(Color::rgb(90, 90, 90)));
        assert_eq!(target.get_pixel(2, 1), Some(Color::WHITE));
        assert_eq!(target.get_pixel(5, 3), Some(Color::RED));
        assert_eq!(stats.commands_executed, 1);
    }

    #[test]
    fn conic_gradient_replays_with_transform_and_nested_clip() {
        let mut list = DisplayList::new();
        assert!(list.push_transform(crate::Transform2D::translation(2.0, 1.0)));
        list.push_clip(Rect::new(2, 1, 3, 3));
        list.fill_conic_gradient(
            Rect::new(0, 0, 4, 4),
            crate::Vector::new(2.0, 2.0),
            0.0,
            black_to_white_gradient(),
        );
        let mut target = Framebuffer::new(7, 7, Color::RED).unwrap();
        let stats = list.replay(&mut target);

        assert_eq!(target.get_pixel(2, 1), Some(Color::rgb(159, 159, 159)));
        assert_eq!(target.get_pixel(4, 3), Some(Color::rgb(32, 32, 32)));
        assert_eq!(target.get_pixel(5, 3), Some(Color::RED));
        assert_eq!(stats.commands_submitted, 1);
        assert_eq!(stats.commands_executed, 1);
    }

    #[test]
    fn singular_gradient_transform_is_skipped() {
        let mut list = DisplayList::new();
        assert!(list.push_transform(crate::Transform2D::scale(0.0, 1.0)));
        list.fill_linear_gradient(
            Rect::new(0, 0, 4, 4),
            crate::Vector::new(0.0, 0.0),
            crate::Vector::new(4.0, 4.0),
            black_to_white_gradient(),
        );
        let mut target = Framebuffer::new(4, 4, Color::RED).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(stats.commands_executed, 0);
        assert_eq!(stats.commands_skipped, 1);
        assert!(target.pixels().iter().all(|pixel| *pixel == Color::RED));
    }

    #[test]
    fn display_list_triangle_fills_and_strokes_respect_transform_and_clip() {
        let mut list = DisplayList::new();
        assert!(list.push_transform(crate::Transform2D::translation(1.0, 1.0)));
        list.push_clip(Rect::new(2, 2, 5, 5));
        list.fill_triangle_aa(
            Point::new(0, 0),
            Point::new(5, 0),
            Point::new(0, 5),
            Color::WHITE,
        )
        .unwrap();
        list.stroke_triangle_aa(
            Point::new(0, 0),
            Point::new(5, 0),
            Point::new(0, 5),
            crate::StrokeStyle::new(1.0),
            Color::RED,
        )
        .unwrap();

        let mut target = Framebuffer::new(8, 8, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(stats.commands_submitted, 2);
        assert_eq!(stats.commands_executed, 2);
        assert_eq!(target.get_pixel(1, 1), Some(Color::BLACK));
        assert!(target.pixels().contains(&Color::WHITE));
        assert!(target
            .pixels()
            .iter()
            .any(|pixel| pixel.r > pixel.g && pixel.r > pixel.b));
        assert!(target.pixels().iter().any(|pixel| {
            *pixel != Color::BLACK && *pixel != Color::WHITE && *pixel != Color::RED
        }));
    }

    #[test]
    fn display_list_circle_primitives_support_fill_stroke_and_zero_radius() {
        let mut list = DisplayList::new();
        list.fill_circle(Point::new(3, 3), 2, Color::WHITE).unwrap();
        list.stroke_circle_aa(Point::new(3, 3), 2, StrokeStyle::new(1.0), Color::RED)
            .unwrap();
        list.fill_circle_aa(Point::new(6, 6), 0, Color::BLUE)
            .unwrap();
        let mut target = Framebuffer::new(8, 8, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);
        assert_eq!(stats.commands_submitted, 2);
        assert_eq!(stats.commands_executed, 2);
        assert!(target.pixels().contains(&Color::WHITE));
        assert!(target
            .pixels()
            .iter()
            .any(|pixel| pixel.r > pixel.g && pixel.r > pixel.b));
        assert_eq!(target.get_pixel(6, 6), Some(Color::BLACK));
    }

    #[test]
    fn antialiased_line_respects_active_transform_and_clip() {
        let mut list = DisplayList::new();
        assert!(list.push_transform(crate::Transform2D::translation(1.0, 1.0)));
        list.push_clip(Rect::new(2, 2, 4, 4));
        list.line_aa(Point::new(0, 0), Point::new(6, 4), Color::WHITE);

        let mut target = Framebuffer::new(9, 8, Color::BLACK).unwrap();
        let stats = list.replay(&mut target);

        assert_eq!(stats.commands_submitted, 1);
        assert_eq!(stats.commands_executed, 1);
        assert_eq!(target.get_pixel(1, 1), Some(Color::BLACK));
        assert!(target
            .pixels()
            .iter()
            .any(|pixel| { *pixel != Color::BLACK && *pixel != Color::WHITE }));
        assert!(target.pixels().contains(&Color::WHITE));
    }

    #[test]
    fn texture_region_command_replays_atlas_subrectangle_with_clip() {
        let texture = std::sync::Arc::new(
            crate::Texture::new(
                4,
                2,
                vec![
                    Color::RED,
                    Color::GREEN,
                    Color::BLUE,
                    Color::WHITE,
                    Color::YELLOW,
                    Color::CYAN,
                    Color::MAGENTA,
                    Color::BLACK,
                ],
            )
            .unwrap(),
        );
        let source = Rect::new(1, 0, 2, 2);
        let destination = Rect::new(1, 1, 4, 4);
        let clip = Rect::new(2, 0, 2, 5);
        let mut list = DisplayList::new();
        list.push_clip(clip);
        assert!(list.draw_texture_region(
            std::sync::Arc::clone(&texture),
            source,
            destination,
            crate::TextureFilter::Bilinear,
        ));

        let mut expected = Framebuffer::new(7, 6, Color::BLACK).unwrap();
        crate::draw_texture_region_clipped(
            &mut expected,
            &texture,
            source,
            destination,
            crate::TextureFilter::Bilinear,
            clip,
        );
        let mut actual = Framebuffer::new(7, 6, Color::BLACK).unwrap();
        let mut scratch = crate::TextureDrawScratch::default();
        let stats = list.replay_with_scratch(&mut actual, &mut scratch);
        assert_eq!(actual.pixels(), expected.pixels());
        assert_eq!(stats.commands_submitted, 1);
        assert_eq!(stats.commands_executed, 1);
        assert_eq!(stats.commands_skipped, 0);
    }

    #[test]
    fn texture_region_rejects_invalid_source_and_active_transform() {
        let texture =
            std::sync::Arc::new(crate::Texture::new(2, 2, vec![Color::WHITE; 4]).unwrap());
        let mut list = DisplayList::new();
        assert!(!list.draw_texture_region(
            std::sync::Arc::clone(&texture),
            Rect::new(1, 1, 2, 2),
            Rect::new(0, 0, 2, 2),
            crate::TextureFilter::Nearest,
        ));
        assert!(list.push_transform(Transform2D::translation(1.0, 0.0)));
        assert!(!list.draw_texture_region(
            texture,
            Rect::new(0, 0, 1, 1),
            Rect::new(0, 0, 2, 2),
            crate::TextureFilter::Nearest,
        ));
        assert!(list.is_empty());
    }

    #[test]
    fn nine_slice_texture_command_replays_with_clip_and_reusable_scratch() {
        let texture = std::sync::Arc::new(
            crate::Texture::new(
                3,
                3,
                vec![
                    Color::RED,
                    Color::GREEN,
                    Color::BLUE,
                    Color::YELLOW,
                    Color::WHITE,
                    Color::CYAN,
                    Color::MAGENTA,
                    Color::rgb(80, 90, 100),
                    Color::BLACK,
                ],
            )
            .unwrap(),
        );
        let source = Rect::new(0, 0, 3, 3);
        let destination = Rect::new(1, 1, 7, 5);
        let margins = crate::NineSliceMargins::new(1, 1, 1, 1);
        let clip = Rect::new(2, 0, 5, 6);

        let mut list = DisplayList::new();
        list.push_clip(clip);
        assert!(list.draw_nine_slice_texture(
            std::sync::Arc::clone(&texture),
            source,
            destination,
            margins,
            crate::TextureFilter::Bilinear,
        ));
        assert_eq!(list.len(), 1);

        let mut expected = Framebuffer::new(9, 7, Color::BLACK).unwrap();
        crate::draw_texture_nine_slice_clipped(
            &mut expected,
            &texture,
            source,
            destination,
            margins,
            crate::TextureFilter::Bilinear,
            clip,
        );
        let mut actual = Framebuffer::new(9, 7, Color::BLACK).unwrap();
        let mut scratch = crate::TextureDrawScratch::default();
        let stats = list.replay_with_scratch(&mut actual, &mut scratch);

        assert_eq!(actual.pixels(), expected.pixels());
        assert_eq!(stats.commands_submitted, 1);
        assert_eq!(stats.commands_executed, 1);
        assert_eq!(stats.commands_skipped, 0);
    }

    #[test]
    fn nine_slice_texture_rejects_active_affine_transform() {
        let texture = std::sync::Arc::new(crate::Texture::new(1, 1, vec![Color::WHITE]).unwrap());
        let mut list = DisplayList::new();
        assert!(list.push_transform(Transform2D::translation(1.0, 0.0)));
        assert!(!list.draw_nine_slice_texture(
            texture,
            Rect::new(0, 0, 1, 1),
            Rect::new(0, 0, 3, 3),
            crate::NineSliceMargins::new(0, 0, 0, 0),
            crate::TextureFilter::Nearest,
        ));
        assert!(list.is_empty());
    }

    #[test]
    fn clear_resets_clip_independently_and_list_can_be_reused() {
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(1, 1, 2, 2));
        list.clear_color(Color::BLUE);
        list.fill_rect(Rect::new(0, 0, 4, 4), Color::RED);

        let mut target = Framebuffer::new(4, 4, Color::BLACK).unwrap();
        list.replay(&mut target);
        assert_eq!(target.get_pixel(0, 0), Some(Color::BLUE));
        assert_eq!(target.get_pixel(1, 1), Some(Color::RED));

        list.clear();
        assert!(list.is_empty());
        list.clear_color(Color::GREEN);
        list.replay(&mut target);
        assert!(target.pixels().iter().all(|pixel| *pixel == Color::GREEN));
    }

    #[test]
    fn display_list_memory_lifecycle_retains_reuses_and_releases_storage() {
        let mut list = DisplayList::with_capacity(12);
        list.try_reserve_stacks(4, 5).unwrap();
        list.push_clip(Rect::new(0, 0, 8, 8));
        assert!(list.push_transform(Transform2D::translation(1.0, 2.0)));
        list.clear_color(Color::BLUE);
        let allocated = list.allocated_bytes();
        assert!(allocated >= 12 * core::mem::size_of::<super::Command>());
        assert!(list.clip_stack_capacity() >= 4);
        assert!(list.transform_stack_capacity() >= 5);
        list.clear();
        assert!(list.is_empty());
        assert_eq!(list.allocated_bytes(), allocated);
        assert_eq!(list.trim_to_budget(allocated), 0);
        assert!(list.trim_to_budget(0) > 0);
        assert_eq!(list.allocated_bytes(), 0);
        assert_eq!(list.command_capacity(), 0);
        assert_eq!(list.clip_stack_capacity(), 0);
        assert_eq!(list.transform_stack_capacity(), 0);
        list.clear_color(Color::GREEN);
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn renderer_reuses_stroke_workspace_across_display_list_frames() {
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(2.0, 2.0));
        path.line_to(crate::Vector::new(22.0, 7.0));
        path.line_to(crate::Vector::new(13.0, 23.0));
        path.close();

        let mut list = DisplayList::new();
        list.stroke_path(
            path.clone(),
            Transform2D::IDENTITY,
            crate::StrokeStyle::new(2.5),
            Color::WHITE,
            0.2,
        )
        .unwrap();
        list.stroke_path_aa(
            path,
            Transform2D::IDENTITY,
            crate::StrokeStyle::new(1.5),
            Color::rgba(255, 80, 20, 190),
            0.2,
        )
        .unwrap();

        let mut renderer = super::DisplayListRenderer::new();
        let mut first = Framebuffer::new(32, 32, Color::BLACK).unwrap();
        let first_stats = renderer.replay(&list, &mut first);
        let retained_bytes = renderer.allocated_bytes();
        assert!(retained_bytes > 0);

        let mut second = Framebuffer::new(32, 32, Color::BLACK).unwrap();
        let second_stats = renderer.replay(&list, &mut second);
        assert_eq!(first_stats, second_stats);
        assert_eq!(first.pixels(), second.pixels());
        assert_eq!(renderer.allocated_bytes(), retained_bytes);

        let released = renderer.trim_to_budget(0);
        assert_eq!(released, retained_bytes);
        assert_eq!(renderer.allocated_bytes(), 0);
    }

    #[test]
    fn display_list_renderer_exposes_reusable_scratch_lifecycle() {
        let mut renderer = crate::DisplayListRenderer::new();
        assert_eq!(renderer.allocated_bytes(), 0);
        renderer.release();
        assert_eq!(renderer.trim_to_budget(0), 0);
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_triangle_translation_tessellates_paths_and_preserves_command_order() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(1.0, 1.0))
            .line_to(crate::Vector::new(7.0, 1.0))
            .line_to(crate::Vector::new(7.0, 3.0))
            .line_to(crate::Vector::new(3.0, 3.0))
            .line_to(crate::Vector::new(3.0, 7.0))
            .line_to(crate::Vector::new(1.0, 7.0))
            .close();

        let mut list = DisplayList::new();
        list.fill_rect(Rect::new(0, 0, 1, 1), Color::RED);
        list.fill_path(path, Transform2D::IDENTITY, Color::BLUE, 0.25)
            .unwrap();
        list.fill_rect(Rect::new(7, 7, 1, 1), Color::GREEN);

        let (clear, triangles) = list.gpu_triangles(8, 8).unwrap();
        assert_eq!(clear, crate::gpu::GpuColor::from(Color::TRANSPARENT));
        assert!(triangles.len() > 4);
        assert_eq!(triangles[0].color, crate::gpu::GpuColor::from(Color::RED));
        assert_eq!(triangles[1].color, crate::gpu::GpuColor::from(Color::RED));
        assert!(triangles[2..triangles.len() - 2]
            .iter()
            .all(|triangle| triangle.color == crate::gpu::GpuColor::from(Color::BLUE)));
        assert_eq!(
            triangles[triangles.len() - 2].color,
            crate::gpu::GpuColor::from(Color::GREEN)
        );
        assert_eq!(
            triangles[triangles.len() - 1].color,
            crate::gpu::GpuColor::from(Color::GREEN)
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_triangle_translation_honors_clear_and_clips_paths() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(0.0, 0.0))
            .line_to(crate::Vector::new(8.0, 0.0))
            .line_to(crate::Vector::new(8.0, 8.0))
            .line_to(crate::Vector::new(4.0, 4.0))
            .line_to(crate::Vector::new(0.0, 8.0))
            .close();

        let mut list = DisplayList::new();
        list.fill_rect(Rect::new(0, 0, 8, 8), Color::RED);
        list.clear_color(Color::GREEN);
        list.push_clip(Rect::new(2, 3, 3, 2));
        list.fill_path(path, Transform2D::IDENTITY, Color::BLUE, 0.25)
            .unwrap();

        let (clear, triangles) = list.gpu_triangles(8, 8).unwrap();
        assert_eq!(clear, crate::gpu::GpuColor::from(Color::GREEN));
        assert!(!triangles.is_empty());
        assert!(triangles.iter().all(|triangle| {
            triangle.color == crate::gpu::GpuColor::from(Color::BLUE)
                && triangle
                    .points
                    .iter()
                    .all(|point| (2.0..=5.0).contains(&point.x) && (3.0..=5.0).contains(&point.y))
        }));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_clips_rectangle_batches_and_honors_late_clear() {
        let mut list = DisplayList::new();
        list.clear_color(Color::BLUE);
        list.fill_rects(&[Rect::new(0, 0, 8, 8)], Color::RED);
        list.clear_color(Color::GREEN);
        list.push_clip(Rect::new(2, 1, 3, 4));
        list.fill_rects(&[Rect::new(0, 0, 8, 8)], Color::rgba(10, 20, 30, 128));

        let (clear, rectangles) = list.gpu_rect_instances(8, 8).unwrap();
        assert_eq!(clear, crate::gpu::GpuColor::from(Color::GREEN));
        assert_eq!(rectangles.len(), 1);
        assert_eq!(
            rectangles[0].rect,
            crate::gpu::GpuRect::new(2.0, 1.0, 3.0, 4.0)
        );
        assert_eq!(
            rectangles[0].color,
            crate::gpu::GpuColor::from(Color::rgba(10, 20, 30, 128))
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_uses_native_triangles_for_simple_butt_strokes() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 4.0))
            .line_to(crate::Vector::new(10.0, 4.0));
        let geometry = path.flatten(0.25).unwrap();
        let mut triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(2.0).with_cap(super::StrokeCap::Butt),
            Color::rgba(30, 60, 90, 200),
            false,
            Rect::new(0, 0, 16, 12),
            16,
            12,
            &mut triangles,
        )
        .unwrap();
        assert!(handled);
        assert_eq!(triangles.len(), 2);
        assert!(triangles.iter().all(|triangle| {
            triangle.color == crate::gpu::GpuColor::from(Color::rgba(30, 60, 90, 200))
        }));
        assert_eq!(
            triangles[0].points,
            [
                crate::Vector::new(2.0, 5.0),
                crate::Vector::new(2.0, 3.0),
                crate::Vector::new(10.0, 5.0),
            ]
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_keeps_all_join_styles_native_for_collinear_strokes() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 4.0))
            .line_to(crate::Vector::new(6.0, 4.0))
            .line_to(crate::Vector::new(10.0, 4.0));
        let geometry = path.flatten(0.25).unwrap();

        for join in [
            crate::StrokeJoin::Round,
            crate::StrokeJoin::Bevel,
            crate::StrokeJoin::Miter,
        ] {
            let mut triangles = Vec::new();
            let handled = super::gpu_append_native_stroke(
                &geometry,
                StrokeStyle::new(2.0)
                    .with_cap(super::StrokeCap::Butt)
                    .with_join(join)
                    .with_miter_limit(3.0),
                Color::WHITE,
                false,
                Rect::new(0, 0, 16, 12),
                16,
                12,
                &mut triangles,
            )
            .unwrap();

            assert!(
                handled,
                "join style {join:?} should be native for collinear geometry"
            );
            assert_eq!(triangles.len(), 2);
        }
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_uses_native_capsule_mesh_for_round_capped_collinear_strokes() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(4.0, 6.0))
            .line_to(crate::Vector::new(12.0, 6.0));
        let geometry = path.flatten(0.25).unwrap();
        let mut triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(4.0).with_cap(super::StrokeCap::Round),
            Color::WHITE,
            false,
            Rect::new(0, 0, 20, 16),
            20,
            16,
            &mut triangles,
        )
        .unwrap();

        assert!(handled);
        assert_eq!(triangles.len(), super::gpu_round_cap_segments(2.0) * 2 + 2);
        let points: Vec<_> = triangles
            .iter()
            .flat_map(|triangle| triangle.points)
            .collect();
        assert!(points
            .iter()
            .any(|point| { (point.x - 2.0).abs() < 1.0e-4 && (point.y - 6.0).abs() < 1.0e-4 }));
        assert!(points
            .iter()
            .any(|point| { (point.x - 14.0).abs() < 1.0e-4 && (point.y - 6.0).abs() < 1.0e-4 }));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_builds_finite_round_capsules_for_reversed_diagonal_paths() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(14.0, 12.0))
            .line_to(crate::Vector::new(8.0, 8.0))
            .line_to(crate::Vector::new(2.0, 4.0));
        let geometry = path.flatten(0.25).unwrap();
        let mut triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(3.0).with_cap(super::StrokeCap::Round),
            Color::rgba(80, 120, 200, 160),
            false,
            Rect::new(0, 0, 20, 18),
            20,
            18,
            &mut triangles,
        )
        .unwrap();

        assert!(handled);
        assert_eq!(triangles.len(), super::gpu_round_cap_segments(1.5) * 2 + 2);
        assert!(triangles.iter().all(|triangle| {
            triangle
                .points
                .iter()
                .all(|point| point.x.is_finite() && point.y.is_finite())
                && triangle.color == crate::gpu::GpuColor::from(Color::rgba(80, 120, 200, 160))
        }));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_builds_analytic_capsule_instance_for_straight_round_stroke() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(4.0, 6.0))
            .line_to(crate::Vector::new(12.0, 6.0));
        let geometry = path.flatten(0.25).unwrap();
        let color = Color::rgba(80, 120, 200, 160);
        let mut capsules = Vec::new();
        let handled = super::gpu_append_native_capsule_draw(
            &geometry,
            StrokeStyle::new(4.0).with_cap(super::StrokeCap::Round),
            color,
            Rect::new(0, 0, 20, 16),
            20,
            16,
            &mut capsules,
        )
        .unwrap();

        assert!(handled);
        assert_eq!(capsules.len(), 1);
        let capsule = &capsules[0];
        assert_eq!(capsule.kind, crate::gpu::GpuGradientKind::Capsule);
        assert_eq!(capsule.params, [4.0, 6.0, 12.0, 6.0]);
        assert_eq!(capsule.local_rect, [2.0, 4.0, 12.0, 4.0]);
        assert_eq!(
            capsule.destination,
            crate::gpu::GpuRect::new(2.0, 4.0, 12.0, 4.0)
        );
        assert_eq!(capsule.lookup.as_ref(), &[color]);
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_analytic_capsule_supports_diagonal_and_vertical_strokes() {
        let cases = [
            (
                crate::Vector::new(14.0, 12.0),
                crate::Vector::new(2.0, 4.0),
                [0.0, 2.0, 16.0, 12.0],
            ),
            (
                crate::Vector::new(8.0, 2.0),
                crate::Vector::new(8.0, 12.0),
                [6.0, 0.0, 4.0, 14.0],
            ),
        ];
        for (start, end, expected_bounds) in cases {
            let mut path = Path::new();
            path.move_to(start).line_to(end);
            let geometry = path.flatten(0.25).unwrap();
            let mut capsules = Vec::new();
            let handled = super::gpu_append_native_capsule_draw(
                &geometry,
                StrokeStyle::new(4.0).with_cap(super::StrokeCap::Round),
                Color::rgba(30, 80, 160, 192),
                Rect::new(0, 0, 24, 20),
                24,
                20,
                &mut capsules,
            )
            .unwrap();

            assert!(handled);
            assert_eq!(capsules.len(), 1);
            assert_eq!(capsules[0].kind, crate::gpu::GpuGradientKind::Capsule);
            for (actual, expected) in capsules[0].local_rect.into_iter().zip(expected_bounds) {
                assert!((actual - expected).abs() < 1.0e-4);
            }
        }
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_analytic_capsule_fast_path_respects_clip_bounds() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(4.0, 8.0))
            .line_to(crate::Vector::new(16.0, 8.0));
        let geometry = path.flatten(0.25).unwrap();
        let mut capsules = Vec::new();
        let handled = super::gpu_append_native_capsule_draw(
            &geometry,
            StrokeStyle::new(4.0).with_cap(super::StrokeCap::Round),
            Color::WHITE,
            Rect::new(8, 6, 5, 5),
            24,
            20,
            &mut capsules,
        )
        .unwrap();

        assert!(handled);
        assert_eq!(capsules.len(), 1);
        assert_eq!(
            capsules[0].destination,
            crate::gpu::GpuRect::new(8.0, 6.0, 5.0, 4.0)
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_analytic_capsule_fast_path_builds_round_join_polylines_and_contours() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 2.0))
            .line_to(crate::Vector::new(8.0, 2.0))
            .line_to(crate::Vector::new(8.0, 8.0));
        path.move_to(crate::Vector::new(12.0, 2.0))
            .line_to(crate::Vector::new(18.0, 2.0));
        let geometry = path.flatten(0.25).unwrap();
        let mut output = Vec::new();

        let handled = super::gpu_append_native_capsule_draw(
            &geometry,
            StrokeStyle::new(3.0)
                .with_cap(super::StrokeCap::Round)
                .with_join(crate::StrokeJoin::Round),
            Color::WHITE,
            Rect::new(0, 0, 24, 16),
            24,
            16,
            &mut output,
        )
        .unwrap();

        assert!(handled);
        assert_eq!(output.len(), 3);
        assert_eq!(output[0].params, [2.0, 2.0, 8.0, 2.0]);
        assert_eq!(output[1].params, [8.0, 2.0, 8.0, 8.0]);
        assert_eq!(output[2].params, [12.0, 2.0, 18.0, 2.0]);
        assert!(output
            .iter()
            .all(|draw| std::sync::Arc::ptr_eq(&draw.lookup, &output[0].lookup)));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_analytic_capsule_fast_path_builds_closed_round_join_contours() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(3.0, 3.0))
            .line_to(crate::Vector::new(12.0, 3.0))
            .line_to(crate::Vector::new(8.0, 11.0))
            .close();
        let geometry = path.flatten(0.25).unwrap();
        let mut output = Vec::new();

        let handled = super::gpu_append_native_capsule_draw(
            &geometry,
            StrokeStyle::new(2.0).with_join(crate::StrokeJoin::Round),
            Color::WHITE,
            Rect::new(0, 0, 20, 16),
            20,
            16,
            &mut output,
        )
        .unwrap();

        assert!(handled);
        assert_eq!(output.len(), 3);
        assert_eq!(output[0].params, [3.0, 3.0, 12.0, 3.0]);
        assert_eq!(output[1].params, [12.0, 3.0, 8.0, 11.0]);
        assert_eq!(output[2].params, [8.0, 11.0, 3.0, 3.0]);
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_analytic_capsule_fast_path_covers_acute_round_joins() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 12.0))
            .line_to(crate::Vector::new(12.0, 2.0))
            .line_to(crate::Vector::new(17.0, 12.0));
        let geometry = path.flatten(0.25).unwrap();
        let mut output = Vec::new();

        let handled = super::gpu_append_native_capsule_draw(
            &geometry,
            StrokeStyle::new(3.0)
                .with_cap(super::StrokeCap::Round)
                .with_join(crate::StrokeJoin::Round),
            Color::WHITE,
            Rect::new(0, 0, 24, 18),
            24,
            18,
            &mut output,
        )
        .unwrap();

        assert!(handled);
        assert_eq!(output.len(), 2);
        assert_eq!(output[0].params, [2.0, 12.0, 12.0, 2.0]);
        assert_eq!(output[1].params, [12.0, 2.0, 17.0, 12.0]);
        assert!(output.iter().all(|draw| {
            draw.kind == crate::gpu::GpuGradientKind::Capsule
                && draw.lookup.as_ref() == &[Color::WHITE]
        }));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_analytic_capsule_fast_path_covers_retraced_round_strokes() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(3.0, 8.0))
            .line_to(crate::Vector::new(15.0, 8.0))
            .line_to(crate::Vector::new(3.0, 8.0));
        let geometry = path.flatten(0.25).unwrap();
        let mut output = Vec::new();

        let handled = super::gpu_append_native_capsule_draw(
            &geometry,
            StrokeStyle::new(4.0)
                .with_cap(super::StrokeCap::Round)
                .with_join(crate::StrokeJoin::Round),
            Color::WHITE,
            Rect::new(0, 0, 20, 16),
            20,
            16,
            &mut output,
        )
        .unwrap();

        // The two identical, oppositely directed capsules are safe to overlap
        // because the fast path is restricted to fully opaque stroke colors.
        assert!(handled);
        assert_eq!(output.len(), 2);
        assert_eq!(output[0].params, [3.0, 8.0, 15.0, 8.0]);
        assert_eq!(output[1].params, [15.0, 8.0, 3.0, 8.0]);
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_analytic_capsule_fast_path_preserves_translucent_and_non_round_fallbacks() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 2.0))
            .line_to(crate::Vector::new(8.0, 2.0))
            .line_to(crate::Vector::new(8.0, 8.0));
        let geometry = path.flatten(0.25).unwrap();

        let mut translucent = Vec::new();
        assert!(!super::gpu_append_native_capsule_draw(
            &geometry,
            StrokeStyle::new(3.0)
                .with_cap(super::StrokeCap::Round)
                .with_join(crate::StrokeJoin::Round),
            Color::rgba(255, 255, 255, 128),
            Rect::new(0, 0, 16, 16),
            16,
            16,
            &mut translucent,
        )
        .unwrap());
        assert!(translucent.is_empty());

        let mut miter = Vec::new();
        assert!(!super::gpu_append_native_capsule_draw(
            &geometry,
            StrokeStyle::new(3.0)
                .with_cap(super::StrokeCap::Round)
                .with_join(crate::StrokeJoin::Miter),
            Color::WHITE,
            Rect::new(0, 0, 16, 16),
            16,
            16,
            &mut miter,
        )
        .unwrap());
        assert!(miter.is_empty());
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_clips_native_round_capsule_mesh() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 6.0))
            .line_to(crate::Vector::new(12.0, 6.0));
        let geometry = path.flatten(0.25).unwrap();
        let clip = Rect::new(4, 4, 6, 4);
        let mut triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(4.0).with_cap(super::StrokeCap::Round),
            Color::WHITE,
            false,
            clip,
            20,
            16,
            &mut triangles,
        )
        .unwrap();

        assert!(handled);
        assert!(!triangles.is_empty());
        assert!(triangles
            .iter()
            .flat_map(|triangle| triangle.points)
            .all(|point| {
                point.x >= clip.x as f32
                    && point.x <= (clip.x + clip.width) as f32
                    && point.y >= clip.y as f32
                    && point.y <= (clip.y + clip.height) as f32
            }));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_uses_native_triangles_for_square_capped_collinear_strokes() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 4.0))
            .line_to(crate::Vector::new(10.0, 4.0));
        let geometry = path.flatten(0.25).unwrap();
        let mut triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(2.0).with_cap(super::StrokeCap::Square),
            Color::WHITE,
            false,
            Rect::new(0, 0, 16, 12),
            16,
            12,
            &mut triangles,
        )
        .unwrap();

        assert!(handled);
        assert_eq!(triangles.len(), 2);
        let points: Vec<_> = triangles
            .iter()
            .flat_map(|triangle| triangle.points)
            .collect();
        assert!(points
            .iter()
            .any(|point| *point == crate::Vector::new(1.0, 5.0)));
        assert!(points
            .iter()
            .any(|point| *point == crate::Vector::new(1.0, 3.0)));
        assert!(points
            .iter()
            .any(|point| *point == crate::Vector::new(11.0, 5.0)));
        assert!(points
            .iter()
            .any(|point| *point == crate::Vector::new(11.0, 3.0)));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_uses_native_mesh_for_opaque_single_bend_strokes() {
        for (join, expected_join_triangles) in [
            (crate::StrokeJoin::Bevel, 1),
            (crate::StrokeJoin::Miter, 2),
            (crate::StrokeJoin::Round, 2),
        ] {
            let mut path = Path::new();
            path.move_to(crate::Vector::new(2.0, 4.0))
                .line_to(crate::Vector::new(8.0, 4.0))
                .line_to(crate::Vector::new(8.0, 10.0));
            let geometry = path.flatten(0.25).unwrap();
            let style = StrokeStyle::new(2.0).with_join(join);
            let mut triangles = Vec::new();
            let handled = super::gpu_append_native_stroke(
                &geometry,
                style,
                Color::WHITE,
                false,
                Rect::new(0, 0, 16, 16),
                16,
                16,
                &mut triangles,
            )
            .unwrap();

            assert!(handled, "join {join:?} should use the native mesh");
            assert_eq!(triangles.len(), 4 + expected_join_triangles);
            assert!(triangles.iter().all(|triangle| triangle
                .points
                .iter()
                .all(|point| { point.x.is_finite() && point.y.is_finite() })));
            assert!(triangles
                .iter()
                .all(|triangle| triangle.color == crate::gpu::GpuColor::from(Color::WHITE)));
        }
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_accepts_intermediate_collinear_vertices_in_single_bend_strokes() {
        let cases = [
            [
                crate::Vector::new(2.0, 4.0),
                crate::Vector::new(5.0, 4.0),
                crate::Vector::new(8.0, 4.0),
                crate::Vector::new(8.0, 7.0),
                crate::Vector::new(8.0, 10.0),
            ],
            [
                crate::Vector::new(2.0, 4.0),
                crate::Vector::new(5.0, 4.0),
                crate::Vector::new(8.0, 4.0),
                crate::Vector::new(8.0, 1.0),
                crate::Vector::new(8.0, -2.0),
            ],
        ];
        for points in cases {
            let geometry = crate::path::FlattenedPath {
                subpaths: vec![crate::path::FlattenedSubpath {
                    points: points.to_vec(),
                    closed: false,
                }],
            };
            let mut triangles = Vec::new();
            let handled = super::gpu_append_native_stroke(
                &geometry,
                StrokeStyle::new(2.0).with_join(crate::StrokeJoin::Round),
                Color::WHITE,
                false,
                Rect::new(0, 0, 16, 16),
                16,
                16,
                &mut triangles,
            )
            .unwrap();
            assert!(handled);
            assert_eq!(triangles.len(), 10);
        }
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_clips_native_single_bend_mesh_and_uses_translucent_union_mesh() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 4.0))
            .line_to(crate::Vector::new(8.0, 4.0))
            .line_to(crate::Vector::new(8.0, 10.0));
        let geometry = path.flatten(0.25).unwrap();
        let clip = Rect::new(5, 5, 5, 5);
        let mut triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(2.0).with_join(crate::StrokeJoin::Bevel),
            Color::WHITE,
            false,
            clip,
            16,
            16,
            &mut triangles,
        )
        .unwrap();

        assert!(handled);
        assert!(!triangles.is_empty());
        assert!(triangles
            .iter()
            .flat_map(|triangle| triangle.points)
            .all(|point| {
                point.x >= clip.x as f32
                    && point.x <= (clip.x + clip.width) as f32
                    && point.y >= clip.y as f32
                    && point.y <= (clip.y + clip.height) as f32
            }));

        let mut translucent = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(2.0),
            Color::rgba(255, 255, 255, 128),
            false,
            Rect::new(0, 0, 16, 16),
            16,
            16,
            &mut translucent,
        )
        .unwrap();
        assert!(
            handled,
            "simple translucent single-bend strokes should use the non-overlapping native mesh"
        );
        assert!(
            !translucent.is_empty(),
            "the tessellated translucent stroke should emit native triangles"
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_supports_multi_bend_and_collinear_retracing_geometry() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 4.0))
            .line_to(crate::Vector::new(8.0, 4.0))
            .line_to(crate::Vector::new(8.0, 10.0))
            .line_to(crate::Vector::new(12.0, 12.0));
        let geometry = path.flatten(0.25).unwrap();
        for (cap, join, expected_triangles) in [
            (super::StrokeCap::Butt, crate::StrokeJoin::Bevel, 8),
            (super::StrokeCap::Square, crate::StrokeJoin::Miter, 10),
            (super::StrokeCap::Round, crate::StrokeJoin::Round, 18),
        ] {
            let mut triangles = Vec::new();
            let handled = super::gpu_append_native_stroke(
                &geometry,
                StrokeStyle::new(2.0).with_cap(cap).with_join(join),
                Color::WHITE,
                false,
                Rect::new(0, 0, 16, 16),
                16,
                16,
                &mut triangles,
            )
            .unwrap();

            assert!(
                handled,
                "multi-bend open polylines should use the native mesh"
            );
            assert_eq!(
                triangles.len(),
                expected_triangles,
                "cap {cap:?}, join {join:?}"
            );
            if cap == super::StrokeCap::Square {
                assert!(
                    triangles[0].points[0].x < 2.0,
                    "square caps extend the first segment by half the stroke width"
                );
            }
        }

        let mut reversal = Path::new();
        reversal
            .move_to(crate::Vector::new(2.0, 4.0))
            .line_to(crate::Vector::new(8.0, 4.0))
            .line_to(crate::Vector::new(3.0, 4.0));
        let reversal_geometry = reversal.flatten(0.25).unwrap();
        let mut fallback_triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &reversal_geometry,
            StrokeStyle::new(2.0),
            Color::WHITE,
            false,
            Rect::new(0, 0, 16, 16),
            16,
            16,
            &mut fallback_triangles,
        )
        .unwrap();
        assert!(
            handled,
            "collinear retracing has the same opaque butt-stroke coverage as its full extent"
        );
        assert_eq!(fallback_triangles.len(), 2);
        let x_bounds = fallback_triangles
            .iter()
            .flat_map(|triangle| triangle.points)
            .fold(
                (f32::INFINITY, f32::NEG_INFINITY),
                |(min_x, max_x), point| (min_x.min(point.x), max_x.max(point.x)),
            );
        assert!((x_bounds.0 - 2.0).abs() < 0.0001);
        assert!((x_bounds.1 - 8.0).abs() < 0.0001);

        for cap in [super::StrokeCap::Square, super::StrokeCap::Round] {
            let mut capped_triangles = Vec::new();
            let handled = super::gpu_append_native_stroke(
                &reversal_geometry,
                StrokeStyle::new(2.0).with_cap(cap),
                Color::WHITE,
                false,
                Rect::new(0, 0, 16, 16),
                16,
                16,
                &mut capped_triangles,
            )
            .unwrap();
            assert!(
                !handled,
                "{cap:?} caps must retain coverage fallback when the path reverses"
            );
            assert!(capped_triangles.is_empty());
        }

        let mut sharp = Path::new();
        sharp
            .move_to(crate::Vector::new(2.0, 4.0))
            .line_to(crate::Vector::new(8.0, 4.0))
            .line_to(crate::Vector::new(2.1, 4.1));
        let sharp_geometry = sharp.flatten(0.25).unwrap();
        let mut sharp_triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &sharp_geometry,
            StrokeStyle::new(2.0)
                .with_join(crate::StrokeJoin::Miter)
                .with_miter_limit(1.0),
            Color::WHITE,
            false,
            Rect::new(0, 0, 16, 16),
            16,
            16,
            &mut sharp_triangles,
        )
        .unwrap();
        assert!(
            !handled,
            "miter joins beyond their configured limit must fall back"
        );
        assert!(sharp_triangles.is_empty());
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_uses_native_translucent_union_mesh_for_cap_join_matrix() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 4.0))
            .line_to(crate::Vector::new(8.0, 4.0))
            .line_to(crate::Vector::new(8.0, 10.0))
            .line_to(crate::Vector::new(12.0, 12.0));
        let geometry = path.flatten(0.25).unwrap();
        for cap in [
            super::StrokeCap::Butt,
            super::StrokeCap::Square,
            super::StrokeCap::Round,
        ] {
            for join in [
                crate::StrokeJoin::Bevel,
                crate::StrokeJoin::Miter,
                crate::StrokeJoin::Round,
            ] {
                let mut triangles = Vec::new();
                let handled = super::gpu_append_native_stroke(
                    &geometry,
                    StrokeStyle::new(2.0).with_cap(cap).with_join(join),
                    Color::rgba(255, 255, 255, 128),
                    false,
                    Rect::new(0, 0, 16, 16),
                    16,
                    16,
                    &mut triangles,
                )
                .unwrap();
                assert!(
                    handled,
                    "translucent multi-bend strokes should use one native mesh: {cap:?}/{join:?}"
                );
                assert!(
                    !triangles.is_empty(),
                    "translucent union mesh should emit triangles: {cap:?}/{join:?}"
                );
                assert!(
                    triangles
                        .iter()
                        .flat_map(|triangle| triangle.points)
                        .all(|point| point.x.is_finite() && point.y.is_finite()),
                    "translucent union mesh should remain finite: {cap:?}/{join:?}"
                );
            }
        }

        let mut triangles = Vec::new();
        let mut closed = Path::new();
        closed
            .move_to(crate::Vector::new(2.0, 2.0))
            .line_to(crate::Vector::new(14.0, 2.0))
            .line_to(crate::Vector::new(14.0, 14.0))
            .line_to(crate::Vector::new(2.0, 14.0))
            .close();
        let closed_geometry = closed.flatten(0.25).unwrap();
        let handled = super::gpu_append_native_stroke(
            &closed_geometry,
            StrokeStyle::new(2.0),
            Color::rgba(255, 255, 255, 128),
            false,
            Rect::new(0, 0, 16, 16),
            16,
            16,
            &mut triangles,
        )
        .unwrap();
        assert!(
            !handled,
            "translucent closed contours retain coverage rasterization"
        );
        assert!(triangles.is_empty());
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_uses_native_mesh_for_simple_closed_strokes() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(3.0, 3.0))
            .line_to(crate::Vector::new(12.0, 3.0))
            .line_to(crate::Vector::new(12.0, 12.0))
            .line_to(crate::Vector::new(3.0, 12.0))
            .close();
        let geometry = path.flatten(0.25).unwrap();
        assert!(geometry.subpaths[0].closed);
        for (cap, join, expected) in [
            (super::StrokeCap::Butt, crate::StrokeJoin::Bevel, 12),
            (super::StrokeCap::Square, crate::StrokeJoin::Miter, 16),
            (super::StrokeCap::Round, crate::StrokeJoin::Round, 16),
        ] {
            let mut triangles = Vec::new();
            let handled = super::gpu_append_native_stroke(
                &geometry,
                StrokeStyle::new(2.0).with_cap(cap).with_join(join),
                Color::WHITE,
                false,
                Rect::new(0, 0, 16, 16),
                16,
                16,
                &mut triangles,
            )
            .unwrap();
            assert!(
                handled,
                "simple closed contours should use native GPU geometry"
            );
            assert_eq!(triangles.len(), expected, "cap {cap:?}, join {join:?}");
            assert!(triangles
                .iter()
                .flat_map(|triangle| triangle.points)
                .all(|point| point.x.is_finite() && point.y.is_finite()));
        }
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_closed_stroke_validation_bounds_work_for_large_contours() {
        let points =
            vec![crate::Vector::new(1.0, 1.0); super::GPU_NATIVE_CLOSED_STROKE_MAX_SEGMENTS + 1];
        assert!(super::gpu_native_closed_stroke_triangle_count(
            &points,
            1.0,
            StrokeStyle::new(2.0),
            Color::WHITE,
        )
        .is_none());
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_supports_concave_closed_stroke_contours() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 2.0))
            .line_to(crate::Vector::new(13.0, 2.0))
            .line_to(crate::Vector::new(13.0, 6.0))
            .line_to(crate::Vector::new(7.0, 6.0))
            .line_to(crate::Vector::new(7.0, 13.0))
            .line_to(crate::Vector::new(2.0, 13.0))
            .close();
        let geometry = path.flatten(0.25).unwrap();
        let mut triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(2.0).with_join(crate::StrokeJoin::Round),
            Color::WHITE,
            false,
            Rect::new(0, 0, 16, 16),
            16,
            16,
            &mut triangles,
        )
        .unwrap();
        assert!(handled);
        assert!(!triangles.is_empty());
        assert!(triangles
            .iter()
            .flat_map(|triangle| triangle.points)
            .all(|point| point.x.is_finite() && point.y.is_finite()));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_clips_native_closed_strokes_and_rejects_self_intersections() {
        let mut square = Path::new();
        square
            .move_to(crate::Vector::new(2.0, 2.0))
            .line_to(crate::Vector::new(14.0, 2.0))
            .line_to(crate::Vector::new(14.0, 14.0))
            .line_to(crate::Vector::new(2.0, 14.0))
            .close();
        let geometry = square.flatten(0.25).unwrap();
        let mut clipped = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(2.0),
            Color::WHITE,
            false,
            Rect::new(0, 0, 8, 8),
            16,
            16,
            &mut clipped,
        )
        .unwrap();
        assert!(handled);
        assert!(!clipped.is_empty());
        assert!(clipped
            .iter()
            .flat_map(|triangle| triangle.points)
            .all(|point| { point.x >= 0.0 && point.x <= 8.0 && point.y >= 0.0 && point.y <= 8.0 }));

        let mut bow_tie = Path::new();
        bow_tie
            .move_to(crate::Vector::new(2.0, 2.0))
            .line_to(crate::Vector::new(14.0, 14.0))
            .line_to(crate::Vector::new(2.0, 14.0))
            .line_to(crate::Vector::new(14.0, 2.0))
            .close();
        let crossing = bow_tie.flatten(0.25).unwrap();
        let mut fallback = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &crossing,
            StrokeStyle::new(2.0),
            Color::WHITE,
            false,
            Rect::new(0, 0, 16, 16),
            16,
            16,
            &mut fallback,
        )
        .unwrap();
        assert!(
            !handled,
            "self-intersecting contours retain coverage rasterization"
        );
        assert!(fallback.is_empty());
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_native_polyline_cap_validation_rejects_overflowing_extensions() {
        let points = [
            crate::Vector::new(f32::MAX * 0.99, 1.0),
            crate::Vector::new(f32::MAX * 0.995, 1.0),
            crate::Vector::new(f32::MAX, 4.0),
        ];
        assert!(super::gpu_native_polyline_stroke_triangle_count(
            &points,
            f32::MAX * 0.5,
            StrokeStyle::new(f32::MAX).with_cap(super::StrokeCap::Square),
            Color::WHITE,
        )
        .is_none());
        assert!(!super::gpu_native_round_cap_bounds_are_finite(
            crate::Vector::new(f32::MAX, 0.0),
            f32::MAX * 0.5,
        ));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_stroke_sweep_intersection_matches_brute_force_reference() {
        fn brute_force(points: &[crate::Vector], closed: bool) -> bool {
            let count = if closed {
                points.len()
            } else {
                points.len() - 1
            };
            for first in 0..count {
                for second in first + 1..count {
                    let distance = second - first;
                    if distance == 1 || (closed && distance == count - 1) {
                        continue;
                    }
                    if super::gpu_stroke_segments_intersect(
                        points[first],
                        points[(first + 1) % points.len()],
                        points[second],
                        points[(second + 1) % points.len()],
                    ) {
                        return true;
                    }
                }
            }
            false
        }

        let mut seed = 0x9e37_79b9_u32;
        let mut scratch = crate::gpu_tessellation::TessellationScratch::default();
        for closed in [false, true] {
            for _ in 0..256 {
                let mut points = Vec::new();
                for _ in 0..12 {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let x = ((seed >> 8) % 97) as f32;
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let y = ((seed >> 8) % 89) as f32;
                    points.push(crate::Vector::new(x, y));
                }
                assert_eq!(
                    super::gpu_stroke_polyline_has_intersections(
                        &points,
                        closed,
                        &mut scratch.stroke_intersection_bounds,
                    ),
                    brute_force(&points, closed),
                    "broad-phase result diverged for closed={closed}, points={points:?}"
                );
            }
        }
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_stroke_intersection_axis_uses_interval_density() {
        let points = [
            crate::Vector::new(0.0, 0.0),
            crate::Vector::new(900.0, 1.0),
            crate::Vector::new(100.0, 2.0),
            crate::Vector::new(1000.0, 3.0),
        ];

        assert!(
            !super::gpu_stroke_intersection_sort_x(&points, points.len()),
            "short, sparse Y intervals should be the sweep axis even when X has greater extent"
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_stroke_sweep_intersection_keeps_vertical_and_horizontal_crossings() {
        let mut scratch = crate::gpu_tessellation::TessellationScratch::default();
        let horizontal = [
            crate::Vector::new(0.0, 5.0),
            crate::Vector::new(10.0, 5.0),
            crate::Vector::new(10.0, 10.0),
            crate::Vector::new(5.0, 10.0),
            crate::Vector::new(5.0, 0.0),
        ];
        assert!(super::gpu_stroke_polyline_has_intersections(
            &horizontal,
            false,
            &mut scratch.stroke_intersection_bounds
        ));

        let vertical = [
            crate::Vector::new(5.0, 0.0),
            crate::Vector::new(5.0, 10.0),
            crate::Vector::new(10.0, 10.0),
            crate::Vector::new(10.0, 5.0),
            crate::Vector::new(0.0, 5.0),
        ];
        assert!(super::gpu_stroke_polyline_has_intersections(
            &vertical,
            false,
            &mut scratch.stroke_intersection_bounds
        ));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_stroke_outline_validation_rejects_crossings_and_non_adjacent_touches() {
        let mut scratch = crate::gpu_tessellation::TessellationScratch::default();
        let crossing = [
            crate::Vector::new(0.0, 0.0),
            crate::Vector::new(4.0, 4.0),
            crate::Vector::new(0.0, 4.0),
            crate::Vector::new(4.0, 0.0),
        ];
        assert!(!super::gpu_stroke_outline_is_simple(
            &crossing,
            &mut scratch.stroke_intersection_bounds
        ));

        let touching = [
            crate::Vector::new(0.0, 0.0),
            crate::Vector::new(4.0, 0.0),
            crate::Vector::new(4.0, 4.0),
            crate::Vector::new(2.0, 0.0),
            crate::Vector::new(0.0, 4.0),
        ];
        assert!(!super::gpu_stroke_outline_is_simple(
            &touching,
            &mut scratch.stroke_intersection_bounds
        ));

        let simple = [
            crate::Vector::new(0.0, 0.0),
            crate::Vector::new(4.0, 0.0),
            crate::Vector::new(4.0, 4.0),
            crate::Vector::new(0.0, 4.0),
        ];
        assert!(super::gpu_stroke_outline_is_simple(
            &simple,
            &mut scratch.stroke_intersection_bounds
        ));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translucent_polyline_falls_back_for_ill_conditioned_shallow_turns() {
        let almost_straight = [
            crate::Vector::new(8.0, 24.0),
            crate::Vector::new(28.0, 24.0),
            crate::Vector::new(48.0, 24.002),
        ];
        let mut scratch = crate::gpu_tessellation::TessellationScratch::default();
        let shallow = super::gpu_with_native_translucent_polyline_mesh(
            &almost_straight,
            2.0,
            StrokeStyle::new(4.0).with_join(crate::StrokeJoin::Miter),
            &mut scratch,
            |mesh| mesh.to_vec(),
        );
        assert!(
            shallow.is_none(),
            "ill-conditioned shallow turns must retain CPU coverage"
        );

        let straight = [
            crate::Vector::new(8.0, 24.0),
            crate::Vector::new(28.0, 24.0),
            crate::Vector::new(48.0, 24.0),
        ];
        let mesh = super::gpu_with_native_translucent_polyline_mesh(
            &straight,
            2.0,
            StrokeStyle::new(4.0).with_join(crate::StrokeJoin::Miter),
            &mut scratch,
            |mesh| mesh.to_vec(),
        )
        .expect("exactly collinear subdivisions remain eligible for native rendering");
        assert!(!mesh.is_empty());
        assert!(mesh.iter().flatten().all(|point| {
            point.x.is_finite()
                && point.y.is_finite()
                && (8.0..=48.0).contains(&point.x)
                && (22.0..=26.0).contains(&point.y)
        }));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translucent_polyline_sharp_joins_respect_miter_limits() {
        let points = [
            crate::Vector::new(8.0, 24.0),
            crate::Vector::new(28.0, 24.0),
            crate::Vector::new(45.0, 27.0),
        ];
        let mut scratch = crate::gpu_tessellation::TessellationScratch::default();
        for join in [
            crate::StrokeJoin::Bevel,
            crate::StrokeJoin::Miter,
            crate::StrokeJoin::Round,
        ] {
            let mesh = super::gpu_with_native_translucent_polyline_mesh(
                &points,
                2.0,
                StrokeStyle::new(4.0).with_join(join).with_miter_limit(2.0),
                &mut scratch,
                |mesh| mesh.to_vec(),
            )
            .unwrap_or_else(|| panic!("bounded acute join should be tessellatable: {join:?}"));
            assert!(!mesh.is_empty());
            assert!(mesh.iter().flatten().all(|point| {
                point.x.is_finite()
                    && point.y.is_finite()
                    && point.x >= 0.0
                    && point.x <= 64.0
                    && point.y >= 0.0
                    && point.y <= 48.0
            }));
        }
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translucent_polyline_preflight_rolls_back_prior_subpaths_on_fallback() {
        let geometry = crate::path::FlattenedPath {
            subpaths: vec![
                crate::path::FlattenedSubpath {
                    points: vec![
                        crate::Vector::new(4.0, 4.0),
                        crate::Vector::new(20.0, 4.0),
                        crate::Vector::new(20.0, 20.0),
                    ],
                    closed: false,
                },
                crate::path::FlattenedSubpath {
                    points: vec![
                        crate::Vector::new(4.0, 24.0),
                        crate::Vector::new(f32::NAN, 24.0),
                        crate::Vector::new(20.0, 24.0),
                    ],
                    closed: false,
                },
            ],
        };
        let sentinel = crate::gpu::GpuTriangle::new(
            [
                crate::Vector::new(1.0, 1.0),
                crate::Vector::new(2.0, 1.0),
                crate::Vector::new(1.0, 2.0),
            ],
            crate::gpu::GpuColor::from(Color::WHITE),
        );
        let mut triangles = vec![sentinel];
        let mut scratch = crate::gpu_tessellation::TessellationScratch::default();

        let handled = super::gpu_append_native_stroke_with_scratch(
            &geometry,
            StrokeStyle::new(4.0).with_join(crate::StrokeJoin::Round),
            Color::rgba(190, 80, 40, 160),
            false,
            Rect::new(0, 0, 32, 32),
            32,
            32,
            &mut triangles,
            &mut scratch,
        )
        .unwrap();

        assert!(
            !handled,
            "the invalid second subpath must request CPU fallback"
        );
        assert_eq!(
            triangles.len(),
            1,
            "provisional triangles from the first subpath must be rolled back"
        );
        assert_eq!(triangles[0].points, sentinel.points);
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translucent_polyline_is_tessellated_once_per_native_stroke() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(8.0, 8.0))
            .line_to(crate::Vector::new(28.0, 8.0))
            .line_to(crate::Vector::new(28.0, 28.0));
        let geometry = path.flatten(0.25).unwrap();
        let mut scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut triangles = Vec::new();

        let handled = super::gpu_append_native_stroke_with_scratch(
            &geometry,
            StrokeStyle::new(4.0)
                .with_cap(super::StrokeCap::Butt)
                .with_join(crate::StrokeJoin::Round),
            Color::rgba(190, 80, 40, 160),
            false,
            Rect::new(0, 0, 48, 48),
            48,
            48,
            &mut triangles,
            &mut scratch,
        )
        .unwrap();

        assert!(handled);
        assert!(!triangles.is_empty());
        assert_eq!(scratch.tessellation_calls, 1);
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translucent_stroke_tessellation_reuses_workspace_allocations() {
        let points = [
            crate::Vector::new(2.0, 2.0),
            crate::Vector::new(10.0, 2.0),
            crate::Vector::new(10.0, 10.0),
            crate::Vector::new(14.0, 10.0),
        ];
        let style = StrokeStyle::new(3.0)
            .with_cap(super::StrokeCap::Round)
            .with_join(crate::StrokeJoin::Round);
        let mut scratch = crate::gpu_tessellation::TessellationScratch::default();

        let first = super::gpu_with_native_translucent_polyline_mesh(
            &points,
            1.5,
            style,
            &mut scratch,
            |mesh| mesh.len(),
        )
        .expect("tessellate translucent stroke");
        assert!(first > 0);
        let retained_bytes = scratch.allocated_bytes();
        let retained_capacities = (
            scratch.stroke_directions.capacity(),
            scratch.stroke_left.capacity(),
            scratch.stroke_right.capacity(),
            scratch.stroke_outline.capacity(),
            scratch.stroke_intersection_bounds.capacity(),
            scratch.stroke_geometry.subpaths.capacity(),
        );

        let second = super::gpu_with_native_translucent_polyline_mesh(
            &points,
            1.5,
            style,
            &mut scratch,
            |mesh| mesh.len(),
        )
        .expect("reuse translucent stroke workspace");
        assert_eq!(second, first);
        assert_eq!(scratch.allocated_bytes(), retained_bytes);
        assert_eq!(
            (
                scratch.stroke_directions.capacity(),
                scratch.stroke_left.capacity(),
                scratch.stroke_right.capacity(),
                scratch.stroke_outline.capacity(),
                scratch.stroke_intersection_bounds.capacity(),
                scratch.stroke_geometry.subpaths.capacity(),
            ),
            retained_capacities
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_uses_native_round_caps_on_bent_polylines() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 4.0))
            .line_to(crate::Vector::new(8.0, 4.0))
            .line_to(crate::Vector::new(8.0, 9.0));
        let geometry = path.flatten(0.25).unwrap();
        let mut triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(2.0).with_cap(super::StrokeCap::Round),
            Color::WHITE,
            false,
            Rect::new(0, 0, 16, 12),
            16,
            12,
            &mut triangles,
        )
        .unwrap();

        assert!(handled);
        assert_eq!(
            triangles.len(),
            2 * 2 + 2 * super::gpu_round_cap_segments(1.0) + 2,
        );
        assert!(triangles
            .iter()
            .flat_map(|triangle| triangle.points)
            .all(|point| point.x.is_finite() && point.y.is_finite()));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_coalesces_collinear_multi_segment_strokes() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 4.0))
            .line_to(crate::Vector::new(6.0, 4.0))
            .line_to(crate::Vector::new(6.0, 4.0))
            .line_to(crate::Vector::new(10.0, 4.0));
        let geometry = path.flatten(0.25).unwrap();
        let mut triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(2.0),
            Color::WHITE,
            false,
            Rect::new(0, 0, 16, 12),
            16,
            12,
            &mut triangles,
        )
        .unwrap();

        assert!(handled);
        assert_eq!(triangles.len(), 2);
        assert_eq!(
            triangles[0].points,
            [
                crate::Vector::new(2.0, 5.0),
                crate::Vector::new(2.0, 3.0),
                crate::Vector::new(10.0, 5.0),
            ]
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_skips_degenerate_butt_stroke_subpaths() {
        let geometry = crate::path::FlattenedPath {
            subpaths: vec![
                crate::path::FlattenedSubpath {
                    points: vec![crate::Vector::new(3.0, 3.0)],
                    closed: false,
                },
                crate::path::FlattenedSubpath {
                    points: vec![crate::Vector::new(5.0, 5.0), crate::Vector::new(5.0, 5.0)],
                    closed: false,
                },
                crate::path::FlattenedSubpath {
                    points: vec![crate::Vector::new(2.0, 4.0), crate::Vector::new(8.0, 4.0)],
                    closed: false,
                },
            ],
        };
        let mut triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(2.0),
            Color::WHITE,
            false,
            Rect::new(0, 0, 16, 12),
            16,
            12,
            &mut triangles,
        )
        .unwrap();

        assert!(handled);
        assert_eq!(triangles.len(), 2);
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_handles_only_degenerate_butt_stroke_subpaths_without_draws() {
        let geometry = crate::path::FlattenedPath {
            subpaths: vec![
                crate::path::FlattenedSubpath {
                    points: Vec::new(),
                    closed: false,
                },
                crate::path::FlattenedSubpath {
                    points: vec![crate::Vector::new(5.0, 5.0), crate::Vector::new(5.0, 5.0)],
                    closed: false,
                },
            ],
        };
        let mut triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(2.0),
            Color::WHITE,
            false,
            Rect::new(0, 0, 16, 12),
            16,
            12,
            &mut triangles,
        )
        .unwrap();

        assert!(handled);
        assert!(triangles.is_empty());
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_uses_native_mesh_for_non_collinear_strokes() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 4.0))
            .line_to(crate::Vector::new(8.0, 4.0))
            .line_to(crate::Vector::new(8.0, 9.0));
        let geometry = path.flatten(0.25).unwrap();
        let mut triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(2.0),
            Color::WHITE,
            false,
            Rect::new(0, 0, 16, 12),
            16,
            12,
            &mut triangles,
        )
        .unwrap();

        assert!(handled);
        assert_eq!(triangles.len(), 6);
        assert!(triangles
            .iter()
            .flat_map(|triangle| triangle.points)
            .all(|point| { point.x.is_finite() && point.y.is_finite() }));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_clips_simple_strokes_on_native_triangle_path() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 4.0))
            .line_to(crate::Vector::new(10.0, 4.0));
        let geometry = path.flatten(0.25).unwrap();
        let clip = Rect::new(4, 3, 4, 3);
        let mut triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(2.0).with_cap(super::StrokeCap::Butt),
            Color::WHITE,
            false,
            clip,
            16,
            12,
            &mut triangles,
        )
        .unwrap();

        assert!(handled);
        assert!(!triangles.is_empty());
        assert!(triangles
            .iter()
            .flat_map(|triangle| triangle.points)
            .all(|point| {
                point.x >= clip.x as f32
                    && point.x <= (clip.x + clip.width) as f32
                    && point.y >= clip.y as f32
                    && point.y <= (clip.y + clip.height) as f32
            }));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_uses_native_mesh_for_single_bend_strokes() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 4.0))
            .line_to(crate::Vector::new(8.0, 4.0))
            .line_to(crate::Vector::new(8.0, 9.0));
        let geometry = path.flatten(0.25).unwrap();
        let mut triangles = Vec::new();
        let handled = super::gpu_append_native_stroke(
            &geometry,
            StrokeStyle::new(2.0).with_cap(super::StrokeCap::Butt),
            Color::WHITE,
            false,
            Rect::new(0, 0, 16, 12),
            16,
            12,
            &mut triangles,
        )
        .unwrap();
        assert!(handled);
        assert_eq!(triangles.len(), 6);
        assert!(triangles
            .iter()
            .flat_map(|triangle| triangle.points)
            .all(|point| { point.x.is_finite() && point.y.is_finite() }));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_rejects_commands_not_yet_supported() {
        let mut list = DisplayList::new();
        list.line(Point::new(1, 1), Point::new(5, 5), Color::RED);

        assert_eq!(
            list.gpu_rect_instances(8, 8),
            Err(crate::gpu::GpuRenderError::UnsupportedDisplayListCommand)
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_supports_axis_aligned_vector_rectangle_fills() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 3.0))
            .line_to(crate::Vector::new(7.0, 3.0))
            .line_to(crate::Vector::new(7.0, 8.0))
            .line_to(crate::Vector::new(2.0, 8.0))
            .close();
        let mut list = DisplayList::new();
        list.fill_path(
            path,
            Transform2D::IDENTITY,
            Color::rgba(20, 40, 60, 128),
            0.25,
        )
        .unwrap();

        let (_, rectangles) = list.gpu_rect_instances(10, 10).unwrap();
        assert_eq!(rectangles.len(), 1);
        assert_eq!(
            rectangles[0].rect,
            crate::gpu::GpuRect::new(2.0, 3.0, 5.0, 5.0)
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_preserves_antialiased_path_coverage() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(1.25, 1.25))
            .line_to(crate::Vector::new(6.25, 1.25))
            .line_to(crate::Vector::new(6.25, 6.25))
            .line_to(crate::Vector::new(1.25, 6.25))
            .close();
        let mut list = DisplayList::new();
        list.fill_path_aa(
            path,
            Transform2D::IDENTITY,
            Color::rgba(40, 120, 220, 200),
            0.2,
        )
        .unwrap();

        let (_, rectangles) = list.gpu_rect_instances(8, 8).unwrap();
        assert!(!rectangles.is_empty());
        assert!(rectangles
            .iter()
            .any(|rectangle| rectangle.color.alpha > 0.0 && rectangle.color.alpha < 1.0));
        assert!(rectangles
            .iter()
            .any(|rectangle| rectangle.color.alpha == 200.0 / 255.0));
        assert!(rectangles
            .iter()
            .any(|rectangle| rectangle.rect.height > 1.0));
        assert!(rectangles
            .iter()
            .all(|rectangle| rectangle.color.red == 40.0 / 255.0
                && rectangle.color.green == 120.0 / 255.0
                && rectangle.color.blue == 220.0 / 255.0));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_rectangle_translation_reuses_batch_and_antialias_workspace_between_frames() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(1.25, 1.25))
            .line_to(crate::Vector::new(9.25, 1.25))
            .line_to(crate::Vector::new(9.25, 8.25))
            .line_to(crate::Vector::new(1.25, 8.25))
            .close();

        let mut list = DisplayList::new();
        list.fill_rect(Rect::new(0, 0, 2, 2), Color::RED);
        list.fill_path_aa(
            path,
            Transform2D::IDENTITY,
            Color::rgba(40, 120, 220, 200),
            0.2,
        )
        .unwrap();

        let mut concave_path = Path::new();
        concave_path
            .move_to(crate::Vector::new(1.0, 1.0))
            .line_to(crate::Vector::new(8.0, 1.0))
            .line_to(crate::Vector::new(8.0, 4.0))
            .line_to(crate::Vector::new(4.0, 4.0))
            .line_to(crate::Vector::new(4.0, 8.0))
            .line_to(crate::Vector::new(1.0, 8.0))
            .close();
        list.fill_path(concave_path, Transform2D::IDENTITY, Color::GREEN, 0.2)
            .unwrap();

        let mut rectangles = Vec::new();
        let mut scratch = super::GpuAntialiasScratch::default();
        let first_clear = list
            .gpu_rect_instances_into(12, 12, &mut rectangles, &mut scratch)
            .unwrap();
        assert!(rectangles.len() > 1);

        let first_frame = rectangles.clone();
        let rectangle_capacity = rectangles.capacity();
        let coverage_capacity = scratch.coverage.as_ref().unwrap().pixel_capacity();
        let transformed_geometry_capacity = scratch.transformed_geometry.allocated_bytes();
        let active_capacity = scratch.active_runs.capacity();
        let next_capacity = scratch.next_runs.capacity();
        // The clipped antialias region is nine pixels wide, so both
        // alternating scanline workspaces can hold its worst-case five runs.
        assert!(active_capacity >= 5);
        assert!(next_capacity >= 5);
        let edge_capacity = scratch.scanline_edges.capacity();
        let intersection_capacity = scratch.scanline_intersections.capacity();
        let span_capacity = scratch.scanline_spans.capacity();
        let active_span_capacity = scratch.active_spans.capacity();
        let next_span_capacity = scratch.next_spans.capacity();
        assert!(edge_capacity > 0);
        assert!(intersection_capacity > 0);
        assert!(span_capacity > 0);
        assert!(active_span_capacity > 0);
        assert!(next_span_capacity > 0);

        let second_clear = list
            .gpu_rect_instances_into(12, 12, &mut rectangles, &mut scratch)
            .unwrap();

        assert_eq!(second_clear, first_clear);
        assert_eq!(rectangles, first_frame);
        assert_eq!(rectangles.capacity(), rectangle_capacity);
        assert_eq!(
            scratch.coverage.as_ref().unwrap().pixel_capacity(),
            coverage_capacity
        );
        assert_eq!(
            scratch.transformed_geometry.allocated_bytes(),
            transformed_geometry_capacity
        );
        assert_eq!(scratch.active_runs.capacity(), active_capacity);
        assert_eq!(scratch.next_runs.capacity(), next_capacity);
        assert_eq!(scratch.scanline_edges.capacity(), edge_capacity);
        assert_eq!(
            scratch.scanline_intersections.capacity(),
            intersection_capacity
        );
        assert_eq!(scratch.scanline_spans.capacity(), span_capacity);
        assert_eq!(scratch.active_spans.capacity(), active_span_capacity);
        assert_eq!(scratch.next_spans.capacity(), next_span_capacity);
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_triangle_translation_reuses_antialias_workspace_between_frames() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(1.25, 1.25))
            .line_to(crate::Vector::new(9.25, 1.25))
            .line_to(crate::Vector::new(9.25, 8.25))
            .line_to(crate::Vector::new(1.25, 8.25))
            .close();
        let mut list = DisplayList::new();
        list.fill_path_aa(
            path,
            Transform2D::IDENTITY,
            Color::rgba(40, 120, 220, 200),
            0.2,
        )
        .unwrap();

        let mut triangles = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();

        list.gpu_triangles_into_with_scratch(
            12,
            12,
            &mut triangles,
            &mut tessellation_scratch,
            &mut antialias_scratch,
        )
        .unwrap();
        assert!(!triangles.is_empty());

        let coverage_capacity = antialias_scratch
            .coverage
            .as_ref()
            .unwrap()
            .pixel_capacity();
        let rectangle_capacity = antialias_scratch.coverage_rectangles.capacity();
        let active_capacity = antialias_scratch.active_runs.capacity();
        let next_capacity = antialias_scratch.next_runs.capacity();
        let first_frame = triangles.clone();

        list.gpu_triangles_into_with_scratch(
            12,
            12,
            &mut triangles,
            &mut tessellation_scratch,
            &mut antialias_scratch,
        )
        .unwrap();

        assert_eq!(triangles, first_frame);
        assert_eq!(
            antialias_scratch
                .coverage
                .as_ref()
                .unwrap()
                .pixel_capacity(),
            coverage_capacity
        );
        assert_eq!(
            antialias_scratch.coverage_rectangles.capacity(),
            rectangle_capacity
        );
        assert_eq!(antialias_scratch.active_runs.capacity(), active_capacity);
        assert_eq!(antialias_scratch.next_runs.capacity(), next_capacity);
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_supports_non_zero_antialiased_holes() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(0.25, 0.25))
            .line_to(crate::Vector::new(7.75, 0.25))
            .line_to(crate::Vector::new(7.75, 7.75))
            .line_to(crate::Vector::new(0.25, 7.75))
            .close();
        // Reverse winding creates a hole under the non-zero fill rule.
        path.move_to(crate::Vector::new(2.0, 2.0))
            .line_to(crate::Vector::new(2.0, 6.0))
            .line_to(crate::Vector::new(6.0, 6.0))
            .line_to(crate::Vector::new(6.0, 2.0))
            .close();

        let mut list = DisplayList::new();
        list.fill_path_non_zero_aa(
            path,
            Transform2D::IDENTITY,
            Color::rgba(30, 180, 90, 220),
            0.2,
        )
        .unwrap();

        let (_, rectangles) = list.gpu_rect_instances(8, 8).unwrap();
        assert!(!rectangles.is_empty());
        assert!(rectangles
            .iter()
            .any(|rectangle| rectangle.color.alpha > 0.0 && rectangle.color.alpha < 1.0));
        assert!(!rectangles.iter().any(|rectangle| {
            rectangle.rect.x <= 3.0
                && rectangle.rect.x + rectangle.rect.width > 3.0
                && rectangle.rect.y <= 3.0
                && rectangle.rect.y + rectangle.rect.height > 3.0
        }));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_clips_antialiased_paths_to_offset_bounds() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(0.25, 0.25))
            .line_to(crate::Vector::new(7.75, 0.25))
            .line_to(crate::Vector::new(7.75, 7.75))
            .line_to(crate::Vector::new(0.25, 7.75))
            .close();

        let mut list = DisplayList::new();
        list.push_clip(Rect::new(2, 3, 3, 2));
        list.fill_path_aa(
            path,
            Transform2D::IDENTITY,
            Color::rgba(180, 70, 20, 255),
            0.2,
        )
        .unwrap();

        let (_, rectangles) = list.gpu_rect_instances(8, 8).unwrap();
        assert!(!rectangles.is_empty());
        assert!(rectangles.iter().all(|rectangle| {
            rectangle.rect.x >= 2.0
                && rectangle.rect.y >= 3.0
                && rectangle.rect.x + rectangle.rect.width <= 5.0
                && rectangle.rect.y + rectangle.rect.height <= 5.0
        }));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_scan_converts_concave_vector_paths() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(1.0, 1.0))
            .line_to(crate::Vector::new(6.0, 1.0))
            .line_to(crate::Vector::new(6.0, 3.0))
            .line_to(crate::Vector::new(3.0, 3.0))
            .line_to(crate::Vector::new(3.0, 6.0))
            .line_to(crate::Vector::new(1.0, 6.0))
            .close();
        let mut list = DisplayList::new();
        list.fill_path(path, Transform2D::IDENTITY, Color::RED, 0.25)
            .unwrap();

        let (_, rectangles) = list.gpu_rect_instances(8, 8).unwrap();
        assert_eq!(rectangles.len(), 2);
        assert_eq!(
            rectangles[0].rect,
            crate::gpu::GpuRect::new(1.0, 1.0, 5.0, 2.0)
        );
        assert_eq!(
            rectangles[1].rect,
            crate::gpu::GpuRect::new(1.0, 3.0, 2.0, 3.0)
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_preserves_even_odd_holes_in_multiple_contours() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(1.0, 1.0))
            .line_to(crate::Vector::new(7.0, 1.0))
            .line_to(crate::Vector::new(7.0, 7.0))
            .line_to(crate::Vector::new(1.0, 7.0))
            .close()
            .move_to(crate::Vector::new(3.0, 3.0))
            .line_to(crate::Vector::new(5.0, 3.0))
            .line_to(crate::Vector::new(5.0, 5.0))
            .line_to(crate::Vector::new(3.0, 5.0))
            .close();
        let mut list = DisplayList::new();
        list.fill_path(path, Transform2D::IDENTITY, Color::BLUE, 0.25)
            .unwrap();

        let (_, rectangles) = list.gpu_rect_instances(8, 8).unwrap();
        assert_eq!(rectangles.len(), 4);
        let expected = [
            crate::gpu::GpuRect::new(1.0, 1.0, 6.0, 2.0),
            crate::gpu::GpuRect::new(1.0, 3.0, 2.0, 2.0),
            crate::gpu::GpuRect::new(5.0, 3.0, 2.0, 2.0),
            crate::gpu::GpuRect::new(1.0, 5.0, 6.0, 2.0),
        ];
        for (actual, expected) in rectangles.iter().zip(expected) {
            assert_eq!(actual.rect, expected);
        }
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_scan_converts_self_intersecting_even_odd_paths() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(1.0, 1.0))
            .line_to(crate::Vector::new(7.0, 7.0))
            .line_to(crate::Vector::new(1.0, 7.0))
            .line_to(crate::Vector::new(7.0, 1.0))
            .close();
        let mut list = DisplayList::new();
        list.fill_path(path, Transform2D::IDENTITY, Color::GREEN, 0.25)
            .unwrap();

        let (_, rectangles) = list.gpu_rect_instances(8, 8).unwrap();
        assert_eq!(rectangles.len(), 5);
        let expected = [
            crate::gpu::GpuRect::new(1.0, 1.0, 5.0, 1.0),
            crate::gpu::GpuRect::new(2.0, 2.0, 3.0, 1.0),
            crate::gpu::GpuRect::new(3.0, 3.0, 1.0, 2.0),
            crate::gpu::GpuRect::new(2.0, 5.0, 3.0, 1.0),
            crate::gpu::GpuRect::new(1.0, 6.0, 5.0, 1.0),
        ];
        for (actual, expected) in rectangles.iter().zip(expected) {
            assert_eq!(actual.rect, expected);
        }
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_respects_non_zero_winding_for_nested_contours() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(1.0, 1.0))
            .line_to(crate::Vector::new(7.0, 1.0))
            .line_to(crate::Vector::new(7.0, 7.0))
            .line_to(crate::Vector::new(1.0, 7.0))
            .close()
            .move_to(crate::Vector::new(3.0, 3.0))
            .line_to(crate::Vector::new(5.0, 3.0))
            .line_to(crate::Vector::new(5.0, 5.0))
            .line_to(crate::Vector::new(3.0, 5.0))
            .close();
        let mut list = DisplayList::new();
        list.fill_path_non_zero(path, Transform2D::IDENTITY, Color::GREEN, 0.25)
            .unwrap();

        let (_, rectangles) = list.gpu_rect_instances(8, 8).unwrap();
        assert_eq!(rectangles.len(), 1);
        assert_eq!(
            rectangles[0].rect,
            crate::gpu::GpuRect::new(1.0, 1.0, 6.0, 6.0)
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_supports_identity_rectangles_and_clipped_axis_lines() {
        let mut list = DisplayList::new();
        list.fill_rect(Rect::new(1, 2, 4, 3), Color::RED);
        list.line(Point::new(-3, 5), Point::new(4, 5), Color::BLUE);
        list.push_clip(Rect::new(2, 0, 3, 8));
        list.line(Point::new(3, 1), Point::new(3, 6), Color::GREEN);

        let (_, rectangles) = list.gpu_rect_instances(8, 8).unwrap();
        assert_eq!(rectangles.len(), 3);
        assert_eq!(
            rectangles[0].rect,
            crate::gpu::GpuRect::new(1.0, 2.0, 4.0, 3.0)
        );
        assert_eq!(
            rectangles[1].rect,
            crate::gpu::GpuRect::new(0.0, 5.0, 5.0, 1.0)
        );
        assert_eq!(
            rectangles[2].rect,
            crate::gpu::GpuRect::new(3.0, 1.0, 1.0, 6.0)
        );
    }

    /// Manual profiling harness: translation cost of 250 antialiased cubic
    /// strokes (the Auto probe's stroke scene). Run with
    /// `cargo test --release -p ghostengine --lib profile_gpu_stroke_translation -- --ignored --nocapture`.
    #[cfg(feature = "gpu-wgpu")]
    #[test]
    #[ignore = "manual profiling harness"]
    fn profile_gpu_stroke_translation() {
        let mut state = 0x85EB_CA6Bu32;
        let mut unit = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((state >> 8) & 0xFFFF) as f32 / 65_535.0
        };
        let mut list = DisplayList::new();
        list.clear_color(Color::rgb(18, 22, 30));
        for _ in 0..250 {
            let x = 10.0 + unit() * 560.0;
            let y = 10.0 + unit() * 300.0;
            let mut path = Path::new();
            path.move_to(crate::Vector::new(x, y));
            path.cubic_to(
                crate::Vector::new(x + 20.0, y - 20.0 * unit()),
                crate::Vector::new(x + 40.0, y + 30.0 * unit()),
                crate::Vector::new(x + 60.0, y + 10.0),
            );
            let color = Color::rgb(
                (90.0 + unit() * 150.0) as u8,
                (90.0 + unit() * 150.0) as u8,
                220,
            );
            list.stroke_path_aa(
                path,
                Transform2D::IDENTITY,
                StrokeStyle::new(2.5),
                color,
                0.25,
            )
            .unwrap();
        }
        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        let mut text_scratch = super::TextureDrawScratch::default();
        let mut stroke_scratch = super::StrokeScratch::default();
        let iterations: u32 = std::env::var("PROFILE_ITERATIONS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(300);
        let started = std::time::Instant::now();
        for _ in 0..iterations {
            list.gpu_mixed_batches_into(
                640,
                360,
                true,
                &mut rectangles,
                &mut triangles,
                &mut textures,
                &mut gradients,
                &mut batches,
                &mut tessellation_scratch,
                &mut antialias_scratch,
                &mut None,
                &mut None,
                &mut None,
                &mut text_scratch,
                &mut stroke_scratch,
            )
            .unwrap();
        }
        let per_frame = started.elapsed() / iterations;
        println!(
            "translate: {per_frame:?}/frame | rects {} triangles {} batches {}",
            rectangles.len(),
            triangles.len(),
            batches.len()
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_uses_composited_texture_for_path_clips() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(1.0, 1.0))
            .line_to(crate::Vector::new(7.0, 1.0))
            .line_to(crate::Vector::new(1.0, 7.0))
            .close();

        let mut list = DisplayList::new();
        list.fill_rect(Rect::new(0, 0, 8, 8), Color::BLUE);
        list.push_clip_path(path, Transform2D::IDENTITY, 0.1, ClipFillRule::EvenOdd)
            .unwrap();
        list.fill_rect(Rect::new(0, 0, 8, 8), Color::RED);
        assert!(list.pop_clip_path());

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        let clear = list
            .gpu_mixed_batches_into(
                8,
                8,
                false,
                &mut rectangles,
                &mut triangles,
                &mut textures,
                &mut gradients,
                &mut batches,
                &mut tessellation_scratch,
                &mut antialias_scratch,
                &mut None,
                &mut None,
                &mut None,
                &mut super::TextureDrawScratch::default(),
                &mut super::StrokeScratch::default(),
            )
            .unwrap();

        assert_eq!(clear, crate::gpu::GpuColor::from(Color::TRANSPARENT));
        assert!(rectangles.is_empty());
        assert!(triangles.is_empty());
        assert!(gradients.is_empty());
        assert_eq!(textures.len(), 1);
        assert_eq!(batches.len(), 1);
        assert!(matches!(
            batches[0],
            crate::gpu::GpuDisplayListBatch::Textures {
                start: 0,
                count: 1,
                ..
            }
        ));
        let pixels = textures[0].texture.pixels();
        assert_eq!(pixels[2 * 8 + 2], Color::RED);
        assert_eq!(pixels[7 * 8 + 7], Color::BLUE);
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_path_clip_fallback_matches_cpu_for_nested_transforms_and_alpha() {
        let mut outer = Path::new();
        outer
            .move_to(crate::Vector::new(1.0, 1.0))
            .line_to(crate::Vector::new(14.0, 1.0))
            .line_to(crate::Vector::new(14.0, 14.0))
            .line_to(crate::Vector::new(1.0, 14.0))
            .close();

        let mut inner = Path::new();
        inner
            .move_to(crate::Vector::new(0.0, 0.0))
            .line_to(crate::Vector::new(9.0, 1.0))
            .line_to(crate::Vector::new(4.0, 10.0))
            .close();

        let mut list = DisplayList::new();
        list.fill_rect(Rect::new(0, 0, 16, 16), Color::rgba(20, 40, 220, 180));
        list.push_clip_path(outer, Transform2D::IDENTITY, 0.1, ClipFillRule::NonZero)
            .unwrap();
        list.push_clip_path(
            inner,
            Transform2D::translation(3.0, 2.0),
            0.1,
            ClipFillRule::EvenOdd,
        )
        .unwrap();
        list.fill_rect(Rect::new(0, 0, 16, 16), Color::rgba(230, 30, 60, 137));
        assert!(list.pop_clip_path());
        assert!(list.pop_clip_path());

        let mut cpu = Framebuffer::new(16, 16, Color::TRANSPARENT).unwrap();
        list.replay(&mut cpu);

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        let clear = list
            .gpu_mixed_batches_into(
                16,
                16,
                false,
                &mut rectangles,
                &mut triangles,
                &mut textures,
                &mut gradients,
                &mut batches,
                &mut tessellation_scratch,
                &mut antialias_scratch,
                &mut None,
                &mut None,
                &mut None,
                &mut super::TextureDrawScratch::default(),
                &mut super::StrokeScratch::default(),
            )
            .unwrap();

        assert_eq!(clear, crate::gpu::GpuColor::from(Color::TRANSPARENT));
        assert!(rectangles.is_empty());
        assert!(triangles.is_empty());
        assert!(gradients.is_empty());
        assert_eq!(textures.len(), 1);
        assert_eq!(batches.len(), 1);
        assert_eq!(textures[0].texture.pixels(), cpu.pixels());
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_mixed_translation_supports_stroke_rect_with_clipping() {
        let mut list = DisplayList::new();
        // Intersect the clip with the top and left half-pixel-centered
        // edges so the fixture exercises visible, clipped outline segments.
        list.push_clip(Rect::new(1, 1, 3, 3));
        list.stroke_rect(Rect::new(1, 1, 5, 5), Color::GREEN);
        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            8,
            8,
            false,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();
        assert!(triangles.is_empty());
        assert!(!rectangles.is_empty());
        assert!(rectangles.iter().all(|instance| {
            instance.rect.x >= 1.0
                && instance.rect.y >= 1.0
                && instance.rect.x < 4.0
                && instance.rect.y < 4.0
                && instance.color.green == 1.0
        }));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_multisampling_tessellates_antialiased_non_zero_paths_on_the_gpu() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(0.25, 0.25))
            .line_to(crate::Vector::new(7.75, 0.25))
            .line_to(crate::Vector::new(7.75, 7.75))
            .line_to(crate::Vector::new(0.25, 7.75))
            .close();
        // Reverse winding preserves the inner hole with the non-zero rule.
        path.move_to(crate::Vector::new(2.0, 2.0))
            .line_to(crate::Vector::new(2.0, 6.0))
            .line_to(crate::Vector::new(6.0, 6.0))
            .line_to(crate::Vector::new(6.0, 2.0))
            .close();

        let mut list = DisplayList::new();
        list.push_clip(Rect::new(1, 1, 6, 6));
        list.fill_path_non_zero_aa(
            path,
            Transform2D::IDENTITY,
            Color::rgba(30, 180, 90, 220),
            0.2,
        )
        .unwrap();

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            8,
            8,
            true,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();

        assert!(rectangles.is_empty());
        assert!(!triangles.is_empty());
        assert!(triangles.iter().all(|triangle| {
            triangle.color.alpha == 220.0 / 255.0
                && triangle.points.iter().all(|point| {
                    point.x >= 1.0 && point.x <= 7.0 && point.y >= 1.0 && point.y <= 7.0
                })
        }));
        assert!(batches.iter().any(|batch| matches!(
            batch,
            crate::gpu::GpuDisplayListBatch::Triangles {
                coverage: crate::gpu::GpuBatchCoverage::GpuMultisample,
                ..
            }
        )));
        assert!(antialias_scratch.coverage.is_none());
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_multisampling_uses_native_mesh_for_antialiased_bent_strokes() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 2.0))
            .line_to(crate::Vector::new(5.0, 2.0))
            .line_to(crate::Vector::new(5.0, 5.0));
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(1, 1, 6, 6));
        list.stroke_path_aa(
            path,
            Transform2D::IDENTITY,
            StrokeStyle::new(2.0).with_join(crate::StrokeJoin::Round),
            Color::MAGENTA,
            0.1,
        )
        .unwrap();

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            8,
            8,
            true,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();

        assert!(rectangles.is_empty());
        assert!(!triangles.is_empty());
        assert!(triangles.iter().all(|triangle| {
            triangle.color.alpha == 1.0
                && triangle.points.iter().all(|point| {
                    point.x >= 1.0 && point.x <= 7.0 && point.y >= 1.0 && point.y <= 7.0
                })
        }));
        assert!(batches.iter().any(|batch| matches!(
            batch,
            crate::gpu::GpuDisplayListBatch::Triangles {
                coverage: crate::gpu::GpuBatchCoverage::GpuMultisample,
                ..
            }
        )));
        assert!(antialias_scratch.coverage.is_none());
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_multisampling_uses_analytic_capsule_for_antialiased_straight_strokes() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(2.0, 4.0))
            .line_to(crate::Vector::new(12.0, 4.0));
        let mut list = DisplayList::new();
        list.stroke_path_aa(
            path,
            Transform2D::IDENTITY,
            StrokeStyle::new(3.0).with_cap(crate::StrokeCap::Round),
            Color::rgba(120, 40, 210, 192),
            0.1,
        )
        .unwrap();

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            20,
            12,
            true,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();

        assert!(rectangles.is_empty());
        assert!(triangles.is_empty());
        assert_eq!(gradients.len(), 1);
        assert_eq!(gradients[0].kind, crate::gpu::GpuGradientKind::Capsule);
        assert!(batches.iter().any(|batch| matches!(
            batch,
            crate::gpu::GpuDisplayListBatch::Gradients {
                coverage: crate::gpu::GpuBatchCoverage::GpuMultisample,
                count: 1,
                ..
            }
        )));
        assert!(antialias_scratch.coverage.is_none());
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_mixed_translation_supports_styled_stroke_paths_with_antialiasing_and_clipping() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(1.0, 1.0))
            .line_to(crate::Vector::new(7.0, 1.0))
            .line_to(crate::Vector::new(7.0, 7.0));
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(3, 2, 3, 4));
        list.stroke_path_aa(
            path,
            Transform2D::IDENTITY,
            StrokeStyle::new(3.0).with_join(crate::StrokeJoin::Round),
            Color::MAGENTA,
            0.1,
        )
        .unwrap();

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            8,
            8,
            false,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();

        assert!(triangles.is_empty());
        assert!(!rectangles.is_empty());
        assert!(rectangles.iter().all(|instance| {
            instance.rect.x >= 3.0
                && instance.rect.y >= 2.0
                && instance.rect.x + instance.rect.width <= 6.0
                && instance.rect.y + instance.rect.height <= 6.0
                && instance.color.red > 0.0
                && instance.color.blue > 0.0
                && instance.color.alpha > 0.0
        }));
        assert!(rectangles.iter().any(|instance| instance.rect.height > 1.0));
        assert_eq!(
            batches,
            [crate::gpu::GpuDisplayListBatch::Rectangles {
                start: 0,
                count: rectangles.len(),
                coverage: crate::gpu::GpuBatchCoverage::CpuCoverage,
            }]
        );
        assert!(antialias_scratch.stroke.allocated_bytes() > 0);
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_gradient_translation_coalesces_identical_samples_across_rows() {
        let mut rectangles = Vec::new();
        let mut scratch = super::GpuAntialiasScratch::default();
        super::gpu_append_gradient_pixels(
            Rect::new(0, 0, 64, 32),
            Transform2D::IDENTITY,
            Rect::new(0, 0, 64, 32),
            64,
            32,
            |_| Some(Color::rgba(24, 48, 96, 255)),
            &mut rectangles,
            &mut scratch,
        )
        .unwrap();

        assert_eq!(rectangles.len(), 1);
        assert_eq!(rectangles[0].rect.height, 32.0);
        assert!(rectangles.iter().all(|rectangle| {
            rectangle.rect.width == 64.0
                && rectangle.rect.height == 32.0
                && rectangle.color == crate::gpu::GpuColor::from(Color::rgba(24, 48, 96, 255))
        }));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_gradient_translation_keeps_different_scanline_colors_separate() {
        let mut rectangles = Vec::new();
        let mut scratch = super::GpuAntialiasScratch::default();
        super::gpu_append_gradient_pixels(
            Rect::new(0, 0, 8, 2),
            Transform2D::IDENTITY,
            Rect::new(0, 0, 8, 2),
            8,
            2,
            |point| {
                Some(if point.y < 1.0 {
                    Color::RED
                } else {
                    Color::BLUE
                })
            },
            &mut rectangles,
            &mut scratch,
        )
        .unwrap();

        assert_eq!(rectangles.len(), 2);
        assert_eq!(rectangles[0].rect.y, 0.0);
        assert_eq!(rectangles[0].rect.height, 1.0);
        assert_eq!(rectangles[0].color, crate::gpu::GpuColor::from(Color::RED));
        assert_eq!(rectangles[1].rect.y, 1.0);
        assert_eq!(rectangles[1].rect.height, 1.0);
        assert_eq!(rectangles[1].color, crate::gpu::GpuColor::from(Color::BLUE));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_gradient_translation_does_not_reserve_for_transparent_samples() {
        let mut rectangles = Vec::new();
        let mut scratch = super::GpuAntialiasScratch::default();
        super::gpu_append_gradient_pixels(
            Rect::new(0, 0, 256, 256),
            Transform2D::IDENTITY,
            Rect::new(0, 0, 256, 256),
            256,
            256,
            |_| None,
            &mut rectangles,
            &mut scratch,
        )
        .unwrap();

        assert!(rectangles.is_empty());
        assert_eq!(rectangles.capacity(), 0);
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_mixed_translation_supports_all_gradient_kinds_and_clips_pixels() {
        let gradient = Gradient::new(vec![
            crate::rasterizer::GradientStop {
                position: 0.0,
                color: Color::RED,
            },
            crate::rasterizer::GradientStop {
                position: 1.0,
                color: Color::BLUE,
            },
        ])
        .unwrap();
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(1, 1, 6, 6));
        list.fill_linear_gradient(
            Rect::new(0, 0, 4, 4),
            crate::Vector::new(0.0, 0.0),
            crate::Vector::new(4.0, 0.0),
            gradient.clone(),
        );
        list.fill_radial_gradient(
            Rect::new(2, 2, 4, 4),
            crate::Vector::new(4.0, 4.0),
            3.0,
            gradient.clone(),
        );
        list.fill_conic_gradient(
            Rect::new(3, 3, 4, 4),
            crate::Vector::new(5.0, 5.0),
            0.0,
            gradient,
        );
        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            8,
            8,
            false,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();
        assert!(triangles.is_empty());
        assert!(
            rectangles.is_empty(),
            "smooth gradients should no longer be expanded into CPU-colored rectangles"
        );
        assert_eq!(gradients.len(), 3);
        assert!(gradients.iter().all(|draw| {
            draw.destination.x >= 1.0
                && draw.destination.y >= 1.0
                && draw.destination.x + draw.destination.width <= 7.0
                && draw.destination.y + draw.destination.height <= 7.0
                && draw.lookup.len()
                    == if draw.kind == crate::gpu::GpuGradientKind::Radial {
                        65_536
                    } else {
                        4096
                    }
        }));
        assert_eq!(
            gradients.iter().map(|draw| draw.kind).collect::<Vec<_>>(),
            [
                crate::gpu::GpuGradientKind::Linear,
                crate::gpu::GpuGradientKind::Radial,
                crate::gpu::GpuGradientKind::Conic,
            ]
        );
        assert_eq!(
            batches,
            [crate::gpu::GpuDisplayListBatch::Gradients {
                start: 0,
                count: gradients.len(),
                coverage: crate::gpu::GpuBatchCoverage::HardEdge,
            }]
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_gradient_with_hard_stops_keeps_exact_cpu_fallback() {
        let gradient = Gradient::new(vec![
            crate::rasterizer::GradientStop {
                position: 0.0,
                color: Color::RED,
            },
            crate::rasterizer::GradientStop {
                position: 0.5,
                color: Color::GREEN,
            },
            crate::rasterizer::GradientStop {
                position: 0.5,
                color: Color::BLUE,
            },
            crate::rasterizer::GradientStop {
                position: 1.0,
                color: Color::WHITE,
            },
        ])
        .unwrap();
        let mut list = DisplayList::new();
        list.fill_linear_gradient(
            Rect::new(1, 1, 6, 4),
            crate::Vector::new(1.0, 1.0),
            crate::Vector::new(7.0, 1.0),
            gradient,
        );

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            8,
            8,
            false,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();

        assert!(
            gradients.is_empty(),
            "hard-stop gradients must not use the approximate LUT shader"
        );
        assert!(
            !rectangles.is_empty(),
            "hard-stop gradients retain the exact raster fallback"
        );
        assert_eq!(
            batches,
            [crate::gpu::GpuDisplayListBatch::Rectangles {
                start: 0,
                count: rectangles.len(),
                coverage: crate::gpu::GpuBatchCoverage::HardEdge,
            }]
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_mixed_translation_supports_clipped_diagonal_and_antialiased_lines() {
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(1, 1, 4, 4));
        list.line(Point::new(0, 0), Point::new(5, 5), Color::BLUE);
        list.line_aa(
            Point::new(1, 4),
            Point::new(4, 2),
            Color::rgba(255, 0, 0, 200),
        );

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            8,
            8,
            false,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();

        assert!(triangles.is_empty());
        assert!(!rectangles.is_empty());
        assert!(rectangles.iter().all(|rect| {
            rect.rect.x >= 1.0
                && rect.rect.y >= 1.0
                && rect.rect.x < 5.0
                && rect.rect.y < 5.0
                && rect.rect.width == 1.0
                && rect.rect.height == 1.0
        }));
        assert!(rectangles
            .iter()
            .any(|rect| { rect.color.blue == 1.0 && rect.color.alpha == 1.0 }));
        assert!(rectangles.iter().any(|rect| {
            rect.color.red == 1.0 && rect.color.alpha > 0.0 && rect.color.alpha < 1.0
        }));
        assert!(batches
            .iter()
            .all(|batch| matches!(batch, crate::gpu::GpuDisplayListBatch::Rectangles { .. })));
        assert!(batches.iter().any(|batch| matches!(
            batch,
            crate::gpu::GpuDisplayListBatch::Rectangles {
                coverage: crate::gpu::GpuBatchCoverage::HardEdge,
                ..
            }
        )));
        assert!(batches.iter().any(|batch| matches!(
            batch,
            crate::gpu::GpuDisplayListBatch::Rectangles {
                coverage: crate::gpu::GpuBatchCoverage::CpuCoverage,
                ..
            }
        )));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_mixed_translation_routes_opaque_diagonal_aa_lines_through_msaa() {
        let mut list = DisplayList::new();
        list.line_aa(Point::new(1, 6), Point::new(6, 1), Color::rgb(230, 80, 40));

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        list.gpu_mixed_batches_into(
            8,
            8,
            true,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut crate::gpu_tessellation::TessellationScratch::default(),
            &mut super::GpuAntialiasScratch::default(),
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();

        assert!(rectangles.is_empty());
        assert_eq!(triangles.len(), 2);
        assert_eq!(
            batches,
            [crate::gpu::GpuDisplayListBatch::Triangles {
                start: 0,
                count: 2,
                coverage: crate::gpu::GpuBatchCoverage::GpuMultisample,
            }]
        );

        let mut translucent = DisplayList::new();
        translucent.line_aa(
            Point::new(1, 6),
            Point::new(6, 1),
            Color::rgba(230, 80, 40, 180),
        );
        rectangles.clear();
        triangles.clear();
        batches.clear();
        translucent
            .gpu_mixed_batches_into(
                8,
                8,
                true,
                &mut rectangles,
                &mut triangles,
                &mut textures,
                &mut gradients,
                &mut batches,
                &mut crate::gpu_tessellation::TessellationScratch::default(),
                &mut super::GpuAntialiasScratch::default(),
                &mut None,
                &mut None,
                &mut None,
                &mut super::TextureDrawScratch::default(),
                &mut super::StrokeScratch::default(),
            )
            .unwrap();
        assert!(triangles.is_empty());
        assert!(!rectangles.is_empty());
        assert!(batches.iter().any(|batch| matches!(
            batch,
            crate::gpu::GpuDisplayListBatch::Rectangles {
                coverage: crate::gpu::GpuBatchCoverage::CpuCoverage,
                ..
            }
        )));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_mixed_translation_preserves_primitive_order_and_coalesces_runs() {
        let mut list = DisplayList::new();
        list.fill_rect(Rect::new(0, 0, 4, 4), Color::RED);
        list.fill_rect(Rect::new(5, 0, 4, 4), Color::GREEN);
        list.fill_triangle(
            Point::new(1, 6),
            Point::new(7, 6),
            Point::new(4, 11),
            Color::BLUE,
        )
        .unwrap();
        list.fill_rect(Rect::new(8, 8, 2, 2), Color::WHITE);

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            16,
            16,
            false,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();

        assert_eq!(rectangles.len(), 3);
        assert_eq!(triangles.len(), 1);
        assert_eq!(
            batches,
            [
                crate::gpu::GpuDisplayListBatch::Rectangles {
                    start: 0,
                    count: 2,
                    coverage: crate::gpu::GpuBatchCoverage::HardEdge,
                },
                crate::gpu::GpuDisplayListBatch::Triangles {
                    start: 0,
                    count: 1,
                    coverage: crate::gpu::GpuBatchCoverage::HardEdge,
                },
                crate::gpu::GpuDisplayListBatch::Rectangles {
                    start: 2,
                    count: 1,
                    coverage: crate::gpu::GpuBatchCoverage::HardEdge,
                },
            ]
        );
        let retained_capacities = (
            rectangles.capacity(),
            triangles.capacity(),
            textures.capacity(),
            gradients.capacity(),
            batches.capacity(),
        );
        assert!(retained_capacities.0 >= rectangles.len());
        assert!(retained_capacities.1 >= triangles.len());
        assert!(retained_capacities.4 >= batches.len());

        // Replaying the same list reuses all pre-sized mixed-stream buffers.
        list.gpu_mixed_batches_into(
            16,
            16,
            false,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();
        assert_eq!(
            (
                rectangles.capacity(),
                triangles.capacity(),
                textures.capacity(),
                gradients.capacity(),
                batches.capacity(),
            ),
            retained_capacities
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_round_cap_tessellation_scales_with_radius_and_is_bounded() {
        let tiny = super::gpu_round_cap_segments(0.25);
        let medium = super::gpu_round_cap_segments(2.0);
        let large = super::gpu_round_cap_segments(32.0);
        let extreme = super::gpu_round_cap_segments(1_000_000.0);

        assert_eq!(tiny, super::GPU_ROUND_CAP_MIN_SEGMENTS);
        assert!(
            medium < 16,
            "small caps should use fewer segments than the former fixed mesh"
        );
        assert!(large > medium);
        assert_eq!(extreme, super::GPU_ROUND_CAP_MAX_SEGMENTS);
        assert_eq!(
            super::gpu_round_cap_segments(f32::NAN),
            super::GPU_ROUND_CAP_MIN_SEGMENTS
        );
        assert_eq!(
            super::gpu_round_cap_segments(0.0),
            super::GPU_ROUND_CAP_MIN_SEGMENTS
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_mixed_translation_discards_batches_before_the_last_clear() {
        let mut list = DisplayList::new();
        list.fill_rect(Rect::new(0, 0, 2, 2), Color::RED);
        list.fill_triangle(
            Point::new(1, 1),
            Point::new(6, 1),
            Point::new(3, 6),
            Color::BLUE,
        )
        .unwrap();
        list.clear_color(Color::BLACK);
        list.fill_rect(Rect::new(7, 7, 2, 2), Color::GREEN);

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        let clear = list
            .gpu_mixed_batches_into(
                16,
                16,
                false,
                &mut rectangles,
                &mut triangles,
                &mut textures,
                &mut gradients,
                &mut batches,
                &mut tessellation_scratch,
                &mut antialias_scratch,
                &mut None,
                &mut None,
                &mut None,
                &mut super::TextureDrawScratch::default(),
                &mut super::StrokeScratch::default(),
            )
            .unwrap();

        assert_eq!(clear, crate::gpu::GpuColor::from(Color::BLACK));
        assert!(triangles.is_empty());
        assert_eq!(rectangles.len(), 1);
        assert_eq!(
            batches,
            [crate::gpu::GpuDisplayListBatch::Rectangles {
                start: 0,
                count: 1,
                coverage: crate::gpu::GpuBatchCoverage::HardEdge,
            }]
        );
    }
    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_applies_axis_aligned_texture_scale_and_translation() {
        use crate::{Texture, TextureFilter};
        use std::sync::Arc;

        let texture = Arc::new(Texture::try_from_pixels(2, 1, &[Color::RED, Color::BLUE]).unwrap());
        let mut list = DisplayList::new();
        assert!(list.push_transform(Transform2D::translation(3.0, 2.0)));
        assert!(list.push_transform(Transform2D::scale(2.0, 3.0)));
        list.draw_shared_texture(texture, Rect::new(1, 1, 2, 1), TextureFilter::Nearest);
        assert!(list.pop_transform());
        assert!(list.pop_transform());

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            32,
            32,
            false,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();

        assert_eq!(textures.len(), 1);
        assert_eq!(textures[0].destination.x, 8.0);
        assert_eq!(textures[0].destination.y, 9.0);
        assert_eq!(textures[0].destination.width, 4.0);
        assert_eq!(textures[0].destination.height, 3.0);
        assert_eq!(textures[0].source, [0.0, 0.0, 2.0, 1.0]);
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_texture_axis_aligned_fast_path_accepts_scales_and_rejects_affine_meshes() {
        let destination = Rect::new(2, 3, 5, 7);
        let scaled = Transform2D::new(2.0, 0.0, 0.0, 3.0, 8.0, 18.0);
        let (rect, flip_x, flip_y) =
            super::gpu_axis_aligned_texture_destination(destination, scaled).unwrap();
        assert_eq!(rect, crate::gpu::GpuRect::new(12.0, 27.0, 10.0, 21.0));
        assert!(!flip_x);
        assert!(!flip_y);

        let reflected = Transform2D::new(-2.0, 0.0, 0.0, -3.0, 10.0, 18.0);
        let (reflected_rect, reflected_x, reflected_y) =
            super::gpu_axis_aligned_texture_destination(destination, reflected).unwrap();
        assert_eq!(
            reflected_rect,
            crate::gpu::GpuRect::new(-4.0, -12.0, 10.0, 21.0)
        );
        assert!(reflected_x);
        assert!(reflected_y);

        let sheared = Transform2D::new(1.0, 0.25, 0.0, 1.0, 0.0, 0.0);
        assert!(super::gpu_axis_aligned_texture_destination(destination, sheared).is_none());
        assert!(super::gpu_axis_aligned_texture_destination(
            destination,
            Transform2D::rotation(0.25),
        )
        .is_none());
        assert!(super::gpu_axis_aligned_texture_destination(
            Rect::new(0, 0, 0, 7),
            Transform2D::IDENTITY,
        )
        .is_none());
        assert!(super::gpu_axis_aligned_texture_destination(
            destination,
            Transform2D::new(f32::NAN, 0.0, 0.0, 1.0, 0.0, 0.0),
        )
        .is_none());
        assert!(super::gpu_axis_aligned_texture_destination(
            destination,
            Transform2D::new(0.0, 0.0, 0.0, 1.0, 0.0, 0.0),
        )
        .is_none());
        assert!(super::gpu_axis_aligned_texture_destination(
            destination,
            Transform2D::new(1.0, 0.0, 0.0, f32::INFINITY, 0.0, 0.0),
        )
        .is_none());

        // Exercise each reflection independently: destination geometry must
        // stay normalized while texture orientation is carried by UV flips.
        let cases = [
            (
                Transform2D::new(-2.0, 0.0, 0.0, 3.0, 10.0, 20.0),
                crate::gpu::GpuRect::new(-4.0, 29.0, 10.0, 21.0),
                true,
                false,
            ),
            (
                Transform2D::new(2.0, 0.0, 0.0, -3.0, 10.0, 20.0),
                crate::gpu::GpuRect::new(14.0, -10.0, 10.0, 21.0),
                false,
                true,
            ),
            (
                Transform2D::new(-2.0, 0.0, 0.0, -3.0, 10.0, 20.0),
                crate::gpu::GpuRect::new(-4.0, -10.0, 10.0, 21.0),
                true,
                true,
            ),
        ];
        for (transform, expected_rect, expected_flip_x, expected_flip_y) in cases {
            let (rect, flip_x, flip_y) =
                super::gpu_axis_aligned_texture_destination(destination, transform).unwrap();
            assert_eq!(rect, expected_rect);
            assert_eq!(flip_x, expected_flip_x);
            assert_eq!(flip_y, expected_flip_y);
        }
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_supports_reflected_axis_aligned_texture_draws() {
        use crate::{Texture, TextureFilter};

        let mut list = DisplayList::new();
        assert!(list.push_transform(Transform2D::scale(-2.0, -3.0)));
        assert!(list.push_transform(Transform2D::translation(10.0, 10.0)));
        list.draw_texture(
            Texture::new(
                2,
                2,
                vec![Color::RED, Color::BLUE, Color::GREEN, Color::WHITE],
            )
            .unwrap(),
            Rect::new(1, 1, 2, 1),
            TextureFilter::Nearest,
        );
        assert!(list.pop_transform());
        assert!(list.pop_transform());

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            32,
            32,
            false,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();

        assert_eq!(textures.len(), 1);
        assert_eq!(textures[0].destination.x, 4.0);
        assert_eq!(textures[0].destination.y, 4.0);
        assert_eq!(textures[0].destination.width, 4.0);
        assert_eq!(textures[0].destination.height, 3.0);
        assert_eq!(textures[0].vertex_count, 6);
        // Vertex positions stay in target-space winding order; reflections
        // are represented by reversing the corresponding texture coordinates.
        assert!(textures[0].vertices[0][0] < textures[0].vertices[1][0]);
        assert!(textures[0].vertices[0][2] > textures[0].vertices[1][2]);
        assert!(textures[0].vertices[0][1] < textures[0].vertices[2][1]);
        assert!(textures[0].vertices[0][3] > textures[0].vertices[2][3]);
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_clips_reflected_texture_uvs_in_source_space() {
        use crate::{Texture, TextureFilter};

        let mut list = DisplayList::new();
        list.push_clip(Rect::new(5, 5, 2, 2));
        assert!(list.push_transform(Transform2D::scale(-2.0, -3.0)));
        assert!(list.push_transform(Transform2D::translation(10.0, 10.0)));
        list.draw_texture(
            Texture::new(2, 1, vec![Color::RED, Color::BLUE]).unwrap(),
            Rect::new(1, 1, 2, 1),
            TextureFilter::Nearest,
        );
        assert!(list.pop_transform());
        assert!(list.pop_transform());

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            32,
            32,
            false,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();

        assert_eq!(textures.len(), 1);
        assert_eq!(textures[0].destination.x, 5.0);
        assert_eq!(textures[0].destination.y, 5.0);
        assert_eq!(textures[0].destination.width, 2.0);
        assert_eq!(textures[0].destination.height, 2.0);
        // The clipped destination covers the middle half horizontally and
        // the lower two-thirds vertically in target space. Because both axes
        // are reflected, source-space cropping starts at the opposite edge.
        assert_eq!(textures[0].source, [0.5, 0.0, 1.0, 2.0 / 3.0]);
        assert_eq!(
            textures[0].sampling_bounds,
            [0.0, 0.0, 2.0, 1.0],
            "clipping must preserve the original source region for bilinear sampling bounds",
        );
        assert!(textures[0].vertex_count >= 6);
        assert_eq!(textures[0].vertex_count as usize % 3, 0);
        assert!(textures[0].vertices[..textures[0].vertex_count as usize]
            .iter()
            .all(|vertex| {
                vertex.iter().all(|value| value.is_finite())
                    && (0.0..=1.0).contains(&vertex[2])
                    && (0.0..=1.0).contains(&vertex[3])
            }));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_text_layer_crop_preserves_glyph_bounds_and_transparent_pixels() {
        let mut layer = Framebuffer::new(5, 4, Color::TRANSPARENT).unwrap();
        layer.set_pixel(2, 1, Color::WHITE);
        layer.set_pixel(3, 1, Color::RED);
        layer.set_pixel(2, 2, Color::BLUE);

        let (left, top, texture) = gpu_crop_text_layer(&layer, None).unwrap().unwrap();
        assert_eq!((left, top), (2, 1));
        assert_eq!((texture.width(), texture.height()), (2, 2));
        assert_eq!(
            texture.pixels(),
            &[Color::WHITE, Color::RED, Color::BLUE, Color::TRANSPARENT]
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_text_layer_crop_skips_empty_glyph_output() {
        let layer = Framebuffer::new(3, 2, Color::TRANSPARENT).unwrap();
        assert!(gpu_crop_text_layer(&layer, None).unwrap().is_none());
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_tessellates_rotated_and_sheared_texture_quads() {
        use crate::{Texture, TextureFilter};

        let mut list = DisplayList::new();
        assert!(list.push_transform(Transform2D::rotation(0.5)));
        list.draw_texture(
            Texture::new(1, 1, vec![Color::WHITE]).unwrap(),
            Rect::new(1, 1, 2, 2),
            TextureFilter::Nearest,
        );
        assert!(list.pop_transform());

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            16,
            16,
            false,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();
        assert_eq!(textures.len(), 1);
        assert!(textures[0].vertex_count >= 6);
        assert_eq!(textures[0].vertex_count as usize % 3, 0);
        assert_ne!(textures[0].vertices[0][0], textures[0].vertices[1][0]);
        assert_ne!(textures[0].vertices[0][1], textures[0].vertices[2][1]);

        let mut sheared = DisplayList::new();
        assert!(sheared.push_transform(Transform2D::new(1.0, 0.25, 0.4, 1.0, 3.0, 2.0)));
        sheared.draw_texture(
            Texture::new(2, 2, vec![Color::RED; 4]).unwrap(),
            Rect::new(1, 1, 3, 2),
            TextureFilter::Bilinear,
        );
        assert!(sheared.pop_transform());
        textures.clear();
        batches.clear();
        sheared
            .gpu_mixed_batches_into(
                16,
                16,
                false,
                &mut rectangles,
                &mut triangles,
                &mut textures,
                &mut gradients,
                &mut batches,
                &mut tessellation_scratch,
                &mut antialias_scratch,
                &mut None,
                &mut None,
                &mut None,
                &mut super::TextureDrawScratch::default(),
                &mut super::StrokeScratch::default(),
            )
            .unwrap();
        assert_eq!(textures.len(), 1);
        assert!(textures[0].vertex_count >= 6);
        assert_eq!(textures[0].vertex_count as usize % 3, 0);
        assert!(textures[0].vertices[..textures[0].vertex_count as usize]
            .iter()
            .flatten()
            .all(|v| v.is_finite()));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_clips_rotated_texture_mesh_and_interpolates_uvs() {
        use crate::{Texture, TextureFilter};

        let mut list = DisplayList::new();
        list.push_clip(Rect::new(10, 10, 3, 3));
        assert!(list.push_transform(Transform2D::rotation(0.5)));
        assert!(list.push_transform(Transform2D::translation(8.0, 8.0)));
        list.draw_texture(
            Texture::new(4, 4, vec![Color::WHITE; 16]).unwrap(),
            Rect::new(1, 1, 6, 4),
            TextureFilter::Bilinear,
        );
        assert!(list.pop_transform());
        assert!(list.pop_transform());

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            20,
            20,
            false,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();

        assert_eq!(textures.len(), 1);
        assert!(textures[0].vertex_count >= 3);
        assert!(textures[0].vertex_count <= 18);
        assert_eq!(textures[0].vertex_count % 3, 0);
        for vertex in &textures[0].vertices[..usize::from(textures[0].vertex_count)] {
            assert!((10.0..=13.0).contains(&vertex[0]));
            assert!((10.0..=13.0).contains(&vertex[1]));
            assert!(vertex[2].is_finite() && (0.0..=1.0).contains(&vertex[2]));
            assert!(vertex[3].is_finite() && (0.0..=1.0).contains(&vertex[3]));
        }
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_translation_keeps_texture_rectangles_and_texture_layers_ordered() {
        use crate::gpu::GpuDisplayListBatch as Batch;
        use crate::{Texture, TextureFilter};
        use std::sync::Arc;

        let texture = Arc::new(Texture::try_from_pixels(2, 1, &[Color::RED, Color::BLUE]).unwrap());
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(1, 0, 1, 1));
        assert!(list
            .try_draw_texture_region(
                Arc::clone(&texture),
                Rect::new(0, 0, 2, 1),
                Rect::new(0, 0, 2, 1),
                TextureFilter::Nearest,
            )
            .unwrap());
        list.pop_clip();
        list.try_fill_rect(Rect::new(2, 0, 1, 1), Color::GREEN)
            .unwrap();
        assert!(list
            .try_draw_texture_region(
                texture,
                Rect::new(0, 0, 2, 1),
                Rect::new(3, 0, 2, 1),
                TextureFilter::Bilinear,
            )
            .unwrap());

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            8,
            2,
            false,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .unwrap();

        assert!(triangles.is_empty());
        assert_eq!(rectangles.len(), 1);
        assert_eq!(textures.len(), 2);
        assert_eq!(
            textures[0].source,
            [1.0, 0.0, 1.0, 1.0],
            "clipping must crop the source instead of stretching it",
        );
        assert_eq!(
            batches,
            [
                Batch::Textures {
                    start: 0,
                    count: 1,
                    coverage: crate::gpu::GpuBatchCoverage::HardEdge,
                },
                Batch::Rectangles {
                    start: 0,
                    count: 1,
                    coverage: crate::gpu::GpuBatchCoverage::HardEdge,
                },
                Batch::Textures {
                    start: 1,
                    count: 1,
                    coverage: crate::gpu::GpuBatchCoverage::HardEdge,
                },
            ],
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_aliased_line_clips_endpoints_before_rasterization() {
        let width = 96;
        let height = 64;
        let clip = Rect::new(8, 6, 80, 52);
        let start = Point::new(2, 10);
        let end = Point::new(88, 52);
        let color = Color::rgb(231, 91, 47);

        let mut list = DisplayList::new();
        list.push_clip(clip);
        list.line(start, end, color);
        assert!(list.pop_clip());

        let mut expected = Framebuffer::new(width, height, Color::TRANSPARENT).unwrap();
        list.replay(&mut expected);

        let mut rectangles = Vec::new();
        super::gpu_append_line_pixels(
            start,
            end,
            color,
            false,
            clip,
            width,
            height,
            &mut rectangles,
        )
        .unwrap();

        let mut actual = Framebuffer::new(width, height, Color::TRANSPARENT).unwrap();
        for rectangle in rectangles {
            assert_eq!(rectangle.rect.width, 1.0);
            assert_eq!(rectangle.rect.height, 1.0);
            let x = rectangle.rect.x as u32;
            let y = rectangle.rect.y as u32;
            actual.pixels_mut()[y as usize * width as usize + x as usize] = color;
        }

        assert_eq!(
            actual.pixels(),
            expected.pixels(),
            "GPU hard-line translation must match CPU endpoint clipping and Bresenham tie-breaking",
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_batch_coalescing_preserves_cpu_coverage_command_boundaries() {
        use crate::gpu::{GpuBatchCoverage as Coverage, GpuDisplayListBatch as Batch};

        fn assert_boundaries(first: Batch, second: Batch, third: Batch, expected: [Batch; 3]) {
            let mut batches = Vec::new();
            for batch in [first, second, third] {
                super::gpu_record_display_list_batch(&mut batches, batch).unwrap();
            }
            assert_eq!(batches, expected);
        }

        assert_boundaries(
            Batch::Rectangles {
                start: 0,
                count: 1,
                coverage: Coverage::HardEdge,
            },
            Batch::Rectangles {
                start: 1,
                count: 1,
                coverage: Coverage::CpuCoverage,
            },
            Batch::Rectangles {
                start: 2,
                count: 2,
                coverage: Coverage::CpuCoverage,
            },
            [
                Batch::Rectangles {
                    start: 0,
                    count: 1,
                    coverage: Coverage::HardEdge,
                },
                Batch::Rectangles {
                    start: 1,
                    count: 1,
                    coverage: Coverage::CpuCoverage,
                },
                Batch::Rectangles {
                    start: 2,
                    count: 2,
                    coverage: Coverage::CpuCoverage,
                },
            ],
        );
        assert_boundaries(
            Batch::Triangles {
                start: 0,
                count: 1,
                coverage: Coverage::HardEdge,
            },
            Batch::Triangles {
                start: 1,
                count: 1,
                coverage: Coverage::CpuCoverage,
            },
            Batch::Triangles {
                start: 2,
                count: 2,
                coverage: Coverage::CpuCoverage,
            },
            [
                Batch::Triangles {
                    start: 0,
                    count: 1,
                    coverage: Coverage::HardEdge,
                },
                Batch::Triangles {
                    start: 1,
                    count: 1,
                    coverage: Coverage::CpuCoverage,
                },
                Batch::Triangles {
                    start: 2,
                    count: 2,
                    coverage: Coverage::CpuCoverage,
                },
            ],
        );
        assert_boundaries(
            Batch::Textures {
                start: 0,
                count: 1,
                coverage: Coverage::HardEdge,
            },
            Batch::Textures {
                start: 1,
                count: 1,
                coverage: Coverage::CpuCoverage,
            },
            Batch::Textures {
                start: 2,
                count: 2,
                coverage: Coverage::CpuCoverage,
            },
            [
                Batch::Textures {
                    start: 0,
                    count: 1,
                    coverage: Coverage::HardEdge,
                },
                Batch::Textures {
                    start: 1,
                    count: 1,
                    coverage: Coverage::CpuCoverage,
                },
                Batch::Textures {
                    start: 2,
                    count: 2,
                    coverage: Coverage::CpuCoverage,
                },
            ],
        );
        assert_boundaries(
            Batch::Gradients {
                start: 0,
                count: 1,
                coverage: Coverage::HardEdge,
            },
            Batch::Gradients {
                start: 1,
                count: 1,
                coverage: Coverage::CpuCoverage,
            },
            Batch::Gradients {
                start: 2,
                count: 2,
                coverage: Coverage::CpuCoverage,
            },
            [
                Batch::Gradients {
                    start: 0,
                    count: 1,
                    coverage: Coverage::HardEdge,
                },
                Batch::Gradients {
                    start: 1,
                    count: 1,
                    coverage: Coverage::CpuCoverage,
                },
                Batch::Gradients {
                    start: 2,
                    count: 2,
                    coverage: Coverage::CpuCoverage,
                },
            ],
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn shaped_text_cpu_fallback_crops_exact_pixels_and_reuses_static_texture() {
        use std::sync::Arc;

        let font = Arc::new(
            super::FontFace::from_bytes(include_bytes!(
                "../tests/fixtures/NotoSansHebrew[wdth,wght].ttf"
            ))
            .unwrap(),
        );
        let target_bounds = Rect::new(0, 0, 96, 64);
        let transformed_font = Arc::clone(&font);
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(6, 4, 54, 28));
        assert!(font.rasterize_glyph_index(1, 0.0).is_none());
        list.draw_text(
            Arc::clone(&font),
            "שָׁלוֹם עוֹלָם",
            Point::new(4, 24),
            18.0,
            Color::rgba(220, 80, 40, 210),
        );
        list.pop_clip();
        list.push_clip(Rect::new(8, 30, 64, 28));
        list.draw_text(
            font,
            "שלום",
            Point::new(8, 54),
            14.0,
            Color::rgba(40, 110, 230, 190),
        );
        list.pop_clip();

        let mut expected = Framebuffer::new(96, 64, Color::TRANSPARENT).unwrap();
        list.replay(&mut expected);

        let mut output = Vec::new();
        let mut retained = None;
        let mut text_layer = None;
        let mut text_layer_dirty_bounds = None;
        let mut texture_scratch = TextureDrawScratch::default();
        let mut stroke_scratch = super::StrokeScratch::default();
        assert!(
            !super::gpu_append_shaped_text_run(
                &list.commands,
                target_bounds,
                target_bounds,
                &mut output,
                &mut retained,
                &mut texture_scratch,
            )
            .unwrap(),
            "combining marks must use the CPU-compatible text path"
        );
        super::gpu_append_cpu_rasterized_text_run(
            &list.commands,
            96,
            64,
            target_bounds,
            target_bounds,
            &mut output,
            &mut text_layer,
            &mut text_layer_dirty_bounds,
            &mut retained,
            &mut texture_scratch,
            &mut stroke_scratch,
        )
        .unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(
            text_layer.as_ref().unwrap().pixels(),
            expected.pixels(),
            "CPU fallback replay must match direct display-list replay before cropping",
        );
        let first_texture = Arc::clone(&output[0].texture);
        let first_layer_bytes = text_layer.as_ref().map_or(0, Framebuffer::allocated_bytes);
        assert!(
            first_layer_bytes > 0,
            "the CPU text fallback must retain its reusable framebuffer",
        );

        let draw = &output[0];
        let crop_x = draw.destination.x.round() as u32;
        let crop_y = draw.destination.y.round() as u32;
        let crop_width = draw.texture.width();
        let crop_height = draw.texture.height();
        assert_eq!(draw.destination.width, crop_width as f32);
        assert_eq!(draw.destination.height, crop_height as f32);
        let mut expected_crop = Vec::with_capacity((crop_width * crop_height) as usize);
        for y in crop_y..crop_y + crop_height {
            let start = y as usize * expected.width() as usize + crop_x as usize;
            expected_crop.extend_from_slice(&expected.pixels()[start..start + crop_width as usize]);
        }
        assert_eq!(
            draw.texture.pixels(),
            expected_crop.as_slice(),
            "cropped text texture must preserve the CPU reference pixels exactly",
        );

        output.clear();
        assert!(
            !super::gpu_append_shaped_text_run(
                &list.commands,
                target_bounds,
                target_bounds,
                &mut output,
                &mut retained,
                &mut texture_scratch,
            )
            .unwrap(),
            "combining marks must use the CPU-compatible text path"
        );
        super::gpu_append_cpu_rasterized_text_run(
            &list.commands,
            96,
            64,
            target_bounds,
            target_bounds,
            &mut output,
            &mut text_layer,
            &mut text_layer_dirty_bounds,
            &mut retained,
            &mut texture_scratch,
            &mut stroke_scratch,
        )
        .unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(
            text_layer.as_ref().map_or(0, Framebuffer::allocated_bytes),
            first_layer_bytes,
            "replaying unchanged text must reuse the CPU framebuffer allocation",
        );
        assert!(
            Arc::ptr_eq(&first_texture, &output[0].texture),
            "unchanged shaped text must retain its immutable atlas texture",
        );

        output.clear();
        let released_layer_bytes = text_layer.take().map_or(0, |layer| layer.allocated_bytes());
        assert_eq!(
            released_layer_bytes, first_layer_bytes,
            "dropping the CPU text layer must release its retained framebuffer",
        );
        text_layer_dirty_bounds = None;
        assert!(
            !super::gpu_append_shaped_text_run(
                &list.commands,
                target_bounds,
                target_bounds,
                &mut output,
                &mut retained,
                &mut texture_scratch,
            )
            .unwrap(),
            "combining marks must use the CPU-compatible text path"
        );
        super::gpu_append_cpu_rasterized_text_run(
            &list.commands,
            96,
            64,
            target_bounds,
            target_bounds,
            &mut output,
            &mut text_layer,
            &mut text_layer_dirty_bounds,
            &mut retained,
            &mut texture_scratch,
            &mut stroke_scratch,
        )
        .unwrap();
        assert!(
            Arc::ptr_eq(&first_texture, &output[0].texture),
            "rebuilding the CPU atlas must preserve the unchanged retained texture",
        );

        let mut transformed = DisplayList::new();
        assert!(transformed.push_transform(Transform2D::rotation(0.2)));
        transformed.draw_text(
            transformed_font,
            "שלום",
            Point::new(8, 30),
            16.0,
            Color::WHITE,
        );
        transformed.pop_transform();
        assert!(
            !super::gpu_append_shaped_text_run(
                &transformed.commands,
                target_bounds,
                target_bounds,
                &mut output,
                &mut retained,
                &mut texture_scratch,
            )
            .unwrap(),
            "affine text must remain on the CPU compatibility path",
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_text_run_after_fully_clipped_command_is_translated_once() {
        use std::sync::Arc;

        let font = Arc::new(
            super::FontFace::from_bytes(include_bytes!(
                "../tests/fixtures/NotoSansHebrew[wdth,wght].ttf"
            ))
            .expect("load Hebrew text fixture"),
        );
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(200, 200, 8, 8));
        list.draw_text(
            Arc::clone(&font),
            "hidden",
            Point::new(200, 208),
            18.0,
            Color::WHITE,
        );
        list.pop_clip();
        list.push_clip(Rect::new(6, 4, 54, 28));
        list.draw_text(
            font,
            "שָׁלוֹם עוֹלָם",
            Point::new(4, 24),
            18.0,
            Color::rgba(220, 80, 40, 210),
        );
        list.pop_clip();

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            96,
            64,
            false,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .expect("translate clipped and visible shaped text");

        assert_eq!(
            textures.len(),
            1,
            "the visible shaped-text run must be translated once",
        );
        assert!(rectangles.is_empty());
        assert!(triangles.is_empty());
        assert!(gradients.is_empty());
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn gpu_text_fallback_run_after_clipped_affine_command_is_translated_once() {
        use std::sync::Arc;

        let font = Arc::new(
            super::FontFace::from_bytes(include_bytes!(
                "../tests/fixtures/NotoSansHebrew[wdth,wght].ttf"
            ))
            .expect("load Hebrew text fixture"),
        );
        let mut list = DisplayList::new();
        list.push_clip(Rect::new(200, 200, 8, 8));
        assert!(list.push_transform(Transform2D::rotation(0.2)));
        list.draw_text(
            Arc::clone(&font),
            "hidden affine",
            Point::new(200, 208),
            18.0,
            Color::WHITE,
        );
        list.pop_transform();
        list.pop_clip();
        list.draw_text(
            font,
            "visible",
            Point::new(8, 40),
            18.0,
            Color::rgba(40, 110, 230, 190),
        );

        let mut rectangles = Vec::new();
        let mut triangles = Vec::new();
        let mut textures = Vec::new();
        let mut gradients = Vec::new();
        let mut batches = Vec::new();
        let mut tessellation_scratch = crate::gpu_tessellation::TessellationScratch::default();
        let mut antialias_scratch = super::GpuAntialiasScratch::default();
        list.gpu_mixed_batches_into(
            96,
            64,
            false,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut tessellation_scratch,
            &mut antialias_scratch,
            &mut None,
            &mut None,
            &mut None,
            &mut super::TextureDrawScratch::default(),
            &mut super::StrokeScratch::default(),
        )
        .expect("translate affine fallback and visible shaped text");

        assert_eq!(
            textures.len(),
            1,
            "the visible fallback text run must be translated once",
        );
        assert!(rectangles.is_empty());
        assert!(triangles.is_empty());
        assert!(gradients.is_empty());
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn retained_text_layer_clears_only_the_previous_glyph_bounds() {
        use std::sync::Arc;

        let font = Arc::new(
            super::FontFace::from_bytes(include_bytes!(
                "../tests/fixtures/NotoSansHebrew[wdth,wght].ttf"
            ))
            .unwrap(),
        );
        let target_bounds = Rect::new(0, 0, 96, 64);
        let mut layer = None;
        let mut dirty_bounds = None;
        let mut retained_text_texture = None;
        let mut output = Vec::new();
        let mut texture_scratch = super::TextureDrawScratch::default();
        let mut stroke_scratch = super::StrokeScratch::default();

        let mut first = DisplayList::new();
        first.draw_text(
            Arc::clone(&font),
            "שלום",
            Point::new(4, 22),
            18.0,
            Color::WHITE,
        );
        super::gpu_append_cpu_rasterized_text_run(
            &first.commands,
            96,
            64,
            target_bounds,
            target_bounds,
            &mut output,
            &mut layer,
            &mut dirty_bounds,
            &mut retained_text_texture,
            &mut texture_scratch,
            &mut stroke_scratch,
        )
        .unwrap();
        let previous_bounds = dirty_bounds.expect("first text run should produce pixels");

        let mut second = DisplayList::new();
        second.draw_text(font, "שלום", Point::new(4, 54), 18.0, Color::WHITE);
        super::gpu_append_cpu_rasterized_text_run(
            &second.commands,
            96,
            64,
            target_bounds,
            target_bounds,
            &mut output,
            &mut layer,
            &mut dirty_bounds,
            &mut retained_text_texture,
            &mut texture_scratch,
            &mut stroke_scratch,
        )
        .unwrap();

        for y in previous_bounds.y..previous_bounds.y + previous_bounds.height {
            for x in previous_bounds.x..previous_bounds.x + previous_bounds.width {
                assert_eq!(
                    layer
                        .as_ref()
                        .expect("retained text framebuffer should be reused")
                        .get_pixel(x, y),
                    Some(Color::TRANSPARENT),
                    "stale text pixel remained at ({x}, {y})",
                );
            }
        }
        let current_bounds = dirty_bounds.expect("second text run should produce pixels");
        assert_ne!(previous_bounds, current_bounds);
        let second_texture = Arc::clone(&output[1].texture);

        // Replaying the same static label should retain its immutable texture
        // identity so the GPU-side texture cache can reuse the upload.
        super::gpu_append_cpu_rasterized_text_run(
            &second.commands,
            96,
            64,
            target_bounds,
            target_bounds,
            &mut output,
            &mut layer,
            &mut dirty_bounds,
            &mut retained_text_texture,
            &mut texture_scratch,
            &mut stroke_scratch,
        )
        .unwrap();
        let retained_layer = layer
            .as_ref()
            .expect("retained text framebuffer should be reused");
        assert!(Arc::ptr_eq(&second_texture, &output[2].texture));
        assert_eq!(
            second_texture.gpu_cache_id(),
            output[2].texture.gpu_cache_id(),
        );
        assert!(retained_layer
            .pixels()
            .iter()
            .any(|pixel| *pixel != Color::TRANSPARENT));
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn cropped_text_layer_preserves_glyph_bounds_and_pixels() {
        let mut layer = Framebuffer::new(6, 4, Color::TRANSPARENT).unwrap();
        layer.set_pixel(2, 1, Color::RED);
        layer.set_pixel(3, 1, Color::BLUE);
        layer.set_pixel(2, 2, Color::GREEN);

        let (left, top, texture) = super::gpu_crop_text_layer(&layer, None)
            .unwrap()
            .expect("non-empty glyph layer should produce a cropped texture");

        assert_eq!((left, top), (2, 1));
        assert_eq!((texture.width(), texture.height()), (2, 2));
        assert_eq!(
            texture.pixels(),
            &[Color::RED, Color::BLUE, Color::GREEN, Color::TRANSPARENT]
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn axis_aligned_quad_detection_accepts_rectangles_and_rejects_other_contours() {
        fn contour(points: [(f32, f32); 4]) -> crate::path::FlattenedPath {
            let mut path = Path::new();
            path.move_to(crate::Vector::new(points[0].0, points[0].1))
                .line_to(crate::Vector::new(points[1].0, points[1].1))
                .line_to(crate::Vector::new(points[2].0, points[2].1))
                .line_to(crate::Vector::new(points[3].0, points[3].1))
                .close();
            path.flatten(0.25).expect("flatten test contour")
        }
        let expected = Some((2.0, 3.0, 8.0, 5.0));
        let rect = |path: &crate::path::FlattenedPath| {
            super::gpu_axis_aligned_quad(path).map(|r| (r.x, r.y, r.width, r.height))
        };
        // Horizontal-first, vertical-first, and reversed winding all match.
        assert_eq!(
            rect(&contour([(2.0, 3.0), (10.0, 3.0), (10.0, 8.0), (2.0, 8.0)])),
            expected
        );
        assert_eq!(
            rect(&contour([(2.0, 3.0), (2.0, 8.0), (10.0, 8.0), (10.0, 3.0)])),
            expected
        );
        assert_eq!(
            rect(&contour([(10.0, 8.0), (2.0, 8.0), (2.0, 3.0), (10.0, 3.0)])),
            expected
        );
        // Zero area, bow-tie (diagonal neighbours) and skewed contours are rejected.
        assert_eq!(
            rect(&contour([(2.0, 3.0), (10.0, 3.0), (10.0, 3.0), (2.0, 3.0)])),
            None
        );
        assert_eq!(
            rect(&contour([(2.0, 3.0), (10.0, 8.0), (10.0, 3.0), (2.0, 8.0)])),
            None
        );
        assert_eq!(
            rect(&contour([(2.0, 3.0), (10.0, 4.0), (10.0, 8.0), (2.0, 8.0)])),
            None
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn rectangular_path_clip_fast_path_accepts_integral_axis_aligned_paths() {
        let mut path = Path::new();
        path.move_to(crate::Vector::new(4.0, 2.0))
            .line_to(crate::Vector::new(24.0, 2.0))
            .line_to(crate::Vector::new(24.0, 18.0))
            .line_to(crate::Vector::new(4.0, 18.0))
            .close();
        assert_eq!(
            super::gpu_rectangular_path_clip(&path, Transform2D::IDENTITY, 0.25, 32, 24),
            Some(Rect::new(4, 2, 20, 16))
        );
        let translated = Transform2D::translation(3.0, 2.0);
        assert_eq!(
            super::gpu_rectangular_path_clip(&path, translated, 0.25, 32, 24),
            Some(Rect::new(7, 4, 20, 16))
        );
        let quarter_turn = Transform2D::around(
            crate::Vector::new(14.0, 10.0),
            Transform2D::rotation(core::f32::consts::FRAC_PI_2),
        );
        assert_eq!(
            super::gpu_rectangular_path_clip(&path, quarter_turn, 0.25, 32, 24),
            Some(Rect::new(6, 0, 16, 20))
        );
    }

    #[cfg(feature = "gpu-wgpu")]
    #[test]
    fn rectangular_path_clip_fast_path_rejects_fractional_and_non_rectangular_paths() {
        let mut fractional = Path::new();
        fractional
            .move_to(crate::Vector::new(4.5, 3.0))
            .line_to(crate::Vector::new(24.5, 3.0))
            .line_to(crate::Vector::new(24.5, 18.0))
            .line_to(crate::Vector::new(4.5, 18.0))
            .close();
        assert_eq!(
            super::gpu_rectangular_path_clip(&fractional, Transform2D::IDENTITY, 0.25, 32, 24),
            None
        );
        let mut triangle = Path::new();
        triangle
            .move_to(crate::Vector::new(4.0, 3.0))
            .line_to(crate::Vector::new(24.0, 3.0))
            .line_to(crate::Vector::new(12.0, 18.0))
            .close();
        assert_eq!(
            super::gpu_rectangular_path_clip(&triangle, Transform2D::IDENTITY, 0.25, 32, 24),
            None
        );
        let mut malformed = Path::new();
        malformed
            .move_to(crate::Vector::new(4.0, 3.0))
            .line_to(crate::Vector::new(24.0, 3.0))
            .line_to(crate::Vector::new(24.0, 18.0))
            .line_to(crate::Vector::new(24.0, 3.0))
            .close();
        assert_eq!(
            super::gpu_rectangular_path_clip(&malformed, Transform2D::IDENTITY, 0.25, 32, 24),
            None
        );
    }
}
