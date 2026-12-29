//! The mark owns its history. No selection survives into the next mark.
use anyhow::{Context, ensure};
use std::cmp::Reverse;
use virtax_host_module::Pages;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use super::{PAGE, arch};

/// The most pages a mark keeps private, whatever the size of its RAM.
pub(super) const MOST: usize = 32768;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
pub enum Policy {
    All,
    Runs,
    #[default]
    Hot,
}

#[derive(Default)]
pub(super) struct History {
    pub(super) cache: super::reference::Cache,
    pub policy: Policy,
    recent: Vec<u8>,
    pub hot: Vec<u64>,
    cursor: u64,
    pub limit: usize,
    pub calls: usize,
}

impl History {
    fn select(&mut self, runs: &[Pages], total: usize) -> anyhow::Result<()> {
        // One bit per observation over the last eight returns. Classify
        // every held page before capping, including high guest addresses.
        self.recent.resize(total, 0);
        for score in &mut self.recent {
            *score <<= 1;
        }
        let mut candidates = Vec::new();
        let mut held = 0usize;
        for run in runs {
            for page in (run.from.0..run.from.0 + run.size.0).step_by(4096) {
                let score = self
                    .recent
                    .get_mut((page / PAGE) as usize)
                    .context("private page outside RAM")?;
                *score |= 1;
                held += 1;
                let freq = score.count_ones();
                if freq >= 3 {
                    candidates.push((Reverse(freq), page));
                }
            }
        }
        // Adapt to the live working set, up to 1/8 of RAM or 128 MiB. A
        // limit below what every job writes faults the rest each time.
        self.limit = held.next_power_of_two().min(total / 8).min(MOST);
        if candidates.len() > self.limit {
            candidates.select_nth_unstable(self.limit);
            candidates.truncate(self.limit);
        }
        self.hot.clear();
        self.hot
            .extend(candidates.into_iter().map(|(_, page)| page));
        self.hot.sort_unstable();

        // A retained mapping looks active even when no one writes it.
        // Rotate through it in address order, probing at most ceil(N/64)
        // each turn. A released page must be faulted again to return.
        let n = self.hot.len();
        if n > 1 {
            let start = self.hot.partition_point(|&page| page < self.cursor) % n;
            let end = (start + n.div_ceil(64)).min(n);
            self.cursor = self.hot[end - 1] + PAGE;
            self.hot.drain(start..end);
        } else if n == 1 {
            self.cursor = self.cursor.wrapping_add(1);
            if self.cursor.is_multiple_of(64) {
                self.hot.clear();
            }
        }
        self.validate()
    }

    fn validate(&self) -> anyhow::Result<()> {
        ensure!(self.hot.len() <= self.limit, "hot set exceeds cap");
        ensure!(
            self.hot.windows(2).all(|w| w[0] < w[1]),
            "duplicate or unordered hot page"
        );
        Ok(())
    }

    pub(super) fn reset(
        &mut self,
        guest: &GuestMemoryMmap,
        reference: &[u8],
        runs: &[Pages],
        quiet: bool,
        release: impl Fn(u64, u64) -> anyhow::Result<u64>,
    ) -> anyhow::Result<u64> {
        ensure!(quiet, "device active before memory restore");
        let size = if reference.is_empty() {
            self.cache.size
        } else {
            reference.len()
        };
        let mut previous = 0;
        for run in runs {
            let end = run
                .from
                .0
                .checked_add(run.size.0)
                .context("range overflow")?;
            ensure!(
                run.from.0 >= previous
                    && run.from.0.is_multiple_of(PAGE)
                    && run.size.0.is_multiple_of(PAGE)
                    && end <= size as u64,
                "invalid held range"
            );
            previous = end;
        }
        if self.policy == Policy::Hot {
            self.select(runs, size / 4096)?;
        }
        let first = if reference.is_empty() {
            self.cache.select(&mut self.hot)
        } else {
            Vec::new()
        };
        self.calls = 0;
        let mut released = 0;
        let mut copied = 0;
        let mut drop_range = |start, end| -> anyhow::Result<()> {
            if start < end {
                let count = (end - start) / PAGE;
                ensure!(
                    release(start / PAGE, count)? == count,
                    "short release at {start:#x}"
                );
                released += count;
                self.calls += 1;
            }
            Ok(())
        };
        let ram = arch::ram(size as u64);
        for run in runs {
            let mut from = run.from.0;
            let end = from + run.size.0;
            let first = self.hot.partition_point(|&p| p < from);
            for &offset in self.hot[first..].iter().take_while(|&&p| p < end) {
                drop_range(from, offset)?;
                let part = ram
                    .iter()
                    .find(|p| (p.offset..p.offset + p.size).contains(&offset))
                    .context("retained page outside RAM")?;
                let at = GuestAddress(part.at + (offset - part.offset));
                guest.write_slice(self.cache.page(reference, offset)?, at)?;
                copied += 1;
                from = offset + PAGE;
            }
            drop_range(from, end)?;
        }
        ensure!(copied == self.hot.len(), "retained page no longer private");
        self.cache.learn(guest, first)?;
        Ok(released)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod pressure;
