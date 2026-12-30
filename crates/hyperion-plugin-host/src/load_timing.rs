//! Opt-in timing of the steps of loading a plug-in (developer measurements).
//!
//! With the environment variable [`LOAD_TIMING_ENV`] set (to anything), the steps of a VST3 load
//! on the calling thread are kept in order (module load, factory, component and controller
//! creation, buses, teardown), and the sandbox worker prints them on its standard error after
//! every open. Set to `trace`, every step also prints its start on standard error as it begins,
//! so a process killed in the middle of a step shows which one. Without the variable, a step
//! costs one cached flag read. Main and control threads only:
//! nothing here runs on an audio thread.
//!
//! Independently of the variable, a process may name one [`set_step_observer`] that hears every
//! step's start on the thread that named it: the sandbox worker reports the steps of an open to
//! the application this way, so a worker killed in the middle of a step still tells which one.

use std::cell::{Cell, RefCell};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Turns the step timing on when set.
pub const LOAD_TIMING_ENV: &str = "HYPERION_LOAD_TIMING";

thread_local! {
    static STEPS: RefCell<Vec<(&'static str, Duration)>> = const { RefCell::new(Vec::new()) };
    /// Hears every step's start on this thread ([`set_step_observer`]).
    static OBSERVER: Cell<Option<fn(&'static str)>> = const { Cell::new(None) };
}

/// Names the function that hears the start of every step this thread times (`None` stops it).
/// The function runs inside the step's caller: it must be short and must not start a step.
pub fn set_step_observer(observer: Option<fn(&'static str)>) {
    OBSERVER.with(|o| o.set(observer));
}

/// Whether step timing is on for this process.
pub fn enabled() -> bool {
    mode() > 0
}

/// 0 off, 1 timing, 2 timing and a line at every step's start.
fn mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var_os(LOAD_TIMING_ENV) {
        None => 0,
        Some(v) if v == "trace" => 2,
        Some(_) => 1,
    })
}

/// Takes the steps this thread recorded, in the order they ended (an enclosing step comes after
/// the steps inside it).
pub fn take() -> Vec<(&'static str, Duration)> {
    STEPS.with(|steps| std::mem::take(&mut *steps.borrow_mut()))
}

/// Times one step until dropped; nothing when timing is off.
pub(crate) struct Step(Option<(&'static str, Instant)>);

impl Drop for Step {
    fn drop(&mut self) {
        if let Some((name, began)) = self.0.take() {
            let took = began.elapsed();
            STEPS.with(|steps| steps.borrow_mut().push((name, took)));
        }
    }
}

/// Starts timing step `name`.
pub(crate) fn step(name: &'static str) -> Step {
    if let Some(observer) = OBSERVER.with(Cell::get) {
        observer(name);
    }
    if mode() == 2 {
        #[allow(clippy::print_stderr, reason = "opt-in developer trace")]
        {
            eprintln!("load step pid {}: begin {name}", std::process::id());
        }
    }
    Step(enabled().then(|| (name, Instant::now())))
}

/// The steps as one line: `name ms, name ms, ...`.
pub fn format(steps: &[(&'static str, Duration)]) -> String {
    steps
        .iter()
        .map(|(name, took)| format!("{name} {:.1} ms", took.as_secs_f64() * 1000.0))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_format_in_the_order_they_end() {
        let steps = [
            ("inner", Duration::from_micros(1_500)),
            ("outer", Duration::from_millis(20)),
        ];
        assert_eq!(format(&steps), "inner 1.5 ms, outer 20.0 ms");
        // Off unless the variable is set: nothing is kept.
        if !enabled() {
            drop(step("x"));
            assert!(take().is_empty());
        }
    }

    #[test]
    fn the_observer_hears_each_step_start_on_its_thread() {
        thread_local! {
            static HEARD: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
        }
        fn hear(name: &'static str) {
            HEARD.with(|h| h.borrow_mut().push(name));
        }
        set_step_observer(Some(hear));
        {
            let _outer = step("outer");
            drop(step("inner"));
        }
        // Another thread has no observer.
        std::thread::spawn(|| drop(step("elsewhere")))
            .join()
            .unwrap_or_default();
        set_step_observer(None);
        drop(step("after"));
        let _ = take();
        assert_eq!(HEARD.with(|h| h.borrow().clone()), ["outer", "inner"]);
    }
}
