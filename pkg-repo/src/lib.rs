//! pkg-repo: repository trust chain, index sync, recipe manifests, and
//! source fetching.
//!
//! Public items are re-exported at the crate root.

pub mod fetch;
pub mod recipe_manifest;
pub mod sync;
pub mod trust;

pub use fetch::*;
pub use recipe_manifest::*;
pub use sync::*;
pub use trust::*;
