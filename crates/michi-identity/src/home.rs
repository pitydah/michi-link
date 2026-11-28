//! Michi Home and Device Authentication (Trust Architecture V2).
//!
//! Provides cryptographic primitives for:
//! - Home Root Authority (root key generation, membership issuance, device revocation)
//! - Device Membership verification (signature under root authority, key-identity derivation coherence)
//! - Domain-separated mutual device authentication challenge-response:
//!   `"michi-link-device-auth-v1" || home_id || server_michi_id || client_michi_id || challenge_id || challenge_nonce`
//! - Server confirmation mutual authentication:
//!   `"michi-link-server-auth-v1" || home_id || server_michi_id || client_michi_id || challenge_id || session_token`

use ed25519_dalek::{Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use thiserror::Error;

use crate::identity::IdentityManager;
use crate::types::{
    decode_base64url_strict, encode_base64url, DeviceAuthSessionResponse, DeviceMembershipDto,
    HomeDeviceRevocationDto, MichiId, Role,
};

/// Domain separation prefix for device authentication signatures.
pub const DEVICE_AUTH_DOMAIN_V1: &[u8] = b"michi-link-device-auth-v1";
/// Domain separation prefix for server mutual session confirmations.
pub const SERVER_AUTH_DOMAIN_V1: &[u8] = b"michi-link-server-auth-v1";
/// Domain separation prefix for membership certificates.
pub const MEMBERSHIP_DOMAIN_V1: &[u8] = b"michi-link-membership-v1";
/// Domain separation prefix for device revocations.
pub const REVOCATION_DOMAIN_V1: &[u8] = b"michi-link-revocation-v1";
/// Domain separation prefix for Home enrollment Ed25519 proof-of-possession.
pub const HOME_ENROLLMENT_POP_DOMAIN_V1: &[u8] = b"michi-link-home-enrollment-pop-v1";
/// Domain separation prefix for public endpoint identity proof-of-possession (R1.7).
/// Proves live Ed25519 private-key possession of an HTTP/HTTPS endpoint without granting
/// Home trust, membership, or any permissions.
pub const ENDPOINT_PROOF_DOMAIN_V1: &[u8] = b"michi-link-endpoint-proof-v1";

#[derive(Debug, Error)]
pub enum HomeAuthError {
    #[error("Invalid signature")]
    InvalidSignature,
    #[error("Public key decode error")]
    InvalidPublicKey,
    #[error("Signature decode error")]
    InvalidSignatureEncoding,
    #[error("Device michi_id mismatch: does not derive from announced public key")]
    IdentityMismatch,
    #[error("Home ID mismatch: expected {expected}, got {got}")]
    HomeIdMismatch { expected: String, got: String },
    #[error("Device is revoked in this home")]
    DeviceRevoked,
    #[error("Unsupported membership version: {0}")]
    UnsupportedVersion(u32),
}

/// Home Root Authority keypair managing device memberships and revocations.
pub struct HomeRootAuthority {
    signing_key: SigningKey,
    verifying_key: VerifyingKey,
}

impl HomeRootAuthority {
    /// Generates a fresh random Home Root Authority keypair.
    pub fn generate() -> Self {
        let signing_key = SigningKey::generate(&mut OsRng);
        let verifying_key = signing_key.verifying_key();
        Self {
            signing_key,
            verifying_key,
        }
    }

    /// Constructs an authority from an existing 32-byte Ed25519 seed or signing key.
    pub fn from_signing_key(signing_key: SigningKey) -> Self {
        let verifying_key = signing_key.verifying_key();
        Self {
            signing_key,
            verifying_key,
        }
    }

    /// Public key in base64url (43 chars, no padding).
    pub fn public_key_base64url(&self) -> String {
        encode_base64url(&self.verifying_key.to_bytes())
    }

    /// Returns the home_id derived from the root public key: blake3(pk).
    pub fn home_id(&self) -> String {
        MichiId::from_public_key(&self.verifying_key).to_base64url()
    }

    /// Issue an AirCat v1 grant through the existing Home key. The caller must
    /// authenticate the requesting member and validate the authorized original
    /// file selection BEFORE requesting issuance. No root secret is exported.
    pub fn issue_aircat_grant_v1(
        &self,
        claims: &crate::aircat::AirCatGrantClaims,
        now_ms: i64,
    ) -> Result<crate::aircat::AirCatSignedGrantV1, crate::aircat::AirCatGrantError> {
        use crate::aircat::{
            canonical_aircat_grant_bytes_v1, validate_aircat_claims_v1, AirCatGrantError,
        };
        validate_aircat_claims_v1(claims, now_ms)?;
        let root = self.home_id();
        if claims.home_id != root || claims.authority_michi_id != root {
            return Err(AirCatGrantError::WrongHome);
        }
        let mut signed = crate::aircat::AirCatSignedGrantV1::from(claims.clone());
        let bytes = canonical_aircat_grant_bytes_v1(claims)?;
        signed.signature_base64_url = encode_base64url(&self.signing_key.sign(&bytes).to_bytes());
        Ok(signed)
    }

    /// Issues a signed membership certificate for a device in this home.
    #[allow(clippy::too_many_arguments)]
    pub fn issue_membership(
        &self,
        home_id: &str,
        device_michi_id: &str,
        device_public_key: &str,
        device_type: &str,
        roles: Vec<Role>,
        issued_at: &str,
        serial: u64,
    ) -> DeviceMembershipDto {
        let canonical_bytes = canonical_membership_bytes(
            home_id,
            device_michi_id,
            device_public_key,
            device_type,
            &roles,
            issued_at,
            serial,
        );
        let signature = encode_base64url(&self.signing_key.sign(&canonical_bytes).to_bytes());
        DeviceMembershipDto {
            version: 1,
            home_id: home_id.to_string(),
            device_michi_id: device_michi_id.to_string(),
            device_public_key: device_public_key.to_string(),
            device_type: device_type.to_string(),
            roles,
            issued_at: issued_at.to_string(),
            serial,
            signature,
        }
    }

    /// Issues a signed device revocation record for this home.
    pub fn issue_revocation(
        &self,
        home_id: &str,
        revoked_device_michi_id: &str,
        revoked_at: &str,
        reason: &str,
    ) -> HomeDeviceRevocationDto {
        let canonical_bytes =
            canonical_revocation_bytes(home_id, revoked_device_michi_id, revoked_at, reason);
        let signature = encode_base64url(&self.signing_key.sign(&canonical_bytes).to_bytes());
        HomeDeviceRevocationDto {
            version: 1,
            home_id: home_id.to_string(),
            revoked_device_michi_id: revoked_device_michi_id.to_string(),
            revoked_at: revoked_at.to_string(),
            reason: reason.to_string(),
            signature,
        }
    }
}

/// Constructs canonical deterministic bytes for signing a membership certificate.
#[allow(clippy::too_many_arguments)]
pub fn canonical_membership_bytes(
    home_id: &str,
    device_michi_id: &str,
    device_public_key: &str,
    device_type: &str,
    roles: &[Role],
    issued_at: &str,
    serial: u64,
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(MEMBERSHIP_DOMAIN_V1);
    buf.extend_from_slice(home_id.as_bytes());
    buf.extend_from_slice(device_michi_id.as_bytes());
    buf.extend_from_slice(device_public_key.as_bytes());
    buf.extend_from_slice(device_type.as_bytes());
    let mut role_names: Vec<&'static str> = roles.iter().map(|r| r.as_str()).collect();
    role_names.sort_unstable();
    for role in role_names {
        buf.extend_from_slice(b":");
        buf.extend_from_slice(role.as_bytes());
    }
    buf.extend_from_slice(b":");
    buf.extend_from_slice(issued_at.as_bytes());
    buf.extend_from_slice(b":");
    buf.extend_from_slice(serial.to_string().as_bytes());
    buf
}

/// Constructs canonical deterministic bytes for signing a revocation record.
pub fn canonical_revocation_bytes(
    home_id: &str,
    revoked_device_michi_id: &str,
    revoked_at: &str,
    reason: &str,
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(REVOCATION_DOMAIN_V1);
    buf.extend_from_slice(home_id.as_bytes());
    buf.extend_from_slice(revoked_device_michi_id.as_bytes());
    buf.extend_from_slice(b":");
    buf.extend_from_slice(revoked_at.as_bytes());
    buf.extend_from_slice(b":");
    buf.extend_from_slice(reason.as_bytes());
    buf
}

/// Verifies a device membership certificate against the trusted home root public key.
pub fn verify_membership(
    membership: &DeviceMembershipDto,
    home_root_public_key_b64: &str,
    expected_home_id: &str,
    revocations: &[HomeDeviceRevocationDto],
) -> Result<(), HomeAuthError> {
    if membership.version != 1 {
        return Err(HomeAuthError::UnsupportedVersion(membership.version));
    }
    if membership.home_id != expected_home_id {
        return Err(HomeAuthError::HomeIdMismatch {
            expected: expected_home_id.to_string(),
            got: membership.home_id.clone(),
        });
    }

    // Check key-to-michi_id coherence
    let derived = IdentityManager::derive_michi_id(&membership.device_public_key)
        .map_err(|_| HomeAuthError::InvalidPublicKey)?;
    if derived.to_base64url() != membership.device_michi_id {
        return Err(HomeAuthError::IdentityMismatch);
    }

    // Check revocation
    for rev in revocations {
        if rev.revoked_device_michi_id == membership.device_michi_id {
            return Err(HomeAuthError::DeviceRevoked);
        }
    }

    // Verify signature under home root key
    let root_bytes = decode_base64url_strict(home_root_public_key_b64)
        .map_err(|_| HomeAuthError::InvalidPublicKey)?;
    let root_arr: [u8; 32] = root_bytes
        .try_into()
        .map_err(|_| HomeAuthError::InvalidPublicKey)?;
    let root_vk =
        VerifyingKey::from_bytes(&root_arr).map_err(|_| HomeAuthError::InvalidPublicKey)?;

    let sig_bytes = decode_base64url_strict(&membership.signature)
        .map_err(|_| HomeAuthError::InvalidSignatureEncoding)?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| HomeAuthError::InvalidSignatureEncoding)?;
    let sig = ed25519_dalek::Signature::from_bytes(&sig_arr);

    let canonical_bytes = canonical_membership_bytes(
        &membership.home_id,
        &membership.device_michi_id,
        &membership.device_public_key,
        &membership.device_type,
        &membership.roles,
        &membership.issued_at,
        membership.serial,
    );

    root_vk
        .verify(&canonical_bytes, &sig)
        .map_err(|_| HomeAuthError::InvalidSignature)
}

