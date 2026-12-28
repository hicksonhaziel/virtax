//! One isolated VM. The counter lives on tmpfs and the disk export is read-only.
#![cfg(target_arch = "x86_64")]

#[path = "support/guest.rs"]
mod guest;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use guest::{StandIn, VOLUME, machine, serve_volume, start, wanted};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tonic::transport::Server;
use virtax_host_module::{Control, Memory, MemoryLayerName, MemoryName, Pages, Region};
use virtax_machine::{Bytes, VolumeName};
use virtax_storage::storage_server::StorageServer;
use virtax_vmm::fitting::{self, Fittings};
use virtax_vmm::storage::Storage;
use virtax_vmm::vm::{Backing, Vm, serial, vcpu::Paused};

const RAM: u64 = 256 << 20;
const PAGE: u64 = 4096;

struct Lab {
    control: Control,
    region: Region,
    name: MemoryName,
}

impl Lab {
    fn new(size: u64) -> Self {
        let control = Control::open().expect("open host module");
        let id = std::process::id();
        let own = MemoryLayerName::try_from(format!("lab-base-{id}")).expect("base layer name");
        let region = control
            .create(Bytes(size), &[], &own)
            .expect("create region")
            .expect("new region");
        let name = MemoryName::try_from(format!("lab-{id}")).expect("memory name");
        control
            .map(&region.name, &name, Bytes(0))
            .expect("map memory")
            .expect("region exists");
        Self {
            control,
            region,
            name,
        }
    }

    // Read through the module independently of the VMM's guest mapping.
    fn hash(&self) -> String {
        let mut hash = Sha256::new();
        let mut buf = vec![0; 1 << 20];
        for from in (0..self.region.size.0).step_by(buf.len()) {
            buf.fill(0);
            self.control
                .read(
                    &self.region.name,
                    Pages {
                        from: Bytes(from),
                        size: Bytes(buf.len() as u64),
                    },
                    &mut buf,
                )
                .expect("read region")
                .expect("region exists");
            hash.update(&buf);
        }
        use std::fmt::Write;
        let mut out = String::new();
        for byte in hash.finalize() {
            write!(out, "{byte:02x}").expect("write digest");
        }
        out
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let removed = self.control.remove(&self.region.name);
        let forgotten = self.control.forget(&self.region.chain.own);
        if !std::thread::panicking() {
            removed.expect("remove region").expect("region unused");
            // An unfrozen region has no shared layer to forget.
            if let Err(error) = forgotten.expect("forget shared base") {
                assert!(matches!(
                    error,
                    virtax_host_module::ForgetFailure::NoSuchLayer(_)
                ));
            }
        }
    }
}

struct Console {
    output: serial::Written,
    pending: String,
}

impl Console {
    async fn line(&mut self, label: &str) -> String {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                while let Some(index) = self.pending.find('\n') {
                    let line: String = self.pending.drain(..=index).collect();
                    let line = line.trim_end();
                    println!("{line}");
                    assert!(!line.contains("COUNTER ERROR") && !line.contains("Kernel panic"));
                    if let Some(answer) = line.strip_prefix(label) {
                        return answer.to_owned();
                    }
                }
                let bytes = self.output.recv().await.expect("guest console closed");
                self.pending.push_str(&String::from_utf8_lossy(&bytes));
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {label:?}, pending {:?}", self.pending))
    }

    async fn count(&mut self) -> (u32, u32, u64, u64) {
        let line = self.line("COUNT ").await;
        let words: Vec<_> = line.split_whitespace().collect();
        assert_eq!(words.len(), 4);
        (
            words[0].parse().expect("pid"),
            words[1].parse().expect("count"),
            u64::from_str_radix(words[2], 16).expect("checksum"),
            words[3].parse().expect("guest time"),
        )
    }
}

