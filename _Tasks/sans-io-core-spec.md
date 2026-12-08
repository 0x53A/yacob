# Sans-IO Core Architecture Specification (RFC — v8.2)

> **Status: FROZEN — RFC v8.2 (2026-11-29), frozen by Lukas on
> 2026-11-29.** Implementation starts with Phase 0. Changes from here on
> are made together with the slice that needs them, with a note in §0. The
> G431 transmit spike and the RAM numbers remain gates for their slices
> (§11). §3.7 (no busy-waiting) was added at freeze time. The Phase 0
> and 1 code changes are implemented. Phase 2a.1 has the SDO remapping
> checks and a build-time G431 baseline. The stack-owned store is next.
>
> **Decided by Lukas:** the SDO client timeout is timestamp-based
> (2026-11-29). Everything else is **reviewer consensus or Claude's
> proposal**. §12 lists what is still open.
>
> The remaining unknowns need hardware or a build: the G431 transmit spike
> and the RAM numbers (§11).
>
> **Author constraints (Lukas, 2026-11-24):**
> - Lukas is the sole consumer; downstream repos are adapted to match.
> - **Clean breaking changes are welcome.** No legacy shims (`Node::process`,
>   `DIRTY_SET`, `CanDemux`, `OdEvent` queue, …) once superseded.

## 0. Implementation notes

- Phase 0 uses an explicit browser Origin allowlist and a loopback default
  for host canwsd. Authenticated remote deployments use a reverse proxy.
- Phase 1 keeps reset RX gating in 2b. The polling node shares runtime
  reset between local and NMT requests and uses a per-TPDO payload
  snapshot for OD mutations.
- The initial Phase 2a.1 change enforces disabled-PDO mapping writes on the
  existing SDO path. The composed storage cut will share these checks with
  local writes and deployment replay.
- Phase 2a.1 (stack-owned comm store): `CommStorage::defaults(&'static CommDefaults)`
  and `CommStorage::restore_defaults(&mut self, &'static CommDefaults)` take
  `OD::COMM_DEFAULTS` explicitly rather than encoding `OD` in the storage type,
  allowing `FixedCommStorage` on stable Rust without `PhantomData<OD>`. Scalar
  communication parameters (`0x1005`–`0x1007`, `0x1014`–`0x1015`, `0x1017`,
  `0x1019`) live in `Node`'s core structs and are restored alongside `CommStorage`
  from `OD::COMM_DEFAULTS` on reset. `NodeConfig` drops the `tpdo`/`rpdo`/`sdo_servers`
  arrays (now sourced from `OD::COMM_DEFAULTS`).

## 1. Goal and scope

`canopen-core` becomes a deterministic, sans-IO protocol core. It is `no_std`
and `no_alloc` by default, and it has no clock, transport, runtime or lock.
Every input is explicit: a frame with its timestamp, the current time, an
application mutation, a hook disposition, or a transport accept/refuse.
Outputs are frames handed to a send closure, level state, and sticky event
bits. The same core runs on STM32 (Embassy), on Linux or desktop hosts, and
in browser WASM.

The core uses `&mut self` state machines, not by-value functional updates, so
an OD with `domain<N>` buffers is never copied on an MCU stack (`A03`).

The six current I/O leaks that this removes are `Node::process` with
`nb::Can`/`Clock` (plus `OdEventSignal` and `SharedNode`), `SdoDriver`/
`AsyncCan`, `SharedCanBus`/`TxQueue`/`run_pump`, `SdoPort`/`CanDemux`,
`SlcanTransport`/`IoPort`, and `MailboxTransport`. They cause `R05`, `R10`,
`R14`, `DSIM-02`, `K37`, `K42`, `K49`, `K63`, `A08` and `A11`.

## 2. Crate topology

```text
Pure sans-IO (no_std, no_alloc default; no I/O, no async runtime)
├── canopen-core    Node, Master, SdoServer codec, SdoChannel, PDO, NMT, SYNC,
│                   HB, EMCY, LSS, SlcanDecoder. Deps: heapless (+ optional
│                   alloc, defmt, embedded-can [Frame impl for CanFrame only])
├── canopen-derive  Proc macros
└── canwsd-proto    canwsd wire format, filters, REST/JSON types

Shells (own I/O, timers, tasks, supervision)
├── canopen-embassy SharedNode, protocol runner, MailboxTransport
├── canopen-std     Single-owner host actor around Master (and an optional
│                   Node), typed async SDO handles, serial SLCAN
├── canopen-linux   SocketCAN, UnixSerialPort, UDP multicast,
│                   WebSocketTransport, CLI helpers
└── canopen-web     Browser runner around Master: WebSocket (canwsd) and
                    Web Serial (single-owner lifecycle, K43)

Separate RFC: canopen-eds (syn-free EDS/DCF schema and parser; A10, K05, R15)
```

**Dependency rule for `canopen-core`:** no `std`, `embassy-*`, `nb` or
`critical-section`. An optional, default-off `embedded-can` feature provides
only `impl embedded_can::Frame for CanFrame`.

Every non-CAN transport (serial or SLCAN, RTT, UDP, WebSocket) is a byte or
datagram pipe plus a pure framing codec. The core sees only `CanFrame`.

## 3. Time model

### 3.1 Clocks

All times are monotonic `u64` microseconds in one documented clock domain per
shell. No `wrapping_sub`. `Node` and `Master` keep two watermarks:

- **`last_now_us`, the service clock.** Raised by `advance(now, _)`, by
  `poll_transmit(now, …)`, and by `on_rx` when `rx_ts` is later. It drives producer timers and
  `poll_transmit` commits.
- **`rx_horizon_us`, the receive clock.** It is half-open: the shell attests
  that every frame stamped `< rx_horizon` has been passed to `on_rx`. It
  drives receive-side deadlines. Invariant: `rx_horizon_us <= last_now_us`.

```rust
pub fn advance(&mut self, now_us: u64, rx_horizon_us: u64, hooks: &mut impl NodeHooks<OD>);
// now = max(now_us, last_now); horizon = min(max(rx_horizon_us, horizon), now)
```

A frame's event time is its `rx_ts` and is never clamped up to `last_now`.
A frame stamped below the current horizon breaks the shell contract: it
triggers `debug_assert`; in release it is counted and processed at
`rx_horizon_us`.

### 3.2 Timer classification

| Timer | Side | Boundary (`due` = first instant the transition happens) |
|---|---|---|
| SYNC producer | producer | phase-locked `next_due += k·period`; skips missed cycles, never bursts (`K35`) |
| Own heartbeat | producer | phase-locked like SYNC (`K35`) |
| TPDO event timer | producer | `last_confirmed_tx + timer`; restarts on every confirmed TX, not phase-locked |
| TPDO inhibit | producer | `last_confirmed_tx + inhibit`; `None` before the first send (`K50`) |
| SYNC window close | producer | window is inclusive: TPDO offered while `t <= open + window`, so `due = open + window + 1` |
| Heartbeat consumer lease | receive | `last_seen + timeout + 1`. A frame stamped exactly `last_seen + timeout` still renews |
| RPDO deadline | receive | `last_rx + deadline + 1`, same rule as the heartbeat lease |
| SDO server inactivity | receive | `last_rx + SDO_TIMEOUT` (the current server uses `>=`; kept) |
| SDO client response | receive | `D + 1` for the inclusive deadline `D`. Armed only while the peer owes a reply (§9.2) |
| SDO client admission | producer | `ready_at + admit_timeout`, from the moment a request frame is ready to send, whether or not an offer was attempted (§9.2) |
| SDO client reuse fence | receive | `abort_offer + 1`: the channel reopens once the horizon passes the abort's offer stamp (§9.2) |
| Host TX stall (shell) | producer | `oldest_ready + TX_STALL` while send work is ready and nothing is admitted (§10.5) |

All `due` values come from `checked_add`; on overflow the result is `None`
(never). Producer timers transition when `last_now >= due`. Receive timers
transition when `rx_horizon >= due`; that is the earliest point at which
silence before `due` is proven. The stamp reported to the application for a
receive-side expiry is `due`, never the wake time.

### 3.3 `next_deadline_us`

```rust
/// Absolute time of the next timer-driven transition. Excludes TX readiness,
/// so a full mailbox never causes a zero-delay spin.
pub fn next_deadline_us(&self) -> Option<u64>;
```

It returns the minimum of:
- producer `due` values `> last_now`;
- receive `due` values `> rx_horizon`.

A receive `due` in `(rx_horizon, last_now]` is returned as-is, already in the
past. It means "drain RX or re-attest the horizon", **not** "wake now":
- If the shell can attest the horizon up to its clock (sample, then observe
  every source empty), it does so in the same turn and the receive timer
  fires; no wait happens.
- If it cannot (a lagging source such as a WebSocket worker), it waits for
  that source's next frame or attestation notification, bounded by its
  `MAX_RX_LAG` fault deadline (§3.5). It never sleeps "until" a past
  instant, which would return at once and repeat.

Blocked TX work never yields a `due <= last_now`.

### 3.4 `on_rx` order

```rust
pub fn on_rx(&mut self, frame: &CanFrame, rx_ts: u64, hooks: &mut impl NodeHooks<OD>);
```

Precondition: the shell attests that no frame stamped `< rx_ts` is still
undelivered, across **all** RX sources (§3.5). Then, in this order:

1. Expire receive-side timers with `due <= rx_ts` (horizon is now `rx_ts`).
2. Advance producer timers to `max(last_now, rx_ts)`.
3. Dispatch the frame at event time `rx_ts`. Leases and RPDO freshness renew
   from `rx_ts`. An external SYNC opens its window at `rx_ts`, so a SYNC
   stamped 100 with a 10 µs window and serviced at 120 still commits
   buffered RPDOs but offers no synchronous TPDO for that pulse.
4. `rx_horizon = max(rx_horizon, rx_ts)`, `last_now = max(last_now, rx_ts)`.
5. **Settle.** Dispatch can arm a producer timer whose `due` is already
   `<= last_now`. Example: the SYNC above opens at 100 with `due_close = 111`
   while `last_now = 120`. Such timers transition now, with their `due` as
   the event stamp, so the window above is already closed when `on_rx`
   returns. This is the same code as `advance`, and it is idempotent.

**Settling rule (all entry points).** Every public `&mut` entry point ends
with step 5: `on_rx`, `advance`, `poll_transmit`, `complete_sdo`/`release`,
`write_local`, `notify_changed`, `set_error`/`clear_error`, and the
`OdGuard` drop. An application mutation that arms an already-due producer
timer, such as a new 0x1017 value on a stale phase or an inhibit time that
already elapsed, is therefore resolved before control returns. It can never
hide behind `next_deadline_us`, which keeps the `due > last_now` filter
(§3.3, invariant 12).

Frames with equal stamps are processed in delivery order. A late heartbeat
stamped after its lease expired therefore yields `timed_out` then
`recovered` sticky bits, with level state `Alive`.

### 3.5 Horizon contract (per shell)

- **Named timestamp boundary.** Each transport documents where `rx_ts` is
  taken: FDCAN TSC or RX ISR (close to the bus), the embassy task that
  drains FIFO0 (software ingress), socketcan at `recv()` with the
  monotonic clock (userspace ingress; `SO_TIMESTAMP` is `CLOCK_REALTIME` and
  can jump),
  the WS worker (after canwsd and network). Every timing guarantee holds
  relative to that boundary. A late stamp can fabricate
  `timed_out → recovered`. Nodes with tight consumer margins stamp in the ISR
  or use the TSC.
- **Per-source attestation.** Each source must be able to attest "nothing
  more below `T`", including while idle. Example: sample the clock as `T`,
  then observe the source empty. Sorting the frames currently visible is
  not enough across several FIFOs or readers. Use either a common ingress
  queue with one watermark, or a watermark-aware merge. Horizon = minimum
  over sources.
- **Faults.** If a source cannot attest progress, or `now − rx_horizon`
  stays above `MAX_RX_LAG`, that is an overload or stall fault. The lag
  counted is the **total** (transport plus hook time); hook duration may be
  measured separately for diagnosis but does not change the fault rule.
  Dropped frames are counted and do **not** hold the horizon back.
- **Defined action on persistent loss.** Raising a counter alone would
  leave receive timers blocked forever. Once the fault persists for
  `MAX_RX_LAG`, the shell **declares the source lost**:
  - **Host shells** (`canopen-std`, `canopen-web`): terminal, §10.5. The
    source never resumes within the process, so a recovered source cannot
    deliver stale frames into the old horizon.
  - **Embassy:** the single FIFO source cannot go silent while the
    peripheral is alive; a peripheral fault is reported to the application
    (§10.1), which decides between a local reset and a watchdog reset.
- **Equal stamps across sources.** The half-open watermark orders different
  stamps only. Each shell documents a fixed tie-break for equal stamps from
  different sources (source index, then FIFO order within the source) and
  keeps it fixed in turn-split tests. It does not claim to reconstruct wire
  order. FIFO order within one source is always preserved.
