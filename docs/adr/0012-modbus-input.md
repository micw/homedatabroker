# 0012 — Scheduled Modbus IP input

Scope: Java-compatible read-only `modbus-tcp` and `modbus-udp`, not serial RTU, writes, discovery or automatic register grouping. Correct the unused Java default port 509 to **502** on both transports. Do not edit the Java reference. Keep explicit ports, `connection.host`, `unitId` (default 0), `cron`, and `metrics` with `id`, `type: input`, zero-based `register`, `format`, optional `unit` and `scale` (power of ten, default 0).

## Decisions

- Use standard MBAP framing for both transports. The Java TCP path calls j2mod 2.5.5 `TCPMasterConnection.connect()` without enabling RTU mode. Confirmed in a loopback experiment with two unit IDs. FC04 only. Big-endian `int16`, `uint16`, `int32`, `uint32`. No implicit register offset or word swap. Apply [decimal scaling](0010-decimal-values.md) without floating point; validate scale −1024…1024 and the entire address span.
- Share a Tokio worker per (transport, configured host, effective port), not per unit. One outstanding request. Use the same `rmodbus` 0.13 client codec for TCP and UDP (Apache-2.0, pure Rust). `tokio-modbus` has no corresponding UDP client. Neither library alone verifies the requested word count. Check transaction, protocol, length, unit, function and byte count before decoding. Bound TCP reads; accept one complete datagram from the connected UDP peer. Ignore stale UDP transaction IDs within the original deadline.
- Share the existing seconds-only cron subset with dummy sources, adding `n/step` (e.g. `14/15` means seconds 14, 29, 44 and 59). Steps restart each minute. This does not claim general Spring cron support. Choose earliest due source, breaking ties in plan order. After polling, schedule its next future slot, not a backlog of missed ticks.
- One FC04 query per metric in declaration order. Publish each success immediately with receipt time. Stop this source's poll on error, retaining the successful prefix. A valid exception does not desynchronize a stream. On transport, framing or timeout errors discard the connection rather than carrying a possibly late response across polls. Retry on the next scheduled poll, not in a tight loop. Bound network waits to three seconds per exchange, checkpoint between reads and during idle periods. No remote health dependency.
- Count successful measurements and failed polls per configured source, not per device or register. No connection health inferred from a UDP socket. Do not log addresses, raw frames or measurements.

## Verification

Use synthetic vectors covering the Java format tests, decimal boundaries, malformed responses and independent loopback TCP/UDP peers. Check shared endpoints, exception isolation, cancellation and reconnection. No field access in builds or tests. Block reads and fallback policies require separate evidence and approval before enabling; a larger read can reject an otherwise valid address range.
