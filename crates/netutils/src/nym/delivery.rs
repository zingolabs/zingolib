//! Gateway's acknowledgements → "constant-rate stream too fast for the link" + what the link carries
//!
//! - stream = fixed bytes/s into the socket, cover in every gap: a link that carries it
//!   acknowledges as much, a slower one only what it carries
//! - queue depth and round trip not used (jitter and loss swing both seconds deep on a link that
//!   carries the stream)

use std::collections::VecDeque;

use crate::time::{MIXNET_DELIVERY_SAMPLE, MIXNET_DELIVERY_WINDOW};

/// Stream's share (%) a link must acknowledge over the window to keep its rate (measured: links
/// carrying it ≥ 63, slower ones ≤ 52)
const KEPT_SHARE: u64 = 60;

/// Readings in a row without one byte acknowledged = an outage, never a slow link
const OUTAGE_READINGS: u32 = 5;

/// Readings skipped on a new socket (handshake, registration, the stream not yet running)
const WARM_UP_READINGS: u32 = 30;

/// - `rate`: the stream's bytes/s on the wire
/// - `window`: acknowledged-byte counts, one per [`MIXNET_DELIVERY_SAMPLE`], oldest first
pub(super) struct Delivery {
    rate: u64,
    window: VecDeque<u64>,
    skip: u32,
    silent: u32,
}

impl Delivery {
    pub(super) fn new(rate: u64) -> Self {
        Self {
            rate,
            window: VecDeque::new(),
            skip: WARM_UP_READINGS,
            silent: 0,
        }
    }

    /// One reading, `acked` bytes since the socket's connect; `Some(bytes/s the link carries)` =
    /// stream too fast for it
    ///
    /// - too fast: under [`KEPT_SHARE`] of the stream acknowledged over [`MIXNET_DELIVERY_WINDOW`]
    /// - count gone down = another socket: judged afresh after [`WARM_UP_READINGS`]
    /// - [`OUTAGE_READINGS`] without progress: window dropped (link down ≠ link slow)
    pub(super) fn sample(&mut self, acked: u64) -> Option<u64> {
        let last = self.window.back().copied();
        if last.is_some_and(|last| acked < last) {
            self.window.clear();
            self.skip = WARM_UP_READINGS;
            self.silent = 0;
        }
        if self.skip > 0 {
            self.skip -= 1;
            return None;
        }
        if last == Some(acked) {
            self.silent += 1;
        } else {
            self.silent = 0;
        }
        if self.silent >= OUTAGE_READINGS {
            self.window.clear();
            return None;
        }
        self.window.push_back(acked);
        let readings = MIXNET_DELIVERY_WINDOW.as_secs() / MIXNET_DELIVERY_SAMPLE.as_secs();
        let readings = usize::try_from(readings).ok()?;
        if self.window.len() <= readings {
            return None;
        }
        let first = self.window.pop_front()?;
        let carried = (acked - first) / MIXNET_DELIVERY_WINDOW.as_secs();
        let kept = self.rate.saturating_mul(KEPT_SHARE) / 100;
        (carried < kept).then_some(carried)
    }
}

#[cfg(test)]
mod tests {
    use super::Delivery;

    /// 20 ms stream (135 kB/s), one reading per second, 30 warm-up readings skipped
    ///
    /// - link acknowledging 90% of the stream, with a 4 s stall made up after: never too fast
    /// - 500 kbit/s link (60 kB/s acknowledged): too fast at the 61st judged reading
    /// - outage (nothing acknowledged for 20 s) then its backlog delivered: no verdict
    /// - count restarting (another socket): warm-up again
    #[test]
    fn acknowledged_bytes_measure_what_the_link_carries() {
        let warm_up = |delivery: &mut Delivery| {
            let skipped: Vec<_> = (0..30).map(|second| delivery.sample(second)).collect();
            assert_eq!(skipped, [None; 30], "warm-up");
        };

        let mut carried = Delivery::new(135_000);
        warm_up(&mut carried);
        let stalled = |second: u64| match second {
            40..44 => 40 * 121_500,
            _ => second * 121_500,
        };
        let verdicts: Vec<_> = (0..200)
            .map(|second| carried.sample(stalled(second)))
            .collect();
        assert_eq!(verdicts, [None; 200], "90% acknowledged");

        let mut slow = Delivery::new(135_000);
        warm_up(&mut slow);
        let verdicts: Vec<_> = (0..=60)
            .map(|second| slow.sample(second * 60_000))
            .collect();
        let mut expected = [None; 61];
        expected[60] = Some(60_000);
        assert_eq!(verdicts, expected, "44% acknowledged over 60 s");

        let mut outage = Delivery::new(135_000);
        warm_up(&mut outage);
        let through_outage = |second: u64| match second {
            0..50 => second * 121_500,
            50..70 => 50 * 121_500,
            _ => second * 121_500,
        };
        let verdicts: Vec<_> = (0..200)
            .map(|second| outage.sample(through_outage(second)))
            .collect();
        assert_eq!(verdicts, [None; 200], "nothing acknowledged ≠ slow");

        let reconnected: Vec<_> = (0..90).map(|second| slow.sample(second * 60_000)).collect();
        let mut expected = [None; 91];
        expected[90] = Some(60_000);
        assert_eq!(
            reconnected,
            expected[..90],
            "another socket: 30 skipped, 60 to fill"
        );
        assert_eq!(
            slow.sample(90 * 60_000),
            expected[90],
            "then judged as before"
        );
    }
}
