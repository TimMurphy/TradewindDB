//! Runs several simulated programs at once, in a repeatable order.
//!
//! Each program has a thread, but only one runs at a time. Whenever it is
//! about to use the disk or a lock, a random generator picks who goes on. What
//! happens therefore only depends on the seed, and a run that found a mistake
//! can be repeated.

use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::testing::Random;
use crate::testing::sim_disk::SimDisk;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Ready,
    /// Waiting for somebody to release a lock.
    Blocked,
    /// Waiting for this time.
    Sleeping(Duration),
    /// Was waiting when everybody else was too, or had finished.
    Deadlocked,
    Done,
}

/// How long a step takes on the simulated clock.
const STEP: Duration = Duration::from_micros(20);

struct Schedule {
    tasks: Vec<Status>,
    /// The simulated time. It jumps ahead if everybody is asleep.
    clock: Duration,
    current: usize,
    random: Random,
    /// How often out of 10 to let the current task go on. Some mistakes need
    /// many switches to show, and others need long stretches without any.
    stickiness: u64,
    /// A task that isn't picked for a number of steps, as long as another can
    /// go on. Real programs are held up like this too, at the worst moments.
    paused: Option<(usize, u64)>,
    /// Which task ran at each step.
    trace: Vec<usize>,
    deadlock: bool,
}

impl Schedule {
    /// Picks the task to go on.
    fn pick(&mut self) {
        self.clock += STEP;
        if !self.tasks.contains(&Status::Ready) {
            let times = self.tasks.iter().filter_map(|status| match status {
                Status::Sleeping(until) => Some(*until),
                _ => None,
            });
            self.clock = self.clock.max(times.min().unwrap_or_default());
        }
        for status in &mut self.tasks {
            if matches!(status, Status::Sleeping(until) if *until <= self.clock) {
                *status = Status::Ready;
            }
        }
        if !self.tasks.contains(&Status::Ready) {
            // Nobody is left to release a lock, so waiting would never end.
            for status in &mut self.tasks {
                if *status == Status::Blocked {
                    *status = Status::Deadlocked;
                    self.deadlock = true;
                }
            }
        }
        self.paused = match self.paused {
            Some((task, steps)) if steps > 0 => Some((task, steps - 1)),
            _ if self.random.below(40) == 0 => Some((self.current, self.random.below(300))),
            _ => None,
        };
        let tasks = 0..self.tasks.len();
        let mut able: Vec<_> = tasks
            .filter(|&i| matches!(self.tasks[i], Status::Ready | Status::Deadlocked))
            .collect();
        if let Some((paused, _)) = self.paused
            && able.len() > 1
        {
            able.retain(|&task| task != paused);
        }
        let stays = able.contains(&self.current) && self.random.below(10) < self.stickiness;
        if !stays {
            if able.is_empty() {
                return;
            }
            self.current = able[self.random.below(able.len() as u64) as usize];
        }
        self.trace.push(self.current);
    }
}

struct Shared {
    schedule: Mutex<Schedule>,
    changed: Condvar,
}

/// A program's place in the schedule.
#[derive(Clone)]
pub struct Task {
    shared: Arc<Shared>,
    index: usize,
}

impl Task {
    fn schedule(&self) -> MutexGuard<'_, Schedule> {
        let schedule = self.shared.schedule.lock();
        schedule.unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'s>(&self, mut schedule: MutexGuard<'s, Schedule>) -> MutexGuard<'s, Schedule> {
        while schedule.current != self.index {
            let result = self.shared.changed.wait(schedule);
            schedule = result.unwrap_or_else(PoisonError::into_inner);
        }
        schedule
    }

    /// Lets others run first, perhaps.
    pub fn step(&self) {
        let mut schedule = self.schedule();
        schedule.pick();
        self.shared.changed.notify_all();
        drop(self.wait(schedule));
    }

    pub fn now(&self) -> Duration {
        self.schedule().clock
    }

    /// Lets others run until the time has passed.
    pub fn sleep(&self, time: Duration) {
        let mut schedule = self.schedule();
        schedule.tasks[self.index] = Status::Sleeping(schedule.clock + time);
        schedule.pick();
        self.shared.changed.notify_all();
        drop(self.wait(schedule));
    }

    /// Lets others run until one calls [`Task::wake_all`]. Fails if that can't
    /// happen any more.
    pub fn block(&self) -> io::Result<()> {
        let mut schedule = self.schedule();
        schedule.tasks[self.index] = Status::Blocked;
        schedule.pick();
        self.shared.changed.notify_all();
        let mut schedule = self.wait(schedule);
        if schedule.tasks[self.index] == Status::Deadlocked {
            schedule.tasks[self.index] = Status::Ready;
            return Err(io::ErrorKind::Deadlock.into());
        }
        Ok(())
    }

    /// Lets everybody who is waiting for a lock try again.
    pub fn wake_all(&self) {
        for status in &mut self.schedule().tasks {
            if *status == Status::Blocked {
                *status = Status::Ready;
            }
        }
    }
}

/// Ends a task, even if it panics, so that the others can go on.
struct Finish(Task);

impl Drop for Finish {
    fn drop(&mut self) {
        let mut schedule = self.0.schedule();
        schedule.tasks[self.0.index] = Status::Done;
        schedule.pick();
        self.0.shared.changed.notify_all();
    }
}

/// What came out of a run.
pub struct Outcome<T> {
    /// What each program returned.
    pub results: Vec<T>,
    /// Which program ran at each step.
    pub trace: Vec<usize>,
    /// Whether programs ever waited for each other, so that none could go on.
    /// Their attempts to lock then failed.
    pub deadlock: bool,
}

/// Runs programs on a disk at the same time. Each gets its number and a handle
/// that makes it a separate program.
pub fn interleave<T: Send>(
    disk: &SimDisk,
    seed: u64,
    programs: usize,
    program: impl Fn(usize, SimDisk) -> T + Sync,
) -> Outcome<T> {
    let mut random = Random::new(seed);
    let shared = Arc::new(Shared {
        schedule: Mutex::new(Schedule {
            tasks: vec![Status::Ready; programs],
            clock: Duration::ZERO,
            current: random.below(programs as u64) as usize,
            stickiness: [0, 5, 9][random.below(3) as usize],
            random,
            paused: None,
            trace: Vec::new(),
            deadlock: false,
        }),
        changed: Condvar::new(),
    });
    let results = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..programs)
            .map(|index| {
                let shared = shared.clone();
                let task = Task { shared, index };
                let disk = disk.program(Some(task.clone()));
                let program = &program;
                scope.spawn(move || {
                    drop(task.wait(task.schedule()));
                    // Dropped after the disk, whose locks others may need.
                    let _finish = Finish(task);
                    program(index, disk)
                })
            })
            .collect();
        let results = threads.into_iter().map(|thread| thread.join());
        // Every thread is joined before a panic is passed on.
        let results: Vec<_> = results.collect();
        results
            .into_iter()
            .map(|result| result.unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
            .collect()
    });
    let mut schedule = shared.schedule.lock().unwrap();
    Outcome {
        results,
        trace: std::mem::take(&mut schedule.trace),
        deadlock: schedule.deadlock,
    }
}
