# Known Issues

This is the canonical index of open defects and debt in `canopen_rs`.
It describes the current state only. It was last verified against the working
tree on **2026-11-05**, after the fix pass recorded in
[review-2026-11-05-fixes](review-2026-11-05-fixes.md). Section 1.1 comes
from four review passes on 2026-11-04 (K01–K31; fixed numbers are not
reused); everything else was spot-checked then.
The 2026-09-07/08 fix sessions (`review-2026-09-0*.md`) were reviewed and
committed on 2026-11-05.
Section 1.3 carries open findings from the 2026-11-15 review. Section 1.4
covers the 2026-11-20 follow-up, with fixes and design analysis recorded in
[the 2026-11-20 review](review-2026-11-20.md). Section 1.5 records findings
from the 2026-11-24 static review ([review-2026-11-24](review-2026-11-24.md)).

Fix records and history live in the dated review files and in git
(`git log -p -- _Tasks/known-issues.md`):
- [review-2026-09-07](review-2026-09-07.md)
- [review-2026-09-08](review-2026-09-08.md)
- [review-iterations-2026-09-08](review-iterations-2026-09-08.md)
- the drive-simulator findings ([09-07](drive-simulator-findings-2026-09-07.md), [09-08](drive-simulator-findings-2026-09-08.md))

The pre-2026-11 version of this file, including its "Fixed" sections, is in
`git show f3da028:_Tasks/known-issues.md`.

Feature and conformance omissions are tracked in
[`conformance-matrix.md`](conformance-matrix.md). Stateful protocol designs are
expanded in [`protocol-reliability-followups.md`](protocol-reliability-followups.md)
and [`sync-feature-audit.md`](sync-feature-audit.md).
[Architecture notes](architecture-review-2026-09-07.md) and the
[sans-IO core RFC](sans-io-core-spec.md) are proposals under discussion, not
yet implemented.

Downstream users (TurnGrip, RES gateway) pin older revisions. Infer their
behavior from their pin, not from this file.

Severity: **high** means protocol work or user data can be lost silently, or the
feature does not work at all. **medium** means a spec deviation or a reliability
gap with a workaround. **low** means a footgun or cosmetic issue.

---

## 1. Open defects

The 2026-11-05 fix pass closed K03, K04, K07, K08, K13, K17, K18, K20, K21,
K23, K24, K25, K27, K28 and K31, most of K12, K14, K15, K16, K22, K26 and
K29, the K01 0x1001 mirror, and the R05 boot-up case. What is left below either
needs a design decision or is a small remainder. Fix records:
[review-2026-11-05-fixes](review-2026-11-05-fixes.md).

Suggested order (proposal, not a decision):
1. Needs a design first: K02 (streaming OD access), K06 (default/stored value
   model), K05 (DCF semantics), K09 (PDO valid-bit write policy, ties into
   A04), R14/application models, R10/R11 (pump and bus lifecycle).
2. Decide, then small: K19 (bus self-publish), K10 duplicate RPDO COB-IDs.

### 1.1 Found in the 2026-11-04 review passes

**K01 — medium — EMCY objects beyond 0x1001 are not maintained.**
0x1001 now mirrors the EMCY error register: when the OD declares it as a
`u8` VAR, `set_error`/`clear_error`/`clear_all_errors` write it and notify a
change (so a TPDO mapping it fires). Still missing: 0x1003 (pre-defined error
field) is not maintained by the stack, and 0x1014/0x1015 (EMCY COB-ID and
inhibit time) are not supported.

**K02 — high — 0x1021 Store EDS cannot be served for realistic devices.**
- The SDO server transfers through a fixed `[u8; 889]` buffer, and the generated
  0x1021 read returns `ValueTooLong` above that (abort 0x0504_0005).
  `interop-tests/vcan_node.eds` deflates to about 2 kB, so the flagship
  example cannot serve its own EDS.
