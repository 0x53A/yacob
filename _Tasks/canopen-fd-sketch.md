# CANopen FD (CiA 1301): impact sketch · 2026-11-29

Status: **sketch for a future follow-up RFC**, not planned work. It does not change the
frozen sans-IO RFC v8.2. Details marked *(verify)* come from memory of CiA 1301 and
must be checked against the specification before an RFC is written.

## Motivation

The robotarm bus is bandwidth-limited. Moving from 500 kbit/s to 1 Mbit/s helped; CAN FD
with bit-rate switching (multi-Mbit/s data phase, up to 64-byte payloads) would help
more. The current motor drivers do not support CAN FD. The trigger for this RFC is new
drivers or self-built ones. The STM32G431 FDCAN peripheral (gimbal-foc, EMDM) supports FD
in hardware.

Constraint: a classic CAN controller error-frames on FD frames unless it is FD-tolerant,
so in practice an FD bus is all-FD. A transition with old classic drivers needs a
separate bus or a gateway.

## Two tiers

- **Tier 1, classic CANopen over CAN FD frames:** BRS data phase, PDOs up to 64 bytes,
  all CiA 301 services unchanged. Mostly frame type, PDO packing and transports.
- **Tier 2, full CANopen FD (CiA 1301):** USDO replaces SDO, extended EMCY. New codecs
  behind the existing `SdoAccess` / `EmcyProducer` boundaries.

Tier 1 is useful on its own for the arm (bandwidth) and can come first.

## What CANopen FD changes

| Area | Classic CiA 301 | CANopen FD (CiA 1301) |
|---|---|---|
| Frame | 8 bytes | up to 64 bytes; BRS and ESI flags |
| PDO | 64 payload bits | up to 512 payload bits, same mapping model |
| SDO | classic SDO, no transaction ID | replaced by **USDO**: session IDs, new addressing *(verify: COB-ID scheme, unicast/broadcast, block transfer)* |
| EMCY | 8-byte frame | extended format *(verify layout)* |
| NMT, heartbeat, SYNC | — | essentially unchanged |
| Device description | EDS | *(verify: XDD / CiA 311?)* |

## Impact on canopen-rs

| Layer | Impact | Effort |
|---|---|---|
| Time model, runner, `poll_transmit`, `NodeHooks`, `CommStorage`, reset, deferred SDO lifecycle | none | — |
| `CanFrame` (`data: [u8; 8]` today) | payload up to 64 B plus FD/BRS/ESI flags, opt-in (const-generic payload or feature) to keep MCU frame queues small | medium; same signature cut as RFC §12 item 17 (extended IDs) |
| PDO | `PDO_MAX_PAYLOAD_BITS = 64` becomes a per-profile constant (512) | small–medium |
| SDO → USDO | new codec beside `SdoServer`, producing the same `SdoAccess` sequence, so `Node`, hooks and deferred SDO are reused; client channels keyed by `(cob_id, session)` | large (new protocol, codec layer only) |
| SDO wire limit (RFC §9.2) | USDO session IDs should remove the "old same-mux reply" ambiguity | improvement |
| EMCY | second frame format in `EmcyProducer` | small |
| Transports | SocketCAN `CAN_RAW_FD_FRAMES` (easy); canwsd wire format is DLC 0–8 and needs a version/flag bit; SLCAN only has non-standard FD extensions; embassy FDCAN FD config to check | medium, spread |
| Codegen | `pdo_client_from_eds!` assumes 64-bit payloads (K53) | small |
| EDS/XDD | belongs to the `canopen-eds` RFC | unknown |

## Tier 1 details (from the Gemini review, 2026-11-29)

- **RAM:** every queued frame (RX channel, buffered sync RPDOs, SDO reply slots, EMCY
  queue) grows about 5×, so FD is feature-gated (`can-fd`, `MAX_DATA` 8 → 64) and
  classic builds pay nothing.
- **PDO packing** works on `u64` today; for 512 bits it works on byte slices.
- **`OdGuard` TPDO snapshot** (`[Option<u64>; TPDO]`, RFC §6.2) needs a larger
  feature-gated buffer or a dirty-bit/hash approach. It is private, so this is local.
- **No RTR on FD frames** (we reject RTR already).
- **embedded-can 0.4 is classic-only;** the optional `embedded-can` feature stays a
  classic-frame convenience.
- Tier 2 numbers from Gemini *(verify)*: USDO addressing `0x600 + dst` / `0x580 + src`
  plus broadcast, expedited transfers up to 56 bytes, a 1-byte session ID; EMCY grows to
  20 bytes (logical device, spec number, status, timestamp).

## Keeping the door open now

1. Decide RFC §12 item 17 (frame type) so FD payload length and flags can be added
   without a second cut through every core signature.
2. No public API hard-codes 8 bytes: frames expose `data() -> &[u8]`; the PDO payload
   limit is a named constant.
3. Keep `OdGuard`'s TPDO snapshot private.
4. Keep `embedded-can` optional and default-off (RFC §2).
5. Keep `SdoServer`/`SdoChannel` strictly codecs behind `SdoAccess`, so a USDO server
   and channel are additive modules, not a rewrite of `Node` or `Master`.
