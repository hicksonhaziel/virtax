//! A scratch order uses the stopped volume's own vhost-user connection.
//! A read after the write confirms both ordering and the exact transition.
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, ensure};
use vhost::vhost_user::{Frontend, VhostUserFrontend, message::VhostUserConfigFlags};
use virtax_storage::vhost::scratch::{MAGIC, MARK, OFFSET, REWIND, STATUS, UNMARK};

use super::lock;

#[derive(Debug, thiserror::Error)]
#[error("scratch page limit reached")]
pub(super) struct Full;

pub struct Disk {
    frontend: Mutex<Frontend>,
    socket: UnixStream,
    pinned: Arc<RwLock<bool>>,
}

// The worker can recover only one freeze missing from its records.
// Reject a spent attachment before adding another memory layer.
pub(super) fn freeze(
    disk: Option<&Disk>,
    ordered: &mut bool,
    memory: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let Some(disk) = disk else {
        return memory();
    };
    disk.probe()?;
    // Refuse a concurrent attach before freezing memory. Pin before
    // sending MARK, even if its reply gets lost. Unmark keeps the map.
    let mut pinned = disk
        .pinned
        .try_write()
        .map_err(|_| anyhow::anyhow!("scratch session changing"))?;
    ensure!(!*pinned, "scratch session already pinned");
    memory()?;
    *pinned = true;
    drop(pinned);
    disk.mark(ordered)
}

impl Disk {
    pub(crate) fn new(frontend: Frontend, socket: UnixStream, pinned: Arc<RwLock<bool>>) -> Self {
        Self {
            frontend: Mutex::new(frontend),
            socket,
            pinned,
        }
    }

    fn status(frontend: &mut Frontend) -> anyhow::Result<[u8; STATUS]> {
        let (_, data) = frontend.get_config(
            OFFSET,
            STATUS as u32,
            VhostUserConfigFlags::empty(),
            &[0; STATUS],
        )?;
        ensure!(
            data.len() == STATUS && data.starts_with(MAGIC),
            "volume has no scratch layer"
        );
        data.try_into()
            .map_err(|_| anyhow::anyhow!("invalid scratch response"))
    }

    fn order(&self, op: u8, sent: &mut bool) -> anyhow::Result<()> {
        let mut frontend = lock(&self.frontend);
        let read = self.socket.read_timeout()?;
        let write = self.socket.write_timeout()?;
        let limit = Some(Duration::from_secs(10));
        self.socket.set_read_timeout(limit)?;
        let result = (|| {
            self.socket.set_write_timeout(limit)?;
            if matches!(op, 0 | MARK) {
                // Use the same supported request as a normal attachment.
                // Never request vendor bytes from an ordinary volume.
                let (_, config) =
                    frontend.get_config(0, 60, VhostUserConfigFlags::empty(), &[0; 60])?;
                ensure!(
                    config.get(57..) == Some(virtax_storage::vhost::scratch::HINT.as_slice()),
                    "volume has no scratch layer"
                );
            }
            let before = Self::status(&mut frontend).context("cannot identify scratch volume")?;
            ensure!(
                before[16] == if matches!(op, 0 | MARK) { 0 } else { MARK },
                "scratch volume is in the wrong state"
            );
            ensure!(
                op == REWIND || before[17] == 0,
                "scratch volume needs rewind"
            );
            if op == 0 {
                return Ok(());
            }
            let generation = u64::from_le_bytes(before[8..16].try_into()?);
            let mut message = [0; STATUS + 1];
            message[0] = op;
            message[1..].copy_from_slice(&before);
            // Until this call no storage transition can have taken place.
            *sent = true;
            frontend.set_config(OFFSET, VhostUserConfigFlags::WRITABLE, &message)?;
            let after = Self::status(&mut frontend)?;
            let next = generation
                .checked_add(1)
                .context("scratch generation overflow")?;
            ensure!(
                after[8..16] == next.to_le_bytes()
                    && after[16] == if op == UNMARK { UNMARK } else { MARK }
                    && after[17] == 0,
                "storage did not confirm scratch order {op}, generation {next}"
            );
            // Preserve the old generation's error across a successful reset.
            if before[17] != 0 {
                return Err(Full.into());
            }
            Ok(())
        })();
        let a = self.socket.set_read_timeout(read);
        let b = self.socket.set_write_timeout(write);
        a?;
        b?;
        result
    }

    pub(super) fn probe(&self) -> anyhow::Result<()> {
        self.order(0, &mut false)
    }
    pub(super) fn mark(&self, sent: &mut bool) -> anyhow::Result<()> {
        self.order(MARK, sent)
    }
    pub(super) fn rewind(&self) -> anyhow::Result<()> {
        self.order(REWIND, &mut false)
    }
    pub(super) fn unmark(&self) -> anyhow::Result<()> {
        self.order(UNMARK, &mut false)
    }
}

