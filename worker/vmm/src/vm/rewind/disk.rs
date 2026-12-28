//! A scratch order uses the stopped volume's own vhost-user connection.
//! A read after the write confirms both ordering and the exact transition.
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, ensure};
use vhost::vhost_user::{Frontend, VhostUserFrontend, message::VhostUserConfigFlags};
use virtax_storage::vhost::scratch::{MAGIC, MARK, OFFSET, REWIND, STATUS, UNMARK};

use super::lock;

pub struct Disk {
    frontend: Mutex<Frontend>,
    socket: UnixStream,
}

impl Disk {
    pub(crate) fn new(frontend: Frontend, socket: UnixStream) -> Self {
        Self {
            frontend: Mutex::new(frontend),
            socket,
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

    fn order(&self, op: u8) -> anyhow::Result<()> {
        let mut frontend = lock(&self.frontend);
        let read = self.socket.read_timeout()?;
        let write = self.socket.write_timeout()?;
        let limit = Some(Duration::from_secs(10));
        self.socket.set_read_timeout(limit)?;
        let result = (|| {
            self.socket.set_write_timeout(limit)?;
            let before = Self::status(&mut frontend).context("cannot identify scratch volume")?;
            ensure!(
                before[16] == if op == MARK { 0 } else { MARK },
                "scratch volume is in the wrong state"
            );
            ensure!(
                op == REWIND || before[17] == 0,
                "scratch volume needs rewind"
            );
            let generation = u64::from_le_bytes(before[8..16].try_into()?);
            let mut message = [0; STATUS + 1];
            message[0] = op;
            message[1..].copy_from_slice(&before);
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
            Ok(())
        })();
        let a = self.socket.set_read_timeout(read);
        let b = self.socket.set_write_timeout(write);
        result.and_then(|()| {
            a?;
            b?;
            Ok(())
        })
    }

    pub(super) fn mark(&self) -> anyhow::Result<()> {
        self.order(MARK)
    }
    pub(super) fn rewind(&self) -> anyhow::Result<()> {
        self.order(REWIND)
    }
    pub(super) fn unmark(&self) -> anyhow::Result<()> {
        self.order(UNMARK)
    }
}

#[test]
fn storage_confirms_the_three_orders_on_the_volume_socket() {
    use ::vhost::VhostBackend;
    use ::vhost::vhost_user::VhostUserProtocolFeatures;
    use std::sync::Arc;
    use virtax_storage::vhost::{self, Block};

    struct Zero;
    impl Block for Zero {
        type Error = std::io::Error;
        fn size(&self) -> u64 {
            4096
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
        vhost::serve(
            two,
            shared,
            [0; vhost::ID_BYTES],
            1,
            vhost::Around {
                channel: &vhost::Channel::default(),
                watcher: &watcher,
                volume: "test",
                mapped: &Arc::default(),
            },
        )
        .unwrap();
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
    let client = Disk::new(frontend, watched);
    client.mark().unwrap();
    disk.write(0, b"z").unwrap();
    client.rewind().unwrap();
    assert_eq!(disk.pages(), 0);
    disk.write(0, b"d").unwrap();
    client.unmark().unwrap();
    let mut read = [0];
    disk.read(0, &mut read).unwrap();
    assert_eq!(&read, b"d");
    drop(client);
    thread.join().unwrap();
}
