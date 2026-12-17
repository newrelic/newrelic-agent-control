//! Implementation of the check-connectivity command for the on-host cli.
//! Checks the endpoints Agent Control needs with its own HTTP client and proxy settings.
use crate::cli::common::{
    error::CliError,
    proxy_config::{ProxyConfig, ignore_system_proxy_parser},
    region::Region,
};
use crate::http::{
    client::{HttpClient, HttpResponseError},
    config::{HttpConfig, ProxyConfig as HttpProxyConfig},
};
use http::{Request, StatusCode, Uri};
use nr_auth::system_identity::input_data::environment::NewRelicEnvironment;
use std::{error::Error, time::Duration};
use tracing::{error, info};

const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// Checks that the endpoints needed by Agent Control are reachable.
#[derive(Debug, clap::Parser)]
pub struct Args {
    /// New Relic region
    #[arg(long, required = true, ignore_case = true)]
    region: Region,

    /// Also checks the system identity creation endpoint (not needed if already provisioned)
    #[arg(long, default_value_t = false)]
    check_identity_creation: bool,

    /// URL of the proxy to route outbound requests through
    #[arg(long)]
    proxy_url: Option<String>,

    /// Ignore the HTTPS_PROXY and HTTP_PROXY environment variables
    #[arg(long, default_value_t = false, value_parser = ignore_system_proxy_parser, action = clap::ArgAction::Set)]
    ignore_system_proxy: bool,
}

/// Errors checking a single endpoint.
#[derive(Debug, thiserror::Error)]
enum CheckError {
    /// The request could not be built, which is a bug and not a connectivity problem.
    #[error("building the request to {endpoint}: {source}")]
    BuildingRequest { endpoint: Uri, source: http::Error },
    /// The endpoint could not be reached, with the reason.
    #[error("{0}")]
    Unreachable(String),
}

impl From<CheckError> for CliError {
    fn from(err: CheckError) -> Self {
        CliError::Command(err.to_string())
    }
}

/// Fails if any endpoint cannot be reached.
pub fn check(args: Args) -> Result<(), CliError> {
    let proxy_config = HttpProxyConfig::try_from(ProxyConfig {
        proxy_url: args.proxy_url,
        ignore_system_proxy: args.ignore_system_proxy,
        ..Default::default()
    })
    .and_then(HttpProxyConfig::try_with_url_from_env)
    .map_err(|err| CliError::Command(format!("invalid proxy configuration: {err}")))?;

    // Redirects are not followed: the first answer already proves that the host is reachable and a
    // redirect target is not necessarily an endpoint AC uses (OpAMP redirects to the login page)
    let http_config =
        HttpConfig::new(PROBE_TIMEOUT, PROBE_TIMEOUT, proxy_config).with_follow_redirects(false);
    let client = HttpClient::new(http_config).map_err(|err| {
        CliError::Command(format!(
            "client error setting up the connectivity check: {err}"
        ))
    })?;

    check_endpoints(
        &client,
        &endpoints(args.region, args.check_identity_creation),
    )
}

/// OpAMP, public keys and token renewal endpoints, plus identity creation when requested.
fn endpoints(region: Region, check_identity_creation: bool) -> Vec<Uri> {
    let mut endpoints = vec![
        region.opamp_endpoint(),
        region.public_key_endpoint(),
        region.token_renewal_endpoint(),
    ];
    if check_identity_creation {
        endpoints.push(NewRelicEnvironment::from(region).identity_creation_endpoint());
    }
    endpoints
}

/// Checks every endpoint and logs the result of each one.
fn check_endpoints(client: &HttpClient, endpoints: &[Uri]) -> Result<(), CliError> {
    info!("Checking the connectivity to the Agent Control endpoints");

    let mut unreachable = 0;
    for endpoint in endpoints {
        let host = endpoint.host().unwrap_or_default();
        match check_endpoint(client, endpoint) {
            Ok(status) => info!(host, status = status.as_u16(), "Endpoint is reachable"),
            Err(CheckError::Unreachable(reason)) => {
                unreachable += 1;
                error!(host, "Endpoint is not reachable: {reason}")
            }
            Err(err @ CheckError::BuildingRequest { .. }) => return Err(err.into()),
        }
    }

    if unreachable > 0 {
        return Err(CliError::Connectivity(format!(
            "{unreachable} of {} endpoints needed by Agent Control could not be reached, check the proxy and network configuration",
            endpoints.len()
        )));
    }
    info!("All the Agent Control endpoints are reachable");
    Ok(())
}

