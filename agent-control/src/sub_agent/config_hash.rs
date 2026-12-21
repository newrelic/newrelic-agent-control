//! Fingerprint of the configuration a sub-agent runs with.

use crate::agent_type::agent_type_id::AgentTypeID;
use crate::values::yaml_config::YAMLConfig;
use aws_lc_rs::digest::{Context, SHA256};
use std::collections::BTreeMap;
use std::fmt;
use thiserror::Error;

/// Hex encoded SHA-256 of the values of a sub-agent and its agent type.
///
/// Unlike the [`Hash`](crate::opamp::remote_config::hash::Hash) of a remote config, which Fleet Control computes from the raw files and Agent
/// Control cannot compute again, it only depends on the parsed values and the agent type: it is the
/// same for local and remote configs with the same values and agent type, however they are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigHash([u8; ConfigHash::DIGEST_LENGTH]);

impl ConfigHash {
    /// Size in bytes of the digest.
    const DIGEST_LENGTH: usize = 32;
    /// Size in hex encoded digest characters.
    const HEX_DIGEST_LENGTH: usize = Self::DIGEST_LENGTH * 2;

    pub fn new(values: &YAMLConfig, agent_type_id: &AgentTypeID) -> Self {
        let mut context = Context::new(&SHA256);
        context.update(agent_type_id.to_string().as_bytes());

        let sorted: BTreeMap<&String, &serde_json::Value> = values.iter().collect();
        context.update(
            serde_json::to_string(&sorted)
                // Serialization cannot fail, as we are serializing the data
                // from a YAMLConfig, which is already parsed and valid.
                .unwrap_or_default()
                .as_bytes(),
        );

        let mut digest = [0; Self::DIGEST_LENGTH];
        digest.copy_from_slice(context.finish().as_ref());

        Self(digest)
    }
}

#[derive(Debug, Error, PartialEq)]
#[error("invalid config hash")]
pub struct InvalidConfigHash;

impl TryFrom<&str> for ConfigHash {
    type Error = InvalidConfigHash;

    /// Tries to create a `ConfigHash` from a Hex encoded SHA-256 digest.
    fn try_from(hash: &str) -> Result<Self, Self::Error> {
        let is_lower_hex = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
        if hash.len() != Self::HEX_DIGEST_LENGTH || !hash.bytes().all(is_lower_hex) {
            return Err(InvalidConfigHash);
        }

        let mut digest = [0; Self::DIGEST_LENGTH];
        for (byte, pair) in digest.iter_mut().zip(hash.as_bytes().chunks(2)) {
            let pair = std::str::from_utf8(pair).map_err(|_| InvalidConfigHash)?;
            *byte = u8::from_str_radix(pair, 16).map_err(|_| InvalidConfigHash)?;
        }

        Ok(Self(digest))
    }
}

impl fmt::Display for ConfigHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use rstest::rstest;

    fn agent_type(id: &str) -> AgentTypeID {
        AgentTypeID::try_from(id).unwrap()
    }

    fn values(yaml: &str) -> YAMLConfig {
        YAMLConfig::try_from(yaml).unwrap()
    }

    impl ConfigHash {
        pub fn test_default() -> Self {
            Self::test("default")
        }

        pub fn test(seed: &str) -> Self {
            Self::new(
                &values(&format!("seed: {seed}")),
                &agent_type("ns/test:0.1.0"),
            )
        }
    }

    #[test]
    fn test_hash_is_valid_and_converts_back() {
        let hash = ConfigHash::test_default();

        assert_eq!(hash.to_string().len(), ConfigHash::HEX_DIGEST_LENGTH);
        assert_eq!(ConfigHash::try_from(hash.to_string().as_str()), Ok(hash));
    }

    #[test]
    fn test_same_values_and_agent_type_give_the_same_hash_whatever_the_key_order() {
        let keys: Vec<String> = (0..50).map(|i| format!("key{i}: {i}")).collect();
        let reversed: Vec<String> = keys.iter().rev().cloned().collect();
        let agent_type = agent_type("ns/test:0.1.0");

        assert_eq!(
            ConfigHash::new(&values(&keys.join("\n")), &agent_type),
            ConfigHash::new(&values(&reversed.join("\n")), &agent_type),
        );
    }

    #[test]
    fn test_same_values_give_the_same_hash_whatever_the_order_of_nested_keys() {
        let agent_type = agent_type("ns/test:0.1.0");

        assert_eq!(
            ConfigHash::new(
                &values("nested:\n  one: 1\n  two:\n    a: 1\n    b: 2\n"),
                &agent_type
            ),
            ConfigHash::new(
                &values("nested:\n  two:\n    b: 2\n    a: 1\n  one: 1\n"),
                &agent_type
            ),
        );
    }

    #[test]
    fn test_different_values_give_a_different_hash() {
        let agent_type = agent_type("ns/test:0.1.0");

        assert_ne!(
            ConfigHash::new(&values("a: 1"), &agent_type),
            ConfigHash::new(&values("a: 2"), &agent_type),
        );
    }

    #[test]
    fn test_different_agent_type_gives_a_different_hash() {
        let values = values("a: 1");

        assert_ne!(
            ConfigHash::new(&values, &agent_type("ns/test:0.1.0")),
            ConfigHash::new(&values, &agent_type("ns/test:0.1.1")),
        );
    }

    #[rstest]
    #[case::empty("")]
    #[case::too_short("abc")]
    #[case::uppercase(&"A".repeat(ConfigHash::HEX_DIGEST_LENGTH))]
    #[case::not_hexadecimal(&"g".repeat(ConfigHash::HEX_DIGEST_LENGTH))]
    fn test_try_from_rejects_what_is_not_a_hash(#[case] hash: &str) {
        assert_eq!(ConfigHash::try_from(hash), Err(InvalidConfigHash));
    }
}
