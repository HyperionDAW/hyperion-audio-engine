# Timing in tests

Applies to the tests of every crate. API: `hyperion_testkit::timing`.

Tests run on machines that do other work at the same time. A thread that is preempted for one
scheduler quantum takes milliseconds longer, whatever the code does. A wall-clock maximum therefore
measures the machine, not the code.

## Rules

1. **Default tests never assert a wall-clock maximum** (`max`, a single `elapsed()`, "every call
   under X"). This includes `Stats::max` and `SoakReport::max_load`. Print them; do not assert them.
2. **The hard real-time check is the RT guard**, which is deterministic. Code that runs on the audio
   thread is tested inside `RtScope` with `install_rt_guard!()` (`soak` does this). Allocations,
   frees and blocking calls are counted, not timed.
3. **Timing properties use a percentile or a count:**
   - `timing::assert_percentile(&samples, 99.9, limit)`. Nearest rank, as `stats::percentile`.
     An empty sample set or a NaN sample fails.
   - `timing::assert_count_above(&samples, threshold, max_allowed)`. NaN counts as above.

   Both print the samples' median and maximum and the measuring conditions when they fail.
4. **Logical counts are exact.** Overruns that the engine counts against its own sample clock,
   blocks processed, events delivered and xruns reported by a fake device are deterministic, so
   assert them with `assert_eq!`.
5. **Performance and CPU-budget tests are opt-in.** Name them `perf_*` and mark them
   `#[ignore = "perf: <what it measures>"]`. They report against a stored baseline (below) rather
   than a fixed number.
6. **Every figure that leaves a test carries its conditions.** Write the command plus the
   `timing::Conditions` line (CPU load, free RAM, priority, debug assertions). A figure marked
   `LOADED MACHINE` is not compared with anything.
7. **Wait for events, do not sleep for them.** `sleep(N ms)` followed by an assert that another
   thread did something fails whenever that thread is scheduled late. Use
   `timing::assert_eventually("what", || condition)` (or `timing::wait_until(deadline, cond)`).
   It returns as soon as the condition holds, and its deadline (`WAIT_DEADLINE`, 30 s) only
   guards against hangs. Liveness timeouts (`recv_timeout`, connect, I/O) are at least 10 s.
8. **Do not claim performance you did not measure.**

## Choosing limits

| You want to show | Use | Notes |
| --- | --- | --- |
| no allocation, lock or syscall in `process` | RT guard (`RtScope`) | exact, any machine |
| "fast enough" in the common case | `assert_percentile(&s, 50.0 or 99.0, limit)` | limit ≥ 10× the expected value |
| rare stalls stay rare | `assert_count_above(&s, threshold, n / 1000)` | scale the allowance with `n` |
| a CPU budget or regression | `perf_*` + `#[ignore]` + `Baseline` | run explicitly, compare with the baseline |
| deadline behaviour of a schedule | logical clock (`FakeClock`, sample positions) | no wall clock at all |

- A percentile needs enough samples to mean anything. Take at least `100 / (100 − p)` samples
  (1 000 for p99.9), and preferably ten times that.
- Measure with `timing::measure(n, || ...)`, which allocates its sample vector up front, or
  collect your own `Duration`s, `u64` nanoseconds or `f64` milliseconds. The helpers are generic
  over `Copy + PartialOrd`.
- A limit near the expected value is a perf test, so give it `#[ignore]`.

```rust
use hyperion_testkit::timing;
use std::time::Duration;

#[test]
fn queue_push_is_cheap_in_the_common_case() {
    let samples = timing::measure(20_000, || queue.try_push(1));
    timing::assert_percentile(&samples, 99.0, Duration::from_micros(200));
    timing::assert_count_above(&samples, Duration::from_millis(5), 20); // ≤ 0.1 %
}
```

## Perf tests

```rust
#[test]
#[ignore = "perf: CPU share of my processor at 48 kHz / 64 frames"]
fn perf_my_processor_cpu_share() {
    let mut baseline = timing::Baseline::open("my-crate-perf").unwrap();
    let conditions = timing::Conditions::sample(timing::CONDITIONS_WINDOW);
    let share = measure_cpu_share(); // your measurement, in %
    let delta = baseline.record("my_processor_cpu_pct", share, "% CPU");
    println!("{delta}\n  conditions: {conditions}");
    baseline.save().unwrap();
    // Optional gate, only on an idle machine:
    if !conditions.is_loaded() {
        assert!(!delta.regressed_by_more_than(0.25), "{delta}");
    }
}
```

Run them one at a time on an idle machine:

```sh
cargo test -p <crate> --test <file> -- --ignored --nocapture --test-threads=1 perf_
```

Baselines are machine-local:

| Variable | Effect |
| --- | --- |
| `HYPERION_PERF_BASELINE_DIR` | folder of `<suite>.json` (default `<dump dir>/perf/`) |
| `HYPERION_PERF_BLESS=1` | re-record every figure (a missing figure is always recorded) |
| `HYPERION_TESTKIT_DUMP_DIR` | dump folder (default `hyperion-testkit` in the temporary folder) |

The stored `conditions` string tells which machine and which load the figures came from.

## Measuring conditions

`timing::Conditions::sample(window)` samples system-wide CPU load over `window` (the calling
thread sleeps for that long) and reads physical and available RAM, the process priority and the
thread priority. `Conditions::snapshot()` skips the CPU sample. `is_loaded()` is true with
available RAM below 20 % or CPU above 85 %.

| OS | CPU load | RAM | priority |
| --- | --- | --- | --- |
| Windows | `GetSystemTimes` | `GlobalMemoryStatusEx` | priority class and thread priority |
| Linux | `/proc/stat` | `/proc/meminfo` (`MemAvailable`) | `nice` |
| macOS | not yet | not yet | `nice` |

Example line:
`windows, 16 logical CPUs, CPU 60 % busy over 250 ms, RAM 15.6 of 63.9 GiB available (24 %),
process priority BelowNormal, thread priority 0, debug assertions on`