/// A GET request is enough to know if the endpoint can be reached.
/// Any status counts as reachable, even 401 or 405, except the gateway errors.
fn check_endpoint(client: &HttpClient, endpoint: &Uri) -> Result<StatusCode, CheckError> {
    let request =
        Request::get(endpoint)
            .body(Vec::new())
            .map_err(|source| CheckError::BuildingRequest {
                endpoint: endpoint.clone(),
                source,
            })?;

    match client.send(request) {
        Ok(response) => Ok(response.status()),
        Err(HttpResponseError::UnsuccessfulResponse { status_code, .. })
            if is_gateway_error(status_code) =>
        {
            Err(CheckError::Unreachable(format!(
                "it answered HTTP {}, the service or a gateway in front of it cannot serve requests",
                status_code.as_u16()
            )))
        }
        Err(HttpResponseError::UnsuccessfulResponse { status_code, .. }) => Ok(status_code),
        Err(err) => Err(CheckError::Unreachable(explain(&error_chain(&err)))),
    }
}

fn is_gateway_error(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT
    )
}

/// The causes of the error, from the outermost to the root cause.
/// The error itself is left out because its message already contains the first cause.
fn error_chain(err: &dyn Error) -> Vec<String> {
    let mut chain = Vec::new();
    let mut source = err.source();
    while let Some(cause) = source {
        chain.push(cause.to_string());
        source = cause.source();
    }
    chain
}

/// Describes a transport error with its full chain, preceded by a suggestion when it is a known failure.
fn explain(chain: &[String]) -> String {
    let detail = chain.join(": ");
    match KnownFailure::find(&detail.to_lowercase()) {
        Some(failure) => format!("{} ({detail})", failure.suggestion()),
        None => detail,
    }
}

/// Known failures whose own message does not say what to check.
#[derive(Debug, Clone, Copy, PartialEq)]
enum KnownFailure {
    TlsCertificate,
    ProxyAuthentication,
    ProxyTunnel,
}

impl KnownFailure {
    /// In order of priority.
    const ALL: [KnownFailure; 3] = [
        KnownFailure::TlsCertificate,
        KnownFailure::ProxyAuthentication,
        KnownFailure::ProxyTunnel,
    ];

