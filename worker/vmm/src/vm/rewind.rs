//! An in-place rewind for the fixed-size lab with read-only or scratch storage.
//! Only opt-in builds expose rewind orders.
use std::fmt::Write;
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use anyhow::{Context, ensure};
use kvm_ioctls::VmFd;
use sha2::{Digest, Sha256};
use virtax_host_module::{Control, Listed, Memory, MemoryLayerName, MemoryName, RegionName};
use vm_memory::{Bytes, GuestAddress};

use super::{Backing, Taken, Vm, arch, lock, memory::Giver, saved, vcpu::Paused};

mod disk;
pub use disk::Disk;
mod hot;
mod prove;
mod reference;
pub use hot::Policy;

const PAGE: u64 = 4096;

pub(super) struct Module {
    name: MemoryName,
    memory: Arc<Memory>,
    active: bool,
}

impl Module {
    pub(super) fn of(backing: &Backing, giver: &Giver) -> Option<Self> {
        match (backing, giver) {
            (Backing::Module(name), Giver::Release(memory)) => Some(Self {
                name: name.clone(),
                memory: memory.clone(),
                active: false,
            }),
            _ => None,
        }
    }

    fn region(&self, control: &Control, size: u64) -> anyhow::Result<Listed> {
        ensure!(self.memory.size().0 == size, "memory capacity changed");
        let listed = control
            .regions()?
            .context("the module cannot list regions")?;
        let mut found = listed
            .into_iter()
            .filter(|r| r.memory.as_ref() == Some(&self.name));
        let region = found.next().context("no region for the machine")?;
        ensure!(
            found.next().is_none() && region.size.0 == size,
            "need one fixed region"
        );
        let held = control.held()?;
        ensure!(
            held.room.0 == 0 && held.put_away.0 == 0,
            "turn off put-away before marking"
        );
        Ok(region)
    }
}

pub struct Mark {
    history: Mutex<hot::History>,
    owner: Weak<VmFd>,
    control: Control,
    region: RegionName,
    top: MemoryLayerName,
    state: saved::State,
    disk: Option<Disk>,
    time: arch::Still,
    bytes: Vec<u8>,
    pub digest: String,
    pub taken_at: Instant,
    #[cfg(feature = "testing")]
    watch: Option<GuestAddress>,
}

impl Mark {
    /// Use one release policy for this mark. Reset any previous training.
    pub fn set_policy(&mut self, policy: Policy) {
        let mut history = lock(&self.history);
        let cache = std::mem::take(&mut history.cache);
        *history = hot::History::default();
        history.cache = cache;
        history.policy = policy;
    }

    /// The lab guest publishes its completed work in this aligned word.
    #[cfg(feature = "testing")]
    pub fn watch(&mut self, gpa: u64) -> anyhow::Result<u64> {
        ensure!(gpa.is_multiple_of(8), "unaligned counter");
        let ram = arch::ram(self.bytes.len() as u64);
        let part = ram
            .iter()
            .find(|p| (p.at..p.at + p.size).contains(&gpa))
            .context("counter outside RAM")?;
        let offset = usize::try_from(part.offset + (gpa - part.at))?;
        let value = u64::from_le_bytes(self.bytes[offset..offset + 8].try_into()?);
        self.watch = Some(GuestAddress(gpa));
        Ok(value)
    }

    pub(crate) fn id(&self) -> String {
        self.top.to_string()
    }
}

pub struct Report {
    pub steps: Taken,
    pub released: u64,
    pub retained: usize,
    pub limit: usize,
    pub calls: usize,
    #[cfg(feature = "testing")]
    pub progress: Option<u64>,
    pub digest: String,
}

/// A single, explicit negative control in the isolated lab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    None,
    Page,
    Release,
    Still,
    Offset,
    Register,
    WallClock,
    #[cfg(feature = "testing")]
    ClockByte,
    Translations,
    Adjust,
    Capture,
    Port,
    Held,
    Queue,
    Ioapic,
    Serial,
    Early,
    Half,
    Msr,
    Xsave,
}

impl Vm {
    pub(super) fn unmarked(&self) -> std::io::Result<()> {
        if self.module.as_ref().is_some_and(|module| module.active) {
            return Err(std::io::Error::other("the machine has a rewind mark"));
        }
        Ok(())
    }

