//! Linux sends a parent-death signal when the creating *thread* exits.
//! A Tokio worker can retire while Codex still owns the child. Run only the
//! synchronous spawn on a process-lifetime thread, not setup I/O or waits.

use std::io;
use std::panic;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::mpsc;

use nix::sys::signal::SigSet;
use nix::sys::signal::SigmaskHow;
use tokio::runtime::Handle;

use crate::child::posix::NativeChild;
use crate::spawn_helper::Setup;

type Job = Box<dyn FnOnce() + Send>;
type Parent = mpsc::Sender<Job>;

static PARENTS: Mutex<Parents> = Mutex::new(Parents {
    count: 0,
    idle: Vec::new(),
});
static AVAILABLE: Condvar = Condvar::new();

struct Parents {
    count: usize,
    idle: Vec<Parent>,
}

fn acquire(limit: usize) -> io::Result<Parent> {
    let mut pool = PARENTS.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if let Some(parent) = pool.idle.pop() {
            return Ok(parent);
        }
        if pool.count < limit {
            let (tx, rx) = mpsc::channel::<Job>();
            std::thread::Builder::new()
                .name("codex-parent".into())
                .spawn(move || {
                    for start in rx {
                        start();
                    }
                })?;
            pool.count += 1;
            return Ok(tx);
        }
        pool = AVAILABLE.wait(pool).unwrap_or_else(PoisonError::into_inner);
    }
}

// Do not yield until the spawn returns: inherited descriptors may be borrowed
// from the caller. A panicking launch must not kill unrelated live commands.
fn launch<T: Send + 'static>(
    start: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let runtime = Handle::current();
    let mask = SigSet::thread_get_mask()?;
    let (tx, rx) = mpsc::sync_channel(1);
    // Grow only for concurrent launches. Allow a full runtime's worth of
    // spawns, with room for callers on separate single-threaded runtimes.
    let parent = acquire(runtime.metrics().num_workers().max(32))?;
    let job = move || {
        let result = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            let _runtime = runtime.enter();
            let _restore = RestoreMask(mask.thread_swap_mask(SigmaskHow::SIG_SETMASK)?);
            start()
        }));
        let _ = tx.send(result);
    };
    let _ = parent.send(Box::new(job));
    let reply = rx.recv();
    let mut pool = PARENTS.lock().unwrap_or_else(PoisonError::into_inner);
    if reply.is_ok() {
        pool.idle.push(parent);
    } else {
        pool.count -= 1;
    }
    drop(pool);
    AVAILABLE.notify_one();
    match reply {
        Ok(Ok(result)) => result,
        Ok(Err(payload)) => panic::resume_unwind(payload),
        Err(_) => Err(io::Error::other("Linux process launcher stopped")),
    }
}

struct RestoreMask(SigSet);

impl Drop for RestoreMask {
    fn drop(&mut self) {
        let _ = self.0.thread_set_mask();
    }
}

pub(crate) fn spawn_helper(
    helper: crate::Command,
    setup: Setup,
) -> io::Result<Option<crate::Child>> {
    match setup {
        Setup::Pipe => launch(move || NativeChild::spawn(&helper)),
        Setup::Pty => NativeChild::spawn(&helper),
    }
}

/// Start a command that requests a Linux parent-death signal in pre_exec
pub fn spawn(mut command: tokio::process::Command) -> io::Result<tokio::process::Child> {
    launch(move || command.spawn())
}
