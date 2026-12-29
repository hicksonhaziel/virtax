use super::super::prove::check_held;
use super::*;
use virtax_machine::Bytes as Size;

fn pages(first: u64, n: u64) -> Pages {
    Pages {
        from: Size(first * PAGE),
        size: Size(n * PAGE),
    }
}

#[test]
fn new_marks_learn_independently() {
    let mut trained = History::default();
    assert_eq!(trained.policy, Policy::Hot);
    let held = [pages(0, 12)];
    for _ in 0..3 {
        trained.select(&held, 1024).unwrap();
    }
    assert!(!trained.hot.is_empty());
    let mut next = History::default();
    for _ in 0..2 {
        next.select(&held, 1024).unwrap();
        assert!(next.hot.is_empty());
    }
    assert!(!trained.hot.is_empty());
}

#[test]
fn incomplete_release_refuses_the_return() {
    let guest = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 65536)]).unwrap();
    let mut history = History::default();
    let err = history
        .reset(&guest, &[0; 65536], &[pages(0, 2)], true, |_, count| {
            Ok(count - 1)
        })
        .unwrap_err();
    assert!(err.to_string().contains("short release"));
}

#[test]
fn high_frequent_pages_beat_low_intermittent_pages() {
    let mut h = History::default();
    for _ in 0..2 {
        h.select(&[pages(512, 128)], 1024).unwrap();
    }
    for _ in 0..3 {
        h.select(&[pages(0, 100), pages(512, 128)], 1024).unwrap();
    }
    assert_eq!(h.limit, 128);
    assert_eq!(h.hot.len(), 126);
    assert!(h.hot.iter().all(|&at| at >= 512 * PAGE));
}

#[test]
fn learning_does_not_drop_the_entire_set() {
    let mut h = History::default();
    let mut dropped = std::collections::BTreeSet::new();
    for n in 1..=131 {
        h.select(&[pages(0, 2600)], 131072).unwrap();
        if n >= 3 {
            assert_eq!(h.limit, 4096);
            assert!((2559..2600).contains(&h.hot.len()));
            dropped.extend((0..2600).filter(|i| h.hot.binary_search(&(i * PAGE)).is_err()));
        }
    }
    assert_eq!(dropped.len(), 2600);
}