- `SdoDriver` uses `SdoClient::<256>` (`SdoDriver::MAX_TRANSFER`), so the host
  side cannot read more than 256 B regardless of the server.
- The same ceilings apply to every large `domain<N>`/`octet_string<N>`. The
  CLAUDE.md example `domain<1024>` is not fully transferable.

A streaming (chunked) OD read/write interface is needed rather than a bigger
buffer.

**K05 — high — `Dcf::apply_remote` fails on any real EDS/DCF and skips the important parts.**
- `Dcf::parse` collects every entry with a `ParameterValue` **or**
  `DefaultValue`, including read-only and const objects (0x1000, 0x1018, …).
  Access type is not checked. `apply_remote` stops at the first ReadOnly abort.
  `apply` (local) silently skips such entries. The two methods have
  opposite failure policies (skip vs. stop).
- PDO communication and mapping objects are skipped entirely.
- Every `$NODEID` value is skipped, although the DCF node ID is parsed.
- EDS default values are applied as if they were configured values.

**K06 — medium — Reset semantics deviate from CiA 301.**
- Reset Communication re-reads the *current* OD (`sync_pdo_from_od`,
  `sync_heartbeat_from_od`), so SDO-modified communication parameters survive
  the reset. The spec restores power-on or stored values.
- Reset Application is identical to Reset Communication apart from the event
  type: no application OD values are reset. In `request_reset` the two match
  arms are identical.
- The reset sequence is copied in three places (`request_reset` and the two
  NMT arms in `dispatch_frame`).
- 0x1010/0x1011 (store/restore) and a default/stored/current value model do
  not exist. A proper fix needs that design first.

**K09 — medium — PDO config write policy does not follow the valid bit.**
The SDO server rejects all 0x1400–0x1BFF writes while Operational
(`server.rs`, `is_pdo_config_index`). CiA 301 instead allows changes to a
disabled PDO (bit 31 set) in any state, and rejects changing the COB-ID of an
*enabled* PDO (abort 0x0609_0030) even in Pre-Operational. The current rule is
both too strict and too loose.

**K10 — low — Smaller defects.**
- **`ParsedCobId::pdo_num`** is 0-based, while `PdoNumber` is 1-based. Only
  the monitoring classifier and the egui monitor use it.
- **`sync_pdo_from_od`:**
  - It is a `pub fn` that can be called mid-operation.
  - It ignores comm-param bit 30 and silently skips mapping entries it cannot
    read. (Reserved transmission types can no longer reach the OD: the DSL,
    EDS import and generated SDO writes reject 241–253.)
- **RPDO COB-IDs:** two enabled RPDOs on the same COB-ID are not rejected; the
  first match wins. Whether to forbid it (CiA 301 does not explicitly) belongs
  to the A04 COB-ID plan.

**K12 — low — Sparse records iterate holes.**
Records now have a generated sub0 (highest declared subindex). For sparse
records `sub_count` returns that highest subindex, and loops such as the
0x1016 duplicate check iterate `1..=count` over holes.

**K14 — low — Incomplete EDS client methods for strings, domains, and arrays.**
`sdo_client_from_eds!` generates typed methods for every numeric type and
bool, and raw slice upload/download methods for scalar/record
`visible_string`/`octet_string`/`domain` objects (still bounded by K02 on the
driver side). Variable-length *array* elements generate no methods at all, and
generated array accessors `assert!` (panic) on out-of-range subindices instead
of returning `Err`.

**K15 — low — EDS import remainder.**
- Entries with an unsupported `DataType` or no `ParameterName` are still
  skipped without a diagnostic (deliberately for now: vendor EDS files use
  types this stack cannot represent; a warning mechanism is missing).
- `$NODEID` defaults outside the PDO records (e.g. 0x1014, 0x1200) become 0.
- EDS arrays still use generated records to represent per-element nonzero
  defaults and individually named PDO fields. The generated Rust API depends
  on that representation, including the length heuristic for short arrays.
