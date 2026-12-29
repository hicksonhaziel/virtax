use super::*;
use crate::vm::notebook::signal;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::mpsc;
use std::thread;

#[derive(Default)]
struct Fake {
    limited: Option<mpsc::SyncSender<Event>>,
    kill: Option<std::process::Child>,
    marked: bool,
    parked: bool,
    abandoned: bool,
    rewinds: usize,
}
impl Engine for Fake {
    fn boundary(
        &mut self,
        first: bool,
        period: u64,
        ready: impl FnOnce(bool, bool) -> Result<()>,
    ) -> Result<()> {
        assert_eq!(period, 7);
        assert_eq!(first, !self.marked);
        self.marked = true;
        let refusal = can_pause(true, self.marked).unwrap_err();
        assert_eq!(refusal.code(), tonic::Code::FailedPrecondition);
        self.parked = true;
        if !first {
            self.rewinds += 1;
        }
        ready(false, !first && self.limited.is_some())?;
        if first && let Some(tx) = &self.limited {
            // A bell must originate outside the coordinator thread.
            thread::scope(|s| s.spawn(|| signal(tx, Kind::Result)).join().unwrap());
        }
        self.parked = false;
        if let Some(host) = self.kill.as_mut() {
            host.kill()?;
            assert!(!host.wait()?.success());
        }
        Ok(())
    }
    fn finish(&mut self) -> Result<()> {
        assert!(self.marked && !self.parked);
        self.marked = false;
        can_pause(false, self.marked)?;
        Ok(())
    }
    fn abandon(&mut self) {
        self.parked = true;
        self.abandoned = true;
    }
}

fn setup() -> (tempfile::TempDir, Socket) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = Socket::bind(dir.path().join("jobs")).unwrap();
    (dir, socket)
}

#[test]
fn each_boot_has_a_different_book() {
    let (_a, a) = setup();
    let (_b, b) = setup();
    let identity = |f: &File| {
        let meta = f.metadata().unwrap();
        (meta.dev(), meta.ino())
    };
    assert_ne!(identity(&a.book), identity(&b.book));
    assert_eq!(identity(&a.book), identity(&a.book.try_clone().unwrap()));
    assert!(a.book.set_len(0).is_err());
}

fn run(drop_host: bool, duplicate: bool) {
    let (_dir, socket) = setup();
    let (tx, rx) = mpsc::sync_channel(8);
    let mut host = UnixStream::connect(&socket.path.0).unwrap();
    host.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let (peer, _) = socket.listener.accept().unwrap();
    let fd = socket.book.as_raw_fd();
    let handle = thread::spawn(move || {
        let mut engine = Fake::default();
        let result = serve(peer, &socket.book, &mut engine, &rx);
        (engine, result)
    });
    host.write_all(b"RUN3").unwrap();
    host.write_all(&7u64.to_le_bytes()).unwrap();
    let mut file = [0; 4];
    host.read_exact(&mut file).unwrap();
    assert_eq!(i32::from_le_bytes(file), fd);
    signal(&tx, Kind::Mark);
    let mut event = [0];
    host.read_exact(&mut event).unwrap();
    assert_eq!(&event, b"M");
    if duplicate {
        signal(&tx, Kind::Result);
        signal(&tx, Kind::Result);
    }
    host.write_all(&10000u32.to_le_bytes()).unwrap();
    if !drop_host && !duplicate {
        for i in 1..=100 {
            signal(&tx, Kind::Result);
            host.read_exact(&mut event).unwrap();
            assert_eq!(&event, b"B");
            let next = if i == 100 { 0u32 } else { 10000 };
            host.write_all(&next.to_le_bytes()).unwrap();
        }
        host.read_exact(&mut event).unwrap();
        assert_eq!(&event, b"U");
    }
    drop(host);
    let (engine, result) = handle.join().unwrap();
    if drop_host || duplicate {
        let message = result.unwrap_err().to_string();
        assert!(
            message.contains(if duplicate {
                "duplicate"
            } else {
                "disconnected"
            }),
            "{message}"
        );
        assert!(engine.parked && engine.marked && engine.abandoned);
        println!("parked after {message}");
    } else {
        result.unwrap();
        assert_eq!(engine.rewinds, 100);
        assert!(!engine.marked && !engine.parked && !engine.abandoned);
        println!("100 parked exchanges, 100 fake rewinds, capture guard refused until unmark");
    }
}

#[test]
fn one_rewind_per_command() {
    run(false, false);
}
#[test]
fn losing_the_host_parks_the_guest() {
    run(true, false);
}
#[test]
fn two_bells_do_not_buy_a_second_job() {
    run(false, true);
}

#[test]
#[ignore = "needs MULLIGAN_HOST, a local command runner"]
fn kill_the_controller_while_the_first_job_is_running() {
    controller(false);
}

#[test]
#[ignore = "needs MULLIGAN_HOST, a local command runner"]
fn scratch_exhaustion_stops_the_batch_and_unmarks() {
    controller(true);
}

