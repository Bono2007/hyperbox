//! How many equal changes go to the server in one call (`MailSource::apply_all`). The queue does
//! not know if a source sends one request for a group or one for each Message: 1,000 single
//! requests would hold up a Folder that opens for minutes. So it learns from each group.

use std::time::Duration;

/// The most in the second group. The first one is a single change: an IMAP move can need a second.
const SECOND: usize = 5;
pub(crate) const LARGEST: usize = 1000;
/// A full group in less than this time makes the next one larger ([`GROWTH`]).
const FAST: Duration = Duration::from_millis(500);
/// A group that takes longer than this makes the next one half as large.
const SLOW: Duration = Duration::from_secs(1);
const GROWTH: usize = 4;

/// The size of the next group of an Account, in memory only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pace {
    size: usize,
    /// No group told anything yet.
    new: bool,
    /// The time that one change of the last full group needed, with its place in the queue file.
    each: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            size: 1,
            new: true,
            each: Duration::ZERO,
        }
    }
}

impl Pace {
    /// The most changes for a group that has this time.
    pub fn limit(&self, left: Duration) -> usize {
        if self.each.is_zero() {
            return self.size;
        }
        let fit = left.as_nanos().div_ceil(self.each.as_nanos());
        usize::try_from(fit).unwrap_or(LARGEST).clamp(1, self.size)
    }

    /// A group of `sent` changes, of the `limit` that it could have, ended well after `server` at
    /// the server and `whole` with its end in the queue file. A group with room left, or one that
    /// `failed`, says little, unless it was slow: no connection is a fast answer too.
    pub fn learn(
        &mut self,
        limit: usize,
        sent: usize,
        failed: bool,
        server: Duration,
        whole: Duration,
    ) {
        let slow = server > SLOW;
        if (sent < limit || failed) && !slow {
            return;
        }
        self.each = whole / u32::try_from(sent).unwrap_or(1).max(1);
        if std::mem::take(&mut self.new) {
            let fit = FAST.as_nanos() / server.as_nanos().max(1);
            self.size = usize::try_from(fit).unwrap_or(SECOND).clamp(1, SECOND);
        } else if slow {
            self.size = (self.size / 2).max(1);
        } else if server < FAST && sent >= self.size {
            self.size = (self.size * GROWTH).min(LARGEST);
        }
    }

    /// The server failed a group of `sent` changes as a whole.
    pub fn halve(&mut self, sent: usize) {
        self.size = (sent / 2).max(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLICE: Duration = Duration::from_secs(2);

    /// The groups of `slices` slices, when the server needs `request` for each request and
    /// `change` for each change.
    fn groups(request: Duration, change: Duration, slices: usize) -> Vec<Vec<usize>> {
        let mut pace = Pace::default();
        let slice = |_| {
            let mut sizes = Vec::new();
            let mut spent = Duration::ZERO;
            while spent < SLICE && sizes.len() < 20 {
                let limit = pace.limit(SLICE - spent);
                let took = request + change * limit as u32;
                pace.learn(limit, limit, false, took, took);
                spent += took;
                sizes.push(limit);
            }
            sizes
        };
        (0..slices).map(slice).collect()
    }

    #[test]
    fn a_source_with_group_requests_gets_large_groups() {
        let sizes = groups(Duration::from_millis(200), Duration::ZERO, 2).concat();
        assert_eq!(sizes[..6], [1, 2, 8, 32, 128, 512]);
        assert!(sizes[6..].iter().all(|size| *size >= 500), "{sizes:?}");
    }

    #[test]
    fn single_requests_never_fill_more_than_a_slice() {
        for ms in [1, 3, 10, 50, 100, 200, 400, 900, 3000] {
            let change = Duration::from_millis(ms);
            for sizes in groups(Duration::ZERO, change, 20) {
                let took = change * sizes.iter().sum::<usize>() as u32;
                // A change that started ends.
                assert!(took < SLICE + change, "{ms} ms: {sizes:?}");
            }
        }
    }

    #[test]
    fn a_small_group_teaches_nothing_and_a_failed_one_halves() {
        let mut pace = Pace::default();
        let ms = Duration::from_millis;
        pace.learn(1, 1, true, ms(1), ms(1));
        assert_eq!(pace, Pace::default());
        pace.learn(1, 1, false, ms(10), ms(10));
        assert_eq!(pace.limit(SLICE), 5);
        let before = pace;
        pace.learn(5, 1, false, ms(300), ms(300));
        pace.learn(5, 5, true, ms(1), ms(1));
        assert_eq!(pace, before);
        pace.halve(5);
        assert_eq!(pace.limit(SLICE), 2);
        pace.halve(1);
        assert_eq!(pace.limit(SLICE), 1);
    }
}