#[test]
fn hot_faults_must_be_visible_before_resume() {
    let size = 256 * 4096;
    let g = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), size)]).unwrap();
    let mut h = History {
        policy: Policy::Hot,
        ..History::default()
    };
    let mut reference = vec![0; size];
    for (n, page) in reference.chunks_mut(4096).enumerate() {
        page.fill(n as u8);
    }
    let ranges = [pages(0, 12)];
    let release = |first: u64, n: u64| {
        let i = first as usize * 4096;
        g.write_slice(
            &reference[i..i + n as usize * 4096],
            GuestAddress(first * PAGE),
        )?;
        Ok(n)
    };
    for _ in 0..4 {
        g.write_slice(&[0xff; 12 * 4096], GuestAddress(0)).unwrap();
        let count = h.reset(&g, &reference, &ranges, true, release).unwrap();
        assert_eq!(count + h.hot.len() as u64, 12);
        let mut read = vec![0; 12 * 4096];
        g.read_slice(&mut read, GuestAddress(0)).unwrap();
        assert_eq!(read, reference[..read.len()]);
    }
    assert_eq!(h.hot.len(), 11);
    let held: Vec<_> = h.hot.iter().map(|at| pages(at / PAGE, 1)).collect();
    let check = |hot: &[u64], runs: &[Pages]| {
        check_held(&g, (&reference, &Default::default()), runs, hot, &[], false)
    };
    check(&h.hot, &held).unwrap();
    let at = h.hot[1];
    let addr = GuestAddress(at);
    let i = at as usize;
    for (case, data) in [
        ("2 skipped copy", vec![0xff; 4096]),
        ("3 neighbour", reference[i + 4096..i + 8192].to_vec()),
        (
            "9 half page table",
            [reference[i..i + 2048].to_vec(), vec![0x80; 2048]].concat(),
        ),
    ] {
        g.write_slice(&data, addr).unwrap();
        let err = check(&h.hot, &held).unwrap_err();
        println!("caught {case}: {err}");
        g.write_slice(&reference[i..i + 4096], addr).unwrap();
    }
    // A late reference can agree with its own bytes. Compare to an
    // independent digest made before the first write, as the full proof does.
    use sha2::{Digest, Sha256};
    let mark = Sha256::digest(&reference);
    g.write_slice(&reference, GuestAddress(0)).unwrap();
    g.write_slice(&[0xaa; 12 * 4096], GuestAddress(0)).unwrap();
    let mut late = vec![0; size];
    g.read_slice(&mut late, GuestAddress(0)).unwrap();
    h.reset(&g, &late, &ranges, true, release).unwrap();
    let mut actual = vec![0; size];
    g.read_slice(&mut actual, GuestAddress(0)).unwrap();
    assert_ne!(mark, Sha256::digest(&actual));
    println!("caught 4 late reference");
    g.write_slice(&reference, GuestAddress(0)).unwrap();
    let held: Vec<_> = h.hot.iter().map(|at| pages(at / PAGE, 1)).collect();
    check(&h.hot, &held).unwrap();
    println!(
        "caught 5 evicted but private: {}",
        check(&h.hot[1..], &held).unwrap_err()
    );
    let mut stray = held.clone();
    stray.push(pages(38, 1));
    println!("caught 6 unlisted: {}", check(&h.hot, &stray).unwrap_err());
    println!(
        "caught 8: {}",
        h.reset(&g, &reference, &ranges, false, release)
            .unwrap_err()
    );
    h.limit = h.hot.len() - 1;
    println!("caught 10: {}", h.validate().unwrap_err());
}

#[test]
fn sparse_marks_sample_only_released_pages() {
    use super::super::reference::Cache;
    let size = 16 << 20;
    let guest = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), size)]).unwrap();
    let clock = 1024 * PAGE;
    guest.write_obj(83u8, GuestAddress(clock)).unwrap();
    let cache = Cache::sparse(&guest, size as u64, [clock + 1, clock + 1].into_iter()).unwrap();
    assert_eq!(cache.count(), 1);
    let mut h = History {
        cache,
        ..Default::default()
    };
    for round in 1..=12 {
        guest
            .write_slice(&[0x77; 12 * 4096], GuestAddress(0))
            .unwrap();
        let released = h
            .reset(&guest, &[], &[pages(0, 12)], true, |first, n| {
                for i in first..first + n {
                    guest.write_slice(&[i as u8; 4096], GuestAddress(i * PAGE))?;
                }
                Ok(n)
            })
            .unwrap();
        if round <= 3 {
            assert_eq!(released, 12);
        } else {
            assert!(released < 12);
        }
        assert_eq!(released + h.hot.len() as u64, 12);
        assert!(h.cache.count() <= 13);
        for n in 0..12 {
            assert_eq!(
                guest.read_obj::<u8>(GuestAddress(n * PAGE + 4095)).unwrap(),
                n as u8
            );
        }
        let held: Vec<_> = h.hot.iter().map(|at| pages(at / PAGE, 1)).collect();
        check_held(&guest, (&[], &h.cache), &held, &h.hot, &[], false).unwrap();
    }
    assert_eq!(h.cache.page(&[], clock).unwrap()[0], 83);
    let at = h.hot[0];
    guest.write_obj(0xffu8, GuestAddress(at)).unwrap();
    let err = check_held(
        &guest,
        (&[], &h.cache),
        &[pages(at / PAGE, 1)],
        &[at],
        &[],
        false,
    )
    .unwrap_err();
    assert!(err.to_string().contains("offset 0x0"));
    println!(
        "16 MiB sparse mark: 1 clock page, {} references after 12 returns, altered byte refused",
        h.cache.count()
    );
}
