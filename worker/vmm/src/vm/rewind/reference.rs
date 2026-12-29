//! Offsets refer to module memory. KVM may split that range at the PCI hole.
use super::{PAGE, arch};
use anyhow::{Context, ensure};
use std::collections::{BTreeMap, BTreeSet};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

#[derive(Default)]
pub(super) struct Cache {
    pub size: usize,
    clocks: BTreeSet<u64>,
    pages: BTreeMap<u64, Box<[u8; 4096]>>,
}

impl Cache {
    pub fn sparse(
        guest: &GuestMemoryMmap,
        size: u64,
        clocks: impl Iterator<Item = u64>,
    ) -> anyhow::Result<Self> {
        let mut cache = Self {
            size: size.try_into()?,
            ..Self::default()
        };
        for address in clocks {
            let at = address & !(PAGE - 1);
            let ram = arch::ram(size);
            let part = ram
                .iter()
                .find(|p| (p.at..p.at + p.size).contains(&at))
                .context("system time page outside RAM")?;
            let offset = part.offset + (at - part.at);
            cache.clocks.insert(offset);
            cache.read(guest, offset)?;
        }
        Ok(cache)
    }

    fn read(&mut self, guest: &GuestMemoryMmap, offset: u64) -> anyhow::Result<()> {
        let ram = arch::ram(self.size as u64);
        let part = ram
            .iter()
            .find(|p| (p.offset..p.offset + p.size).contains(&offset))
            .context("reference outside RAM")?;
        let mut page = Box::new([0; 4096]);
        guest.read_slice(
            page.as_mut_slice(),
            GuestAddress(part.at + (offset - part.offset)),
        )?;
        self.pages.insert(offset, page);
        Ok(())
    }

    // A private page cannot supply its own reference. Release it this time
    // and only promote it on a later observation.
    pub fn select(&mut self, hot: &mut Vec<u64>) -> Vec<u64> {
        self.pages
            .retain(|p, _| self.clocks.contains(p) || hot.binary_search(p).is_ok());
        let mut first = Vec::new();
        hot.retain(|p| {
            if self.pages.contains_key(p) {
                true
            } else {
                first.push(*p);
                false
            }
        });
        first
    }

    pub fn learn(&mut self, guest: &GuestMemoryMmap, first: Vec<u64>) -> anyhow::Result<()> {
        for offset in first {
            self.read(guest, offset)?;
        }
        ensure!(
            self.pages.len() <= super::hot::MOST + self.clocks.len(),
            "too many marked pages"
        );
        Ok(())
    }

    pub fn page<'a>(&'a self, full: &'a [u8], offset: u64) -> anyhow::Result<&'a [u8]> {
        if full.is_empty() {
            return self
                .pages
                .get(&offset)
                .map(|p| p.as_slice())
                .context("missing frozen page");
        }
        let start = usize::try_from(offset)?;
        full.get(start..start + 4096)
            .context("reference outside RAM")
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.pages.len()
    }
}
