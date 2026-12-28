//! Use the storage server's actual block queues with an independent file witness.
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use virtax_vmm::vm::rewind::Policy;

use super::{Console, VOLUME, Vm, wanted};
use sha2::{Digest, Sha256};
use virtax_storage::vhost::{
    self,
    scratch::{MARK, Orders, REWIND, STATUS, Scratch, UNMARK},
};

const SIZE: u64 = 384 << 20;

struct Backing {
    file: File,
    writes: AtomicU64,
    flushes: AtomicU64,
}

impl Backing {
    fn digest(&self) -> String {
        let mut hash = Sha256::new();
        let mut buf = vec![0; 1 << 20];
        for at in (0..SIZE).step_by(buf.len()) {
            self.file
                .read_exact_at(&mut buf, at)
                .expect("read backing file for digest");
            hash.update(&buf);
        }
        use std::fmt::Write;
        let mut digest = String::new();
        for byte in hash.finalize() {
            write!(digest, "{byte:02x}").expect("digest");
        }
        digest
    }

    fn counters(&self) -> (u64, u64) {
        (self.writes.load(SeqCst), self.flushes.load(SeqCst))
    }
}

impl vhost::Block for Backing {
    type Error = io::Error;
    fn size(&self) -> u64 {
        SIZE
    }
    fn read(&self, at: u64, into: &mut [u8]) -> io::Result<()> {
        self.file.read_exact_at(into, at)
    }
    fn write(&self, at: u64, data: &[u8]) -> io::Result<()> {
        self.writes.fetch_add(1, SeqCst);
        self.file.write_all_at(data, at)
    }
    fn write_zeroes(&self, at: u64, len: u64) -> io::Result<()> {
        self.write(at, &vec![0; len as usize])
    }
    fn discard(&self, at: u64, len: u64) -> io::Result<()> {
        self.write_zeroes(at, len)
    }
    fn flush(&self) -> io::Result<()> {
        self.flushes.fetch_add(1, SeqCst);
        self.file.sync_data()
    }
}

// Measure exactly at the order, while the server still has the rings stopped.
// A running, unfrozen guest may submit fresh writes before vm.mark returns.
struct Witness {
    scratch: Arc<Scratch<Backing>>,
    backing: Arc<Backing>,
    baseline: OnceLock<(u64, u64)>,
}

impl Orders for Witness {
    fn status(&self) -> [u8; STATUS] {
        self.scratch.status()
    }
    fn order(&self, op: u8, running: usize) -> io::Result<()> {
        let before = self.backing.counters();
        let pages = self.scratch.pages();
        self.scratch.order(op, running)?;
        assert_eq!(running, 0);
        let after = self.backing.counters();
        match op {
            MARK => {
                assert_eq!(after, (before.0, before.1 + 1));
                assert_eq!(self.scratch.pages(), 0);
                self.baseline.set(after).expect("single mark");
            }
            REWIND => assert_eq!(self.scratch.pages(), 0),
            UNMARK => assert_eq!(self.scratch.pages(), pages),
            _ => unreachable!(),
        }
        assert_eq!(self.baseline.get(), Some(&after));
        Ok(())
    }
}

impl vhost::Block for Witness {
    type Error = <Scratch<Backing> as vhost::Block>::Error;
    fn scratch(&self) -> Option<&dyn Orders> {
        Some(self)
    }
    fn size(&self) -> u64 {
        self.scratch.size()
    }
    fn read(&self, at: u64, into: &mut [u8]) -> Result<(), Self::Error> {
        self.scratch.read(at, into)
    }
    fn write(&self, at: u64, data: &[u8]) -> Result<(), Self::Error> {
        self.scratch.write(at, data)
    }
    fn discard(&self, at: u64, len: u64) -> Result<(), Self::Error> {
        self.scratch.discard(at, len)
    }
    fn write_zeroes(&self, at: u64, len: u64) -> Result<(), Self::Error> {
        self.scratch.write_zeroes(at, len)
    }
    fn flush(&self) -> Result<(), Self::Error> {
        self.scratch.flush()
    }
}

pub struct Lab {
    witness: Arc<Witness>,
    backing: Arc<Backing>,
    scratch: Arc<Scratch<Backing>>,
    server: std::thread::JoinHandle<io::Result<()>>,
}

