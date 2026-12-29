//! One sealed file outside guest RAM. A port exit can only notify the
//! coordinator. Parking the CPU from its own exit handler would deadlock.
use std::fs::File;
use std::os::fd::AsRawFd;
use std::sync::{
    Arc,
    mpsc::{self, Receiver, SyncSender},
};
use std::thread::{self, ThreadId};

use anyhow::{Context, ensure};
use vm_memory::{FileOffset, GuestMemoryBackend, mmap::MmapRegion};

use super::{How, Setup, Vm, arch, bus, vcpu::Wanted};

pub(super) type Sender = SyncSender<Event>;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Kind {
    Mark,
    Result,
    Invalid,
    Fall,
}

#[derive(Debug)]
pub struct Event {
    pub kind: Kind,
    source: ThreadId,
}
impl Event {
    pub fn coordinator(&self) -> anyhow::Result<()> {
        ensure!(
            self.source != thread::current().id(),
            "processor cannot rewind itself"
        );
        Ok(())
    }
}

pub(crate) fn signal(sender: &Sender, kind: Kind) {
    // The queue holds more than one event so a duplicate remains visible
    // even when a guest floods the port. Fall state is also latched by Gate.
    let _ = sender.try_send(Event {
        kind,
        source: thread::current().id(),
    });
}
struct Bell(Sender);
impl bus::Device for Bell {
    fn read(&mut self, _: u64, data: &mut [u8]) {
        data.fill(0xff)
    }
    fn write(&mut self, _: u64, data: &[u8]) {
        signal(
            &self.0,
            match data {
                b"M" => Kind::Mark,
                b"B" => Kind::Result,
                _ => Kind::Invalid,
            },
        );
    }
}

fn mapping(file: File) -> anyhow::Result<MmapRegion<()>> {
    let seals = libc::F_SEAL_GROW | libc::F_SEAL_SHRINK;
    // SAFETY: a query that takes no pointer, on a live descriptor.
    let got = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
    ensure!(got >= 0 && got & seals == seals, "unsealed notebook");
    ensure!(
        file.metadata()?.len() == arch::NOTEBOOK_SIZE,
        "wrong notebook size"
    );
    Ok(MmapRegion::from_file(
        FileOffset::new(file, 0),
        arch::NOTEBOOK_SIZE as usize,
    )?)
}

impl Vm {
    /// Only the local opt-in controller supplies this descriptor. The
    /// notebook never enters GuestMemoryMmap, vhost or the module chain.
    pub fn start_notebook(setup: Setup<'_>, file: File) -> anyhow::Result<(Self, Receiver<Event>)> {
        Self::with_book(Self::prepare_boot(setup)?, How::Booted, file)
    }

    pub(crate) fn carry_notebook(
        setup: Setup<'_>,
        state: &super::saved::State,
        file: File,
    ) -> anyhow::Result<(Self, Receiver<Event>)> {
        Self::with_book(Self::prepare_carried(setup, state)?, How::Carried, file)
    }

    fn with_book(
        mut built: super::Built,
        how: How,
        file: File,
    ) -> anyhow::Result<(Self, Receiver<Event>)> {
        let memory = mapping(file)?;
        // Leave the optional assets slot free even without a pmem device.
        let slot = u32::try_from(built.guest.iter().count() + 1)?;
        let entry = kvm_bindings::kvm_userspace_memory_region {
            slot,
            flags: 0,
            guest_phys_addr: arch::NOTEBOOK,
            memory_size: arch::NOTEBOOK_SIZE,
            userspace_addr: memory.as_ptr().addr() as u64,
        };
        let (tx, rx) = mpsc::sync_channel(8);
        built
            .gate
            .events
            .set(tx.clone())
            .map_err(|_| anyhow::anyhow!("second notebook"))?;
        let buses = Arc::get_mut(&mut built.buses).context("processors already started")?;
        buses
            .ports
            .insert(arch::BELL.into(), 1, bus::shared(Bell(tx)));
        // SAFETY: this disjoint mapping outlives the processors and the VM fd.
        // On error finish drops the partially constructed VM first.
        unsafe {
            built.vm.set_user_memory_region(entry)?;
        }
        let mut vm = built.finish(Wanted::Run, how)?;
        vm._notebook = Some(memory);
        Ok((vm, rx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::bus::Device;
    #[test]
    fn the_exit_thread_cannot_coordinate_its_own_rewind() {
        let (tx, rx) = mpsc::sync_channel(2);
        let mut port = Bell(tx);
        port.write(0, b"B");
        let event = rx.recv().unwrap();
        assert!(event.coordinator().is_err());
        thread::spawn(move || event.coordinator())
            .join()
            .unwrap()
            .unwrap();
    }
    #[test]
    fn only_the_gate_can_signal_a_fall() {
        let (tx, rx) = mpsc::sync_channel(2);
        let mut port = Bell(tx.clone());
        for byte in 0..=u8::MAX {
            port.write(0, &[byte]);
            let expected = match byte {
                b'M' => Kind::Mark,
                b'B' => Kind::Result,
                _ => Kind::Invalid,
            };
            assert_eq!(rx.try_recv().unwrap().kind, expected);
        }
        port.write(0, b"BB");
        assert_eq!(rx.try_recv().unwrap().kind, Kind::Invalid);
        signal(&tx, Kind::Fall);
        assert_eq!(rx.try_recv().unwrap().kind, Kind::Fall);
    }

    #[test]
    fn notebook_is_in_neither_ram_nor_the_pci_windows() {
        for size in [512 << 20, 4 << 30, 64 << 30] {
            for stretch in arch::ram(size) {
                assert!(
                    stretch.at + stretch.size <= arch::NOTEBOOK
                        || stretch.at >= arch::NOTEBOOK + arch::NOTEBOOK_SIZE
                );
            }
        }
        let ordinary = tempfile::tempfile().unwrap();
        ordinary.set_len(arch::NOTEBOOK_SIZE).unwrap();
        assert!(mapping(ordinary).is_err());
        // SAFETY: constant descriptor name. A new file is owned below.
        let fd = unsafe {
            libc::memfd_create(
                c"test-book".as_ptr(),
                libc::MFD_ALLOW_SEALING | libc::MFD_CLOEXEC,
            )
        };
        assert!(fd >= 0);
        use std::os::fd::FromRawFd;
        // SAFETY: new fd from memfd_create.
        let file = unsafe { File::from_raw_fd(fd) };
        file.set_len(arch::NOTEBOOK_SIZE).unwrap();
        assert_eq!(
            // SAFETY: integer seals on the test descriptor.
            unsafe {
                libc::fcntl(
                    fd,
                    libc::F_ADD_SEALS,
                    libc::F_SEAL_GROW | libc::F_SEAL_SHRINK,
                )
            },
            0
        );
        assert!(mapping(file).is_ok());
    }
}