/// Constructs the domain separation payload for device authentication challenge.
pub fn device_auth_challenge_payload(
    home_id: &str,
    server_michi_id: &str,
    client_michi_id: &str,
    challenge_id: &str,
    challenge_nonce: &str,
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(DEVICE_AUTH_DOMAIN_V1);
    buf.extend_from_slice(home_id.as_bytes());
    buf.extend_from_slice(server_michi_id.as_bytes());
    buf.extend_from_slice(client_michi_id.as_bytes());
    buf.extend_from_slice(challenge_id.as_bytes());
    buf.extend_from_slice(challenge_nonce.as_bytes());
    buf
}

/// Signs a device authentication challenge using the client's Ed25519 signing key.
pub fn sign_device_auth_challenge(
    signing_key: &SigningKey,
    home_id: &str,
    server_michi_id: &str,
    client_michi_id: &str,
    challenge_id: &str,
    challenge_nonce: &str,
) -> String {
    let payload = device_auth_challenge_payload(
        home_id,
        server_michi_id,
        client_michi_id,
        challenge_id,
        challenge_nonce,
    );
    encode_base64url(&signing_key.sign(&payload).to_bytes())
}

/// Verifies a client's device authentication challenge signature.
pub fn verify_device_auth_challenge(
    client_public_key_b64: &str,
    signature_b64: &str,
    home_id: &str,
    server_michi_id: &str,
    client_michi_id: &str,
    challenge_id: &str,
    challenge_nonce: &str,
) -> Result<bool, HomeAuthError> {
    let pk_bytes = decode_base64url_strict(client_public_key_b64)
        .map_err(|_| HomeAuthError::InvalidPublicKey)?;
    let pk_arr: [u8; 32] = pk_bytes
        .try_into()
        .map_err(|_| HomeAuthError::InvalidPublicKey)?;
    let vk = VerifyingKey::from_bytes(&pk_arr).map_err(|_| HomeAuthError::InvalidPublicKey)?;

    let sig_bytes = decode_base64url_strict(signature_b64)
        .map_err(|_| HomeAuthError::InvalidSignatureEncoding)?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| HomeAuthError::InvalidSignatureEncoding)?;
    let sig = ed25519_dalek::Signature::from_bytes(&sig_arr);

    let payload = device_auth_challenge_payload(
        home_id,
        server_michi_id,
        client_michi_id,
        challenge_id,
        challenge_nonce,
    );
    Ok(vk.verify(&payload, &sig).is_ok())
}

