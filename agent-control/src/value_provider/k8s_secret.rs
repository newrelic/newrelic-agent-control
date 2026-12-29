//! Value provider that reads secrets from Kubernetes secrets.

use std::str::FromStr;
use std::sync::Arc;

use thiserror::Error;

use crate::k8s::client::{K8sClient, SyncK8sClient};
use crate::value_provider::ValueProvider;

/// Error returned when a Kubernetes secret cannot be resolved.
#[derive(Debug, Error)]
#[error("resolving k8s secret: {0}")]
pub struct K8sSecretProviderError(String);

/// A value provider that retrieves secrets from Kubernetes.
pub struct K8sSecretProvider<C: K8sClient = SyncK8sClient> {
    k8s_client: Arc<C>,
}

impl K8sSecretProvider {
    /// Helper to construct the secret path string expected by get_secret.
    /// Format: namespace:name:key
    pub fn build_secret_path(namespace: &str, name: &str, key: &str) -> String {
        format!("{namespace}:{name}:{key}")
    }
}

impl<C: K8sClient> K8sSecretProvider<C> {
    /// Creates a new [`K8sSecretProvider`] backed by the given Kubernetes client.
    pub fn new(k8s_client: Arc<C>) -> Self {
        K8sSecretProvider { k8s_client }
    }
}

impl<C: K8sClient> ValueProvider for K8sSecretProvider<C> {
    type Error = K8sSecretProviderError;

    fn get_value(&self, secret_path: &str) -> Result<String, Self::Error> {
        let K8sSecretPath {
            namespace,
            name,
            key,
        } = secret_path.parse::<K8sSecretPath>()?;

        self.k8s_client
            .get_secret_key(&name, &namespace, &key)
            .map_err(|err| K8sSecretProviderError(format!("getting {secret_path} secret: {err}")))?
            .ok_or_else(|| K8sSecretProviderError(format!("'{secret_path}' secret not found")))
    }
}

/// Represents a Kubernetes secret path in the format `<namespace>:<name>:<key>`.
#[derive(Debug)]
pub struct K8sSecretPath {
    namespace: String,
    name: String,
    key: String,
}

/// Converts a format like `<namespace>:<name>:<key>` into a [K8sSecretPath].
impl FromStr for K8sSecretPath {
    type Err = K8sSecretProviderError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = value.split(':').collect();
        if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
            return Err(K8sSecretProviderError(format!(
                "secret path '{value}' does not have a valid format '<namespace>:<name>:<key>'"
            )));
        }
        Ok(K8sSecretPath {
            namespace: parts[0].to_string(),
            name: parts[1].to_string(),
            key: parts[2].to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case("ns:name:key", "ns", "name", "key")]
    #[case("-:-:-", "-", "-", "-")]
    fn test_valid_secret_paths(
        #[case] input: &str,
        #[case] expected_namespace: &str,
        #[case] expected_name: &str,
        #[case] expected_key: &str,
    ) {
        let result = input.parse::<K8sSecretPath>().unwrap();

        assert_eq!(result.namespace, expected_namespace);
        assert_eq!(result.name, expected_name);
        assert_eq!(result.key, expected_key);
    }

    #[rstest]
    #[case("missingparameter")]
    #[case("missing:parameter")]
    #[case("more:than:three:parameters")]
    #[case("::")]
    #[case("ns:name:")]
    #[case("ns::key")]
    #[case(":name:key")]
    #[case("")]
    fn test_invalid_secret_paths(#[case] input: &str) {
        let result = input.parse::<K8sSecretPath>();

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("does not have a valid format")
        );
    }
}