- `sanitize_name` collisions are possible, and `capacity` overrides are
  per index, not per subindex.

**K16 — low — Router remainder.**
`SdoPort::drain_overflow()` now takes the retained frames and
`overflow_dropped()` counts losses. `SdoPort` still only knows the default SDO
channel (`0x580 + id`), and the deprecated `HeartbeatPort` overflow is
uncounted.

**K19 — low — Shared bus does not see its own transmissions.**
`run_pump` publishes received frames only. Frames sent through the
`TxQueue` are not published locally, so a monitor or logger subscribed to
the same `SharedCanBus` does not see the master's own NMT/SDO/SYNC traffic.
SocketCAN loops these back to other sockets, so the bus behaves differently
from a second socket on the same interface. This should be a documented
choice or an option.

**K22 — low — Exported EDS remainder.**
The implicit default SDO server has no 0x1200 OD record, so tools cannot
discover it from the EDS (allowed by CiA 301). `[DeviceInfo]` claims every
standard bit rate, since the stack does not know the driver's.

**K26 — low — `sdo_helpers` discard foreign traffic and busy-poll.**
`sdo_upload`/`sdo_download` wrap the transport in a fresh `SdoPort` per call
and drop its overflow, so every non-SDO frame received during the transfer
is lost to the caller. `block_on_with_timeout` polls in a 100 µs sleep loop
(a no-op waker).

**K29 — low — Macro errors without spans.**
Conflicting declarations are now rejected (duplicate indices, user entries on
generated indices, record `[0]`/duplicate subindices, RPDO mapping of
`ro`/`const` and TPDO mapping of `wo` objects, RTR transmission types). Many
other macro errors are still `panic!`s without a span rather than
`syn::Error`s pointing at the offending token.

### 1.2 Carried over from earlier reviews (spot-checked 2026-11-04, all still open)

**R05 — high — Transmit acceptance and displacement.**
- LSS replies still consume state before the transport accepts the frame.
  Boot-up, SDO, heartbeat, EMCY, async TPDO and SYNC paths are two-phase
  (boot-up retries on `WouldBlock` since 2026-11-05).
- `Ok(Some(displaced))` is discarded by `Node`, `NbCanAsync` and `run_pump`.

