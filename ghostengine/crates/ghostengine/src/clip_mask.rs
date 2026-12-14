//! Reusable antialiased path clip masks for CPU composition.
//!
//! A mask stores coverage in its alpha channel. It can be intersected with
//! other masks to represent nested non-rectangular clips, then applied to a
//! framebuffer without changing the destination RGB channels.

use crate::path::{fill_transformed_path_even_odd_aa, fill_transformed_path_non_zero_aa};
use crate::{
    apply_alpha_mask_clipped, Color, Framebuffer, FramebufferError, Path, PathError, Point, Rect,
    Transform2D,
};

/// Winding rule used to rasterize a path into a clip mask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipFillRule {
    /// A point is inside when a ray crosses the path an odd number of times.
    EvenOdd,
    /// A point is inside when the signed winding count is non-zero.
    NonZero,
}

/// Errors returned while creating or applying a path clip mask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipMaskError {
    Framebuffer(FramebufferError),
    Path(PathError),
    /// The mask and destination framebuffer must have identical dimensions.
    DimensionMismatch {
        mask_width: u32,
        mask_height: u32,
        target_width: u32,
        target_height: u32,
    },
}

impl core::fmt::Display for ClipMaskError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Framebuffer(error) => write!(formatter, "could not allocate clip mask: {error}"),
            Self::Path(error) => write!(formatter, "could not rasterize clip path: {error:?}"),
            Self::DimensionMismatch {
                mask_width,
                mask_height,
                target_width,
                target_height,
            } => write!(
                formatter,
                "clip mask dimensions {mask_width}x{mask_height} do not match target {target_width}x{target_height}"
            ),
        }
    }
}

impl std::error::Error for ClipMaskError {}

impl From<FramebufferError> for ClipMaskError {
    fn from(error: FramebufferError) -> Self {
        Self::Framebuffer(error)
    }
}

impl From<PathError> for ClipMaskError {
    fn from(error: PathError) -> Self {
        Self::Path(error)
    }
}

/// A full-frame, antialiased alpha mask generated from vector path geometry.
///
/// The mask is independent of a particular draw command, so callers can reuse
/// it for multiple operations. Intersecting masks multiplies their coverage,
/// preserving antialiased edges for nested clips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipMask {
    coverage: Framebuffer,
}

impl ClipMask {
    /// Rasterizes a path into an antialiased mask using the selected fill rule.
    ///
    /// The transform maps path coordinates into framebuffer coordinates.
    /// Tolerance controls curve flattening and must be finite and positive.
    pub fn from_path(
        width: u32,
        height: u32,
        path: &Path,
        transform: Transform2D,
        tolerance: f32,
        fill_rule: ClipFillRule,
    ) -> Result<Self, ClipMaskError> {
        let mut coverage = Framebuffer::new(width, height, Color::TRANSPARENT)?;
        match fill_rule {
            ClipFillRule::EvenOdd => fill_transformed_path_even_odd_aa(
                &mut coverage,
                path,
                transform,
                Color::WHITE,
                tolerance,
            )?,
            ClipFillRule::NonZero => fill_transformed_path_non_zero_aa(
                &mut coverage,
                path,
                transform,
                Color::WHITE,
                tolerance,
            )?,
        }
        Ok(Self { coverage })
    }