#[test]
fn storage_confirms_the_three_orders_on_the_volume_socket() {
    socket_check(false)
}
#[test]
fn ordinary_disk_refuses_probe_and_remains_available() {
    socket_check(true)
}
#[cfg(test)]
fn socket_check(ordinary: bool) {
    use ::vhost::VhostBackend;
    use ::vhost::vhost_user::VhostUserProtocolFeatures;
    use std::sync::Arc;
    use virtax_storage::vhost::{self, Block};

    struct Zero;
    impl Block for Zero {
        type Error = std::io::Error;
        fn size(&self) -> u64 {
            8192
        }
        fn read(&self, _: u64, buf: &mut [u8]) -> std::io::Result<()> {
            buf.fill(0);
            Ok(())
        }
        fn write(&self, _: u64, _: &[u8]) -> std::io::Result<()> {
            panic!("backing write")
        }
        fn write_zeroes(&self, _: u64, _: u64) -> std::io::Result<()> {
            panic!("backing zero")
        }
        fn discard(&self, _: u64, _: u64) -> std::io::Result<()> {
            panic!("backing discard")
        }
        fn flush(&self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let (one, two) = UnixStream::pair().unwrap();
    let watched = one.try_clone().unwrap();
    let disk = Arc::new(virtax_storage::vhost::scratch::Scratch::new(Arc::new(Zero), 1).unwrap());
    let shared = disk.clone();
    let thread = std::thread::spawn(move || {
        let watcher =
            vhost::Watcher::start(Arc::new(vhost::FileSystem(std::env::temp_dir())), 0).unwrap();
        let around = vhost::Around {
            channel: &vhost::Channel::default(),
            watcher: &watcher,
            volume: "test",
            mapped: &Arc::default(),
        };
        if ordinary {
            vhost::serve(two, Arc::new(Zero), [0; vhost::ID_BYTES], 1, around).unwrap();
        } else {
            vhost::serve(two, shared, [0; vhost::ID_BYTES], 1, around).unwrap();
        }
    });
    let mut frontend = Frontend::from_stream(one, 1);
    frontend.set_owner().unwrap();
    frontend.get_features().unwrap();
    frontend.get_protocol_features().unwrap();
    frontend
        .set_protocol_features(
            VhostUserProtocolFeatures::CONFIG | VhostUserProtocolFeatures::REPLY_ACK,
        )
        .unwrap();
    let mut query = frontend.clone();
    let client = Disk::new(frontend, watched, Arc::default());
    if ordinary {
        assert!(client.probe().is_err());
        assert!(!*client.pinned.read().unwrap());
        let (_, payload) = query
            .get_config(0, 60, VhostUserConfigFlags::empty(), &[0; 60])
            .unwrap();
        assert_eq!(payload[..8], 16u64.to_le_bytes());
        drop(query);
        drop(client);
        thread.join().unwrap();
        return;
    }
    drop(query);
    client.probe().unwrap();
    let mut sent = false;
    let mut layers = 1;
    let mut add_layer = || {
        layers += 1;
        Ok(())
    };
    let opening = client.pinned.read().unwrap();
    assert!(freeze(Some(&client), &mut sent, || panic!("froze while opening")).is_err());
    assert!(!sent);
    drop(opening);
    freeze(Some(&client), &mut sent, &mut add_layer).unwrap();
    assert!(sent);
    disk.write(0, b"z").unwrap();
    client.rewind().unwrap();
    assert_eq!(disk.pages(), 0);
    disk.write(0, b"x").unwrap();
    assert!(disk.write(4096, b"y").is_err());
    assert!(disk.needs_rewind());
    let cause = client
        .rewind()
        .expect_err("scratch exhaustion went unreported");
    assert_eq!(cause.to_string(), "scratch page limit reached");
    assert_eq!(disk.pages(), 0);
    assert!(!disk.needs_rewind());
    disk.write(0, b"d").unwrap();
    client.unmark().unwrap();
    let mut read = [0];
    disk.read(0, &mut read).unwrap();
    assert_eq!(&read, b"d");
    assert!(client.probe().is_err());
    sent = false;
    let error = freeze(Some(&client), &mut sent, add_layer).unwrap_err();
    assert_eq!(error.to_string(), "scratch volume is in the wrong state");
    assert!(!sent);
    assert_eq!(layers, 2, "second mark added a memory layer");
    println!("second mark refused before disk order, memory layers still {layers}");
    drop(client);
    thread.join().unwrap();
}

#[cfg(test)]
impl Disk {
    pub(in crate::vm) fn mark_for_test(&self, unmark: bool) {
        freeze(Some(self), &mut false, || Ok(())).unwrap();
        if unmark {
            self.unmark().unwrap();
        }
    }
}
