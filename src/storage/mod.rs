//! Keeps data on disk: fixed-size pages, and B+trees built from them.

pub mod btree;
pub mod checksum;
mod claims;
pub mod disk;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "for indexes, which don't exist yet")
)]
mod entry;
mod node;
pub mod pager;
pub mod row;
mod state;
mod wal;
