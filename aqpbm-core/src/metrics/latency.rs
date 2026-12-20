//! Per-update latency histogram, backed by `hdrhistogram` under the `hdrhist`
//! feature (the default); with it off, a counter-only shim.

#[cfg(feature = "hdrhist")]
use hdrhistogram::Histogram;

/// Quantiles read off a [`LatencyRecorder`] at finalize time.
/// Feeds `report::LatencySummary` on its way into the v1 record.
#[derive(Debug, Clone, Default)]
pub struct LatencySnapshot {
    pub p50: u64,
    pub p95: u64,
    pub p99: u64,
    pub p999: u64,
    pub max: u64,
    pub count: u64,
}

pub struct LatencyRecorder {
    #[cfg(feature = "hdrhist")]
    hist: Histogram<u64>,
    #[cfg(not(feature = "hdrhist"))]
    count: u64,
}

impl LatencyRecorder {
    pub fn new() -> Self {
        #[cfg(feature = "hdrhist")]
        {
            // 1 ns → 10 s range, 3 significant figures, growing past
            // 10 s rather than dropping a slower call.
            let mut hist = Histogram::<u64>::new_with_bounds(1, 10_000_000_000, 3)
                .expect("valid histogram bounds");
            hist.auto(true);
            Self { hist }
        }
        #[cfg(not(feature = "hdrhist"))]
        {
            Self { count: 0 }
        }
    }

    /// Record a pre-measured duration in nanoseconds. The only way in: a
    /// caller times the region it cares about and hands the result over, so
    /// the recorder holds a histogram and never a clock.
    #[inline]
    pub fn record_ns(&mut self, ns: u64) {
        #[cfg(feature = "hdrhist")]
        {
            let _ = self.hist.record(ns.max(1));
        }
        #[cfg(not(feature = "hdrhist"))]
        {
            let _ = ns;
            self.count = self.count.saturating_add(1);
        }
    }

    pub fn snapshot(&self) -> LatencySnapshot {
        #[cfg(feature = "hdrhist")]
        {
            LatencySnapshot {
                p50: self.hist.value_at_quantile(0.50),
                p95: self.hist.value_at_quantile(0.95),
                p99: self.hist.value_at_quantile(0.99),
                p999: self.hist.value_at_quantile(0.999),
                max: self.hist.max(),
                count: self.hist.len(),
            }
        }
        #[cfg(not(feature = "hdrhist"))]
        {
            LatencySnapshot {
                count: self.count,
                ..Default::default()
            }
        }
    }
}

impl Default for LatencyRecorder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(all(test, feature = "hdrhist"))]
mod tests {
    use super::*;

    #[test]
    fn a_call_slower_than_ten_seconds_is_kept() {
        let mut recorder = LatencyRecorder::new();
        recorder.record_ns(100);
        recorder.record_ns(20_000_000_000);
        let snapshot = recorder.snapshot();
        assert_eq!(snapshot.count, 2);
        assert!(snapshot.max >= 20_000_000_000);
    }
}