async fn memory_only(vm: &Vm, lab: &Lab, console: &mut Console) {
    let first = console.count().await;
    assert_eq!(vm.pause(), Paused::Whole);
    vm.save().expect("quiesce before freeze");
    let top = MemoryLayerName::try_from(format!("lab-top-{}", std::process::id()))
        .expect("own layer name");
    lab.control
        .freeze(&lab.region.name, &top)
        .expect("freeze")
        .expect("new writable layer");
    let before = lab.hash();
    vm.resume().expect("resume after mark");
    assert_eq!(vm.type_in(b"w"), 1);
    let next = console.count().await;
    assert_eq!(next.1, first.1 + 1);
    assert_ne!(next.2, first.2);
    assert_eq!(vm.pause(), Paused::Whole);
    vm.save().expect("quiesce before release");
    let changed = lab.hash();
    assert_ne!(changed, before);
    let memory = Memory::take(&lab.name)
        .expect("take memory")
        .expect("mapped memory");
    let pages = memory.release(0, RAM / PAGE).expect("release RAM");
    let after = lab.hash();
    println!("all {RAM} bytes: mark={before} dirty={changed} released={pages} after={after}");
    assert!(pages >= (64 << 20) / PAGE);
    assert_eq!(after, before);
    // Only memory went back. This VM must never run again.
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs root, KVM, the host module, the counter root and the release kernel"]
async fn the_counter_dirties_its_memory_and_release_restores_it() {
    let directory = tempfile::tempdir().unwrap();
    let disk = std::path::PathBuf::from(wanted("VIRTAX_TRY_ROOT"));
    let socket = directory.path().join("blocks.sock");
    let vhost = directory.path().join("vhost");
    std::fs::create_dir(&vhost).unwrap();
    let _daemon = serve_volume(
        &disk,
        &virtax_vmm::storage::socket(&vhost, &VolumeName::from(VOLUME)),
        1,
        false,
    );
    let stop = CancellationToken::new();
    let router = Server::builder().add_service(StorageServer::new(StandIn {
        volumes: BTreeSet::from([VOLUME.to_owned()]),
        ledger: Default::default(),
    }));
    let serving = {
        let (socket, stop) = (socket.clone(), stop.clone());
        tokio::spawn(async move { virtax_program::serve_unix(router, &socket, stop).await })
    };
    let started = Instant::now();
    while !socket.exists() {
        assert!(started.elapsed() < Duration::from_secs(10));
        tokio::task::yield_now().await;
    }
    let storage = Storage::new(&socket, tokio::runtime::Handle::current());
    let lab = Lab::new(RAM);
    let backing = Backing::Module(lab.name.clone());
    let fittings = Fittings {
        interrupt_controller: fitting::InterruptController::GicV3,
        seen: None,
        boot: fitting::Boot::Kernel {
            kernel: wanted("VIRTAX_TRY_KERNEL").into(),
            command_line: "console=ttyS0 root=/dev/vda ro init=/init panic=-1".into(),
            initramfs: None,
        },
        taps: Default::default(),
        memory: None,
        files: Default::default(),
        state: None,
        assets: None,
    };
    let (out, output) = serial::output();
    let mut console = Console {
        output,
        pending: String::new(),
    };
    let (vm, _ended) = tokio::task::spawn_blocking(move || {
        start(
            &machine(1, RAM, None),
            &fittings,
            &backing,
            &storage,
            out,
            None,
        )
    })
    .await
    .unwrap();
    assert_eq!(console.line("GUEST uname -r ").await, "6.18.66");
    memory_only(&vm, &lab, &mut console).await;
    tokio::task::spawn_blocking(move || drop(vm)).await.unwrap();
    stop.cancel();
    serving.await.unwrap().unwrap();
}

#[test]
#[ignore = "needs the stock host module"]
fn release_walks_one_gib_even_when_few_pages_are_held() {
    use vm_memory::{Bytes as _, GuestAddress};

    println!("Host-only release measurement, no guest kernel runs");
    let size = 1 << 30;
    let lab = Lab::new(size);
    let mapping =
        virtax_vmm::vm::memory::make(&Backing::Module(lab.name.clone()), size, 0).unwrap();
    let memory = Memory::take(&lab.name).unwrap().unwrap();
    for run in 1..=10 {
        for count in [0, 1000] {
            for page in 0..count {
                let index = page * (size / PAGE) / count;
                mapping
                    .guest
                    .write_obj(1_u8, GuestAddress(index * PAGE))
                    .unwrap();
            }
            let start = Instant::now();
            let released = memory.release(0, size / PAGE).unwrap();
            let ns = start.elapsed().as_nanos();
            assert_eq!(released, count);
            println!("release run={run} size={size} pages={count} ns={ns}");
        }
    }
}
