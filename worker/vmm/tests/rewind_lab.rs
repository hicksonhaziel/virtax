//! One isolated VM. Only disk experiments attach a writable scratch volume.
#![cfg(target_arch = "x86_64")]

#[path = "support/disk.rs"]
mod disk;
#[path = "support/guest.rs"]
mod guest;
#[path = "support/notebook.rs"]
mod notebook;
#[path = "support/reader.rs"]
mod reader;

use reader::{Reader, Reply};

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
use virtax_vmm::vm::{
    Backing, Vm,
    rewind::{Fault, Policy},
    serial,
    vcpu::Paused,
};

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
    reader: Reader,
}

impl Console {
    fn collect(&mut self) {
        use std::task::{Context, Poll, Waker};
        let mut cx = Context::from_waker(Waker::noop());
        // Written::recv takes queued bytes before waiting for a wakeup.
        while let Poll::Ready(Some(bytes)) =
            std::pin::pin!(self.output.recv()).as_mut().poll(&mut cx)
        {
            self.reader.feed(&bytes);
        }
    }

    fn cut(&mut self, run: u32) {
        self.collect();
        self.reader.cut(run);
    }

    fn timeout(&mut self, vm: &Vm, label: &str) -> ! {
        self.collect();
        panic!(
            "waiting for {label:?}, fallen={:?} parked={} last bytes={:?}",
            vm.fallen(),
            vm.is_parked(),
            self.reader.tail()
        );
    }

    async fn line(&mut self, vm: &Vm, label: &str) -> String {
        let timeout = if label == "DISK " { 180 } else { 30 };
        tokio::time::timeout(Duration::from_secs(timeout), async {
            loop {
                if let Some(answer) = self.reader.take(label) {
                    return answer;
                }
                let bytes = self.output.recv().await.expect("guest console closed");
                self.reader.feed(&bytes);
            }
        })
        .await
        .unwrap_or_else(|_| self.timeout(vm, label))
    }

