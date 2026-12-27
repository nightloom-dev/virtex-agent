# Lazarus

Lazarus keeps an unmodified [virtax](https://docs.virtax.dev) machine alive when the worker under it dies. Redis with
persistence off, Postgres on `tmpfs`, an SSH session with `vim` open: they continue on another worker with the same
memory, the same processes and the same TCP connections.

On its own, virtax takes the machines of a dead worker down until that worker comes back, and their memory is lost.
Lazarus adds Remus-style fault tolerance from the outside, through the public API. virtax itself is not patched.

> **Status: work in progress, no measurements yet.** Nothing here has run on a virtax cluster with KVM. The table below
> says what was checked and where. No number in this file is a measured result: they are goals, limits of the design,
> figures published by the virtax team, or counts from an emulated cluster, and each is labelled as such.

## What was checked, and where

| What | Checked on | What that does not show |
| --- | --- | --- |
| The guest agent holds packets, releases them by epoch and survives a restart | a real Linux kernel, in a network namespace; an emulated virtax cluster | latency |
| Agent, host service and controller together: waiting output starts an epoch, and nothing leaves the machine before the point is ready, also when the agent is killed or its queue overflows. A packet capture on the worker was compared with the controller's journal | real virtax 0.1.18, three emulated nodes without KVM | any timing, load |
| The controller moves a machine to another worker with its address and its TCP connections after the worker loses power, its network is cut or the VMM is killed. In one run a machine went through five worker reboots in a row with no manual step: every acknowledged Redis write was there, and all Redis and SSH connections stayed open. A worker that was cut off for nine minutes sent nothing from the old machine after it came back | the same emulated cluster, with our agent | recovery time. In another run a failure fell into a full compaction, and the machine was lost ([limits](#limits)) |
| Compaction windows: the controller drops old points by itself, the memory layers merge, and the machine keeps going past the 64-layer limit. The longest run went through 17 generations in a row, one of them with a full compaction, and virtax refused no capture | the same emulated cluster | how long a window lasts and what share of time is protected. In an earlier run the emulator crashed the worker's kernel (a data race in QEMU itself); the machine came back from the base point of that window, as designed |
| Smaller failures: the host service crashes, both workers lose the pool, the controller is killed in the middle of a failover, the standby worker is cut off. In each run the acknowledged writes and the connections survived, and the dead standby raised an alarm | the same emulated cluster | any timing |
| Failures that virtax does not call a dead worker: `kill -9` of the VMM, a reboot faster than `dead_after`, a power loss in the middle of a capture. Each time the machine came back from its last ready point and the acknowledged writes were there; after the fast reboot two of four client connections were reset ([limits](#limits)) | the same emulated cluster, a run or two of each | how often connections are reset |
| The controller's state machine and its link to the workers | unit tests and an in-memory fake of the Control API | that virtax behaves the way the fake does |
| The protocol itself: a [Stateright](https://github.com/stateright/stateright) model walks through every order of messages, losses, repeats and restarts within small limits: 4 epochs, 2 requests and 2 failures (10.8 million states), or 3 failures with fewer of the rest (41.9 million). The model and a test on the fake found four ways to break the promise, each needing the agent, the machine and the controller to fail almost at once. All four are closed in the model and in the controller | `crates/model` | that the code follows the model, or that virtax behaves as the model assumes |
| The history verifier catches broken histories | brute force on small histories, deliberately broken ones | real load |

## How it works

The rule is *output commit*: nothing leaves the machine until the state that produced it is safe on another disk.

```mermaid
sequenceDiagram
    participant C as Client
    participant G as lazarus-guest (in the machine)
    participant K as lazarus-ctrl
    participant V as virtax
    C->>G: request
    Note over G: the reply waits in NFQUEUE
    G->>K: output is waiting
    K->>G: Seal(term, epoch)
    K->>V: Machine/Capture
    V-->>K: PointReady
    K->>G: Release(term, epoch)
    G->>C: reply
```

- **Epochs.** The agent holds outgoing packets in `NFQUEUE`. The controller seals an epoch, captures the machine and
  waits until virtax reports the point ready. Only then are the packets of that epoch released. A client never sees a
  reply whose state could still be lost. The price is latency: every reply waits for a point.
- **Generations.** virtax keeps at most 64 memory layers per machine, and layers under a live point cannot be merged.
  After at most 40 epochs Lazarus opens a short *compaction window*: it drops all points but one and lets the layers
  merge. A failure inside a window can lose acknowledged writes. Windows are measured and reported, not hidden.
- **Failover.** The worker is declared dead. The controller raises the *term*, points the public ports at a stopped
  machine so that nobody answers clients with a reset, removes the old machine, starts a new one from the last ready
  point with the same address on another worker, points the ports at it and lets it speak. The guest kernel still has
  the TCP state, so connections carry on.
- **Split brain.** An isolated worker keeps running the old machine, but nothing leaves it: output needs a release from
  the controller, and the old machine never gets another one. Removing the old machine from the cluster is not enough: in
  two emulated runs without the agent, a worker that came back let 4 packets and 1 packet out before it ended the machine.

| Part | Where it runs | What it does |
| --- | --- | --- |
| `lazarus-guest` | inside the protected machine, as a guest service | holds outgoing packets by epoch |
| `lazarus-host` | on every worker, as a host service | heartbeats, passes calls to the agent |
| `lazarus-ctrl` | on the control node | epochs, generations, fencing, failover |
| `lazarus` | the operator's machine | `protect`, `status`, `events`, and `dashboard`, a live screen of the cluster |
| `lazarus-bench` | the load machine | load, faults, and a verifier that judges the run by what clients saw |

It uses these parts of virtax: points and captures, disk copies, public ports, cluster events, host services (`WhoIs`,
`Hosted.Call`) and guest services with hooks. The version is pinned: **0.1.18** for the cluster, `vx` and the Rust SDK.

## Run it from scratch

You need Linux x86_64 with Rust, `just`, `vx` 0.1.18, `ssh` and Docker on your side, and servers on the other:

- **one server** — enough for the epoch loop and for killing a machine's VMM;
- **a cluster** — needed to survive the death of a worker: one server for control and ingress, two workers, and a
  storage pool both workers can reach (NVMe over TCP, or a bucket).

Workers need kernel 6.17 or newer, systemd, `/dev/kvm` and password-less `sudo`. On Google Cloud, set
`net.ipv4.conf.all.rp_filter = 2` on them.

No servers at hand? `e2e/lab` builds either layout from QEMU virtual machines on one Linux machine: `lab.sh up single`,
then `lab.sh env` prints the variables that would go to `.env`. With nested KVM that is a small but real stand. So far we
have only run it in emulation, without KVM, where virtax behaves the same but every timing is meaningless.

1. Copy `.env.example` to `.env` and fill it in. The file is ignored by git. The main values:

   | Variable | Meaning |
   | --- | --- |
   | `LAZARUS_LAYOUT` | `single` or `cluster` |
   | `LAZARUS_CONTROL_SSH`, `LAZARUS_WORKER1_SSH`, `LAZARUS_WORKER2_SSH` | how you reach each server: `user@host` or a name from `~/.ssh/config` |
   | `LAZARUS_CONTROL_AT`, `LAZARUS_WORKER1_AT`, `LAZARUS_WORKER2_AT` | the address by which the servers see each other |
   | `LAZARUS_PUBLIC_ADDRESS`, `LAZARUS_INGRESS_IF` | the address for public ports and the interface that carries it |
   | `LAZARUS_INGRESS_AT` | a second address of the control server, for the ingress node |
   | `LAZARUS_OUTSIDE_IF`, `LAZARUS_DNS` | the workers' uplink interface and a DNS server they can use |
   | `LAZARUS_NVME_*`, `LAZARUS_WORKER*_HOST_ID` | the shared pool; host ids come from `uuidgen` |
   | `LAZARUS_POOL_SIZE` | `single` only: size of the pool file, for example `2TiB`; the file is sparse |
   | `LAZARUS_HOST_IMAGE`, `LAZARUS_GUEST_IMAGE`, `LAZARUS_DEMO_IMAGE` | names of the three images in your registry; every build needs a new tag |
   | `LAZARUS_CTRL_BIN` | the controller binary |

2. `just first-day` checks the servers and changes nothing on them.
3. `just secrets` creates a CA, a certificate for the controller and two tokens in `.lazarus-state/`.
4. `just install base` installs virtax with its own installer. Keep `.virtax-state/`: without it the cluster cannot be
   changed again. Put the address of the control node and the key from `.virtax-state/api-key` into `.env` as
   `VIRTAX_API` and `VIRTAX_API_KEY`.
5. `just images` builds the three images, `just publish` pushes them; run `docker login` first. Then
   `just virtax-secrets`, `just ctrl` and `just install full`: the last one adds the two services to the cluster. It
   restarts the control node and drains the workers, so do it before the demo, not during it.

`just bench` runs the whole series: worker failures under a Redis, Postgres and SSH load, then the same failures without
Lazarus, then a report by the verifier. Start small: `just bench --failures 6 --per-machine 3`. So far it has run
once from start to end, with three failures, in an emulated cluster: a rehearsal, not a result.

### See a failover

`just demo` does it in one command: it starts a machine with Redis (no persistence), Postgres, `sshd` and `vim`,
protects it, puts load on it, reboots its worker and shows on one screen what was before and after, and what the
verifier found lost. It prints an `ssh` command to keep `vim` open next to it.

```bash
just demo                  # reboot the worker
just demo --cut --wait     # cut it off the network instead, when you press Enter
just demo --fill 500       # with 500 MiB of data in Redis
just demo --unprotected    # the same without Lazarus: see what is lost
just demo --keep           # leave the machine; how to remove it is printed
```

`just chaos reboot|cut|vmm [MACHINE]` causes one failure under a machine that is already protected and waits until it
is protected again. `just chaos cut --keep-ssh` leaves ssh to the cut-off worker working, to watch it hold the packets.

Both need a cluster with the controller and the services in it (step 5), `lazarus` and `lazarus-bench` built with
`cargo build --release`, and three more values in `.env`: `LAZARUS_CTRL` (address and port 7600 of the controller),
`LAZARUS_TOKEN` (from `.lazarus-state/operator-token`) and `LAZARUS_FAULT_NODES`, the list of servers they may bring
down, for example `"worker1 worker2"`. So far both have run only on an emulated cluster: the real virtax 0.1.18 on
virtual machines without hardware virtualization. That is a rehearsal, not a result.

### Settings on the client

A connection survives only if the client is patient and keeps knocking:

- TCP keepalive of 1 second. Without it, a client waiting for a reply that was already released may wait forever. It is
  not free: the guest answers every probe, the answer is output, and output costs an epoch. One idle connection with a
  1-second keepalive means about one epoch per second. A longer interval saves epochs and pool space but lets such a
  client wait longer after a failover.
- `TCP_RTO_MAX_MS = 1000` (Linux 6.15+) together with `TCP_USER_TIMEOUT` of two minutes or more. The first keeps retries
  frequent, so the pause does not grow longer than the failover itself. On its own it makes the connection die sooner.
  The second is how long the client waits for an answer before it gives the connection up.
- For SSH: `ServerAliveInterval 1` and `ServerAliveCountMax 120`. With the default count `ssh` gives up after about four
  seconds. `ssh` has no option for the retry limit, so its pauses still double: 120 covers an outage of about a minute.

The agent sets the same retry limits inside the machine. A program that opened its listening socket before the agent
started keeps the old limits until it is restarted.

## Results

None yet. These are the goals the runs will be judged by:

| Measure | Goal | Measured |
| --- | --- | --- |
| Acknowledged writes lost outside compaction windows, 50 worker failures | 0 | — |
| Packets leaked by the old machine during a network split | 0 | — |
| TCP connections with keepalive that survive a worker's death | 100% | — |
| Recovery time, p95 | `dead_after` + 3 s on bare metal, + 5 s on Google Cloud | — |
| Share of time under protection, under load | at least 90% | — |
| 60 minutes of load | no refused captures, pool usage does not grow | — |

For scale: the virtax team reports a median of 0.118 s from capture to a ready point, over three runs of an idle machine
on bare metal. Every reply of a protected machine waits at least that long.

Results will go to `results/`, one file per run, with the hardware and the exact command.

## Limits

- **Compaction windows.** If the worker dies inside one, acknowledged writes of the current generation are lost. If it
  dies inside a full compaction (one window in twelve, and often the first one after a failover), no point is left and
  the machine is lost: Lazarus reports `FAILED`, and you start a new machine and protect it again. It happened once in the
  emulated cluster. The report counts such machines next to the lost writes.
- **Latency.** Every reply waits for a point. Workloads with many short round trips feel it most. A large reply waits
  for several: TCP sends about 13 KB, waits for the client's acknowledgement, doubles the amount and so on.
- **Outbound connections** opened by the machine before the failure break: their NAT state dies with the worker.
  Inbound connections through a public port survive.
- **Clients without keepalive** may hang after a failover if they were waiting for a reply that had been released.
- **Output through virtax itself** — `vx machine exec`, `vx machine logs`, `vx gateway` — bypasses the network interface
  and is not held. To protect SSH, run `sshd` in the machine behind a public port.
- **`oci` machines only.** `efi` machines have no guest services.
- **A worker that reboots quickly** starts its machines cold from their disks before anyone calls it dead. The data is
  restored from the last point, but connections may break.
- **A worker that loses power in the middle of a capture and comes back quickly** leaves the old machine listed as
  `running` for good: virtax neither starts it nor lets it be removed. Lazarus notices, takes its network away and starts
  the machine on the other worker. The old entry stays, with an alarm, until someone puts one disk layer back by hand;
  the steps are in `deploy/README.md`. Seen and cured once, in the emulated cluster.
- **The wall clock inside the machine.** virtax sets it again at every capture, so under load it may step several times a
  second. Seen in an emulated cluster. The monotonic clock is not touched: measure intervals with it.
- **One controller and one ingress node.** Losing either is not survived in this version.
- **Every epoch makes the disk's chain one layer longer**, and virtax 0.1.18 has no way to shorten it. virtax counts at
  least 64 MiB of the pool per layer, about 15 GiB a minute at four epochs a second. The real disk takes far less: about
  1 MiB an epoch plus, at most, the memory changed in it, so declare the pool larger than the disk. A longer chain also
  makes each epoch slower: in an emulated cluster a point took twice as long to become ready at 1,200 layers.
  With `LAZARUS_RELOCATE_EPOCHS=N` the controller moves the machine to a clean copy of its disk after about N epochs and
  the layers go back to the pool. Clients see a pause like the one of a failover, without the wait for `dead_after`. It
  works only while the machine does not write to its disk; our demo image does not. It is off by default, and with it off
  the pool sets the limit: a declared 2 TiB last a little over two hours at four epochs a second.
- **Root inside the machine is trusted.** It can remove the rule that holds the packets.

## In this repository

| Path | What is there |
| --- | --- |
| `crates/` | the five programs, the model of the protocol, the shared contracts and the fake Control API |
| `deploy/`, `justfile` | cluster templates, installation, experiments |
| `e2e/` | acceptance scenarios and a virtual test cluster |
| `docs/architecture/` | architecture, decisions (`adr/`), what we learned about virtax 0.1.18 |

Working documents are in Russian; `docs/state/SERVER.md` is the order of runs for the first day on real servers. `scripts/verify` builds and tests everything that does not need a cluster.

The code, the deployment and the documents were made during the virtax Holiday Hackathon (21 December 2026 – 2 January
2027). The task and review scripts in `scripts/`, `.longhaul/` and `.claude/` come from a template, Longhaul Solo.
