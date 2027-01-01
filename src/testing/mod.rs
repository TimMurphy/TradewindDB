//! A simulated disk that several programs can use, and the tests that need it.
//!
//! They are part of the library, and not in `tests`, because they replace what
//! is below the engine, which its public API doesn't allow.

mod check_tests;
pub mod copy_tests;
mod crash_tests;
mod definition_tests;
mod dump_tests;
pub mod interleave;
mod large_tests;
mod nested_query_tests;
mod program_tests;
mod query_tests;
mod random;
pub mod sim_disk;
mod simulation_tests;

pub use random::Random;
