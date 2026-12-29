// A live attach service and a fresh scratch map on every new vhost session.
// Only the attach replies and the counted backing volume are stand-ins.
use std::os::unix::net::UnixListener;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;
use virtax_storage::vhost::{self as server, Block};
use vmm_sys_util::eventfd::EventFd;

use super::super::{Activated, Unjoined};
use super::*;

#[derive(Default)]
struct Base(AtomicUsize);

impl Block for Base {
    type Error = std::io::Error;
    fn size(&self) -> u64 {
        8192
    }
    fn read(&self, _: u64, data: &mut [u8]) -> std::io::Result<()> {
        data.fill(0);
        Ok(())
    }
    fn write(&self, _: u64, _: &[u8]) -> std::io::Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn write_zeroes(&self, _: u64, _: u64) -> std::io::Result<()> {
        panic!("base zero")
    }
    fn discard(&self, _: u64, _: u64) -> std::io::Result<()> {
        panic!("base discard")
    }
    fn flush(&self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Default)]
struct Attach(Arc<AtomicUsize>);

#[tonic::async_trait]
impl virtax_storage::storage_server::Storage for Attach {
    async fn attach(
        &self,
        request: tonic::Request<virtax_storage::AttachRequest>,
    ) -> Result<tonic::Response<virtax_storage::AttachAnswer>, tonic::Status> {
        Ok(tonic::Response::new(virtax_storage::AttachAnswer {
            attached: request.into_inner().volume,
            attachment: self.0.fetch_add(1, Ordering::SeqCst) as u64 + 1,
        }))
    }
    async fn detach(
        &self,
        request: tonic::Request<virtax_storage::DetachRequest>,
    ) -> Result<tonic::Response<virtax_storage::DetachAnswer>, tonic::Status> {
        Ok(tonic::Response::new(virtax_storage::DetachAnswer {
            detached: request.into_inner().volume,
            superseded: false,
        }))
    }
}

fn memory() -> GuestMemoryMmap {
    let file = vmm_sys_util::tempfile::TempFile::new().unwrap().into_file();
    file.set_len(0x10000).unwrap();
    GuestMemoryMmap::from_ranges_with_files([(
        GuestAddress(0),
        0x10000,
        Some(vm_memory::FileOffset::new(file, 0)),
    )])
    .unwrap()
}

