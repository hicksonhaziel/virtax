//! Read live state through KVM and the guest mapping, independently of the
//! restore routines. A field not explicitly excluded must compare exactly.
use anyhow::{Context, ensure};
use kvm_bindings::{Msrs, kvm_msr_entry, kvm_sregs};
use kvm_ioctls::VcpuFd;
use vm_memory::{Bytes, GuestAddress};
use zerocopy::{FromBytes, IntoBytes};

use super::{Mark, Vm, arch, saved};

fn same(label: &str, wanted: &[u8], got: &[u8]) -> anyhow::Result<()> {
    ensure!(wanted.len() == got.len(), "{label} size differs");
    if let Some(i) = wanted.iter().zip(got).position(|(a, b)| a != b) {
        anyhow::bail!(
            "{label} byte {i:#x}: expected {:#x}, read {:#x}",
            wanted[i],
            got[i]
        );
    }
    Ok(())
}

/// KVM on Intel sets the accessed bit of every segment but the LDT's as it
/// writes them (`__vmx_set_segment`), those a 64-bit guest left null
/// included, where the processor had it clear. The type of a segment that
/// cannot be used means nothing to the processor, and this one bit of it is
/// the only one KVM changes: it is set on both sides, and all else compares.
fn accessed(mut sregs: kvm_sregs) -> kvm_sregs {
    for segment in [
        &mut sregs.cs,
        &mut sregs.ds,
        &mut sregs.es,
        &mut sregs.fs,
        &mut sregs.gs,
        &mut sregs.ss,
        &mut sregs.tr,
    ] {
        if segment.unusable != 0 {
            segment.type_ |= 1;
        }
    }
    sregs
}

/// Where the extended parts of a standard XSAVE area lie, as the processor
/// names them (CPUID leaf 0xd): bit, offset and size.
fn parts() -> Vec<(u32, usize, usize)> {
    (2..63)
        .filter_map(|bit| {
            let leaf = std::arch::x86_64::__cpuid_count(0xd, bit);
            // Bit 0 of ecx marks a supervisor part, which this area never holds.
            (leaf.eax != 0 && leaf.ecx & 1 == 0).then_some((
                bit,
                leaf.ebx as usize,
                leaf.eax as usize,
            ))
        })
        .collect()
}

/// The header of an XSAVE area (`XSTATE_BV`) says which parts are in use. For
/// a part that holds its initial value the processor may say either, and an
/// EPYC 9V45 says it otherwise after the same bytes are written back. The bit
/// is cleared only of a part whose every byte is initial, so that all bytes
/// of the area still compare.
fn in_use(mut area: Vec<u8>, parts: &[(u32, usize, usize)]) -> anyhow::Result<Vec<u8>> {
    const HEADER: std::ops::Range<usize> = 512..520;
    ensure!(area.len() >= 576, "XSAVE area is short");
    let zero = |from: usize, size: usize| {
        area.get(from..from + size)
            .is_some_and(|part| part.iter().all(|byte| *byte == 0))
    };
    let mut used = u64::from_le_bytes(area[HEADER].try_into()?);
    // FCW starts as 0x37f and MXCSR as 0x1f80. All else starts as zero.
    if area[..2] == [0x7f, 0x03] && zero(2, 22) && zero(32, 128) {
        used &= !1;
    }
    if area[24..28] == [0x80, 0x1f, 0, 0] && zero(160, 256) {
        used &= !2;
    }
    for (bit, offset, size) in parts {
        if zero(*offset, *size) {
            used &= !(1 << bit);
        }
    }
    area[HEADER].copy_from_slice(&used.to_le_bytes());
    Ok(area)
}