    /// Returns the dimensions of this mask.
    #[must_use]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.coverage.width(), self.coverage.height())
    }

    /// Returns the mask's logical pixel-buffer allocation in bytes.
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.coverage.allocated_bytes()
    }

    /// Returns the 0-255 coverage at a pixel, or None outside the mask.
    #[must_use]
    pub fn coverage_at(&self, x: u32, y: u32) -> Option<u8> {
        self.coverage.get_pixel(x, y).map(|pixel| pixel.a)
    }

    /// Multiplies this mask by another mask to represent nested clipping.
    ///
    /// Both masks must have identical dimensions. The operation is in-place
    /// and performs no allocation.
    pub fn intersect(&mut self, other: &Self) -> Result<(), ClipMaskError> {
        if self.dimensions() != other.dimensions() {
            return Err(ClipMaskError::DimensionMismatch {
                mask_width: self.coverage.width(),
                mask_height: self.coverage.height(),
                target_width: other.coverage.width(),
                target_height: other.coverage.height(),
            });
        }
        for (destination, source) in self
            .coverage
            .pixels_mut()
            .iter_mut()
            .zip(other.coverage.pixels())
        {
            destination.a = ((u16::from(destination.a) * u16::from(source.a) + 127) / 255) as u8;
        }
        Ok(())
    }

    /// Applies this mask to a same-sized framebuffer inside the supplied clip.
    ///
    /// Pixels outside the clip are untouched. Within the clip, destination
    /// alpha is multiplied by mask coverage; destination RGB is preserved.
    pub fn apply(&self, target: &mut Framebuffer, clip: Rect) -> Result<(), ClipMaskError> {
        if self.dimensions() != (target.width(), target.height()) {
            return Err(ClipMaskError::DimensionMismatch {
                mask_width: self.coverage.width(),
                mask_height: self.coverage.height(),
                target_width: target.width(),
                target_height: target.height(),
            });
        }
        apply_alpha_mask_clipped(target, &self.coverage, Point::new(0, 0), clip);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Vector;

    fn triangle() -> Path {
        let mut path = Path::new();
        path.move_to(Vector::new(1.0, 1.0))
            .line_to(Vector::new(7.0, 1.0))
            .line_to(Vector::new(1.0, 7.0))
            .close();
        path
    }

    #[test]
    fn rasterizes_transformed_triangle_with_antialiased_coverage() {
        let mask = ClipMask::from_path(
            10,
            10,
            &triangle(),
            Transform2D::IDENTITY,
            0.1,
            ClipFillRule::EvenOdd,
        )
        .unwrap();
        assert_eq!(mask.coverage_at(2, 2), Some(255));
        assert_eq!(mask.coverage_at(7, 7), Some(0));
        assert_eq!(mask.dimensions(), (10, 10));
    }

    #[test]
    fn nested_masks_multiply_coverage() {
        let mut outer = ClipMask::from_path(
            10,
            10,
            &triangle(),
            Transform2D::IDENTITY,
            0.1,
            ClipFillRule::EvenOdd,
        )
        .unwrap();
        let inner = ClipMask::from_path(
            10,
            10,
            &triangle(),
            Transform2D::translation(1.0, 0.0),
            0.1,
            ClipFillRule::NonZero,
        )
        .unwrap();
        let before = outer.coverage_at(2, 2).unwrap();
        outer.intersect(&inner).unwrap();
        assert!(outer.coverage_at(2, 2).unwrap() <= before);
        assert_eq!(outer.coverage_at(9, 9), Some(0));
    }

    #[test]
    fn applying_mask_preserves_rgb_and_respects_clip_rectangle() {
        let mask = ClipMask::from_path(
            10,
            10,
            &triangle(),
            Transform2D::IDENTITY,
            0.1,
            ClipFillRule::EvenOdd,
        )
        .unwrap();
        let mut target = Framebuffer::new(10, 10, Color::rgba(30, 60, 90, 200)).unwrap();
        mask.apply(&mut target, Rect::new(0, 0, 5, 5)).unwrap();
        assert_eq!(target.get_pixel(2, 2), Some(Color::rgba(30, 60, 90, 200)));
        assert_eq!(target.get_pixel(8, 8), Some(Color::rgba(30, 60, 90, 200)));
        assert_eq!(target.get_pixel(4, 4), Some(Color::rgba(30, 60, 90, 0)));
    }

    #[test]
    fn rejects_dimension_mismatches_without_mutating_target() {
        let mask = ClipMask::from_path(
            10,
            10,
            &triangle(),
            Transform2D::IDENTITY,
            0.1,
            ClipFillRule::EvenOdd,
        )
        .unwrap();
        let mut target = Framebuffer::new(9, 10, Color::WHITE).unwrap();
        let before = target.clone();
        assert!(matches!(
            mask.apply(&mut target, Rect::new(0, 0, 9, 10)),
            Err(ClipMaskError::DimensionMismatch { .. })
        ));
        assert_eq!(target, before);
    }
}