// Submit a guest write over the ring, without KVM or an interrupt route.
fn write(block: &mut VhostUserBlock, mem: &GuestMemoryMmap, running: bool) {
    let link = block.link.as_mut().unwrap();
    let mut q = Queue::new(256).unwrap();
    q.set_size(16);
    q.set_desc_table_address(Some(0x1000), Some(0));
    q.set_avail_ring_address(Some(0x2000), Some(0));
    q.set_used_ring_address(Some(0x3000), Some(0));
    q.set_ready(true);
    let kick = EventFd::new(0).unwrap();
    let front = &mut link.frontend;
    front.set_vring_num(0, 16).unwrap();
    front.set_vring_addr(0, &ring(mem, &q).unwrap()).unwrap();
    front.set_vring_base(0, 0).unwrap();
    front.set_vring_kick(0, &kick).unwrap();
    front.set_vring_enable(0, true).unwrap();
    for (n, at, len, flags) in [
        (0u16, 0x8000u64, 16u32, 1u16),
        (1, 0x9000, 4096, 1),
        (2, 0xa000, 1, 2),
    ] {
        let d = 0x1000 + 16 * u64::from(n);
        mem.write_obj(at, GuestAddress(d)).unwrap();
        mem.write_obj(len, GuestAddress(d + 8)).unwrap();
        mem.write_obj(flags, GuestAddress(d + 12)).unwrap();
        mem.write_obj(n + 1, GuestAddress(d + 14)).unwrap();
    }
    mem.write_obj(1u32, GuestAddress(0x8000)).unwrap();
    mem.write_obj(0x55u8, GuestAddress(0x9000)).unwrap();
    mem.write_obj(0xffu8, GuestAddress(0xa000)).unwrap();
    mem.write_obj(1u16, GuestAddress(0x2002)).unwrap();
    kick.write(1).unwrap();
    let now = Instant::now();
    while mem.read_obj::<u16>(GuestAddress(0x3002)).unwrap() != 1 {
        assert!(now.elapsed() < PATIENCE, "unanswered write");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(mem.read_obj::<u8>(GuestAddress(0xa000)).unwrap(), 0);
    if !running {
        assert_eq!(front.get_vring_base(0).unwrap(), 1);
    }
}

#[derive(Debug, PartialEq)]
enum Case {
    Running,
    Parked,
    Reset,
    Ordinary,
    Ready,
}

fn check(case: Case) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let blocks = dir.path().join("blocks.sock");
    let storage = crate::storage::Storage::new(&blocks, runtime.handle().clone());
    let attach = Attach::default();
    let stop = tokio_util::sync::CancellationToken::new();
    let router = tonic::transport::Server::builder().add_service(
        virtax_storage::storage_server::StorageServer::new(attach.clone()),
    );
    let (at, token) = (blocks.clone(), stop.clone());
    runtime.spawn(async move { virtax_program::serve_unix(router, &at, token).await });
    let start = Instant::now();
    while !blocks.exists() {
        assert!(start.elapsed() < PATIENCE);
        std::thread::sleep(Duration::from_millis(1));
    }
    let volume = VolumeName::from("disk");
    let name = virtax_machine::BlockName::from("boot");
    std::fs::create_dir(dir.path().join("vhost")).unwrap();
    let listener =
        UnixListener::bind(crate::storage::socket(&dir.path().join("vhost"), &volume)).unwrap();
    let base = Arc::new(Base::default());
    let (tx, rx) = mpsc::channel();
    let serving = base.clone();
    // The listener stays up across the hangup. Accept only the first and
    // a possible replacement, and use a bounded wait for both.
    listener.set_nonblocking(true).unwrap();
    let until = stop.clone();
    let server = std::thread::spawn(move || {
        let began = Instant::now();
        while !until.is_cancelled() {
            let stream = match listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(began.elapsed() < Duration::from_secs(30));
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            stream.set_nonblocking(false).unwrap();
            let scratch = Arc::new(server::scratch::Scratch::new(serving.clone(), 2).unwrap());
            tx.send((stream.try_clone().unwrap(), scratch.clone()))
                .unwrap();
            std::thread::spawn(move || {
                let watcher =
                    server::Watcher::start(Arc::new(super::tests::Plenty), server::BUDGET).unwrap();
                let end = stream.try_clone().unwrap();
                let result = server::serve(
                    stream,
                    scratch,
                    [0; server::ID_BYTES],
                    1,
                    server::Around {
                        channel: &server::Channel::default(),
                        watcher: &watcher,
                        volume: "disk",
                        mapped: &Arc::default(),
                    },
                );
                let _ = end.shutdown(Shutdown::Both);
                if let Err(e) = result {
                    eprintln!("session: {e:?}");
                }
            });
        }
    });
    let mut block = VhostUserBlock::pending(storage, volume, name, 1, 1);
    block.join().unwrap();
    let (socket, original) = rx.recv_timeout(PATIENCE).unwrap();
    let mend = block.rejoiner().unwrap();
    let keep = |f: &mut dyn FnMut()| {
        f();
        true
    };
    if case == Case::Ready {
        mend(&keep).unwrap();
    }
    let marked = case != Case::Ordinary;
    if marked {
        block.scratch().unwrap().mark_for_test(case == Case::Reset);
    }
    let activate = |block: &mut VhostUserBlock, activated, mem: &GuestMemoryMmap| {
        block.activate(Activation {
            activated,
            memory: mem.clone(),
            features: VERSION_1,
            queues: vec![],
        })
    };
    // The test drives a 16-entry ring directly, without a KVM interrupt.
    // Supply the size normally taken from the driver's queue at activation.
    let prepare = |block: &mut VhostUserBlock| {
        let (description, file) = block
            .link
            .as_mut()
            .unwrap()
            .frontend
            .get_inflight_fd(&VhostUserInflight::new(0, 0, 1, 16))
            .unwrap();
        block.region = Some(Region { description, file });
    };
    prepare(&mut block);
    let first = memory();
    activate(&mut block, Activated::AfterPause, &first).unwrap();
    if marked {
        write(&mut block, &first, case == Case::Running);
        assert_eq!(original.pages(), 1);
        assert_eq!(base.0.load(Ordering::SeqCst), 0);
    }
    if case == Case::Reset {
        block.reset().end();
        prepare(&mut block);
        let same = memory();
        activate(&mut block, Activated::ByDriver, &same).unwrap();
        write(&mut block, &same, false);
        assert_eq!(base.0.load(Ordering::SeqCst), 0);
        block.reset().end();
        prepare(&mut block);
    } else if case != Case::Running {
        block.quiesce().unwrap();
    }
    socket.shutdown(Shutdown::Both).unwrap();
    let mend_failed = if matches!(case, Case::Running | Case::Ordinary) {
        match mend(&keep) {
            Ok(()) => false,
            Err(Unjoined::Failed(e)) => {
                assert!(e.to_string().contains("scratch"));
                true
            }
            Err(e) => panic!("{e:?}"),
        }
    } else {
        false
    };
    let next = memory();
    let result = activate(
        &mut block,
        if case == Case::Reset {
            Activated::ByDriver
        } else {
            Activated::AfterPause
        },
        &next,
    );
    if result.is_ok() {
        write(&mut block, &next, false);
    }
    let writes = base.0.load(Ordering::SeqCst);
    let count = attach.0.load(Ordering::SeqCst);
    drop(block);
    stop.cancel();
    server.join().unwrap();
    println!(
        "{case:?} attached={count} resumed={} base_writes={writes}",
        result.is_ok()
    );
    assert_eq!(writes, usize::from(!marked), "base write after mark");
    assert_eq!(count, if case == Case::Ready || !marked { 2 } else { 1 });
    assert_eq!(mend_failed, case == Case::Running);
    if marked {
        assert!(format!("{:#}", result.unwrap_err()).contains("scratch"));
    } else {
        result.unwrap();
    }
}

#[test]
fn broken_while_running() {
    check(Case::Running);
}
#[test]
fn broken_while_parked() {
    check(Case::Parked);
}
#[test]
fn driver_reset_after_unmark() {
    check(Case::Reset);
}
#[test]
fn ordinary_can_rejoin() {
    check(Case::Ordinary);
}
#[test]
fn cannot_take_a_link_opened_before_mark() {
    check(Case::Ready);
}