- **Bounded turns.** `RX_BUDGET` and `TX_BUDGET` are fairness knobs. A frame
  queued behind the budget, such as an NMT Stop, affects TX only once it is
  processed. The change in RX/TX interleaving is accepted and documented.

### 3.6 Shell turn

One exclusive turn:

1. Deliver up to `RX_BUDGET` frames in attested timestamp order through
   `on_rx`. Each `on_rx` first runs pending hook work (§4, a pending reset
   or a committed local SYNC) before it dispatches its frame.
2. `advance(clock(), horizon, hooks)`.
3. **Transmit loop,** up to `TX_BUDGET` offers:
   ```rust
   for _ in 0..TX_BUDGET {
       node.advance(clock(), horizon, hooks);          // all hook work happens here
       match node.poll_transmit(clock(), |f| transport.try_send(f)) {  // fresh sample, no hooks
           TxStep::Accepted => continue,
           TxStep::Refused  => { refused = true; break }   // transport waker armed
           TxStep::Failed   => return Err(TransportFault), // §10.5
           TxStep::Idle     => break,
       }
   }
   ```
   The clock is sampled **twice** per offer: once for `advance`, again for
   the offer, so time spent in hooks never ends up in an offer stamp.
   `advance` with nothing due is a few comparisons.
4. **Settle before release.** `advance(clock(), horizon, hooks)` once more
   before the turn releases exclusive access. A local SYNC accepted on the
   last slot is thereby applied (RPDO commit, then TPDO sample) before any
   application code can touch the OD, so a TPDO samples the process image
   of its own pulse. Its sample is fresh; no offer follows it in this turn.
5. **Continue or sleep,** decided **after** the final `advance` of step 4,
   never from the TX loop's last result: that `advance` can make work
   ready (a heartbeat due at 100 when `poll_transmit` returned `Idle` at 99
   and the final `advance` ran at 101), and no TX wake is registered for
   it. One rule covers this and an exhausted budget:
   - **RX frames still queued, or `has_tx()` and the loop did not end on
     `Refused`:** yield to the executor and start the next turn
     immediately.
   - **Otherwise** sleep until the earliest of `next_deadline_us()`, RX
     ready, TX capacity (only after `Refused`, which armed the transport
     waker), the app→protocol wake, and the shell's own TX-stall deadline
     (§10.5).
   - An RX source with an edge-triggered notification is re-polled after a
     budget-limited turn; the runner does not wait for an edge it already
     consumed.
   - **Hooks never wait on their own runner.** Hooks are synchronous; a
     hook that blocks on an SDO transfer or a channel that the same runner
     must drive deadlocks it (`block_on` inside a hook is a bug). Command
     intake and cancellation are serviced every turn, also under sustained
     RX/TX load.

### 3.7 No busy-waiting

The previous stack had code paths that spun (polling loops that treated
"no data" as "try again", wakes for work that could not progress). The
rules below make every wait in the new design an await on a readiness
notification or on a **future** timer, so an idle or blocked node uses no
CPU.

1. **`has_tx()` means offerable now.** After `advance(now, …)` returns,
   `has_tx()` is true only if `poll_transmit(now, …)` would make an offer.
   Frames waiting for a timer (inhibit, reuse fence, a SYNC window that has
   not opened) are timers, not `has_tx`. A failed reset (`config_fault`)
   makes nothing ready. This is what makes the §3.6 continue rule
   (`has_tx() && !refused` → next turn) unable to loop on work that cannot
   progress (invariant 20).
2. **A refused offer waits for the transport.** After `Refused` the runner
   sleeps on the transport's wake. A transport whose wake fires without
   capacity becoming available would spin; the G431 spike (§11) checks the
   embassy one, and host transports wait on socket writability (epoll or
   the async runtime), never on a timer retry loop. **Exception: SocketCAN
   `ENOBUFS`,** where writability does not mean capacity; see §12 item 16
   before implementing the SocketCAN shell.
3. **`next_deadline_us` returns only future producer deadlines,** and past
   receive deadlines are handled as in §3.3, so no timer is ever armed in
   the past.
4. **Phase-locked producers never burst.** SYNC and heartbeat skip missed
   cycles (§3.2); a late turn produces one frame, not a catch-up burst.
5. **Sources are awaited, never polled in a loop.** Every RX source is
   driven by a readiness notification (FDCAN RX interrupt, epoll/async
   read, WebSocket message). A read returning "no data" ends that source's
   drain for the turn; it is never retried in a loop. End of stream (serial
   EOF, `Ok(0)` on a closed fd) is a terminal fault (§10.5), not "no data"
   (today's `K58`).
6. **Turn-internal mutations do not wake the runner.** `service_requested`
   (§5.1) is set by application mutations **outside** a turn. Mutations
   made by hooks during a turn (`ResetCtx`, `od_mut` in a hook) are covered
   by the turn's own final `advance` and do not set it, so a hook that
   writes on every turn cannot keep the runner awake.
7. **App waits are edge-based.** `SharedNode::wait_for_change(mask)` and the
   host handles await a signal raised when a `NodeEvents` bit is newly
   latched; reading level state never re-arms it.

## 4. Transmit

```rust
pub enum SendAttempt { Accepted, Refused, Failed }

pub enum TxStep {
    Accepted,   // one frame offered and committed
    Refused,    // offered, refused; nothing committed; the transport waker is armed
    Failed,     // the transport reported an error; take the terminal path
    Idle,       // nothing ready to offer (pending hook work, if any, needs `advance` first)
}

pub fn advance(&mut self, now_us: u64, rx_horizon_us: u64, hooks: &mut impl NodeHooks<OD>);

pub fn poll_transmit(
    &mut self,
    now_us: u64,
    try_send: impl FnOnce(&CanFrame) -> SendAttempt,
) -> TxStep;

/// Frames ready to offer, or hook work pending (reset, local SYNC apply,
/// external abort or chunk preparation).
pub fn has_tx(&self) -> bool;
```

- **`poll_transmit` never calls application code.** It takes no hooks.
  It raises the service clock to `now_us` (never the receive horizon),
  settles producer timers (§3.4; skipped while a reset is pending or a
  replay failed, invariant 12), selects the highest-priority **prepared**
  frame eligible at `now_us`, calls `try_send` once and, on `Accepted`,
  commits it with **offer stamp** `now_us`. `Refused` and `Failed` commit
  nothing and leave it eligible.
- **All hook work lives in `advance` and `on_rx`:** applying a pending
  reset (§10.4), delivering queued external aborts and preparing the next
  external upload chunk (§7.4), and applying a committed local SYNC.
  `poll_transmit` returns `Idle` rather than offer anything that still
  needs such work, for example boot-up while a reset is pending.
- Because selection happens at the call's own `now`, a frame that became
  ineligible in the meantime (an NMT Stop processed earlier, a SYNC window
  that closed, a sequence whose offer deadline passed or whose
  authorization was revoked) is never offered.
- Nothing can mutate `Node` between selection and commit, so no TX tokens
  or generations exist. Deferred-SDO handles keep generations because they
  span turns (§8.2).
- **Offer stamp versus admission.** The offer stamp is the sample taken
  just before the nonblocking offer; transport admission happens slightly
  later, inside that one call. Every time-based TX guarantee (SDO phase
  ordering §9.2, the SYNC window, sequence offer deadlines §10.3) is
  stated at the offer stamp. Each shell documents its **offer duration**,
  the bound on sample-to-admission time for one nonblocking offer (one
  socket write, one buffer copy, one FIFO register write). A caller who
  needs a hard admission cutoff subtracts it. That is a **hard** bound only
  where the shell's scheduling bounds the time between sample and send:
  embassy with a known task priority, or a host thread with real-time
  scheduling. On a normal Linux host the task can be descheduled between
  sample and send, so the margin is best effort; safety then rests on the
  device-side RPDO deadline or heartbeat consumer (§10.3). No current
  transport can refuse a frame at admission based on a cutoff, and none can
  withdraw an accepted frame, so nothing stronger is promised.
- `Accepted` means local admission at the transport's documented boundary
  (§10.3), not delivery. `Failed` means a transport error (for example
  `ENODEV`, `ENETDOWN`, a closed socket); it is never a backpressure
  signal.
- Commit never advances the receive horizon.
  - **Async TPDO:** commit restarts inhibit and the event timer and clears
    the trigger latch.
  - **Local SYNC:** commit advances `SyncProducer` and opens the window at
    the offer stamp. It marks the pulse **pending local apply**: the next
    `advance` (the runner always calls one before releasing the node, §3.6)
    commits buffered synchronous RPDOs through `hooks` and then samples
    synchronous TPDOs, the same path as an external SYNC. As for an
    external SYNC, the RPDOs commit even if the window has closed by then;
    synchronous TPDOs are offered only within it. `on_rx` also applies a
    pending pulse before dispatching, as a safety net for callers that do
    not follow §3.6.
- **Embassy:** inside `poll_fn`, the closure polls `CanTx::write()` once
  with the runner's `Context` and maps `Ready` → `Accepted`,
  `Pending` → `Refused`. Pending G431 verification (§10.1).

**Priority order** (static; applies only up to the transport boundary,
frames already in a hardware FIFO are out of reach).

`Node`:

1. Boot-up. Exclusive until committed, and the first committed frame after
   construction or any reset. LSS responses are the one exception while the
   node is `Initialising` (§10.4).
2. SYNC pulse.
3. EMCY (FIFO).
4. Periodic heartbeat.
5. Pending synchronous TPDOs (bounded by the 0x1007 window).
6. **Single SDO frames:** server responses and timeout aborts, client
   requests, client segments of segmented transfers and client aborts
   (`Node` client channels), and LSS responses, round-robin across
   channels and LSS. A client abort supersedes its channel's pending
   request. Each channel has at most one such frame ready at a time.
7. Event-driven and timer TPDOs.
8. **Block bursts:** server block-upload segments and client block-download
   segments (up to 127 frames per sub-block), round-robin.

`Master` (canopen-std/web):

1. NMT master commands.
2. SYNC pulse (if the master produces SYNC).
3. Single SDO frames (as `Node` class 6), round-robin across channels.
4. Frame/PDO sequences and raw frames.
5. Block bursts (client block-download segments, e.g. a firmware update),
   so an update cannot starve motion sequences.

**Service bound.** No quotas exist. The guarantee is conditional and stated
in residual slots:

> If, over every interval of length `T`, the frames of the classes above a
> pending class leave at least `R ≥ 1` accepted slots, then each of the `C`
> channels ready in that class is admitted within `⌈C / R⌉ · T`.

The preconditions are the device's responsibility and are documented, not
scheduled around:
- **EMCY:** `0x1015` (inhibit) `> 0`, or an application that does not
  refill the queue continuously. The 4-deep queue bounds backlog, not rate.
- **Synchronous TPDOs:** on a consumer node their rate follows the external
  SYNC rate, which the network configuration bounds.
- **SYNC, heartbeat:** once per configured period.
- **Event TPDOs** (above block bursts): inhibit time `> 0` for TPDOs that
  can trigger continuously.

When a precondition is violated the class can starve while other frames
keep being admitted, so `TX_STALL` does not fire. That is a device
configuration error, reported by the stack's counters (EMCY drops, the
time a class-6 frame has been pending), not a protocol state.

## 5. Application interface

### 5.1 Events and level state

```rust
bitflags! {
    pub struct NodeEvents: u16 {
        const RESET         = 1 << 0; // node.take_reset() -> Option<ResetType>
        const NMT_CHANGED   = 1 << 1; // node.state(), node.nmt_session()
        const MODIFIED      = 1 << 2; // node.take_modified()
        const HB_CHANGED    = 1 << 3; // per-monitor sticky bits + level state
        const RPDO_DEADLINE = 1 << 4; // per-slot sticky bits + level flag
        const DEFERRED_SDO  = 1 << 5; // per-channel deferred-op handle
        const CONFIG_FAULT  = 1 << 6; // node.config_fault(): a reset's replay failed (§10.4)
        // bits 7..16 reserved (EMCY, LSS, …)
    }
}
```

- **Level state is authoritative.** Per-monitor heartbeat sticky bits
  (`started`, `state_changed`, `remote_reset`, `timed_out`, `recovered`) and
  per-RPDO `deadline_tripped` record that a cause occurred at least once
  since the last drain. They do not order different causes. Optional
  per-cause `u8` wrapping counters may be added.
- **Retained level queries:** `state()`, `nmt_session()` (changes on every
  NMT transition and every accepted reset, including Stop+Start inside one
  turn), `heartbeat_status(id)`, `heartbeat_boot_count(id)` with its current
  lifecycle semantics, `rpdo_deadline_expired(PdoNumber)`,
  `events_dropped`-style counters where they still apply, and
  `emcy_dropped()`.