impl Lab {
    pub fn new(template: &Path, socket: &Path, ordinary: bool) -> Self {
        let image = File::open(template).expect("open read-only template");
        let meta = image.metadata().expect("template size");
        assert!(meta.is_file() && meta.len() == SIZE);
        let mut label = [0; 12];
        image
            .read_exact_at(&mut label, 1144)
            .expect("read filesystem label");
        assert_eq!(&label, b"MULLIGAN_LAB");
        // Never use the source image, a block device or an existing file.
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(wanted("VIRTAX_TRY_BACKING"))
            .expect("new disposable backing");
        assert_eq!(
            io::copy(&mut image.take(SIZE), &mut file).expect("copy complete template"),
            SIZE
        );
        let backing = Arc::new(Backing {
            file,
            writes: AtomicU64::new(0),
            flushes: AtomicU64::new(0),
        });
        let scratch = Arc::new(
            Scratch::new(backing.clone(), (SIZE / 4096) as usize).expect("scratch worker starts"),
        );
        let listener = UnixListener::bind(socket).expect("bind volume socket");
        let witness = Arc::new(Witness {
            scratch: scratch.clone(),
            backing: backing.clone(),
            baseline: OnceLock::new(),
        });
        let served = witness.clone();
        let server = std::thread::spawn(move || {
            let watcher =
                vhost::Watcher::start(Arc::new(vhost::FileSystem(std::env::temp_dir())), 0)?;
            let (stream, _) = listener.accept()?;
            let around = vhost::Around {
                channel: &vhost::Channel::default(),
                watcher: &watcher,
                volume: VOLUME,
                mapped: &Arc::default(),
            };
            if ordinary {
                vhost::serve(
                    stream,
                    served.backing.clone(),
                    [7; vhost::ID_BYTES],
                    1,
                    around,
                )
            } else {
                vhost::serve(stream, served, [7; vhost::ID_BYTES], 1, around)
            }
        });
        Self {
            witness,
            backing,
            scratch,
            server,
        }
    }

    pub fn close(self) {
        self.server
            .join()
            .expect("block server")
            .expect("serve scratch volume");
    }