pub(super) fn processor(cpu: &VcpuFd, state: &saved::Processor) -> anyhow::Result<()> {
    same("general registers", &state.regs, cpu.get_regs()?.as_bytes())?;
    let marked = kvm_sregs::read_from_bytes(&state.sregs)
        .map_err(|_| anyhow::anyhow!("special registers size differs"))?;
    same(
        "special registers",
        accessed(marked).as_bytes(),
        accessed(cpu.get_sregs()?).as_bytes(),
    )?;
    same("MP state", &state.mp_state, cpu.get_mp_state()?.as_bytes())?;
    let parts = parts();
    same(
        "XSAVE",
        &in_use(state.xsave.clone(), &parts)?,
        &in_use(cpu.get_xsave()?.as_bytes().to_vec(), &parts)?,
    )?;
    same("XCRs", &state.xcrs, cpu.get_xcrs()?.as_bytes())?;
    same(
        "debug registers",
        &state.debug_regs,
        cpu.get_debug_regs()?.as_bytes(),
    )?;
    same("LAPIC", &state.lapic, cpu.get_lapic()?.as_bytes())?;
    same(
        "pending events",
        &state.events,
        cpu.get_vcpu_events()?.as_bytes(),
    )?;
    ensure!(cpu.get_tsc_khz()? == state.tsc_khz, "TSC frequency changed");
    for group in state.msrs.chunks(128) {
        let indices: Vec<_> = group
            .iter()
            .map(|msr| kvm_msr_entry {
                index: msr.index,
                ..Default::default()
            })
            .collect();
        let mut read = Msrs::from_entries(&indices).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ensure!(
            cpu.get_msrs(&mut read)? == group.len(),
            "incomplete MSR readback"
        );
        for (msr, now) in group.iter().zip(read.as_slice()) {
            // TSC and its deadline are checked when the clocks are armed.
            // Hyper-V VP_RUNTIME and TIME_REF_COUNT measure time in 100 ns units, even while parked.
            if matches!(msr.index, 0x10 | 0x6e0 | 0x4000_0010 | 0x4000_0020) {
                continue;
            }
            ensure!(
                now.data == msr.data,
                "MSR {:#x}: expected {:#x}, read {:#x}",
                msr.index,
                msr.data,
                now.data
            );
        }
    }
    Ok(())
}

/// KVM takes a writable reference when it restores an enabled pvclock
/// address. That can create a private page without changing a byte.
pub(super) fn ownership(
    vm: &Vm,
    mark: &Mark,
    history: &super::hot::History,
    clocks: bool,
) -> anyhow::Result<()> {
    check_held(
        &vm.maker.guest,
        (&mark.bytes, &history.cache),
        &mark.control.holds(&mark.top)??,
        &history.hot,
        &mark.state.processors,
        clocks,
    )
}

pub(super) fn check_held(
    guest: &vm_memory::GuestMemoryMmap,
    (reference, cache): (&[u8], &super::reference::Cache),
    held: &[virtax_host_module::Pages],
    hot: &[u64],
    processors: &[saved::Processor],
    clocks: bool,
) -> anyhow::Result<()> {
    use super::PAGE;
    if held.is_empty() && hot.is_empty() {
        return Ok(());
    }
    let mut allowed = std::collections::BTreeSet::new();
    let mut wall = std::collections::BTreeSet::new();
    for m in processors.iter().flat_map(|cpu| &cpu.msrs) {
        match m.index {
            0x12 | 0x4b56_4d01 if m.data & 1 != 0 => {
                allowed.insert((m.data & !1) / PAGE);
            }
            0x11 | 0x4b56_4d00 => {
                wall.insert(m.data / PAGE);
            }
            _ => {}
        }
    }
    let ram = arch::ram(reference.len().max(cache.size) as u64);
    let mut retained = 0;
    for run in held {
        for offset in (run.from.0..run.from.0 + run.size.0).step_by(4096) {
            let part = ram
                .iter()
                .find(|p| (p.offset..p.offset + p.size).contains(&offset))
                .context("held offset outside RAM")?;
            let gpa = part.at + (offset - part.offset);
            let page = gpa / PAGE;
            let want = cache.page(reference, offset)?;
            let mut actual = [0; 4096];
            guest.read_slice(&mut actual, GuestAddress(gpa))?;
            let kept = hot.binary_search(&offset).is_ok();
            retained += usize::from(kept);
            let kind = if kept {
                "retained"
            } else if wall.contains(&page) {
                "wall clock (0x4b564d00)"
            } else if allowed.contains(&page) {
                "system time"
            } else {
                "unexpected"
            };
            if want != actual.as_slice() {
                // Search byte by byte only when reporting a mismatch.
                let i = want
                    .iter()
                    .zip(&actual)
                    .position(|(a, b)| a != b)
                    .context("page comparison disagrees")?;
                anyhow::bail!(
                    "restore: {kind} page {page} offset {i:#x} expected {:#x}, read {:#x}, allowed {allowed:?}",
                    want[i],
                    actual[i]
                );
            }
            ensure!(
                kept || (clocks && allowed.contains(&page)),
                "restore: {kind} page {page} identical but private, allowed {allowed:?}"
            );
        }
    }
    ensure!(retained == hot.len(), "missing retained pages");
    Ok(())
}

