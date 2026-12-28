//! A single attachment's disposable disk. No path to backing writes after mark.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, RwLock, mpsc};

use super::Block;

#[cfg(test)]
mod tests;

/// Private host-only configuration window outside the guest's device config.
/// The server handling SET_CONFIG also starts and stops rings on this socket.
/// A hint in the three reserved bytes at the end of the host's 60-byte
/// block config. Never ask an unrecognised backend for an extended config:
/// a short negative reply can strand a fixed-length frontend reader.
pub const HINT: &[u8; 3] = b"MG1";
pub const OFFSET: u32 = 0x200;
pub const MAGIC: &[u8; 8] = b"MLGNDISK";
pub const STATUS: usize = 24;
pub const MARK: u8 = 1;
pub const REWIND: u8 = 2;
pub const UNMARK: u8 = 3;

pub trait Orders {
    fn status(&self) -> [u8; STATUS];
    fn order(&self, op: u8, running: usize) -> std::io::Result<()>;
}

const PAGE: u64 = 4096;
const SHARDS: usize = 64;
type Page = Box<[u8; PAGE as usize]>;
type Map = BTreeMap<u64, Option<Page>>;
type Maps = [Mutex<Map>; SHARDS];

#[derive(Debug, thiserror::Error)]
pub enum Error<E: std::fmt::Display> {
    #[error("backing disk: {0}")]
    Disk(E),
    #[error("outside disk")]
    Range,
    #[error("scratch limit reached, needs rewind")]
    Full,
    #[error("scratch lock poisoned")]
    Poison,
}

#[derive(Default)]
struct State {
    generation: u64,
    maps: Option<Box<Maps>>,
    live: bool,
}

pub struct Scratch<B> {
    disk: Arc<B>,
    state: RwLock<State>,
    cap: usize,
    used: AtomicUsize,
    full: AtomicBool,
    retired: mpsc::SyncSender<Box<Maps>>,
    #[cfg(test)]
    fault: u8,
}

impl<B: Block> Scratch<B> {
    pub fn new(disk: Arc<B>, max_pages: usize) -> std::io::Result<Self> {
        let (retired, old) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("scratch-free".into())
            .spawn(move || {
                for maps in old {
                    drop(maps);
                }
            })?;
        Ok(Self {
            disk,
            state: RwLock::default(),
            cap: max_pages,
            used: AtomicUsize::new(0),
            full: AtomicBool::new(false),
            retired,
            #[cfg(test)]
            fault: 0,
        })
    }

    pub fn pages(&self) -> usize {
        self.used.load(SeqCst)
    }
    pub fn needs_rewind(&self) -> bool {
        self.full.load(SeqCst)
    }

    fn range(&self, at: u64, len: u64) -> Result<u64, Error<B::Error>> {
        at.checked_add(len)
            .filter(|&end| end <= self.size())
            .ok_or(Error::Range)
    }

    fn shard(&self, page: u64) -> usize {
        (page / self.size().div_ceil(PAGE * SHARDS as u64).max(1)) as usize
    }

    fn change(
        &self,
        at: u64,
        len: u64,
        data: Option<&[u8]>,
        discard: bool,
    ) -> Result<(), Error<B::Error>> {
        let end = self.range(at, len)?;
        let state = self.state.read().map_err(|_| Error::Poison)?;
        let Some(maps) = &state.maps else {
            return match data {
                Some(bytes) => self.disk.write(at, bytes),
                None if discard => self.disk.discard(at, len),
                None => self.disk.write_zeroes(at, len),
            }
            .map_err(Error::Disk);
        };
        if len == 0 {
            return Ok(());
        }
        if self.needs_rewind() {
            return Err(Error::Full);
        }
        #[cfg(test)]
        match (self.fault, data) {
            (1, Some(bytes)) => return self.disk.write(at, bytes).map_err(Error::Disk),
            (5, None) => return Ok(()),
            _ => {}
        }

        // Acquire every touched range in increasing order. Reserve the whole
        // request before modifying any page, including across a shard boundary.
        let first = self.shard(at / PAGE);
        let last = self.shard((end - 1) / PAGE);
        let mut guards = maps[first..=last]
            .iter()
            .map(|m| m.lock().map_err(|_| Error::Poison))
            .collect::<Result<Vec<_>, _>>()?;
        let pages = at / PAGE..end.div_ceil(PAGE);
        let mut staged = Vec::new();
        let mut added = 0;
        for page in pages {
            let start = page * PAGE;
            let lo = at.max(start);
            let hi = end.min(start.saturating_add(PAGE));
            let old = guards[self.shard(page) - first].get(&page);
            added += usize::from(old.is_none());
            let entire = lo == start && hi - start == PAGE;
            if entire && data.is_none() {
                staged.push((page, None));
                continue;
            }
            let mut bytes = Box::new([0; PAGE as usize]);
            if !entire {
                match old {
                    Some(Some(prev)) => bytes.copy_from_slice(&prev[..]),
                    Some(None) => {}
                    None => {
                        let n = PAGE.min(self.size() - start) as usize;
                        self.disk
                            .read(start, &mut bytes[..n])
                            .map_err(Error::Disk)?;
                    }
                }
            }
            #[cfg(test)]
            if self.fault == 4 && len == 512 {
                bytes.fill(0);
            }
            let dst = &mut bytes[(lo - start) as usize..(hi - start) as usize];
            if let Some(src) = data {
                dst.copy_from_slice(&src[(lo - at) as usize..(hi - at) as usize]);
            } else {
                dst.fill(0);
            }
            staged.push((page, Some(bytes)));
        }
        if self
            .used
            .try_update(SeqCst, SeqCst, |n| {
                n.checked_add(added).filter(|&v| v <= self.cap)
            })
            .is_err()
        {
            self.full.store(true, SeqCst);
            #[cfg(test)]
            if self.fault == 8
                && let Some(bytes) = data
            {
                self.disk.write(at, bytes).map_err(Error::Disk)?;
            }
            return Err(Error::Full);
        }
        for (page, bytes) in staged {
            #[cfg(test)]
            if self.fault == 3 && page == 1 {
                continue;
            }
            guards[self.shard(page) - first].insert(page, bytes);
        }
        Ok(())
    }
}

