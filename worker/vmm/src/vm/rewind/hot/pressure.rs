//! Exercise the same restore routine on a real mapping, without allowing
//! global put-away on a live machine. Run alone on the isolated test module.
use super::super::prove::check_held;
use super::*;
use crate::vm::{Backing, memory};
use std::time::{Duration, Instant};
use virtax_host_module::{Control, MemoryLayerName, MemoryName};
use virtax_machine::{Bytes as Size, HostFile};

fn configure(control: &Control, file: Option<&HostFile>, keep: Option<Size>) {
    let start = Instant::now();
    loop {
        match control.put_away(file, keep) {
            Err(virtax_host_module::Error::Host(error))
                if error.raw_os_error() == Some(libc::EBUSY)
                    && start.elapsed() < Duration::from_secs(10) =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => {
                result.expect("configure pressure");
                return;
            }
        }
    }
}

#[test]
#[ignore = "requires an empty stock module and disposable backing file"]
fn restore_after_evicting_the_hot_set() {
    let control = Control::open().unwrap();
    let held = control.held().unwrap();
    assert_eq!((held.regions, held.layers, held.room.0), (0, 0, 0));
    let temp = tempfile::NamedTempFile::new_in(std::env::current_dir().unwrap()).unwrap();
    temp.as_file().set_len(128 << 20).unwrap();
    let file = HostFile::from(temp.path().to_path_buf());
    let base = MemoryLayerName::try_from("pressure-base".to_owned()).unwrap();
    let top = MemoryLayerName::try_from("pressure-top".to_owned()).unwrap();
    let name = MemoryName::try_from("pressure-memory".to_owned()).unwrap();
    let size = 64 << 20;
    let region = control.create(Size(size), &[], &base).unwrap().unwrap();
    control.map(&region.name, &name, Size(0)).unwrap().unwrap();
    let result = std::panic::catch_unwind(|| {
        let made = memory::make(&Backing::Module(name), size, 0).unwrap();
        made.giver.seal().unwrap();
        let memory::Giver::Release(memory) = made.giver.as_ref() else {
            panic!("wrong mapping")
        };
        let g = &made.guest;
        let reference = vec![0; size as usize];
        control.freeze(&region.name, &top).unwrap().unwrap();
        let mut h = History {
            policy: Policy::Hot,
            ..History::default()
        };
        let runs = || control.holds(&top).unwrap().unwrap();
        let release = |first, n| Ok(memory.release(first, n)?);
        for round in 1..=5 {
            for n in 0..1024 {
                g.write_obj(0xfe_u8, GuestAddress(n * PAGE + 4095)).unwrap();
            }
            if round >= 4 {
                configure(&control, Some(&file), Some(Size(0)));
                let start = Instant::now();
                loop {
                    let r = control.regions().unwrap().unwrap().pop().unwrap();
                    assert_eq!(r.own, top);
                    if r.away.0 == 1024 * PAGE {
                        println!(
                            "PRESSURE round={round} away={} hot_before={}",
                            r.away.0 / PAGE,
                            h.hot.len()
                        );
                        break;
                    }
                    assert!(
                        start.elapsed() < Duration::from_secs(30),
                        "pressure incomplete {r:?}"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                configure(&control, Some(&file), None);
                if round == 4 {
                    // Inspect a still-evicted hot page as though it had been
                    // missed by the copy. This read brings that page back.
                    let at = h.hot[0];
                    let one = Pages {
                        from: Size(at),
                        size: Size(PAGE),
                    };
                    let err = check_held(
                        g,
                        (&reference, &Default::default()),
                        &[one],
                        &[at],
                        &[],
                        false,
                    )
                    .unwrap_err();
                    assert!(err.to_string().contains("offset 0xfff"));
                    println!("caught 7 skipped evicted page: {err}");
                }
            }
            let count = h.reset(g, &reference, &runs(), true, release).unwrap();
            assert_eq!(count + h.hot.len() as u64, 1024);
            check_held(
                g,
                (&reference, &Default::default()),
                &runs(),
                &h.hot,
                &[],
                false,
            )
            .unwrap();
            let mut all = vec![0; size as usize];
            g.read_slice(&mut all, GuestAddress(0)).unwrap();
            assert!(all == reference);
            println!(
                "RESTORED round={round} released={count} kept={} bytes=ok ownership=ok",
                h.hot.len()
            );
        }
    });
    if control.held().unwrap().room.0 != 0 {
        configure(&control, Some(&file), None);
    }
    control.remove(&region.name).unwrap().unwrap();
    let forgotten = control.forget(&base).unwrap();
    configure(&control, None, None);
    if let Err(err) = result {
        std::panic::resume_unwind(err);
    }
    forgotten.unwrap();
    let after = control.held().unwrap();
    assert_eq!(
        (after.regions, after.layers, after.room.0, after.put_away.0),
        (0, 0, 0, 0)
    );
}