    pub async fn exercise(&self, vm: &mut Vm, console: &mut Console, case: &str, ram: &super::Lab) {
        assert_eq!(
            console.line(vm, "DISK ").await,
            "ready postgres=16 root=vda"
        );
        let live = case == "disk-unfrozen";
        let status = console.line(vm, "DISK ").await;
        if live {
            assert!(
                status
                    .strip_prefix("live dirty_kib=")
                    .and_then(|v| v.parse::<u64>().ok())
                    .is_some_and(|kb| kb >= 1024)
            );
        } else {
            assert_eq!(status, "frozen");
        }
        if case == "ordinary" {
            let err = vm.mark().err().expect("ordinary disk refused");
            println!("REFUSED ordinary {err:#}");
            assert!(format!("{err:#}").contains("volume has no scratch layer"));
            assert!(!vm.is_parked());
            assert_eq!(vm.type_in(b"v"), 1);
            assert_eq!(console.line(vm, "DISK ").await, "empty amcheck=ok");
            assert_eq!(vm.fallen(), None);
            assert!(self.witness.baseline.get().is_none());
            println!("ORDINARY running=true guest=ok");
            return;
        }
        let before = self.backing.counters();
        let mut mark = vm.mark().expect("mark scratch root");
        console.reader.mark();
        let counters = *self.witness.baseline.get().expect("mark confirmed");
        assert_eq!(self.backing.counters(), counters);
        if !live {
            assert_eq!(counters, (before.0, before.1 + 1));
            assert_eq!(self.scratch.pages(), 0);
        }
        let hash = self.backing.digest();
        println!(
            "BASE writes={} flushes={} mark_flush=1 sha256={hash} ram={}",
            counters.0, counters.1, mark.digest
        );
        let (rounds, extra) = match case {
            "disk" => (200u32, 3),
            "disk-smoke" => (1, 3),
            "disk-unfrozen" => (20, 0),
            "disk-all" | "disk-hot" => (50, 0),
            _ => unreachable!(),
        };
        mark.set_policy(if case == "disk-hot" {
            Policy::Hot
        } else {
            Policy::All
        });
        let mut common: Option<BTreeSet<u64>> = None;
        for n in 1..=rounds + extra {
            let (op, answer) = if n <= rounds {
                let mut input = vec![b'i'];
                input.extend(n.to_le_bytes());
                (input, format!("inserted {n} checkpoint"))
            } else {
                match n - rounds {
                    1 => (vec![b'd'], String::from("removed rc=")),
                    2 => (vec![b'm'], String::from("formatted label=REPLACED")),
                    _ => (vec![b'f'], String::from("full")),
                }
            };
            console.reader.replacing_root = op[0] == b'm';
            assert_eq!(vm.type_in(&op), op.len());
            let got = console.line(vm, "DISK ").await;
            if op[0] == b'd' {
                assert!(matches!(got.as_str(), "removed rc=0" | "removed rc=1"));
            } else {
                assert_eq!(got, answer);
            }
            let pages = self.scratch.pages();
            assert!(pages > 0 && !self.scratch.needs_rewind());
            assert_eq!(self.backing.counters(), counters);
            assert_eq!(vm.fallen(), None);
            let full = n == 1 || n.is_multiple_of(25) || n >= rounds;
            if matches!(case, "disk-hot" | "disk-all") {
                // Sample outside the timer. A held page need not be dirty.
                let top = ram
                    .control
                    .regions()
                    .expect("regions")
                    .expect("list")
                    .into_iter()
                    .find(|r| r.memory.as_ref() == Some(&ram.name))
                    .expect("lab mapping")
                    .own;
                let held: BTreeSet<_> = ram
                    .control
                    .holds(&top)
                    .expect("holds")
                    .expect("top layer")
                    .into_iter()
                    .flat_map(|p| (p.from.0..p.from.0 + p.size.0).step_by(4096))
                    .collect();
                let intersection = common.get_or_insert_with(|| held.clone());
                intersection.retain(|page| held.contains(page));
                println!(
                    "HELD run={n} private={} common={}",
                    held.len(),
                    intersection.len()
                );
            }
            let started = Instant::now();
            let report = vm
                .rewind_checked(&mark, super::Fault::None, full)
                .expect("restore disk and RAM");
            let rewind_us = started.elapsed().as_micros();
            if full {
                assert_eq!(report.digest, mark.digest);
            }
            console.cut(n);
            console.reader.replacing_root = false;
            if !live {
                assert_eq!(self.scratch.pages(), 0);
            }
            assert_eq!(vm.type_in(b"v"), 1);
            assert_eq!(console.line(vm, "DISK ").await, "empty amcheck=ok");
            assert_eq!(self.backing.counters(), counters);
            assert_eq!(vm.fallen(), None);
            let verified_us = started.elapsed().as_micros();
            let kept = report.retained;
            println!(
                "MEMORY run={n} kept={kept} limit={} calls={}",
                report.limit, report.calls
            );
            let generation = u64::from_le_bytes(
                self.scratch.status()[8..16]
                    .try_into()
                    .expect("generation bytes"),
            );
            assert_eq!(generation, 1 + u64::from(n));
            let disk_us = report
                .steps
                .iter()
                .find(|(name, _)| name == "disk")
                .expect("disk timing present")
                .1;
            println!(
                "RETURN run={n} op={} pages={pages} generation={generation} full={full} disk_us={disk_us} writes=0 flushes=0 released={} kept={kept} rewind_us={rewind_us} verified_us={verified_us}",
                char::from(op[0]),
                report.released
            );
        }
        assert_eq!(vm.type_in(b"k"), 1);
        assert_eq!(console.line(vm, "DISK ").await, "kept 301 direct=written");
        assert!(self.scratch.pages() > 0);
        assert_eq!(self.backing.counters(), counters);
        vm.unmark(&mark).expect("keep the live root");
        assert_eq!(self.scratch.status()[16], UNMARK);
        assert_eq!(vm.type_in(b"u"), 1);
        assert_eq!(console.line(vm, "DISK ").await, "kept 301,302 direct=ok");
        assert_eq!(vm.fallen(), None);
        assert!(!self.scratch.needs_rewind());
        let after = self.backing.digest();
        println!(
            "BACKING writes={} flushes={} sha256={after}",
            self.backing.writes.load(SeqCst) - counters.0,
            self.backing.flushes.load(SeqCst) - counters.1
        );
        assert_eq!(after, hash);
        assert_eq!(self.backing.counters(), counters);
        println!("UNMARK scratch retained through attachment");
    }
}
