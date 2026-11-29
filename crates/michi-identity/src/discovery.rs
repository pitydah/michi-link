//! DiscoveryEngine: announcement and discovery with signed Ed25519 announces.
//!
//! ## Network contract (v1)
//!
//! - UDP multicast group: `224.0.0.167`, port `53318`
//! - Announce interval: 30 seconds
//! - Offline timeout: 90 seconds
//! - Encoding: JSON UTF-8, maximum 8 KiB
//! - mDNS service: `_michi-link._tcp.local`
//!
//! This module provides the constants, canonical serialization, per-service
//! profile validation and the verification pipeline. The actual UDP socket
//! layer lives in consumers (Player, Micro Server, ...).
//!
//! ## Service profiles
//!
//! `build_signed_announce` validates the `AnnounceProfile` against the
//! canonical per-service invariants before signing:
//!
//! | Service | api_version | Roles |
//! |---|---|---|
//! | michi-music-player | v1 | desktop_player, library_master, sync_host |
//! | michi-micro-server | v1 | music_server, library_host, playback_host |
//! | michi-mobile | v1 | mobile_player, remote_controller, sync_client |
//! | michi-stream-standard | v1-lite | audio_receiver |
//! | michi-stream-hifi | v1-lite | audio_receiver |
//!
//! ## Signed announce verification order
//!
//! 1. Ed25519 signature over the canonical payload
//! 2. `michi_id` must derive from the announced `public_key`
//! 3. Timestamp within a ±90 s window
//! 4. Nonce replay protection
//! 5. Announced host vs datagram source coherence (when available)
//!
//! Unsigned announces are classified `Untrusted` and never verified as identity.

use serde_json::{Map, Value};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{ContractViolation, IdentityError};
use crate::identity::IdentityManager;
use crate::types::{Announce, AnnounceProfile, ApiVersion, Role, Service, TrustLevel};

/// Canonical UDP multicast group (IPv4).
pub const MULTICAST_GROUP: &str = "224.0.0.167";
/// Canonical UDP port for discovery announces.
pub const MULTICAST_PORT: u16 = 53318;
/// Recommended announce interval.
pub const ANNOUNCE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
/// Time without announces before a peer is considered offline.
pub const OFFLINE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
/// Maximum recommended announce payload size.
pub const MAX_ANNOUNCE_BYTES: usize = 8 * 1024;
/// Maximum allowed timestamp skew in milliseconds.
pub const TIMESTAMP_WINDOW_MS: i64 = 90_000;
/// Canonical mDNS service name (without trailing dot).
pub const MDNS_SERVICE: &str = "_michi-link._tcp.local";
/// Canonical fully-qualified mDNS service type (with trailing dot for DNS-SD APIs).
pub const MDNS_SERVICE_FQDN: &str = "_michi-link._tcp.local.";
/// Maximum permitted size for an optional R1.7 Whisker fast-discovery probe datagram.
pub const MAX_DISCOVERY_PROBE_BYTES: usize = 256;
/// Minimum global cooldown between probe-triggered multicast announces (anti-amplification).
pub const DISCOVERY_PROBE_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(5);
/// Domain separator prefix for ML-006 signed client presence over Whisker (`224.0.0.167:53318`).
pub const CLIENT_PRESENCE_DOMAIN_V1: &[u8] = b"michi-link-client-presence-v1";
/// Maximum permitted datagram size for an ML-006 client presence payload (2 KiB).
pub const MAX_CLIENT_PRESENCE_BYTES: usize = 2048;
/// Minimum allowed client presence TTL in seconds.
pub const CLIENT_PRESENCE_TTL_MIN_SECS: u32 = 15;
/// Maximum allowed client presence TTL in seconds.
pub const CLIENT_PRESENCE_TTL_MAX_SECS: u32 = 300;
/// Recommended default TTL in seconds for foreground mobile presence.
pub const CLIENT_PRESENCE_TTL_DEFAULT_SECS: u32 = 60;
/// Minimum signed-timestamp advance (15 seconds) required to accept a lower
/// `presence_generation` (e.g., legitimate Android reinstall / storage wipe while
/// a previous presence entry has not yet expired) without allowing reordered UDP packets
/// from an older generation to roll back state.
pub const CLIENT_PRESENCE_GENERATION_RESET_GRACE_MS: i64 = 15_000;

/// Normative temporal ordering decision for ML-006 `WhiskerClientPresence` updates
/// scoped per cryptographic `michi_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientPresenceOrderingDecision {
    /// Observation advances state (first seen, post-expiry, higher generation,
    /// newer timestamp in same generation, or legitimate post-restart generation reset).
    Accept,
    /// Delayed packet from an older `presence_generation` without sufficient signed
    /// timestamp advance to prove a legitimate client restart.
    RejectStaleGeneration,
    /// Packet in the same (or higher, clock-regressed) generation whose signed
    /// `timestamp_ms` does not strictly advance past the already-observed observation.
    RejectStaleTimestamp,
}

/// Evaluates the deterministic ML-006 temporal ordering policy per `michi_id`.
///
/// Rules:
/// 1. If no prior active observation exists (first seen, expired TTL, or server restart),
///    any valid `next_generation >= 1` is accepted.
/// 2. If `next_generation > prev_generation`:
///    - Accept if `next_timestamp_ms >= prev_timestamp_ms` (tolerates same-ms restart/bump).
///    - Reject (`RejectStaleTimestamp`) if signed clock regressed below `prev_timestamp_ms`.
/// 3. If `next_generation == prev_generation`:
///    - Require strictly newer signed timestamp (`next_timestamp_ms > prev_timestamp_ms`).
///    - Same or older timestamp is rejected even with a brand-new nonce.
/// 4. If `next_generation < prev_generation`:
///    - Reject (`RejectStaleGeneration`) for delayed/reordered packets.
///    - Accept ONLY as a legitimate client restart / storage-wipe recovery if the client's
///      private key signed a timestamp at least `CLIENT_PRESENCE_GENERATION_RESET_GRACE_MS`
///      (15,000 ms) newer than `prev_timestamp_ms`.
pub fn evaluate_client_presence_order(
    prev: Option<(u64, i64, bool)>, // (prev_generation, prev_timestamp_ms, is_fresh)
    next_generation: u64,
    next_timestamp_ms: i64,
) -> ClientPresenceOrderingDecision {
    let Some((prev_gen, prev_ts, is_fresh)) = prev else {
        return ClientPresenceOrderingDecision::Accept;
    };
    if !is_fresh {
        return ClientPresenceOrderingDecision::Accept;
    }
    if next_generation > prev_gen {
        if next_timestamp_ms >= prev_ts {
            ClientPresenceOrderingDecision::Accept
        } else {
            ClientPresenceOrderingDecision::RejectStaleTimestamp
        }
    } else if next_generation == prev_gen {
        if next_timestamp_ms > prev_ts {
            ClientPresenceOrderingDecision::Accept
        } else {
            ClientPresenceOrderingDecision::RejectStaleTimestamp
        }
    } else {
        // next_generation < prev_gen: guard against delayed UDP packets while permitting
        // legitimate client restart / storage loss once signed time advances >= 15s.
        if next_timestamp_ms.saturating_sub(prev_ts) >= CLIENT_PRESENCE_GENERATION_RESET_GRACE_MS {
            ClientPresenceOrderingDecision::Accept
        } else {
            ClientPresenceOrderingDecision::RejectStaleGeneration
        }
    }
}

/// Declares whether a client presence datagram is serverless (no HTTP listener) or exposes an API endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ClientPresenceMode {
    #[serde(rename = "serverless_client")]
    ServerlessClient,
    #[serde(rename = "endpoint_client")]
    EndpointClient,
}

impl ClientPresenceMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ServerlessClient => "serverless_client",
            Self::EndpointClient => "endpoint_client",
        }
    }
}

/// Hardware/form-factor classification for ML-006 client presence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ClientPresenceDeviceType {
    #[serde(rename = "mobile")]
    Mobile,
    #[serde(rename = "desktop")]
    Desktop,
    #[serde(rename = "player")]
    Player,
}

impl ClientPresenceDeviceType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Mobile => "mobile",
            Self::Desktop => "desktop",
            Self::Player => "player",
        }
    }
}

/// Input profile for building a signed ML-006 `WhiskerClientPresence` payload.
#[derive(Debug, Clone)]
pub struct ClientPresenceProfile {
    pub device_id: String,
    pub name: String,
    pub device_type: ClientPresenceDeviceType,
    pub service: Service,
    pub roles: Vec<Role>,
    pub api_version: ApiVersion,
    pub version: String,
    pub ttl_seconds: u32,
    pub presence_generation: u64,
    pub presence_mode: ClientPresenceMode,
    pub capabilities: std::collections::BTreeMap<String, bool>,
    pub michi_home_id: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
}

/// Wire DTO for ML-006 signed client presence over Whisker UDP multicast (`224.0.0.167:53318`).
///
/// Allows serverless foreground clients (such as `michi-mobile`) to announce cryptographic
/// presence, roles, TTL, and presence generation WITHOUT inventing a fake HTTP `host`/`port`.
/// Grants ZERO Home membership, session trust, or permissions.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WhiskerClientPresence {
    #[serde(rename = "type")]
    pub kind: String,
    pub identity_scheme: String,
    pub michi_id: String,
    pub public_key: String,
    pub signature: String,
    pub device_id: String,
    pub name: String,
    pub device_type: ClientPresenceDeviceType,
    pub service: Service,
    pub roles: Vec<Role>,
    pub api_version: ApiVersion,
    pub version: String,
    pub timestamp_ms: i64,
    pub nonce: String,
    pub ttl_seconds: u32,
    pub presence_generation: u64,
    pub presence_mode: ClientPresenceMode,
    pub capabilities: std::collections::BTreeMap<String, bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub michi_home_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

impl WhiskerClientPresence {
    /// Parses a raw UDP datagram as an ML-006 `WhiskerClientPresence` if it fits within
    /// `MAX_CLIENT_PRESENCE_BYTES` and carries `"type": "client_presence"`.
    pub fn parse_raw(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > MAX_CLIENT_PRESENCE_BYTES {
            return None;
        }
        let parsed: Self = serde_json::from_slice(bytes).ok()?;
        if parsed.kind != "client_presence" {
            return None;
        }
        Some(parsed)
    }

