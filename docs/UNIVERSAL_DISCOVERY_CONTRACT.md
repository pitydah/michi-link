# Michi Link Universal Discovery Contract (v1 — R1.6)

**Status:** Normative (`pitydah/michi-link` v1)  
**Applies to:** `michi-micro-server`, `michi-music-player`, `michi-mobile`, `michi-stream-standard`, `michi-stream-hifi` (and future Michi Big Server consumers via role-based v1 compatibility)

---

## 1. Design Principles

1. **Zero-Configuration LAN Discovery**: A fresh Michi server starts, binds its HTTP/HTTPS listeners, and automatically advertises itself on eligible LAN interfaces via **Whisker UDP Multicast** AND **mDNS / DNS-SD** — requiring **no manual IP entry**, **no enrollment**, **no pairing**, and **no authentication** for discovery.
2. **Discovery ≠ Authorization**: Observing a device via Whisker or mDNS proves LAN presence (and for signed Whisker, Ed25519 key possession). It **NEVER** elevates Home trust, **NEVER** grants API tokens, and **NEVER** authorizes transmitting `michi_home_*` tokens or AirCat grants to an unverified endpoint.
3. **Cryptographic Identity Continuity (`michi_id`)**: A device observed over Whisker UDP, mDNS, or HTTP/HTTPS is unified as the **same entity** strictly by its 43-character unpadded Base64URL `michi_id = base64url(BLAKE3(ed25519_public_key))`. An IP address is a **temporary network locator**, never an identity.
4. **Immutable v1 Transcripts & Stream v1-lite Compatibility**: Existing signed Whisker canonical payloads and Home transcripts (`michi-link-*`, `MICHI-AIRCAT-GRANT-V1`) remain **100% unchanged**. `michi-stream-standard` and `michi-stream-hifi` (`v1-lite`) incur zero breaking changes or new Home requirements.

---

## 2. Transport A — Whisker UDP Multicast

| Parameter | Normative Value |
| --- | --- |
| Multicast Group (IPv4) | `224.0.0.167` |
| UDP Port | `53318` |
| Encoding | UTF-8 JSON (`schemas/discovery-announce.schema.json`), max `8192` bytes |
| Bootstrap Burst | Immediate on listener ready (`t=0s`), `t=2s`, `t=5s` (targets < 10s detection on compatible LANs) |
| Steady-State Interval | `30s` with bounded jitter (`±2s`) to prevent synchronized LAN bursts |
| Offline Timeout (TTL) | `90s` (`3 × 30s`) without a verified announce |
| Freshness Window | `±90_000 ms` timestamp skew + nonce replay cache |
| Multicast Scope | Per-interface `IP_MULTICAST_IF` on eligible LAN IPv4 NICs (`TTL = 2`) |
| Tailscale / VPN Policy | **Never** invent multicast over Tailscale (`100.64.0.0/10`, `tailscale*`, `wg*`, `tun*`). Tailscale is an explicit unicast/QR/manual transport. |
| Container Bridge Policy | **Never** advertise Docker/Podman/CNI bridge IPs (`docker*`, `br-*`, `veth*`, `virbr*`, `172.17.0.x`) when a physical LAN NIC exists. If ONLY container bridge NICs exist, surface an explicit diagnostic warning (`bridge_isolation_detected: true`). |

### Interface Selection & Multi-Homed Per-Interface Host Binding
- Eligible physical IPv4 interfaces are ranked deterministically: **Ethernet > Wi-Fi > other physical RFC1918 LAN**.
- For multi-homed servers, Whisker sends one signed announce **per eligible LAN IPv4 interface** with `announce.host == interface_ipv4` and `IP_MULTICAST_IF == interface_ipv4`, guaranteeing source-IP coherence (`announce.host == udp_source_ip`) for strict clients such as Android `LinkAnnounceSourceBindingPolicy`.

---

## 3. Transport B — mDNS / DNS-SD

