//! Session search and filtering.
//!
//! Fuzzy metadata and substring preview matching share prepared query terms.
//! The interactive index reuses searchable fields as sessions change.

pub mod filter;
mod index;
pub mod score;

pub use filter::Filter;
pub(crate) use index::SearchIndex;
