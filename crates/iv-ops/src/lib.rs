//! Image edits: the operations, the undoable stack, their reduction to a single [`Geometry`]
//! (for instant preview), and their pure-Rust pixel application (filters, free rotation, alpha
//! trim, background cutout, brush strokes, and saving).

pub mod apply;
pub mod brush;
pub mod cutout;
pub mod filters;
mod geometry;
mod op;

pub use geometry::Geometry;
pub use op::{Adjust, BrushKind, BrushStroke, EditStack, Op, Rect, ToneTable, has_pixel_ops, may_add_transparency};