    /// Returns true if this client explicitly advertises an HTTP API endpoint (`endpoint_client`).
    pub fn has_http_endpoint(&self) -> bool {
        self.presence_mode == ClientPresenceMode::EndpointClient
            && self.host.as_deref().is_some_and(|h| !h.is_empty())
            && self.port.is_some_and(|p| p >= 1)
    }
}

/// Optional bounded UDP multicast probe (`schemas/discovery-probe.schema.json`) that asks
/// ready Michi peers to emit their standard signed multicast Announce promptly.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WhiskerDiscoveryProbe {
    #[serde(rename = "type")]
    pub kind: String,
    pub api_version: String,
    pub nonce: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_filter: Option<Service>,
}

impl WhiskerDiscoveryProbe {
    /// Parses and validates a bounded Whisker discovery probe datagram (`<= 256 bytes`).
    pub fn parse_and_validate(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > MAX_DISCOVERY_PROBE_BYTES {
            return None;
        }
        let probe: Self = serde_json::from_slice(bytes).ok()?;
        if probe.kind != "discover" || probe.api_version != "v1" {
            return None;
        }
        if !(16..=64).contains(&probe.nonce.len())
            || !probe
                .nonce
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return None;
        }
        Some(probe)
    }
}

/// Allowed keys in normative `_michi-link._tcp.local.` DNS-SD TXT records.
/// Any key outside this allowlist (especially secrets such as tokens, passwords,
/// claim tokens, or private keys) is rejected fail-closed.
pub const ALLOWED_MDNS_TXT_KEYS: &[&str] = &[
    "identity_scheme",
    "michi_id",
    "public_key",
    "api_version",
    "service",
    "device_type",
    "version",
    "roles",
    "michi_home_id",
    "server_boot_id",
    "tls_ready",
    "tls_port",
    "capabilities",
];

/// Normative mDNS / DNS-SD TXT record payload (`schemas/mdns-txt-record.schema.json`).
///
/// Strictly public, non-secret discovery metadata. Clients MUST treat mDNS
/// observations as provisional until verified via `GET /api/v1/server/info`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MdnsTxtRecord {
    pub identity_scheme: String,
    pub michi_id: String,
    pub public_key: String,
    pub api_version: String,
    pub service: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_type: Option<String>,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roles: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub michi_home_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_boot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_ready: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<String>,
}

impl MdnsTxtRecord {
    /// Validates invariants (strict Base64URL lengths, BLAKE3 binding, zero secret keys)
    /// and emits ordered `(key, value)` TXT property pairs ready for `mdns-sd`.
    pub fn to_txt_properties(&self) -> Result<Vec<(String, String)>, IdentityError> {
        if self.identity_scheme != crate::IDENTITY_SCHEME_V1 {
            return Err(IdentityError::ContractViolation(
                ContractViolation::InvalidServiceProfile,
            ));
        }
        let derived = IdentityManager::derive_michi_id(&self.public_key)?;
        if derived.to_base64url() != self.michi_id {
            return Err(IdentityError::InvalidSignature(
                "mDNS TXT michi_id does not match BLAKE3(public_key)".to_string(),
            ));
        }
        let mut props = vec![
            ("identity_scheme".to_string(), self.identity_scheme.clone()),
            ("michi_id".to_string(), self.michi_id.clone()),
            ("public_key".to_string(), self.public_key.clone()),
            ("api_version".to_string(), self.api_version.clone()),
            ("service".to_string(), self.service.clone()),
            ("version".to_string(), self.version.clone()),
        ];
        if let Some(ref dt) = self.device_type {
            if !dt.trim().is_empty() {
                props.push(("device_type".to_string(), dt.clone()));
            }
        }
        if let Some(ref roles) = self.roles {
            if !roles.trim().is_empty() {
                props.push(("roles".to_string(), roles.clone()));
            }
        }
        if let Some(ref hid) = self.michi_home_id {
            if !hid.trim().is_empty() {
                props.push(("michi_home_id".to_string(), hid.clone()));
            }
        }
        if let Some(ref bid) = self.server_boot_id {
            if !bid.trim().is_empty() {
                props.push(("server_boot_id".to_string(), bid.clone()));
            }
        }
        if let Some(tls_ready) = self.tls_ready {
            props.push(("tls_ready".to_string(), tls_ready.to_string()));
        }
        if let Some(tls_port) = self.tls_port {
            if tls_port > 0 {
                props.push(("tls_port".to_string(), tls_port.to_string()));
            }
        }
        if let Some(ref caps) = self.capabilities {
            if !caps.trim().is_empty() {
                props.push(("capabilities".to_string(), caps.clone()));
            }
        }
        Self::validate_txt_keys(&props)?;
        Ok(props)
    }

    /// Ensures every TXT key is in the public allowlist (fail-closed against secret leakage).
    pub fn validate_txt_keys(props: &[(String, String)]) -> Result<(), IdentityError> {
        for (k, _) in props {
            if !ALLOWED_MDNS_TXT_KEYS.contains(&k.as_str()) {
                return Err(IdentityError::ContractViolation(
                    ContractViolation::InvalidServiceProfile,
                ));
            }
        }
        Ok(())
    }
}
/// Per-subscriber queue capacity of the in-process fan-out.
pub const SUBSCRIBER_QUEUE_CAPACITY: usize = 256;

/// Peer discovered on the network.
#[derive(Debug, Clone)]
pub struct DiscoveredPeer {
    pub announce: Announce,
    pub trust: TrustLevel,
    pub last_seen: chrono::DateTime<chrono::Utc>,
}

// ---------------------------------------------------------------------------
// Real fan-out broadcast (no shared single queue).
//
// Every subscriber owns an independent bounded queue. `send` delivers a clone
// to every LIVE subscriber; a dropped subscriber is removed lazily. A slow
// subscriber never blocks fast ones: its queue overflows by dropping the
// OLDEST item (each queue is capacity-bounded).
// ---------------------------------------------------------------------------

struct SubInner<T> {
    queue: Mutex<VecDeque<T>>,
    capacity: usize,
}

struct BroadcastState<T> {
    next_id: u64,
    capacity: usize,
    subscribers: HashMap<u64, Weak<SubInner<T>>>,
}

/// Multi-subscriber fan-out sender.
pub struct FanOut<T> {
    state: Arc<Mutex<BroadcastState<T>>>,
}

/// Independent subscriber queue handle.
pub struct Subscriber<T> {
    id: u64,
    inner: Arc<SubInner<T>>,
    state: Arc<Mutex<BroadcastState<T>>>,
}

impl<T> FanOut<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(BroadcastState {
                next_id: 0,
                capacity,
                subscribers: HashMap::new(),
            })),
        }
    }

    pub fn subscribe(&self) -> Subscriber<T> {
        let mut state = self.state.lock().unwrap();
        let id = state.next_id;
        state.next_id += 1;
        let inner = Arc::new(SubInner {
            queue: Mutex::new(VecDeque::new()),
            capacity: state.capacity,
        });
        state.subscribers.insert(id, Arc::downgrade(&inner));
        Subscriber {
            id,
            inner,
            state: self.state.clone(),
        }
    }

    /// Delivers one clone to every live subscriber. Dropped subscribers are
    /// removed; a full queue drops its OLDEST item (overflow policy).
    pub fn send(&self, item: T)
    where
        T: Clone,
    {
        let mut state = self.state.lock().unwrap();
        let mut dead = Vec::new();
        for (id, weak) in state.subscribers.iter() {
            match weak.upgrade() {
                Some(inner) => {
                    let mut queue = inner.queue.lock().unwrap();
                    if queue.len() >= inner.capacity {
                        queue.pop_front();
                    }
                    queue.push_back(item.clone());
                }
                None => dead.push(*id),
            }
        }
        for id in dead {
            state.subscribers.remove(&id);
        }
    }

    /// Number of live subscribers (diagnostics).
    pub fn subscriber_count(&self) -> usize {
        self.state.lock().unwrap().subscribers.len()
    }
}

impl<T: Clone> Subscriber<T> {
    /// Pops the oldest item; `None` when the queue is empty.
    pub fn try_recv(&self) -> Option<T> {
        self.inner.queue.lock().unwrap().pop_front()
    }

    pub fn len(&self) -> usize {
        self.inner.queue.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<T> Drop for Subscriber<T> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.subscribers.remove(&self.id);
        }
    }
}

// ---------------------------------------------------------------------------

/// Bounded replay cache keyed by announced identity and nonce.
#[derive(Debug, Default)]
struct ReplayCache {
    seen: Mutex<VecDeque<(String, String, i64)>>,
}

impl ReplayCache {
    const CAPACITY: usize = 8192;

    /// Returns true when the (michi_id, nonce) pair is a replay.
    fn is_replay(&self, michi_id: &str, nonce: &str, ts_ms: i64, now_ms: i64) -> bool {
        let mut seen = self.seen.lock().unwrap();
        while let Some(front) = seen.front() {
            if now_ms - front.2 > TIMESTAMP_WINDOW_MS {
                seen.pop_front();
            } else {
                break;
            }
        }
        let replay = seen.iter().any(|(id, n, _)| id == michi_id && n == nonce);
        if !replay {
            seen.push_back((michi_id.to_string(), nonce.to_string(), ts_ms));
            while seen.len() > Self::CAPACITY {
                seen.pop_front();
            }
        }
        replay
    }
}

/// Discovery engine (in-memory fan-out; network I/O lives in consumers).
pub struct DiscoveryEngine {
    identity: Arc<IdentityManager>,
    tx: FanOut<DiscoveredPeer>,
    replay: ReplayCache,
}

impl DiscoveryEngine {
    pub fn new(identity: Arc<IdentityManager>) -> Self {
        Self {
            identity,
            tx: FanOut::new(SUBSCRIBER_QUEUE_CAPACITY),
            replay: ReplayCache::default(),
        }
    }