- **New: `heartbeat_session(id) -> Option<HbSession>`**, the remote
  counterpart of `nmt_session()`. A wrapping value that changes on every
  event after which commands to that node must be re-authorized: consumer
  timeout, remote boot-up, the remote leaving Operational, and replacement
  or removal of the monitor (a 0x1016 edit that changes the producer, a
  local reset). A timeout-only edit to the same entry keeps it. `None`
  means unmonitored. Motion authorization (§10.3) binds to it; the shells
  and applications use it to invalidate cached feedback.
- **Typed changes stay.** `take_modified()` returns the modified mask; the
  generated `${Name}Change` decoding (today's `next_change()`) becomes an
  iterator over that mask that yields current values. Level semantics: one
  item per modified entry, not one per write. Applications that need every
  write in order use the hooks (inline model).
- **`service_requested`** is set by every app-side mutation made outside a
  protocol turn that can create protocol work (hook mutations inside a turn
  do not set it, §3.7): guard drop with changes, `notify_changed`,
  `set_error`/`clear_error`, `complete_sdo`/`release`, `request_reset`,
  `write_local`. `od_mut_untracked()` does **not** set it; a later
  `notify_changed` does. The embassy `SharedNode::with` checks
  `take_service_requested()` after each closure and wakes the protocol task.

### 5.2 `NodeHooks` (one application surface)

All synchronous callbacks from `Node` into the application go through **one
trait** with default methods. One application struct (for example a
bootloader that owns the flash driver, its busy flag and the deployment DCF)
implements all of it, and the runners thread a single `&mut impl NodeHooks`
through `on_rx` and `advance`. A new hook is a new default method, so
adding one later is non-breaking.

```rust
pub enum WriteDisposition { Commit, Handled, Abort(SdoAbort), Defer }
pub enum ReadDisposition  { Serve, Abort(SdoAbort), Defer }
pub enum RpdoDisposition  { Commit, Reject }   // Defer is unrepresentable

pub struct ObjectId { pub index: u16, pub sub: u8 }
pub struct SdoCh(pub u8);                      // 0 = default server, 1.. = 0x1201+

pub trait NodeHooks<OD> {
    // Application objects (§5.3)
    fn on_sdo_write(&mut self, _od: &OD, _ch: SdoCh, _req: &SdoWriteReq<'_>) -> WriteDisposition { WriteDisposition::Commit }
    fn on_sdo_read(&mut self, _od: &OD, _ch: SdoCh, _obj: ObjectId) -> ReadDisposition { ReadDisposition::Serve }
    fn on_rpdo_write(&mut self, _od: &OD, _req: &RpdoFieldReq<'_>) -> RpdoDisposition { RpdoDisposition::Commit }

    // External objects (§7.4). Only called for objects declared `external`.
    fn external_read(&mut self, _ch: SdoCh, _obj: ObjectId, _offset: u32, _buf: &mut [u8])
        -> Result<Chunk, SdoAbort> { Err(SdoAbort::OBJECT_DOES_NOT_EXIST) }
    fn external_begin(&mut self, _ch: SdoCh, _obj: ObjectId, _total: Option<u32>)
        -> Result<(), SdoAbort> { Err(SdoAbort::UNSUPPORTED_ACCESS) }
    fn external_data(&mut self, _ch: SdoCh, _obj: ObjectId, _offset: u32, _data: &[u8])
        -> Result<(), SdoAbort> { Err(SdoAbort::UNSUPPORTED_ACCESS) }
    fn external_end(&mut self, _ch: SdoCh, _obj: ObjectId, _crc_ok: bool)
        -> EndDisposition { EndDisposition::Abort(SdoAbort::UNSUPPORTED_ACCESS) }  // Commit | Abort | Defer
    fn external_abort(&mut self, _ch: SdoCh, _obj: ObjectId, _why: AbortReason) {}

    // Reset (§10.4). Runs synchronously before boot-up, including at power-on.
    // An error withholds boot-up.
    fn on_reset(&mut self, _cause: ResetCause, _ctx: &mut ResetCtx<'_, OD>)
        -> Result<(), ResetError> { Ok(()) }
}
impl<OD> NodeHooks<OD> for () {}
```

### 5.3 Hook rules

- `on_sdo_*` and `on_rpdo_write` see **application objects only**. Stack
  objects (§6.1) resolve synchronously inside `Node` and are never
  deferred, which rules out a TOCTOU between a deferred commissioning write
  and `CobIdPlan`.
- Resolution order for application objects over SDO:
  `existence/access → OD::validate_write → NodeHooks → od.write`.
- **RPDO writes are per field,** as today: `existence/access →
  on_rpdo_write → od.write`, field by field. RPDO writes do **not** call
  `OD::validate_write` (unchanged from today). A field rejected by
  `on_rpdo_write` leaves the others writable. Reception renews deadline
  freshness, as CiA 301 defines it (the RPDO event timer monitors
  reception, not acceptance).
  - **Why not stricter:** the gimbal drive maps controlword, mode and
    target into one RPDO and reads them as one command after each frame.
    Starting to validate the mode field per field would reject a bad mode
    while the new controlword and target take effect. Such a device
    validates the whole command in the application after `on_rx`, which
    sees one frame per call. A migration test pins this behavior for the
    gimbal mapping.
  - **Atomic RPDOs are deferred.** A generic all-or-nothing commit needs an
    infallible prepared commit in the OD, and no current device needs it.
    It can be added later as an opt-in with a default hook method.
- **Freshness is not command validity.** Freshness says the counterpart is
  sending. Whether a command is still valid (a new NMT session, a remote
  that rebooted, a repeated stale value satisfying a silence watchdog) is
  the application's decision, using `nmt_session()`,
  `heartbeat_session()` and its own command generation.
- The core shapes that are *not* additive (`SdoAccess`, the chunked read
  path, the external write sequence) are designed for streaming now (§7.1,
  §7.3, §7.4).
- Hooks run inside the turn. Their execution time delays service and counts
  toward `MAX_RX_LAG`; long work belongs in a deferred SDO operation.
- **Only `on_rx` and `advance` call hooks.** Entry points without a hooks
  parameter (`poll_transmit`, `write_local`, the `OdGuard` drop,
  `complete_sdo`/`release`, `request_reset`) never call one. Work they
  create that needs a hook is **queued** and counts as `has_tx`: a pending
  reset (§10.4), an `external_abort` owed after `complete_sdo(Err)` or
  `release` (§7.4), the apply of a committed local SYNC (§4). The next
  `advance` or `on_rx` runs it first.

## 6. Object dictionary and stack-owned storage (A06)

### 6.1 Split

`Node` owns every communication object. The generated `OD` holds only
application objects. The OD seen over SDO is a composition: `Node` routes
each `(index, sub)` to the stack view or to the OD.

**Stack objects:**

| Index | Object | Backing | Wire access |
|---|---|---|---|
| `0x1001` | error register | `EmcyProducer` | ro |
| `0x1005`–`0x1007`, `0x1019` | SYNC | `SyncConsumer`/`SyncProducer` config | rw |
| `0x1014`, `0x1015` | EMCY COB-ID, inhibit | EMCY config | rw (when declared) |
| `0x1016`, `0x1017` | heartbeat consumer and producer | monitors / producer | rw |
| `0x1018` | identity | `Node` identity (§6.4) | ro |
| `0x1200`–`0x127F` | SDO server parameters | channel table | const |
| `0x1400`–`0x1BFF` | PDO comm and mapping | comm store (§6.3) | rw / const per mapping kind |
| `0x1021`, `0x1022` | stored EDS, format | `OD::EDS_COMPRESSED` static | const |

The DSL still declares these. `tpdo[n](…)`, `sdo_server[n](…)` and the
standard indices become **initial configuration**. They are not OD fields.
The DSL rejects user fields on stack indices.

- **One source.** The macro emits one static description of the initial
  configuration (`OD::COMM_DEFAULTS`). The comm store is built and restored
  from it (§6.3), and `#[export_eds]` writes the stack sections from it at
  macro time. EDS export therefore never reconstructs stack objects from
  runtime state.
- **Presence stays explicit.** The description records which optional stack
  objects the device implements, with their access types and subindices. A
  device without `0x1017` answers an SDO read of it with `0x0602_0000`, as
  today, and its EDS omits it. The stack does not add objects the device
  did not declare.

Objects that stay in the OD for now: `0x1000`, `0x1003` (error history), and
`0x1010`/`0x1011` (store/restore, whose value model is a separate RFC). Moving
`0x1003` under `EmcyProducer` is an open question (§12).

### 6.2 Access paths

- **`od()` / `od_mut()`** return `&OD` and an `OdGuard` that derefs to
  `&mut OD`. Because the OD no longer holds stack objects, no `ProcessData`
  view is needed. The guard snapshots TPDO payloads through
  `tpdo.build_pdo_frame` into `[Option<u64>; TPDO]` and latches only the
  TPDOs whose transmitted bits changed (`A03`; no `OD: Clone`).
- **`write_local(index, sub, bytes)`** accepts every index:
  - application objects: the SDO access type is ignored (`ro` is a wire
    access type), and the write goes through the `MODIFIED`/TPDO-latch path;
  - configurable stack objects: exactly the SDO download path, including
    `CobIdPlan`, the commissioning rules (§7.2) and engine resync;
  - read-only stack objects (`0x1001`, `0x1018`, `0x1200`+, `0x1021`/`0x1022`)
    are refused with an error that names the proper API (`set_error`, …).
- **`read_local(index, sub, buf)`** reads through the same composed view.
- **Deployment configuration** (a boot-time DCF) goes only through
  `ResetCtx::write_local` inside `on_reset` (§10.4). `Node::new` leaves a
  power-on reset pending, and that reset restores the defaults first, so a
  `node.write_local` made between `Node::new` and the first `advance` would
  be erased. `node.write_local` is for live edits after boot-up, which a
  later reset discards. Application-only OD values may still be set before
  construction.
- **Hand-written ODs** implement `ObjectDictionary` for application objects
  only. They cannot reach stack state, so `&mut OD` is safe for them too.

### 6.3 Comm store

`Node` owns a comm store of type `OD::Comm: CommStorage`. The macro
generates a device-specific type, so layout and per-PDO capacities are
exact. Hand-written ODs select the core's generic default in their impl,
`type Comm = FixedCommStorage<TPDO, RPDO, SDO, HB, MAP>;` (uniform mapping
capacity `MAP`), on stable Rust, and never implement the trait themselves.
Scalar parameters common to every device (SYNC, EMCY, own heartbeat) live
in core-owned structs, not in the trait.

**One model at macro time.** The proc macro parses the DSL or EDS into one
model. Both the emitted `COMM_DEFAULTS`/`Comm` type and the `#[export_eds]`
writer consume that parsed model during expansion; the EDS writer does not
read a Rust static (which is only an output of the expansion).

```rust
pub enum PdoDir { Tx, Rx }

pub struct PdoComm {
    pub cob: CobIdSource,          // NodeRelative(base) | Absolute(id), plus valid / 29-bit flags
    pub transmission_type: TransmissionType,
    pub inhibit_100us: u16,        // TPDO only
    pub timer_ms: u16,             // TPDO event timer or RPDO deadline (sub 5)
    pub sync_start: u8,            // TPDO only (sub 6)
}

pub struct MappingView<'a> { pub entries: &'a [PdoMapping], pub active: u8, pub mutable: bool }

pub trait CommStorage {
    const TPDO: usize;                 // counts as associated consts, so
    const RPDO: usize;                 // `Node` can assert them at compile time
    const SDO: usize;
    const HB: usize;

    /// Initial configuration, built from `OD::COMM_DEFAULTS`.
    fn defaults() -> Self where Self: Sized;
    /// Restores the initial configuration in place (reset, §10.4).
    fn restore_defaults(&mut self);

    fn pdo_number(&self, dir: PdoDir, slot: usize) -> PdoNumber;
    fn pdo(&self, dir: PdoDir, slot: usize) -> &PdoComm;
    fn pdo_mut(&mut self, dir: PdoDir, slot: usize) -> &mut PdoComm;
    /// The full capacity, including entries beyond `active`.
    fn mapping(&self, dir: PdoDir, slot: usize) -> MappingView<'_>;
    /// `None` for an immutable mapping.
    fn mapping_mut(&mut self, dir: PdoDir, slot: usize) -> Option<(&mut [PdoMapping], &mut u8)>;

    fn hb_consumers(&self) -> &[u32];          // 0x1016 entries, raw
    fn hb_consumers_mut(&mut self) -> &mut [u32];
    fn sdo_servers(&self) -> &[SdoServerParams]; // 0x1200+, const
}
```

- The engines keep only runtime state (timers, latches, divisors, pending
  frames). They read configuration through the store, so no second copy
  exists. `Node`'s `TPDO`/`RPDO`/`SDO` const generics remain for the
  runtime arrays, and a `const` assertion checks them against
  `OD::Comm::{TPDO, RPDO, SDO, HB}`.
- Validation lives in `Node` (§7.2), never in the store. The store is plain
  data. Its `_mut` methods are public trait methods, but only `Node` holds
  the store and it never hands out `&mut OD::Comm`: the application
  reaches configuration only through `write_local` or `ResetCtx`, which
  validate.
- **PDO mappings:** a mutable PDO has a canonical table plus its `active`
  count. The engine iterates the active prefix. Entries beyond `active` stay
  readable and writable while `sub0 = 0`, as CiA 301 dynamic mapping needs.
  An immutable PDO's mapping is a `&'static [PdoMapping]` in flash and uses
  no RAM.
- **Mapping capacity per PDO:** DSL `mapping = mutable(max = N)`, default
  **8** for newly declared mutable PDOs, which covers any byte-granular
  mapping of 64 bits. Bit-granular devices raise it up to
  `PDO_MAX_MAPPINGS` (64). The capacity is `sub0`'s `HighLimit` in the EDS;
  writing `sub0` above it aborts with `0x0609_0031`.
  - **Never truncate.** A DSL default mapping with more active entries than
    the capacity is a compile error that names `max`.
  - **EDS import** distinguishes the implemented capacity (implemented
    mapping subindices, or a stated `HighLimit` if lower) from the active
    count in `sub0`'s default, and preserves both.
  - **Existing devices** keep their published capacity: a device whose
    shipped EDS advertises 64 entries declares `max = 64` when it migrates.
  - **Behavior change:** today every mutable PDO reserves 64 entries.
- **COB-ID provenance:** `CobIdSource` is stored per PDO and SDO channel, so
  an LSS node-ID change at `ResetCommunication` moves only node-relative
  IDs.
- **Reset** restores the initial configuration, then the synchronous
  `on_reset` hook re-applies the deployment configuration (§10.4). That
  costs no second copy of the store. **Behavior change:** today a reset
  re-syncs the engines from the OD, so every value commissioned over SDO
  survives a reset. Now only what `on_reset` re-applies survives, and
  boot-up waits until that replay succeeded.
- **RAM gate:** Phase 2a slice 1 lands with measured G431 numbers: total
  device static RAM and construction stack, for stm32-node and emdm, before
  and after. `size_of::<Node>()` alone is not enough, since it includes the
  inline OD. With the duplicate gone, immutable mappings in flash and the
  default capacity of 8, the expectation is a reduction; a regression must
  be explained before merging.

### 6.4 Identity

`NodeConfig.identity` is the single source. `from_od` fills it from the
declared 0x1018 defaults; the application may override it before
`Node::new`, for example to provision a serial number at runtime. `Node`
stores it once, and both LSS and SDO reads of 0x1018 serve that value. The
identity is immutable after construction. The node ID is separate state: LSS
may change the node ID (applied at the next `ResetCommunication`), never the
identity.

### 6.5 PDOs use the composed view

TPDO sampling and mapping validation read through the same composed view as
SDO and `read_local`, not through `&OD`. Otherwise moving `0x1001` into
`EmcyProducer` would break a TPDO that maps the error register.

- **Mapping validation** (static at construction, dynamic at `sub0 = N`)
  resolves each entry against the composed metadata: existence, size,
  `pdo_mappable` and access direction.
- **Mappable stack objects:** only `0x1001` (error register), TPDO only. Stack
  objects are never RPDO targets: a static mapping is a construction error;
  a dynamic one aborts with `0x0604_0041`. RPDO eligibility is a property of
  the object, separate from its presence in the composed view.
- **Triggering:** `set_error`/`clear_error` latch every event-driven TPDO
  that maps `0x1001`, the same way an `OdGuard` drop latches TPDOs whose
  bits changed. Sampling reads the current register at TPDO build time.
- **External objects** (§7.4) are never PDO-mappable.
- Carried forward unchanged: dummy mappings (0x0001–0x0007), partial widths
  with sign extension, and the NMT-state write policy for PDO
  communication and mapping parameters (§7.2).

## 7. SDO server and `CobIdPlan`

### 7.1 Inverted codec

`SdoServer` parses frames and yields an `SdoAccess` to `Node`. The enum is
**chunk-shaped from the start**, so streaming downloads (CiA 302 0x1F50
without host chunking) can be added later without changing `Node`, the
runners or the hook surface:

```rust
pub enum SdoAccess<'a> {
    Read      { index: u16, sub: u8, offset: u32 },
    WriteBegin{ index: u16, sub: u8, total: Option<u32> }, // size indicated by the client, if any
    WriteData { offset: u32, data: &'a [u8] },
    WriteEnd  { crc_ok: bool },
    WriteAbort,
}
```

In this spec every object uses **buffered** downloads: `Node` accumulates
`WriteData` into `DL_BUF` and performs one ordinary write on `WriteEnd`.
An expedited download yields `WriteBegin` + `WriteData` + `WriteEnd` within one
call. A later `stream` object policy routes the same sequence to the
object instead of the buffer. `Node` resolves the
access through a split-field helper over `(od, comm, tpdo, rpdo, …)`, so the
channel buffer borrow stays disjoint, then calls
`server.finish(Ok | Err(abort))`, or leaves it pending for `Defer`.

**`CobIdPlan`** has no storage: `iter_claims()` lazily chains the fixed IDs
(NMT, EMCY, own HB, LSS), active SYNC, enabled PDOs, monitored `0x1016`
producers and all SDO RX/TX IDs. It is an O(n) scan with no capacity cap.

### 7.2 CiA 301 commissioning rules

- Collisions are checked when a PDO goes live (bit 31 `1→0`) and at
  `Node::new` for enabled services, not while a PDO is parked. This allows
  swapping two PDOs' COB-IDs without a temporary ID.
- On an enabled PDO, writes may toggle only bit 31 or bit 30. Changing the
  11-bit ID aborts with `0x0609_0030` (`K09`). Inhibit time (sub 3) is
  refused while the PDO is valid. Event timer and transmission type may
  change.
- **Dynamic mapping (`K52`), validated in `Node`,** following the CiA 301
  procedure (disable the PDO, set `sub0 = 0`, edit, set `sub0 = N`,
  re-enable):
  - Every write to `sub0` and to a mapping entry requires the PDO to be
    **disabled** (COB-ID bit 31 = 1), in addition to the NMT-state policy.
    On an enabled PDO it aborts with `0x0800_0022`. Today's generated
    writers omit this check (`K52`).
  - Entry writes also need `active == 0`.
  - Writing `sub0 = N` validates entries `1..=N`: `bit_length > 0`,
    fixed-size type, `bit_length <= size·8`, `pdo_mappable`, access
    direction, and a total of at most 64 bits (`0x0604_0042`).
  - An immutable mapping refuses writes.
  - The same rules apply to `write_local` and `ResetCtx::write_local`.
- **Disabling a PDO** (bit 31 `0→1`, by SDO or locally) discards its runtime
  state encoded under the current mapping: a buffered synchronous RPDO
  frame, a pending TPDO frame and its trigger latch. Nothing encoded under
  an old layout is applied or sent after re-enabling.
- **Duplicates (`K10`):** RPDOs may share a COB-ID, and the frame is
  delivered to all of them. TPDO–TPDO and TPDO–RPDO duplicates are forbidden.
- Runtime moves of a PDO or monitored 0x1016 producer onto an SDO channel
  abort with `0x0604_0043`.

### 7.3 Transfers

- **Uploads stream** via
  `ObjectDictionary::read_chunk(index, sub, offset, buf) -> Result<Chunk, OdError>`
  (`Chunk` as in §7.4).
  That serves immutable objects (0x1021, `const` domains) without an
  889-byte buffer (`K02`, `A05`).
- **Torn-read protection uses a version, not a forced copy.** The server
  records `version` at initiate (4 bytes per channel) and compares it on
  every later chunk, including block-upload rewinds. A mismatch aborts with
  `0x0800_0020` instead of serving mixed bytes. Upload policy per object
  (DSL attribute, default `versioned`):
  - `const`: version is always 0 and is never checked.
  - `versioned`: copy-free. **Any** mutation path bumps the version: the
    `OdGuard` drop, `od_mut_untracked()`, `write_local`, SDO and RPDO
    writes. The default granularity is one OD-wide generation counter.
    That is safe without knowing which field a guard changed, at the cost
    of false aborts when unrelated fields change during an upload. A
    per-object counter is used when the application mutates the object only
    through a generated accessor.
  - `snapshot`: copied into the channel at initiate. That costs the
    object's size in RAM, so it is only for objects that change too often
    for a versioned upload ever to finish, such as a live buffer.
  - Hand-written ODs report the version themselves.
- **Stack objects** need no version: the server reads a stack value (at
  most 4 bytes) once at initiate and serves every frame of the transfer
  from that read, including a client-forced block upload.
  `0x1021`/`0x1022` are `const`.
- Block upload keeps `crc_at_subblock_start` and re-reads after a partial
  ACK. The version check makes the re-read return the same bytes.
- **Downloads** buffer into the channel's `DL_BUF`, which gives rollback on
  toggle, CRC or validation errors. Streaming downloads (CiA 302 0x1F50) are
  a follow-up RFC.
- An initiate replaces an active segmented transfer. The remaining
  `0x0000:00` aborts use the exact active `(index, sub)` where it is known.
- A pending inactivity-timeout abort is replaced by a fresh initiate (`K49`)
  when no deferred operation holds the channel.

### 7.4 External objects (proposed; the shape lands in 2a.2)

Some large objects have no storage in the OD: a firmware image that goes
straight to flash (0x1F50), an image readback, or a log in external memory.
The DSL declares them with `external`, for example
`[0x1F50] program: record { [1] data: domain, wo, external; }`. The
generated OD reserves no buffer for them, and `Node` routes their accesses
to the `external_*` hook methods (§5.2), with the channel and the object
ID. They are hook methods because they need the application's state (the
flash driver), not OD fields.

```rust
pub struct Chunk { pub len: usize, pub total: Option<u32>, pub version: u32 }
pub enum EndDisposition { Commit, Abort(SdoAbort), Defer }
pub enum AbortReason { ClientAbort, Superseded, Timeout, NmtStop, Reset, Rejected }
```

- **SDO-only.** External objects are not PDO-mappable (§6.5), and
  `read_local`/`write_local` refuse them. The application reaches its own
  resource directly.
- **Reads:** the provider returns its own `version`, for example an image
  sequence number or a counter bumped on every erase or program. The §7.3
  check then aborts an upload whose image changed mid-transfer.
  `external_read` cannot defer in this cut (§12).
- **Write transaction.** Separate methods with separate result types, so
  only `End` can defer:
  - `external_begin` returning `Err` aborts the transfer to the client and
    **opens no transaction**: no `external_abort` follows.
  - After an accepted `Begin`, the transaction ends in **exactly one** of:
    `external_end` returning `Commit` (directly, or through
    `complete_sdo(Ok)` after `Defer`), or one `external_abort(reason)`.
    `external_data` or `external_end` returning `Err`/`Abort` ends it with
    reason `Rejected` (the provider is told once, by `external_abort`).
  - A **deferred** `End` that the worker finishes with `complete_sdo(Err)`
    or `release` also ends it with `Rejected`. That abort is queued (those
    calls take no hooks) and delivered by the next `advance` or `on_rx`,
    before the channel accepts another initiate. If a cancellation (client
    abort, supersession, Stop, reset) already delivered `external_abort`
    for this transaction, none follows. A reset that runs while such an
    abort is still queued delivers `external_abort(Reset)` instead and
    drops the queued one: the provider still hears exactly one abort.
  - Abort reasons: client abort, a **superseding initiate**, inactivity
    timeout, NMT Stop, reset, rejection.
  - A committed `End` is irrevocable. A later Stop, a refused wire reply or
    a reset does not undo it; the client may not learn the outcome (§9.2).
- **Deferred `End`.** While a worker holds the claim, `external_abort`
  means **cancellation requested**, not "discard now": the worker owns the
  resource and cleanup until it calls `complete_sdo` or `release`, and the
  hardware reservation (§8.1) stays held until then. `is_cancelled(&claim)`
  reports this, including after a reset made the handle stale (§8.2).
  Without a claim (unclaimed `Defer`), the provider owns cleanup on abort.
- **Delivery.** Aborts found by `advance` (an inactivity timeout) or by
  `on_rx` are delivered in the same call. Aborts that arise in a call
  without hooks are queued as above. Preparing an external upload chunk
  (`external_read`) also happens in `advance`; the prepared frame waits
  for the next offer, so the hook's run time never enters an offer stamp
  (§4). A prepared chunk stays cached until it is accepted or the transfer
  ends, so a refused offer never calls `external_read` again.
- **Initial scope:** the routing, the hook signatures and `external_read`, in
  2a.2, because they fix the shape. Per-chunk `Defer` for `Data` arrives
  with the streaming-download follow-up RFC (it would delay only that
  segment's response or sub-block ACK, the flow control a slow flash
  program needs). Until then, an external write is collected in `DL_BUF`
  and delivered once per SDO transfer (each transfer at most `DL_BUF`), as
  `Begin`/`Data`/`End` after the last segment arrives. That matches today's
  host-chunked 0x1F50 updates without an OD staging buffer. `End` may
  already return `Defer`, through the ordinary §8 lifecycle.
- Today's emdm and f767 bootloaders stage chunks in a `domain<889>` OD
  field. They can switch to `external` and drop that buffer.

## 8. Deferred SDO operations

### 8.1 Guarantees

- **Response invariant:** each deferred operation gets at most one terminal
  reply. Once the server has processed a client abort or a superseding
  initiate on that channel, it never emits a terminal reply for the old
  operation. A reply already admitted to the transport cannot be recalled.
- **Any abort on the channel's RX COB-ID cancels**, whatever its mux
  (python-canopen sends `0x0000:00`). An interop test covers this.
- **Not promised:** exactly-once execution. A reply lost after admission,
  or a retry after `Draining` ended, executes again. Side-effect safety
  across those cases needs an application sequence or idempotency object.
- **Hardware exclusivity is the application's.** The resource owner, shared
  by the hook, the worker and every other path to the resource, reserves
  the resource as part of the claim, before starting the side effect. It
  holds the reservation until the hardware is quiescent, including across
  protocol resets. While it is held, the hook returns
  `Abort(0x0800_0022)` for conflicting requests on any index or channel.
  Dropping a token does not stop hardware work.

### 8.2 Handles

```rust
node.take_deferred(ch) -> Option<ClaimedSdo>          // claim + extract in one call
claimed.request() -> &DeferredReq                     // index, sub, kind, inline data (<= 4 B)
node.claimed_data(&claimed) -> Result<&[u8], Stale>   // DL_BUF contents of a claimed download
node.is_cancelled(&claimed) -> bool                   // Draining, or stale after a reset
node.complete_sdo(claimed, Result<(), SdoAbort>)      // consumes; uploads complete as "ready in OD, read it"
node.release(claimed)                                 // consumes; for workers that bail out
```

- **Claiming binds the request.** There is no separate inspect call. The
  worker acts on the request carried by its `ClaimedSdo`, so a request that
  superseded the one it saw earlier can never be completed by mistake. A
  claim taken after supersession claims the new request, and the worker
  sees the new request.
- `ClaimedSdo` is `#[must_use]`, `!Clone`, and carries the channel and a
  generation. Only a `ClaimedSdo` can complete or release, so "complete
  while unclaimed" is unrepresentable. The generation makes a late
  completion after a reset a no-op that returns `Err(Stale)`.
- **Cancellation survives staleness.** `is_cancelled` returns `true` for a
  handle whose generation a reset made stale, so a worker learns about the
  reset from the handle it already holds.
- **Scope to one node.** A handle used on a different `Node` is a contract
  violation, documented and not checked at runtime. It needs two `Node`s
  in one program, and `SharedNode` scopes its handles to its own static.
- **Cancellation edge.** Every cancellation sets the channel's sticky
  `cancelled` bit and raises `DEFERRED_SDO`, even when that bit is already
  latched, so a worker waiting on the mask always wakes.

### 8.3 State

Each channel has two **orthogonal** parts:

- **Operation state:** `Idle`, `Active` (a transfer in progress),
  `Unclaimed`, `Claimed`, `ResponseReady` (result known; the reply is in the
  slot), `Draining` (a cancelled claim still held by a worker).
- **Reply slot:** at most one frame awaiting TX admission. Operation-state
  changes never clear the slot implicitly. Only the rules below do.

An **upload** reply can be a final reply (expedited) or the initiate
response of a segmented or block upload. The server decides that from the
object's size at completion time, so every upload initiate is eligible for
coalescing: the client's request bytes are the same either way. Admitting a
segmented or block initiate reply resumes `Active`, with the version
recorded at completion time (§7.3).

A received initiate or abort first discards an unaccepted reply in the slot,
except where an identical retry coalesces. "Identical" means a
byte-identical expedited download initiate, or a byte-identical upload
initiate (any upload, see above), matching the stored request.

| State | Event | Peer sees | App sees | Next state, slot |
|---|---|---|---|---|
| Unclaimed | identical retry | one reply, eventually | sticky `retried` | Unclaimed |
| Unclaimed | client abort | nothing | op gone; sticky `cancelled` | Idle, slot empty |
| Unclaimed | other initiate | the new transfer, processed normally | op gone; sticky `cancelled` | new transfer |
| Claimed | identical retry | one reply, eventually | sticky `retried` | Claimed |
| Claimed | client abort | nothing | claim cancelled | Draining, slot empty |
| Claimed | other initiate | busy abort `0x0800_0022` for the new mux | claim cancelled | Draining, slot = busy abort |
| Claimed | `complete_sdo` | the reply | — | ResponseReady, slot = reply |
| Claimed | `release` | abort `0x0800_0020` | — | ResponseReady, slot = abort |
| Draining | any initiate | busy abort `0x0800_0022` (replaces an unaccepted one) | — | Draining, slot = busy abort |
| Draining | client abort | nothing | — | Draining, slot empty |
| Draining | `complete_sdo` / `release` | nothing | result dropped | Idle, **slot unchanged** |
| ResponseReady | identical retry | the saved reply, once; no re-execution | — | ResponseReady |
| ResponseReady | client abort | nothing | — | Idle, slot empty |
| ResponseReady | other initiate | the new transfer, processed normally | — | new transfer |
| ResponseReady | final reply admitted | — | — | Idle |
| ResponseReady | segmented/block upload initiate reply admitted | the upload continues | — | Active |
| Active | NMT Stop | nothing (no abort, SDO is not allowed in Stopped) | — | Idle, slot empty |
| Unclaimed | NMT Stop | nothing | op gone; sticky `cancelled` | Idle, slot empty |
| Claimed | NMT Stop | nothing | claim cancelled | Draining, slot empty |
| Draining | NMT Stop | nothing | — | Draining, slot empty |
| ResponseReady | NMT Stop | nothing; the saved reply is discarded | — | Idle, slot empty |
| Idle (slot holds a reply, e.g. a busy abort left by a released claim) | NMT Stop | nothing | — | Idle, slot empty |
| any | reset (`apply_reset`) | nothing further | handles stale | Idle, slot empty |

- **Stop clears every reply slot,** whatever the operation state, then
  applies the row for that state. `Draining → Idle` keeps preserving the
  slot within one NMT lifetime (invariant 9); only Stop and reset clear it
  unconditionally.
- **Stop runs inside RX dispatch.** The Stop rows apply when `on_rx`
  dispatches the NMT Stop, before the next frame is dispatched. A Start or
  Enter-Pre-Operational later in the same batch finds `Idle` channels and
  revives nothing. A claimed worker that completes while the node is
  stopped, or after re-entry, hits `Draining` and its result is dropped.
  This keeps today's behavior, which cancels on entry to Stopped.
- The inactivity timer is suspended while `Unclaimed`, `Claimed` or
  `Draining`. There is no server-side deferred deadline and no drain
  deadline; `Draining` ends on `complete_sdo`, `release` or reset. A host
  worker that dies is handled by the supervision contract (restarting it
  releases its handles, or the process exits).
- Segmented and block retries cannot coalesce: the deferral point is after
  the last segment, so identity is only known once the retry has re-sent
  everything.
- Client timeouts: the python-canopen default of 300 ms is shorter than a
  flash erase or a 0x1010 store. Each deferred command documents its expected
  client timeout.

## 9. Master side (`canopen-core`)

### 9.1 `SdoChannel`

- Pure client state machine for any `(tx_cob_id, rx_cob_id)`. It replaces
  `SdoDriver`/`AsyncCan`; async wrappers live in the shells.
- **One owner per `rx_cob_id`:** segment replies carry no mux. Mux is checked
  on every mux-bearing reply, and phase, toggle and sequence on segments.
- Caller-owned or streaming buffer, with an `SdoChannelBuf<const BUF>`
  convenience wrapper.
- Same surface as `Node`: `on_rx`, `advance`, `poll_transmit`, `has_tx`,
  `next_deadline_us`.

### 9.2 Response timeout (decided 2026-11-29) and phases

**Who owes the next frame.** At any time a transfer is in one of two
waits, never both:

| Phase | Owed by | Starts when | Timer |
|---|---|---|---|
| Request initiate, segment request, block-upload start/ACK, block-download end | peer | that request is admitted | response |
| Block download, segments `1..n-1` of a sub-block | local | the next segment is ready | admission |
| Block download, last segment of a sub-block (`c` bit or `seqno == blksize`) | peer (sub-block ACK) | that segment is admitted | response |
| Block upload, sub-block in progress | peer | the start/ACK was admitted; re-armed by each valid in-sequence segment (`D = rx_ts + timeout`) | response |
| Any request frame ready but not yet admitted | local | it became ready, whether or not arbitration let it be offered | admission |

A valid reply consumes the response timer of its phase.

- **Phases open at admission.** A phase owed by the peer opens with the
  **offer stamp** `a` of its request (§4), in the same clock domain as the
  RX stamps. A reply is eligible only if it is stamped `>= a`.
  Earlier-stamped replies on the channel's RX COB-ID are ignored and
  counted. This rejects an old same-mux reply that waited behind the RX
  budget, or arrived during a slow hook, while the new request was not yet
  offered. The sample-to-admission gap of the shell (§4) is the residual
  window; a matching old reply stamped inside it, or at or after `a`, is
  the wire limit below. Equal stamps count as eligible: on a coarse clock a
  genuine fast reply can share the offer tick.
- **Per-response deadline.** A phase owed by the peer has the inclusive
  deadline `D = a + timeout` (re-armed as in the table). This is
  python-canopen's per-response semantics. A bound on the whole transfer is
  the caller's wall-clock wait (below).
- The timeout is **receive-side** at the documented ingress boundary. A
  matching eligible reply stamped `<= D` succeeds, or advances the transfer,
  however late it is processed.
- If no eligible reply completed or advanced the phase, the transfer expires
  once the attested horizon reaches `D + 1`, including inside `on_rx` before
  a frame from beyond `D` is dispatched (§3.4 step 1).
- On expiry: drop unadmitted request frames, stage the client abort, and
  report `Timeout`.
- **Admission limit (producer-side, separate).** A request frame not
  admitted within `admit_timeout` (default: the response timeout) of
  becoming ready fails the transfer with `AdmissionTimeout`, checked
  against the service clock.
  - If no frame of the transfer was ever admitted, the peer never saw it:
    the channel returns to `Idle` with no abort and no reuse fence.
  - If an earlier frame was admitted (a refused next segment), the client
    abort is staged. The channel stays busy until the abort is admitted;
    the fence starts at its offer stamp. Client aborts sit in priority
    class 6 (§4) and are covered by its service bound, so they are
    admitted unless the bound's preconditions are violated or the
    transport refuses everything. That case is the host `TX_STALL` fault (§10.5); on embassy
    it is a bus-off or error-passive condition reported to the
    application. No per-abort timer exists.
- **Test inputs.** For turn-split tests, admissions are trace inputs with
  their offer stamps (`SendAttempt` at a given `now`), held fixed together
  with their order relative to RX. The same accept/refuse booleans at
  different times can validly produce different outcomes.
- **Reuse fence:** a new initiate on the channel is admitted only once
  `rx_horizon >` the abort's offer stamp (same clock domain as the RX
  stamps). The channel reports that fence as a
  receive deadline, so an idle-bus runner wakes and re-attests the horizon
  instead of stalling.
