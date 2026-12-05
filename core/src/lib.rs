//! bigedit-core: ядро редактора огромных файлов (mmap + piece table).
pub mod doc;
pub mod index;
pub mod search;

pub use doc::{Doc, Edit, IndexJob, Piece, SaveJob, Snapshot};
pub use search::{Match, Matcher, Query, Replacement};
