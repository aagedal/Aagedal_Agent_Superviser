//! Pairing with a short code, without trusting the network.
//!
//! The machine being paired shows an 8-digit code; the other machine's user types it. Both run
//! SPAKE2 with the code as the password over a TLS connection on which each side presented its own
//! certificate. SPAKE2 gives an attacker in the middle one guess per attempt instead of an offline
//! search over a hundred million codes, and the confirmation tags cover both certificate fingerprints as
//! each side saw them on the connection, so a relay that terminates TLS ends up with mismatched tags.
//! After that each side pins the other's fingerprint.

use std::time::{Duration, Instant};

use hmac::{Hmac, Mac};
use sha2::Sha256;
use spake2::{Ed25519Group, Identity as SpakeId, Password, Spake2};

const ID_INITIATOR: &[u8] = b"agent-superviser-pair-initiator";
const ID_RESPONDER: &[u8] = b"agent-superviser-pair-responder";
/// How long a pairing code works.
pub const CODE_TTL: Duration = Duration::from_secs(5 * 60);
/// Attempts (right or wrong) a pairing code allows before it closes.
pub const CODE_ATTEMPTS: u8 = 5;

/// Digits in a pairing code.
pub const CODE_DIGITS: usize = 8;

pub fn random_code() -> String {
    // 64 random bits keep the modulo bias negligible.
    let mut bytes = [0u8; 8];
    let _ = getrandom::fill(&mut bytes);
    format!("{:08}", u64::from_le_bytes(bytes) % 100_000_000)
}

/// A code as shown: `1234 5678`.
pub fn display_code(code: &str) -> String {
    match code.get(..4).zip(code.get(4..)) {
        Some((a, b)) if !b.is_empty() => format!("{a} {b}"),
        _ => code.to_string(),
    }
}

/// Keeps the digits of what the user typed (`1234 5678`, `1234-5678`), if there are exactly
/// [`CODE_DIGITS`].
pub fn normalize_code(input: &str) -> Option<String> {
    let digits: String = input.chars().filter(|c| c.is_ascii_digit()).collect();
    let rest_ok = input.chars().all(|c| c.is_ascii_digit() || c.is_whitespace() || c == '-');
    (digits.len() == CODE_DIGITS && rest_ok).then_some(digits)
}

/// Starts the initiator side; send the message, keep the state for [`finish`].
pub fn start_initiator(code: &str) -> (Spake2<Ed25519Group>, Vec<u8>) {
    Spake2::<Ed25519Group>::start_a(
        &Password::new(code.as_bytes()),
        &SpakeId::new(ID_INITIATOR),
        &SpakeId::new(ID_RESPONDER),
    )
}

/// Runs the responder side against the initiator's message: returns its own message and the key.
pub fn respond(code: &str, initiator_msg: &[u8]) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    let (state, msg) = Spake2::<Ed25519Group>::start_b(
        &Password::new(code.as_bytes()),
        &SpakeId::new(ID_INITIATOR),
        &SpakeId::new(ID_RESPONDER),
    );
    let key = state.finish(initiator_msg).map_err(|e| anyhow::anyhow!("pairing message rejected: {e:?}"))?;
    Ok((msg, key))
}

pub fn finish(state: Spake2<Ed25519Group>, responder_msg: &[u8]) -> anyhow::Result<Vec<u8>> {
    state.finish(responder_msg).map_err(|e| anyhow::anyhow!("pairing message rejected: {e:?}"))
}

/// What both confirmation tags cover: both fingerprints and both ids, in initiator/responder order.
pub fn transcript(initiator_fp: &str, responder_fp: &str, initiator_id: &str, responder_id: &str) -> Vec<u8> {
    let mut t = b"agent-superviser-pair-v1\0".to_vec();
    for part in [initiator_fp, responder_fp, initiator_id, responder_id] {
        t.extend_from_slice(&(part.len() as u32).to_be_bytes());
        t.extend_from_slice(part.as_bytes());
    }
    t
}

