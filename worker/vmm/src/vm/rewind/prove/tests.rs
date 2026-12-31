use kvm_bindings::{
    KVM_MAX_CPUID_ENTRIES, kvm_regs, kvm_segment, kvm_sregs, kvm_userspace_memory_region,
};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd};
use zerocopy::{FromBytes, IntoBytes};

use super::{accessed, arch, in_use, processor};
use crate::vm::rewind::Fault;

#[test]
fn only_the_accessed_bit_of_an_unusable_segment_may_differ() {
    let null = kvm_segment {
        unusable: 1,
        ..Default::default()
    };
    let marked = kvm_sregs {
        ds: null,
        es: kvm_segment {
            type_: 2,
            present: 1,
            s: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    let same = |other: kvm_sregs| accessed(marked).as_bytes() == accessed(other).as_bytes();
    let with = |change: fn(&mut kvm_sregs)| {
        let mut other = marked;
        change(&mut other);
        same(other)
    };
    assert!(with(|s| s.ds.type_ |= 1));
    assert!(!with(|s| s.ds.type_ |= 2));
    assert!(!with(|s| s.ds.base = 1));
    assert!(!with(|s| s.ds.selector = 1));
    assert!(!with(|s| s.ds.unusable = 0));
    assert!(
        !with(|s| s.es.type_ |= 1),
        "a usable segment compares whole"
    );
    assert!(!with(|s| s.ldt.unusable = 1));
}

#[test]
fn only_the_use_bit_of_an_initial_xsave_part_may_differ() {
    const YMM: (u32, usize, usize) = (2, 576, 256);
    let area = |used: u8, change: &[(usize, u8)]| {
        let mut area = vec![0; 4096];
        (area[0], area[1]) = (0x7f, 0x03);
        (area[24], area[25]) = (0x80, 0x1f);
        area[512] = used;
        for (at, byte) in change {
            area[*at] = *byte;
        }
        in_use(area, &[YMM]).expect("a whole area")
    };
    let initial = area(0, &[]);
    for used in 1..8 {
        assert_eq!(area(used, &[]), initial, "parts {used:#b} are initial");
    }
    // A byte of x87, MXCSR, an XMM or a YMM register keeps its own bit.
    for (at, bit) in [
        (0, 1),
        (32, 1),
        (24, 2),
        (160, 2),
        (415, 2),
        (576, 4),
        (831, 4),
    ] {
        let set = area(7, &[(at, 1)]);
        assert_eq!(set[512], bit, "byte {at}");
        assert_ne!(set, area(7 & !bit, &[(at, 1)]), "byte {at}: the bit counts");
        assert_ne!(set, area(7, &[(at, 2)]), "byte {at}: the value counts");
    }
    // What no part names compares as it is.
    assert_ne!(area(0, &[(28, 1)]), initial);
    assert_ne!(area(0, &[(900, 1)]), initial);
    assert_ne!(area(8, &[]), initial, "an unknown part");
    assert!(in_use(vec![0; 575], &[]).is_err());
}

// A 64-bit guest that leaves its data segments null, as Linux does, and
// changes nothing else but rbx. It stops at port 0x81 in each round.
std::arch::global_asm!(
    ".pushsection .rodata",
    "null_guest:",
    "xor eax, eax",
    "mov ds, eax",
    "mov es, eax",
    "mov fs, eax",
    "mov gs, eax",
    "2: out 0x81, al",
    "inc rbx",
    "jmp 2b",
    "null_guest_end:",
    ".popsection",
);

const RAM: usize = 0x6000;
const CODE: usize = 0x5000;

#[test]
#[ignore = "needs x86 KVM"]
fn a_processor_with_null_segments_reads_back_as_marked() {
    #[repr(align(4096))]
    struct Ram([u8; RAM]);
    unsafe extern "C" {
        static null_guest: u8;
        static null_guest_end: u8;
    }
    let mut ram = Box::new(Ram([0; RAM]));
    // SAFETY: both labels bound one block of read-only bytes.
    let code = unsafe {
        let (from, to) = (&raw const null_guest, &raw const null_guest_end);
        std::slice::from_raw_parts(from, to.offset_from_unsigned(from))
    };
    ram.0[CODE..CODE + code.len()].copy_from_slice(code);
    // The first two MiB onto themselves, in one large page.
    for (at, entry) in [(0x1000, 0x2003u64), (0x2000, 0x3003), (0x3000, 0x83)] {
        ram.0[at..at + 8].copy_from_slice(&entry.to_le_bytes());
    }

    let kvm = Kvm::new().expect("KVM");
    let host = arch::Host::new(&kvm).expect("host");
    let vm = kvm.create_vm().expect("a VM");
    vm.create_irq_chip().expect("an interrupt chip");
    let region = kvm_userspace_memory_region {
        memory_size: RAM as u64,
        userspace_addr: ram.0.as_mut_ptr() as u64,
        ..Default::default()
    };
    // SAFETY: the aligned mapping outlives both the vCPU and the VM.
    unsafe { vm.set_user_memory_region(region) }.expect("memory");
    let mut cpu = vm.create_vcpu(0).expect("a processor");
    let shown = kvm
        .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
        .expect("CPUID");
    cpu.set_cpuid2(&shown).expect("CPUID");
    let mut s = cpu.get_sregs().expect("special registers");
    s.cr3 = 0x1000;
    s.cr4 = 1 << 5;
    s.cr0 = 0x8000_0031;
    s.efer = 0x500;
    s.cs = kvm_segment {
        limit: u32::MAX,
        selector: 8,
        type_: 11,
        present: 1,
        s: 1,
        l: 1,
        g: 1,
        ..Default::default()
    };
    let data = kvm_segment {
        selector: 16,
        type_: 3,
        db: 1,
        l: 0,
        ..s.cs
    };
    (s.ds, s.es, s.fs, s.gs, s.ss) = (data, data, data, data, data);
    cpu.set_sregs(&s).expect("special registers");
    cpu.set_regs(&kvm_regs {
        rip: CODE as u64,
        rflags: 2,
        ..Default::default()
    })
    .expect("registers");
    let enter = |cpu: &mut VcpuFd| {
        assert!(matches!(
            cpu.run().expect("the guest runs"),
            VcpuExit::IoOut(0x81, _)
        ));
    };
    enter(&mut cpu);
    enter(&mut cpu);
    let marked = arch::save_processor(&cpu, &host).expect("saved");
    let before = kvm_sregs::read_from_bytes(&marked.sregs).expect("special registers");
    assert_eq!(before.ds.unusable, 1, "the guest's segments are not null");
    for _ in 0..2 {
        enter(&mut cpu);
        let moved = processor(&cpu, &marked).expect_err("rbx moved");
        assert!(format!("{moved:#}").contains("general registers"));
        arch::rewind::processor(&cpu, &marked, Fault::None).expect("restored");
        let after = cpu.get_sregs().expect("special registers");
        println!(
            "xsave parts in use marked={:#x} read={:#x}",
            marked.xsave[512],
            cpu.get_xsave().expect("the XSAVE area").as_bytes()[512]
        );
        println!(
            "null ds type marked={} read={} raw_equal={}",
            before.ds.type_,
            after.ds.type_,
            before.as_bytes() == after.as_bytes()
        );
        processor(&cpu, &marked).expect("the processor reads back as marked");
    }
}
