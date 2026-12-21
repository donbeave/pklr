//! A large stack for modules that nest deeply.
//!
//! Pkl has no nesting limit of its own; it fails only when the JVM stack runs
//! out, which takes tens of thousands of nested expressions. pklr recurses
//! natively, so a caller's stack (2 MiB for a spawned thread) overflows far
//! sooner, and a fixed limit that is safe there rejects modules pkl accepts.
//!
//! An entry point first runs on the caller's stack with the small limits
//! below. Only if a limit is reached does it run again on a thread with a
//! large stack and limits sized for it, so the common module pays nothing
//! and a deep one evaluates or fails with an error, never an abort.
//!
//! A process that has seen one deep module tends to see more, and repeating a
//! discarded first run for each costs as much as the run. So once a limit has
//! been reached, the next run starts on the large stack. That is a guess about
//! the input, not a fact about the process: a run that stays within what the
//! caller's stack allows withdraws it, so a wrong guess costs one thread.

use std::cell::Cell;
#[cfg(not(test))]
use std::sync::atomic::{AtomicBool, Ordering};

/// Stack size of the evaluation thread. Address space is reserved up front but
/// only touched pages are committed.
const STACK_SIZE: usize = 256 << 20;

/// Stack kept in reserve for recursion between two depth checks.
const RESERVE: usize = 32 << 20;

/// Stack an evaluation may use on the caller's stack, of unknown size, before
/// it moves to the large one. A thread spawned by the standard library has
/// 2 MiB; a debug build spends tens of KiB per nesting level.
///
/// Unit tests read thread-local counters that an evaluation must update on the
/// test's own thread, so there it is unlimited; `tests/nesting.rs` covers the
/// move.
const CALLER_BUDGET: usize = if cfg!(test) { usize::MAX } else { 512 << 10 };

/// Nesting limit of the parser on the large stack. Debug builds use bigger
/// frames, and the tree walks after parsing have no stack-byte guard of their
/// own, so the limit is lower there.
pub(crate) const PARSER_DEPTH: usize = if cfg!(debug_assertions) {
    20_000
} else {
    50_000
};

/// Deepest JSON result an entry point returns after moving to the large stack.
/// `serde_json::Value` frees recursively on the caller's stack, which may be
/// 2 MiB; a result this deep takes about a megabyte of it in a release build.
#[cfg(feature = "native-io")]
pub(crate) const MAX_RESULT_DEPTH: usize = 20_000;

/// Nesting limit of the parser and lexer on a stack of unknown size, such as
/// a direct call to `parser::parse`.
pub(crate) const SMALL_STACK_PARSER_DEPTH: usize = 128;

/// Default evaluator recursion limit on the caller's stack.
pub(crate) const SMALL_STACK_EVAL_DEPTH: usize = 32;

/// Default evaluator recursion limit on the large stack.
pub(crate) const EVAL_DEPTH: usize = if cfg!(debug_assertions) {
    20_000
} else {
    50_000
};

/// Whether the last run that could tell reached a limit on the caller's
/// stack. Running again on the large stack gives the same result, so the next
/// run starts there instead of repeating its work after a failed first
/// attempt. A run that starts there and stays within the caller's limits
/// clears it.
#[cfg(not(test))]
static PREFER_LARGE: AtomicBool = AtomicBool::new(false);

#[cfg(not(test))]
fn prefers_large() -> bool {
    PREFER_LARGE.load(Ordering::Relaxed)
}

#[cfg(not(test))]
fn prefer_large(prefer: bool) {
    PREFER_LARGE.store(prefer, Ordering::Relaxed);
}

