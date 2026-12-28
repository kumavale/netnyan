use std::time::Duration;
use std::{env, io};

pub struct Timings {
    median: Duration,
    p95: Duration,
}

pub fn benchmarking() -> bool {
    env::args_os().any(|arg| arg == "--bench")
}

pub fn measure(
    name: &str,
    warmups: usize,
    samples: usize,
    mut run: impl FnMut() -> io::Result<Duration>,
) -> io::Result<Option<Timings>> {
    // Cargo passes --bench only for benchmarks. Exercise the same data checks
    // once under cargo test, without publishing debug timings or gating on speed.
    if !benchmarking() {
        run()?;
        println!("{name} ... ok");
        return Ok(None);
    }

    for _ in 0..warmups {
        run()?;
    }
    let mut times = Vec::with_capacity(samples);
    for _ in 0..samples {
        times.push(run()?);
    }
    times.sort_unstable();
    print!("{name:<30} n={samples:>4}");
    Ok(Some(Timings {
        median: times[samples / 2],
        p95: times[(95 * samples).div_ceil(100) - 1],
    }))
}

pub fn throughput(times: Option<Timings>, mib: usize) {
    if let Some(times) = times {
        println!(
            "   p50={:>7.2} ms   p95={:>7.2} ms   {:>8.1} MiB/s",
            times.median.as_secs_f64() * 1e3,
            times.p95.as_secs_f64() * 1e3,
            mib as f64 / times.median.as_secs_f64(),
        );
    }
}

pub fn latency(times: Option<Timings>) {
    if let Some(times) = times {
        println!(
            "   p50={:>7.2} us   p95={:>7.2} us",
            times.median.as_secs_f64() * 1e6,
            times.p95.as_secs_f64() * 1e6,
        );
    }
}