| Parameter | Normative Value |
| --- | --- |
| Service Type | `_michi-link._tcp.local.` |
| Instance Name | `<Human Name> (<first-8-chars-of-michi_id>)` (collision-safe) |
| Hostname | `<sanitized-hostname>.local.` (never an IP-derived dummy like `192-168-1-50.local.` when a valid hostname exists) |
| Port | Active HTTP API TCP port (e.g., `9090`) |
| Advertised Addresses | Explicit eligible LAN IPv4 addresses only (never `docker0`, `veth*`, `virbr*`, or loopback) |
| TXT Schema | `schemas/mdns-txt-record.schema.json` (`additionalProperties: false`) |
| Lifecycle | Register ONLY after API listener binds; update on IP change without leaking daemons; unregister + shutdown cleanly on `SIGTERM`/`SIGINT`. |

### Normative TXT Keys (ZERO Secrets)
- **Required:** `identity_scheme=ed25519-blake3-v1`, `michi_id=<43 chars>`, `public_key=<43 chars>`, `api_version=v1|v1-lite`, `service=<service>`, `version=<semver>`
- **Optional:** `device_type=server|stream|mobile|desktop|player`, `roles=<csv>`, `michi_home_id=<43 chars>`, `server_boot_id=<uuid>`, `tls_ready=true|false`, `tls_port=<port>`, `capabilities=<csv>`
- **Strictly Forbidden:** `token`, `auth_token`, `password`, `secret`, `claim_token`, `private_key`, library contents.
- **Provisional Rule:** Every mDNS observation is **PROVISIONAL** until the client fetches `GET /api/v1/server/info` and verifies `BLAKE3(public_key) == michi_id` (and for Home operations, TLS + SPKI pin).

---

## 4. Ecosystem Service Profiles

| Service | `api_version` | `device_type` | Canonical Roles | Background Presence Rule |
| --- | --- | --- | --- | --- |
| `michi-micro-server` | `v1` | `server` | `music_server`, `library_host`, `playback_host` | Always advertises Whisker + mDNS while ready |
| *(Future Michi Big Server)* | `v1` | `server` | `music_server`, `library_host`, `playback_host` | Role-compatible consumer/producer without retired legacy service aliases |
| `michi-music-player` | `v1` | `desktop` / `player` | `desktop_player`, `library_master`, `sync_host` | Advertises while desktop app is active |
| `michi-mobile` | `v1` | `mobile` | `mobile_player`, `remote_controller`, `sync_client` | **Foreground-only optional** — Android MUST NOT be forced to run a permanent background discovery listener/advertiser; suspending discovery when backgrounded is compliant |
| `michi-stream-standard` | `v1-lite` | `stream` | `audio_receiver` | Always advertises signed Whisker + mDNS; `v1-lite` schema immutable |
| `michi-stream-hifi` | `v1-lite` | `stream` | `audio_receiver` | Always advertises signed Whisker + mDNS; `v1-lite` schema immutable |

---

## 5. Identity Continuity & Adversarial Event Matrix

| Event | Required Consumer & Producer Behavior |
| --- | --- |
| **IP change (DHCP)** | Same `michi_id` + valid Ed25519 signature + source-IP coherence (`announce.host == udp_source_ip`) updates provisional locator. Never send Home bearer tokens to the new IP until TLS + SPKI pin + `/api/v1/server/info` verify. |
| **Port change** | Same `michi_id` updates provisional HTTP port; Home HTTPS endpoint still bound to `pinnedBaseUrl` until re-verified. |
| **Name change** | Update display alias for existing `michi_id`; never create a duplicate peer row. |
| **Process restart** | `michi_id`, `public_key`, `michi_home_id`, `server_id` stay identical; `server_boot_id` changes (UUID v4). Existing `membership` remains valid; client re-authenticates via `/api/v1/auth/challenge` → `/api/v1/auth/session` without re-enrollment. |
| **Public key change** | Different `michi_id` = **different cryptographic entity**. Never silently overwrite a pinned/enrolled peer; surface identity mismatch warning. |
| **Home ID change** | Existing Home membership is no longer valid for the new `michi_home_id`; require explicit re-enrollment. |
| **Duplicate identity (Whisker + mDNS)** | Deduplicate into a single logical device keyed by `michi_id`, preserving transport provenance (`WHISKER`, `MDNS`). |
| **Stale announce (> 90s skew)** | Reject (`TrustLevel::Invalid`); do not update locator or refresh TTL. |
| **Forged / tampered signature** | Reject (`TrustLevel::Invalid`); never evict or overwrite a verified peer. |
| **Host ≠ UDP source IP** | Reject as `Invalid` / block locator migration (`LinkAnnounceSourceBindingPolicy`); prevents cross-host replay hijacking. |
| **Unconfigured TLS on fresh server** | Server IS publicly discoverable (`tls_ready: false`) so clients can locate it, inspect `/api/v1/server/info`, and show clear TLS setup guidance. Server MUST continue rejecting Home/AirCat credentials over cleartext HTTP (`403 TLS_REQUIRED` / `503 TLS_NOT_CONFIGURED`). |