    /// Validates the canonical per-service announce profile.
    pub fn validate_profile(profile: &AnnounceProfile) -> Result<(), IdentityError> {
        if profile.roles.is_empty() {
            return Err(IdentityError::ContractViolation(
                ContractViolation::InvalidRoleProfile,
            ));
        }
        if profile.features.is_empty() {
            return Err(IdentityError::ContractViolation(
                ContractViolation::InvalidServiceProfile,
            ));
        }
        match profile.service {
            Service::MusicPlayer | Service::MicroServer | Service::Mobile => {
                if profile.api_version != ApiVersion::V1 {
                    return Err(IdentityError::ContractViolation(
                        ContractViolation::InvalidApiVersionProfile,
                    ));
                }
            }
            Service::StreamStandard | Service::StreamHiFi => {
                if profile.api_version != ApiVersion::V1Lite {
                    return Err(IdentityError::ContractViolation(
                        ContractViolation::InvalidApiVersionProfile,
                    ));
                }
            }
        }
        let allowed: &[Role] = match profile.service {
            Service::MusicPlayer => &[Role::DesktopPlayer, Role::LibraryMaster, Role::SyncHost],
            Service::MicroServer => &[Role::MusicServer, Role::LibraryHost, Role::PlaybackHost],
            Service::Mobile => &[Role::MobilePlayer, Role::RemoteController, Role::SyncClient],
            Service::StreamStandard | Service::StreamHiFi => &[Role::AudioReceiver],
        };
        // Stream receivers must declare exactly [audio_receiver].
        if matches!(
            profile.service,
            Service::StreamStandard | Service::StreamHiFi
        ) && profile.roles != vec![Role::AudioReceiver]
        {
            return Err(IdentityError::ContractViolation(
                ContractViolation::InvalidRoleProfile,
            ));
        }
        for role in &profile.roles {
            if !allowed.contains(role) {
                return Err(IdentityError::ContractViolation(
                    ContractViolation::InvalidRoleProfile,
                ));
            }
        }
        Ok(())
    }

    /// Builds a fully signed announce for the given service profile.
    ///
    /// `device_id` comes from the profile and must be a stable identifier
    /// persisted across restarts; it is never regenerated per announce.
    pub fn build_signed_announce(
        &self,
        profile: &AnnounceProfile,
    ) -> Result<Announce, IdentityError> {
        Self::validate_profile(profile)?;
        let now_ms = Self::now_ms();
        let nonce: [u8; 16] = rand::random();
        let michi_id = self.identity.michi_id().to_base64url();
        let public_key = self.identity.public_key_base64url();

        let mut announce = Announce {
            device_id: profile.device_id.clone(),
            name: profile.name.clone(),
            service: profile.service,
            roles: profile.roles.clone(),
            api_version: profile.api_version,
            host: profile.host.clone(),
            port: profile.port,
            features: profile.features.clone(),
            michi_id: Some(michi_id),
            public_key: Some(public_key),
            signature: None,
            timestamp_ms: Some(now_ms),
            nonce: Some(crate::types::encode_base64url(&nonce)),
            michi_home_id: profile.michi_home_id.clone(),
            membership_fingerprint: profile.membership_fingerprint.clone(),
        };
        let canonical = Self::canonical_bytes(&announce);
        let (sig, _) = self.identity.sign_base64url(&canonical);
        announce.signature = Some(sig);
        Ok(announce)
    }

    /// Verifies an announce.
    ///
    /// `source` is the datagram origin when available; a mismatching explicit
    /// IP host marks the announce `Invalid`.
    pub fn verify_announce(
        &self,
        announce: &Announce,
        source: Option<SocketAddr>,
    ) -> Result<TrustLevel, IdentityError> {
        self.verify_announce_at(announce, source, Self::now_ms())
    }

    /// Same as `verify_announce` with an injectable clock (tests).
    pub fn verify_announce_at(
        &self,
        announce: &Announce,
        source: Option<SocketAddr>,
        now_ms: i64,
    ) -> Result<TrustLevel, IdentityError> {
        if !announce.is_signed() {
            if announce.is_partially_signed() {
                return Ok(TrustLevel::Invalid);
            }
            return Ok(TrustLevel::Untrusted(announce.device_id.clone()));
        }

        let michi_id = announce.michi_id.as_deref().unwrap_or_default();
        let public_key = announce.public_key.as_deref().unwrap_or_default();
        let signature = announce.signature.as_deref().unwrap_or_default();
        let timestamp_ms = announce.timestamp_ms.unwrap_or_default();
        let nonce = announce.nonce.as_deref().unwrap_or_default();

        // 1. Ed25519 signature over the canonical payload.
        let canonical = Self::canonical_bytes(announce);
        let valid = IdentityManager::verify(&canonical, signature, public_key)?;
        if !valid {
            return Ok(TrustLevel::Invalid);
        }

        // 2. michi_id must derive from the announced public key.
        let derived = IdentityManager::derive_michi_id(public_key)?;
        if derived.to_base64url() != michi_id {
            return Ok(TrustLevel::Invalid);
        }

        // 3. Timestamp window: not expired, not excessively in the future.
        let delta = now_ms - timestamp_ms;
        if delta.abs() > TIMESTAMP_WINDOW_MS {
            return Err(IdentityError::TimestampOutOfWindow);
        }

        // 4. Replay protection: a nonce is accepted once per identity.
        if self.replay.is_replay(michi_id, nonce, timestamp_ms, now_ms) {
            return Err(IdentityError::ReplayDetected);
        }

        // 5. Host coherence: an explicit IP host must match the datagram source.
        if let Some(src) = source {
            if let Ok(ip) = IpAddr::from_str(announce.host.as_str()) {
                if ip != src.ip() {
                    return Ok(TrustLevel::Invalid);
                }
            }
        }

        Ok(TrustLevel::Verified(michi_id.to_string()))
    }

    /// Canonical deterministic serialization.
    ///
    /// Serializes every functional field (device_id, name, service, roles,
    /// api_version, host, port, features, michi_id, public_key, timestamp_ms,
    /// nonce) as a JSON object with lexicographically ordered keys. The same
    /// logical announce always produces the same bytes.
    pub fn canonical_bytes(announce: &Announce) -> Vec<u8> {
        let mut map = Map::new();
        map.insert(
            "api_version".into(),
            Value::String(announce.api_version.as_str().into()),
        );
        map.insert(
            "device_id".into(),
            Value::String(announce.device_id.clone()),
        );
        map.insert(
            "features".into(),
            serde_json::to_value(&announce.features).unwrap_or(Value::Null),
        );
        map.insert("host".into(), Value::String(announce.host.clone()));
        if let Some(mf) = &announce.membership_fingerprint {
            map.insert("membership_fingerprint".into(), Value::String(mf.clone()));
        }
        if let Some(home_id) = &announce.michi_home_id {
            map.insert("michi_home_id".into(), Value::String(home_id.clone()));
        }
        if let Some(michi_id) = &announce.michi_id {
            map.insert("michi_id".into(), Value::String(michi_id.clone()));
        }
        map.insert("name".into(), Value::String(announce.name.clone()));
        if let Some(nonce) = &announce.nonce {
            map.insert("nonce".into(), Value::String(nonce.clone()));
        }
        map.insert("port".into(), Value::Number(announce.port.into()));
        if let Some(pk) = &announce.public_key {
            map.insert("public_key".into(), Value::String(pk.clone()));
        }
        map.insert(
            "roles".into(),
            Value::Array(
                announce
                    .roles
                    .iter()
                    .map(|r| Value::String(r.as_str().into()))
                    .collect(),
            ),
        );
        map.insert(
            "service".into(),
            Value::String(announce.service.as_str().into()),
        );
        if let Some(ts) = announce.timestamp_ms {
            map.insert("timestamp_ms".into(), Value::Number(ts.into()));
        }
        serde_json::to_vec(&map).unwrap_or_default()
    }

