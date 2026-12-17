//! Configuration types for the HTTP client (timeouts, proxy, and CA certificates).

use http::Uri;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::env::{self, VarError};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEFAULT_CLIENT_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration for building an [`HttpClient`](super::client::HttpClient): timeouts, proxy
/// settings, whether to capture TLS info and whether to follow redirects.
#[derive(Clone)]
pub struct HttpConfig {
    pub(crate) timeout: Duration,
    pub(crate) conn_timeout: Duration,
    pub(crate) proxy: ProxyConfig,
    pub(crate) tls_info: bool,
    pub(crate) follow_redirects: bool,
}
impl Default for HttpConfig {
    fn default() -> Self {
        HttpConfig {
            timeout: DEFAULT_CLIENT_TIMEOUT,
            conn_timeout: DEFAULT_CLIENT_TIMEOUT,
            proxy: ProxyConfig::default(),
            tls_info: false,
            follow_redirects: true,
        }
    }
}

impl HttpConfig {
    /// Creates a config with the given request `timeout`, connection `conn_timeout` and `proxy`
    /// settings (TLS info capture disabled, redirects followed).
    pub fn new(timeout: Duration, conn_timeout: Duration, proxy: ProxyConfig) -> Self {
        Self {
            timeout,
            conn_timeout,
            proxy,
            tls_info: false,
            follow_redirects: true,
        }
    }
    /// Returns a copy of this config with TLS info capture enabled.
    pub fn with_tls_info(self) -> Self {
        Self {
            tls_info: true,
            ..self
        }
    }
    /// Returns a copy of this config that follows redirects or not. When not, a 3xx answer is returned as is.
    pub fn with_follow_redirects(self, follow_redirects: bool) -> Self {
        Self {
            follow_redirects,
            ..self
        }
    }
}
const HTTP_PROXY_ENV_NAME: &str = "HTTP_PROXY";
const HTTPS_PROXY_ENV_NAME: &str = "HTTPS_PROXY";

/// Errors produced while resolving the proxy configuration.
#[derive(thiserror::Error, Debug)]
pub enum ProxyError {
    /// The configured proxy URL was not a valid URI.
    #[error("invalid proxy url '{0}': {1}")]
    InvalidUrl(String, String),
}

/// Type to represent an Url which can be used in proxy implementations.
/// It allows representing empty urls and perform basic uri validations.
#[derive(Debug, Default, PartialEq, Clone)]
struct ProxyUrl(Option<Uri>);

// We need custom Deserialize and Deserialize implementations since `http_serde` does not support Option, besides
// it allows us to customize the error.
impl<'de> Deserialize<'de> for ProxyUrl {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s: Option<String> = Option::deserialize(deserializer)?;
        let proxy_url = s
            .map(|s| Self::try_from(s.as_str()).map_err(serde::de::Error::custom))
            .transpose()?
            .unwrap_or_default();
        Ok(proxy_url)
    }
}

impl Serialize for ProxyUrl {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match &self.0 {
            Some(url) => serializer.serialize_some(url.to_string().as_str()),
            None => serializer.serialize_none(),
        }
    }
}

impl TryFrom<&str> for ProxyUrl {
    type Error = ProxyError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        if s.is_empty() {
            return Ok(Self(None));
        }
        let uri = s
            .parse::<Uri>()
            .map_err(|err| ProxyError::InvalidUrl(s.to_string(), err.to_string()))?;
        Ok(Self(Some(uri)))
    }
}

impl Display for ProxyUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(url) => write!(f, "{url}"),
            None => write!(f, ""),
        }
    }
}

impl ProxyUrl {
    fn is_empty(&self) -> bool {
        self.0.is_none()
    }
}

/// Proxy for Agent Control HTTP Clients.
/// The priority of the proxy configuration is as follows:
///
/// NR_AC_PROXY environment variable
/// proxy configuration option
/// HTTP_PROXY system environment variable
/// HTTPS_PROXY system environment variable
/// ```
/// # use newrelic_agent_control::http::config::ProxyConfig;
/// // The url will contain the value corresponding to the standard environment variables.
/// let proxy_config = ProxyConfig::default().try_with_url_from_env().unwrap();
/// ```
#[derive(Debug, Deserialize, Serialize, PartialEq, Clone, Default)]
pub struct ProxyConfig {
    /// Proxy URL proxy:
    /// `<protocol>://<user>:<password>@<host>:<port>`
    /// (All parts except host are optional)
    #[serde(default)]
    url: ProxyUrl,
    /// System path with the CA certificates in PEM format. All `.pem` files in the directory are read.
    #[serde(default)]
    ca_bundle_dir: PathBuf,
    /// System path with the CA certificate in PEM format.
    #[serde(default)]
    ca_bundle_file: PathBuf,
    /// When set to true, the HTTPS_PROXY and HTTP_PROXY environment variables are ignored, defaults to false.
    #[serde(default)]
    ignore_system_proxy: bool,
}