/// Constructs the domain separation payload for server mutual authentication confirmation.
pub fn server_auth_confirm_payload(
    home_id: &str,
    server_michi_id: &str,
    client_michi_id: &str,
    challenge_id: &str,
    session_token: &str,
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(SERVER_AUTH_DOMAIN_V1);
    buf.extend_from_slice(home_id.as_bytes());
    buf.extend_from_slice(server_michi_id.as_bytes());
    buf.extend_from_slice(client_michi_id.as_bytes());
    buf.extend_from_slice(challenge_id.as_bytes());
    buf.extend_from_slice(session_token.as_bytes());
    buf
}

/// Signs a server mutual session confirmation response using the server's Ed25519 signing key.
pub fn sign_server_auth_confirm(
    signing_key: &SigningKey,
    home_id: &str,
    server_michi_id: &str,
    client_michi_id: &str,
    challenge_id: &str,
    session_token: &str,
) -> String {
    let payload = server_auth_confirm_payload(
        home_id,
        server_michi_id,
        client_michi_id,
        challenge_id,
        session_token,
    );
    encode_base64url(&signing_key.sign(&payload).to_bytes())
}

/// Verifies a server's mutual session confirmation signature.
pub fn verify_server_auth_confirm(
    server_public_key_b64: &str,
    signature_b64: &str,
    home_id: &str,
    server_michi_id: &str,
    client_michi_id: &str,
    challenge_id: &str,
    session_token: &str,
) -> Result<bool, HomeAuthError> {
    let pk_bytes = decode_base64url_strict(server_public_key_b64)
        .map_err(|_| HomeAuthError::InvalidPublicKey)?;
    let pk_arr: [u8; 32] = pk_bytes
        .try_into()
        .map_err(|_| HomeAuthError::InvalidPublicKey)?;
    let vk = VerifyingKey::from_bytes(&pk_arr).map_err(|_| HomeAuthError::InvalidPublicKey)?;

    let sig_bytes = decode_base64url_strict(signature_b64)
        .map_err(|_| HomeAuthError::InvalidSignatureEncoding)?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| HomeAuthError::InvalidSignatureEncoding)?;
    let sig = ed25519_dalek::Signature::from_bytes(&sig_arr);

    let payload = server_auth_confirm_payload(
        home_id,
        server_michi_id,
        client_michi_id,
        challenge_id,
        session_token,
    );
    Ok(vk.verify(&payload, &sig).is_ok())
}

/// Verifies a device revocation record against the trusted home root public key.
pub fn verify_revocation(
    revocation: &HomeDeviceRevocationDto,
    home_root_public_key_b64: &str,
    expected_home_id: &str,
) -> Result<(), HomeAuthError> {
    if revocation.version != 1 {
        return Err(HomeAuthError::UnsupportedVersion(revocation.version));
    }
    if revocation.home_id != expected_home_id {
        return Err(HomeAuthError::HomeIdMismatch {
            expected: expected_home_id.to_string(),
            got: revocation.home_id.clone(),
        });
    }

    let root_bytes = decode_base64url_strict(home_root_public_key_b64)
        .map_err(|_| HomeAuthError::InvalidPublicKey)?;
    let root_arr: [u8; 32] = root_bytes
        .try_into()
        .map_err(|_| HomeAuthError::InvalidPublicKey)?;
    let root_vk =
        VerifyingKey::from_bytes(&root_arr).map_err(|_| HomeAuthError::InvalidPublicKey)?;

    let sig_bytes = decode_base64url_strict(&revocation.signature)
        .map_err(|_| HomeAuthError::InvalidSignatureEncoding)?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| HomeAuthError::InvalidSignatureEncoding)?;
    let sig = ed25519_dalek::Signature::from_bytes(&sig_arr);

    let canonical_bytes = canonical_revocation_bytes(
        &revocation.home_id,
        &revocation.revoked_device_michi_id,
        &revocation.revoked_at,
        &revocation.reason,
    );

    root_vk
        .verify(&canonical_bytes, &sig)
        .map_err(|_| HomeAuthError::InvalidSignature)
}

