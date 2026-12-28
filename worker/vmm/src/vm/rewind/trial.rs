//! Opt-in lab comparison. No persistent policy or kernel changes.
use std::collections::BTreeSet;

use anyhow::{Context, ensure};
use vm_memory::{Bytes, GuestAddress};

use super::{Mark, PAGE, Vm, arch};

const LIMIT: usize = 256;

#[derive(Default)]
pub struct Trial {
    keep: bool,
    samples: usize,
    candidates: BTreeSet<u64>,
    hot: Vec<u64>,
    pub calls: usize,
}

impl Trial {
    pub fn new(keep: bool) -> Self {
        Self {
            keep,
            ..Self::default()
        }
    }

    pub fn retained(&self) -> usize {
        self.hot.len()
    }

    fn learn(&mut self, pages: impl Iterator<Item = u64>) {
        // Drop the set periodically. A retained page stays private even
        // when the guest never writes it again.
        if self.samples == 64 {
            self.samples = 0;
            self.hot.clear();
            self.candidates.clear();
            return;
        }
        self.samples += 1;
        if self.samples <= 3 {
            if self.samples == 1 {
                self.candidates.extend(pages.take(LIMIT));
            } else {
                self.candidates = pages
                    .filter(|offset| self.candidates.contains(offset))
                    .collect();
            }
            if self.samples == 3 {
                self.hot.extend(self.candidates.iter().copied());
            }
        }
    }

    pub(super) fn hot(&self) -> &[u64] {
        &self.hot
    }

    pub(super) fn reset(
        &mut self,
        vm: &Vm,
        mark: &Mark,
        release: impl Fn(u64, u64) -> anyhow::Result<u64>,
    ) -> anyhow::Result<u64> {
        let runs = mark.control.holds(&mark.top)??;
        if self.keep {
            self.learn(
                runs.iter()
                    .flat_map(|run| (run.from.0..run.from.0 + run.size.0).step_by(4096)),
            );
        }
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
        let ram = arch::ram(vm.size);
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
                let i = usize::try_from(offset)?;
                vm.maker.guest.write_slice(&mark.bytes[i..i + 4096], at)?;
                copied += 1;
                from = offset + PAGE;
            }
            drop_range(from, end)?;
        }
        ensure!(copied == self.hot.len(), "retained page no longer private");
        Ok(released)
    }
}

#[test]
fn the_retained_set_is_bounded_and_relearned() {
    let mut trial = Trial::new(true);
    trial.learn(0..500);
    trial.learn(1..500);
    assert_eq!(trial.retained(), 0);
    trial.learn(2..500);
    assert_eq!(trial.hot(), &(2..256).collect::<Vec<_>>());
    for _ in 3..=64 {
        trial.learn(400..410);
    }
    assert!(trial.hot().is_empty());
    for _ in 0..3 {
        trial.learn(400..410);
    }
    assert_eq!(trial.retained(), 10);
}
