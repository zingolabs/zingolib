#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FitBounds {
    fits: usize,
    exceeds: usize,
}

impl FitBounds {
    pub(crate) fn below(exceeds: usize) -> Self {
        FitBounds { fits: 0, exceeds }
    }

    pub(crate) fn next_trial(self) -> Option<usize> {
        let gap = self.exceeds.saturating_sub(self.fits);
        (gap > 1).then_some(self.fits + gap / 2)
    }

    pub(crate) fn with_fitting(self, trial: usize) -> Self {
        FitBounds {
            fits: self.fits.max(trial),
            ..self
        }
    }

    pub(crate) fn with_exceeding(self, trial: usize) -> Self {
        FitBounds {
            exceeds: self.exceeds.min(trial),
            ..self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::FitBounds;

    fn search(offered: usize, capacity: usize) -> (usize, u32) {
        let mut bounds = FitBounds::below(offered);
        let mut trials = 0;
        while let Some(trial) = bounds.next_trial() {
            trials += 1;
            bounds = if trial <= capacity {
                bounds.with_fitting(trial)
            } else {
                bounds.with_exceeding(trial)
            };
        }
        (bounds.fits, trials)
    }

    #[test]
    fn the_search_finds_every_capacity_below_the_offer() {
        const LARGEST_OFFER: usize = 200;
        for offered in 1..=LARGEST_OFFER {
            for capacity in 0..offered {
                assert_eq!(search(offered, capacity).0, capacity, "offered {offered}");
            }
        }
    }

    #[test]
    fn the_search_ends_within_the_bits_of_a_count() {
        for capacity in [0, 1, usize::MAX / 2, usize::MAX - 1] {
            let (found, trials) = search(usize::MAX, capacity);
            assert_eq!(found, capacity);
            assert!(trials <= usize::BITS, "{trials}");
        }
    }

    #[test]
    fn crossed_bounds_end_the_search() {
        let crossed = FitBounds::below(1).with_fitting(5).with_exceeding(0);
        assert_eq!(crossed.next_trial(), None);
        assert_eq!(FitBounds::below(0).next_trial(), None);
    }
}
