//! The parts of one job on several threads.

use super::{Job, SpectralError};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

/// Runs `work` for the parts `0..count`, several at a time, and returns their results in order.
/// Every part gets a job of its own with the cancel flag of `job` and its share of the threads;
/// the progress of all of them together goes to `job`. The first part that fails ends the rest.
///
/// # Errors
/// The error of the part that failed, [`SpectralError::Cancelled`] once the cancel flag is set.
pub(super) fn on_threads<T: Send>(
    count: usize,
    job: &mut Job<'_>,
    work: impl Fn(usize, &mut Job<'_>) -> Result<T, SpectralError> + Sync,
) -> Result<Vec<T>, SpectralError> {
    /// Progress of a finished part.
    const DONE: usize = 1000;
    let most = job.threads();
    let threads = most.min(count);
    if threads < 2 {
        let all = count.max(1) as f64;
        let parts = (0..count)
            .map(|i| {
                job.scoped(i as f64 / all, (i + 1) as f64 / all, |job| {
                    job.check()?;
                    work(i, job)
                })
            })
            .collect::<Result<Vec<T>, SpectralError>>()?;
        job.report(1.0)?;
        return Ok(parts);
    }
    let (cancel, inside) = (job.cancel, most / threads);
    let (next, stop) = (AtomicUsize::new(0), AtomicBool::new(false));
    let far: Vec<AtomicUsize> = (0..count).map(|_| AtomicUsize::new(0)).collect();
    // One thread: part after part until none is left; `hear` after each step of its own parts.
    let run = |hear: &mut dyn FnMut()| -> Result<Vec<(usize, T)>, SpectralError> {
        let mut parts = Vec::new();
        while !stop.load(Relaxed) {
            let i = next.fetch_add(1, Relaxed);
            if i >= count {
                break;
            }
            let mut tell = |part: f64| {
                far[i].store((part * DONE as f64) as usize, Relaxed);
                hear();
            };
            let mut own = Job {
                cancel,
                progress: Some(&mut tell),
                threads: inside,
            };
            match own.check().and_then(|()| work(i, &mut own)) {
                Ok(part) => parts.push((i, part)),
                Err(e) => {
                    stop.store(true, Relaxed);
                    return Err(e);
                }
            }
            far[i].store(DONE, Relaxed);
        }
        Ok(parts)
    };
    let mut parts = std::thread::scope(|scope| -> Result<Vec<(usize, T)>, SpectralError> {
        let others: Vec<_> = (1..threads)
            .map(|_| scope.spawn(|| run(&mut || {})))
            .collect();
        let listens = job.progress.is_some();
        let mut hear = || {
            let sum: usize = far.iter().map(|f| f.load(Relaxed)).sum();
            // The flag that makes this fail also ends the parts.
            let _ = job.report(sum as f64 / (DONE * count) as f64);
        };
        let mine = run(&mut hear);
        while listens && others.iter().any(|thread| !thread.is_finished()) {
            hear();
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut all = mine?;
        for thread in others {
            all.extend(
                thread
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?,
            );
        }
        Ok(all)
    })?;
    job.report(1.0)?;
    parts.sort_unstable_by_key(|(i, _)| *i);
    Ok(parts.into_iter().map(|(_, part)| part).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A job whose parts may run on `threads` threads.
    fn job<'a>(threads: usize) -> Job<'a> {
        Job {
            threads,
            ..Job::new()
        }
    }

    #[test]
    fn parts_come_back_in_order_and_the_progress_ends_at_one() {
        let want: Vec<usize> = (0..40).map(|i| i * i).collect();
        for threads in [1, 4] {
            let mut heard = Vec::new();
            let mut tell = |part: f64| heard.push(part);
            let mut job = job(threads).with_progress(&mut tell);
            let parts = on_threads(40, &mut job, |i, job| {
                job.report(0.5)?;
                Ok(i * i)
            });
            assert_eq!(parts, Ok(want.clone()), "{threads} threads");
            assert!(heard.iter().all(|part| (0.0..=1.0).contains(part)));
            assert_eq!(heard.last(), Some(&1.0));
        }
        assert_eq!(on_threads(0, &mut job(4), |i, _| Ok(i)), Ok(Vec::new()));
    }

    #[test]
    fn a_failed_part_or_the_cancel_flag_ends_the_job() {
        for threads in [1, 4] {
            let failed = on_threads(100, &mut job(threads), |i, _| {
                if i == 3 {
                    Err(SpectralError::ChannelLengthMismatch)
                } else {
                    Ok(i)
                }
            });
            assert_eq!(failed, Err(SpectralError::ChannelLengthMismatch));
            let flag = AtomicBool::new(false);
            let cancelled = on_threads(100, &mut job(threads).with_cancel(&flag), |i, _| {
                if i == 3 {
                    flag.store(true, Relaxed);
                }
                Ok(i)
            });
            assert_eq!(cancelled, Err(SpectralError::Cancelled));
        }
    }

    #[test]
    fn parts_share_the_threads_of_their_job() {
        for (threads, parts, share) in [(8, 3, 2), (8, 1, 8), (4, 9, 1), (1, 2, 1)] {
            let each = on_threads(parts, &mut job(threads), |_, job| Ok(job.threads()));
            assert_eq!(each, Ok(vec![share; parts]), "{threads} for {parts}");
        }
    }
}
