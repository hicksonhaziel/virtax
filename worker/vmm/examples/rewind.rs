//! Local control for a single installed, disposable machine. A persistent
//! client avoids charging process startup to every measured return.
use anyhow::{Context, Result, ensure};
use std::io::{BufRead, Write};
use std::os::unix::fs::FileTypeExt;
use virtax_host_module::Control;
use virtax_vmm::{
    HoldingRequest, MarkRequest, RewindRequest, UnmarkRequest, holding_answer::Holding,
    vmm_client::VmmClient,
};

fn inventory(regions: u64, layers: u64, expected: Option<(u64, u64)>) -> Result<()> {
    println!("regions={regions} layers={layers}");
    if let Some(pair) = expected {
        ensure!(pair == (regions, layers), "memory inventory differs");
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|s| s == "inventory") {
        let expected = match &args[1..] {
            [] => None,
            [r, l] => Some((r.parse()?, l.parse()?)),
            _ => anyhow::bail!("inventory [REGIONS LAYERS]"),
        };
        let control = Control::open()?;
        let held = control.held()?;
        let all = control
            .regions()?
            .context("module cannot enumerate regions")?;
        ensure!(all.len() as u64 == held.regions, "region count changed");
        println!(
            "in_memory={} room={} put_away={}",
            held.in_memory.0, held.room.0, held.put_away.0
        );
        return inventory(held.regions, held.layers, expected);
    }
    let [directory, id] = args.as_slice() else {
        anyhow::bail!("ORDERS_DIRECTORY MACHINE_ID")
    };
    for file in std::fs::read_dir(directory)? {
        let file = file?;
        if !file.file_type()?.is_socket() {
            continue;
        }
        let mut client = VmmClient::new(virtax_program::unix_channel(file.path()));
        let response = client
            .holding(HoldingRequest::default())
            .await?
            .into_inner();
        let Some(Holding::Busy(busy)) = response.holding else {
            continue;
        };
        let machine = busy.holding.context("no machine")?;
        if machine.id != *id {
            continue;
        }
        let shape = busy.built.context("machine is not running")?;
        ensure!(
            shape.room_cpus == machine.cpus && (1..=2).contains(&machine.cpus),
            "use one or two fixed processors"
        );
        ensure!(shape.room_memory == 0, "turn off memory resizing");
        ensure!(machine.nets.is_empty(), "remove network devices");
        ensure!(busy.lost.is_empty() && busy.reset.is_empty(), "lost device");
        println!(
            "ready cpus={} bytes={} nets=0 boots={}",
            machine.cpus, shape.memory, busy.boots
        );
        let mut mark = None;
        std::io::stdout().flush()?;
        for line in std::io::stdin().lock().lines() {
            let order = line?;
            let answer = match (order.as_str(), &mark) {
                ("mark", None) => client.mark(MarkRequest {}).await?,
                ("rewind", Some(name)) => {
                    client
                        .rewind(RewindRequest {
                            mark: String::clone(name),
                            full: false,
                        })
                        .await?
                }
                ("unmark", Some(name)) => {
                    client
                        .unmark(UnmarkRequest {
                            mark: String::clone(name),
                        })
                        .await?
                }
                ("probe", None) => {
                    let err = client
                        .pause(virtax_vmm::PauseRequest {})
                        .await
                        .expect_err("pause during run was accepted");
                    ensure!(
                        err.code() == tonic::Code::FailedPrecondition
                            && err.message() == "unmark before pausing",
                        "unexpected pause refusal {err}"
                    );
                    println!("probe refused");
                    std::io::stdout().flush()?;
                    continue;
                }
                _ => anyhow::bail!("unexpected order"),
            }
            .into_inner();
            ensure!(
                answer.refusal == 0,
                "{order} refused: {:?}",
                answer.refusal()
            );
            ensure!(
                !answer.mark.is_empty() && mark.as_ref().is_none_or(|m| m == &answer.mark),
                "mark changed"
            );
            mark = (order != "unmark").then_some(answer.mark);
            println!("{order} ok released={}", answer.released);
            std::io::stdout().flush()?;
        }
        ensure!(mark.is_none(), "controller closed with a live mark");
        return Ok(());
    }
    anyhow::bail!("no VMM holds that machine")
}

#[test]
fn one_leaked_layer_fails_even_when_every_region_is_gone() {
    inventory(0, 0, Some((0, 0))).unwrap();
    assert!(inventory(0, 1, Some((0, 0))).is_err());
    inventory(1, 1, Some((1, 1))).unwrap();
    assert!(inventory(1, 2, Some((1, 1))).is_err());
}