    /// Validates ML-006 client presence profile invariants (roles, service, mode, TTL,
    /// generation, capabilities without secret keys, conditional host/port).
    pub fn validate_client_presence_profile(
        profile: &ClientPresenceProfile,
    ) -> Result<(), IdentityError> {
        Self::validate_client_presence_fields(
            &profile.device_id,
            &profile.name,
            profile.device_type,
            profile.service,
            &profile.roles,
            profile.api_version,
            &profile.version,
            profile.ttl_seconds,
            profile.presence_generation,
            profile.presence_mode,
            &profile.capabilities,
            profile.michi_home_id.as_deref(),
            profile.host.as_deref(),
            profile.port,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_client_presence_fields(
        device_id: &str,
        name: &str,
        device_type: ClientPresenceDeviceType,
        service: Service,
        roles: &[Role],
        api_version: ApiVersion,
        version: &str,
        ttl_seconds: u32,
        presence_generation: u64,
        presence_mode: ClientPresenceMode,
        capabilities: &std::collections::BTreeMap<String, bool>,
        michi_home_id: Option<&str>,
        host: Option<&str>,
        port: Option<u16>,
    ) -> Result<(), IdentityError> {
        if device_id.is_empty()
            || device_id.len() > 64
            || !device_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(IdentityError::ContractViolation(
                ContractViolation::InvalidServiceProfile,
            ));
        }
        if name.is_empty() || name.len() > 128 {
            return Err(IdentityError::ContractViolation(
                ContractViolation::InvalidServiceProfile,
            ));
        }
        if version.is_empty()
            || version.len() > 64
            || !version.bytes().all(|b| {
                b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'+' || b == b'-'
            })
        {
            return Err(IdentityError::ContractViolation(
                ContractViolation::InvalidServiceProfile,
            ));
        }
        if api_version != ApiVersion::V1 {
            return Err(IdentityError::ContractViolation(
                ContractViolation::InvalidApiVersionProfile,
            ));
        }
        if !(CLIENT_PRESENCE_TTL_MIN_SECS..=CLIENT_PRESENCE_TTL_MAX_SECS).contains(&ttl_seconds) {
            return Err(IdentityError::ContractViolation(
                ContractViolation::InvalidServiceProfile,
            ));
        }
        if presence_generation == 0 {
            return Err(IdentityError::ContractViolation(
                ContractViolation::InvalidServiceProfile,
            ));
        }
        if roles.is_empty() {
            return Err(IdentityError::ContractViolation(
                ContractViolation::InvalidRoleProfile,
            ));
        }
        // Reject duplicate roles or forbidden audio_receiver role.
        let mut seen_roles = std::collections::HashSet::new();
        for r in roles {
            if !seen_roles.insert(*r) || *r == Role::AudioReceiver {
                return Err(IdentityError::ContractViolation(
                    ContractViolation::InvalidRoleProfile,
                ));
            }
        }
        match service {
            Service::Mobile => {
                if device_type != ClientPresenceDeviceType::Mobile {
                    return Err(IdentityError::ContractViolation(
                        ContractViolation::InvalidServiceProfile,
                    ));
                }
                let allowed = [Role::MobilePlayer, Role::RemoteController, Role::SyncClient];
                if roles.iter().any(|r| !allowed.contains(r)) {
                    return Err(IdentityError::ContractViolation(
                        ContractViolation::InvalidRoleProfile,
                    ));
                }
            }
            Service::MusicPlayer => {
                if !matches!(
                    device_type,
                    ClientPresenceDeviceType::Desktop | ClientPresenceDeviceType::Player
                ) {
                    return Err(IdentityError::ContractViolation(
                        ContractViolation::InvalidServiceProfile,
                    ));
                }
                let allowed = [
                    Role::DesktopPlayer,
                    Role::LibraryMaster,
                    Role::SyncHost,
                    Role::RemoteController,
                ];
                if roles.iter().any(|r| !allowed.contains(r)) {
                    return Err(IdentityError::ContractViolation(
                        ContractViolation::InvalidRoleProfile,
                    ));
                }
            }
            // Servers and Stream receivers MUST use discovery-announce.schema.json.
            Service::MicroServer | Service::StreamStandard | Service::StreamHiFi => {
                return Err(IdentityError::ContractViolation(
                    ContractViolation::InvalidServiceProfile,
                ));
            }
        }
        if capabilities.is_empty() || capabilities.len() > 32 {
            return Err(IdentityError::ContractViolation(
                ContractViolation::InvalidServiceProfile,
            ));
        }
        for key in capabilities.keys() {
            if key.is_empty()
                || key.len() > 64
                || !key.as_bytes()[0].is_ascii_lowercase()
                || !key.bytes().all(|b| {
                    b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || b == b'_'
                        || b == b'.'
                        || b == b'-'
                })
            {
                return Err(IdentityError::ContractViolation(
                    ContractViolation::InvalidServiceProfile,
                ));
            }
            for forbidden in ["token", "secret", "password", "private_key", "claim"] {
                if key.contains(forbidden) {
                    return Err(IdentityError::ContractViolation(
                        ContractViolation::InvalidServiceProfile,
                    ));
                }
            }
        }
        if let Some(hid) = michi_home_id {
            if hid.len() != 43 || crate::types::decode_base64url_strict(hid).is_err() {
                return Err(IdentityError::ContractViolation(
                    ContractViolation::InvalidServiceProfile,
                ));
            }
        }
        match presence_mode {
            ClientPresenceMode::ServerlessClient => {
                if host.is_some() || port.is_some() {
                    return Err(IdentityError::ContractViolation(
                        ContractViolation::InvalidServiceProfile,
                    ));
                }
            }
            ClientPresenceMode::EndpointClient => match (host, port) {
                (Some(h), Some(p)) if !h.is_empty() && h.len() <= 255 && p >= 1 => {}
                _ => {
                    return Err(IdentityError::ContractViolation(
                        ContractViolation::InvalidServiceProfile,
                    ));
                }
            },
        }
        Ok(())
    }

    /// Canonical deterministic bytes signed by Ed25519 for ML-006 `WhiskerClientPresence`:
    /// `"michi-link-client-presence-v1\n" || compact_sorted_json(all fields except signature)`.
    pub fn canonical_client_presence_bytes(presence: &WhiskerClientPresence) -> Vec<u8> {
        let mut map = Map::new();
        map.insert(
            "api_version".into(),
            Value::String(presence.api_version.as_str().into()),
        );
        map.insert(
            "capabilities".into(),
            serde_json::to_value(&presence.capabilities).unwrap_or(Value::Null),
        );
        map.insert(
            "device_id".into(),
            Value::String(presence.device_id.clone()),
        );
        map.insert(
            "device_type".into(),
            Value::String(presence.device_type.as_str().into()),
        );
        if let Some(host) = &presence.host {
            map.insert("host".into(), Value::String(host.clone()));
        }
        map.insert(
            "identity_scheme".into(),
            Value::String(presence.identity_scheme.clone()),
        );
        if let Some(home_id) = &presence.michi_home_id {
            map.insert("michi_home_id".into(), Value::String(home_id.clone()));
        }
        map.insert("michi_id".into(), Value::String(presence.michi_id.clone()));
        map.insert("name".into(), Value::String(presence.name.clone()));
        map.insert("nonce".into(), Value::String(presence.nonce.clone()));
        if let Some(port) = presence.port {
            map.insert("port".into(), Value::Number(port.into()));
        }
        map.insert(
            "presence_generation".into(),
            Value::Number(presence.presence_generation.into()),
        );
        map.insert(
            "presence_mode".into(),
            Value::String(presence.presence_mode.as_str().into()),
        );
        map.insert(
            "public_key".into(),
            Value::String(presence.public_key.clone()),
        );
        map.insert(
            "roles".into(),
            Value::Array(
                presence
                    .roles
                    .iter()
                    .map(|r| Value::String(r.as_str().into()))
                    .collect(),
            ),
        );
        map.insert(
            "service".into(),
            Value::String(presence.service.as_str().into()),
        );
        map.insert(
            "timestamp_ms".into(),
            Value::Number(presence.timestamp_ms.into()),
        );
        map.insert(
            "ttl_seconds".into(),
            Value::Number(presence.ttl_seconds.into()),
        );
        map.insert("type".into(), Value::String(presence.kind.clone()));
        map.insert("version".into(), Value::String(presence.version.clone()));

        let mut out = Vec::with_capacity(CLIENT_PRESENCE_DOMAIN_V1.len() + 1 + 512);
        out.extend_from_slice(CLIENT_PRESENCE_DOMAIN_V1);
        out.push(b'\n');
        out.extend_from_slice(&serde_json::to_vec(&map).unwrap_or_default());
        out
    }

    /// Builds a signed ML-006 `WhiskerClientPresence` datagram with fresh timestamp and random nonce.
    pub fn build_signed_client_presence(
        &self,
        profile: &ClientPresenceProfile,
    ) -> Result<WhiskerClientPresence, IdentityError> {
        let now_ms = Self::now_ms();
        let nonce_bytes: [u8; 16] = rand::random();
        let nonce = crate::types::encode_base64url(&nonce_bytes);
        self.build_signed_client_presence_with_params(profile, now_ms, nonce)
    }

    /// Deterministic builder for golden vectors and repeatable tests.
    pub fn build_signed_client_presence_with_params(
        &self,
        profile: &ClientPresenceProfile,
        timestamp_ms: i64,
        nonce: String,
    ) -> Result<WhiskerClientPresence, IdentityError> {
        Self::validate_client_presence_profile(profile)?;
        if timestamp_ms < 0
            || !(22..=64).contains(&nonce.len())
            || !nonce
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(IdentityError::ContractViolation(
                ContractViolation::InvalidServiceProfile,
            ));
        }

        let mut presence = WhiskerClientPresence {
            kind: "client_presence".to_string(),
            identity_scheme: crate::IDENTITY_SCHEME_V1.to_string(),
            michi_id: self.identity.michi_id().to_base64url(),
            public_key: self.identity.public_key_base64url(),
            signature: String::new(),
            device_id: profile.device_id.clone(),
            name: profile.name.clone(),
            device_type: profile.device_type,
            service: profile.service,
            roles: profile.roles.clone(),
            api_version: profile.api_version,
            version: profile.version.clone(),
            timestamp_ms,
            nonce,
            ttl_seconds: profile.ttl_seconds,
            presence_generation: profile.presence_generation,
            presence_mode: profile.presence_mode,
            capabilities: profile.capabilities.clone(),
            michi_home_id: profile.michi_home_id.clone(),
            host: profile.host.clone(),
            port: profile.port,
        };
        let canonical = Self::canonical_client_presence_bytes(&presence);
        let (sig, _) = self.identity.sign_base64url(&canonical);
        presence.signature = sig;
        Ok(presence)
    }

    /// Verifies an incoming ML-006 `WhiskerClientPresence` payload.
    pub fn verify_client_presence(
        &self,
        presence: &WhiskerClientPresence,
        source: Option<SocketAddr>,
    ) -> Result<TrustLevel, IdentityError> {
        self.verify_client_presence_at(presence, source, Self::now_ms())
    }

    /// Same as `verify_client_presence` with an injectable clock (tests).
    pub fn verify_client_presence_at(
        &self,
        presence: &WhiskerClientPresence,
        source: Option<SocketAddr>,
        now_ms: i64,
    ) -> Result<TrustLevel, IdentityError> {
        if presence.kind != "client_presence"
            || presence.identity_scheme != crate::IDENTITY_SCHEME_V1
        {
            return Ok(TrustLevel::Invalid);
        }
        if presence.timestamp_ms < 0
            || !(22..=64).contains(&presence.nonce.len())
            || !presence
                .nonce
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Ok(TrustLevel::Invalid);
        }
        Self::validate_client_presence_fields(
            &presence.device_id,
            &presence.name,
            presence.device_type,
            presence.service,
            &presence.roles,
            presence.api_version,
            &presence.version,
            presence.ttl_seconds,
            presence.presence_generation,
            presence.presence_mode,
            &presence.capabilities,
            presence.michi_home_id.as_deref(),
            presence.host.as_deref(),
            presence.port,
        )?;

        // 1. Ed25519 signature over domain-separated canonical bytes.
        let canonical = Self::canonical_client_presence_bytes(presence);
        let valid = IdentityManager::verify(&canonical, &presence.signature, &presence.public_key)?;
        if !valid {
            return Ok(TrustLevel::Invalid);
        }

