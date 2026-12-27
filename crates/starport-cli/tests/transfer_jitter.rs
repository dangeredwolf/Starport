#![cfg(unix)]

#[path = "../benches/transfers/jitter.rs"]
mod jitter;

use std::time::{Duration, Instant};

use jitter::Jitter;

#[test]
fn round_replays_even_with_different_chunk_sizes() {
    let mut dense = Jitter::new(2);
    let mut sparse = Jitter::new(2);
    let start = Instant::now();
    let base = Duration::from_millis(50);
    let amplitude = Duration::from_millis(10);
    let mut changed = false;
    for ms in 0..3000 {
        let now = start + Duration::from_millis(ms);
        let delay = dense.delay(now, base, amplitude);
        if ms % 227 == 0 {
            assert_eq!(delay, sparse.delay(now + Duration::from_secs(1), base, amplitude));
        }
        changed |= delay != base;
    }
    assert!(changed);
    assert_ne!(
        Jitter::new(2).delay(start, base, amplitude),
        Jitter::new(3).delay(start, base, amplitude)
    );
}

#[test]
fn delay_is_bounded_and_delivery_stays_ordered() {
    let start = Instant::now();
    for (base, amplitude) in [(50, 0), (50, 10), (100, 100)] {
        let base = Duration::from_millis(base);
        let amplitude = Duration::from_millis(amplitude);
        let mut trace = Jitter::new(0);
        let mut previous = start;
        for ms in 0..5000 {
            let now = start + Duration::from_millis(ms);
            let delay = trace.delay(now, base, amplitude);
            assert!((base - amplitude..=base + amplitude).contains(&delay));
            let delivery = now + delay;
            assert!(delivery >= previous);
            previous = delivery;
        }
    }
}