- **Wire limit, not a peer bug:** a same-mux reply that is still in flight
  below the ingress boundary (canwsd, TCP, USB-SLCAN, the peer's TX buffer)
  when the fence passes is indistinguishable from the reply to the new
  transfer. Expedited CiA 301 replies have no transaction ID. Callers that
  care either wait an extra documented "max transport latency" before reuse
  or alternate between objects.
- **The caller's wall-clock wait is separate.** A shell may bound how long a
  caller waits. Dropping the wait detaches the waiter; the channel owner
  keeps driving the transfer, which may still complete successfully. A caller
  that needs request frames to stop being admitted at a local deadline uses
  the owner's explicit cancel, or a TX-admission deadline (§10.3). Timing out
  the future alone cannot do that. After a write request may have reached
  the peer, its remote outcome is **unknown** until confirmed or reconciled;
  a client abort cannot undo it. That matters before retrying a
  non-idempotent command.

### 9.3 `Master`

```rust
pub struct Master<const CH: usize, const HB: usize> { /* channels, NMT master, HB monitors */ }
```

- Owns registered `SdoChannel`s keyed by `rx_cob_id` (unique), the NMT
  master command queue, and heartbeat consumer monitors (the same
  `HeartbeatMonitor` as `Node`, with the same lease and sticky-bit rules).
- PDO codecs (`pdo_client_from_eds!`) stay stateless and are used beside it.
- Same `on_rx`/`advance`/`poll_transmit`/`has_tx`/`next_deadline_us`
  surface as `Node`.
- `canopen-std` and `canopen-web` both drive a `Master`. A shared runner
  trait is extracted once both callers exist and show what it needs,
  especially how device hooks and master transfer results flow through it.
  It is not designed ahead of them.
- **Node-to-node SDO:** CiA 301 defines SDO *client* parameters in a node's
  own OD (0x1280–0x12FF). The natural home is therefore `Node` itself: an
  optional `const SDO_CLIENT: usize = 0` of `SdoChannel`s whose COB-IDs come
  from 0x1280+. They are covered by `CobIdPlan` and arbitrated by the same
  `poll_transmit` (open, §12.8). `Master` stays the OD-less composition for
  host tools, which should not carry an OD, an SDO server or PDO engines.
  Both use the same service types.
- **Dual-role gateways** (Node + Master on one bus) follow three rules,
  separate from any common trait:
  - **One transport owner.** One runner owns the transport and drives both.
  - **Budgeted TX arbitration.** Each turn gives each endpoint its own TX
    budget and alternates the first pick, so neither can starve the other.
    A shared runner trait alone cannot decide how competing ready frames
    progress.
  - **Explicit overlapping RX claims.** Both endpoints see every received
    frame. A COB-ID that both consume as protocol input (for example a
    remote heartbeat monitored by both) must be declared at construction.
    An undeclared overlap is a construction error, and some overlaps are
    always invalid, such as a master `SdoChannel` RX COB-ID equal to one of
    the node's SDO server RX COB-IDs.

## 10. Shells

### 10.1 `canopen-embassy`

- Targets the latest published `embassy-stm32` at implementation time
  (`0.6.0` as of 2026-11-25).
- **Direct `CanTx` ownership (pending G431 verification):** the 16-deep
  `TX_CHANNEL` is dropped. In FIFO mode, `poll_transmit`'s closure polls
  `write()` once with the runner's real waker (§4). Source inspection
  (`embassy-stm32` 0.6.0): the direct FIFO path registers the waker, tries the
  register write, and returns `Pending` before `put_tx_frame` when the FIFO
  is full. Still to verify on hardware (**gate before 2b**, §11): the wake
  when the mailbox is full, that dropping a pending write never admits the
  frame, and zero displacement. `Ready(Some(displaced))` is a transport
  contract failure (debug assert plus fault counter), never a normal
  outcome.
- **FIFO jitter:** priority ends at the hardware boundary. A SYNC or EMCY
  can wait behind up to 3 accepted lower-priority frames, about 0.4 ms at
  1 Mbit/s or 1.6 ms at 250 kbit/s of local serialization. That is not a
  worst-case bound. Queue/priority mode is not an alternative, because a
  displaced frame was already committed. A SYNC producer needing tighter
  jitter caps in-flight frames below the FIFO depth.
- **RX:** a bounded `RX_CHANNEL` of `(CanFrame, Instant)` with a documented
  overflow policy and drop counter (FIFO0 is 3 deep). Its stamping point is
  the named boundary (§3.5).
- `SharedNode` offers `with`, `update`, `wait_for_change(mask)` and the
  deferred-SDO `take`/`complete`/`release`. There are two wake signals,
  app→protocol (`service_requested`) and protocol→app (`NodeEvents`). Prefer
  `ThreadModeRawMutex` on single-executor firmware, and measure release stack
  use on G431 (`init_with` does not portably guarantee RVO).

### 10.2 `canopen-std` and `canopen-web`

- One runtime task owns the transport and the `Master` (and optionally a
  `Node`). This deletes `SharedCanBus`, `TxQueue`, `run_pump`, `R10`, `R11`
  and `K56` by construction.
- Typed async SDO handles map onto `SdoChannel` (§9.2 semantics). Waiters
  are failed with defined outcomes when the actor ends (§10.5).
- **Passive filtered tap:** bounded, with explicit close and optional TX
  echo (`K19`), for loggers, UIs and custom-PDO subscribers.
  - Items carry the frame's `rx_ts`, so a controller can judge the age of
    a feedback sample decoded with the stateless PDO codec.
  - An overrun inserts an explicit `Gap { dropped }` item instead of
    dropping silently. After a gap, cached feedback is unknown until a
    fresh sample arrives. A tap is never the only path by which an
    admission guard learns about a timeout, boot-up or departure from
    Operational; those come from the core's session values (§10.3).
  - On a terminal fault the tap closes with the fault as its reason.
- `canopen-web` drives the same `Master` from `spawn_local`, with a single
  owner for the Web Serial lock (`K43`).
- The supervision contract in `CLAUDE.md` applies: every critical task is
  retained and observed.

### 10.3 Admission, frame sequences, motion commands

- **"Accepted" is local admission, never delivery.** Each transport
  documents its boundary: socketcan (socket write, with the qdisc behind
  it), SLCAN (TTY/USB buffer), `WebSocketTransport` (worker enqueue, with
  TCP, canwsd and the remote bus behind it). Library queues behind the
  boundary stay shallow (`K42`; WS worker depth 1 or rendezvous).
- **SLCAN (and other byte pipes):** a frame is admitted when its whole
  encoding enters a bounded single-owner byte buffer that holds at least one
  frame. The writer drains the buffer and resumes a short write at the saved
  offset. `try_send` returns `Refused` only when the whole frame does not
  fit, so a partial write can never be reported as a refusal and retried
  from byte zero. Today's Unix TTY path (`write_all` then `flush` on a
  nonblocking TTY) has exactly that bug; it is tracked separately.