    /// Text that identifies the failure in the lowercase error chain.
    fn pattern(self) -> &'static str {
        match self {
            KnownFailure::TlsCertificate => "certificate",
            KnownFailure::ProxyAuthentication => "proxy authorization required",
            KnownFailure::ProxyTunnel => "tunnel error: unsuccessful",
        }
    }

    fn suggestion(self) -> &'static str {
        match self {
            KnownFailure::TlsCertificate => {
                "possible TLS certificate problem. If the proxy inspects TLS, its CA must be in the system trust store"
            }
            KnownFailure::ProxyAuthentication => "the proxy requires authentication (HTTP 407)",
            KnownFailure::ProxyTunnel => {
                "the proxy refused the connection, check that it allows this host"
            }
        }
    }

    fn find(chain: &str) -> Option<KnownFailure> {
        Self::ALL
            .into_iter()
            .find(|failure| chain.contains(failure.pattern()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use clap::{Args as _, FromArgMatches};
    use httpmock::{Method::GET, MockServer};
    use rstest::rstest;
    use std::net::TcpListener;

    fn client(proxy: HttpProxyConfig) -> HttpClient {
        HttpClient::new(
            HttpConfig::new(Duration::from_secs(5), Duration::from_secs(5), proxy)
                .with_follow_redirects(false),
        )
        .unwrap()
    }

    /// Returns a local address nothing listens on.
    fn closed_address() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        format!("http://{address}")
    }

    // The URLs of each region are tested in region.rs
    #[rstest]
    #[case::us(Region::US)]
    #[case::eu(Region::EU)]
    #[case::jp(Region::JP)]
    #[case::staging(Region::STAGING)]
    fn test_endpoints(#[case] region: Region) {
        let expected = vec![
            region.opamp_endpoint(),
            region.public_key_endpoint(),
            region.token_renewal_endpoint(),
        ];

        assert_eq!(endpoints(region, false), expected);
    }

    // The identity creation URL comes from nr-auth, so it is not tested in region.rs
    #[rstest]
    #[case::us(Region::US, "https://api.newrelic.com/graphql")]
    #[case::eu(Region::EU, "https://api.eu.newrelic.com/graphql")]
    #[case::staging(Region::STAGING, "https://staging-api.newrelic.com/graphql")]
    fn test_endpoints_with_identity_creation(#[case] region: Region, #[case] identity_url: &str) {
        let mut expected = endpoints(region, false);
        expected.push(identity_url.parse().unwrap());

        assert_eq!(endpoints(region, true), expected);
    }

    #[test]
    fn test_args_require_the_region() {
        let cmd = Args::augment_args(clap::Command::new("test").no_binary_name(true));

        assert!(cmd.try_get_matches_from(Vec::<&str>::new()).is_err());
    }

    #[test]
    fn test_args() {
        let cmd = Args::augment_args(clap::Command::new("test").no_binary_name(true));
        let matches = cmd
            .try_get_matches_from(
                "--region EU --check-identity-creation --proxy-url http://proxy:3128 --ignore-system-proxy true"
                    .split_ascii_whitespace(),
            )
            .expect("arguments should be valid");
        let args = Args::from_arg_matches(&matches).expect("should create the struct back");

        assert_eq!(args.region, Region::EU);
        assert!(args.check_identity_creation);
        assert_eq!(args.proxy_url, Some("http://proxy:3128".to_string()));
        assert!(args.ignore_system_proxy);
    }

    #[test]
    fn test_args_accept_empty_proxy_values() {
        let cmd = Args::augment_args(clap::Command::new("test").no_binary_name(true));
        let matches = cmd
            .try_get_matches_from(["--region=us", "--proxy-url=", "--ignore-system-proxy="])
            .expect("arguments should be valid");
        let args = Args::from_arg_matches(&matches).expect("should create the struct back");

        assert_eq!(args.proxy_url, Some(String::new()));
        assert!(!args.ignore_system_proxy);
    }

    #[rstest]
    #[case("--proxy-ca-bundle-file")]
    #[case("--proxy-ca-bundle-dir")]
    fn test_args_do_not_accept_the_proxy_ca_options(#[case] option: &str) {
        let cmd = Args::augment_args(clap::Command::new("test").no_binary_name(true));

        assert!(
            cmd.try_get_matches_from(["--region", "us", option, "/ca.pem"])
                .is_err()
        );
    }

    #[rstest]
    #[case::ok(200)]
    #[case::unauthorized(401)]
    fn test_check_endpoint_reachable_with_any_status_but_gateway_errors(#[case] status: u16) {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/endpoint");
            then.status(status);
        });
        let endpoint: Uri = server.url("/endpoint").parse().unwrap();

        let status_code = check_endpoint(&client(HttpProxyConfig::default()), &endpoint).unwrap();

        assert_eq!(status_code, StatusCode::from_u16(status).unwrap());
    }

    #[test]
    fn test_check_endpoint_does_not_follow_redirects() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/endpoint");
            then.status(302).header("Location", server.url("/login"));
        });
        let login = server.mock(|when, then| {
            when.method(GET).path("/login");
            then.status(200);
        });
        let endpoint: Uri = server.url("/endpoint").parse().unwrap();

        let status_code = check_endpoint(&client(HttpProxyConfig::default()), &endpoint).unwrap();

        assert_eq!(status_code, StatusCode::FOUND);
        login.assert_calls(0);
    }

    #[rstest]
    #[case::bad_gateway(502)]
    #[case::service_unavailable(503)]
    #[case::gateway_timeout(504)]
    fn test_check_endpoint_gateway_errors_are_unreachable(#[case] status: u16) {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/endpoint");
            then.status(status);
        });
        let endpoint: Uri = server.url("/endpoint").parse().unwrap();

        let result = check_endpoint(&client(HttpProxyConfig::default()), &endpoint);

        assert_matches!(result, Err(CheckError::Unreachable(reason)) => {
            assert!(reason.contains(&format!("HTTP {status}")), "unexpected reason: {reason}");
        });
    }

    #[rstest]
    #[case::direct(HttpProxyConfig::default(), closed_address())]
    #[case::through_proxy(
        HttpProxyConfig::from_url(closed_address()),
        "https://opamp.service.newrelic.com/v1/opamp".to_string()
    )]
    fn test_check_endpoint_connection_refused(
        #[case] proxy: HttpProxyConfig,
        #[case] endpoint: String,
    ) {
        let endpoint: Uri = endpoint.parse().unwrap();

        let result = check_endpoint(&client(proxy), &endpoint);

        // The OS message differs per platform, but always says that the connection was refused
        assert_matches!(result, Err(CheckError::Unreachable(reason)) => {
            assert!(reason.to_lowercase().contains("refused"), "unexpected reason: {reason}");
        });
    }

    #[test]
    fn test_building_request_error_is_a_command_error() {
        let source = Request::builder().uri("invalid uri").body(()).unwrap_err();
        let err = CheckError::BuildingRequest {
            endpoint: "https://host.test/".parse().unwrap(),
            source,
        };

        assert_matches!(CliError::from(err), CliError::Command(message) => {
            assert!(
                message.starts_with("building the request to https://host.test/"),
                "unexpected message: {message}"
            );
        });
    }

    // The chains are the ones reported by the HTTP client for each failure.
    #[rstest]
    #[case::untrusted_certificate(
        "client error (connect): invalid peer certificate: unknownissuer",
        Some(KnownFailure::TlsCertificate)
    )]
    #[case::proxy_authentication(
        "client error (connect): tunnel error: proxy authorization required",
        Some(KnownFailure::ProxyAuthentication)
    )]
    #[case::proxy_refuses_tunnel(
        "client error (connect): tunnel error: unsuccessful",
        Some(KnownFailure::ProxyTunnel)
    )]
    #[case::unknown_failure("client error (connect): tcp connect error: connection refused", None)]
    fn test_find_known_failure(#[case] chain: &str, #[case] expected: Option<KnownFailure>) {
        assert_eq!(KnownFailure::find(chain), expected);
    }

    #[rstest]
    #[case::known_failure(
        &["error sending request", "tunnel error: unsuccessful"],
        format!(
            "{} (error sending request: tunnel error: unsuccessful)",
            KnownFailure::ProxyTunnel.suggestion()
        )
    )]
    #[case::unknown_failure(
        &["error sending request", "tcp connect error", "Connection refused"],
        "error sending request: tcp connect error: Connection refused".to_string()
    )]
    fn test_explain(#[case] chain: &[&str], #[case] expected: String) {
        let chain: Vec<String> = chain.iter().map(ToString::to_string).collect();

        assert_eq!(explain(&chain), expected);
    }

    #[test]
    fn test_error_chain_lists_all_the_causes() {
        #[derive(Debug, thiserror::Error)]
        #[error("root")]
        struct Root;
        #[derive(Debug, thiserror::Error)]
        #[error("middle")]
        struct Middle(#[source] Root);
        #[derive(Debug, thiserror::Error)]
        #[error("outer")]
        struct Outer(#[source] Middle);

        let chain = error_chain(&Outer(Middle(Root)));

        assert_eq!(chain, vec!["middle".to_string(), "root".to_string()]);
    }

    #[test]
    fn test_check_endpoints_ok() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET);
            then.status(401);
        });
        let endpoints = vec![
            server.url("/one").parse().unwrap(),
            server.url("/two").parse().unwrap(),
        ];

        let result = check_endpoints(&client(HttpProxyConfig::default()), &endpoints);

        assert_matches!(result, Ok(()));
    }

    #[test]
    fn test_check_endpoints_reports_all_the_unreachable_ones() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/up");
            then.status(200);
        });
        let endpoints = vec![
            server.url("/up").parse().unwrap(),
            format!("{}/down", closed_address()).parse().unwrap(),
            format!("{}/down", closed_address()).parse().unwrap(),
        ];

        let result = check_endpoints(&client(HttpProxyConfig::default()), &endpoints);

        assert_matches!(result, Err(CliError::Connectivity(message)) => {
            assert!(message.starts_with("2 of 3 endpoints"), "unexpected message: {message}");
        });
    }
}
