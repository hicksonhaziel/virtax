use super::*;
use std::io;

#[derive(Default)]
struct File {
    bytes: Mutex<Vec<u8>>,
    writes: AtomicUsize,
    flushes: AtomicUsize,
}

impl Block for File {
    type Error = io::Error;
    fn size(&self) -> u64 {
        SIZE as u64
    }
    fn read(&self, at: u64, into: &mut [u8]) -> io::Result<()> {
        into.copy_from_slice(&self.bytes.lock().unwrap()[at as usize..at as usize + into.len()]);
        Ok(())
    }
    fn write(&self, at: u64, data: &[u8]) -> io::Result<()> {
        self.writes.fetch_add(1, SeqCst);
        self.bytes.lock().unwrap()[at as usize..at as usize + data.len()].copy_from_slice(data);
        Ok(())
    }
    fn write_zeroes(&self, at: u64, len: u64) -> io::Result<()> {
        self.write(at, &vec![0; len as usize])
    }
    fn discard(&self, at: u64, len: u64) -> io::Result<()> {
        self.write_zeroes(at, len)
    }
    fn flush(&self) -> io::Result<()> {
        self.flushes.fetch_add(1, SeqCst);
        Ok(())
    }
}

const SIZE: usize = 256 * 4096 + 512;

fn fresh(cap: usize) -> Scratch<File> {
    let file = Arc::new(File {
        bytes: Mutex::new(vec![0x5a; SIZE]),
        ..Default::default()
    });
    Scratch::new(file, cap).unwrap()
}

fn check(fault: u8) {
    let mut disk = fresh(4);
    disk.fault = fault;
    disk.write(7, &[11]).unwrap();
    disk.order(MARK, 0).unwrap();
    assert_eq!(disk.disk.flushes.load(SeqCst), 1, "missing mark flush");
    disk.write(0, &[2; 512]).unwrap();
    assert_eq!(disk.disk.writes.load(SeqCst), 1, "leaked write");
    let mut page = [0; 4096];
    disk.read(0, &mut page).unwrap();
    assert_eq!(page[512], 0x5a, "clobbered neighbour");
    disk.write(4096, &[3; 4096]).unwrap();
    disk.read(4096, &mut page).unwrap();
    assert_eq!(page[57], 3, "lost entry");
    disk.discard(512, 512).unwrap();
    disk.write_zeroes(4096, 4096).unwrap();
    disk.read(512, &mut page).unwrap();
    assert!(
        page[..512].iter().all(|&x| x == 0) && page[3584..].iter().all(|&x| x == 0),
        "missing zero"
    );
    disk.flush().unwrap();
    assert_eq!(disk.disk.flushes.load(SeqCst), 1, "leaked flush");
    assert!(disk.order(REWIND, 1).is_err(), "active queue");
    disk.order(REWIND, 0).unwrap();
    disk.read(0, &mut page).unwrap();
    assert_eq!(page[7], 11, "stale map");
    assert!(matches!(disk.write(0, &[3; 5 * 4096]), Err(Error::Full)));
    assert_eq!(disk.disk.writes.load(SeqCst), 1, "leaked at cap");
    assert_eq!(disk.pages(), 0);
    assert!(disk.needs_rewind());
    assert!(disk.order(UNMARK, 0).is_err());
    disk.order(REWIND, 0).unwrap();
    disk.write(7, &[4]).unwrap();
    disk.order(UNMARK, 0).unwrap();
    disk.read(0, &mut page).unwrap();
    assert_eq!(page[7], 4, "lost on unmark");
    disk.write(8, &[6]).unwrap();
    disk.read(0, &mut page).unwrap();
    assert_eq!(&page[7..9], &[4, 6]);
    assert!(disk.order(MARK, 0).is_err());
    assert!(disk.order(REWIND, 0).is_err());
}

#[test]
fn transitions() {
    check(0);
}

macro_rules! plant {
    ($name:ident,$id:literal,$expected:literal) => {
        #[test]
        #[should_panic(expected = $expected)]
        fn $name() {
            check($id);
        }
    };
}

plant!(write_through, 1, "leaked write");
plant!(stale_map, 2, "stale map");
plant!(lost_entry, 3, "lost entry");
plant!(whole_sector, 4, "clobbered neighbour");
plant!(ignore_zero_and_discard, 5, "missing zero");
plant!(early_swap, 6, "active queue");
plant!(pass_flush, 7, "leaked flush");
plant!(overflow_write, 8, "leaked at cap");
plant!(skip_barrier, 9, "missing mark flush");
plant!(forget_live, 10, "lost on unmark");

#[test]
fn disjoint_regions_and_shared_sectors_survive_parallel_writers() {
    let disk = fresh(257);
    disk.order(MARK, 0).unwrap();
    std::thread::scope(|scope| {
        for n in 0u8..8 {
            let disk = &disk;
            scope.spawn(move || {
                for _ in 0..128 {
                    disk.write(512 * u64::from(n), &[n; 512]).unwrap();
                    disk.write(131072 * u64::from(n) + 8192, &[n; 4096])
                        .unwrap();
                }
            });
        }
    });
    for n in 0u8..8 {
        let mut bytes = [0; 512];
        for addr in [512 * u64::from(n), 131072 * u64::from(n) + 8192] {
            disk.read(addr, &mut bytes).unwrap();
            assert_eq!(bytes, [n; 512]);
        }
    }
    assert_eq!(disk.pages(), 9);
}

#[test]
fn a_million_operations_match_a_flat_disk() {
    let disk = fresh(257);
    let mut model = vec![0x5a; SIZE];
    disk.order(MARK, 0).unwrap();
    let mut seed = 0x51ed270b_u32;
    let mut counts = [0; 6];
    let mut buf = [0; 8192];
    for n in 1..=1_000_000 {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let at = (seed as usize % (SIZE / 512)) * 512;
        let len = ((1 + ((seed >> 16) % 16)) as usize * 512).min(SIZE - at);
        let op = match seed >> 24 {
            0 => 0,
            1..=4 => 1,
            5..=27 => 2,
            28..=50 => 3,
            51..=150 => 4,
            _ => 5,
        };
        counts[op] += 1;
        match op {
            0 => {
                disk.order(REWIND, 0).unwrap();
                model.fill(0x5a);
            }
            1 => disk.flush().unwrap(),
            2 => {
                disk.discard(at as u64, len as u64).unwrap();
                model[at..at + len].fill(0);
            }
            3 => {
                disk.write_zeroes(at as u64, len as u64).unwrap();
                model[at..at + len].fill(0);
            }
            4 => {
                let data = seed.to_le_bytes();
                for word in buf[..len].as_chunks_mut::<4>().0 {
                    word.copy_from_slice(&data);
                }
                disk.write(at as u64, &buf[..len]).unwrap();
                model[at..at + len].copy_from_slice(&buf[..len]);
            }
            _ => {}
        }
        disk.read(at as u64, &mut buf[..len]).unwrap();
        assert!(buf[..len] == model[at..at + len], "operation {n}");
        if n % 10000 == 0 {
            let mut all = vec![0; SIZE];
            disk.read(0, &mut all).unwrap();
            assert!(all == model, "full sweep {n}");
        }
    }
    assert_eq!(disk.disk.writes.load(SeqCst), 0);
    assert_eq!(disk.disk.flushes.load(SeqCst), 1);
    assert!(disk.discard(u64::MAX, 1).is_err());
    assert!(disk.write(SIZE as u64, &[1]).is_err());
    println!(
        "MODEL seed=0x51ed270b operations=1000000 differences=0 sweeps=100 rewind_flush_discard_zero_write_read={counts:?}"
    );
}