- **Ordered frame/PDO sequence submit** (for `frost-arm-can-bridge` and
  `frost-robotarm/gateway`) takes an **offer deadline**. This is a send
  deadline, so it is producer-side, unlike §9.2. No frame is offered with
  an offer stamp past the deadline; admission can trail the last offer by
  at most the shell's documented offer duration (§4). At the deadline, all
  unoffered frames are removed atomically and never sent later. Whether
  that is also a hard admission cutoff depends on the shell's scheduling
  (§4). The
  outcome reports `{ boundary, accepted, of }`. A later transport failure is
  reported separately (`TransportFailed { after_accepted }`), and delivery
  of the accepted prefix is then unknown. The deadline is checked at each
  offer against its offer stamp (§4), since one turn can straddle it.
- **Revocable motion authorization.** A deadline bounds a sequence's age,
  but a young sequence can outlive the state it was issued for: a heartbeat
  timeout, a remote reboot, the remote leaving Operational, or a local
  stop. (ros2_canopen could replay a cached target in a fresh PDO, which the
  drive saw as a new command.) So motion is explicitly **armed**, a
  sequence binds to an **authorization**, and the runner checks it at
  every offer:
  - **Arming** is per node and explicit: `arm(node)` / `revoke(node)` on
    the actor handle. `revoke` disarms and bumps the node's revocation
    generation **synchronously at the call site** (a shared atomic per
    node), not when the actor dequeues a message, so no submit queued
    behind it can capture the new generation; use it for local stops, faults, E-stop and controller
    deactivation. Nothing re-arms implicitly: not a renewed heartbeat, not
    a new Operational period, not a new connection.
  - The **authorization** is captured when `submit` is **called**, not when
    the actor dequeues it: a set of `(node, heartbeat_session,
    revocation generation)`, one entry per node the sequence addresses
    (one for a single axis, several for a multi-axis arm). A submit for a
    node that is not armed, or whose peer is not currently Operational,
    fails immediately with `NotAuthorized`.
  - **At every offer**, for every entry: the node is armed, its monitor
    shows the peer `Alive` **and in Operational** (last heartbeat state),
    and both captured values still match.
  - It runs after already-due lease transitions and after every processed
    RX and control event (`advance` and `poll_transmit` settle first, §4).
  - On mismatch, all unoffered frames are withdrawn atomically; the outcome
    is `Revoked { accepted, of }`. Old work is never re-armed.
  - **Guarantee boundary:** revocation takes effect when the runner has
    processed the triggering event. A boot-up or NMT Stop still queued
    behind the RX budget is not yet known; the device-side RPDO deadline or
    heartbeat consumer covers that window.
  - Frames already admitted keep the unknown-delivery contract.