// What a run learns here must not reach another test: several read
// thread-local counters that an evaluation has to update on the test's own
// thread, and a test may run on a thread that an earlier one used. So a test
// that is about the preference opts in with [`learn_preference`], and the
// preference is one per thread.
#[cfg(test)]
thread_local! {
    static PREFER_LARGE: Cell<bool> = const { Cell::new(false) };
    static LEARNS: Cell<bool> = const { Cell::new(false) };
    /// Threads with a large stack that this thread has started.
    static SPAWNS: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
fn prefers_large() -> bool {
    PREFER_LARGE.with(Cell::get)
}

#[cfg(test)]
fn prefer_large(prefer: bool) {
    if LEARNS.with(Cell::get) || !prefer {
        PREFER_LARGE.with(|flag| flag.set(prefer));
    }
}

/// Let runs on this thread start the preference, until the guard drops.
#[cfg(test)]
pub(crate) fn learn_preference() -> impl Drop {
    struct Learning;

    impl Drop for Learning {
        fn drop(&mut self) {
            LEARNS.with(|learns| learns.set(false));
            PREFER_LARGE.with(|flag| flag.set(false));
        }
    }

    LEARNS.with(|learns| learns.set(true));
    PREFER_LARGE.with(|flag| flag.set(false));
    Learning
}

/// How many threads with a large stack this thread has started.
#[cfg(test)]
pub(crate) fn spawns() -> usize {
    SPAWNS.with(Cell::get)
}

thread_local! {
    /// Lowest stack address that recursion may reach under [`run`]; zero
    /// outside it.
    static STACK_FLOOR: Cell<usize> = const { Cell::new(0) };
    /// Whether this thread is the large one started by [`run`].
    static LARGE: Cell<bool> = const { Cell::new(false) };
    /// Whether the work on this large thread went past what the caller's
    /// stack allows, so that running it there would have failed.
    static NEEDED: Cell<bool> = const { Cell::new(false) };
    /// The floor of the whole large stack, while [`STACK_FLOOR`] is still the
    /// caller's budget below the top of it; zero otherwise.
    static WIDE_FLOOR: Cell<usize> = const { Cell::new(0) };
    /// Whether a limit was reached since the flag was last cleared.
    static LIMIT_HIT: Cell<bool> = const { Cell::new(false) };
    /// Whether an outer [`run`] is already running on this thread.
    static IN_RUN: Cell<bool> = const { Cell::new(false) };
}

/// Clears the state of the first run when it ends, even by a panic.
struct InRun;

impl Drop for InRun {
    fn drop(&mut self) {
        IN_RUN.with(|flag| flag.set(false));
        STACK_FLOOR.with(|floor| floor.set(0));
    }
}

/// The address of a local, which is near the top of the stack in use.
#[inline(never)]
fn stack_top() -> usize {
    let marker = 0u8;
    std::ptr::addr_of!(marker) as usize
}

/// Whether the current thread was started by [`run`].
pub(crate) fn on_large_stack() -> bool {
    LARGE.with(Cell::get)
}

/// Record that a nesting limit was reached, so that the entry point runs
/// again on the large stack. Cheap, and only called on the way to an error.
#[cold]
pub(crate) fn limit_hit() {
    LIMIT_HIT.with(|hit| hit.set(true));
    note_depth();
}

/// Whether the run on this large thread did what the caller's stack could not
/// hold: it went past the caller's depth limit or stack budget, or a limit was
/// reached. Then it holds structures too deep to free on a small stack.
#[inline]
pub(crate) fn large_needed() -> bool {
    NEEDED.with(Cell::get)
}

/// Whether recursion under [`run`] has used the stack it may: the budget on
/// the caller's stack, or all of the large one but its reserve. Depth limits count levels, but the bytes a level
/// takes vary with the build and the kind of expression, so this is what
/// keeps a deep module an error instead of an abort.
#[inline]
pub(crate) fn exhausted() -> bool {
    let marker = 0u8;
    let address = std::ptr::addr_of!(marker) as usize;
    let floor = STACK_FLOOR.with(Cell::get);
    floor != 0 && address < floor && !widen(address)
}

/// Past the caller's budget on a large thread that started without knowing
/// whether it needs to be one: note that it does, and allow the rest of the
/// stack. Whether recursion may go on.
#[cold]
fn widen(address: usize) -> bool {
    let wide = WIDE_FLOOR.with(Cell::get);
    if wide == 0 || address < wide {
        return false;
    }
    NEEDED.with(|needed| needed.set(true));
    WIDE_FLOOR.with(|floor| floor.set(0));
    STACK_FLOOR.with(|floor| floor.set(wide));
    true
}

/// Whether recursion at `depth` is past `max_depth` or the stack it may use.
/// The check of every evaluator recursion. On a large thread it also notes a
/// depth the caller's stack would have refused.
#[inline]
pub(crate) fn too_deep(depth: usize, max_depth: usize) -> bool {
    note_levels(depth);
    depth > max_depth || exhausted()
}

/// Note that the evaluator followed `depth` levels, which on a large thread
/// may be more than the caller's stack is limited to.
#[inline]
pub(crate) fn note_levels(depth: usize) {
    if depth > SMALL_STACK_EVAL_DEPTH && !large_needed() {
        note_depth();
    }
}

/// Note that recursion on this thread went past the depth the caller's stack
/// is limited to, if this is a large thread.
#[cold]
fn note_depth() {
    if on_large_stack() {
        NEEDED.with(|needed| needed.set(true));
    }
}

/// Note that the parser nested `depth` levels, as [`note_depth`] does for the
/// evaluator.
#[inline]
pub(crate) fn note_parser_depth(depth: usize) {
    if depth >= SMALL_STACK_PARSER_DEPTH && !large_needed() {
        note_depth();
    }
}

/// An error if recursion has used the stack it may; see [`exhausted`].
pub(crate) fn check_depth() -> crate::Result<()> {
    if exhausted() {
        limit_hit();
        return Err(crate::Error::Eval(
            "maximum recursion depth exceeded".into(),
        ));
    }
    Ok(())
}

/// Run `f` with `false` on the current stack. If that reached a nesting
/// limit, run it again with `true` on a thread with a large stack, where the
/// limits are far higher. `f` must be able to start over. If the thread cannot
/// be created, the result of the first run stands.
pub(crate) fn run<R: Send>(mut f: impl FnMut(bool) -> R + Send) -> R {
    if on_large_stack() {
        return f(true);
    }
    // An entry point called by another one is part of the outer run.
    if IN_RUN.with(Cell::get) {
        return f(false);
    }
    if prefers_large()
        && let Some((value, needed)) = on_large_thread(&mut f, false)
    {
        if !needed {
            prefer_large(false);
        }
        return value;
    }
    LIMIT_HIT.with(|hit| hit.set(false));
    IN_RUN.with(|flag| flag.set(true));
    STACK_FLOOR.with(|floor| floor.set(stack_top().saturating_sub(CALLER_BUDGET).max(1)));
    let first = {
        let _in_run = InRun;
        f(false)
    };
    if !LIMIT_HIT.with(|hit| hit.replace(false)) {
        return first;
    }
    prefer_large(true);
    on_large_thread(&mut f, true).map_or(first, |(value, _)| value)
}

/// Run `f(true)` on a new thread with the large stack, and say whether it
/// needed to. A run that `needed` is known to need it; any other starts with
/// the caller's budget as its floor, and the first recursion past that, or
/// past the caller's depth limit, settles it. None means the thread could not
/// be created, and `f` has not run.
fn on_large_thread<R: Send>(
    f: &mut (impl FnMut(bool) -> R + Send),
    needed: bool,
) -> Option<(R, bool)> {
    #[cfg(test)]
    SPAWNS.with(|spawns| spawns.set(spawns.get() + 1));
    let spawned = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(STACK_SIZE)
            .spawn_scoped(scope, || {
                let top = stack_top();
                let wide = top.saturating_sub(STACK_SIZE - RESERVE).max(1);
                LARGE.with(|large| large.set(true));
                NEEDED.with(|flag| flag.set(needed));
                if needed {
                    STACK_FLOOR.with(|floor| floor.set(wide));
                } else {
                    WIDE_FLOOR.with(|floor| floor.set(wide));
                    STACK_FLOOR.with(|floor| {
                        floor.set(top.saturating_sub(CALLER_BUDGET).max(wide));
                    });
                }
                let value = f(true);
                (value, large_needed())
            })
            .map(|handle| handle.join())
    });
    match spawned {
        Ok(Ok(value)) => Some(value),
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => None,
    }
}

