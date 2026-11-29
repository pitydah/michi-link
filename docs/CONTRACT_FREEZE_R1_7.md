# Michi Link v1 — Contract Freeze & Compatibility Specification (R1.7)

This document is the authoritative contract freeze for **Michi Link v1** across **KILLCRITIC R1.5, R1.6, and R1.7**.

---

## 1. Identity & Trust Verification Ladder (Normative — R17-03)

Clients MUST strictly distinguish these six states and NEVER conflate a weaker state with a stronger one:

| Level | State | Evidence Required | What It Authorizes |
|---|---|---|---|
| **0** | **Identity Claim** | Unsigned mDNS TXT (`michi_id`, `public_key`) or manual IP | Display as provisional candidate only; **ZERO** trust or credentials |
| **1** | **Identity Coherence** | `GET /api/v1/server/info` returns `identity_scheme == "ed25519-blake3-v1"` and `BLAKE3(public_key) == michi_id` | Confirms self-consistency of public metadata; **does NOT prove private-key possession** |
| **2** | **Signed Announcement** | Valid Ed25519 Whisker UDP multicast `Announce` (`224.0.0.167:53318`) with fresh timestamp (`±90s`), non-replayed nonce, and `announce.host == UDP source IP` | Proves key possession at the announcing LAN IP; still provisional for Home/AirCat |
| **3** | **Endpoint Proof-of-Possession (R1.7 Optional)** | `POST /api/v1/identity/prove` returning valid Ed25519 signature over `"michi-link-endpoint-proof-v1" \|\| michi_id \|\| server_boot_id \|\| client_nonce \|\| issued_at_ms` | Proves the responding HTTP/HTTPS endpoint holds the private key matching `michi_id` without enrollment or TLS; grants **ZERO** Home trust or permissions |
| **4** | **Home Trust Anchor** | Out-of-band `AirCatTrustedEnrollmentQr` (`homeId`, `authorityPublicKeyBase64Url`, `sourceMichiId`, `pinnedBaseUrl`, `tlsSpkiSha256`) + standard X.509 chain/SAN verification + SPKI pin | Authorizes HTTPS enrollment and mutual auth against `pinnedBaseUrl` |
| **5** | **Authenticated Session** | Persisted root-signed `DeviceMembershipDto` + `POST /api/v1/auth/challenge` → `POST /api/v1/auth/session` (both client & server signatures verified over HTTPS) | Authorizes protected Home, Michi Control, and AirCat Strict v1 APIs (scoped strictly to that `server_michi_id`) |

---

## 2. Mandatory vs Optional Contracts & Capability Negotiation

Clients MUST negotiate optional capabilities via boolean flags in `GET /api/v1/server/info` (`features`) and `GET /api/v1/capabilities` — **NEVER by parsing commercial version strings** (e.g. `"1.0.0-rc.4"`).

| Contract Group | Status | Negotiation Signal | Schema(s) |
|---|---|---|---|
| Server Identity & Features (`v1`) | **Mandatory** | Always present at `GET /api/v1/server/info` | `server-info.schema.json` |
| Whisker Signed Announce | **Mandatory** (LAN peers) | UDP `224.0.0.167:53318` | `discovery-announce.schema.json` |
| mDNS Secret-Free TXT (`v1` servers) | **Mandatory** (LAN servers) | `_michi-link._tcp.local.` | `mdns-txt-record.schema.json` |
| Discovery Publisher Diagnostics | **Optional (R1.6+)** | `GET /api/v1/discovery/status` (`200` vs `404`) | `discovery-diagnostics.schema.json` |
| Whisker Fast Discovery Probe | **Optional (R1.7+)** | Bounded `discover` probe on `224.0.0.167:53318` (`<= 256B`, global `>= 5s` cooldown, multicast-only reply) | `discovery-probe.schema.json` |
| Public Endpoint Identity PoP | **Optional (R1.7+)** | `features.endpoint_identity_proof_v1 == true` | `identity-proof-request.schema.json`, `identity-proof-response.schema.json` |
| Serverless Client Presence (`ML-006`) | **Optional (R1.7.1+)** | Whisker UDP `224.0.0.167:53318` `"type": "client_presence"` (`<= 2048B`, `presence_mode: "serverless_client"`) | `client-presence.schema.json` |
| Home Authority, Enrollment & Mutual Auth | **Mandatory for Home** | `tls_ready == true` + `home_tls_spki_pinned == true` | `michi-home.schema.json`, `home-enrollment-*.schema.json`, `device-auth-*.schema.json`, `michi-membership.schema.json`, `home-device-roster.schema.json`, `home-device-revocation.schema.json` |
| AirCat Strict v1 (`michi.aircat.original.v1`) | **Optional (5-flag gate)** | All 5 flags in `AIRCAT_REQUIRED_CAPABILITIES` == `true` | `aircat-*.schema.json` |
| Michi Control & Atomic Queue (`R1.5+`) | **Mandatory for playback hosts** | `features.playback == true && features.queue == true` + `server_boot_id` present | `playback-*.schema.json`, `queue*.schema.json` |
| Receiver `v1-lite` (Michi Stream) | **Frozen (`v1-lite`)** | `api_version == "v1-lite"`, `roles == ["audio_receiver"]` | `contracts/receiver-v1-lite/` |

---

## 3. Absent Fields, Nullability & Backwards Compatibility (R1.5 / R1.6 / R1.7)

1. **Immutable Cryptographic Domains (Zero Breaking Changes)**:
   - `michi-link-membership-v1`
   - `michi-link-home-enrollment-pop-v1`
   - `michi-link-device-auth-v1`
   - `michi-link-server-auth-v1`
   - `michi-link-revocation-v1`
   - `MICHI-AIRCAT-GRANT-V1`
   - Additive R1.7 domain: `michi-link-endpoint-proof-v1` (used exclusively by `POST /api/v1/identity/prove`).
   - Additive R1.7.1/R1.7.2 domain (`ML-006`): `michi-link-client-presence-v1` (used exclusively by signed Whisker `client_presence` datagrams with deterministic per-`michi_id` temporal ordering and Kotlin–Rust UTF-8 canonicalization; zero impact on existing v1 transcripts or `v1-lite`).
2. **Optional Field Omission**: Optional fields in signed structures (`Announce.michi_home_id`, `Announce.membership_fingerprint`, `MdnsTxtRecord.tls_port`, `MdnsTxtRecord.michi_home_id`) MUST be omitted when absent — NEVER serialized as empty strings `""`.
3. **Explicit Nullability**:
   - `GET /api/v1/playback/state`: `track_id`, `current_track`, `duration_ms`, `current_index`, `current_item_id`, `previous_volume` are explicitly nullable (`null` when stopped/empty).
   - `GET /api/v1/server/info`: `tls_port` is `null` when `tls_ready == false`.
   - `expected_queue_version = 0` is a valid integer precondition and MUST NEVER be treated as absent/omitted.
4. **Forward Tolerance**: Clients MUST ignore unknown additive properties on response objects while preserving strict validation on requests and signed canonical payloads.
5. **Legacy Policy (`SERVER_CODE`)**: Legacy `/api/v1/pair/start|confirm|qr` remains isolated for legacy LAN players ONLY; `SERVER_CODE` tokens are unconditionally rejected (`403 HOME_SESSION_REQUIRED`) on AirCat and Home Authority endpoints. Any breaking protocol change requires an explicit major version (`v2`) ADR.