pub(super) fn ram(vm: &Vm, mark: &Mark, writer: &str) -> anyhow::Result<String> {
    let digest = vm.digest()?;
    if digest != mark.digest {
        let mut buf = [0; 4096];
        for part in arch::ram(vm.size) {
            for offset in (0..part.size).step_by(buf.len()) {
                vm.maker
                    .guest
                    .read_slice(&mut buf, GuestAddress(part.at + offset))?;
                let start = usize::try_from(part.offset + offset)?;
                let frozen = mark
                    .bytes
                    .get(start..start + buf.len())
                    .context("missing reference page")?;
                if let Some(i) = frozen.iter().zip(buf).position(|(a, b)| *a != b) {
                    anyhow::bail!(
                        "{writer}: RAM page {} offset {i:#x} expected {:#x}, read {:#x}",
                        (part.at + offset) / 4096,
                        frozen[i],
                        buf[i]
                    );
                }
            }
        }
        anyhow::bail!("{writer}: RAM changed while locating mismatch");
    }
    Ok(digest)
}

pub(super) fn devices(vm: &Vm, state: &saved::State) -> anyhow::Result<()> {
    use super::lock;
    let legacy = state.legacy.as_ref().context("missing legacy state")?;
    ensure!(
        lock(&vm.serial).save() == *legacy.serial.as_ref().context("missing serial")?,
        "serial state differs"
    );
    ensure!(
        lock(&vm.timer).base() == legacy.timer,
        "ACPI timer base differs"
    );
    let rtc = lock(&vm.clock);
    ensure!(
        u32::from(rtc.index()) == legacy.clock_index && rtc.setting() == legacy.clock_setting,
        "RTC differs"
    );
    drop(rtc);
    {
        let mut root = lock(&vm.root);
        ensure!(root.quiet(), "queue running during proof");
        ensure!(
            root.address() == legacy.pci_address && root.owed() == state.owed,
            "PCI state differs"
        );
        let live = root.save()?;
        ensure!(live.len() == state.devices.len(), "device count differs");
        for (got, want) in live.iter().zip(&state.devices) {
            if let (Some(a), Some(b)) = (&got.transport, &want.transport) {
                for (i, (x, y)) in a.queues.iter().zip(&b.queues).enumerate() {
                    ensure!(
                        x == y,
                        "{} queue {i}: expected {:?}, read {:?}",
                        want.name,
                        y.position,
                        x.position
                    );
                }
            }
            ensure!(got == want, "device {} differs", want.name);
        }
    }
    for (i, want) in state
        .chips
        .as_ref()
        .context("missing chips")?
        .irqchips
        .iter()
        .enumerate()
    {
        let mut chip = kvm_bindings::kvm_irqchip {
            chip_id: u32::try_from(i)?,
            ..Default::default()
        };
        vm.vm.get_irqchip(&mut chip)?;
        same(
            ["PIC master", "PIC slave", "IOAPIC"][i],
            want,
            chip.as_bytes(),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