impl<B: Block> Orders for Scratch<B> {
    fn status(&self) -> [u8; STATUS] {
        let mut value = [0; STATUS];
        if let Ok(state) = self.state.read() {
            value[..8].copy_from_slice(MAGIC);
            value[8..16].copy_from_slice(&state.generation.to_le_bytes());
            value[16] = if state.live {
                UNMARK
            } else if state.maps.is_some() {
                MARK
            } else {
                0
            };
            value[17] = u8::from(self.needs_rewind());
        }
        value
    }

    fn order(&self, op: u8, running: usize) -> std::io::Result<()> {
        use std::io::Error;
        #[cfg(test)]
        let running = if self.fault == 6 { 0 } else { running };
        if running != 0 {
            return Err(Error::other("scratch queues still active"));
        }
        let mut state = self
            .state
            .write()
            .map_err(|_| Error::other("scratch state poisoned"))?;
        let generation = state
            .generation
            .checked_add(1)
            .ok_or_else(|| Error::other("generation overflow"))?;
        match op {
            MARK if state.maps.is_none() && !state.live => {
                #[cfg(test)]
                let flush = self.fault != 9;
                #[cfg(not(test))]
                let flush = true;
                if flush {
                    self.disk.flush().map_err(|e| Error::other(e.to_string()))?;
                }
                state.maps = Some(Box::new(std::array::from_fn(|_| Mutex::default())));
            }
            REWIND if state.maps.is_some() && !state.live => {
                #[cfg(test)]
                if self.fault == 2 {
                    return Ok(());
                }
                if let Some(old) = state
                    .maps
                    .replace(Box::new(std::array::from_fn(|_| Mutex::default())))
                {
                    // A slow reaper cannot let the retired queue grow without bound.
                    if let Err(left) = self.retired.try_send(old) {
                        drop(left);
                    }
                }
                self.used.store(0, SeqCst);
                self.full.store(false, SeqCst);
            }
            UNMARK if state.maps.is_some() && !state.live && !self.needs_rewind() => {
                // Keep the private disk until this disposable attachment ends.
                // Refuse another mark instead of exposing the old backing disk.
                state.live = true;
                #[cfg(test)]
                if self.fault == 10 {
                    state.maps = None;
                }
            }
            _ => return Err(Error::other("invalid scratch transition")),
        }
        state.generation = generation;
        Ok(())
    }
}

impl<B: Block> Block for Scratch<B> {
    type Error = Error<B::Error>;
    fn size(&self) -> u64 {
        self.disk.size()
    }
    fn read(&self, at: u64, into: &mut [u8]) -> Result<(), Self::Error> {
        let end = self.range(at, into.len() as u64)?;
        let state = self.state.read().map_err(|_| Error::Poison)?;
        let Some(maps) = &state.maps else {
            return self.disk.read(at, into).map_err(Error::Disk);
        };
        let mut pos = at;
        while pos < end {
            let page = pos / PAGE;
            let start = page * PAGE;
            let hi = end.min(start.saturating_add(PAGE));
            let dst = &mut into[(pos - at) as usize..(hi - at) as usize];
            let map = maps[self.shard(page)].lock().map_err(|_| Error::Poison)?;
            match map.get(&page) {
                Some(Some(bytes)) => {
                    dst.copy_from_slice(&bytes[(pos - start) as usize..(hi - start) as usize])
                }
                Some(None) => dst.fill(0),
                None => self.disk.read(pos, dst).map_err(Error::Disk)?,
            }
            pos = hi;
        }
        Ok(())
    }
    fn write(&self, at: u64, data: &[u8]) -> Result<(), Self::Error> {
        self.change(at, data.len() as u64, Some(data), false)
    }
    fn write_zeroes(&self, at: u64, len: u64) -> Result<(), Self::Error> {
        self.change(at, len, None, false)
    }
    fn discard(&self, at: u64, len: u64) -> Result<(), Self::Error> {
        self.change(at, len, None, true)
    }
    fn flush(&self) -> Result<(), Self::Error> {
        let state = self.state.read().map_err(|_| Error::Poison)?;
        #[cfg(test)]
        if self.fault == 7 {
            return self.disk.flush().map_err(Error::Disk);
        }
        if state.maps.is_some() {
            return Ok(());
        }
        self.disk.flush().map_err(Error::Disk)
    }
    fn unpushed(&self) -> u64 {
        self.disk.unpushed()
    }
    fn given_up(error: &Self::Error) -> bool {
        matches!(error,Error::Disk(e) if B::given_up(e))
    }
    fn scratch(&self) -> Option<&dyn Orders> {
        Some(self)
    }
}