#[derive(Clone, Copy)]
pub enum Role {
    Initiator,
    Responder,
}

pub fn confirm_tag(key: &[u8], role: Role, transcript: &[u8]) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(match role {
        Role::Initiator => b"initiator",
        Role::Responder => b"responder",
    });
    mac.update(transcript);
    mac.finalize().into_bytes().to_vec()
}

pub fn verify_tag(key: &[u8], role: Role, transcript: &[u8], tag: &[u8]) -> bool {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(match role {
        Role::Initiator => b"initiator",
        Role::Responder => b"responder",
    });
    mac.update(transcript);
    mac.verify_slice(tag).is_ok()
}

/// An open pairing code on the machine being paired.
#[derive(Clone)]
pub struct PairingWindow {
    pub code: String,
    pub expires: Instant,
    pub attempts_left: u8,
    /// What the machine that pairs with this code may do here.
    pub grants: super::PeerGrants,
}

impl PairingWindow {
    pub fn new(grants: super::PeerGrants) -> Self {
        Self { code: random_code(), expires: Instant::now() + CODE_TTL, attempts_left: CODE_ATTEMPTS, grants }
    }

    pub fn is_open(&self) -> bool {
        self.attempts_left > 0 && Instant::now() < self.expires
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(initiator_code: &str, responder_code: &str) -> bool {
        let (state, msg_i) = start_initiator(initiator_code);
        let (msg_r, key_r) = respond(responder_code, &msg_i).unwrap();
        let key_i = finish(state, &msg_r).unwrap();
        let t = transcript("fp-i", "fp-r", "id-i", "id-r");
        let tag_i = confirm_tag(&key_i, Role::Initiator, &t);
        if !verify_tag(&key_r, Role::Initiator, &t, &tag_i) {
            return false;
        }
        let tag_r = confirm_tag(&key_r, Role::Responder, &t);
        verify_tag(&key_i, Role::Responder, &t, &tag_r)
    }

    #[test]
    fn same_code_pairs_and_a_wrong_code_does_not() {
        assert!(run("12345678", "12345678"));
        assert!(!run("12345678", "12345679"));
    }

    #[test]
    fn tags_bind_the_fingerprints_each_side_saw() {
        let (state, msg_i) = start_initiator("000042");
        let (msg_r, key_r) = respond("000042", &msg_i).unwrap();
        let key_i = finish(state, &msg_r).unwrap();
        let seen_by_initiator = transcript("fp-i", "fp-mitm", "id-i", "id-r");
        let seen_by_responder = transcript("fp-mitm", "fp-r", "id-i", "id-r");
        let tag = confirm_tag(&key_i, Role::Initiator, &seen_by_initiator);
        assert!(!verify_tag(&key_r, Role::Initiator, &seen_by_responder, &tag));
        // Roles are not interchangeable either.
        let t = transcript("a", "b", "c", "d");
        assert!(!verify_tag(&key_r, Role::Responder, &t, &confirm_tag(&key_i, Role::Initiator, &t)));
    }

    #[test]
    fn normalizes_typed_codes() {
        assert_eq!(normalize_code("1234 5678").as_deref(), Some("12345678"));
        assert_eq!(normalize_code("1234-5678").as_deref(), Some("12345678"));
        assert_eq!(normalize_code("123456"), None, "old 6-digit codes are refused");
        assert_eq!(normalize_code("1234567"), None);
        assert_eq!(normalize_code("12a45678"), None);
        assert_eq!(display_code("12345678"), "1234 5678");
        let code = random_code();
        assert_eq!(code.len(), CODE_DIGITS);
        assert!(code.chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn windows_close_after_their_attempts() {
        let mut w = PairingWindow::new(Default::default());
        assert!(w.is_open());
        w.attempts_left = 0;
        assert!(!w.is_open());
    }
}
