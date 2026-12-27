use std::time::{Duration, Instant};

use rand::{RngCore, SeedableRng, rngs::StdRng};

// Advance a seeded trace in elapsed time, independent of buffer sizes and request
// counts. Interpolation keeps adjacent chunks together and avoids reordering.
pub struct Jitter {
    rng: StdRng,
    since: Option<Instant>,
    from: f64,
    to: f64,
}

impl Jitter {
    pub fn new(round: u64) -> Self {
        let mut rng = StdRng::seed_from_u64(round);
        Self { from: Self::sample(&mut rng), to: Self::sample(&mut rng), rng, since: None }
    }

    fn sample(rng: &mut StdRng) -> f64 {
        f64::from(rng.next_u32()) / f64::from(u32::MAX)
    }

    pub fn delay(&mut self, now: Instant, base: Duration, amplitude: Duration) -> Duration {
        // The steepest decrease is less than one millisecond per millisecond.
        let step = Duration::from_millis(100).max(amplitude * 3);
        let since = self.since.get_or_insert(now);
        while now.duration_since(*since) >= step {
            *since += step;
            self.from = self.to;
            self.to = Self::sample(&mut self.rng);
        }
        let t = now.duration_since(*since).div_duration_f64(step);
        let value = self.from + (self.to - self.from) * t;
        base - amplitude + amplitude.mul_f64(2.0 * value)
    }
}