---

## 6. Orthogonal Ecosystem Peer States

Every component observing peers MUST keep these dimensions orthogonal (never collapsing one into another):
1. `discovered` — observed via Whisker or mDNS within TTL.
2. `reachable` — HTTP/HTTPS probe (`/api/v1/server/info` or `/health/live`) succeeded.
3. `verified` — cryptographic Ed25519 signature + `BLAKE3(public_key) == michi_id` verified.
4. `home_member` — enrolled in the same `michi_home_id` and not revoked.
5. `authenticated` — active non-expired Home session or live verified receiver handshake.
6. `receiver_available` — peer exposes `audio_receiver` role and is qualified/online.
7. `controller_available` — peer exposes `remote_controller` / `mobile_player` / `desktop_player` role and is online.


## 8. R1.7 Additive Extensions: Fast Discovery Probe & Endpoint Identity Proof-of-Possession

### 8.1 Bounded Whisker Fast Discovery Probe (`schemas/discovery-probe.schema.json`)

To eliminate waiting up to 30 seconds when a client opens discovery after server startup on networks where mDNS is filtered, clients MAY send a bounded UDP probe (`<= 256 bytes`) to `224.0.0.167:53318`:

```json
{"type":"discover","api_version":"v1","nonce":"probe_nonce_0123456789ab"}
```

**Mandatory Anti-Amplification Rules:**
- Responders MUST NEVER transmit unicast UDP replies to the datagram's source IP.
- Responders MAY only trigger their standard link-local signed multicast `Announce` on `224.0.0.167:53318` (TTL 2).
- Responders MUST enforce a global cooldown of at least **5 seconds** between probe-triggered multicast announces (plus per-source rate limiting) and silently discard malformed or oversized (`> 256 bytes`) datagrams.

### 8.2 Public Endpoint Identity Proof-of-Possession (`POST /api/v1/identity/prove`)

Because mDNS TXT records and `GET /api/v1/server/info` are unsigned, coherence (`BLAKE3(public_key) == michi_id`) alone does NOT prove private-key possession. Servers advertising `features.endpoint_identity_proof_v1: true` expose a public, rate-limited (`<= 10 req/min/IP`) endpoint (`schemas/identity-proof-request.schema.json`, `schemas/identity-proof-response.schema.json`) returning an Ed25519 signature over:

```text
"michi-link-endpoint-proof-v1" || michi_id || server_boot_id || client_nonce || issued_at_ms
```

Proves live endpoint private-key possession ONLY; grants **ZERO** Home trust, membership, or permissions.

---

## 9. R1.7.1 Additive Extension (ML-006): Serverless Mobile & Client Presence over Whisker

`discovery-announce.schema.json` requires server transport fields (`host` + `port`). Serverless foreground clients such as `michi-mobile` (Android) MUST NOT invent fake HTTP ports or run permanent background servers.

Instead, clients publish an additive signed **`client_presence`** datagram (`schemas/client-presence.schema.json`, max `2048` bytes) over the existing Whisker UDP multicast group (`224.0.0.167:53318`, TTL 2):

- **Unambiguous Wire Discriminator:** `"type": "client_presence"` (existing server/receiver `Announce` has no `type`; fast probe has `"type": "discover"`). Existing `Announce` and `v1-lite` Stream receivers incur **ZERO** breaking changes.
- **Conditional Server Transport Fields (`presence_mode`):**
  - `"serverless_client"` (normative for `michi-mobile`): `host` and `port` MUST be omitted (never `0`, never `""`, never invented). Observers MUST set `reachable = false` (HTTP) and MUST NEVER insert the client into `ReceiverRegistry`.
  - `"endpoint_client"` (optional for clients exposing an API endpoint): BOTH `host` and `port` (`1..=65535`) MUST be present, and explicit IP `host` MUST match the UDP datagram source IP.
