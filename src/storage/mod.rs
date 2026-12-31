//! Keeps data on disk: fixed-size pages, and B+trees built from them.

pub mod btree;
mod checksum;
pub mod disk;
mod node;
pub mod pager;
pub mod row;
mod wal;
