//! Summarizes a large table with several threads at once.
//!
//! One thread finds the leaves of the table, as every reader does. The others each take
//! some of them, and make groups of their rows. Those are put together at the end. Whatever
//! doesn't fit this is left to one reader alone, which starts again: rows and values that
//! aren't in the leaves, errors, which are then found in the order of the rows, groups that
//! need more memory than there is, and sums that depend on the order.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};

use crate::error::Result;
use crate::expr;
use crate::group::Groups;
use crate::query::{Row, WholeTable, check_row};
use crate::storage::btree::{self, Cursor};
use crate::storage::node;
use crate::storage::pager::{Page, Pager};
use crate::value::Value;

/// The fewest leaves for which this is worth starting threads. Below that, one reader is
/// done before they would be.
const FEWEST_LEAVES: u64 = 128;
/// How many leaves a thread gets at once.
const BATCH: usize = 8;
/// The most threads, whatever the computer has.
const MOST_THREADS: usize = 8;

/// The entries of some leaves, each with its place among all of them.
type Batch = Vec<(u64, Arc<Page>, std::ops::Range<usize>)>;

/// Joins the rows of a table with others that are in memory.
pub trait Joiner: Sync {
    /// Gives each row that `row` makes with one of the others to `add`. `joined` is memory
    /// for that, which is used again. Returns `None` if anything doesn't work, also if
    /// `add` says so.
    fn join(
        &self,
        row: &[Value],
        joined: &mut Row,
        add: &mut dyn FnMut(&[Value]) -> Option<()>,
    ) -> Option<()>;
}

/// Adds the rows of a table to `groups`, or what `joiner` makes of them, if that can be
/// done by several threads. Returns `false`, and leaves `groups` alone, if it can't, or
/// isn't worth it.
pub fn summarize(
    pager: &mut Pager,
    table: &WholeTable,
    groups: &mut Groups,
    joiner: Option<&dyn Joiner>,
) -> Result<bool> {
    let threads = pager.threads().min(MOST_THREADS);
    if threads < 2 || !groups.can_be_divided() {
        return Ok(false);
    }
    let leaves = btree::estimate_leaves::<u64>(pager, table.root)?;
    if leaves < FEWEST_LEAVES {
        return Ok(false);
    }
    let workers = threads.min((leaves / (FEWEST_LEAVES / 4)) as usize);
    let memory = pager.memory() / workers;
    let (sender, receiver) = sync_channel::<Batch>(workers * 2);
    let receiver = Mutex::new(receiver);
    let failed = AtomicBool::new(false);
    let (read, parts) = std::thread::scope(|scope| {
        let work = || {
            let mut worker = Worker {
                receiver: &receiver,
                failed: &failed,
                is_done: false,
            };
            let found = summarize_part(&receiver, table, groups.another(), memory, joiner);
            worker.is_done = found.is_some();
            found
        };
        let mut threads = Vec::new();
        for _ in 0..workers {
            // The system may have no more threads to give. One reader does it then.
            match std::thread::Builder::new().spawn_scoped(scope, work) {
                Ok(thread) => threads.push(thread),
                Err(_) => {
                    failed.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
        let read = send_leaves(pager, table, &failed, |batch| sender.send(batch).is_ok());
        drop(sender);
        let parts: Vec<_> = threads.into_iter().map(|thread| thread.join()).collect();
        (read, parts)
    });
    read?;
    let parts: Option<Vec<Groups>> = parts.into_iter().map(|part| part.ok().flatten()).collect();
    Ok(match parts {
        Some(parts) if !failed.load(Ordering::Relaxed) => groups.merge(parts),
        _ => false,
    })
}

/// Tells the others when a thread gives up, however it ends, and keeps the reader from
/// waiting for it.
struct Worker<'a> {
    receiver: &'a Mutex<Receiver<Batch>>,
    failed: &'a AtomicBool,
    /// Whether it has made its groups.
    is_done: bool,
}

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        if !self.is_done {
            self.failed.store(true, Ordering::Relaxed);
            // The reader may be waiting for space to send more, until it sees this.
            while take(self.receiver).is_some() {}
        }
    }
}

/// Goes through the leaves of the table, and gives them to `send` in batches, until that
/// returns `false` or a thread has failed.
fn send_leaves(
    pager: &mut Pager,
    table: &WholeTable,
    failed: &AtomicBool,
    send: impl Fn(Batch) -> bool,
) -> Result<()> {
    let mut cursor = Cursor::<u64>::new(pager, table.root)?;
    let mut batch = Batch::new();
    let mut number = 0;
    while let Some((page, entries)) = cursor.next_leaf_entries(pager)? {
        batch.push((number, page, entries));
        number += 1;
        if batch.len() == BATCH
            && (failed.load(Ordering::Relaxed) || !send(std::mem::take(&mut batch)))
        {
            return Ok(());
        }
    }
    send(batch);
    Ok(())
}

fn take(receiver: &Mutex<Receiver<Batch>>) -> Option<Batch> {
    // A thread that panicked with the lock has left nothing half done.
    let receiver = receiver.lock().unwrap_or_else(PoisonError::into_inner);
    receiver.recv().ok()
}

/// Makes groups of the rows in the leaves that this thread gets. Returns `None` for
/// whatever one reader alone has to do.
fn summarize_part(
    receiver: &Mutex<Receiver<Batch>>,
    table: &WholeTable,
    mut groups: Groups,
    memory: usize,
    joiner: Option<&dyn Joiner>,
) -> Option<Groups> {
    let mut decoder = table.decoder.clone();
    let (mut row, mut joined) = (Row::new(), Row::new());
    while let Some(batch) = take(receiver) {
        for (number, page, entries) in batch {
            let mut last = None;
            for index in entries {
                let (id, cell) = node::cell_in::<u64>(&page, index).ok()?;
                if last.is_some_and(|last| last >= id) || !decoder.decode(cell, &mut row).ok()? {
                    return None;
                }
                last = Some(id);
                check_row(&table.table, &row, decoder.first_columns()).ok()?;
                if let Some(filter) = &table.filter
                    && !expr::is_true(filter, &row, &mut ()).ok()?
                {
                    continue;
                }
                let first = number << 16 | index as u64;
                let mut add = |row: &[Value]| {
                    let added = groups.push_quickly(&mut (), row, memory, first);
                    added.ok()?.then_some(())
                };
                match joiner {
                    Some(joiner) => joiner.join(&row, &mut joined, &mut add)?,
                    None => add(&row)?,
                }
            }
        }
    }
    Some(groups)
}
