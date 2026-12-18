//! Builder for the OpAMP HTTP client, including authentication and protobuf headers.
use http::header::CONTENT_TYPE;
use http::{HeaderMap, HeaderValue};
use std::sync::OnceLock;
use std::time::Duration;
use tracing::error;

use crate::agent_control::config::OpAMPClientConfig;
use crate::http::client::{HttpBuildError, HttpClient};
use crate::http::config::HttpConfig;
use crate::http::config::ProxyConfig;
use crate::opamp::auth::token_retriever::TokenRetrieverImpl;
use crate::opamp::http::client::HttpOpAMPClient;
use crate::opamp::secret_retriever::OpampSecretRetriever;
use opamp_client::http::http_client::HttpClient as OpampHttpClient;

/// Default client timeout is 30 seconds
const DEFAULT_CLIENT_TIMEOUT: Duration = Duration::from_secs(30);

/// Errors produced while building the OpAMP HTTP client.
#[derive(thiserror::Error, Debug)]
pub enum HttpClientBuilderError {
    /// The OpAMP HTTP client could not be built.
    #[error("error building the OpAMP HTTP client: {0}")]
    BuildingError(String),
}

/// Builds the HTTP client used by the OpAMP client.
pub trait HttpClientBuilder {
    /// The HTTP client type produced by this builder.
    type Client: OpampHttpClient + Send + Sync + 'static;

    /// Builds the HTTP client.
    fn build(&self) -> Result<Self::Client, HttpClientBuilderError>;
}

/// Builds an [`HttpClient`] once and hands out clones afterwards.
///
/// Building a client loads and parses the platform's whole CA bundle, which dominated Agent
/// Control's CPU and allocations whenever sub-agents were created or restarted. The clones share
/// one connection pool and TLS root store, so a CA bundle changed on disk is picked up when Agent
/// Control restarts, not when a sub-agent does.
#[derive(Debug, Clone, Default)]
struct SharedHttpClient(OnceLock<HttpClient>);

impl SharedHttpClient {
    /// Returns a clone of the shared client, building it with `build` on first use. A failed build
    /// is not remembered, so the next call tries again.
    fn get_or_build(
        &self,
        build: impl FnOnce() -> Result<HttpClient, HttpBuildError>,
    ) -> Result<HttpClient, HttpBuildError> {
        if let Some(client) = self.0.get() {
            return Ok(client.clone());
        }
        // Two concurrent first calls may both build; `get_or_init` keeps the first one stored.
        let built = build()?;
        Ok(self.0.get_or_init(|| built).clone())
    }
}

/// Default [`HttpClientBuilder`] that builds an authenticated OpAMP HTTP client.
#[derive(Debug, Clone)]
pub struct OpAMPHttpClientBuilder<R> {
    opamp_config: OpAMPClientConfig,
    proxy_config: ProxyConfig,
    secret_retriever: R,
    http_client: SharedHttpClient,
}

impl<R> OpAMPHttpClientBuilder<R>
where
    R: OpampSecretRetriever,
{
    /// Creates a builder from the OpAMP config, proxy config and secret retriever.
    pub fn new(
        opamp_config: OpAMPClientConfig,
        proxy_config: ProxyConfig,
        secret_retriever: R,
    ) -> Self {
        Self {
            opamp_config,
            proxy_config,
            secret_retriever,
            http_client: SharedHttpClient::default(),
        }
    }

    /// Return the headers from the configuration + the Content-Type header
    /// necessary for OpAMP (application/x-protobuf)
    fn headers(&self) -> HeaderMap {
        let mut headers = self.opamp_config.headers.clone();
        // Add headers for protobuf wire format communication
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/x-protobuf"),
        );
        headers
    }
}

impl<R> HttpClientBuilder for OpAMPHttpClientBuilder<R>
where
    R: OpampSecretRetriever,
{
    type Client = HttpOpAMPClient<TokenRetrieverImpl>;

    /// Build the HTTP Client. It will contain a Token Retriever, so in all
    /// post requests a Token will be retrieved from Identity System Service
    /// and injected as authorization header.
    fn build(&self) -> Result<Self::Client, HttpClientBuilderError> {
        let http_config = HttpConfig::new(
            DEFAULT_CLIENT_TIMEOUT,
            DEFAULT_CLIENT_TIMEOUT,
            self.proxy_config.clone(),
        );
        let url = self.opamp_config.endpoint.clone();
        let headers = self.headers();
        let client = self
            .http_client
            .get_or_build(|| HttpClient::new(http_config))?;
        let token_retriever = TokenRetrieverImpl::try_build(
            self.opamp_config.clone().auth_config,
            &self.secret_retriever,
            self.proxy_config.clone(),
        )
        .inspect_err(|err| error!("Could not build OpAMP's token retriever: {err}"))
        .map_err(|e| {
            HttpClientBuilderError::BuildingError(format!(
                "error trying to build OpAMP's token retriever: {e}"
            ))
        })?;

        Ok(HttpOpAMPClient::new(client, url, headers, token_retriever))
    }
}