/// Verifies a server's authenticated session response in mutual authentication.
///
/// Cryptographically verifies:
/// 1. `server_membership` is authentic and signed by the trusted home root key
/// 2. `server_membership.device_michi_id` matches `server_michi_id`
/// 3. Server device is not present in `revocations`
/// 4. `server_signature` confirms the server holds the private key for `server_membership.device_public_key`
///    over `michi-link-server-auth-v1 || home_id || server_michi_id || client_michi_id || challenge_id || session_token`
pub fn verify_server_auth_session(
    response: &DeviceAuthSessionResponse,
    home_root_public_key_b64: &str,
    expected_home_id: &str,
    client_michi_id: &str,
    challenge_id: &str,
    revocations: &[HomeDeviceRevocationDto],
) -> Result<(), HomeAuthError> {
    if response.server_membership.device_michi_id != response.server_michi_id {
        return Err(HomeAuthError::IdentityMismatch);
    }

    verify_membership(
        &response.server_membership,
        home_root_public_key_b64,
        expected_home_id,
        revocations,
    )?;

    let valid_sig = verify_server_auth_confirm(
        &response.server_membership.device_public_key,
        &response.server_signature,
        expected_home_id,
        &response.server_michi_id,
        client_michi_id,
        challenge_id,
        &response.session_token,
    )?;

    if !valid_sig {
        return Err(HomeAuthError::InvalidSignature);
    }

    Ok(())
}

/// Constructs canonical bytes for Ed25519 proof-of-possession during Home
/// membership enrollment bootstrap:
/// `"michi-link-home-enrollment-pop-v1" || home_id || server_michi_id || client_michi_id || client_public_key || challenge_id || challenge_nonce`
pub fn home_enrollment_pop_payload(
    home_id: &str,
    server_michi_id: &str,
    client_michi_id: &str,
    client_public_key: &str,
    challenge_id: &str,
    challenge_nonce: &str,
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(HOME_ENROLLMENT_POP_DOMAIN_V1);
    buf.extend_from_slice(home_id.as_bytes());
    buf.extend_from_slice(server_michi_id.as_bytes());
    buf.extend_from_slice(client_michi_id.as_bytes());
    buf.extend_from_slice(client_public_key.as_bytes());
    buf.extend_from_slice(challenge_id.as_bytes());
    buf.extend_from_slice(challenge_nonce.as_bytes());
    buf
}

/// Signs a Home enrollment proof-of-possession challenge with the client's
/// Ed25519 signing key.
pub fn sign_home_enrollment_pop(
    signing_key: &SigningKey,
    home_id: &str,
    server_michi_id: &str,
    client_michi_id: &str,
    client_public_key: &str,
    challenge_id: &str,
    challenge_nonce: &str,
) -> String {
    let payload = home_enrollment_pop_payload(
        home_id,
        server_michi_id,
        client_michi_id,
        client_public_key,
        challenge_id,
        challenge_nonce,
    );
    encode_base64url(&signing_key.sign(&payload).to_bytes())
}

/// Verifies a client's Ed25519 proof-of-possession signature for Home
/// membership enrollment.
#[allow(clippy::too_many_arguments)]
pub fn verify_home_enrollment_pop(
    client_public_key_b64: &str,
    signature_b64: &str,
    home_id: &str,
    server_michi_id: &str,
    client_michi_id: &str,
    challenge_id: &str,
    challenge_nonce: &str,
) -> Result<bool, HomeAuthError> {
    let derived = IdentityManager::derive_michi_id(client_public_key_b64)
        .map_err(|_| HomeAuthError::InvalidPublicKey)?;
    if derived.to_base64url() != client_michi_id {
        return Err(HomeAuthError::IdentityMismatch);
    }

    let pk_bytes = decode_base64url_strict(client_public_key_b64)
        .map_err(|_| HomeAuthError::InvalidPublicKey)?;
    let pk_arr: [u8; 32] = pk_bytes
        .try_into()
        .map_err(|_| HomeAuthError::InvalidPublicKey)?;
    let vk = VerifyingKey::from_bytes(&pk_arr).map_err(|_| HomeAuthError::InvalidPublicKey)?;

    let sig_bytes = decode_base64url_strict(signature_b64)
        .map_err(|_| HomeAuthError::InvalidSignatureEncoding)?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| HomeAuthError::InvalidSignatureEncoding)?;
    let sig = ed25519_dalek::Signature::from_bytes(&sig_arr);

    let payload = home_enrollment_pop_payload(
        home_id,
        server_michi_id,
        client_michi_id,
        client_public_key_b64,
        challenge_id,
        challenge_nonce,
    );
    Ok(vk.verify(&payload, &sig).is_ok())
}

/// Request DTO for `POST /api/v1/identity/prove` (R1.7 public endpoint identity PoP).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointIdentityProofRequest {
    pub client_nonce: String,
}

/// Response DTO for `POST /api/v1/identity/prove` (R1.7 public endpoint identity PoP).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EndpointIdentityProofResponse {
    pub identity_scheme: String,
    pub proof_domain: String,
    pub michi_id: String,
    pub public_key: String,
    pub server_boot_id: String,
    pub client_nonce: String,
    pub issued_at_ms: i64,
    pub signature: String,
}

