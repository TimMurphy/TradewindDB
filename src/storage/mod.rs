//! Keeps data on disk: fixed-size pages, and B+trees built from them.

pub mod btree;
pub mod bulk;
mod cache;
pub mod check;
pub mod checksum;
pub mod claims;
mod delta;
pub mod disk;
pub mod entry;
pub mod fixed;
pub mod large;
mod lz;
pub mod node;
pub mod pager;
pub mod row;
mod state;
pub mod temporary;
mod wal;
