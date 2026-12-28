//! Differences between a live processor and one made for a saved machine.
use std::time::Instant;

use anyhow::{Context, ensure};
use kvm_bindings::{KVM_CLOCK_TSC_STABLE, kvm_regs, kvm_sregs};
use kvm_ioctls::{VcpuFd, VmFd};

use super::{
    Still, TSC, TSC_DEADLINE, read, restore_registers, run_on, saved, still, tsc_and_deadline,
};
use crate::vm::rewind::Fault;

const TSC_ADJUST: u32 = 0x3b;
const WALL_CLOCK: u32 = 0x11;
const WALL_CLOCK_NEW: u32 = 0x4b56_4d00;
const PGE: u64 = 1 << 7;

pub(crate) fn processor(
    vcpu: &VcpuFd,
    saved: &saved::Processor,
    fault: Fault,
) -> anyhow::Result<()> {
    let mut live = saved.clone();
    // KVM writes wall time into guest RAM on SET_MSRS. The TSC and the
    // deadline belong to the final clock step, after the local APIC.
    live.msrs.retain(|msr| match msr.index {
        TSC | TSC_DEADLINE => false,
        TSC_ADJUST => fault != Fault::Adjust,
        WALL_CLOCK | WALL_CLOCK_NEW => fault == Fault::WallClock,
        _ => true,
    });
    if fault != Fault::Translations {
        // KVM can keep translations when the restored CRs match. Force a
        // change in PGE and immediately restore the saved CR4 while parked.
        let mut flush: kvm_sregs = read(&saved.sregs, "special registers")?;
        flush.cr4 ^= PGE;
        vcpu.set_sregs(&flush)
            .context("cannot invalidate translations")?;
    }
    if fault == Fault::Msr {
        live.msrs
            .iter_mut()
            .find(|m| m.index == 0xc0000081)
            .context("STAR unavailable")?
            .data ^= 1 << 32;
    }
    if fault == Fault::Xsave {
        live.xsave[160] ^= 1;
    }
    // On a live vCPU KVM computes PPR before refreshing its cached highest
    // in-service interrupt. Install the marked ISR first, so the ordinary
    // LAPIC restore derives PPR from this mark, not the previous execution.
    vcpu.set_lapic(&read(&saved.lapic, "local APIC")?)?;
    restore_registers(vcpu, &live)?;
    if fault == Fault::Register {
        let mut bad = vcpu.get_regs()?;
        bad.rax ^= 1;
        vcpu.set_regs(&bad)?;
    }
    let wanted: kvm_regs = read(&saved.regs, "registers")?;
    ensure!(vcpu.get_regs()? == wanted, "general register mismatch");
    Ok(())
}

pub(crate) fn clocks(
    vm: &VmFd,
    vcpus: &[&VcpuFd],
    mark: &Still,
    stale: Option<Still>,
    fault: Fault,
) -> anyhow::Result<()> {
    ensure!(vcpus.len() == mark.processors.len(), "clock count changed");
    let cpu = vcpus.first().context("no processors")?;
    let khz = cpu.get_tsc_khz()?;
    let mut target = still(vm, vcpus)?;
    ensure!(
        target.clock.flags & KVM_CLOCK_TSC_STABLE != 0,
        "LACKING stable KVM clock"
    );
    // Host + current_offset is what the TSC reads now. Subtract the
    // elapsed ticks from that offset, even on the second rewind.
    target.clock = mark.clock;
    let held = &mark.processors[0];
    let base = target.processors[0].offset;
    for (live, saved) in target.processors.iter_mut().zip(&mark.processors) {
        live.tsc = saved.tsc;
        live.deadline = saved.deadline;
        // Retain the current base but undo any guest changes to relative
        // offsets (e.g. TSC_ADJUST on just the second processor).
        live.offset = if fault == Fault::Offset {
            saved.offset
        } else {
            base.wrapping_add(saved.offset.wrapping_sub(held.offset))
        };
    }
    let start = Instant::now();
    run_on(vm, vcpus, &target)?;
    if let Some(stale) = stale {
        run_on(vm, vcpus, &stale)?;
    }
    // Read back before entry. The TSC cannot have run for longer than
    // the host spent across the clock write and this read.
    let (now, deadline) = tsc_and_deadline(cpu)?;
    ensure!(
        deadline == held.deadline,
        "TSC deadline expected {} got {deadline}",
        held.deadline
    );
    let ticks = u128::from(khz) * start.elapsed().as_nanos() / 1_000_000;
    ensure!(
        u128::from(now.wrapping_sub(held.tsc)) <= ticks,
        "TSC outside host interval: mark={} now={now} span={ticks}",
        held.tsc
    );
    let armed = still(vm, vcpus)?;
    let delta = armed.processors[0].offset.wrapping_sub(held.offset);
    for (i, (actual, saved)) in armed.processors.iter().zip(&mark.processors).enumerate() {
        ensure!(
            actual.offset.wrapping_sub(saved.offset) == delta,
            "processor {i} TSC skew"
        );
        ensure!(
            actual.deadline == saved.deadline,
            "processor {i} deadline expected {} got {}",
            saved.deadline,
            actual.deadline
        );
    }
    ensure!(
        vm.get_clock()?.flags & KVM_CLOCK_TSC_STABLE != 0,
        "LACKING stable KVM clock after rewind"
    );
    Ok(())
}

#[cfg(test)]
#[path = "rewind_tests.rs"]
mod tests;