        // 2. michi_id must derive from public_key via BLAKE3.
        let derived = IdentityManager::derive_michi_id(&presence.public_key)?;
        if derived.to_base64url() != presence.michi_id {
            return Ok(TrustLevel::Invalid);
        }

        // 3. Timestamp freshness window (±90s).
        let delta = now_ms - presence.timestamp_ms;
        if delta.abs() > TIMESTAMP_WINDOW_MS {
            return Err(IdentityError::TimestampOutOfWindow);
        }

        // 4. Replay protection keyed by (michi_id, nonce).
        if self.replay.is_replay(
            &presence.michi_id,
            &presence.nonce,
            presence.timestamp_ms,
            now_ms,
        ) {
            return Err(IdentityError::ReplayDetected);
        }

        // 5. Source IP binding when an explicit API endpoint is advertised (endpoint_client).
        if presence.presence_mode == ClientPresenceMode::EndpointClient {
            if let (Some(src), Some(host)) = (source, presence.host.as_deref()) {
                if let Ok(ip) = IpAddr::from_str(host) {
                    if ip != src.ip() {
                        return Ok(TrustLevel::Invalid);
                    }
                }
            }
        }

        Ok(TrustLevel::Verified(presence.michi_id.clone()))
    }

    /// Returns a subscriber for discovered peers (independent queue).
    pub fn subscribe(&self) -> Subscriber<DiscoveredPeer> {
        self.tx.subscribe()
    }

    /// Live subscriber count (diagnostics).
    pub fn subscriber_count(&self) -> usize {
        self.tx.subscriber_count()
    }

    /// Simulates the reception of an announce (for tests without network).
    pub fn ingest_announce(
        &self,
        announce: Announce,
        source: Option<SocketAddr>,
    ) -> Result<TrustLevel, IdentityError> {
        let trust = self.verify_announce(&announce, source)?;
        let peer = DiscoveredPeer {
            announce,
            trust: trust.clone(),
            last_seen: chrono::Utc::now(),
        };
        self.tx.send(peer);
        Ok(trust)
    }

    pub fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::IdentityManager;
    use crate::types::encode_base64url;
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    const DEVICE_ID: &str = "stable-device-01";

    fn identity(name: &str) -> Arc<IdentityManager> {
        let dir = TempDir::new().unwrap();
        Arc::new(IdentityManager::generate(dir.path(), name, "test-password").unwrap())
    }

    fn features() -> BTreeMap<String, bool> {
        let mut f = BTreeMap::new();
        f.insert("library".to_string(), true);
        f.insert("events".to_string(), false);
        f
    }

    fn player_profile() -> AnnounceProfile {
        AnnounceProfile {
            device_id: DEVICE_ID.into(),
            name: "Player".into(),
            service: Service::MusicPlayer,
            api_version: ApiVersion::V1,
            roles: vec![Role::DesktopPlayer, Role::LibraryMaster],
            host: "192.168.1.10".into(),
            port: 8400,
            features: features(),
            michi_home_id: None,
            membership_fingerprint: None,
        }
    }

    fn micro_profile() -> AnnounceProfile {
        AnnounceProfile {
            device_id: "micro-01".into(),
            name: "Micro Server".into(),
            service: Service::MicroServer,
            api_version: ApiVersion::V1,
            roles: vec![Role::MusicServer, Role::LibraryHost],
            host: "192.168.1.20".into(),
            port: 8500,
            features: features(),
            michi_home_id: None,
            membership_fingerprint: None,
        }
    }

    fn mobile_profile() -> AnnounceProfile {
        AnnounceProfile {
            device_id: "mobile-01".into(),
            name: "Mobile".into(),
            service: Service::Mobile,
            api_version: ApiVersion::V1,
            roles: vec![Role::MobilePlayer, Role::RemoteController],
            host: "192.168.1.30".into(),
            port: 8400,
            features: features(),
            michi_home_id: None,
            membership_fingerprint: None,
        }
    }

    fn stream_profile(hifi: bool) -> AnnounceProfile {
        AnnounceProfile {
            device_id: "stream-01".into(),
            name: if hifi {
                "Stream Hi-Fi"
            } else {
                "Stream Standard"
            }
            .into(),
            service: if hifi {
                Service::StreamHiFi
            } else {
                Service::StreamStandard
            },
            api_version: ApiVersion::V1Lite,
            roles: vec![Role::AudioReceiver],
            host: "192.168.1.40".into(),
            port: 8600,
            features: {
                let mut f = BTreeMap::new();
                f.insert("session".to_string(), true);
                f.insert("volume".to_string(), true);
                f
            },
            michi_home_id: None,
            membership_fingerprint: None,
        }
    }

    /// Signs an announce over a fully specified payload (custom ts/nonce).
    fn signed_announce_at(identity: &IdentityManager, ts_ms: i64, nonce: &str) -> Announce {
        let mut a = Announce {
            device_id: DEVICE_ID.to_string(),
            name: identity.device_name().to_string(),
            service: Service::MusicPlayer,
            roles: vec![Role::DesktopPlayer],
            api_version: ApiVersion::V1,
            host: "192.168.1.10".into(),
            port: 8400,
            features: features(),
            michi_id: Some(identity.michi_id().to_base64url()),
            public_key: Some(identity.public_key_base64url()),
            signature: None,
            timestamp_ms: Some(ts_ms),
            nonce: Some(nonce.to_string()),
            michi_home_id: None,
            membership_fingerprint: None,
        };
        let canonical = DiscoveryEngine::canonical_bytes(&a);
        let (sig, _) = identity.sign_base64url(&canonical);
        a.signature = Some(sig);
        a
    }

    // --- Service profiles ---

    #[test]
    fn test_player_announce_profile() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let a = engine.build_signed_announce(&player_profile()).unwrap();
        assert_eq!(a.service, Service::MusicPlayer);
        assert_eq!(a.api_version, ApiVersion::V1);
        assert!(matches!(
            engine.verify_announce(&a, None).unwrap(),
            TrustLevel::Verified(_)
        ));
    }

    #[test]
    fn test_micro_announce_profile() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let a = engine.build_signed_announce(&micro_profile()).unwrap();
        assert_eq!(a.service, Service::MicroServer);
        assert!(matches!(
            engine.verify_announce(&a, None).unwrap(),
            TrustLevel::Verified(_)
        ));
    }

    #[test]
    fn test_mobile_announce_profile() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let a = engine.build_signed_announce(&mobile_profile()).unwrap();
        assert_eq!(a.service, Service::Mobile);
        assert!(matches!(
            engine.verify_announce(&a, None).unwrap(),
            TrustLevel::Verified(_)
        ));
    }

    #[test]
    fn test_stream_standard_profile() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let a = engine
            .build_signed_announce(&stream_profile(false))
            .unwrap();
        assert_eq!(a.service, Service::StreamStandard);
        assert_eq!(a.api_version, ApiVersion::V1Lite);
        assert_eq!(a.roles, vec![Role::AudioReceiver]);
        assert!(matches!(
            engine.verify_announce(&a, None).unwrap(),
            TrustLevel::Verified(_)
        ));
    }

    #[test]
    fn test_stream_hifi_profile() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let a = engine.build_signed_announce(&stream_profile(true)).unwrap();
        assert_eq!(a.service, Service::StreamHiFi);
        assert_eq!(a.api_version, ApiVersion::V1Lite);
        assert!(matches!(
            engine.verify_announce(&a, None).unwrap(),
            TrustLevel::Verified(_)
        ));
    }

    #[test]
    fn test_reject_player_v1_lite() {
        let mut p = player_profile();
        p.api_version = ApiVersion::V1Lite;
        let err = DiscoveryEngine::validate_profile(&p).unwrap_err();
        assert!(
            matches!(
                err,
                IdentityError::ContractViolation(ContractViolation::InvalidApiVersionProfile)
            ),
            "got {:?}",
            err
        );
    }

    #[test]
    fn test_reject_stream_v1() {
        let mut p = stream_profile(false);
        p.api_version = ApiVersion::V1;
        let err = DiscoveryEngine::validate_profile(&p).unwrap_err();
        assert!(
            matches!(
                err,
                IdentityError::ContractViolation(ContractViolation::InvalidApiVersionProfile)
            ),
            "got {:?}",
            err
        );
    }

    #[test]
    fn test_reject_invalid_roles() {
        // Mobile cannot be an audio_receiver.
        let mut p = mobile_profile();
        p.roles = vec![Role::AudioReceiver];
        let err = DiscoveryEngine::validate_profile(&p).unwrap_err();
        assert!(
            matches!(
                err,
                IdentityError::ContractViolation(ContractViolation::InvalidRoleProfile)
            ),
            "got {:?}",
            err
        );

        // Micro cannot carry receiver roles.
        let mut p = micro_profile();
        p.roles = vec![Role::MusicServer, Role::AudioReceiver];
        assert!(DiscoveryEngine::validate_profile(&p).is_err());

        // Stream must be exactly [audio_receiver].
        let mut p = stream_profile(true);
        p.roles = vec![Role::AudioReceiver, Role::DesktopPlayer];
        assert!(DiscoveryEngine::validate_profile(&p).is_err());

        // Empty roles are rejected.
        let mut p = player_profile();
        p.roles = vec![];
        assert!(DiscoveryEngine::validate_profile(&p).is_err());

        // Empty features are rejected.
        let mut p = player_profile();
        p.features = BTreeMap::new();
        assert!(DiscoveryEngine::validate_profile(&p).is_err());
    }

    #[test]
    fn test_every_profile_validates_discovery_schema_shape() {
        // Structural contract checks (schema validation happens in JS):
        // canonical bytes must serialize all profiles identically by keys.
        let engine = DiscoveryEngine::new(identity("alice"));
        for profile in [
            player_profile(),
            micro_profile(),
            mobile_profile(),
            stream_profile(false),
            stream_profile(true),
        ] {
            let a = engine.build_signed_announce(&profile).unwrap();
            let json: Value =
                serde_json::from_slice(&DiscoveryEngine::canonical_bytes(&a)).unwrap();
            assert_eq!(json["service"], profile.service.as_str());
            assert_eq!(json["api_version"], profile.api_version.as_str());
            assert!(json["features"].is_object());
            for (k, v) in json["features"].as_object().unwrap() {
                assert!(v.is_boolean(), "feature {} is not boolean", k);
            }
            // Wire fields must be strict base64url of the right length.
            // (signature is intentionally NOT part of the canonical payload.)
            let pk = json["public_key"].as_str().unwrap();
            assert_eq!(pk.len(), 43);
            let mid = json["michi_id"].as_str().unwrap();
            assert_eq!(mid.len(), 43);
            let sig = a.signature.as_ref().unwrap();
            assert_eq!(sig.len(), 86);
        }
    }

    // --- Signature verification pipeline ---

    #[test]
    fn test_canonical_bytes_deterministic() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let a = engine.build_signed_announce(&player_profile()).unwrap();
        let bytes_a = DiscoveryEngine::canonical_bytes(&a);
        let bytes_a2 = DiscoveryEngine::canonical_bytes(&a);
        assert_eq!(bytes_a, bytes_a2);
        let cloned = a.clone();
        assert_eq!(bytes_a, DiscoveryEngine::canonical_bytes(&cloned));
    }

    #[test]
    fn test_canonical_bytes_with_home_metadata() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let mut profile = player_profile();
        profile.michi_home_id = Some("HOME123456789012345678901234567890123456789".into());
        profile.membership_fingerprint = Some("FP123456789012345678901234567890123456789".into());
        let a = engine.build_signed_announce(&profile).unwrap();
        assert_eq!(a.michi_home_id, profile.michi_home_id);
        assert_eq!(a.membership_fingerprint, profile.membership_fingerprint);
        let bytes = DiscoveryEngine::canonical_bytes(&a);
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            json["michi_home_id"],
            "HOME123456789012345678901234567890123456789"
        );
        assert_eq!(
            json["membership_fingerprint"],
            "FP123456789012345678901234567890123456789"
        );
        let trust = engine.verify_announce(&a, None).unwrap();
        assert!(matches!(trust, TrustLevel::Verified(_)));
    }

    #[test]
    fn test_valid_signature_verified() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let a = engine.build_signed_announce(&player_profile()).unwrap();
        let trust = engine.verify_announce(&a, None).unwrap();
        assert!(matches!(trust, TrustLevel::Verified(id) if id == mgr.michi_id().to_base64url()));
    }

    #[test]
    fn test_invalid_signature() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let mut a = engine.build_signed_announce(&player_profile()).unwrap();
        let sig = a.signature.take().unwrap();
        let bytes = crate::types::decode_base64url_strict(&sig).unwrap();
        let mut mutated = bytes.clone();
        mutated[0] ^= 0x01;
        a.signature = Some(encode_base64url(&mutated));
        let trust = engine.verify_announce(&a, None).unwrap();
        assert_eq!(trust, TrustLevel::Invalid);
    }

    #[test]
    fn test_altered_payload_invalid() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let mut a = engine.build_signed_announce(&player_profile()).unwrap();
        a.port = 8500;
        let trust = engine.verify_announce(&a, None).unwrap();
        assert_eq!(trust, TrustLevel::Invalid);
    }

    #[test]
    fn test_altered_public_key_invalid() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let mut a = engine.build_signed_announce(&player_profile()).unwrap();
        a.public_key = Some("A".repeat(43));
        let trust = engine.verify_announce(&a, None).unwrap();
        assert_eq!(trust, TrustLevel::Invalid);
    }

    #[test]
    fn test_inconsistent_michi_id_invalid() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let mut a = engine.build_signed_announce(&player_profile()).unwrap();
        a.michi_id = Some("B".repeat(43));
        let trust = engine.verify_announce(&a, None).unwrap();
        assert_eq!(trust, TrustLevel::Invalid);
    }

    #[test]
    fn test_expired_timestamp_rejected() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let a = signed_announce_at(
            &mgr,
            DiscoveryEngine::now_ms() - TIMESTAMP_WINDOW_MS - 1,
            "expired-nonce-01",
        );
        let err = engine.verify_announce(&a, None).unwrap_err();
        assert!(
            matches!(err, IdentityError::TimestampOutOfWindow),
            "got {:?}",
            err
        );
    }

    #[test]
    fn test_future_timestamp_rejected() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let a = signed_announce_at(
            &mgr,
            // 5s margin: sign-to-verify latency must never pull the future
            // timestamp back inside the window (deterministic test).
            DiscoveryEngine::now_ms() + TIMESTAMP_WINDOW_MS + 5000,
            "future-nonce-01",
        );
        let err = engine.verify_announce(&a, None).unwrap_err();
        assert!(
            matches!(err, IdentityError::TimestampOutOfWindow),
            "got {:?}",
            err
        );
    }

    #[test]
    fn test_repeated_nonce_rejected() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let a = engine.build_signed_announce(&player_profile()).unwrap();
        assert!(matches!(
            engine.verify_announce(&a, None).unwrap(),
            TrustLevel::Verified(_)
        ));
        let err = engine.verify_announce(&a, None).unwrap_err();
        assert!(
            matches!(err, IdentityError::ReplayDetected),
            "got {:?}",
            err
        );
    }

    #[test]
    fn test_partially_signed_announce_invalid() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let mut a = engine.build_signed_announce(&player_profile()).unwrap();
        a.nonce = None;
        let trust = engine.verify_announce(&a, None).unwrap();
        assert_eq!(trust, TrustLevel::Invalid);
    }

    #[test]
    fn test_unsigned_announce_untrusted() {
        let engine = DiscoveryEngine::new(identity("bob"));
        let a = Announce {
            device_id: DEVICE_ID.to_string(),
            name: "Legacy Device".into(),
            service: Service::MusicPlayer,
            roles: vec![Role::DesktopPlayer],
            api_version: ApiVersion::V1,
            host: "192.168.1.20".into(),
            port: 8400,
            features: features(),
            michi_id: None,
            public_key: None,
            signature: None,
            timestamp_ms: None,
            nonce: None,
            michi_home_id: None,
            membership_fingerprint: None,
        };
        let trust = engine.verify_announce(&a, None).unwrap();
        assert!(matches!(trust, TrustLevel::Untrusted(_)));
    }

    #[test]
    fn test_host_coherence_mismatch_invalid() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let a = engine.build_signed_announce(&player_profile()).unwrap();
        let src: SocketAddr = "192.168.1.99:53318".parse().unwrap();
        let trust = engine.verify_announce(&a, Some(src)).unwrap();
        assert_eq!(trust, TrustLevel::Invalid);
    }

    #[test]
    fn test_host_coherence_match_verified() {
        let mgr = identity("alice");
        let engine = DiscoveryEngine::new(mgr.clone());
        let a = engine.build_signed_announce(&player_profile()).unwrap();
        let src: SocketAddr = "192.168.1.10:53318".parse().unwrap();
        let trust = engine.verify_announce(&a, Some(src)).unwrap();
        assert!(matches!(trust, TrustLevel::Verified(_)));
    }

    #[test]
    fn test_ingest_announce_verified() {
        let mgr = identity("carol");
        let engine = DiscoveryEngine::new(mgr.clone());
        let a = engine.build_signed_announce(&micro_profile()).unwrap();
        let trust = engine.ingest_announce(a, None).unwrap();
        assert!(matches!(trust, TrustLevel::Verified(_)));
    }

    #[test]
    fn test_constants_are_canonical() {
        assert_eq!(MULTICAST_GROUP, "224.0.0.167");
        assert_eq!(MULTICAST_PORT, 53318);
        assert_eq!(ANNOUNCE_INTERVAL.as_secs(), 30);
        assert_eq!(OFFLINE_TIMEOUT.as_secs(), 90);
        assert_eq!(MAX_ANNOUNCE_BYTES, 8192);
        assert_eq!(MDNS_SERVICE, "_michi-link._tcp.local");
    }

    // --- Fan-out broadcast ---

    #[test]
    fn test_two_subscribers_receive_same_announce() {
        let engine = DiscoveryEngine::new(identity("alice"));
        let a = engine.build_signed_announce(&player_profile()).unwrap();
        let sub1 = engine.subscribe();
        let sub2 = engine.subscribe();
        assert_eq!(engine.subscriber_count(), 2);

        engine.ingest_announce(a.clone(), None).unwrap();
        let peer1 = sub1.try_recv().expect("sub1 must receive the announce");
        let peer2 = sub2.try_recv().expect("sub2 must receive the announce");
        assert_eq!(peer1.announce.device_id, a.device_id);
        assert_eq!(peer2.announce.device_id, a.device_id);
        assert_eq!(peer1.trust, peer2.trust);
    }

    #[test]
    fn test_slow_subscriber_does_not_block_fast_subscriber() {
        let engine = DiscoveryEngine::new(identity("alice"));
        let _a = engine.build_signed_announce(&player_profile()).unwrap();
        let slow = engine.subscribe();
        let fast = engine.subscribe();

        for _ in 0..10 {
            // A fresh announce per ingest: the replay cache rejects repeats.
            let fresh = engine.build_signed_announce(&player_profile()).unwrap();
            engine.ingest_announce(fresh, None).unwrap();
        }
        // Fast subscriber drained everything; slow one is independent.
        assert_eq!(fast.len(), 10);
        assert_eq!(slow.len(), 10);
        fast.try_recv();
        assert_eq!(fast.len(), 9);
        assert_eq!(slow.len(), 10, "slow subscriber is not drained by fast");
    }

    #[test]
    fn test_subscriber_overflow_policy() {
        let engine = DiscoveryEngine::new(identity("alice"));
        let a = engine.build_signed_announce(&player_profile()).unwrap();
        // Create a subscriber with a tiny capacity via the raw fan-out.
        let fan: FanOut<DiscoveredPeer> = FanOut::new(2);
        let sub = fan.subscribe();
        for i in 0..5 {
            let peer = DiscoveredPeer {
                announce: a.clone(),
                trust: TrustLevel::Untrusted(format!("peer-{}", i)),
                last_seen: chrono::Utc::now(),
            };
            fan.send(peer);
        }
        // Overflow drops the OLDEST: only the last 2 remain.
        assert_eq!(sub.len(), 2);
        let first = sub.try_recv().unwrap();
        assert!(matches!(first.trust, TrustLevel::Untrusted(ref id) if id == "peer-3"));
    }

    #[test]
    fn test_dropped_subscriber_is_removed() {
        let fan: FanOut<DiscoveredPeer> = FanOut::new(8);
        let a = Announce {
            device_id: "x".into(),
            name: "n".into(),
            service: Service::MusicPlayer,
            roles: vec![Role::DesktopPlayer],
            api_version: ApiVersion::V1,
            host: "192.168.1.1".into(),
            port: 8400,
            features: features(),
            michi_id: None,
            public_key: None,
            signature: None,
            timestamp_ms: None,
            nonce: None,
            michi_home_id: None,
            membership_fingerprint: None,
        };
        let peer = DiscoveredPeer {
            announce: a,
            trust: TrustLevel::Untrusted("x".into()),
            last_seen: chrono::Utc::now(),
        };
        {
            let _sub = fan.subscribe();
            assert_eq!(fan.subscriber_count(), 1);
            fan.send(peer.clone());
        }
        // Dropped subscriber no longer counts and is removed on next send.
        fan.send(peer);
        assert_eq!(fan.subscriber_count(), 0);
    }

    #[test]
    fn test_mdns_txt_record_validates_blake3_and_rejects_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = IdentityManager::load_or_generate(dir.path(), "Micro", "pw").unwrap();
        let valid = MdnsTxtRecord {
            identity_scheme: crate::IDENTITY_SCHEME_V1.to_string(),
            michi_id: mgr.michi_id().to_base64url(),
            public_key: mgr.public_key_base64url(),
            api_version: "v1".to_string(),
            service: Service::MicroServer.as_str().to_string(),
            device_type: Some("server".to_string()),
            version: "1.0.0-rc.4".to_string(),
            roles: Some("music_server,library_host,playback_host".to_string()),
            michi_home_id: None,
            server_boot_id: Some("9f8e7d6c-5b4a-4321-89ab-cdef01234567".to_string()),
            tls_ready: Some(false),
            tls_port: None,
            capabilities: Some("library,playback,queue".to_string()),
        };
        let props = valid.to_txt_properties().expect("valid mDNS TXT record");
        assert!(props
            .iter()
            .any(|(k, v)| k == "michi_id" && v == &valid.michi_id));
        assert!(props.iter().any(|(k, v)| k == "tls_ready" && v == "false"));

        // Mismatched BLAKE3 michi_id must fail
        let mut forged = valid.clone();
        forged.michi_id = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string();
        assert!(forged.to_txt_properties().is_err());

        // Forbidden secret keys must fail closed
        for secret_key in ["token", "password", "claim_token", "private_key", "secret"] {
            let bad = vec![(secret_key.to_string(), "leaked".to_string())];
            assert!(
                MdnsTxtRecord::validate_txt_keys(&bad).is_err(),
                "must reject secret TXT key {secret_key}"
            );
        }
    }

    fn mobile_serverless_presence_profile() -> ClientPresenceProfile {
        let mut caps = BTreeMap::new();
        caps.insert("aircat_client".to_string(), true);
        caps.insert("foreground_only".to_string(), true);
        caps.insert("remote_control".to_string(), true);
        ClientPresenceProfile {
            device_id: "michi-mobile-pixel-01".to_string(),
            name: "Pixel Michi Mobile".to_string(),
            device_type: ClientPresenceDeviceType::Mobile,
            service: Service::Mobile,
            roles: vec![Role::MobilePlayer, Role::RemoteController, Role::SyncClient],
            api_version: ApiVersion::V1,
            version: "1.7.1".to_string(),
            ttl_seconds: 60,
            presence_generation: 1,
            presence_mode: ClientPresenceMode::ServerlessClient,
            capabilities: caps,
            michi_home_id: None,
            host: None,
            port: None,
        }
    }

    #[test]
    fn test_ml006_serverless_mobile_presence_sign_verify_and_security_guards() {
        let mobile_id = identity("mobile-a");
        let engine = DiscoveryEngine::new(mobile_id.clone());
        let verifier = DiscoveryEngine::new(identity("micro-server"));
        let now_ms: i64 = 1_785_974_884_586;

        let profile = mobile_serverless_presence_profile();
        let presence = engine
            .build_signed_client_presence_with_params(
                &profile,
                now_ms,
                "ml006_nonce_0123456789abcdef".to_string(),
            )
            .expect("valid serverless mobile presence");

        assert!(!presence.has_http_endpoint());
        assert!(presence.host.is_none());
        assert!(presence.port.is_none());

        let wire = serde_json::to_vec(&presence).unwrap();
        assert!(wire.len() <= MAX_CLIENT_PRESENCE_BYTES);
        let parsed = WhiskerClientPresence::parse_raw(&wire).expect("parse_raw valid");
        assert_eq!(parsed, presence);

        // Valid verification with arbitrary LAN UDP source IP (no host/port required)
        let src: SocketAddr = "192.168.1.77:54321".parse().unwrap();
        let trust = verifier
            .verify_client_presence_at(&parsed, Some(src), now_ms + 500)
            .expect("verify valid");
        assert_eq!(
            trust,
            TrustLevel::Verified(mobile_id.michi_id().to_base64url())
        );

        // Replay rejected
        let replay_err = verifier
            .verify_client_presence_at(&parsed, Some(src), now_ms + 1000)
            .unwrap_err();
        assert!(matches!(replay_err, IdentityError::ReplayDetected));

        // Tampered signature rejected
        let mut tampered = parsed.clone();
        tampered.name = "Spoofed Name".to_string();
        tampered.nonce = "ml006_nonce_tampered_0123456".to_string();
        assert_eq!(
            verifier
                .verify_client_presence_at(&tampered, Some(src), now_ms + 1000)
                .unwrap(),
            TrustLevel::Invalid
        );

        // Timestamp out of window rejected
        let stale = engine
            .build_signed_client_presence_with_params(
                &profile,
                now_ms - 120_000,
                "ml006_nonce_stale_0123456789".to_string(),
            )
            .unwrap();
        assert!(matches!(
            verifier.verify_client_presence_at(&stale, Some(src), now_ms),
            Err(IdentityError::TimestampOutOfWindow)
        ));

        // Serverless mobile MUST reject host/port
        let mut bad_serverless = profile.clone();
        bad_serverless.port = Some(9090);
        assert!(engine
            .build_signed_client_presence(&bad_serverless)
            .is_err());

        // Mobile MUST reject audio_receiver role
        let mut bad_role = profile.clone();
        bad_role.roles = vec![Role::AudioReceiver];
        assert!(engine.build_signed_client_presence(&bad_role).is_err());

        // Secret-like capability keys rejected
        let mut bad_cap = profile.clone();
        bad_cap.capabilities.insert("auth_token".to_string(), true);
        assert!(engine.build_signed_client_presence(&bad_cap).is_err());

        // TTL bounds & generation >= 1 enforced
        let mut bad_ttl = profile.clone();
        bad_ttl.ttl_seconds = 5;
        assert!(engine.build_signed_client_presence(&bad_ttl).is_err());
        let mut bad_gen = profile.clone();
        bad_gen.presence_generation = 0;
        assert!(engine.build_signed_client_presence(&bad_gen).is_err());

        // Endpoint client enforces host/port AND source IP binding
        let mut endpoint_prof = profile.clone();
        endpoint_prof.service = Service::MusicPlayer;
        endpoint_prof.device_type = ClientPresenceDeviceType::Desktop;
        endpoint_prof.roles = vec![Role::DesktopPlayer, Role::RemoteController];
        endpoint_prof.presence_mode = ClientPresenceMode::EndpointClient;
        endpoint_prof.host = Some("192.168.1.40".to_string());
        endpoint_prof.port = Some(8400);
        let ep = engine
            .build_signed_client_presence_with_params(
                &endpoint_prof,
                now_ms,
                "ml006_nonce_endpoint_0123456".to_string(),
            )
            .unwrap();
        assert!(ep.has_http_endpoint());
        let wrong_src: SocketAddr = "192.168.1.99:54321".parse().unwrap();
        assert_eq!(
            verifier
                .verify_client_presence_at(&ep, Some(wrong_src), now_ms + 100)
                .unwrap(),
            TrustLevel::Invalid,
            "endpoint_client must enforce source IP binding"
        );
        let ok_src: SocketAddr = "192.168.1.40:54321".parse().unwrap();
        let verifier2 = DiscoveryEngine::new(identity("micro-server-2"));
        assert_eq!(
            verifier2
                .verify_client_presence_at(&ep, Some(ok_src), now_ms + 100)
                .unwrap(),
            TrustLevel::Verified(mobile_id.michi_id().to_base64url())
        );
    }

    #[test]
    fn test_ml006_deterministic_golden_vector() {
        use ed25519_dalek::{Signer, SigningKey};

        let seed = [0x44u8; 32];
        let sk = SigningKey::from_bytes(&seed);
        let vk = sk.verifying_key();
        let pk_b64 = encode_base64url(&vk.to_bytes());
        let michi_id = crate::types::MichiId::from_public_key(&vk).to_base64url();

        let mut caps = BTreeMap::new();
        caps.insert("aircat_client".to_string(), true);
        caps.insert("foreground_only".to_string(), true);
        caps.insert("remote_control".to_string(), true);

        let mut presence = WhiskerClientPresence {
            kind: "client_presence".to_string(),
            identity_scheme: crate::IDENTITY_SCHEME_V1.to_string(),
            michi_id: michi_id.clone(),
            public_key: pk_b64.clone(),
            signature: String::new(),
            device_id: "michi-mobile-golden-01".to_string(),
            name: "Michi Mobile Golden".to_string(),
            device_type: ClientPresenceDeviceType::Mobile,
            service: Service::Mobile,
            roles: vec![Role::MobilePlayer, Role::RemoteController, Role::SyncClient],
            api_version: ApiVersion::V1,
            version: "1.7.1".to_string(),
            timestamp_ms: 1_785_974_884_586,
            nonce: "ml006_golden_nonce_0123456789".to_string(),
            ttl_seconds: 60,
            presence_generation: 1,
            presence_mode: ClientPresenceMode::ServerlessClient,
            capabilities: caps,
            michi_home_id: None,
            host: None,
            port: None,
        };
        let canonical = DiscoveryEngine::canonical_client_presence_bytes(&presence);
        let sig = sk.sign(&canonical);
        presence.signature = encode_base64url(&sig.to_bytes());

        // Verify via DiscoveryEngine
        let verifier = DiscoveryEngine::new(identity("verifier"));
        let trust = verifier
            .verify_client_presence_at(&presence, None, 1_785_974_885_000)
            .expect("golden vector verifies");
        assert_eq!(trust, TrustLevel::Verified(michi_id.clone()));

        // Verify cross-file golden vector JSON matches byte-for-byte once written
        let vec_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/vectors/interop/ml006-client-presence-vectors.json");
        if vec_path.exists() {
            let raw = std::fs::read_to_string(&vec_path).unwrap();
            let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let expected: WhiskerClientPresence =
                serde_json::from_value(v["serverless_mobile_golden"]["payload"].clone()).unwrap();
            assert_eq!(expected, presence);
            assert_eq!(
                v["serverless_mobile_golden"]["canonical_payload_utf8"]
                    .as_str()
                    .unwrap(),
                std::str::from_utf8(&canonical).unwrap()
            );
        } else {
            eprintln!(
                "ML006_GOLDEN_JSON={}",
                serde_json::to_string_pretty(&presence).unwrap()
            );
            eprintln!(
                "ML006_CANONICAL={}",
                std::str::from_utf8(&canonical).unwrap()
            );
        }
    }

    #[test]
    fn test_r172_ml006_extended_canonicalization_unicode_escapes_and_ordering() {
        use ed25519_dalek::{Signer, SigningKey};

        let seed = [0x44u8; 32];
        let sk = SigningKey::from_bytes(&seed);
        let vk = sk.verifying_key();
        let pk_b64 = encode_base64url(&vk.to_bytes());
        let michi_id = crate::types::MichiId::from_public_key(&vk).to_base64url();

        // 1. Unicode + escaped quotes/backslashes + mixed true/false booleans + optional michi_home_id
        let mut caps_unicode = BTreeMap::new();
        // Insert out-of-order to confirm deterministic lexicographical key sorting in canonical JSON
        caps_unicode.insert("remote_control".to_string(), true);
        caps_unicode.insert("aircat_client".to_string(), true);
        caps_unicode.insert("foreground_only".to_string(), true);
        caps_unicode.insert("background_server".to_string(), false);

        let mut unicode_presence = WhiskerClientPresence {
            kind: "client_presence".to_string(),
            identity_scheme: crate::IDENTITY_SCHEME_V1.to_string(),
            michi_id: michi_id.clone(),
            public_key: pk_b64.clone(),
            signature: String::new(),
            device_id: "michi-mobile-unicode-02".to_string(),
            name: "Michi Móvil \"Pro\" \\ 🐱 日本語".to_string(),
            device_type: ClientPresenceDeviceType::Mobile,
            service: Service::Mobile,
            roles: vec![Role::MobilePlayer, Role::RemoteController, Role::SyncClient],
            api_version: ApiVersion::V1,
            version: "1.7.2".to_string(),
            timestamp_ms: 1_785_974_900_000,
            nonce: "ml006_unicode_nonce_012345678".to_string(),
            ttl_seconds: 60,
            presence_generation: 2,
            presence_mode: ClientPresenceMode::ServerlessClient,
            capabilities: caps_unicode,
            michi_home_id: Some(encode_base64url(&[0x55u8; 32])),
            host: None,
            port: None,
        };
        let unicode_canonical = DiscoveryEngine::canonical_client_presence_bytes(&unicode_presence);
        unicode_presence.signature = encode_base64url(&sk.sign(&unicode_canonical).to_bytes());

        // 2. Genuine signed endpoint_client golden vector
        let mut caps_ep = BTreeMap::new();
        caps_ep.insert("remote_control".to_string(), true);
        caps_ep.insert("library_browser".to_string(), true);
        let mut ep_presence = WhiskerClientPresence {
            kind: "client_presence".to_string(),
            identity_scheme: crate::IDENTITY_SCHEME_V1.to_string(),
            michi_id: michi_id.clone(),
            public_key: pk_b64.clone(),
            signature: String::new(),
            device_id: "michi-player-desktop-01".to_string(),
            name: "Michi Music Player Desktop".to_string(),
            device_type: ClientPresenceDeviceType::Desktop,
            service: Service::MusicPlayer,
            roles: vec![Role::DesktopPlayer, Role::RemoteController],
            api_version: ApiVersion::V1,
            version: "1.0.0".to_string(),
            timestamp_ms: 1_785_974_884_586,
            nonce: "ml006_desktop_nonce_0123456789".to_string(),
            ttl_seconds: 90,
            presence_generation: 2,
            presence_mode: ClientPresenceMode::EndpointClient,
            capabilities: caps_ep,
            michi_home_id: None,
            host: Some("192.168.1.40".to_string()),
            port: Some(8400),
        };
        let ep_canonical = DiscoveryEngine::canonical_client_presence_bytes(&ep_presence);
        ep_presence.signature = encode_base64url(&sk.sign(&ep_canonical).to_bytes());

        // Verify both through DiscoveryEngine
        let verifier = DiscoveryEngine::new(identity("verifier-r172"));
        assert_eq!(
            verifier
                .verify_client_presence_at(&unicode_presence, None, 1_785_974_900_500)
                .unwrap(),
            TrustLevel::Verified(michi_id.clone())
        );
        let ok_ep_src: SocketAddr = "192.168.1.40:53318".parse().unwrap();
        assert_eq!(
            verifier
                .verify_client_presence_at(&ep_presence, Some(ok_ep_src), 1_785_974_885_000)
                .unwrap(),
            TrustLevel::Verified(michi_id.clone())
        );

        // 3. Verify all deterministic temporal ordering rules (R172-01)
        let t0: i64 = 1_785_974_884_586;
        // First observation -> Accept
        assert_eq!(
            evaluate_client_presence_order(None, 1, t0),
            ClientPresenceOrderingDecision::Accept
        );
        // Gen 1 -> Gen 2 with newer ts -> Accept
        assert_eq!(
            evaluate_client_presence_order(Some((1, t0, true)), 2, t0 + 1_000),
            ClientPresenceOrderingDecision::Accept
        );
        // Gen 2 followed by delayed Gen 1 -> RejectStaleGeneration
        assert_eq!(
            evaluate_client_presence_order(Some((2, t0 + 1_000, true)), 1, t0),
            ClientPresenceOrderingDecision::RejectStaleGeneration
        );
        // Gen 2 followed by delayed Gen 1 even with slightly newer ts (< 15s grace) -> RejectStaleGeneration
        assert_eq!(
            evaluate_client_presence_order(Some((2, t0 + 1_000, true)), 1, t0 + 5_000),
            ClientPresenceOrderingDecision::RejectStaleGeneration
        );
        // Same gen with newer timestamp -> Accept
        assert_eq!(
            evaluate_client_presence_order(Some((2, t0 + 1_000, true)), 2, t0 + 1_500),
            ClientPresenceOrderingDecision::Accept
        );
        // Same gen with older timestamp -> RejectStaleTimestamp
        assert_eq!(
            evaluate_client_presence_order(Some((2, t0 + 1_500, true)), 2, t0 + 1_000),
            ClientPresenceOrderingDecision::RejectStaleTimestamp
        );
        // Same gen with identical timestamp (even with new nonce) -> RejectStaleTimestamp
        assert_eq!(
            evaluate_client_presence_order(Some((2, t0 + 1_500, true)), 2, t0 + 1_500),
            ClientPresenceOrderingDecision::RejectStaleTimestamp
        );
        // Legitimate client restart / storage wipe (gen 5 -> gen 1 after >= 15s advance) -> Accept
        assert_eq!(
            evaluate_client_presence_order(
                Some((5, t0, true)),
                1,
                t0 + CLIENT_PRESENCE_GENERATION_RESET_GRACE_MS
            ),
            ClientPresenceOrderingDecision::Accept
        );
        // Expired prior record -> Accept any fresh gen >= 1
        assert_eq!(
            evaluate_client_presence_order(Some((5, t0, false)), 1, t0 + 1_000),
            ClientPresenceOrderingDecision::Accept
        );

        // Cross-check golden vectors file when extended fields are present
        let vec_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/vectors/interop/ml006-client-presence-vectors.json");
        let raw = std::fs::read_to_string(&vec_path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        if v.get("serverless_mobile_unicode_and_escapes_golden")
            .is_some()
        {
            let exp_u: WhiskerClientPresence = serde_json::from_value(
                v["serverless_mobile_unicode_and_escapes_golden"]["payload"].clone(),
            )
            .unwrap();
            assert_eq!(exp_u, unicode_presence);
            assert_eq!(
                v["serverless_mobile_unicode_and_escapes_golden"]["canonical_payload_utf8"]
                    .as_str()
                    .unwrap(),
                std::str::from_utf8(&unicode_canonical).unwrap()
            );
            let exp_e: WhiskerClientPresence =
                serde_json::from_value(v["endpoint_client_signed_golden"]["payload"].clone())
                    .unwrap();
            assert_eq!(exp_e, ep_presence);
            assert_eq!(
                v["endpoint_client_signed_golden"]["canonical_payload_utf8"]
                    .as_str()
                    .unwrap(),
                std::str::from_utf8(&ep_canonical).unwrap()
            );
        } else {
            eprintln!("UNICODE_SIG={}", unicode_presence.signature);
            eprintln!(
                "UNICODE_CANONICAL={}",
                std::str::from_utf8(&unicode_canonical).unwrap()
            );
            eprintln!("EP_SIG={}", ep_presence.signature);
            eprintln!(
                "EP_CANONICAL={}",
                std::str::from_utf8(&ep_canonical).unwrap()
            );
        }
    }
}