impl ProxyConfig {
    /// Returns the directory path containing CA certificates (`.pem` files) to trust.
    pub fn ca_bundle_dir(&self) -> &Path {
        self.ca_bundle_dir.as_path()
    }

    /// Returns the path to a single CA certificate file (PEM) to trust.
    pub fn ca_bundle_file(&self) -> &Path {
        self.ca_bundle_file.as_path()
    }

    /// Returns whether the `HTTP_PROXY`/`HTTPS_PROXY` environment variables are ignored.
    pub fn ignore_system_proxy(&self) -> bool {
        self.ignore_system_proxy
    }

    /// Returns a reference to the underlying uri representation of the proxy url
    pub fn url(&self) -> &Option<Uri> {
        &self.url.0
    }

    /// Returns a string representation of the proxy url.
    pub fn url_as_string(&self) -> String {
        self.url.to_string()
    }

    /// Returns a new instance whose url is taken from the standard environment variables if needed.
    pub fn try_with_url_from_env(self) -> Result<Self, ProxyError> {
        self.with_env_aware_url(env::var)
    }

    /// Returns a new instance setting up the using the provided `env_var` function to get it from the
    /// environment if required. It fails if the url from the environment is not valid.
    fn with_env_aware_url<F>(self, env_var: F) -> Result<Self, ProxyError>
    where
        F: Fn(&'static str) -> Result<String, VarError>,
    {
        if !self.url.is_empty() {
            return Ok(self);
        }
        if self.ignore_system_proxy {
            return Ok(self);
        }
        let url = env_var(HTTPS_PROXY_ENV_NAME)
            .or_else(|_| env_var(HTTP_PROXY_ENV_NAME))
            .unwrap_or_default()
            .as_str()
            .try_into()?;
        Ok(ProxyConfig { url, ..self })
    }
}

impl TryFrom<crate::cli::common::proxy_config::ProxyConfig> for ProxyConfig {
    type Error = ProxyError;

