//! Tree-sitter primitives for selecting and replacing a source range.

mod languages;
mod patcher;
mod slicer;

pub use languages::{Language, LanguageError, parser_for_path};
pub use patcher::{PatchError, apply_patch};
pub use slicer::{
    CodeSlice, SliceError, SliceKind, extract_imports, slice_at_line, slice_at_position,
};