See [protocol-reliability-followups §1](protocol-reliability-followups.md#1-protocol-state-is-consumed-before-transmit-acceptance).

**R10 — high — `process()`/pump work is unbounded.**
- `Node::process` drains RX until idle before timers, and stamps every drained
  frame with one timestamp.
- `run_pump` drains RX, then all TX. While retrying one stuck TX it services
  neither RX nor stop, for up to 500 ms (`TX_STUCK_TIMEOUT`).

**DSIM-02 — medium — Late RX can conceal an elapsed heartbeat timeout.**
RX is drained before heartbeat expiry checks, so a queued heartbeat overwrites
`last_seen_us` of an already expired lease. Details:
[drive-simulator-findings-2026-09-08](drive-simulator-findings-2026-09-08.md).

**R11 — high — Shared-bus teardown and SDO channel ownership.**
- `TxQueue`/`Subscription` have no closed state. `TxQueue::send` blocks forever
  once the pump has exited, and `SubscriptionPort::Error` is `Infallible`.
- `publish` runs subscriber filters under the subscriber-list mutex. Wakeups
  were moved out, but a panicking filter still poisons the lock.
- Fanout is not SDO channel arbitration. Two clients on one server channel
  receive each other's segments.

**R12 — medium — Browser transport delivery.**
`canopen-web` `send` returns `()` and swallows missing-socket and JS errors.
The RX `VecDeque` is unbounded, and there is no TX buffered-amount guard.

**R13 — medium — Integrated LSS is not a complete commissioning path.**
`Node` neither drains nor exposes `LssSlave` events. Configure Node ID changes
only the LSS object's ID. Store Configuration is acknowledged without
persistence. FastScan (0x51) is not implemented.

**R14 — high for commands — OD notifications are not an ordered command stream.**
`next_change()` reads values at drain time: writes 1, 2, 3 can be seen as
3, 3, 3, and overflow drops events. RPDO writes bypass `validate_write`.
The replacement design is in [application-models](application-models.md).

**R15 — medium — Configuration validation is fragmented.**
Manual config, generated config, EDS import, DCF and SDO writes do not share
one validator. Public engine mutation (`sync_pdo_from_od`, `config_mut`) can
bypass the runtime guards. This overlaps K05, K09, K10 and the
runtime-reconfiguration item below.

**Runtime reconfiguration keeps stale phase and pending state.**
Live PDO/SYNC changes do not reset counters, pending frames, latches, deadlines
or inhibit timestamps. See
[protocol-reliability-followups §4](protocol-reliability-followups.md#4-runtime-reconfiguration-needs-transition-semantics).

**An invalid TPDO configuration is retried forever.**
If `build_pdo_frame()` fails permanently, the event latch and timer stay armed
and construction is retried on every poll. There is no disable or diagnostic
policy.

**Block download does not recover a sequence gap.**
The download aborts with 0x0504_0003 instead of ACKing the last contiguous
seqno. Upload does recover. See
[protocol-reliability-followups §5](protocol-reliability-followups.md#5-block-download-aborts-where-the-spec-asks-for-retransmission).

**SYNC gaps (postponed).**
Missing: TPDO start value, type-0 event timer, missing-SYNC monitoring and
extended-frame SYNC. Details:
[sync-feature-audit](sync-feature-audit.md).

**SDO server busy-channel semantics are unspecified.**
- An initiate replaces an active transfer on the same channel.
- Block-download data aliases command bytes.
- Eight protocol/state abort paths still answer with `0x0000:00`, which cancels
  unrelated client transfers.
- There are no multi-client collision tests.

**SDO client timeouts.**
- Raw `SdoClient` has no timeout.
- `SdoDriver::*_timed` has a wake source only with the `embassy` feature;
  other executors must re-poll.
- `canopen_linux::sdo_helpers::block_on_with_timeout` is a whole-transfer
  deadline, not a progress (silence) timeout. TurnGrip/EE GW-08 depends on this.

**Firmware updater post-erase status.**
After erase, the updater sends one long-lived status read (30 s/120 s). A
single lost response fails the update. Retrying is deliberately avoided
because late responses could be mistaken for new ones; this needs SDO
transfer correlation first. See
[protocol-reliability-followups §6](protocol-reliability-followups.md#6-the-updaters-post-erase-status-read-has-no-retry).

### 1.3 Open findings from the 2026-11-15 review

A partial pass at `9b6f6ee`: core protocol modules, `sdo/driver.rs`, `bus.rs`,
the derive read/write codegen, `canopen-linux`, `canopen-fwupdate` and the
`emdm-fwupdate` example. Not read: `dcf.rs`, `can_router.rs`, `events.rs`,
`slcan`, the EDS parser/export, client codegen, `canopen-web`, `canwsd` and
the f767/stm32 examples. K32–K35 were reproduced with a throwaway test;
K36–K41 were found by reading only.

**K33 — medium — Segmented and block download initiate do not check the object.**
`handle_initiate_download` (non-expedited branch) and `handle_block_download`
(initiate) answer positively for a missing object, a read-only object and a
declared size that cannot fit a fixed-size object. Existence, access and size
are only checked at commit, after the whole transfer. CiA 301 expects the
abort at initiate. A metadata-based preflight needs to account for hand-written
ODs whose `lookup` can omit entries still served by `read`/`write`.

**K35 — medium — Periodic timers drift with the `process()` tick.**
`HeartbeatProducer::confirm_sent`, `SyncProducer::confirm_sent` and the TPDO
event timer (`TpdoEngine::poll_with`) set `last = now` instead of advancing by
the interval, so each period is stretched to the next tick. At 100 ms nominal
with a 7 ms tick: 96 heartbeats and 95 TPDOs in 10 s instead of 100. Matters
most for a SYNC producer.

**K37 — medium — Transport errors are not surfaced by `Node`.**
`Node::process` breaks out of the RX drain on `Err(Other)` and discards
transmit errors. The application has no bus-off or error indication.
(`run_pump` does return the error.)

**K38 — medium — `emdm-fwupdate` has no trial boot.**
The power-fail path is sound (invalidate before erase, CRC read back from
flash, append-only metadata). But an image that passes the CRC and then fails
before its CAN stack is up can only be recovered over SWD: there is no
confirm step, watchdog rollback or boot-delay window in the bootloader.

**K41 — low — Smaller defects.**
- `SdoClient::start_upload`/`start_download` during an active transfer
  replaces it without producing an abort for the server.
- `NmtCommand::to_frame` does not range-check the target node (> 127).

Test gaps include property coverage across SDO transfer lengths and
multi-client state transitions.

### 1.4 Open findings from the 2026-11-20 review

**K42 — high for commands — The native monitor can transmit an expired SDO write.**
The SDO engine starts its timeout when it enqueues the request. The native
worker owns a separate FIFO and retains frames on `WouldBlock`. A request can
time out in the engine while its write remains queued in the worker. This needs
one transaction owner spanning enqueue, acceptance and cancellation.

**K43 — medium — Browser Web Serial has no coordinated open/close lifecycle.**
`disconnect_inner` does not cancel the pending read and starts writer close
and port close independently, and `read_loop` never calls
`reader.release_lock()` (so `port.close()` rejects with a locked readable
stream). A dropped transport can also finish an in-flight connect after
disconnect. Reconnect needs a single owner for the reader lock, writer lock,
port close and cancellation of pending open.

**K44 — medium — F767's append-only metadata sector eventually fills.**
The shared metadata log returns `AppendMetaError::Full` without reclamation.
The next update requiring an append then fails. Reclamation must preserve the
last valid records across interrupted erases and writes for both image slots.

**K45 — medium — canwsd reader task completion is only indirectly observed.**
The Linux bridge and attach path rely on the reader publishing a closed
buffer, which only happens on the normal socket-error exit. The session
holds the join handle for abort and does not observe panic. Connection
lifecycle should supervise the reader and the socket as one unit.

### 1.5 Open findings from the 2026-11-24 review

Static code review across all workspace crates, excluded STM32 workspaces,
tools, and interop/HIL suites (no tests or `clippy` executed in this pass).
Full notes in [review-2026-11-24](review-2026-11-24.md).

**K49 — high — `PendingSdoTx` silently drops fresh incoming SDO requests when a timeout abort or backed-up response is staged.**
In `Node::process`, `sdo_tx.begin_poll(...)` stages timeout aborts into
`sdo_tx.frame` before the RX loop, while `sdo_tx.service(...)` only runs after
RX. Any incoming SDO request (such as a client retrying after timeout) hits
`if pending.frame.is_some() { return; }` and is silently discarded.

**K52 — Dynamic PDO mapping still needs the composed configuration path.**
SDO enforces the disabled-bit check, and activation checks fixed widths,
access, and aggregate length. Phase 2a still needs to apply the same rules
to `write_local` and reset replay, and clear per-PDO pending work on disable.

**K55 — medium — SDO `validate_download` ordering and incomplete COB-ID collision checks.**
- `validate_download` runs before object existence and access checks, so invalid
  writes to missing/read-only `0x1005`/`0x1016`/`0x1019`/PDO comm return
  `ValueRangeExceeded` instead of `ObjectNotFound`/`ReadOnlyObject`, and
  `0x1019` inspects `data[0]` even when `data.len() > 1`.
- `validate_pdo_cob_id_write` checks SDO and SYNC COB-IDs only — not LSS
  (`0x7E4`/`0x7E5`), EMCY, own heartbeat, or monitored `0x1016` heartbeats — and
  allows writing `0x0000_0000` (NMT with valid bit 0). Concrete bug side of A04.

**K56 — medium — `SharedCanBus` `WakerSet` leaks wakers on cancelled/timed-out async waits.**
`WakerSet::register` appends cloned `Waker`s and only clears on `wake_all()` /
`take()`. Repeated `timeout(sub.recv_async())` on a quiet subscription grows
`Vec<Waker>` without bound until a frame arrives.

**K57 — medium — Typed `SdoDriver` helpers and `canopen-linux::sdo_helpers` lack timeouts and abort-on-timeout.**
- Typed `SdoDriver` helpers (`read_*`/`write_*`) and EDS-generated client
  methods do not accept a timeout/clock; external timeouts drop the future
  without sending an SDO Abort.
- `sdo_helpers::sdo_upload` / `sdo_download` call untimed `driver.upload` /
  `download` inside `block_on_with_timeout` instead of `upload_timed` /
  `download_timed`.
- `sdo_helpers::wait_heartbeat` swallows `nb::Error::Other` via
  `try_recv().ok()` and spins until timeout on a dead transport.

**K58 — medium — SLCAN BEL framing, serial EOF, and non-blocking TX error handling.**
- `canopen-core/src/slcan/serial.rs::take_buffered_frame` and
  `canopen-web/src/transport/slcan.rs::process_byte` split only on `\r` (and
  `\n` on web), not BEL (`0x07`), so an adapter error byte immediately
  preceding a valid frame corrupts and drops that frame.
- `IoPort::read` and `UnixSerialPort::read` treat `Ok(0)` as "no data", so USB
  adapter disconnect / PTY EOF is never detected on RX.
- `SlcanTransport::transmit` turns `WouldBlock` on non-blocking `write_all` into
  fatal `CanError::BusError`, and `canopen_linux::slcan::open` discards all init
  write errors.
- `UnixSerialPort::write_all` (`canopen-linux/src/slcan.rs`) runs `write_all`
  then `flush` on a nonblocking TTY. A short write followed by `EAGAIN` leaves
  part of the frame on the line while the frame is reported as failed; a retry
  from byte zero corrupts the serial stream. Fix: whole-frame admission into a
  single-owner buffer that resumes at the saved offset (sans-IO RFC v7 §10.3;
  found in the Codex v6 review).

**K59 — medium — Authentication for remote `canwsd` and protocol gaps in the F767 WS bridge.**
- The host daemon defaults to loopback and checks browser Origin against an
  explicit allowlist. Remote authenticated deployments use a reverse proxy.
  An explicitly exposed non-loopback listener has no built-in authentication.
- `examples/f767-canwsd-fwupdate/common/src/ws.rs` uses a 1 KiB HTTP header
  buffer (drops modern browser handshakes), rejects `?filter=`/`?errors=`,
  closes the session on any WS payload >13 bytes (killing JSON `ClientCommand`
  and normal Close/Ping frames), and leaves stale `NODE_RX` and active SDO
  state across reconnects.
- Both `examples/f767-canwsd-fwupdate/bootloader/src/main.rs` and
  `examples/f767-canwsd-fwupdate/app/src/main.rs` hardcode
  `embassy_net::new(..., 0)` random seed; the bootloader also calls
  `SCB::sys_reset()` before flushing the `RESET` SDO reply and appends metadata
  on `fail()` even when the target is already invalid (accelerating K44).

**K60 — medium — Firmware updater post-`CMD_VALIDATE` race and host-untestable `append_meta`.**
- `tools/canopen-fwupdate/src/main.rs` reads `FLASH_STATUS` immediately after
  `CMD_VALIDATE`, racing the bootloader's async `validate()` task (`CMD_CLEAR`
  had a 50 ms sleep for the same race; `CMD_VALIDATE` has none).
- `append_meta<F: FlashOps>` in both `emdm-fwupdate` and `f767-canwsd-fwupdate`
  calls hardcoded `load_meta()` reading physical MCU flash addresses instead of
  reading through `F`.

**K61 — low — Smaller web, firmware and EDS defects.**
- `canopen-web/src/transport/canwsd.rs` ignores WebSocket text frames, so
  `ServerStatus::Overflow` and `ServerStatus::BusError` never reach browser UIs.
- `examples/canopen-egui/src/sdo.rs` calls `Instant::now()` in `on_frame`
  instead of taking `now` and does not queue an SDO Abort on timeout;
  `can_bus.rs` native thread drains at most 1 command + 1 RX frame per 500 µs.
- FDCAN RX tasks in `examples/stm32-node/src/main.rs`,
  `examples/emdm-fwupdate/common/src/hal.rs`, and
  `examples/stm32-fwupdate/src/main.rs` do not filter remote (RTR) frames and
  silently drop RX frames on a full channel (`stm32-fwupdate` also unwraps
  `StandardId::new` in its TX task).
- `canopen-derive/src/eds_export.rs::eval_int` evaluates `!0` on unsigned types
  as `-1`, ignores `Expr::Cast` target types, and panics on `-i128::MIN`.

**K63 — high — The polling runner dispatches post-reset RX in the same batch.**
An NMT Reset during `Node::process` leaves the node Initializing. Later
frames in that drain can still reach heartbeat and SYNC before boot-up.
The Phase 2b RX gate covers this portion of K63.

**K66 — medium — `canopen-egui` connect/repaint, reconnect race, blocking discovery, and per-frame directory scans.**
- `examples/canopen-egui/src/app.rs` only calls `request_repaint_after(50ms)`
  when `self.connected || self.canwsd_fetching`, not while connecting
  (`self.connection.is_some()`), so `Event::Connected`/`Error` stalls until
  user input.
- `connect()` overwrites `self.connection = Some(CanConnection::connect(...))`
  without disconnecting first, spawning the new thread before dropping/joining
  the old one (racing on exclusive serial devices and blocking the UI thread in
  `thread.join()`).
- Native `fetch_canwsd_networks` runs synchronous `TcpStream::connect` on the
  GUI thread with no connect timeout, no HTTP status check, no chunked-encoding
  support, missing `:{port}` in `Host`, and broken IPv6 `[::1]:8080` parsing.
- `render_connection` calls `std::fs::read_dir("/dev")` / `read_dir("/sys/class/net")`
  on every rendered UI frame while disconnected.

**K67 — low — `CanOpenEvent::decode` and `Dcf::parse` validation discrepancies.**
- `canopen-core/src/events.rs` accepts NMT frames with DLC 3..=8 or unknown
  command bytes, SYNC frames with DLC >= 2, and Heartbeat frames with DLC
  2..=8. `Node::dispatch_frame` enforces DLC 2 for NMT, DLC 0 or 1 according
  to 0x1019 for SYNC, and DLC 1 for Heartbeat.
- `canopen-core/src/dcf.rs::parse_section_index` falls back from hex to decimal
  on `[XXXXsubY]` (so invalid `[2000sub100]` parses as decimal 100) and omits
  the `index >= 0x1000` guard on subindex sections; `serialize_value` uses
  `trim_matches('"')`, stripping all quotes from `VisibleString` values.

---

## 2. Architecture and complexity debt

These items are not defects. They raise the cost and risk of every future
change. They were found in the 2026-11-04 review.

**A02 — Const-generic explosion.**
`Node<OD, TPDO, RPDO, SDO, EVT_QUEUE>` is repeated across the guard,
shared node and tests. Move queue sizes into one config type or associated
consts on the OD.

**A04 — COB-ID validation is scattered and layered upside down.**
The checks live in:
- `sdo_cob_ids_are_unique`
- `reserved_cob_ids` (capacity 32, with a "truncated" flag)
- `sync_cob_id_is_unique`
- the `SdoCobIds`/`ReservedCobIds`/`SdoContext` types passed into `SdoServer`

The SDO server thereby validates node-level PDO, heartbeat and SYNC
semantics. A single node-owned COB-ID plan table, plus one node-level
pre-commit hook for SDO writes, would replace these and fix K09 and the
duplicate-RPDO case.

**A05 — SDO server memory.**
Every `TransferState` variant holds `[u8; 889]`, multiplied by each additional
server. Initiate upload, block upload and download commit make further
889-byte stack copies. See K02 for the functional side; streaming OD access
would remove both.

**A06 — The derive macro unrolls PDO records.**
Each PDO generates separate read, write and metadata arms per sub-entry: up to
64 mapping subs × 512 PDOs. The validation logic is copied into every
generated OD. A generic PDO record type in core, with table-driven access,
would cut code size and compile time.

**A07 — Dual PDO identity.**
There is a CiA PDO number (`od_number`) and an internal dense slot
(`pdo_od_offset`, `pdo_number_for_slot`, an `is_placeholder` heuristic).
Using the explicit number everywhere removes the conversion code.

**A08 — Five event channels.**
`event_queue`, `hb_event_queue`, `reset_event`, LSS events (not exposed) and
the embassy signal. `events_dropped` mixes two of them. Address this together
with R14 / the application-models redesign.

**A09 — `SdoDriver` gaps.**
(The plain/`*_timed` duplication was folded into one implementation with an
optional deadline on 2026-11-05.)
- There is no block transfer and no way to target additional server channels.
- `NbCanAsync` busy-yields via `wake_by_ref`, which burns CPU on std.

**A10 — Three INI/EDS implementations.**
`canopen-derive/eds_parser.rs`, `canopen-core/dcf.rs` and `eds_export.rs` each
carry their own type and `$NODEID` handling. A shared `canopen-eds` crate
(usable from both the proc macro and runtime code) would back R15 and K05.

**A11 — `canopen-core` mixes device and host code.**
The no_std device stack sits next to std/host modules: `bus`, `slcan`, `dcf`,
the async port helpers in `can_router` and the heuristic `events` decoder.
Split the device, master and host code into separate crates.

**A12 — Documentation and test organization carry history.**
- `CLAUDE.md` is long and mixes reference with status.
- `_Tasks` is about 5.7k lines; `sync-aware-transmit-scheduling.md` is about
  1.1k lines for an unimplemented feature.
- Doc comments narrate history ("legacy", "no longer").
- Tests are grouped by review session (`tests/review_20260907.rs`) instead of
  by module.

Future agents read this history as requirements.

**A13 — Small leftovers.**
- `unreachable!()` after an `assert!` in `sync_config_from_od`.
- `HeartbeatMonitorState::Disabled` is never assigned to a monitor.
- Redundant `unsafe impl Send/Sync` on `MailboxTransport`.
- Strict `cargo clippy --workspace --all-targets -D warnings` fails with about
  30 mechanical lints in `canopen-core` and `canopen-derive` (same-type casts,
  manual `contains`/`div_ceil`, missing `Default`, `Result<_, ()>`).

---

## 3. Ergonomic backlog

- **Dummy PDO mappings in the DSL.** The engines and EDS import/export support
  dummy mappings (0x0001–0x0007), but `object_dictionary!` has no syntax for
  them (e.g. `dummy<bits>`).
- **`TryFrom<u8> for NodeId`.** The only constructor is `NodeId::new(x)`.
- **`NodeConfig` has no `Default` or builder.**
- **Building PDO configs needs verbose `heapless::Vec` push/unwrap.**
- **Additional SDO channels.** EDS import of 0x1201+ server records, and
  OD-managed SDO client channels (0x1280+), are missing.
- **Arrays cannot declare non-zero per-element defaults.**
- **No `SdoServer::is_busy()` or active-transfer accessors** for diagnostics.