- **Feedback validity is the caller's.** The core offers the inputs
  (`heartbeat_session`, tap timestamps and gap markers, §10.2); the
  controller invalidates cached feedback on a session change, a gap or a
  new actor (§10.5).
- **Safety and motion:** acceptance is never evidence of delivery. Use the
  own-frame echo (`CAN_RAW_RECV_OWN_MSGS`) where wire confirmation is
  needed, plus a device-side RPDO deadline or heartbeat consumer so the
  device fails safe on silence. The robotarm gateway inhibits all further
  sends on its fatal path (`StoppableTransport`).
- **Synchronous RPDOs give a common apply instant, not atomicity.** The next
  pulse from any producer commits every occupied slot, so a partial `2 of 6`
  is applied together with four old values. All-or-nothing multi-frame
  commands need either a device-side command generation, or a recovery
  procedure before pulses resume. One such procedure is NMT Pre-Operational,
  which discards pending synchronous RPDOs.

### 10.4 Reset (`Node::apply_reset`, `R13`, `K63`)

One path serves power-on, `request_reset()` and NMT reset.

```rust
pub enum ResetCause { PowerOn, Application, Communication }

pub struct ResetCtx<'a, OD> { /* &mut OD, comm write access, node ID */ }
impl<OD> ResetCtx<'_, OD> {
    pub fn cause(&self) -> ResetCause;
    pub fn node_id(&self) -> NodeId;                         // after any pending LSS change
    pub fn write_local(&mut self, index: u16, sub: u8, data: &[u8]) -> Result<(), LocalWriteError>;
    pub fn od_mut(&mut self) -> &mut OD;                    // application reset work
}

node.config_fault() -> Option<ResetError>   // persistent while the last reset failed
```

**When it runs.**
- `Node::new` leaves the node in `Initialising` with a power-on reset
  pending. Deployment configuration therefore lives in one place, the
  `on_reset` hook, for power-on and for every later reset.
- A pending reset is runnable work (`has_tx`), also on an idle bus at power
  on. The next `advance` or `on_rx` applies it (`on_rx` before dispatching
  its frame). `poll_transmit` offers nothing while a reset is pending, and
  boot-up is offered by a later call with its own fresh sample (§4).
- `request_reset(kind)` marks a reset pending. `advance` runs no producer
  timers while a reset is pending. No pre-reset frame is processed or sent
  after the request.
- An NMT reset applies during `on_rx` dispatch.

**Order.**
1. Abort all SDO channels, clear their slots and make handles stale.
   External transactions get `external_abort(Reset)`; a queued
   `Rejected` abort for the same transaction is dropped (§7.4).
2. Reset runtime state: PDO divisors, latches, pending frames and deadlines,
   `has_sent` (`K50`), SYNC consumer/producer/window, heartbeat monitors.
3. Restore the comm store from the initial configuration (§6.3) and apply a
   pending LSS node ID.
4. Call `NodeHooks::on_reset(cause, ctx)`. The application replays its
   deployment plan through `ctx.write_local`, and for `Application`/
   `PowerOn` resets its application state through `ctx.od_mut()`.
5. **Only if the hook returned `Ok`:** send boot-up (first committed frame,
   §4), then enter Pre-Operational, or Operational with `auto_start`.

The CiA description puts application reset work before the communication
reset. On the network this order is unobservable: nothing is processed or
sent between step 1 and the end of step 4, so doing both inside one hook is
equivalent.

**Failed replay.** If `on_reset` returns `Err`, or the final plan check
fails:
- The node stays `Initialising`. No boot-up, no heartbeat, no PDO, SDO,
  SYNC or EMCY service. `config_fault()` reports the error until the next
  successful reset, and `NodeEvents::CONFIG_FAULT` is raised.
- **LSS stays fully served,** requests and replies, so a commissioner can
  inspect and correct the node. LSS responses are the one exception to
  "boot-up first" (§4). NMT reset commands are processed (they are the
  recovery path); Start, Stop and Enter Pre-Operational are ignored until
  a reset succeeds.
- The failed reset is **not** runnable and the hook is not called again by
  itself. Only an explicit recovery request retries: an NMT Reset Node or
  Reset Communication, or `request_reset`.
- The comm store may hold a partial replay. That is harmless, since no
  service uses it, and the retry restores the defaults first.

**Deployment plan.** The replay is an ordered, prevalidated list of local
writes (`(index, sub, bytes)`), for example a `const` array generated from
the deployment's DCF, plus constructor-time inputs such as a provisioned
serial number. It is the device's intended power-on baseline. Live SDO
writes after boot-up are not part of it. Today's DCF parser skips PDO
indices, record subindex 0 and `$NODEID` expressions, so it cannot produce
a remap plan; Phase 2a.1 uses explicit plans, and DCF support follows with
the `canopen-eds` RFC.