    fn lab_memory(&self) -> anyhow::Result<&Module> {
        ensure!(
            self.kernel
                && (1..=2).contains(&self.room.cpus)
                && self.processors.present().iter().all(|p| *p)
                && self.room.memory == 0,
            "need one or two fixed CPUs and fixed RAM"
        );
        self.module
            .as_ref()
            .context("rewind needs module-backed RAM")
    }

    /// Observe the actual park barrier without requesting another pause.
    pub fn is_parked(&self) -> bool {
        self.processors.parked()
    }

    fn parked(&self) -> anyhow::Result<()> {
        ensure!(self.pause() == Paused::Whole, "a processor has ended");
        ensure!(lock(&self.still).is_some(), "cannot read the pause clock");
        Ok(())
    }

    fn digest(&self) -> anyhow::Result<String> {
        // Read the live mappings, including any page cached before release.
        let mut hash = Sha256::new();
        let mut buf = vec![0; 1 << 20];
        for stretch in arch::ram(self.size) {
            let mut offset = 0;
            while offset < stretch.size {
                let n = usize::try_from((stretch.size - offset).min(buf.len() as u64))?;
                self.maker
                    .guest
                    .read_slice(&mut buf[..n], GuestAddress(stretch.at + offset))?;
                hash.update(&buf[..n]);
                offset += n as u64;
            }
        }
        let mut hex = String::new();
        for byte in hash.finalize() {
            write!(hex, "{byte:02x}")?;
        }
        Ok(hex)
    }

    /// The caller owns the module's control plane for the entire mark.
    /// No background captures, swaps or topology changes are allowed.
    pub fn mark(&mut self) -> anyhow::Result<Mark> {
        self.mark_with(Fault::None)
    }

    pub fn fallen(&self) -> Option<(super::Ending, &'static str)> {
        self.processors.fallen(false)
    }

    pub fn mark_with(&mut self, fault: Fault) -> anyhow::Result<Mark> {
        self.mark_before(fault, || Ok(()))
    }

