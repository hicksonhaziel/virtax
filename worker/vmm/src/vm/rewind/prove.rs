//! Read live state through KVM and the guest mapping, independently of the
//! restore routines. A field not explicitly excluded must compare exactly.
use anyhow::{Context, ensure};
use kvm_bindings::{Msrs, kvm_msr_entry};
use kvm_ioctls::VcpuFd;
use vm_memory::{Bytes, GuestAddress};
use zerocopy::IntoBytes;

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

pub(super) fn processor(cpu: &VcpuFd, state: &saved::Processor) -> anyhow::Result<()> {
    same("general registers", &state.regs, cpu.get_regs()?.as_bytes())?;
    same(
        "special registers",
        &state.sregs,
        cpu.get_sregs()?.as_bytes(),
    )?;
    same("MP state", &state.mp_state, cpu.get_mp_state()?.as_bytes())?;
    same("XSAVE", &state.xsave, cpu.get_xsave()?.as_bytes())?;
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