**Validation.** `ctx.write_local` validates each write against the current
plan exactly like an SDO download (§7.2); a rejected write returns an
error to the hook. A hook that cannot complete its plan returns `Err`
(propagating with `?` is the normal pattern), which withholds boot-up. A
final plan check runs after the hook as a safety net.

**LSS node ID.** LSS validates a candidate node ID against the initial
configuration when the master configures it (CiA 305 configure node-ID,
error response on a collision with the defaults). That check is
**provisional**: the deployment replay can still collide at the new ID.
Example: a default relative TPDO becomes `0x190` at node ID 16, and the
plan sets SYNC to a fixed `0x190`. The replay then fails, the node stays
faulted with the new ID, and LSS can configure a corrected ID before the
next explicit reset.

**Error register.** `Communication` discards pending pre-reset EMCY so
boot-up leads and keeps the error register. `Application` and `PowerOn`
clear it.

While not booted, `on_rx` processes only NMT and LSS (`K63`).

### 10.5 Transport faults end the actor (host shells)

One host actor (`canopen-std`, `canopen-web`) is **one transport lifetime**.
On a transport fault it ends and returns `Err(TransportFault)`; it never
reconnects in-process and never exits the process itself. **The caller
decides** what follows:
- a systemd service returns the error from `main`, and systemd restarts it
  (for example a USB-CAN adapter);
- a ROS node or UI catches it, reports `Disconnected` (for example on a
  status topic), backs off, opens a new transport and starts a **fresh
  actor and `Master`** (for example CAN over TCP or canwsd). Nothing carries
  over, so no fencing between old and new connections exists. The outer
  loop invalidates cached feedback, and motion needs an explicit `arm` on
  the new actor (§10.3).

Detecting the loss is the shell's job: a process that stays alive without
communicating, as ros2_canopen did after a SocketCAN interface was
recreated under the same name, is the failure to avoid.

**Triggers** (each ends the actor):
- `SendAttempt::Failed`, or an RX error such as `ENODEV`/`ENETDOWN`, a
  serial EOF or a closed WebSocket.
- **SocketCAN interface identity,** independent of traffic: the kernel's
  raw CAN socket reports `ENODEV` when its interface is unregistered
  (`raw_notify` in `net/can/raw.c`; to be confirmed by the vcan test
  below), and the shell treats it as terminal. As a second, cheap check, about once per
  second the shell verifies that the interface name still resolves to the
  ifindex the socket was bound to and that the link is up. A recreated
  `can0` gets a new ifindex. A healthy idle interface passes.
- A declared RX source loss (§3.5).
- **TX stall:** send work is ready and nothing has been admitted for
  `TX_STALL` since the oldest ready frame became ready. The timer starts
  at readiness, and the shell schedules its own wake for it even while
  waiting on the transport waker, so a lower-level writer that never wakes
  is caught too.

RX silence alone is never a fault: an idle bus is normal.

**Teardown:**
- Stop offering.
- Fail every waiter with `TransportClosed` and a defined outcome:
  - SDO transfers: `NotSent` if no frame was admitted. For a write with an
    admitted frame, the remote outcome is unknown.
  - Sequences: the offered prefix `{ accepted, of }`.
- Close every tap with the fault as its reason.
- Return `Err(TransportFault)` (the supervision contract in `CLAUDE.md`
  still applies to whoever owns the actor).

**Embassy** has no such rule. The peripheral (bus-off, error passive) and
RX overflow are reported as fault counters and events. The application
decides between waiting for bus recovery, a local reset and a watchdog
reset.

## 11. Phases and invariants

> **Green-tree rule:** every phase keeps native, `no_std`, `embassy`,
> `wasm32`, `clippy`, all 4 STM32 builds and the python-canopen interop
> green. The cut that removes `Node::process` migrates every caller in the
> same series.

| Phase | Deliverables | Closes |
|---|---|---|
| **0 — CI and surgical fixes** | CI for `no_std` (with a `visible_string` default fixture for `K47`), `embassy`, `wasm32`, `clippy`, emdm and f767. Fix `K46`, `K47`, `K48`, `K50`, `K51`, `K53`, `K54`, `K59` (host), `K62`. | those plus `K61` (CI) |
| **1 — Deletions and local cleanup** | Delete `DIRTY_SET` (`A01`) and `CanDemux` (`A11`). `OdGuard` TPDO snapshot (`A03`). Unified `apply_reset` (`K63`). `K64`, `K65`. | `A01`, `A03`, `K63` (reset), `K64`, `K65` |
| **2a.1 — Stack-owned comm store** | `CommStorage` (§6.3) with generated and `FixedCommStorage` impls; the macro emits `COMM_DEFAULTS` instead of OD fields, and EDS export consumes the same macro-time model; composed view for SDO, local access **and PDOs** (§6.5); canonical mapping table + active count with per-PDO capacity; immutable mappings in flash; single identity; `write_local`/`read_local`; fallible reset via `on_reset` with explicit deployment plans and `config_fault()` (§10.4; until the 2b cut, `Node::process` takes the `NodeHooks` argument); remapping only on a disabled PDO (`K52`, §7.2). Mirror-back deleted. Must include the remapping trace, a `0x1001` TPDO trace, reset with a deployment plan (success and failed replay), and the G431 RAM numbers. 0x1003 ownership and per-channel `DL_BUF` sizes stay out of this slice. | `A06`, mirror-back |
| **2a.2 — SDO server inversion** | `SdoAccess` codec, `CobIdPlan`, commissioning rules, `NodeHooks`, `RpdoDisposition` (per field, §5.3), deferred SDO (§8), chunk-shaped `SdoAccess` with buffered downloads, streaming upload with version check, external objects (§7.4). | `A04`, `A05` (upload), `K02` (upload), `K09`, `K10`, `K33`, `K52`, `K55`, `R14` |
| **2a.3 — `SdoChannel` and `Master` core** | Pure `SdoChannel` (§9.1–9.2) with its phase table, offer-stamped phases and the admission bound, and a minimal `Master` with `heartbeat_session`; tests only, no shell yet. | — |
| **G431 spike (gate before 2b)** | A minimal embassy runner on the Nucleo-G431KB: single-poll `write()` with the runner waker, FIFO full, dropped pending write, wake on mailbox free, no displacement. Report the result before the 2b cut. | §12 item on `poll_transmit` |
| **2b — Sans-IO `Node`, shells, migration** | Two-clock `advance`/`on_rx` (§3), hook-free `poll_transmit` and the static priority order (§4), `next_deadline_us`, phase-locked SYNC/HB, `NodeEvents` and sticky bits. Remove `nb`/`embassy` from core. Land `canopen-embassy` and a host runner with `SdoChannel` wrappers. Migrate the 4 STM32 examples, `vcan_node`, `sensor_hub`, `hil-tests` and `sdo_client_codegen`. Internal sequence: (i) re-implement `Node::process` on the new API and land the property tests; (ii) the removal cut. | `R05`, `R10` (device), `DSIM-02`, `A02`, `A08`, `K35`, `K37`, `K49`, `K63` (RX) |
| **2c — Streaming client, SLCAN, UIs** | `SdoChannel` streaming buffers, `SlcanDecoder` (`\r`, `\n`, BEL). Migrate `canopen-egui` (delete `src/sdo.rs`, `K42`, `K66`) and `canopen-web` onto `Master` (`K43`, `R12`, `K58`). Serial EOF and nonblocking TX tests; WS TX-queue deadline tests. | `K42`, `K43`, `K58`, `K61` (web), `K66`, `R12` |
| **3 — `canopen-std` actor** | Actor around `Master`, sequence submit with arming and revocable authorization (§10.3), tap with timestamps and gap markers (`K19`), transport-lifetime rule with SocketCAN identity watchdog (§10.5). Migrate `canopen-linux` helpers (`K57`), `canopen-fwupdate` (`K60`), `canwsd` supervision (`K45`), `CanOpenEvent::decode` (`K67`). Extract the shared runner trait if both callers justify it. | `A11`, `R10` (host), `R11`, `K19`, `K45`, `K56`, `K57`, `K60`, `K67` |
| **Follow-up RFCs** | `canopen-eds` (`A10`, `R15`, `K05`); streaming downloads and per-chunk `Defer` for 0x1F50 (`K02` download); value model and stored parameters (`K06`, 0x1010/0x1011, `K38`, `K44`); table-driven PDO codegen (`A07`). | backlog |

**Migration boundary (2a.x on the old runner).** Until the 2b cut, 2a
slices run under `Node::process`. Each slice states which contracts its
tests exercise there. Deferred SDO, cancellation and reset gating are
tested on the old entry point with the old single clock; timer and wake
semantics (§3, §4) are tested only against the new API in 2b. A 2a test
must not bless timing behavior that the new runner changes. `SdoChannel`
(2a.3) is new code and is tested against the new contracts from the
start.

### 11.1 Invariants (property tests, Phase 2a/2b)

Traces are sequences of `(now, Rx(frame, ts) | Horizon(h) | AppWrite |
HookDisposition | SendAttempt | DeferComplete/Release | Reset)`. They must
include a refusing transport.

1. **NMT gating:** no PDO, SDO or EMCY frame is offered outside its
   permitted NMT state.
2. **Boot-up first:** after construction or any reset, boot-up is the first
   committed frame, except LSS responses while `Initialising` (§10.4).
3. **No dead replies:** a reply for a cancelled, aborted or reset deferred
   operation is never offered (§8 table). Stale `ClaimedSdo` handles are
   no-ops.
4. **SYNC window:** with `0x1007 > 0`, synchronous TPDOs are offered only
   with an offer stamp `< due_close`.
5. **Deadline soundness and progress** (no RX or app input, horizon = now):
   - With `next_deadline_us() == Some(d)`, `d > last_now`: advancing to any
     `t < d` changes nothing; advancing to `d` makes at least one scheduled
     transition (checked through a debug-only `pending_deadlines()`).
   - With `None`, no future timer-driven transition happens.
   - Blocked TX never yields `due <= last_now`.
6. **Turn-split independence:** for the same stamped RX inputs, the same
   horizon attestations and the same accept/refuse outcomes, any split into
   turns (any `RX_BUDGET`) yields the same receive-side edges, lease state
   and **SDO client outcomes**. TX interleaving may differ.
7. **No up-clamp:** `on_rx(f, ts)` with `rx_horizon <= ts < last_now` renews
   from `ts`.
8. **`on_rx` order:** a frame stamped after a lease's `due` yields
   `timed_out` before the renewal (§3.4).
9. **Reply slot:** releasing or completing a `Draining` claim never removes
   a pending busy abort for a later request.
10. **Static priority and service bound:** a ready frame is offered only if
    no higher-priority frame is ready (§4). A trace whose higher classes
    leave `R` accepted slots per `T` admits each of `C` ready class-6
    channels within `⌈C / R⌉ · T`.
11. **Determinism:** identical traces give bit-identical outputs and state.
12. **Settled on return:** after any public `&mut` entry point returns, no
    producer timer with `due <= last_now` is pending (§3.4). Timers
    suspended while a reset is pending or a replay failed are exempt.
13. **Admission-bounded phases:** an SDO client reply stamped before its
    phase's request admission never completes or advances the transfer.
14. **No revival across Stop:** after an NMT Stop is dispatched, no SDO
    reply saved or in progress before it is offered, whatever follows in
    the same batch.
15. **Reset before service:** after `request_reset` or an NMT reset, no
    PDO, SDO, SYNC, EMCY or heartbeat frame is processed or offered until
    `on_reset` has returned `Ok` and boot-up is committed. After an `Err`,
    none is processed or offered until a later explicit reset succeeds;
    LSS remains served.
16. **Hook-free offers:** `poll_transmit` calls no hook; no offer stamp
    precedes a hook that ran since the previous `advance`.
17. **Revocation:** after a processed event that changes a sequence's
    authorization, or while a node is disarmed or its peer is not
    Operational, no further frame of that sequence is offered.
18. **Local SYNC order:** after a local SYNC is committed, its RPDO apply
    and TPDO sample run before the turn releases the node and before any
    later `on_rx` dispatch.
19. **One external abort:** every accepted external `Begin` ends in exactly
    one committed `End` or one `external_abort`, across every combination
    of rejection, cancellation and reset.
20. **No idle wake:** after `advance(now, …)`, `has_tx()` implies that
    `poll_transmit(now, …)` makes an offer; with no RX, no app input and a
    refusing or idle transport, a runner following §3.6 performs no turn
    before `next_deadline_us()` or a transport/source notification.

### 11.2 Named trace tests

