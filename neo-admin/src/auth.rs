//! Bearer-token authentication for `/api/*` routes.
//!
//! The presented token is compared against a stored SHA-256 digest in
//! constant time (the same pattern neo-validator uses for its admin
//! listener), so the comparison leaks neither content nor length.

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Digest-backed token verifier.
#[derive(Debug, Clone)]
pub(crate) struct AdminAuth {
    token_digest: [u8; 32],
}

impl AdminAuth {
    /// Builds the verifier from the static or ephemeral token.
    pub(crate) fn new(token: &str) -> Self {
        Self {
            token_digest: Sha256::digest(token.as_bytes()).into(),
        }
    }

    /// Constant-time token check.
    pub(crate) fn check(&self, presented: &str) -> bool {
        let presented_digest: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
        (self.token_digest.ct_eq(&presented_digest)).into()
    }
}

/// Warp rejection raised by [`super::api::require_auth`].
#[derive(Debug)]
pub(crate) struct Unauthorized;

impl warp::reject::Reject for Unauthorized {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_token_is_accepted() {
        let auth = AdminAuth::new("correct-horse-battery");
        assert!(auth.check("correct-horse-battery"));
    }

    #[test]
    fn wrong_token_is_rejected() {
        let auth = AdminAuth::new("correct-horse-battery");
        assert!(!auth.check("wrong-token"));
        assert!(!auth.check(""));
    }

    #[test]
    fn digest_comparison_is_length_insensitive() {
        // Tokens of different lengths hash to the same digest length; the
        // comparison must not short-circuit on length.
        let auth = AdminAuth::new("a");
        assert!(!auth.check("a longer token starting with a"));
    }
}
