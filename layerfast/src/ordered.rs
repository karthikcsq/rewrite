//! Runs jobs on many threads and hands the results over in order.
use std::collections::BTreeMap;
use std::io::{Error, Result};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use std::sync::{Condvar, Mutex};

pub fn threads() -> usize {
    // Hashing the tar is one thread's work, and 16 more keep it busy.
    std::thread::available_parallelism().map_or(4, usize::from).min(16)
}

struct State {
    next: usize,
    done: usize,
    stop: bool,
}

/// Calls `take` with `job(0)`, `job(1)` and so on. At most a few results per
/// thread wait at any time, so memory stays bounded. `init` makes one worker's
/// scratch state.
pub fn run<S, T: Send>(
    count: usize,
    init: impl Fn() -> S + Sync,
    job: impl Fn(&mut S, usize) -> Result<T> + Sync,
    take: impl FnMut(T) -> Result<()>,
) -> Result<()> {
    run_ahead(count, threads().min(count), init, job, take)
}

/// Like `run`, with at most `ahead` results waiting while every thread works.
pub fn run_ahead<S, T: Send>(
    count: usize,
    ahead: usize,
    init: impl Fn() -> S + Sync,
    job: impl Fn(&mut S, usize) -> Result<T> + Sync,
    mut take: impl FnMut(T) -> Result<()>,
) -> Result<()> {
    let workers = threads().min(count);
    let window = workers + ahead;
    let state = Mutex::new(State { next: 0, done: 0, stop: false });
    let ready = Condvar::new();
    let (tx, rx) = mpsc::channel::<(usize, Result<T>)>();
    std::thread::scope(|s| {
        for _ in 0..workers {
            let tx = tx.clone();
            let (state, ready, init, job) = (&state, &ready, &init, &job);
            s.spawn(move || {
                let mut scratch = init();
                loop {
                    let i = {
                        let mut st = state.lock().unwrap();
                        while !st.stop && st.next < count && st.next >= st.done + window {
                            st = ready.wait(st).unwrap();
                        }
                        if st.stop || st.next >= count {
                            return;
                        }
                        st.next += 1;
                        st.next - 1
                    };
                    // Without an answer for `i` everyone would wait for it forever. After a
                    // panic nothing past `i` is used, so a half-changed `scratch` is harmless.
                    let done = catch_unwind(AssertUnwindSafe(|| job(&mut scratch, i)));
                    if tx.send((i, done.unwrap_or_else(|_| Err(Error::other("a worker panicked"))))).is_err() {
                        return;
                    }
                }
            });
        }
        drop(tx);
        let mut early = BTreeMap::new();
        let mut result = Ok(());
        'out: for want in 0..count {
            let item = loop {
                if let Some(v) = early.remove(&want) {
                    break v;
                }
                match rx.recv() {
                    Ok((i, v)) => early.insert(i, v),
                    Err(_) => {
                        result = Err(Error::other("a worker stopped"));
                        break 'out;
                    }
                };
            };
            // Leaving by a panic would not wake the workers, and the scope waits for them.
            let taken = catch_unwind(AssertUnwindSafe(|| item.and_then(&mut take)));
            if let Err(e) = taken.unwrap_or_else(|_| Err(Error::other("taking a result panicked"))) {
                result = Err(e);
                break;
            }
            state.lock().unwrap().done += 1;
            ready.notify_one();
        }
        state.lock().unwrap().stop = true;
        ready.notify_all();
        drop(rx);
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ends_after_a_panic() {
        for bad in [0, 500, 999] {
            let mut taken = 0;
            let job = |(): &mut (), i| if i == bad { panic!("on purpose") } else { Ok(i) };
            let r = run(
                1000,
                || (),
                job,
                |i| {
                    assert_eq!(i, taken);
                    taken += 1;
                    Ok(())
                },
            );
            assert_eq!(r.unwrap_err().to_string(), "a worker panicked");
            assert_eq!(taken, bad);
        }
    }

    #[test]
    fn ends_after_a_panic_in_take() {
        let r = run(1000, || (), |(), i| Ok(i), |i| if i == 3 { panic!("on purpose") } else { Ok(()) });
        assert!(r.is_err());
    }
}
