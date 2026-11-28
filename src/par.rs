//! Scoped-thread helpers for the engine's parallel passes.
//!
//! The per-claim and per-file passes of `build`, freshness, the anchor scan and extraction
//! fan out here, degrading to serial when the OS refuses a thread.

use std::sync::{Arc, Mutex};
use std::thread::{Builder, Scope, available_parallelism, scope as thread_scope};

/// `f` over `items` on up to one thread per core, in order.
///
/// Each claim's digest re-reads and re-parses its file, and its churn count spawns git, so the
/// per-claim passes of `build` and freshness are the engine's widest serial loops.
#[inline]
pub fn par_map<Item: Sync, Out: Send, Func: Fn(&Item) -> Out + Sync>(
    items: &[Item],
    func: Func,
) -> Vec<Out> {
    let cores = available_parallelism().map_or(1, usize::from);
    thread_scope(|scope| {
        let chunks: Vec<_> = items
            .chunks(items.len().div_ceil(cores).max(1))
            .map(|chunk| spawn(scope, || chunk.iter().map(&func).collect::<Vec<_>>()))
            .collect();
        chunks.into_iter().flat_map(|join| join()).collect()
    })
}

/// `f` on a thread of `scope`, joined by calling the result.
///
/// When the OS refuses the thread it runs here and now: a parallel pass degrades to the
/// serial one, never a panic.
#[inline]
pub fn spawn<'scope, Out: Send + 'scope, Func: FnOnce() -> Out + Send + 'scope>(
    scope: &'scope Scope<'scope, '_>,
    func: Func,
) -> Box<dyn FnOnce() -> Out + 'scope> {
    spawn_on(Builder::new(), scope, func)
}

/// [`spawn`] on `builder` (a test seam: an impossible stack makes the OS refuse).
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the seam [`spawn`] reaches through; a test passes its own builder"
    )
)]
#[expect(
    clippy::unwrap_used,
    reason = "the job is taken exactly once, by the thread or inline; a panicked thread re-raises"
)]
fn spawn_on<'scope, Out: Send + 'scope, Func: FnOnce() -> Out + Send + 'scope>(
    builder: Builder,
    scope: &'scope Scope<'scope, '_>,
    func: Func,
) -> Box<dyn FnOnce() -> Out + 'scope> {
    // A refused spawn drops its closure, so the job is shared to survive it.
    let job = Arc::new(Mutex::new(Some(func)));
    let theirs = Arc::clone(&job);
    if let Ok(thread) =
        builder.spawn_scoped(scope, move || theirs.lock().unwrap().take().unwrap()())
    {
        Box::new(move || thread.join().unwrap())
    } else {
        let done = job.lock().unwrap().take().unwrap()();
        Box::new(move || done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::current;

    /// A thread the OS refuses (here an impossible stack) runs its work inline on the
    /// calling thread, never panicking the command.
    #[test]
    fn refused_thread_runs_inline() {
        let refused = Builder::new().stack_size(usize::MAX);
        let ran = thread_scope(|scope| spawn_on(refused, scope, || current().id())());
        assert_eq!(ran, current().id());
    }
}