impl From<HttpBuildError> for HttpClientBuilderError {
    fn from(err: HttpBuildError) -> Self {
        Self::BuildingError(err.to_string())
    }
}

#[cfg(test)]
#[allow(missing_docs)]
pub(crate) mod tests {
    use assert_matches::assert_matches;
    use http::Response;
    use mockall::mock;
    use opamp_client::operation::settings::StartSettings;
    use opamp_client::{StartedClient, http::HttpClientError};

    use crate::opamp::client_builder::{OpAMPClientBuilderError, PollInterval};
    use crate::opamp::{
        client_builder::{BuildOpAMPClient, OpAMPClientBuilder},
        effective_config::loader::tests::{
            MockEffectiveConfigLoader, MockEffectiveConfigLoaderBuilder,
        },
    };
    use crate::sub_agent::identity::AgentIdentity;

    use super::*;

    #[test]
    fn shared_http_client_builds_only_once() {
        let shared = SharedHttpClient::default();
        let mut builds = 0;
        for _ in 0..3 {
            shared
                .get_or_build(|| {
                    builds += 1;
                    HttpClient::new(HttpConfig::default())
                })
                .unwrap();
        }
        assert_eq!(builds, 1);
    }

    #[test]
    fn shared_http_client_retries_after_a_failed_build() {
        let shared = SharedHttpClient::default();
        let failed = shared.get_or_build(|| Err(HttpBuildError::ClientBuilder("boom".into())));
        assert_matches!(failed, Err(HttpBuildError::ClientBuilder(_)));

        let mut builds = 0;
        shared
            .get_or_build(|| {
                builds += 1;
                HttpClient::new(HttpConfig::default())
            })
            .unwrap();
        assert_eq!(builds, 1);
    }

    // Mock the HttpClient
    mock! {
        pub HttpClient {}
        impl OpampHttpClient for HttpClient {
            fn post(&self, body: Vec<u8>) -> Result<Response<Vec<u8>>, HttpClientError>;
        }
    }

    // Mock the builder
    mock! {
        pub HttpClientBuilder {}
        impl HttpClientBuilder for HttpClientBuilder {
            type Client = MockHttpClient;
            fn build(&self) -> Result<MockHttpClient, HttpClientBuilderError>;
        }
    }

    #[test]
    fn test_default_http_client_builder() {
        let mut http_client = MockHttpClient::default();
        let mut http_builder = MockHttpClientBuilder::new();

        let mut effective_config_loader_builder = MockEffectiveConfigLoaderBuilder::new();
        effective_config_loader_builder
            .expect_build()
            .once()
            .return_once(|_| MockEffectiveConfigLoader::default());

        http_client // Define http client behavior for this test
            .expect_post()
            .times(1 + 1) // first message + drop
            .returning(|_| Ok(Response::new(vec![])));
        // Define http builder behavior for this test
        http_builder
            .expect_build()
            .once()
            .return_once(|| Ok(http_client));

        let builder = OpAMPClientBuilder::new(
            PollInterval::default(),
            http_builder,
            effective_config_loader_builder,
        );

        let (started_client, _consumer) = builder
            .build_and_start(
                AgentIdentity::new_agent_control_identity(),
                StartSettings::default(),
            )
            .unwrap();

        // gracefully shutdown the all threads to avoid mocks panicking go unnoticed
        started_client.stop().unwrap();
    }

    #[test]
    fn test_default_http_client_builder_error() {
        let mut http_builder = MockHttpClientBuilder::new();
        let mut effective_config_loader_builder = MockEffectiveConfigLoaderBuilder::new();
        effective_config_loader_builder.expect_build().never();

        // Define http builder behavior for this test
        http_builder.expect_build().once().return_once(|| {
            Err(HttpClientBuilderError::BuildingError(String::from(
                "bad config",
            )))
        });

        let builder = OpAMPClientBuilder::new(
            PollInterval::default(),
            http_builder,
            effective_config_loader_builder,
        );
        let actual_client = builder.build_and_start(
            AgentIdentity::new_agent_control_identity(),
            StartSettings::default(),
        );

        assert!(actual_client.is_err());

        let Err(err) = actual_client else {
            // I need to do this because this type doesn't implement Debug, TODO fix in opamp-rs!
            panic!("Expected an error");
        };
        assert_matches!(err, OpAMPClientBuilderError::HttpClientBuilderError(_));
    }
}