- Frame #17 heartbeat across a turn split, plus the up-clamp regression.
- A lease boundary: a frame stamped exactly at `last_seen + timeout` renews;
  silence fires at `+1`; no 1 µs spin.
- A late software-ingress stamp gives `timed_out → recovered` (documents the
  boundary).
- Two RX sources, one idle, horizon attested by the empty-sample rule; and
  FIFO A exposing 101 while FIFO B still holds 99.
- External SYNC stamped 100, window 10 µs, serviced at 120: RPDOs commit,
  no synchronous TPDO.
- SDO client: replies stamped `< D`, `= D` and `> D` across different RX
  budgets; silence with idle-horizon progress; caller wait expiring before
  a timely buffered reply is processed (detached waiter times out,
  protocol records success); reuse fence and the in-flight wire limit.
- Deferred SDO: abort while Unclaimed; abort while Claimed, then release;
  completion refused by TX, then identical retry; Claimed → other initiate
  → busy abort pending → release → busy abort still sent; late completion
  after reset.
- Dynamic remap: disable the PDO, write `sub0 = 0`, edit and read inactive
  entries, restore the count, re-enable; then reset and verify the initial
  configuration returns.
- Sync RPDO partial `2 of 6`, then a later pulse applies the partial values.
- Versioned upload: a mutation between segments (and between a block
  sub-block and its partial-ACK rewind) aborts with `0x0800_0020`; no
  mixed bytes reach the wire. A `const` object never aborts.
- Heartbeat and a pending client abort under sustained synchronous and
  event TPDO traffic with a refusing transport: both admitted within one
  SYNC period (static order).
- Offer stamps: `advance` sampled at 100, a hook consumes time, an old
  same-mux reply stamped 115, the new initiate offered with a sample of
  120: the reply is ignored. A SYNC window ending at 110, two offers
  sampled at 109 and 112: the second offer is not a synchronous TPDO. A
  pending reset at power-on with no RX: `poll_transmit` returns `Idle`,
  `advance` applies the reset, boot-up is offered with a later sample.
- Local SYNC on the last TX slot, value 10 mapped in a synchronous TPDO,
  then the application writes 20 after the turn: the TPDO for that pulse
  carries 10. A following turn starting with an RPDO and an external SYNC:
  the new RPDO waits for the next pulse.
- No busy-waiting: an idle node with a heartbeat period of 1 s performs one
  turn per heartbeat; a full transport makes the runner sleep until the
  transport wake; a TPDO held by inhibit makes `has_tx()` false and
  `next_deadline_us()` the inhibit end; a failed reset makes `has_tx()`
  false; a lagging source with a past receive due waits for its
  notification, not a past timer; a serial EOF ends the actor.
- Sleep decision: `poll_transmit` returns `Idle` at 99, the final
  `advance` at 101 makes a heartbeat due at 100 ready: the runner starts
  another turn instead of sleeping.
- Service bound: three SDO channels ready, higher classes leave one slot
  per period: each is admitted within three periods. EMCY refilled after
  every admission with `0x1015 = 0`: the SDO class starves and the pending
  time counter shows it (documents the precondition).
- `Master`: a firmware block download and a motion sequence in parallel:
  sequence frames meet their offer deadline.
- Reset while a `Rejected` external abort is queued: one `external_abort`
  (`Reset`).
- `node.write_local` between `Node::new` and the first `advance`: erased by
  the power-on reset (documents §6.2); the same write in `on_reset`
  survives.
- Offer deadline 110: an offer sampled at 109 is made; none at 111. The
  shell's documented offer duration bounds the admission.
- Block download: the first segment is admitted at 100, the last segment of
  the sub-block stays blocked until 150: no response timeout before
  `150 + timeout`; the admission timer covers 100..150.
- Client abort refused while every other frame is refused too (RX
  healthy): the host trips `TX_STALL` and ends the actor; the channel is
  never reopened.
- Stop clearing an `Idle` slot: Claimed → other initiate (busy abort) →
  release → TX refused → Stop → Start → TX ready: no busy abort is sent.
- Remap on an enabled PDO in Pre-Operational: `sub0 = 0` and entry writes
  abort with `0x0800_0022`, through SDO and `write_local`. Disabling
  discards a buffered synchronous RPDO under the old mapping.
- Gimbal migration: the shared controlword/mode/target RPDO with an
  unsupported mode value is written field by field without
  `validate_write`; the drive's own command capture rejects the command
  after `on_rx`.
- Failed replay: LSS sets node ID 16 (provisionally valid), the plan sets
  SYNC to `0x190`, the replay fails: no boot-up, `config_fault()` set, LSS
  served. LSS sets 17, NMT Reset Communication: boot-up.
- External write: deferred `End` finished with `complete_sdo(Err)`, and
  separately with `release`: exactly one `external_abort(Rejected)`,
  delivered before the next initiate; after a client abort first, none.
- External write: Begin rejected (no abort follows); Begin, End deferred,
  then a superseding initiate (one `external_abort(Superseded)`; the
  worker sees `is_cancelled`), then a reset (still one abort; stale
  completion). A committed End followed by a refused reply and Stop: the
  commit stands.
- Block upload of `0x1001` with `set_error` between segments: every frame
  serves the value read at initiate.
- Motion sequence: frame 1 admitted, frame 2 refused, heartbeat timeout and
  recovery in one turn, TX capacity returns before the deadline: frame 2
  is withdrawn, outcome `Revoked { accepted: 1, of: 2 }`. A submit after
  `revoke` and before `arm` fails with `NotAuthorized`; so does a submit
  while the peer's heartbeat shows Pre-Operational. A submit queued in the
  actor across a `revoke` is withdrawn, not given the new generation. A
  two-axis sequence is withdrawn when either axis's session changes.
- Terminal fault: interface removed while an SDO write awaits its reply and
  a sequence is partly admitted: the write reports an unknown remote
  outcome, the sequence its offered prefix, the tap closes with the fault,
  the actor returns `Err(TransportFault)`. A permanently stuck writer trips
  `TX_STALL`.
- SocketCAN on vcan with a passive tap and **zero TX**: `ip link del` then
  `ip link add` under the same name ends the actor (via `ENODEV` or the
  ifindex watchdog); an idle healthy interface stays open. Needs root; part
  of the 2c/3 test plan.
- Cancel during a stalled SDO with a full request queue: cancellation is
  serviced within one turn.
- `0x1001` in a static and in a dynamic TPDO mapping: `set_error` latches
  and the frame carries the new register; mapping `0x1001` into an RPDO is
  refused.
- SDO client: old abort committed at 100, fence clears at 101, the new
  initiate is refused until 120, an old same-mux reply stamped 115 is
  dispatched at 121: ignored. A request never admitted within
  `admit_timeout`: `AdmissionTimeout`, no abort. A segmented download whose
  next segment stays refused: abort staged after admission of the earlier
  frames.
- Deferred SDO: NMT Stop and Start in one RX batch with a reply in
  `ResponseReady`: nothing is sent. Claimed, then Stop: `Draining`,
  completion dropped. Request A superseded by B before the claim: the claim
  carries B. A deferred upload completed with an object larger than 4 B:
  initiate reply admitted, then `Active` and segments follow.
- Runner: `TX_BUDGET = 1` with two ready frames and an accepting transport:
  the second is sent in the next turn without an external wake.
- External SYNC dispatched after its window `due` with `last_now` beyond
  it: the window is closed when `on_rx` returns (settling).
- Reset with a deployment DCF applied in `on_reset`: the DCF heartbeat
  survives a reset; a runtime SDO edit made after boot does not. LSS
  candidate node ID that would make a relative PDO collide: rejected, node
  ID unchanged.
- SLCAN: a short write followed by `EAGAIN` resumes at the saved offset; the
  serial line never carries a corrupted frame.

## 12. Open items

1. **`CommStorage` details:** how `object_dictionary_from_eds!` maps EDS
   PDO and SYNC sections into the macro-time model; whether the scalar
   SYNC/EMCY/heartbeat parameters move behind the trait for devices that
   omit them; whether `FixedCommStorage`'s uniform `MAP` is enough for
   hand-written ODs.
2. **Ownership of `0x1003` (error history):** `EmcyProducer`, or stay in the
   OD? Outside the first storage slice either way.
3. **Reset behavior change:** only the deployment plan survives a reset.
   The interop reset tests check only boot-up and NMT, and the robotarm
   gateway already treats reset as invalidating configuration. The rest of
   the downstream inventory is unchecked.
4. **Embassy `poll_transmit` (§10.1):** source evidence is positive; the
   G431 spike (§11) is the gate.
5. **Sequence submit location:** in the `canopen-std` actor (proposed for
   the first migration), or in `Master` so `canopen-web` and embedded
   masters share deadline and authorization semantics.
6. **Dual-role gateways (§9.3):** whether alternating first pick with
   per-endpoint budgets is enough.
7. **`DL_BUF`:** one size for all server channels, or per-channel sizes.
8. **SDO client channels in `Node` (0x1280+):** in scope for 2b, or later?
9. **Version granularity:** whether the OD-wide upload generation causes
   enough false aborts to make per-object counters the default. Measure on
   emdm and f767 once 2a.2 lands.
10. **`external_read` deferral:** whether it may return `Defer`. Not in the
    first cut.
11. **Whole-transfer receive bound:** whether `SdoChannel` should offer one
    besides the per-response deadline, or leave it to the caller's wait.
12. **Clock domains:** offer stamps and RX stamps must share a monotonic
    clock domain (§4, §9.2). `canopen-linux` stamps at `recv()`
    (proposed); a hardware-timestamp option would need its own domain
    mapping. Each shell documents its offer duration.
13. **Atomic RPDOs:** revisit when a device needs a generic all-or-nothing
    commit (§5.3).

**Frozen 2026-11-29.** The items above stay open; each is decided in the
slice that first needs it.

**Post-freeze findings (robotarm check, 2026-11-29).** Two conflict with §10.3 and §3.7
as written and **must be resolved before Phase 3** (the `canopen-std`
actor) and the SocketCAN shell work in 2c/3. Proposed resolutions, not yet
decided:

14. **An unconditional control send class (§4, §10.3).** On a brakeless
    arm, stopping must always work, yet §10.3 specifies only authorized
    motion sequences, and raw frames sit in `Master` class 4, below single
    SDO frames. Proposed: one **control** send class for frames that must
    never be blocked: Quick Stop, Halt, disable, a master boot-up, and the
    master heartbeat. It is never checked against arming, the peer's NMT
    state or a heartbeat session, `revoke` never withdraws it, submitting
    it re-arms nothing, and it ranks just below NMT commands in `Master`'s
    order, above single SDO frames and motion. (`revoke` already withdraws
    queued motion frames before the next offer, so a stop never waits
    behind them.)
15. **No autonomous master heartbeat.** The arm couples its 0x701
    heartbeat to its control loop on purpose, so a stalled loop lets the
    drives' consumers time out. A heartbeat timer inside the actor would
    keep drives alive through such a stall. Proposed: `Master` has **no**
    heartbeat producer; the application sends its heartbeat (and an
    optional boot-up on a fresh actor) through the control class of
    item 14.
16. **SocketCAN `ENOBUFS` (§3.7 rule 2), for 2b/3.** `EPOLLOUT` tracks the
    socket send buffer, not the interface queue, so `ENOBUFS` can occur
    while the socket reports writable: waiting for writability spins, and
    treating `ENOBUFS` as `Failed` would kill the actor on plain
    congestion. Proposed: `ENOBUFS` is `Refused`; the wake is the next
    **own-frame echo** (`CAN_RAW_RECV_OWN_MSGS`) or a short bounded backoff
    timer (≈1 ms, a future timer), whichever is first. The timer matters
    when another process on the interface caused the congestion and no
    own echo arrives. `TX_STALL` still applies. The SocketCAN runner first
    lands in 2b (`vcan_node`, `hil-tests`).
17. **Extended (29-bit) frames.** Today `CanFrame` is 11-bit only, and
    every transport silently drops extended, remote and error frames
    (WebSocket counts them as `undecodable`). The protocol side stays
    11-bit: 29-bit COB-IDs (bit 29 in 0x1005, PDO COB-IDs) are rejected, as
    today. Open: whether `CanFrame` carries an extended ID so that shared
    buses with non-CANopen devices work through the raw send path and the
    tap, with `Node`/`Master` dispatch ignoring extended frames. Decide
    before 2b, because `CanFrame` is in every core signature. Shape the
    frame type so CAN FD payloads (up to 64 bytes) and the FD/BRS/ESI flags
    can be added later without a second cut: the robotarm bus is
    bandwidth-limited, and FD becomes relevant with new or self-built
    drivers. Sketch: [`canopen-fd-sketch.md`](canopen-fd-sketch.md).

Arm-side decisions the spec leaves to the application: what a tap `Gap`
means for the arm (halt or keep holding), and whether the gateway exits or
reconnects on transport loss (§10.5; its README and code disagree today).