    async fn count(&mut self, vm: &Vm) -> (u32, u32, u64, u64) {
        let line = self.line(vm, "COUNT ").await;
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
    let first = console.count(vm).await;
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
    let next = console.count(vm).await;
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
    boot("memory").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs root, TSC, KVM, the host module, the counter root and the release kernel"]
async fn the_same_process_returns_to_its_mark() {
    let case = std::env::var("VIRTAX_TRY_CASE").unwrap_or_else(|_| String::from("gate"));
    assert_ne!(case, "memory");
    boot(&case).await;
}

async fn boot(case: &str) {
    let directory = tempfile::tempdir().expect("temporary disk directory");
    let disk = std::path::PathBuf::from(wanted("VIRTAX_TRY_ROOT"));
    let socket = directory.path().join("blocks.sock");
    let vhost = directory.path().join("vhost");
    std::fs::create_dir(&vhost).expect("vhost directory");
    let volume = virtax_vmm::storage::socket(&vhost, &VolumeName::from(VOLUME));
    let scratch = matches!(
        case,
        "notebook" | "ordinary" | "disk" | "disk-smoke" | "disk-unfrozen" | "disk-hot" | "disk-all"
    )
    .then(|| disk::Lab::new(&disk, &volume, case == "ordinary"));
    let _daemon = scratch
        .is_none()
        .then(|| serve_volume(&disk, &volume, 1, false));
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
    let loaded = matches!(
        case,
        "load"
            | "wide"
            | "speed-all"
            | "speed-runs"
            | "speed-hot"
            | "speed-pair"
            | "sample"
            | "short"
            | "held"
            | "queue"
            | "ioapic"
            | "serial"
            | "early"
            | "t3"
            | "power"
            | "panic"
            | "reboot"
            | "triple"
            | "end"
            | "rpc"
            | "two"
            | "fall"
            | "capture"
    );
    let curve = case == "notebook" && std::env::var_os("MULLIGAN_CURVE").is_some();
    let size = if curve {
        768 << 20
    } else if loaded || scratch.is_some() {
        512 << 20
    } else {
        RAM
    };
    let count = if matches!(case, "two" | "fall" | "notebook") {
        2
    } else {
        1
    };
    let lab = Lab::new(size);
    if case == "rpc" {
        orders(storage, directory.path(), stop.clone(), &lab).await;
        stop.cancel();
        serving.await.expect("service task").expect("serve storage");
        return;
    }
    let backing = Backing::Module(lab.name.clone());
    let fittings = Fittings {
        interrupt_controller: fitting::InterruptController::GicV3,
        seen: None,
        boot: fitting::Boot::Kernel {
            kernel: wanted("VIRTAX_TRY_KERNEL").into(),
            command_line: format!(
                "console=ttyS0 root=/dev/vda {} init=/init panic=-1 {}",
                if case == "notebook" {
                    "rw mulligan.disposable=phase4"
                } else if scratch.is_some() {
                    "rw mulligan.disposable=phase3"
                } else {
                    "ro"
                },
                match case {
                    "notebook" if curve => "reboot=k mulligan.paired=1 mulligan.curve=1",
                    "notebook" => "reboot=k mulligan.paired=1",
                    "disk-unfrozen" => "mulligan.unfrozen=1",
                    "triple" => "reboot=t",
                    "reboot" | "panic" | "end" => "reboot=k",
                    _ => "",
                }
            ),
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
        reader: Reader::default(),
    };
    let book = case == "notebook";
    let (mut vm, mut ended, controller) = tokio::task::spawn_blocking(move || {
        let machine = machine(count, size, None);
        if book {
            let (file, peer) = notebook::inherited();
            let (endings, ended) = tokio::sync::mpsc::unbounded_channel();
            let setup = virtax_vmm::vm::Setup {
                machine: &machine,
                fittings: &fittings,
                memory: &backing,
                storage: &storage,
                assets: None,
                out,
                endings,
            };
            let (vm, events) = Vm::start_notebook(setup, file).expect("external slot");
            (vm, ended, Some((events, peer)))
        } else {
            let (vm, ended) = start(&machine, &fittings, &backing, &storage, out, None);
            (vm, ended, None)
        }
    })
    .await
    .expect("VM starts");
    if let Some((events, peer)) = controller {
        notebook::exercise(&mut vm, &mut console, &lab, events, peer);
    } else if let Some(disk) = &scratch {
        disk.exercise(&mut vm, &mut console, case, &lab).await;
    } else {
        assert_eq!(console.line(&vm, "GUEST uname -r ").await, "6.18.66");
        if matches!(
            case,
            "power" | "panic" | "triple" | "reboot" | "end" | "fall" | "capture"
        ) {
            survival(&mut vm, &mut console, &mut ended, case).await;
        } else if loaded {
            under_load(&mut vm, &mut console, case).await;
        } else if case == "memory" {
            memory_only(&vm, &lab, &mut console).await;
        } else {
            rewind(&mut vm, &lab, &mut console, case).await;
        }
    }
    console.collect();
    console.reader.finish();
    tokio::task::spawn_blocking(move || drop(vm))
        .await
        .expect("VM drops");
    if let Some(disk) = scratch {
        disk.close();
    }
    stop.cancel();
    serving.await.expect("service task").expect("serve storage");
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

async fn rewind(vm: &mut Vm, lab: &Lab, console: &mut Console, case: &str) {
    let (fault, rounds) = match case {
        "gate" => (Fault::None, 100),
        "nohash" => (Fault::None, 5),
        "msr" => (Fault::Msr, 1),
        "xsave" => (Fault::Xsave, 1),
        "half" => (Fault::Half, 1),
        "smoke" => (Fault::None, 3),
        "page" => (Fault::Page, 1),
        "release-error" => (Fault::Release, 1),
        "still" => (Fault::Still, 1),
        "offset" => (Fault::Offset, 2),
        "register" => (Fault::Register, 1),
        "clock-byte" => (Fault::ClockByte, 1),
        "wall" | "fast-wall" => (Fault::WallClock, 1),
        "tlb" => (Fault::Translations, 3),
        _ => panic!("unknown case {case}"),
    };
    let (pid, count, sum, at) = console.count(vm).await;
    let mark = vm.mark().expect("the guest is marked");
    assert!(vm.resize_processors(1).is_err());
    assert!(vm.resize_memory(RAM).is_err());
    assert!(vm.mark().is_err());
    println!(
        "MARK pid={pid} count={count} checksum={sum:016x} clock_ns={at} hash={}",
        mark.digest
    );
    console.reader.mark();
    // No work between the mark and this rewind, or between the next pair.
    if fault == Fault::None && case != "nohash" {
        for n in 1..=2 {
            let report = vm.rewind(&mark).expect("immediate rewind");
            console.cut(n);
            println!(
                "IMMEDIATE {n} released={} hash={}",
                report.released, report.digest
            );
        }
    }
    for n in 1..=rounds {
        assert_eq!(vm.type_in(b"w"), 1);
        let dirty = console.count(vm).await;
        assert_eq!((dirty.0, dirty.1), (pid, count + 1));
        assert_ne!(dirty.2, sum);
        let started = Instant::now();
        let result = if fault == Fault::None && case != "nohash" {
            vm.rewind(&mark)
        } else {
            vm.rewind_checked(
                &mark,
                fault,
                !matches!(case, "nohash" | "fast-wall" | "clock-byte"),
            )
        };
        let report = match result {
            Ok(report) => report,
            Err(error) => {
                let paused = *vm.paused().borrow();
                println!("REFUSED case={case} run={n} paused={paused} error={error:#}");
                assert!(paused);
                assert!(vm.is_parked());
                if matches!(fault, Fault::Release | Fault::Half) {
                    assert!(error.to_string().contains("cannot release guest memory"));
                    assert_eq!(
                        error
                            .downcast_ref::<std::io::Error>()
                            .and_then(std::io::Error::raw_os_error),
                        Some(libc::EINVAL)
                    );
                    assert_ne!(lab.hash(), mark.digest);
                    assert!(vm.resume().is_err());
                    assert!(vm.is_parked());
                    assert!(vm.rewind(&mark).is_err());
                    assert!(vm.is_parked());
                    println!("PARKED release failed and the guest has not resumed");
                    return;
                }
                panic!("rewind {n}: {error:#}");
            }
        };
        console.cut(n);
        assert!(report.released >= (64 << 20) / PAGE);
        if case == "nohash" {
            assert!(report.digest.is_empty());
        } else {
            assert_eq!(report.digest, mark.digest);
        }
        assert_eq!(vm.type_in(b"r"), 1);
        let restored = console.count(vm).await;
        assert_eq!((restored.0, restored.1, restored.2), (pid, count, sum));
        assert!(restored.3 >= at);
        println!(
            "VERIFIED run={n} pid={pid} count={count} checksum={sum:016x} hash={} released={} checked_us={} steps_us={:?}",
            report.digest,
            report.released,
            started.elapsed().as_micros(),
            report.steps
        );
        if matches!(n, 1 | 2 | 3 | 100) {
            let host = Instant::now();
            assert_eq!(vm.type_in(b"s"), 1);
            let ns: u64 = console
                .line(vm, "SLEEP ")
                .await
                .parse()
                .expect("guest sleep in ns");
            let elapsed = host.elapsed();
            let later = console.count(vm).await;
            println!("CLOCK run={n} sleep_ns={ns} host_ns={}", elapsed.as_nanos());
            assert_eq!(ns / 1_000_000_000, 1);
            assert_eq!(elapsed.as_secs(), 1);
            assert!(later.3 >= restored.3 + ns);
            assert_eq!((later.0, later.1, later.2), (pid, count, sum));
        }
    }
    assert!(
        !matches!(fault, Fault::Release | Fault::Half),
        "release error went unnoticed"
    );
    vm.unmark(&mark).expect("unmark");
    assert!(vm.rewind(&mark).is_err());
    assert!(!vm.is_parked());
    println!("UNMARKED stale handle refused, VM running");
}

async fn challenge(vm: &Vm, console: &mut Console, nonce: u32) {
    let mut command = [b'q'; 5];
    command[1..].copy_from_slice(&nonce.to_ne_bytes());
    assert_eq!(vm.type_in(&command), command.len());
    let reply = console.line(vm, "BOTH ").await;
    match reader::reply(&reply, nonce) {
        Reply::Right => {}
        Reply::Wrong => panic!("wrong nonce, expected {nonce}, got {reply:?}"),
        Reply::Damaged => panic!("damaged reply for {nonce}: {reply:?}"),
    }
}

async fn under_load(vm: &mut Vm, console: &mut Console, case: &str) {
    let wide = matches!(case, "wide" | "sample");
    let watch = if wide {
        Some(
            console
                .line(vm, "PROGRESS ")
                .await
                .parse::<u64>()
                .expect("progress page"),
        )
    } else {
        None
    };
    assert!(
        console
            .line(vm, "READY ")
            .await
            .starts_with("unix tcp direct timer fork")
    );
    let (fault, rounds) = match case {
        "speed-all" | "speed-runs" | "speed-hot" => (Fault::None, 120),
        "speed-pair" => (Fault::None, 240),
        "load" | "wide" => (Fault::None, 1000),
        "sample" => (Fault::None, 10),
        "short" => (Fault::None, 10),
        "two" => (Fault::None, 100),
        "queue" => (Fault::Queue, 1),
        "held" => (Fault::Held, 1),
        "serial" => (Fault::Serial, 1),
        "ioapic" => (Fault::Ioapic, 1),
        "early" => (Fault::Early, 1),
        "t3" => (Fault::Offset, 2),
        _ => panic!("unrecognised case {case}"),
    };
    let speed = case.starts_with("speed-");
    let mut seed =
        std::env::var("VIRTAX_TRY_SEED").map_or(0x51ed270b_u32, |s| s.parse().expect("seed"));
    assert_ne!(seed, 0);
    println!("LOAD seed={seed} rounds={rounds} full_every=25");
    assert_eq!(vm.type_in(b"w"), 1);
    console.line(vm, "BUSY ").await;
    let mut mark = vm.mark().expect("mark under load");
    mark.set_policy(match case {
        "two" | "wide" | "speed-hot" => Policy::Hot,
        "speed-runs" => Policy::Runs,
        _ => Policy::All,
    });
    console.reader.mark();
    let mut marked_forks = 0;
    let mut crossed = 0;
    if let Some(gpa) = watch {
        let value = mark.watch(gpa).expect("watch guest progress");
        marked_forks = value >> 32;
        println!("AT_MARK loops={} forks={marked_forks}", value as u32);
    }
    println!("MARK hash={}", mark.digest);
    // Require one completed direct read after marking. A time delay alone
    // can leave both the old and restored queue at exactly the same index.
    challenge(vm, console, 0).await;
    let mut delay = 0;
    for n in 1..=rounds {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        // Adjacent pairs share a requested delay but never a nonce. Reverse
        // the order on alternate pairs so both paths run first equally often.
        if case != "speed-pair" || n % 2 == 1 {
            delay = seed % if wide { 300_000 } else { 8000 };
        }
        if case == "speed-pair" {
            let policy = if matches!(n % 4, 1 | 0) {
                Policy::All
            } else {
                Policy::Runs
            };
            mark.set_policy(policy);
            println!("PAIR run={n} policy={policy:?}");
        }
        // Exercise a new interruption point rather than waiting for idle.
        tokio::time::sleep(Duration::from_micros(u64::from(delay))).await;
        let full = n == 1 || n % 25 == 0 || n == rounds;
        let started = Instant::now();
        if let Some(event) = vm.fallen() {
            console.cut(n);
            panic!("guest fell before rewind {n}: {event:?}");
        }
        let result = vm.rewind_checked(&mark, fault, full);
        let report = result.unwrap_or_else(|e| {
            assert!(vm.is_parked());
            panic!("REFUSED {case} run={n} parked=true: {e:#}");
        });
        if full {
            assert_eq!(report.digest, mark.digest);
        }
        let rewind_us = started.elapsed().as_micros();
        console.cut(n);
        challenge(vm, console, seed).await;
        let answered_us = started.elapsed().as_micros();
        if speed || case == "two" || wide {
            let (calls, kept) = (report.calls, report.retained);
            println!(
                "SPEED run={n} kept={kept} calls={calls} rewind_us={rewind_us} answered_us={answered_us} steps_us={:?}",
                report.steps
            );
        }
        if let Some(progress) = report.progress {
            let loops = progress as u32;
            let forks = progress >> 32;
            assert_eq!(forks, u64::from(loops / 16));
            if forks > marked_forks {
                crossed += 1;
            }
            println!(
                "WORK run={n} loops={loops} forks={forks} rewind_us={rewind_us} answered_us={answered_us} steps_us={:?}",
                report.steps
            );
        }
        println!(
            "CHECK run={n} delay_us={delay} nonce={seed} pages={} full={full}",
            report.released
        );
    }
    if wide {
        println!("CROSSED runs={crossed}");
        if case == "wide" {
            assert!(
                crossed >= 200,
                "too few rewinds crossed fork and MADV_DONTNEED"
            );
        }
    }
    vm.unmark(&mark).expect("unmark");
}

async fn survival(
    vm: &mut Vm,
    console: &mut Console,
    ended: &mut tokio::sync::mpsc::UnboundedReceiver<virtax_vmm::vm::Ending>,
    case: &str,
) {
    use virtax_vmm::vm::Ending;
    console.line(vm, "READY ").await;
    if case == "capture" {
        let Err(error) = vm.mark_with(Fault::Capture) else {
            panic!("bad mark accepted")
        };
        assert!(error.to_string().contains("injected capture failure"));
        assert!(!vm.is_parked());
        challenge(vm, console, 42).await;
        let mark = vm.mark().expect("can mark after a capture error");
        vm.unmark(&mark).expect("unmark");
        challenge(vm, console, 43).await;
        println!("RECOVERED failed mark resumed and a new mark was possible");
        return;
    }
    let mut mark = vm
        .mark_with(if case == "end" {
            Fault::Port
        } else {
            Fault::None
        })
        .expect("mark idle machine");
    if case == "fall" {
        mark.set_policy(Policy::Hot);
    }
    let command = match case {
        "panic" => b"c",
        "power" | "end" | "fall" => b"p",
        _ => b"r",
    };
    console.reader.mark();
    console.reader.panic_expected = case == "panic";
    for n in 1..=20 {
        assert_eq!(vm.type_in(command), 1);
        let event = tokio::time::timeout(Duration::from_secs(45), async {
            loop {
                if let Some(event) = vm.fallen() {
                    break event;
                }
                tokio::select! {
                    ending=ended.recv()=>panic!("machine ended instead of parking: {ending:?}"),
                    ()=tokio::time::sleep(Duration::from_millis(1))=>{}
                }
            }
        })
        .await
        .unwrap_or_else(|_| console.timeout(vm, "guest shutdown"));
        if case == "fall" {
            assert!(vm.unmark(&mark).is_err(), "unmarked a fallen VM");
            tokio::time::timeout(Duration::from_secs(5), async {
                while !vm.is_parked() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|_| console.timeout(vm, "both processors parked"));
            println!("FALL run={n} parked=true unmark=refused");
        }
        assert_eq!(
            event.0,
            if matches!(case, "power" | "fall") {
                Ending::PowerOff
            } else {
                Ending::Reset
            }
        );
        if case == "triple" {
            assert_eq!(event.1, "KVM");
        }
        if case == "reboot" {
            assert_ne!(event.1, "KVM");
        }
        let report = vm
            .rewind(&mark)
            .unwrap_or_else(|e| panic!("death {case} rewind {n}: {e:#}"));
        assert_eq!(report.digest, mark.digest);
        console.cut(n);
        challenge(vm, console, n).await;
        if case == "panic" {
            assert_eq!(console.reader.panics, n as usize);
        }
        println!(
            "SURVIVED case={case} run={n} event={:?} source={} pages={} hash={} kept={}",
            event.0, event.1, report.released, report.digest, report.retained
        );
    }
    vm.unmark(&mark).expect("unmark after shutdown");
}

async fn orders(storage: Storage, path: &std::path::Path, stop: CancellationToken, lab: &Lab) {
    use tokio_stream::wrappers::ReceiverStream;
    use virtax_vmm::{
        orders::Orders, proto as wire, rewind_answer::Refusal, vmm_client::VmmClient,
        vmm_server::VmmServer,
    };
    let socket = path.join("orders.sock");
    let orders =
        Orders::new(storage, path.into(), stop.clone()).prove(std::num::NonZeroU64::new(2));
    let router = Server::builder().add_service(VmmServer::new(orders));
    let serving = {
        let socket = socket.clone();
        let stop = stop.clone();
        tokio::spawn(async move { virtax_program::serve_unix(router, &socket, stop).await })
    };
    let began = Instant::now();
    while !socket.exists() {
        assert!(began.elapsed() < Duration::from_secs(10));
        tokio::task::yield_now().await;
    }
    let mut vmm = VmmClient::new(virtax_program::unix_channel(socket));
    let (_typing, typed) = tokio::sync::mpsc::channel(16);
    let mut console = vmm
        .console(ReceiverStream::new(typed))
        .await
        .expect("follow console")
        .into_inner();
    vmm.take(wire::TakeRequest {
        machine: Some(machine(1, lab.region.size.0, None).into()),
        fittings: Some(wire::Fittings {
            boot: Some(wire::fittings::Boot::Kernel(wire::KernelBoot {
                kernel: wanted("VIRTAX_TRY_KERNEL"),
                command_line: "console=ttyS0 root=/dev/vda ro init=/init panic=-1".into(),
                initramfs: None,
            })),
            memory: Some(lab.name.to_string()),
            ..Default::default()
        }),
    })
    .await
    .expect("take machine");
    vmm.start(wire::StartRequest::default())
        .await
        .expect("start guest");
    tokio::time::timeout(Duration::from_secs(40), async {
        let mut text = String::new();
        while !text.contains("READY unix tcp direct timer fork") {
            let next = console
                .message()
                .await
                .expect("read console")
                .expect("console closed");
            text.push_str(&String::from_utf8_lossy(&next.bytes));
            assert!(!text.contains("Kernel panic"), "{text}");
        }
        assert!(text.contains("GUEST uname -r 6.18.66"));
    })
    .await
    .expect("guest ready");
    let stale = wire::RewindRequest {
        mark: "old".into(),
        full: false,
    };
    assert_eq!(
        vmm.rewind(stale.clone())
            .await
            .expect("rewind without mark")
            .into_inner()
            .refusal(),
        Refusal::NoMark
    );
    let answer = vmm
        .mark(wire::MarkRequest {})
        .await
        .expect("mark")
        .into_inner();
    assert_eq!(answer.refusal(), Refusal::None);
    assert_eq!(answer.ram_sha256.len(), 64);
    assert_eq!(
        vmm.mark(wire::MarkRequest {})
            .await
            .expect("second mark")
            .into_inner()
            .refusal(),
        Refusal::Busy
    );
    assert_eq!(
        vmm.rewind(stale)
            .await
            .expect("stale rewind")
            .into_inner()
            .refusal(),
        Refusal::StaleMark
    );
    assert!(vmm.pause(wire::PauseRequest {}).await.is_err());
    println!(
        "RPC no_mark busy stale_mark pause_refused mark={}",
        answer.ram_sha256
    );
    for n in 1..=3 {
        let reply = vmm
            .rewind(wire::RewindRequest {
                mark: answer.mark.clone(),
                full: n == 3,
            })
            .await
            .expect("rewind")
            .into_inner();
        assert_eq!(reply.refusal(), Refusal::None);
        assert_eq!(reply.steps.last().expect("step timings").name, "resume");
        assert_eq!(
            reply.ram_sha256,
            if n == 1 { "" } else { &answer.ram_sha256 }
        );
        println!(
            "RPC rewind={n} pages={} steps={} digest={}",
            reply.released,
            reply.steps.len(),
            reply.ram_sha256
        );
    }
    let reply = vmm
        .unmark(wire::UnmarkRequest { mark: answer.mark })
        .await
        .expect("unmark")
        .into_inner();
    assert_eq!(reply.refusal(), Refusal::None);
    vmm.stop(wire::StopRequest::default()).await.expect("stop");
    drop(console);
    drop(vmm);
    stop.cancel();
    serving.await.expect("orders task").expect("serve orders");
}
