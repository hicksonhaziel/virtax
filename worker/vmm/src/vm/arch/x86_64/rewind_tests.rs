use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::FileExt;

use kvm_bindings::{Msrs, kvm_msr_entry, kvm_userspace_memory_region};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd};

use super::super::{Host, cpu, save_processor};
use super::{Fault, TSC_ADJUST, processor};

fn flushes(cpu: &VcpuFd) -> u64 {
    // KVM_GET_STATS_FD has no argument. The returned descriptor belongs to us.
    // SAFETY: the vCPU remains live through the call.
    let raw = unsafe { libc::ioctl(cpu.as_raw_fd(), 0xaece) };
    assert!(
        raw >= 0,
        "KVM_GET_STATS_FD: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: this is the new descriptor returned by the successful ioctl.
    let file = unsafe { File::from_raw_fd(raw) };
    let at = |offset| {
        let mut bytes = [0; 4];
        file.read_exact_at(&mut bytes, offset).expect("statistics");
        u64::from(u32::from_ne_bytes(bytes))
    };
    let (length, count, desc, data) = (at(4), at(8), at(16), at(20));
    let mut name = vec![0; length as usize];
    for n in 0..count {
        let record = desc + n * (16 + length);
        file.read_exact_at(&mut name, record + 16).expect("name");
        if name.starts_with(b"tlb_flush\0") {
            let mut value = [0; 8];
            file.read_exact_at(&mut value, data + at(record + 8))
                .expect("tlb_flush");
            return u64::from_ne_bytes(value);
        }
    }
    panic!("no per-vCPU tlb_flush statistic")
}

fn adjust(cpu: &VcpuFd) -> u64 {
    let mut msrs = Msrs::from_entries(&[kvm_msr_entry {
        index: TSC_ADJUST,
        ..Default::default()
    }])
    .expect("KVM operation");
    assert_eq!(cpu.get_msrs(&mut msrs).expect("KVM operation"), 1);
    msrs.as_slice()[0].data
}

#[test]
#[ignore = "needs x86 KVM with per-vCPU statistics"]
fn restoring_a_live_processor_flushes_and_restores_the_guest_adjustment() {
    #[repr(align(4096))]
    struct Page([u8; 4096]);
    let mut page = Box::new(Page([0; 4096]));
    // Real mode. Stop once, write TSC_ADJUST = 7 in the guest, then exit
    // repeatedly through a port. No guest RAM is changed by the program.
    let code = [
        0xe6, 0x81, 0x66, 0xb9, 0x3b, 0, 0, 0, 0x66, 0xb8, 7, 0, 0, 0, 0x66, 0x31, 0xd2, 0x0f,
        0x30, 0xe6, 0x81, 0xeb, 0xfc,
    ];
    page.0[..code.len()].copy_from_slice(&code);
    let kvm = Kvm::new().expect("KVM operation");
    let host = Host::new(&kvm).expect("KVM operation");
    let vm = kvm.create_vm().expect("KVM operation");
    vm.create_irq_chip().expect("KVM operation");
    let region = kvm_userspace_memory_region {
        memory_size: 4096,
        userspace_addr: page.0.as_mut_ptr() as u64,
        ..Default::default()
    };
    // SAFETY: the aligned mapping outlives both the vCPU and the VM.
    unsafe { vm.set_user_memory_region(region) }.expect("KVM operation");
    let mut cpu = vm.create_vcpu(0).expect("KVM operation");
    cpu.set_cpuid2(&cpu::cpuid(&kvm, 0, 1).expect("KVM operation"))
        .expect("KVM operation");
    cpu::msrs(&cpu).expect("KVM operation");
    let mut s = cpu.get_sregs().expect("KVM operation");
    s.cs.base = 0;
    s.cs.selector = 0;
    cpu.set_sregs(&s).expect("KVM operation");
    cpu.set_regs(&kvm_bindings::kvm_regs {
        rflags: 2,
        ..Default::default()
    })
    .expect("KVM operation");
    let enter = |cpu: &mut VcpuFd| {
        assert!(matches!(
            cpu.run().expect("KVM operation"),
            VcpuExit::IoOut(0x81, _)
        ))
    };
    enter(&mut cpu);
    let saved = save_processor(&cpu, &host).expect("KVM operation");
    let marked = adjust(&cpu);
    enter(&mut cpu);
    let dirty = adjust(&cpu);
    println!("TSC_ADJUST marked={marked} guest_write={dirty}");
    assert_eq!(dirty, 7);
    let fault = match std::env::var("VIRTAX_TRY_CASE").as_deref() {
        Ok("tlb") => Fault::Translations,
        Ok("adjust") => Fault::Adjust,
        _ => Fault::None,
    };
    let before = flushes(&cpu);
    processor(&cpu, &saved, fault).expect("KVM operation");
    let restored = adjust(&cpu);
    println!("TSC_ADJUST restored={restored}");
    assert_eq!(marked, restored, "TSC_ADJUST differs");
    let staged = flushes(&cpu);
    enter(&mut cpu);
    let after = flushes(&cpu);
    println!("tlb_flush before={before} staged={staged} after_entry={after}");
    assert!(after > before, "no guest TLB flush");
}