/// Drop `value` on a thread with a large stack, for a structure nested too
/// deeply to free on a small one. If the thread cannot be created, it is
/// dropped here.
pub(crate) fn drop_on_large_stack<T: Send>(value: T) {
    #[cfg(test)]
    SPAWNS.with(|spawns| spawns.set(spawns.get() + 1));
    let slot = std::sync::Mutex::new(Some(value));
    let spawned = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(STACK_SIZE)
            .spawn_scoped(scope, || {
                drop(slot.lock().ok().and_then(|mut held| held.take()));
            })
            .map(|handle| handle.join())
    });
    if spawned.is_err() {
        drop(slot.lock().ok().and_then(|mut held| held.take()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Calls made by [`attempt`], on the caller's stack and on a large one.
    #[derive(Default)]
    struct Calls {
        small: AtomicUsize,
        large: AtomicUsize,
    }

    impl Calls {
        fn small(&self) -> usize {
            self.small.load(Ordering::Relaxed)
        }

        fn large(&self) -> usize {
            self.large.load(Ordering::Relaxed)
        }
    }

    /// A run that nests past the caller's depth limit: it reaches the limit
    /// on the caller's stack, and succeeds on a large one.
    fn deep(calls: &Calls) {
        run(|large| {
            if large {
                calls.large.fetch_add(1, Ordering::Relaxed);
                assert!(!too_deep(SMALL_STACK_EVAL_DEPTH + 1, EVAL_DEPTH));
            } else {
                calls.small.fetch_add(1, Ordering::Relaxed);
                assert!(too_deep(SMALL_STACK_EVAL_DEPTH + 1, SMALL_STACK_EVAL_DEPTH));
                limit_hit();
            }
        });
    }

    /// A run that stays within the caller's limits.
    fn shallow(calls: &Calls) {
        run(|large| {
            let counter = if large { &calls.large } else { &calls.small };
            counter.fetch_add(1, Ordering::Relaxed);
            assert!(!too_deep(SMALL_STACK_EVAL_DEPTH, SMALL_STACK_EVAL_DEPTH));
        });
    }

    #[test]
    fn a_shallow_run_after_a_limit_withdraws_the_guess_after_one_thread() {
        let _learning = learn_preference();
        let before = spawns();
        let first = Calls::default();
        deep(&first);
        assert_eq!((first.small(), first.large()), (1, 1));
        assert_eq!(spawns() - before, 1);

        let later = Calls::default();
        for _ in 0..200 {
            shallow(&later);
        }
        // The run that started large found it had no need to, and the rest
        // stayed on the caller's stack.
        assert_eq!((later.small(), later.large()), (199, 1));
        assert_eq!(spawns() - before, 2, "one thread for the guess");
    }

    #[test]
    fn a_deep_run_after_a_limit_does_not_repeat_its_first_attempt() {
        let _learning = learn_preference();
        let first = Calls::default();
        deep(&first);
        let before = spawns();
        let later = Calls::default();
        for _ in 0..20 {
            deep(&later);
        }
        assert_eq!((later.small(), later.large()), (0, 20));
        assert_eq!(spawns() - before, 20, "one thread per run");
    }

    #[test]
    fn a_limit_reached_on_the_large_stack_is_a_need_for_it() {
        let _learning = learn_preference();
        let started = Calls::default();
        deep(&started);
        let needed = run(|large| {
            if large {
                limit_hit();
            }
            large_needed()
        });
        assert!(needed);
    }

    #[test]
    fn the_guess_is_not_kept_without_a_limit() {
        let _learning = learn_preference();
        let calls = Calls::default();
        for _ in 0..10 {
            shallow(&calls);
        }
        assert_eq!((calls.small(), calls.large()), (10, 0));
        assert_eq!(spawns(), 0);
    }
}
