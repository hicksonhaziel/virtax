<!--
SPDX-FileCopyrightText: 2026 Hickson
SPDX-License-Identifier: Apache-2.0
-->

# What Mulligan changes in virtax

This is a fork of [virtax](https://github.com/boxd-sh/virtax) for
[Mulligan](https://github.com/hicksonhaziel/Mulligan), made in the boxd virtax
hackathon. It is not an official virtax release, and boxd does not maintain it.
Everything not named here is virtax's own work.

It adds one ability: **a running machine can be marked, and later taken back to
that instant in place.** Same process, same boot. Memory, processors, devices,
clocks and disk go back together.

## Why inside virtax

virtax can already go back, by starting a new machine from a point. Mulligan
runs one test, goes back, and runs the next, often hundreds of times, with a
pytest session and a database already open. Replacing the machine each time is
the wrong tool for that, and a program outside the monitor cannot put a live
processor or a device queue back. So the work is in the monitor and in the
storage server.

[See all of it as one diff](https://github.com/hicksonhaziel/virtax/compare/144ec78e8...mulligan):
about 7,100 added lines in 43 files, 3,100 of them in test and example files.
That comparison also shows one commit by virtax,
[86aaf6015](https://github.com/hicksonhaziel/virtax/commit/86aaf6015), a fix for
new images that we picked from their later work.

## Where to read

| Piece of state | File | What to look for |
|---|---|---|
| The order of a rewind | [`vm/rewind.rs`](worker/vmm/src/vm/rewind.rs) | Park, stop the devices, put everything back, check, and only then run. An error after parking leaves the machine parked for good |
| Memory | [`rewind/hot.rs`](worker/vmm/src/vm/rewind/hot.rs), [`rewind/reference.rs`](worker/vmm/src/vm/rewind/reference.rs) | Private pages are released. Pages that every job writes are kept, and their marked bytes copied back |
| Processors and clocks | [`arch/x86_64/rewind.rs`](worker/vmm/src/vm/arch/x86_64/rewind.rs) | Registers go back on a live processor, with the flush of address translations that a new processor never needs |
| A dying guest | [`vm/vcpu.rs`](worker/vmm/src/vm/vcpu.rs) | A panic, reset or poweroff of a marked machine parks it instead of ending it, so a rewind can undo it |
| Devices | [`vm/pci.rs`](worker/vmm/src/vm/pci.rs), [`virtio/`](worker/vmm/src/vm/virtio) | Queues are staged while everything is stopped, and stay quiet until every check has passed |
| Disk | [`vhost/scratch.rs`](worker/storage/src/vhost/scratch.rs), [`rewind/disk.rs`](worker/vmm/src/vm/rewind/disk.rs) | After a mark, writes go to a map in the storage server and never to the real disk. A rewind empties the map |
| What survives | [`vm/notebook.rs`](worker/vmm/src/vm/notebook.rs), [`orders/run.rs`](worker/vmm/src/orders/run.rs) | 4 MiB outside the guest's memory, for jobs and results. The host touches it only while the machine is parked |
| The proof | [`rewind/prove.rs`](worker/vmm/src/vm/rewind/prove.rs) | Reads the live state back through KVM and compares it with the mark, separately from the code that restored it |

[State at a mark](https://github.com/hicksonhaziel/Mulligan/blob/main/docs/state.md)
lists every field, and
[Architecture](https://github.com/hicksonhaziel/Mulligan/blob/main/docs/architecture.md)
follows one job through all the parts.

## What stays as it was

- **virtax's kernel module is unchanged.** We use the memory layers it already
  has.
- **An ordinary build refuses the new orders.** They need x86-64 and the
  monitor's `rewind` feature, and the administrator chooses each machine that may
  be marked.
- The control plane, the API, the SDKs, `vx` and the network are unchanged.

## How it was checked

- [10,000 rewinds from one mark](https://github.com/hicksonhaziel/Mulligan/blob/main/evidence/phase-7/README.md#again-on-the-fixed-core)
  gave no wrong answer, and 100 of 100 wrecked guests came back. That ran on
  `b273f3592`, the last commit here that changes code.
- [Nine mistakes planted in our own code](https://github.com/hicksonhaziel/Mulligan/blob/main/evidence/phase-7/README.md#nine-deliberate-mistakes)
  show what the checks catch. One escaped our lab and
  [needed a test of its own](https://github.com/hicksonhaziel/Mulligan/blob/main/evidence/translations/README.md).
- Tests for the disk map, the page policy, the checks and the run order sit
  beside the code. [`rewind_lab.rs`](worker/vmm/tests/rewind_lab.rs) drives a
  real guest.

## Limits

One or two processors, a fixed amount of memory, one boot disk, no network
device, and one mark each time a machine starts. Timings come from a nested lab.
[All the limits](https://github.com/hicksonhaziel/Mulligan#limits).

## Run it

Follow [Mulligan's install page](https://github.com/hicksonhaziel/Mulligan/blob/main/docs/install.md)
on a disposable server. It builds this branch, and can put the released virtax
programs back.

## License

Our changes keep the license of the files they touch. See [LICENSE](LICENSE).
Most of virtax's core is for noncommercial use, with exceptions. virtax does not
take pull requests from outside, so please do not send them this work.
