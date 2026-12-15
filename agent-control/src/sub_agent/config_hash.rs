//! Fingerprint of what a sub-agent runs.

use crate::agent_type::runtime_config::rendered::Runtime;
use sha2::{Digest, Sha256};
use std::fmt::{self, Write};
use thiserror::Error;

/// Hex encoded SHA-256 of the rendered runtime of a sub-agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigHash(String);

impl ConfigHash {
    pub const LENGTH: usize = 64;

    pub fn from_runtime(runtime: &Runtime) -> Result<Self, serde_json::Error> {
        let runtime = serde_json::to_value(runtime)?;
        Ok(Self::sha256_of(runtime.to_string()))
    }

    fn sha256_of(content: impl AsRef<[u8]>) -> Self {
        Self(
            Sha256::digest(content)
                .iter()
                .fold(String::new(), |mut hex, byte| {
                    let _ = write!(hex, "{byte:02x}");
                    hex
                }),
        )
    }
}

/// The text is not a config hash: 64 lowercase hexadecimal digits.
#[derive(Debug, Error, PartialEq)]
#[error("invalid config hash")]
pub struct InvalidConfigHash;

impl TryFrom<&str> for ConfigHash {
    type Error = InvalidConfigHash;

    /// Tries to create a `ConfigHash` from a Hex encoded SHA-256 digest.
    fn try_from(hash: &str) -> Result<Self, Self::Error> {
        let valid = hash.len() == Self::LENGTH
            && hash
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
        valid
            .then(|| Self(hash.to_string()))
            .ok_or(InvalidConfigHash)
    }
}

impl fmt::Display for ConfigHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use rstest::rstest;

    impl ConfigHash {
        pub fn test_default() -> Self {
            Self::test("default")
        }

        pub fn test(seed: &str) -> Self {
            Self::sha256_of(seed)
        }
    }

    #[test]
    fn hash_is_valid_and_converts_back() {
        let hash = ConfigHash::test_default();

        assert_eq!(hash.to_string().len(), ConfigHash::LENGTH);
        assert_eq!(ConfigHash::try_from(hash.to_string().as_str()), Ok(hash));
    }

    #[test]
    fn different_seeds_give_different_hashes() {
        assert_ne!(ConfigHash::test("a"), ConfigHash::test("b"));
    }

    #[rstest]
    #[case::empty("")]
    #[case::too_short("abc")]
    #[case::uppercase(&"A".repeat(ConfigHash::LENGTH))]
    #[case::not_hexadecimal(&"g".repeat(ConfigHash::LENGTH))]
    fn try_from_rejects_what_is_not_a_hash(#[case] hash: &str) {
        assert_eq!(ConfigHash::try_from(hash), Err(InvalidConfigHash));
    }
}