fn controller(full: bool) {
    use std::os::unix::fs::FileExt;
    use std::process::Command;
    let (_dir, socket) = setup();
    let (tx, rx) = mpsc::sync_channel(8);
    let host = Command::new(std::env::var_os("MULLIGAN_HOST").unwrap())
        .arg("run")
        .arg("--socket")
        .arg(&socket.path.0)
        .args(["--prove", "7", "--", "never-run"])
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut engine = Fake::default();
    if full {
        engine.limited = Some(tx.clone());
    }
    let controller = if full {
        Some(host)
    } else {
        engine.kill = Some(host);
        None
    };
    socket.listener.set_nonblocking(false).unwrap();
    let (peer, _) = socket.listener.accept().unwrap();
    let file = socket.book.try_clone().unwrap();
    let guest = thread::spawn(move || {
        let mut magic = [0; 8];
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            file.read_exact_at(&mut magic, 0).unwrap();
            if &magic == b"MULLIGAN" {
                break;
            }
            assert!(Instant::now() < end);
            thread::yield_now();
        }
        file.write_all_at(&1u64.to_le_bytes(), 128).unwrap();
        signal(&tx, Kind::Mark);
        tx
    });
    let result = serve(peer, &socket.book, &mut engine, &rx);
    let _tx = guest.join().unwrap();
    if let Some(host) = controller {
        result.unwrap();
        let output = host.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, b"scratch page limit reached\n");
        assert!(!engine.parked && !engine.marked && !engine.abandoned);
        assert_eq!(engine.rewinds, 1);
        println!("scratch full, no verdict, unmarked, controller exit 2");
        return;
    }
    let err = result.unwrap_err();
    assert!(err.to_string().contains("disconnected"), "{err}");
    assert!(engine.marked && engine.abandoned && engine.parked);
    let mut epoch = [0; 8];
    socket.book.read_exact_at(&mut epoch, 64).unwrap();
    assert_eq!(u64::from_le_bytes(epoch), 1);
    let path = socket.path.0.clone();
    drop(socket);
    assert!(!path.exists());
    println!("host killed at epoch 1, fake machine parked, endpoint removed");
}

#[test]
fn the_kernel_setting_never_becomes_an_init_argument() {
    let mut line = String::from("console=ttyS0 init=/init/root -- --library example");
    configure_boot(&mut line);
    let (kernel, init) = line.split_once(" -- ").unwrap();
    assert!(
        kernel
            .split_whitespace()
            .any(|s| s == "mulligan.commands=3")
    );
    assert_eq!(init, "--library example");
}

struct Late(std::sync::mpsc::SyncSender<Event>, usize, bool);
impl Engine for Late {
    fn boundary(
        &mut self,
        first: bool,
        _: u64,
        ready: impl FnOnce(bool, bool) -> Result<()>,
    ) -> Result<()> {
        if !first {
            self.1 += 1;
            if self.1 == 1 {
                signal(&self.0, Kind::Result);
            }
        }
        ready(false, false)
    }
    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
    fn abandon(&mut self) {
        self.2 = true;
    }
}
#[test]
fn a_bell_right_after_the_deadline_is_a_timeout() {
    let (_dir, socket) = setup();
    let (tx, rx) = mpsc::sync_channel(8);
    let mut host = UnixStream::connect(&socket.path.0).unwrap();
    host.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let (peer, _) = socket.listener.accept().unwrap();
    signal(&tx, Kind::Mark);
    let next = tx.clone();
    let h = thread::spawn(move || {
        let mut e = Late(tx, 0, false);
        let r = serve(peer, &socket.book, &mut e, &rx);
        (e.2, r.map_err(|e| e.to_string()))
    });
    host.write_all(b"RUN3").unwrap();
    host.write_all(&0u64.to_le_bytes()).unwrap();
    let mut b = [0; 4];
    host.read_exact(&mut b).unwrap();
    let mut e = [0];
    host.read_exact(&mut e).unwrap();
    host.write_all(&100u32.to_le_bytes()).unwrap();
    let got = host.read_exact(&mut e).map(|_| e[0] as char);
    assert_eq!(got.unwrap(), 'T');
    host.write_all(&1000u32.to_le_bytes()).unwrap();
    signal(&next, Kind::Result);
    host.read_exact(&mut e).unwrap();
    assert_eq!(e, *b"B");
    host.write_all(&0u32.to_le_bytes()).unwrap();
    host.read_exact(&mut e).unwrap();
    assert_eq!(e, *b"U");
    let (abandoned, result) = h.join().unwrap();
    assert!(!abandoned);
    result.unwrap();
    println!("late result timed out, next result accepted, unmark complete");
}

#[test]
fn stopping_removes_the_name_before_the_watcher_exits() {
    let (_dir, socket) = setup();
    let path = socket.path.0.clone();
    // A connected controller that hasn't sent its order keeps the
    // watcher in read_exact even after the machine has stopped.
    let _peer = UnixStream::connect(&path).unwrap();
    let (_tx, rx) = mpsc::sync_channel(1);
    let name = socket.watch(Weak::new(), 1, rx);
    drop(name);
    assert!(!path.exists(), "stopped machine left a run socket");
    let _next = Socket::bind(path).unwrap();
}
