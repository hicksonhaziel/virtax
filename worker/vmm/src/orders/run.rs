//! A single local run order owns a mark. Never hold the machine lock
//! while waiting for a guest event. Only exchange jobs at a park barrier.
use super::{Held, Holding, Phase, Shared, lock};
use crate::vm::{
    arch,
    notebook::{Event, Kind},
    rewind::Fault,
};
use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{
    Weak,
    mpsc::{Receiver, RecvTimeoutError},
};
use std::time::{Duration, Instant};

// The worker puts the init arguments after "--". A trailing option
// would be passed to init instead of the kernel.
pub(super) fn configure_boot(line: &mut String) {
    line.insert_str(0, "mulligan.commands=3 ");
}

pub(super) fn can_pause(jobs: bool, marked: bool) -> Result<(), tonic::Status> {
    if jobs || marked {
        return Err(tonic::Status::failed_precondition("unmark before pausing"));
    }
    Ok(())
}

const CHECK: Duration = Duration::from_millis(20);

pub(super) struct Socket {
    path: Binding,
    listener: UnixListener,
    pub book: File,
}

// Keep the name with the machine. The worker can end the VMM before
// the accept thread wakes, and a late thread must never unlink a new run.
pub(super) struct Binding(PathBuf);

impl Drop for Binding {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Socket {
    pub fn bind(path: PathBuf) -> Result<Self> {
        // SAFETY: fixed name. Take ownership only on success.
        let fd = unsafe {
            libc::memfd_create(
                c"virtax-jobs".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: a fresh descriptor.
        let book = unsafe { File::from_raw_fd(fd) };
        book.set_len(arch::NOTEBOOK_SIZE)?;
        // SAFETY: live file and integer argument. Guest mappings must never shrink.
        if unsafe {
            libc::fcntl(
                fd,
                libc::F_ADD_SEALS,
                libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL,
            )
        } < 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        use std::os::unix::fs::MetadataExt;
        let dir = path.parent().context("missing run directory")?.metadata()?;
        ensure!(
            dir.mode() & 0o077 == 0,
            "use a private directory for rewind orders"
        );
        let listener = UnixListener::bind(&path).context("cannot bind the run socket")?;
        let socket = Self {
            path: Binding(path),
            listener,
            book,
        };
        socket.listener.set_nonblocking(true)?;
        Ok(socket)
    }

    pub fn watch(self, shared: Weak<Shared>, run: u64, events: Receiver<Event>) -> Binding {
        std::thread::spawn(move || {
            let mut machine = Machine { shared, run };
            if let Err(error) = Self::accept(&self.listener, &self.book, &mut machine, &events) {
                tracing::error!(error = format!("{error:#}"), "the local run ended");
            }
        });
        self.path
    }

    fn accept(
        listener: &UnixListener,
        book: &File,
        machine: &mut Machine,
        events: &Receiver<Event>,
    ) -> Result<()> {
        loop {
            match listener.accept() {
                Ok((peer, _)) => return serve(peer, book, machine, events),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    machine.with(|_| Ok(()))?;
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

trait Engine {
    fn boundary(
        &mut self,
        first: bool,
        period: u64,
        ready: impl FnOnce(bool, bool) -> Result<()>,
    ) -> Result<()>;
    fn finish(&mut self) -> Result<()>;
    fn abandon(&mut self);
}

struct Machine {
    shared: Weak<Shared>,
    run: u64,
}
impl Machine {
    fn with(&self, action: impl FnOnce(&mut Held) -> Result<()>) -> Result<()> {
        let shared = self.shared.upgrade().context("VMM ended")?;
        let mut holding = lock(&shared.holding);
        let Holding::Busy(held) = &mut *holding else {
            anyhow::bail!("machine deleted")
        };
        ensure!(
            held.run == self.run
                && held.jobs.is_some()
                && !held.ending
                && held.phase == Phase::Running
                && held.vm.is_some(),
            "machine stopped"
        );
        action(held)
    }
}

impl Engine for Machine {
    fn boundary(
        &mut self,
        first: bool,
        period: u64,
        ready: impl FnOnce(bool, bool) -> Result<()>,
    ) -> Result<()> {
        self.with(|held| {
            let vm = held.vm.as_mut().context("machine gone")?;
            if first {
                ensure!(held.mark.is_none(), "machine already marked");
                let mark = vm.mark_configured(period != 0, Fault::None, || ready(false, false))?;
                held.mark = Some((mark, 0));
            } else {
                let (mark, n) = held.mark.as_mut().context("mark gone")?;
                let full = period != 0 && (*n + 1).is_multiple_of(period);
                let report = vm.rewind_job(mark, full, ready)?;
                // Both cached init channels belong to the discarded vsock.
                held.connections = Default::default();
                *n += 1;
                tracing::info!(
                    job = *n,
                    full,
                    kept = report.retained,
                    released = report.released,
                    "job rewound"
                );
            }
            Ok(())
        })
    }

    fn finish(&mut self) -> Result<()> {
        self.with(|held| {
            let (mark, _) = held.mark.as_ref().context("mark gone")?;
            held.vm.as_mut().context("machine gone")?.unmark(mark)?;
            held.mark = None;
            held.jobs = None;
            Ok(())
        })
    }

    fn abandon(&mut self) {
        // Keep the run reserved and refuse capture or resume. Stop/delete
        // can still drop it, including after a failed restore.
        let _ = self.with(|held| {
            let vm = held.vm.as_ref().context("machine gone")?;
            if !vm.is_parked() {
                let _ = vm.pause();
            }
            Ok(())
        });
    }
}

fn serve(
    mut peer: UnixStream,
    book: &File,
    engine: &mut impl Engine,
    events: &Receiver<Event>,
) -> Result<()> {
    let result = drive(&mut peer, book, engine, events);
    if result.is_err() {
        engine.abandon();
    }
    result
}

fn drive(
    peer: &mut UnixStream,
    book: &File,
    engine: &mut impl Engine,
    events: &Receiver<Event>,
) -> Result<()> {
    peer.set_nonblocking(false)?;
    peer.set_read_timeout(Some(Duration::from_secs(30)))?;
    peer.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut order = [0; 12];
    peer.read_exact(&mut order)?;
    ensure!(&order[..4] == b"RUN3", "wrong run order");
    let period = u64::from_le_bytes(order[4..].try_into()?);
    // The local host opens this sealed file via its socket peer's pid.
    peer.write_all(&book.as_raw_fd().to_le_bytes())?;
    let mut first = true;
    let mut ms = 180_000u32;
    while ms != 0 {
        let until = Instant::now() + Duration::from_millis(ms.into());
        let event = loop {
            let left = until.saturating_duration_since(Instant::now());
            match events.recv_timeout(left.min(CHECK)) {
                Ok(event) => {
                    event.coordinator()?;
                    break Some(event.kind);
                }
                Err(RecvTimeoutError::Disconnected) => anyhow::bail!("guest stopped"),
                Err(RecvTimeoutError::Timeout) => {
                    let mut fd = libc::pollfd {
                        fd: peer.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: one valid descriptor, no wait. Any early
                    // data or EOF violates the request/reply order.
                    let n = unsafe { libc::poll(&raw mut fd, 1, 0) };
                    ensure!(n == 0, "controller disconnected or spoke out of turn");
                    if Instant::now() >= until {
                        break None;
                    }
                }
            }
        };
        if first {
            ensure!(event == Some(Kind::Mark), "expected a mark bell");
        }
        engine.boundary(first, period, |fell, limited| {
            // Once parked no processor can ring again for this epoch.
            // Only a single late result can belong to the expired job.
            let mut pending = events.try_iter().map(|e| e.kind);
            let signal = match (fell, event, pending.next(), pending.next()) {
                (true, _, _, _) => b'F',
                (false, Some(Kind::Mark), None, None) if first => b'M',
                (false, Some(Kind::Result), None, None) => b'B',
                (false, None, None | Some(Kind::Result), None) => b'T',
                _ => anyhow::bail!("invalid or duplicate bell"),
            };
            peer.write_all(&[if limited { b'S' } else { signal }])?;
            let mut bytes = [0; 4];
            peer.read_exact(&mut bytes)?;
            ms = u32::from_le_bytes(bytes);
            ensure!(!limited || ms == 0, "stop after scratch exhaustion");
            ensure!(ms <= 3_600_000, "job longer than one hour");
            Ok(())
        })?;
        first = false;
    }
    engine.finish()?;
    peer.write_all(b"U")?;
    Ok(())
}

#[cfg(test)]
mod tests;
