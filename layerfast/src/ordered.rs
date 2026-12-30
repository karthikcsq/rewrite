//! Runs jobs on many threads and hands the results over in order.
use std::collections::BTreeMap;
use std::io::{Error, Result};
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

/// Lets no more jobs start, also when a thread panics. Otherwise the others
/// would wait for it for ever.
struct Stop<'a>(&'a Mutex<State>, &'a Condvar);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().stop = true;
        self.1.notify_all();
    }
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
                // A worker ends only when nothing is left to start, or by a panic.
                let _stop = Stop(state, ready);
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
                    if tx.send((i, job(&mut scratch, i))).is_err() {
                        return;
                    }
                }
            });
        }
        drop(tx);
        let _stop = Stop(&state, &ready);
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
            if let Err(e) = item.and_then(&mut take) {
                result = Err(e);
                break;
            }
            state.lock().unwrap().done += 1;
            ready.notify_one();
        }
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_is_an_error() {
        let job = |_: &mut (), i| if i == 3 { panic!("for the test") } else { Ok(i) };
        let r = std::panic::catch_unwind(|| run(1000, || (), job, |_| Ok(())));
        assert!(!matches!(r, Ok(Ok(()))));
        let r = std::panic::catch_unwind(|| {
            run(
                1000,
                || (),
                |_, i| Ok(i),
                |i| {
                    assert!(i < 3);
                    Ok(())
                },
            )
        });
        assert!(r.is_err());
    }
}
