//! Fingerprint of the configuration a sub-agent runs with.

use crate::agent_type::agent_type_id::AgentTypeID;
use crate::values::yaml_config::YAMLConfig;
use aws_lc_rs::digest::{Context, SHA256};
use std::collections::{BTreeMap, HashMap};
use std::fmt::{self, Write};
use thiserror::Error;

/// Hex encoded SHA-256 of the values of a sub-agent and its agent type.
///
/// Unlike the [`Hash`](crate::opamp::remote_config::hash::Hash) of a remote config, which Fleet Control computes from the raw files and Agent
/// Control cannot compute again, it only depends on the parsed values and the agent type: it is the
/// same for local and remote configs with the same values and agent type, however they are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigHash(String);

impl ConfigHash {
    pub const LENGTH: usize = 64;

    pub fn new(values: &YAMLConfig, agent_type_id: &AgentTypeID) -> Self {
        // The values are kept in a `HashMap`, whose order changes between instances, so they are
        // sorted to serialize equal values to the same bytes. The nested maps of `serde_json` are
        // already sorted.
        let values: BTreeMap<String, serde_json::Value> =
            HashMap::from(values.clone()).into_iter().collect();
        let mut context = Context::new(&SHA256);
        context.update(agent_type_id.to_string().as_bytes());
        context.update(
            serde_json::to_string(&values)
                .unwrap_or_default()
                .as_bytes(),
        );
        Self(
            context
                .finish()
                .as_ref()
                .iter()
                .fold(String::new(), |mut hex, byte| {
                    let _ = write!(hex, "{byte:02x}");
                    hex
                }),
        )
    }
}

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

        assert_eq!(hash.to_string().len(), ConfigHash::LENGTH);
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
    #[case::uppercase(&"A".repeat(ConfigHash::LENGTH))]
    #[case::not_hexadecimal(&"g".repeat(ConfigHash::LENGTH))]
    fn test_try_from_rejects_what_is_not_a_hash(#[case] hash: &str) {
        assert_eq!(ConfigHash::try_from(hash), Err(InvalidConfigHash));
    }
}