/// Validates a client nonce for `POST /api/v1/identity/prove`:
/// 22..=64 URL-safe ASCII characters (`[A-Za-z0-9_-]`).
pub fn is_valid_endpoint_proof_nonce(nonce: &str) -> bool {
    (22..=64).contains(&nonce.len())
        && nonce
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Builds canonical signing bytes for R1.7 public endpoint identity proof-of-possession:
/// `"michi-link-endpoint-proof-v1" || server_michi_id || server_boot_id || client_nonce || issued_at_ms`
pub fn endpoint_identity_proof_payload(
    server_michi_id: &str,
    server_boot_id: &str,
    client_nonce: &str,
    issued_at_ms: i64,
) -> Vec<u8> {
    let ts_str = issued_at_ms.to_string();
    let mut payload = Vec::with_capacity(
        ENDPOINT_PROOF_DOMAIN_V1.len()
            + server_michi_id.len()
            + server_boot_id.len()
            + client_nonce.len()
            + ts_str.len(),
    );
    payload.extend_from_slice(ENDPOINT_PROOF_DOMAIN_V1);
    payload.extend_from_slice(server_michi_id.as_bytes());
    payload.extend_from_slice(server_boot_id.as_bytes());
    payload.extend_from_slice(client_nonce.as_bytes());
    payload.extend_from_slice(ts_str.as_bytes());
    payload
}

/// Signs an R1.7 endpoint identity proof-of-possession using the server's Ed25519 signing key.
pub fn sign_endpoint_identity_proof(
    server_signing_key: &SigningKey,
    server_michi_id: &str,
    server_boot_id: &str,
    client_nonce: &str,
    issued_at_ms: i64,
) -> String {
    let payload = endpoint_identity_proof_payload(
        server_michi_id,
        server_boot_id,
        client_nonce,
        issued_at_ms,
    );
    encode_base64url(&server_signing_key.sign(&payload).to_bytes())
}

/// Verifies an R1.7 `EndpointIdentityProofResponse`:
/// 1. Checks `identity_scheme == "ed25519-blake3-v1"` and `proof_domain == "michi-link-endpoint-proof-v1"`.
/// 2. Verifies `client_nonce == expected_nonce` and valid nonce grammar.
/// 3. Verifies `BLAKE3(public_key) == michi_id` (and matches `expected_michi_id` if provided).
/// 4. Verifies Ed25519 signature over `endpoint_identity_proof_payload`.
pub fn verify_endpoint_identity_proof(
    proof: &EndpointIdentityProofResponse,
    expected_nonce: &str,
    expected_michi_id: Option<&str>,
) -> Result<bool, HomeAuthError> {
    if proof.identity_scheme != crate::capabilities::IDENTITY_SCHEME_V1
        || proof.proof_domain != std::str::from_utf8(ENDPOINT_PROOF_DOMAIN_V1).unwrap_or_default()
        || proof.client_nonce != expected_nonce
        || !is_valid_endpoint_proof_nonce(&proof.client_nonce)
        || proof.issued_at_ms <= 0
    {
        return Ok(false);
    }

    let derived = IdentityManager::derive_michi_id(&proof.public_key)
        .map_err(|_| HomeAuthError::InvalidPublicKey)?;
    if derived.to_base64url() != proof.michi_id {
        return Err(HomeAuthError::IdentityMismatch);
    }
    if let Some(expected_mid) = expected_michi_id {
        if proof.michi_id != expected_mid {
            return Err(HomeAuthError::IdentityMismatch);
        }
    }

    let pk_bytes =
        decode_base64url_strict(&proof.public_key).map_err(|_| HomeAuthError::InvalidPublicKey)?;
    let pk_arr: [u8; 32] = pk_bytes
        .try_into()
        .map_err(|_| HomeAuthError::InvalidPublicKey)?;
    let vk = VerifyingKey::from_bytes(&pk_arr).map_err(|_| HomeAuthError::InvalidPublicKey)?;

    let sig_bytes = decode_base64url_strict(&proof.signature)
        .map_err(|_| HomeAuthError::InvalidSignatureEncoding)?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| HomeAuthError::InvalidSignatureEncoding)?;
    let sig = ed25519_dalek::Signature::from_bytes(&sig_arr);

    let payload = endpoint_identity_proof_payload(
        &proof.michi_id,
        &proof.server_boot_id,
        &proof.client_nonce,
        proof.issued_at_ms,
    );
    Ok(vk.verify(&payload, &sig).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_endpoint_identity_proof_roundtrip_and_tamper_rejection() {
        let server_sk = SigningKey::from_bytes(&[0x33u8; 32]);
        let server_vk = server_sk.verifying_key();
        let server_pk = encode_base64url(&server_vk.to_bytes());
        let server_mid = MichiId::from_public_key(&server_vk).to_base64url();
        let boot_id = "11111111-2222-4333-8444-555555555555";
        let nonce = "r17-endpoint-proof-nonce-0001";
        let issued_at_ms = 1_785_974_884_586i64;

        let sig =
            sign_endpoint_identity_proof(&server_sk, &server_mid, boot_id, nonce, issued_at_ms);
        let proof = EndpointIdentityProofResponse {
            identity_scheme: crate::capabilities::IDENTITY_SCHEME_V1.to_string(),
            proof_domain: "michi-link-endpoint-proof-v1".to_string(),
            michi_id: server_mid.clone(),
            public_key: server_pk,
            server_boot_id: boot_id.to_string(),
            client_nonce: nonce.to_string(),
            issued_at_ms,
            signature: sig,
        };

        assert!(verify_endpoint_identity_proof(&proof, nonce, Some(&server_mid)).unwrap());
        assert!(!verify_endpoint_identity_proof(
            &proof,
            "wrong-client-nonce-000001",
            Some(&server_mid)
        )
        .unwrap());

        let mut tampered_boot = proof.clone();
        tampered_boot.server_boot_id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".to_string();
        assert!(!verify_endpoint_identity_proof(&tampered_boot, nonce, Some(&server_mid)).unwrap());

        let mut wrong_mid = proof.clone();
        wrong_mid.michi_id = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string();
        assert!(matches!(
            verify_endpoint_identity_proof(&wrong_mid, nonce, None),
            Err(HomeAuthError::IdentityMismatch)
        ));
    }

    #[test]
    fn test_membership_issue_and_verify_roundtrip() {
        let root = HomeRootAuthority::generate();
        let home_id = root.home_id();

        let client_sk = SigningKey::generate(&mut OsRng);
        let client_vk = client_sk.verifying_key();
        let client_michi_id = MichiId::from_public_key(&client_vk).to_base64url();
        let client_pk_b64 = encode_base64url(&client_vk.to_bytes());

        let membership = root.issue_membership(
            &home_id,
            &client_michi_id,
            &client_pk_b64,
            "stream",
            vec![Role::AudioReceiver],
            "2026-10-04T12:00:00Z",
            1,
        );

        let root_pk_b64 = root.public_key_base64url();
        assert!(verify_membership(&membership, &root_pk_b64, &home_id, &[]).is_ok());
    }

    #[test]
    fn test_membership_rejects_identity_mismatch() {
        let root = HomeRootAuthority::generate();
        let home_id = root.home_id();

        let client_sk = SigningKey::generate(&mut OsRng);
        let other_sk = SigningKey::generate(&mut OsRng);

        let client_vk = client_sk.verifying_key();
        let other_vk = other_sk.verifying_key();

        let wrong_michi_id = MichiId::from_public_key(&other_vk).to_base64url();
        let client_pk_b64 = encode_base64url(&client_vk.to_bytes());

        let membership = root.issue_membership(
            &home_id,
            &wrong_michi_id,
            &client_pk_b64,
            "stream",
            vec![Role::AudioReceiver],
            "2026-10-04T12:00:00Z",
            1,
        );

        let root_pk_b64 = root.public_key_base64url();
        match verify_membership(&membership, &root_pk_b64, &home_id, &[]) {
            Err(HomeAuthError::IdentityMismatch) => (),
            other => panic!("expected IdentityMismatch, got {:?}", other),
        }
    }

    #[test]
    fn test_membership_rejects_foreign_home_root() {
        let root1 = HomeRootAuthority::generate();
        let root2 = HomeRootAuthority::generate();
        let home_id = root1.home_id();

        let client_sk = SigningKey::generate(&mut OsRng);
        let client_vk = client_sk.verifying_key();
        let client_michi_id = MichiId::from_public_key(&client_vk).to_base64url();
        let client_pk_b64 = encode_base64url(&client_vk.to_bytes());

        // Signed by root2, verified with root1
        let membership = root2.issue_membership(
            &home_id,
            &client_michi_id,
            &client_pk_b64,
            "stream",
            vec![Role::AudioReceiver],
            "2026-10-04T12:00:00Z",
            1,
        );

        let root1_pk_b64 = root1.public_key_base64url();
        match verify_membership(&membership, &root1_pk_b64, &home_id, &[]) {
            Err(HomeAuthError::InvalidSignature) => (),
            other => panic!("expected InvalidSignature, got {:?}", other),
        }
    }

    #[test]
    fn test_membership_rejects_revoked_device() {
        let root = HomeRootAuthority::generate();
        let home_id = root.home_id();

        let client_sk = SigningKey::generate(&mut OsRng);
        let client_vk = client_sk.verifying_key();
        let client_michi_id = MichiId::from_public_key(&client_vk).to_base64url();
        let client_pk_b64 = encode_base64url(&client_vk.to_bytes());

        let membership = root.issue_membership(
            &home_id,
            &client_michi_id,
            &client_pk_b64,
            "stream",
            vec![Role::AudioReceiver],
            "2026-10-04T12:00:00Z",
            1,
        );

        let rev = root.issue_revocation(
            &home_id,
            &client_michi_id,
            "2026-10-04T12:30:00Z",
            "Lost device",
        );

        let root_pk_b64 = root.public_key_base64url();
        match verify_membership(&membership, &root_pk_b64, &home_id, &[rev]) {
            Err(HomeAuthError::DeviceRevoked) => (),
            other => panic!("expected DeviceRevoked, got {:?}", other),
        }
    }

    #[test]
    fn test_device_auth_challenge_domain_separation_and_replay_protection() {
        let client_sk = SigningKey::generate(&mut OsRng);
        let client_vk = client_sk.verifying_key();
        let client_pk_b64 = encode_base64url(&client_vk.to_bytes());
        let client_michi_id = MichiId::from_public_key(&client_vk).to_base64url();

        let home_id = "vLzV3iL3x7eJ8qZ0a1b2c3d4e5f6g7h8i9j0k1l2m3n";
        let server_michi_id = "97ryPKOLZ-JgVKQFc2ZuuSk0alWzxagdNILuDW26jEc";
        let challenge_id = "550e8400-e29b-41d4-a716-446655440001";
        let challenge_nonce = "VFfZjzw8JeAM7-RFiTSrMA";

        let sig = sign_device_auth_challenge(
            &client_sk,
            home_id,
            server_michi_id,
            &client_michi_id,
            challenge_id,
            challenge_nonce,
        );

        // Valid signature verifies
        assert!(verify_device_auth_challenge(
            &client_pk_b64,
            &sig,
            home_id,
            server_michi_id,
            &client_michi_id,
            challenge_id,
            challenge_nonce,
        )
        .unwrap());

        // Replay with altered nonce fails
        assert!(!verify_device_auth_challenge(
            &client_pk_b64,
            &sig,
            home_id,
            server_michi_id,
            &client_michi_id,
            challenge_id,
            "VFfZjzw8JeAM7-RFiTSrMB", // altered
        )
        .unwrap());

        // Replay with altered challenge_id fails
        assert!(!verify_device_auth_challenge(
            &client_pk_b64,
            &sig,
            home_id,
            server_michi_id,
            &client_michi_id,
            "550e8400-e29b-41d4-a716-446655440002", // altered
            challenge_nonce,
        )
        .unwrap());

        // Replay on different server fails
        assert!(!verify_device_auth_challenge(
            &client_pk_b64,
            &sig,
            home_id,
            "QlGQosQszLQse057MCaw32IAHXv-I5klmAAsbivIays", // different server
            &client_michi_id,
            challenge_id,
            challenge_nonce,
        )
        .unwrap());
    }

    #[test]
    fn test_server_mutual_auth_confirmation() {
        let server_sk = SigningKey::generate(&mut OsRng);
        let server_vk = server_sk.verifying_key();
        let server_pk_b64 = encode_base64url(&server_vk.to_bytes());
        let server_michi_id = MichiId::from_public_key(&server_vk).to_base64url();

        let home_id = "vLzV3iL3x7eJ8qZ0a1b2c3d4e5f6g7h8i9j0k1l2m3n";
        let client_michi_id = "QlGQosQszLQse057MCaw32IAHXv-I5klmAAsbivIays";
        let challenge_id = "550e8400-e29b-41d4-a716-446655440001";
        let session_token = "michi_ram_token_abc123";

        let sig = sign_server_auth_confirm(
            &server_sk,
            home_id,
            &server_michi_id,
            client_michi_id,
            challenge_id,
            session_token,
        );

        assert!(verify_server_auth_confirm(
            &server_pk_b64,
            &sig,
            home_id,
            &server_michi_id,
            client_michi_id,
            challenge_id,
            session_token,
        )
        .unwrap());

        // Altered token fails
        assert!(!verify_server_auth_confirm(
            &server_pk_b64,
            &sig,
            home_id,
            &server_michi_id,
            client_michi_id,
            challenge_id,
            "michi_ram_token_altered",
        )
        .unwrap());
    }

    #[test]
    fn test_revocation_issue_and_verify_roundtrip() {
        let root = HomeRootAuthority::generate();
        let home_id = root.home_id();
        let root_pk_b64 = root.public_key_base64url();

        let device_sk = SigningKey::generate(&mut OsRng);
        let device_vk = device_sk.verifying_key();
        let device_michi_id = MichiId::from_public_key(&device_vk).to_base64url();

        let rev = root.issue_revocation(
            &home_id,
            &device_michi_id,
            "2026-10-04T13:00:00Z",
            "device compromised",
        );

        assert!(verify_revocation(&rev, &root_pk_b64, &home_id).is_ok());

        // Altered home_id fails
        assert!(verify_revocation(
            &rev,
            &root_pk_b64,
            "vLzV3iL3x7eJ8qZ0a1b2c3d4e5f6g7h8i9j0k1l2m99"
        )
        .is_err());

        // Altered signature fails
        let mut corrupted_rev = rev.clone();
        corrupted_rev.signature = encode_base64url(&[0u8; 64]);
        assert!(verify_revocation(&corrupted_rev, &root_pk_b64, &home_id).is_err());
    }

    #[test]
    fn test_revocation_adversarial_invariants() {
        let root = HomeRootAuthority::generate();
        let home_id = root.home_id();
        let root_pk_b64 = root.public_key_base64url();

        let foreign_root = HomeRootAuthority::generate();
        let foreign_root_pk_b64 = foreign_root.public_key_base64url();

        let device_sk = SigningKey::generate(&mut OsRng);
        let device_vk = device_sk.verifying_key();
        let device_michi_id = MichiId::from_public_key(&device_vk).to_base64url();

        let rev1 = root.issue_revocation(
            &home_id,
            &device_michi_id,
            "2026-10-04T12:00:00Z",
            "first revocation reason",
        );

        // 1. Valid signature and home_id succeeds
        assert!(verify_revocation(&rev1, &root_pk_b64, &home_id).is_ok());

        // 2. Foreign home authority signature rejected
        assert!(matches!(
            verify_revocation(&rev1, &foreign_root_pk_b64, &home_id),
            Err(HomeAuthError::InvalidSignature)
        ));

        // 3. Foreign home_id rejected
        assert!(matches!(
            verify_revocation(&rev1, &root_pk_b64, &foreign_root.home_id()),
            Err(HomeAuthError::HomeIdMismatch { .. })
        ));

        // 4. Altered payload (tampered timestamp or reason) breaks signature
        let mut tampered_ts = rev1.clone();
        tampered_ts.revoked_at = "2026-10-04T12:00:01Z".to_string();
        assert!(matches!(
            verify_revocation(&tampered_ts, &root_pk_b64, &home_id),
            Err(HomeAuthError::InvalidSignature)
        ));

        let mut tampered_reason = rev1.clone();
        tampered_reason.reason = "forged reason".to_string();
        assert!(matches!(
            verify_revocation(&tampered_reason, &root_pk_b64, &home_id),
            Err(HomeAuthError::InvalidSignature)
        ));

        // 5. Monotonicity & membership rejection across duplicates and out-of-order deliveries
        let membership = root.issue_membership(
            &home_id,
            &device_michi_id,
            &encode_base64url(&device_vk.to_bytes()),
            "Stream Speaker",
            vec![Role::AudioReceiver],
            "2026-10-04T12:00:00Z",
            3600,
        );

        // Active device passes
        assert!(verify_membership(&membership, &root_pk_b64, &home_id, &[]).is_ok());

        // With single revocation, membership is rejected
        assert!(matches!(
            verify_membership(
                &membership,
                &root_pk_b64,
                &home_id,
                std::slice::from_ref(&rev1)
            ),
            Err(HomeAuthError::DeviceRevoked)
        ));

        // Duplicate / replayed delivery does not clear or bypass revocation
        let rev1_duplicate = rev1.clone();
        assert!(matches!(
            verify_membership(
                &membership,
                &root_pk_b64,
                &home_id,
                &[rev1.clone(), rev1_duplicate]
            ),
            Err(HomeAuthError::DeviceRevoked)
        ));

        // Later revocation also keeps device revoked monotonically
        let rev2_later = root.issue_revocation(
            &home_id,
            &device_michi_id,
            "2026-10-04T14:00:00Z",
            "updated revocation record",
        );
        assert!(matches!(
            verify_membership(&membership, &root_pk_b64, &home_id, &[rev2_later, rev1]),
            Err(HomeAuthError::DeviceRevoked)
        ));
    }

    #[test]
    fn test_server_auth_session_verification_full_flow() {
        let root = HomeRootAuthority::generate();
        let home_id = root.home_id();
        let root_pk_b64 = root.public_key_base64url();

        let server_sk = SigningKey::generate(&mut OsRng);
        let server_vk = server_sk.verifying_key();
        let server_pk_b64 = encode_base64url(&server_vk.to_bytes());
        let server_michi_id = MichiId::from_public_key(&server_vk).to_base64url();

        let client_sk = SigningKey::generate(&mut OsRng);
        let client_vk = client_sk.verifying_key();
        let client_michi_id = MichiId::from_public_key(&client_vk).to_base64url();

        let server_membership = root.issue_membership(
            &home_id,
            &server_michi_id,
            &server_pk_b64,
            "server",
            vec![Role::MusicServer],
            "2026-10-04T12:00:00Z",
            1,
        );

        let challenge_id = "550e8400-e29b-41d4-a716-446655440001";
        let session_token = "tok_ram_session_abcdef1234567890";

        let server_sig = sign_server_auth_confirm(
            &server_sk,
            &home_id,
            &server_michi_id,
            &client_michi_id,
            challenge_id,
            session_token,
        );

        let response = DeviceAuthSessionResponse {
            session_token: session_token.to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 3600,
            server_michi_id: server_michi_id.clone(),
            server_membership: server_membership.clone(),
            server_signature: server_sig.clone(),
        };

        // Full mutual authentication verification succeeds
        assert!(verify_server_auth_session(
            &response,
            &root_pk_b64,
            &home_id,
            &client_michi_id,
            challenge_id,
            &[]
        )
        .is_ok());

        // Fails if server is revoked
        let rev = root.issue_revocation(
            &home_id,
            &server_michi_id,
            "2026-10-04T13:00:00Z",
            "revoked server",
        );
        match verify_server_auth_session(
            &response,
            &root_pk_b64,
            &home_id,
            &client_michi_id,
            challenge_id,
            &[rev],
        ) {
            Err(HomeAuthError::DeviceRevoked) => (),
            other => panic!("expected DeviceRevoked, got {:?}", other),
        }

        // Fails if server_michi_id in response does not match server_membership
        let mut forged_response = response.clone();
        forged_response.server_michi_id = "QlGQosQszLQse057MCaw32IAHXv-I5klmAAsbivIays".to_string();
        match verify_server_auth_session(
            &forged_response,
            &root_pk_b64,
            &home_id,
            &client_michi_id,
            challenge_id,
            &[],
        ) {
            Err(HomeAuthError::IdentityMismatch) => (),
            other => panic!("expected IdentityMismatch, got {:?}", other),
        }
    }

    #[test]
    fn test_home_enrollment_pop_roundtrip_and_tamper() {
        let root = HomeRootAuthority::generate();
        let home_id = root.home_id();
        let server_sk = SigningKey::generate(&mut OsRng);
        let server_michi_id = MichiId::from_public_key(&server_sk.verifying_key()).to_base64url();

        let client_sk = SigningKey::generate(&mut OsRng);
        let client_vk = client_sk.verifying_key();
        let client_michi_id = MichiId::from_public_key(&client_vk).to_base64url();
        let client_pk = encode_base64url(&client_vk.to_bytes());
        let challenge_id = "550e8400-e29b-41d4-a716-446655440099";
        let challenge_nonce = "VFfZjzw8JeAM7-RFiTSrMA";

        let sig = sign_home_enrollment_pop(
            &client_sk,
            &home_id,
            &server_michi_id,
            &client_michi_id,
            &client_pk,
            challenge_id,
            challenge_nonce,
        );

        assert!(verify_home_enrollment_pop(
            &client_pk,
            &sig,
            &home_id,
            &server_michi_id,
            &client_michi_id,
            challenge_id,
            challenge_nonce,
        )
        .unwrap());

        // Different nonce must fail verification
        assert!(!verify_home_enrollment_pop(
            &client_pk,
            &sig,
            &home_id,
            &server_michi_id,
            &client_michi_id,
            challenge_id,
            "OTHER_NONCE_12345678901",
        )
        .unwrap());

        // Different server_michi_id must fail verification (prevents relay)
        assert!(!verify_home_enrollment_pop(
            &client_pk,
            &sig,
            &home_id,
            &home_id,
            &client_michi_id,
            challenge_id,
            challenge_nonce,
        )
        .unwrap());

        // Mismatched client_michi_id vs client_public_key fails with IdentityMismatch
        match verify_home_enrollment_pop(
            &client_pk,
            &sig,
            &home_id,
            &server_michi_id,
            &server_michi_id,
            challenge_id,
            challenge_nonce,
        ) {
            Err(HomeAuthError::IdentityMismatch) => (),
            other => panic!("expected IdentityMismatch, got {:?}", other),
        }
    }
}