    pub fn mark_before(
        &mut self,
        fault: Fault,
        publish: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<Mark> {
        self.mark_configured(true, fault, publish)
    }

    pub(crate) fn mark_configured(
        &mut self,
        prove: bool,
        fault: Fault,
        publish: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<Mark> {
        self.unmarked()?;
        self.lab_memory()?;
        let control = Control::open()?;
        ensure!(!self.is_parked(), "cannot mark a paused machine");
        self.module.as_mut().context("no memory")?.active = true;
        let mut ordered = false;
        let result = self.capture(control, prove, fault, &mut ordered, publish);
        // An order can have reached storage even if its answer was lost.
        // Never resume a writable machine with an ambiguous disk boundary.
        if result.is_err() && !ordered {
            self.module.as_mut().context("no memory")?.active = false;
            if self.is_parked() {
                self.resume().map_err(|lost| {
                    anyhow::anyhow!("mark failed and devices are unavailable: {lost:?}")
                })?;
            }
        }
        result
    }

    fn capture(
        &mut self,
        control: Control,
        prove: bool,
        fault: Fault,
        ordered: &mut bool,
        publish: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<Mark> {
        self.parked()?;
        let (state, _) = self.save_timed()?;
        ensure!(
            fault != Fault::Capture,
            "injected capture failure after device quiesce"
        );
        let mut disk = None;
        for device in &state.devices {
            match device.kind() {
                saved::Kind::Block => {
                    let features = device
                        .transport
                        .as_ref()
                        .context("no block transport")?
                        .driver_features;
                    if features & (1 << 5) == 0 {
                        ensure!(
                            disk.is_none(),
                            "only one writable scratch volume is supported"
                        );
                        disk = Some(lock(&self.root).scratch(device.slot)?);
                    }
                }
                saved::Kind::Net => anyhow::bail!("rewind needs isolated networking"),
                _ => {}
            }
        }
        let module = self.lab_memory()?;
        if let Some(disk) = &disk {
            disk.probe()?;
        }
        let before = module.region(&control, self.size)?;
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let top = MemoryLayerName::try_from(format!("rewind-{}-{id}", std::process::id()))?;
        let mut bytes = Vec::new();
        let mut digest = String::new();
        let mut history = hot::History::default();
        if prove {
            bytes.resize(self.size.try_into()?, 0);
            for part in arch::ram(self.size) {
                let start = usize::try_from(part.offset)?;
                self.maker.guest.read_slice(
                    &mut bytes[start..start + usize::try_from(part.size)?],
                    GuestAddress(part.at),
                )?;
            }
            for byte in Sha256::digest(&bytes) {
                write!(digest, "{byte:02x}")?;
            }
        } else {
            let clocks = state
                .processors
                .iter()
                .flat_map(|cpu| &cpu.msrs)
                .filter(|m| matches!(m.index, 0x12 | 0x4b56_4d01) && m.data & 1 != 0)
                .map(|m| m.data);
            history.cache = reference::Cache::sparse(&self.maker.guest, self.size, clocks)?;
        }
        let frozen = control.freeze(&before.region, &top)??;
        ensure!(frozen.chain.own == top, "wrong writable layer after freeze");
        if let Some(disk) = &disk {
            disk.mark(ordered)?;
        }
        publish()?;
        // Exclude capture, hashing and freeze from the first run too.
        // Leave the pause clock available for rollback until thaw succeeds.
        {
            let still = lock(&self.still);
            self.arm(still.as_ref().context("no saved clock")?, None, Fault::None)?;
        }
        self.thaw()
            .map_err(|lost| anyhow::anyhow!("lost devices: {lost:?}"))?;
        let time = lock(&self.still).take().context("no saved clock")?;
        let mark = Mark {
            history: Mutex::new(history),
            owner: Arc::downgrade(&self.vm),
            control,
            region: before.region,
            top,
            state,
            disk,
            time,
            digest,
            bytes,
            taken_at: Instant::now(),
            #[cfg(feature = "testing")]
            watch: None,
        };
        self.processors.watch_endings(true, fault == Fault::Port)?;
        self.run();
        Ok(mark)
    }

    /// Release the right to rewind. Frozen layers remain part of the live
    /// region until it is removed, so writes made after the mark survive.
    pub fn unmark(&mut self, mark: &Mark) -> anyhow::Result<()> {
        ensure!(
            !self.is_parked(),
            "cannot discard a mark on a parked machine"
        );
        let module = self.lab_memory()?;
        ensure!(
            module.active
                && mark.owner.ptr_eq(&Arc::downgrade(&self.vm))
                && module.region(&mark.control, self.size)?.own == mark.top,
            "stale mark"
        );
        if let Some(disk) = &mark.disk {
            ensure!(self.fallen().is_none(), "cannot unmark a fallen machine");
            self.parked()?;
            ensure!(self.fallen().is_none(), "cannot unmark a fallen machine");
            lock(&self.root).quiesce()?;
            disk.unmark()?;
        }
        self.processors.watch_endings(false, false)?;
        self.module.as_mut().context("no memory")?.active = false;
        if mark.disk.is_some() {
            self.resume()
                .map_err(|lost| anyhow::anyhow!("unmark lost {lost:?}"))?;
        }
        Ok(())
    }

    fn arm(
        &self,
        time: &arch::Still,
        stale: Option<arch::Still>,
        fault: Fault,
    ) -> anyhow::Result<()> {
        self.with_vcpus(|vm, cpus| arch::rewind::clocks(vm, cpus, time, stale, fault))
    }

    fn devices(&self, mark: &Mark, fault: Fault) -> anyhow::Result<()> {
        let saved = &mark.state;
        let legacy = saved.legacy.as_ref().context("no legacy state")?;
        let chips = saved.chips.as_ref().context("no controllers")?;
        {
            let mut root = lock(&self.root);
            if fault == Fault::Queue {
                let mut bad = saved.clone();
                let q = bad
                    .devices
                    .iter_mut()
                    .filter_map(|d| d.transport.as_mut())
                    .flat_map(|t| &mut t.queues)
                    .find_map(|q| q.position.as_mut())
                    .context("no active queue")?;
                q.next_avail ^= 1;
                root.stage(&bad, false)?;
            } else {
                root.stage(saved, fault == Fault::Held)?;
            }
            root.set_address(legacy.pci_address);
        }
        {
            let mut rtc = lock(&self.clock);
            rtc.set_index(u8::try_from(legacy.clock_index)?);
            rtc.set_setting(legacy.clock_setting);
        }
        lock(&self.timer).set_count(legacy.timer);
        if fault == Fault::Serial {
            // Make the abandoned FIFO observably different even on a quiet console.
            self.type_in(b"!");
        } else {
            *lock(&self.serial) = super::serial::Port::restore(
                legacy.serial.as_ref().context("no serial state")?,
                self.port.0.try_clone()?,
                self.port.1.clone(),
            )?;
        }
        if fault == Fault::Ioapic {
            use zerocopy::FromBytes;
            // Select a different redirection register in the discarded state.
            let mut old = chips.irqchips[2].clone();
            old[16] ^= 1;
            self.vm.set_irqchip(
                &kvm_bindings::kvm_irqchip::read_from_bytes(&old)
                    .map_err(|_| anyhow::anyhow!("bad chip size"))?,
            )?;
        }
        arch::restore_interrupts(&self.vm, chips, fault == Fault::Ioapic)
    }

    pub fn rewind(&mut self, mark: &Mark) -> anyhow::Result<Report> {
        self.rewind_with(mark, Fault::None)
    }

    /// Any error after parking is terminal. Do not resume a partial restore.
    pub fn rewind_with(&mut self, mark: &Mark, fault: Fault) -> anyhow::Result<Report> {
        self.rewind_checked(mark, fault, true)
    }

    pub fn rewind_checked(
        &mut self,
        mark: &Mark,
        fault: Fault,
        full: bool,
    ) -> anyhow::Result<Report> {
        self.restore_mark(mark, fault, full, |_, limited| {
            ensure!(!limited, "scratch page limit reached");
            Ok(())
        })
    }

    /// The host can consume the previous record and publish its successor
    /// here, after validation but while all processors are still stopped.
    pub fn rewind_before(
        &mut self,
        mark: &Mark,
        full: bool,
        publish: impl FnOnce(bool) -> anyhow::Result<()>,
    ) -> anyhow::Result<Report> {
        self.restore_mark(mark, Fault::None, full, |fell, limited| {
            ensure!(!limited, "scratch page limit reached");
            publish(fell)
        })
    }

    pub(crate) fn rewind_job(
        &mut self,
        mark: &Mark,
        full: bool,
        publish: impl FnOnce(bool, bool) -> anyhow::Result<()>,
    ) -> anyhow::Result<Report> {
        self.restore_mark(mark, Fault::None, full, publish)
    }

    fn restore_mark(
        &mut self,
        mark: &Mark,
        fault: Fault,
        full: bool,
        publish: impl FnOnce(bool, bool) -> anyhow::Result<()>,
    ) -> anyhow::Result<Report> {
        ensure!(
            self.lab_memory()?.active && mark.owner.ptr_eq(&Arc::downgrade(&self.vm)),
            "stale mark"
        );
        ensure!(
            !self.is_parked() || self.fallen().is_some(),
            "previous operation left the machine parked"
        );
        ensure!(
            !full || !mark.bytes.is_empty(),
            "full verification requires a mark made with --prove"
        );
        let mut steps = Taken::new();
        let mut last = Instant::now();
        let mut step = |name: &str| {
            steps.push((name.to_owned(), last.elapsed().as_micros()));
            last = Instant::now();
        };
        let module = self.lab_memory()?;
        self.parked()?;
        let fell = self.processors.fallen(true).is_some();
        step("pause");
        lock(&self.root).quiesce()?;
        step("quiesce");
        let region = module.region(&mark.control, self.size)?;
        ensure!(
            mark.owner.ptr_eq(&Arc::downgrade(&self.vm))
                && region.region == mark.region
                && region.own == mark.top,
            "stale mark"
        );
        #[cfg(feature = "testing")]
        let progress = mark
            .watch
            .map(|at| self.maker.guest.read_obj::<u64>(at))
            .transpose()?;
        step("validate");
        let mut limited = false;
        if let Some(disk) = &mark.disk {
            if let Err(error) = disk.rewind() {
                error.downcast::<disk::Full>()?;
                limited = true;
            }
            step("disk");
        }
        let pages = self.size / PAGE;
        let release = |first, count| {
            module
                .memory
                .release(first, count)
                .context("cannot release guest memory")
        };
        let mut history = lock(&mark.history);
        history.calls = 1;
        let released = match fault {
            Fault::Page => {
                let runs = mark.control.holds(&mark.top)??;
                let skip = runs.first().context("no held page to skip")?.from.0 / PAGE;
                release(0, skip)? + release(skip + 1, pages - skip - 1)?
            }
            Fault::Half => {
                let runs = mark.control.holds(&mark.top)??;
                let total: u64 = runs.iter().map(|r| r.size.0 / PAGE).sum();
                ensure!(total >= 2, "need at least two private pages");
                let mut left = total / 2;
                for run in runs {
                    let count = left.min(run.size.0 / PAGE);
                    ensure!(
                        release(run.from.0 / PAGE, count)? == count,
                        "partial release count differs"
                    );
                    left -= count;
                    if left == 0 {
                        break;
                    }
                }
                let retained: u64 = mark
                    .control
                    .holds(&mark.top)??
                    .iter()
                    .map(|r| r.size.0 / PAGE)
                    .sum();
                ensure!(
                    retained == total - total / 2,
                    "wrong number left after half release"
                );
                println!("HALF held={total} retained={retained}");
                release(1, u64::MAX)?
            }
            Fault::Release => release(1, u64::MAX)?,
            _ if history.policy != Policy::All => {
                let runs = mark.control.holds(&mark.top)??;
                let quiet = lock(&self.root).quiet();
                history.reset(&self.maker.guest, &mark.bytes, &runs, quiet, release)?
            }
            _ => release(0, pages)?,
        };
        step("release");
        if fault == Fault::Early {
            self.thaw()
                .map_err(|lost| anyhow::anyhow!("lost: {lost:?}"))?;
        }
        ensure!(lock(&self.root).quiet(), "device active before RAM proof");
        let digest = if full {
            prove::ram(self, mark, "release")?
        } else {
            String::new()
        };
        let hot = &history.hot;
        if hot.is_empty() {
            ensure!(
                mark.control.holds(&mark.top)??.is_empty(),
                "writable pages remain after release"
            );
        } else {
            prove::ownership(self, mark, &history, false)?;
        }
        step("hash");
        self.devices(mark, fault)?;
        prove::devices(self, &mark.state)?;
        step("devices");
        self.processors.restore(&mark.state.processors, fault)?;
        step("processor");
        self.with_vcpus(|_, cpus| {
            for (i, (cpu, saved)) in cpus.iter().zip(&mark.state.processors).enumerate() {
                prove::processor(cpu, saved).with_context(|| format!("checking processor {i}"))?;
            }
            Ok(())
        })?;
        #[cfg(feature = "testing")]
        if fault == Fault::ClockByte {
            let gpa = mark.state.processors[0]
                .msrs
                .iter()
                .find(|m| m.index == 0x4b56_4d01 && m.data & 1 != 0)
                .context("system clock disabled")?
                .data
                & !1;
            let at = GuestAddress(gpa);
            let old = self.maker.guest.read_obj::<u8>(at)?;
            self.maker.guest.write_obj(old ^ 1, at)?;
        }
        prove::ownership(self, mark, &history, true)?;
        if full {
            prove::ram(self, mark, "processor restore")?;
        }
        step("check");
        let (retained, limit, calls) = (hot.len(), history.limit, history.calls);
        drop(history);
        publish(fell, limited)?;
        if fault != Fault::Still {
            *lock(&self.still) = None;
        }
        let stale = lock(&self.still).take();
        self.arm(&mark.time, stale, fault)?;
        step("clocks");
        self.thaw()
            .map_err(|lost| anyhow::anyhow!("lost devices: {lost:?}"))?;
        self.run();
        step("resume");
        Ok(Report {
            steps,
            released,
            retained,
            limit,
            calls,
            #[cfg(feature = "testing")]
            progress,
            digest,
        })
    }
}
