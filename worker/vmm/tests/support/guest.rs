use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use tonic::{Request, Response, Status};
use virtax_machine::{
    Block, BlockName, Blocks, Boot, By, Bytes, Machine, MachineAddress, MachineId, Most, Net,
    NetName, VolumeName,
};
use virtax_storage::storage_server;
use virtax_storage::{AttachAnswer, AttachRequest, DetachAnswer, DetachRequest};
use virtax_vmm::fitting::Fittings;
use virtax_vmm::storage::Storage;
use virtax_vmm::vm::{Backing, Beginning, Ending, Setup, Vm};

pub const VOLUME: &str = "virtax-try-root";

pub fn wanted(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

#[derive(Default)]
pub struct Ledger {
    pub attached: Vec<String>,
    pub detached: Vec<String>,
}

#[derive(Clone)]
pub struct StandIn {
    pub volumes: BTreeSet<String>,
    pub ledger: Arc<Mutex<Ledger>>,
}

#[tonic::async_trait]
impl storage_server::Storage for StandIn {
    async fn attach(
        &self,
        request: Request<AttachRequest>,
    ) -> Result<Response<AttachAnswer>, Status> {
        let volume = request.into_inner().volume;
        if !self.volumes.contains(&volume) {
            return Err(Status::not_found("no such volume"));
        }
        self.ledger
            .lock()
            .expect("the lock is not poisoned")
            .attached
            .push(volume.clone());
        Ok(Response::new(AttachAnswer {
            attached: volume,
            ..Default::default()
        }))
    }

    async fn detach(
        &self,
        request: Request<DetachRequest>,
    ) -> Result<Response<DetachAnswer>, Status> {
        let volume = request.into_inner().volume;
        self.ledger
            .lock()
            .expect("the lock is not poisoned")
            .detached
            .push(volume.clone());
        Ok(Response::new(DetachAnswer {
            detached: volume,
            ..Default::default()
        }))
    }
}

pub struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn serve_volume(disk: &Path, socket: &Path, queues: u16, writable: bool) -> Daemon {
    let access = if writable { "on" } else { "off" };
    let program =
        optional("VIRTAX_TRY_STORAGE_DAEMON").unwrap_or_else(|| "qemu-storage-daemon".into());
    let child = Command::new(program)
        .arg("--blockdev")
        .arg(format!(
            "driver=file,node-name=disk,filename={}",
            disk.display()
        ))
        .arg("--export")
        .arg(format!(
            "type=vhost-user-blk,id=export,node-name=disk,addr.type=unix,addr.path={},writable={access},num-queues={queues}",
            socket.display()
        ))
        .spawn()
        .expect("qemu-storage-daemon starts");
    let started = Instant::now();
    while !socket.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "qemu-storage-daemon never listened"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    Daemon(child)
}

pub fn optional(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

pub fn machine(cpus: u32, memory: u64, address: Option<&str>) -> Machine {
    let root = Block {
        name: BlockName::from("root"),
        volume: VolumeName::from(VOLUME),
    };
    Machine {
        id: MachineId::from("virtax-try"),
        cpus,
        memory: Bytes(memory),
        most: Most {
            cpus,
            memory: Bytes(memory),
        },
        blocks: Blocks {
            first: root,
            rest: Vec::new(),
        },
        boot: Boot {
            by: By::Kernel,
            block: BlockName::from("root"),
        },
        nets: address
            .map(|address| Net {
                name: NetName::from("eth0"),
                address: MachineAddress::from(address),
            })
            .into_iter()
            .collect(),
    }
}

pub fn start(
    machine: &Machine,
    fittings: &Fittings,
    backing: &Backing,
    storage: &Storage,
    out: virtax_vmm::vm::serial::Output,
    state: Option<&virtax_vmm::proto::saved::State>,
) -> (Vm, mpsc::UnboundedReceiver<Ending>) {
    let (endings, ended) = mpsc::unbounded_channel();
    let setup = Setup {
        machine,
        fittings,
        memory: backing,
        storage,
        assets: None,
        out,
        endings,
    };
    let beginning = match state {
        Some(state) => Beginning::Carry(state),
        None => Beginning::Boot,
    };
    (
        Vm::start(setup, beginning).expect("the machine starts"),
        ended,
    )
}
