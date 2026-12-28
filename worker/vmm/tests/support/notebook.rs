//! Host socket: M = marked, B = bell, T = timeout, D = duplicate, F = fall.
//! Every response is the next time limit in ms. Zero ends the queue.
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use super::{Console, Fault, Lab, Vm, wanted};
use virtax_vmm::vm::{
    arch,
    notebook::{Event, Kind},
};

pub fn inherited() -> (File, UnixStream) {
    let fd = |name| wanted(name).parse::<RawFd>().expect("inherited descriptor");
    let (file, peer) = (fd("MULLIGAN_BOOK"), fd("MULLIGAN_CONTROL"));
    assert!(file > 2 && peer > 2 && file != peer);
    // SAFETY: the parent passes two distinct descriptors owned by this test.
    let (file, socket) = unsafe { (File::from_raw_fd(file), UnixStream::from_raw_fd(peer)) };
    socket
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("host deadline");
    socket
        .set_write_timeout(Some(Duration::from_secs(30)))
        .expect("host deadline");
    (file, socket)
}

fn exchange(peer: &mut UnixStream, signal: u8) -> anyhow::Result<u32> {
    peer.write_all(&[signal])?;
    let mut bytes = [0; 4];
    peer.read_exact(&mut bytes)?;
    let ms = u32::from_le_bytes(bytes);
    anyhow::ensure!(ms <= 120000, "unbounded guest job");
    Ok(ms)
}

fn layers(lab: &Lab) {
    let regions = lab.control.regions().expect("list").expect("regions");
    let current = regions
        .iter()
        .find(|r| r.memory.as_ref() == Some(&lab.name))
        .expect("mapping");
    assert_eq!(current.size, lab.region.size);
    assert!(current.size.0 <= arch::NOTEBOOK);
    assert_ne!(current.own, lab.region.chain.own);
    for layer in [&lab.region.chain.own, &current.own] {
        let pages = lab
            .control
            .holds(layer)
            .expect("list holds")
            .expect("layer");
        for range in &pages {
            assert!(range.from.0 + range.size.0 <= current.size.0);
        }
        println!(
            "LAYER name={layer} runs={} size={} notebook={:#x} outside=true",
            pages.len(),
            current.size.0,
            arch::NOTEBOOK
        );
    }
}

pub fn exercise(
    vm: &mut Vm,
    console: &mut Console,
    lab: &Lab,
    events: Receiver<Event>,
    mut peer: UnixStream,
) {
    let rounds =
        std::env::var("MULLIGAN_ROUNDS").map_or(1000u32, |n| n.parse().expect("round count"));
    let first = events
        .recv_timeout(Duration::from_secs(90))
        .unwrap_or_else(|_| console.timeout(vm, "mark bell"));
    first.coordinator().expect("separate controller");
    assert_eq!(first.kind, Kind::Mark);
    let mut limit = 0;
    let mut mark = vm
        .mark_before(Fault::None, || {
            console.collect();
            console.reader.job_boundary(0);
            assert!(events.try_recv().is_err());
            limit = exchange(&mut peer, b'M')?;
            Ok(())
        })
        .expect("mark at guest request");
    use virtax_vmm::vm::rewind::Policy;
    let policy = match wanted("MULLIGAN_POLICY").as_str() {
        "all" => Policy::All,
        "runs" => Policy::Runs,
        "hot" => Policy::Hot,
        _ => panic!("unknown policy"),
    };
    if policy == Policy::default() {
        println!("Using the mark's default release policy");
    } else {
        mark.set_policy(policy);
    }
    println!("POLICY {policy:?} cpus=2");
    println!("NOTEBOOK mark={} ms={limit}", mark.digest);
    layers(lab);
    let mut n = 0u32;
    while limit != 0 {
        n += 1;
        assert!(n <= rounds + 10);
        console.reader.panic_expected = n == rounds + 1;
        let event = match events.recv_timeout(Duration::from_millis(u64::from(limit))) {
            Ok(e) => {
                e.coordinator().expect("coordinator");
                match e.kind {
                    Kind::Result => b'B',
                    Kind::Fall => b'F',
                    Kind::Invalid | Kind::Mark => b'I',
                }
            }
            Err(RecvTimeoutError::Timeout) => b'T',
            Err(e) => panic!("event channel closed {e}"),
        };
        let full = n == 1 || n.is_multiple_of(100) || n >= rounds;
        let mut delivered = event;
        let started = Instant::now();
        let report = vm
            .rewind_before(&mark, full, |fell| {
                // Complete pending I/O before examining the queue. Even an
                // in-flight port write cannot bleed into the next generation.
                let extra = events.try_iter().count();
                if fell {
                    delivered = b'F'
                } else if extra != 0 {
                    delivered = b'D'
                } else {
                    assert_ne!(event, b'F', "fall event without latched fall")
                }
                console.collect();
                console.reader.job_boundary(n);
                if n == rounds + 1 {
                    assert!(fell && event == b'F', "expected a fall notification");
                    assert!(console.reader.panics >= 1, "missing panic text");
                } else {
                    assert!(!fell, "unexpected guest fall");
                }
                limit = exchange(&mut peer, delivered)?;
                Ok(())
            })
            .unwrap_or_else(|e| panic!("job {n} rewind failed: {e:#}"));
        if full {
            assert_eq!(report.digest, mark.digest);
        }
        println!(
            "BOUNDARY job={n} event={} full={full} released={} next_ms={limit} kept={} limit={} calls={} rewind_us={} release_us={}",
            char::from(delivered),
            report.released,
            report.retained,
            report.limit,
            report.calls,
            started.elapsed().as_micros(),
            report
                .steps
                .iter()
                .find(|(name, _)| name == "release")
                .expect("release timing present")
                .1
        );
    }
    assert_eq!(n, rounds + 10);
    layers(lab);
    vm.unmark(&mark).expect("finish notebook");
    println!("NOTEBOOK done jobs={n} panics={}", console.reader.panics);
}