- **Canonical Ed25519 Signing Formula (`CLIENT_PRESENCE_DOMAIN_V1`):**
  ```text
  "michi-link-client-presence-v1\n" || compact_sorted_json(all fields except "signature")
  ```
- **Security & Freshness Guarantees:**
  - Ed25519 signature verification + `BLAKE3(public_key) == michi_id`
  - `timestamp_ms` within `±90_000 ms` + `(michi_id, nonce)` replay protection
  - Bounded `ttl_seconds` (`15..=300`, recommended `60` for foreground Android) + monotonic `presence_generation >= 1`
  - Strict role allowlist per service (`audio_receiver` is unconditionally forbidden)
  - Public boolean `capabilities` only (zero tokens, passwords, claim tokens, or private library metadata)
  - **Discovery ≠ Authorization:** A signed `client_presence` proves LAN key possession ONLY; it NEVER grants Home membership, bypasses revocation, or creates an authenticated session.
- **Foreground-Only Android Lifecycle:** Mobile publishes `client_presence` while in foreground (e.g., on foreground start + every `20–30s` with `ttl_seconds: 60`). When backgrounded, Mobile simply stops emitting and observers expire presence cleanly after `ttl_seconds` (capped at `300s`). No permanent Android foreground service is required.
- **Golden Vectors:** `tests/vectors/interop/ml006-client-presence-vectors.json`.

### 9.1 Kotlin–Rust Byte-for-Byte Canonicalization Rules (R1.7.2 Lock)

Implementations MUST NOT rely on default library serializer field ordering or escaping:
1. Prefix: exact 30 ASCII bytes `"michi-link-client-presence-v1\n"` (`0x0A` newline, no `\r`).
2. Body: UTF-8 compact JSON (no BOM, no whitespace after `:` or `,`, no trailing newline) of all present fields **except `"signature"`**.
3. Key ordering: ascending ASCII/UTF-8 lexicographical order for the top-level object AND nested `"capabilities"` object (all keys are lowercase ASCII, so UTF-8 and UTF-16 sort order are identical).
4. Optional absent fields (`michi_home_id`, `host`, `port`): omit completely (never emit `null` or `""`).
5. Array order: preserve `"roles"` element order verbatim as transmitted.
6. String escaping (RFC 8259 minimal): escape `"` (`\"`), `\` (`\\`), and control characters `0x00..=0x1F`; emit non-ASCII Unicode characters (accents, emoji, CJK) as raw UTF-8 (NEVER `\uXXXX`-escape non-control Unicode and NEVER escape `/`).

### 9.2 Deterministic Temporal Ordering & Legitimate Restart Policy (R1.7.2 Lock)

Observers MUST enforce monotonic ordering per cryptographic `michi_id` (`evaluate_client_presence_order` in `michi-identity`) so delayed UDP packets NEVER revert `presence_generation`, `roles`, `name`, `observed_source_ip`, or `capabilities`:
1. **No fresh record** (first seen, prior TTL expired, or observer restarted): accept any valid `presence_generation >= 1`.
2. **Higher generation (`next_gen > prev_gen`)**: accept when `next_timestamp_ms >= prev_timestamp_ms`; reject if signed clock regressed.
3. **Same generation (`next_gen == prev_gen`)**: accept ONLY when `next_timestamp_ms > prev_timestamp_ms`. A fresh nonce with an equal or older `timestamp_ms` MUST be rejected as stale.
4. **Lower generation (`next_gen < prev_gen`)**: reject delayed/reordered packets as stale UNLESS `next_timestamp_ms - prev_timestamp_ms >= 15_000 ms` (`CLIENT_PRESENCE_GENERATION_RESET_GRACE_MS`), which proves the device's Ed25519 private key signed a fresh post-restart / post-storage-wipe presence rather than a reordered datagram.
5. **Orthogonal Reachability:** `endpoint_advertised` (`host`+`port` present) is strictly distinct from `reachable` (verified HTTP/session reachability). Serverless clients always maintain `endpoint_advertised = false`, `reachable = false`.