    fn try_from(value: crate::cli::common::proxy_config::ProxyConfig) -> Result<Self, Self::Error> {
        let url = value.proxy_url.unwrap_or_default();
        Ok(Self {
            url: ProxyUrl::try_from(url.as_str())?,
            ca_bundle_dir: PathBuf::from(value.proxy_ca_bundle_dir.unwrap_or_default()),
            ca_bundle_file: PathBuf::from(value.proxy_ca_bundle_file.unwrap_or_default()),
            ignore_system_proxy: value.ignore_system_proxy,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::ProxyError;
    use assert_matches::assert_matches;

    use super::{ProxyConfig, ProxyUrl};
    use std::{collections::HashMap, env::VarError, path::PathBuf};

    impl ProxyConfig {
        /// Convenient builder function for testing
        pub(crate) fn from_url(url: String) -> ProxyConfig {
            ProxyConfig {
                url: url.as_str().try_into().unwrap(),
                ..Default::default()
            }
        }

        pub(crate) fn new(
            url: &str,
            ca_bundle_dir: Option<String>,
            ca_bundle_file: Option<String>,
            ignore_system_proxy: bool,
        ) -> Self {
            Self {
                url: url.try_into().unwrap(),
                ca_bundle_dir: PathBuf::from(ca_bundle_dir.unwrap_or_default()),
                ca_bundle_file: PathBuf::from(ca_bundle_file.unwrap_or_default()),
                ignore_system_proxy,
            }
        }
    }

    #[test]
    fn test_deserialize_proxy_config() {
        struct TestCase {
            _name: &'static str,
            content: &'static str,
            expected: ProxyConfig,
        }

        impl TestCase {
            fn run(self) {
                let actual = serde_saphyr::from_str::<ProxyConfig>(self.content).unwrap();
                assert_eq!(self.expected, actual, "Test Name: {}", self._name);
            }
        }

        let test_cases = vec![
            TestCase {
                _name: "nothing",
                content: r#""#,
                expected: ProxyConfig::default(),
            },
            TestCase {
                _name: "just url",
                content: r#"url: "http://localhost:8888""#,
                expected: ProxyConfig {
                    url: "http://localhost:8888".try_into().unwrap(),
                    ..Default::default()
                },
            },
            TestCase {
                _name: "url with ca_bundle_dir",
                content: r#"
                    url: "http://localhost:8888"
                    ca_bundle_dir: "/path/to/ca_bundle"
                "#,
                expected: ProxyConfig {
                    url: "http://localhost:8888".try_into().unwrap(),
                    ca_bundle_dir: PathBuf::from("/path/to/ca_bundle"),
                    ..Default::default()
                },
            },
            TestCase {
                _name: "url with ca_bundle_file",
                content: r#"
                    url: "http://localhost:8888"
                    ca_bundle_file: "/path/to/ca_bundle.pem"
                "#,
                expected: ProxyConfig {
                    url: "http://localhost:8888".try_into().unwrap(),
                    ca_bundle_dir: PathBuf::default(),
                    ca_bundle_file: PathBuf::from("/path/to/ca_bundle.pem"),
                    ..Default::default()
                },
            },
            TestCase {
                _name: "url with ignore_system_proxy",
                content: r#"
                    url: "http://localhost:8888"
                    ignore_system_proxy: true
                "#,
                expected: ProxyConfig {
                    url: "http://localhost:8888".try_into().unwrap(),
                    ignore_system_proxy: true,
                    ..Default::default()
                },
            },
            TestCase {
                _name: "full configuration",
                content: r#"
                    url: "http://localhost:8888"
                    ca_bundle_dir: "/path/to/ca_bundle"
                    ca_bundle_file: "/path/to/ca_bundle.pem"
                    ignore_system_proxy: true
                "#,
                expected: ProxyConfig {
                    url: "http://localhost:8888".try_into().unwrap(),
                    ca_bundle_dir: PathBuf::from("/path/to/ca_bundle"),
                    ca_bundle_file: PathBuf::from("/path/to/ca_bundle.pem"),
                    ignore_system_proxy: true,
                },
            },
        ];

        for test_case in test_cases {
            test_case.run();
        }
    }

    #[test]
    fn test_system_proxy_values() {
        struct TestCase {
            name: &'static str,
            env_values: HashMap<&'static str, &'static str>,
            config: ProxyConfig,
            expected: ProxyUrl,
        }

        impl TestCase {
            fn run(&self) {
                let config = self.config.clone().with_env_aware_url(|k| {
                    self.env_values
                        .get(k)
                        .map(|v| v.to_string())
                        .ok_or(VarError::NotPresent)
                });
                assert_eq!(
                    config.unwrap().url,
                    self.expected,
                    "Test name {}",
                    self.name
                )
            }
        }
        let test_cases = [
            TestCase {
                name: "No system proxy configured and no proxy in config",
                env_values: HashMap::from([("SOME_OTHER", "env-variable")]),
                config: ProxyConfig::default(),
                expected: ProxyUrl::default(),
            },
            TestCase {
                name: "No system proxy configured and proxy url",
                env_values: HashMap::from([("SOME_OTHER", "env-variable")]),
                config: ProxyConfig::from_url("http://localhost:8888".to_string()),
                expected: "http://localhost:8888".try_into().unwrap(),
            },
            TestCase {
                name: "Config url proxy has priority over system proxy",
                env_values: HashMap::from([("HTTPS_PROXY", "http://other.proxy:9999")]),
                config: ProxyConfig::from_url("http://localhost:8888".to_string()),
                expected: "http://localhost:8888".try_into().unwrap(),
            },
            TestCase {
                name: "HTTPS_PROXY env variable value is used",
                env_values: HashMap::from([("HTTPS_PROXY", "http://other.proxy:9999")]),
                config: ProxyConfig::default(),
                expected: "http://other.proxy:9999".try_into().unwrap(),
            },
            TestCase {
                name: "HTTP_PROXY env variable value is used",
                env_values: HashMap::from([("HTTP_PROXY", "http://other.proxy:9999")]),
                config: ProxyConfig::default(),
                expected: "http://other.proxy:9999".try_into().unwrap(),
            },
            TestCase {
                name: "HTTPS_PROXY has more priority",
                env_values: HashMap::from([
                    ("HTTPS_PROXY", "http://one.proxy:9999"),
                    ("HTTP_PROXY", "http://other.proxy:9999"),
                ]),
                config: ProxyConfig::default(),
                expected: "http://one.proxy:9999".try_into().unwrap(),
            },
            TestCase {
                name: "System proxy is ignored when the corresponding configuration is set",
                env_values: HashMap::from([
                    ("HTTPS_PROXY", "http://one.proxy:9999"),
                    ("HTTP_PROXY", "http://other.proxy:9999"),
                ]),
                config: ProxyConfig {
                    ignore_system_proxy: true,
                    ..Default::default()
                },
                expected: ProxyUrl::default(),
            },
        ];

        for test_case in test_cases {
            test_case.run();
        }
    }

    #[test]
    fn invalid_system_proxy() {
        let config = ProxyConfig::default();
        let result = config.with_env_aware_url(|_| Ok("http://".to_string()));
        assert_matches!(result.unwrap_err(), ProxyError::InvalidUrl(s, _) => {
            assert_eq!(s, "http://".to_string())
        });
    }
}
