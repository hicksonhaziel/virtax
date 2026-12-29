//! Hold the same lock as pause and stop. A second caller never queues a
//! destructive operation behind the first.
use super::{Holding, Orders, Phase, Response, Status, proto};
use crate::vm::rewind::Fault;
use proto::{
    RewindAnswer,
    rewind_answer::{Refusal, Step},
};
use std::num::NonZeroU64;

pub(super) enum Order {
    Mark,
    Rewind(proto::RewindRequest),
    Unmark(proto::UnmarkRequest),
}

fn refuse(reason: Refusal) -> Response<RewindAnswer> {
    Response::new(RewindAnswer {
        refusal: reason.into(),
        ..Default::default()
    })
}

fn failed(error: anyhow::Error) -> Status {
    Status::failed_precondition(format!("{error:#}"))
}

impl Orders {
    pub fn prove(mut self, every: Option<NonZeroU64>) -> Self {
        self.prove = every;
        self
    }

    pub(super) async fn order(&self, order: Order) -> Result<Response<RewindAnswer>, Status> {
        let every = self.prove;
        self.blocking(move |shared| {
            let Ok(mut holding) = shared.holding.try_lock() else {
                return Ok(refuse(Refusal::Busy));
            };
            let Holding::Busy(held) = &mut *holding else {
                return Ok(refuse(Refusal::NoMark));
            };
            let Some(vm) = held.vm.as_mut() else {
                return Ok(refuse(Refusal::NoMark));
            };
            if held.jobs.is_some() || held.ending || held.phase != Phase::Running {
                return Ok(refuse(Refusal::Busy));
            }
            let id = match &order {
                Order::Mark => {
                    if held.mark.is_some() {
                        return Ok(refuse(Refusal::Busy));
                    }
                    let mark = vm
                        .mark_configured(every.is_some(), Fault::None, || Ok(()))
                        .map_err(failed)?;
                    let answer = RewindAnswer {
                        mark: mark.id(),
                        ram_sha256: mark.digest.clone(),
                        ..Default::default()
                    };
                    held.mark = Some((mark, 0));
                    return Ok(Response::new(answer));
                }
                Order::Rewind(r) => &r.mark,
                Order::Unmark(r) => &r.mark,
            };
            let Some((mark, n)) = &mut held.mark else {
                return Ok(refuse(Refusal::NoMark));
            };
            if *id != mark.id() {
                return Ok(refuse(Refusal::StaleMark));
            }
            let mut answer = RewindAnswer {
                mark: id.clone(),
                ..Default::default()
            };
            if let Order::Rewind(r) = order {
                let full =
                    r.full || every.is_some_and(|period| (*n + 1).is_multiple_of(period.get()));
                let report = vm.rewind_checked(mark, Fault::None, full).map_err(failed)?;
                // Both cached init channels belong to the discarded vsock.
                held.connections = Default::default();
                *n += 1;
                answer.ram_sha256 = report.digest;
                answer.released = report.released;
                answer.steps = report
                    .steps
                    .into_iter()
                    .map(|(name, micros)| Step {
                        name,
                        micros: micros.try_into().unwrap_or(u64::MAX),
                    })
                    .collect();
            } else {
                vm.unmark(mark).map_err(failed)?;
                held.mark = None;
            }
            Ok(Response::new(answer))
        })
        .await
    }
}
