//! An in-place rewind for the single-processor, read-only disk lab.
//! The test feature keeps this out of workers with live device queues.
use std::fmt::Write;
use std::sync::{Arc, Weak};
use std::time::Instant;

use anyhow::{Context, ensure};
use kvm_ioctls::VmFd;
use sha2::{Digest, Sha256};
use virtax_host_module::{Control, Listed, Memory, MemoryLayerName, MemoryName, RegionName};
use vm_memory::{Bytes, GuestAddress};

use super::{Backing, Taken, Vm, arch, lock, memory::Giver, saved, vcpu::Paused};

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
    owner: Weak<VmFd>,
    control: Control,
    region: RegionName,
    top: MemoryLayerName,
    state: saved::State,
    time: arch::Still,
    pub digest: String,
    pub taken_at: Instant,
}

pub struct Report {
    pub steps: Taken,
    pub released: u64,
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
    Translations,
    Adjust,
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
            self.kernel && self.room.cpus == 1 && self.room.memory == 0,
            "need one fixed CPU and fixed RAM"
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
        self.unmarked()?;
        self.lab_memory()?;
        let control = Control::open()?;
        // Only the guarded run path can leave a pause from here on. A
        // failure while marking or restoring must not be resumed by mistake.
        self.module.as_mut().context("no memory")?.active = true;
        self.parked()?;
        let (state, _) = self.save_timed()?;
        let module = self.lab_memory()?;
        let time = lock(&self.still).take().context("no saved clock")?;
        let before = module.region(&control, self.size)?;
        let top =
            MemoryLayerName::try_from(format!("rewind-{}-{}", std::process::id(), before.region))?;
        let frozen = control.freeze(&before.region, &top)??;
        ensure!(frozen.chain.own == top, "wrong writable layer after freeze");
        let mark = Mark {
            owner: Arc::downgrade(&self.vm),
            control,
            region: before.region,
            top,
            state,
            time,
            digest: self.digest()?,
            taken_at: Instant::now(),
        };
        // No host-time notification. Keep the mark's offset for the first run.
        self.thaw()
            .map_err(|lost| anyhow::anyhow!("lost devices: {lost:?}"))?;
        self.run();
        Ok(mark)
    }

    pub fn rewind(&mut self, mark: &Mark) -> anyhow::Result<Report> {
        self.rewind_with(mark, Fault::None)
    }

    /// Any error after parking is terminal. Do not resume a partial restore.
    pub fn rewind_with(&mut self, mark: &Mark, fault: Fault) -> anyhow::Result<Report> {
        ensure!(
            !self.is_parked(),
            "previous operation left the machine parked"
        );
        let mut steps = Taken::new();
        let mut last = Instant::now();
        let mut step = |name: &str| {
            steps.push((name.to_owned(), last.elapsed().as_micros()));
            last = Instant::now();
        };
        let module = self.lab_memory()?;
        self.parked()?;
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
        step("validate");
        let pages = self.size / PAGE;
        let release = |first, count| {
            module
                .memory
                .release(first, count)
                .context("cannot release guest memory")
        };
        let released = match fault {
            Fault::Page => {
                let runs = mark.control.holds(&mark.top)??;
                let skip = runs.first().context("no held page to skip")?.from.0 / PAGE;
                release(0, skip)? + release(skip + 1, pages - skip - 1)?
            }
            Fault::Release => release(1, u64::MAX)?,
            _ => release(0, pages)?,
        };
        step("release");
        let digest = self.digest()?;
        ensure!(
            digest == mark.digest,
            "RAM after release: expected {} got {digest}",
            mark.digest
        );
        ensure!(
            mark.control.holds(&mark.top)??.is_empty(),
            "writable pages remain after release"
        );
        step("hash");
        self.with_vcpus(|_, cpus| {
            arch::rewind::processor(cpus[0], &mark.state.processors[0], fault)
        })?;
        step("processor");
        let after = self.digest()?;
        ensure!(
            after == digest,
            "register restore wrote RAM: expected {digest} got {after}"
        );
        step("check");
        if fault != Fault::Still {
            *lock(&self.still) = None;
        }
        let stale = lock(&self.still).take();
        self.with_vcpus(|vm, cpus| arch::rewind::clocks(vm, cpus, &mark.time, stale, fault))?;
        step("clocks");
        self.thaw()
            .map_err(|lost| anyhow::anyhow!("lost devices: {lost:?}"))?;
        self.run();
        step("resume");
        Ok(Report {
            steps,
            released,
            digest,
        })
    }
}
