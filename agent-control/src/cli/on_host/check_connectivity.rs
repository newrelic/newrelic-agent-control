//! Implementation of the check-connectivity command for the on-host cli.
//!
//! It checks that the New Relic endpoints Agent Control needs answer, using the same HTTP client, proxy
//! and CA settings Agent Control uses, and reports why when they do not.
use crate::cli::common::{error::CliError, proxy_config::ProxyConfig, region::Region};
use crate::http::{
    client::{HttpClient, HttpResponseError},
    config::{HttpConfig, ProxyConfig as HttpProxyConfig},
};
use http::{Method, Request, StatusCode, Uri};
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

    /// Also checks the endpoint used to create the system identity. It is not needed when the
    /// system identity is already provisioned.
    #[arg(long, default_value_t = false)]
    check_identity_creation: bool,

    /// Proxy configuration
    #[command(flatten)]
    proxy_config: Option<ProxyConfig>,
}

/// Result of probing a single endpoint.
#[derive(Debug, PartialEq)]
enum ProbeOutcome {
    /// The endpoint answered. Any status counts, even an error one such as 401 or 405, because it
    /// proves that the host can be reached.
    Reachable(StatusCode),
    /// The endpoint could not be reached, with the reason.
    Unreachable(String),
}

/// Probes the endpoints Agent Control needs and fails if any of them cannot be reached.
pub fn check(args: Args) -> Result<(), CliError> {
    let proxy_config = match args.proxy_config {
        Some(proxy_config) => HttpProxyConfig::try_from(proxy_config),
        None => Ok(HttpProxyConfig::default()),
    }
    .and_then(HttpProxyConfig::try_with_url_from_env)
    .map_err(|err| CliError::Command(format!("invalid proxy configuration: {err}")))?;

    let client = HttpClient::new(HttpConfig::new(PROBE_TIMEOUT, PROBE_TIMEOUT, proxy_config))
        .map_err(|err| {
            CliError::Command(format!(
                "client error setting up the connectivity check: {err}"
            ))
        })?;

    check_endpoints(
        &client,
        &endpoints(args.region, args.check_identity_creation),
    )
}

/// Returns the endpoints Agent Control uses in the region: OpAMP, the public keys used to validate
/// signatures and the token renewal, plus the identity creation one when requested.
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

/// Probes every endpoint, logs the result of each one and fails if any is unreachable.
fn check_endpoints(client: &HttpClient, endpoints: &[Uri]) -> Result<(), CliError> {
    info!("Checking the connectivity to the Agent Control endpoints");

    let mut unreachable = 0;
    for endpoint in endpoints {
        let host = endpoint.host().unwrap_or_default();
        match probe(client, endpoint) {
            ProbeOutcome::Reachable(status) => {
                info!(host, status = status.as_u16(), "Endpoint is reachable")
            }
            ProbeOutcome::Unreachable(reason) => {
                unreachable += 1;
                error!(host, "Endpoint is not reachable: {reason}")
            }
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

/// Sends a GET request to the endpoint, which is enough to know if it can be reached.
fn probe(client: &HttpClient, endpoint: &Uri) -> ProbeOutcome {
    let request = match Request::builder()
        .method(Method::GET)
        .uri(endpoint)
        .body(Vec::new())
    {
        Ok(request) => request,
        Err(err) => return ProbeOutcome::Unreachable(format!("building the request: {err}")),
    };

    match client.send(request) {
        Ok(response) => ProbeOutcome::Reachable(response.status()),
        Err(HttpResponseError::UnsuccessfulResponse { status_code, .. })
            if is_gateway_error(status_code) =>
        {
            ProbeOutcome::Unreachable(format!(
                "it answered HTTP {}, which usually means that the proxy could not reach the host",
                status_code.as_u16()
            ))
        }
        Err(HttpResponseError::UnsuccessfulResponse { status_code, .. }) => {
            ProbeOutcome::Reachable(status_code)
        }
        Err(err) => ProbeOutcome::Unreachable(explain(&err)),
    }
}

fn is_gateway_error(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT
    )
}

/// Turns a transport error into a sentence the user can act on. The cause is in the chain of
/// sources of the error: its own message only says that the request could not be sent.
fn explain(err: &HttpResponseError) -> String {
    let mut causes = Vec::new();
    let mut source = err.source();
    while let Some(cause) = source {
        causes.push(cause.to_string().to_lowercase());
        source = cause.source();
    }
    let timed_out = matches!(err, HttpResponseError::TimeoutError(_));

    describe_causes(&causes, timed_out).unwrap_or_else(|| match causes.last() {
        Some(cause) => cause.clone(),
        None => err.to_string(),
    })
}

/// Maps the (lowercase) messages of the chain of causes to a description, if they are recognised.
fn describe_causes(causes: &[String], timed_out: bool) -> Option<String> {
    let chain = causes.join(" | ");
    let through_proxy = chain.contains("tunnel error");

    let description = if chain.contains("certificate") {
        "the TLS certificate is not trusted. If the proxy inspects TLS, its CA must be in the system trust store or be set with the proxy CA bundle options"
    } else if chain.contains("proxy authorization required") {
        "the proxy requires authentication (HTTP 407)"
    } else if chain.contains("tunnel error: unsuccessful") {
        "the proxy refused the connection, check that it allows this host"
    } else if chain.contains("dns error") && through_proxy {
        "the proxy host name could not be resolved"
    } else if chain.contains("dns error") {
        "the host name could not be resolved and no proxy is being used for it"
    } else if chain.contains("connection refused") || chain.contains("actively refused") {
        "the connection was refused before reaching the proxy or the host"
    } else if timed_out || chain.contains("timed out") || chain.contains("did not properly respond")
    {
        "the connection timed out"
    } else {
        return None;
    };
    Some(description.to_string())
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
        HttpClient::new(HttpConfig::new(
            Duration::from_secs(5),
            Duration::from_secs(5),
            proxy,
        ))
        .unwrap()
    }

    /// Returns a local address nothing listens on.
    fn closed_address() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        format!("http://{address}")
    }

    fn causes(messages: &[&str]) -> Vec<String> {
        messages.iter().map(|m| m.to_string()).collect()
    }

    #[rstest]
    #[case::us_without_identity(Region::US, false, &[
        "https://opamp.service.newrelic.com/v1/opamp",
        "https://publickeys.newrelic.com/r/blob-management/global/agentconfiguration/jwks.json",
        "https://system-identity-oauth.service.newrelic.com/oauth2/token",
    ])]
    #[case::eu_with_identity(Region::EU, true, &[
        "https://opamp.service.eu.newrelic.com/v1/opamp",
        "https://publickeys.eu.newrelic.com/r/blob-management/global/agentconfiguration/jwks.json",
        "https://system-identity-oauth.service.newrelic.com/oauth2/token",
        "https://api.eu.newrelic.com/graphql",
    ])]
    #[case::staging_with_identity(Region::STAGING, true, &[
        "https://opamp.staging-service.newrelic.com/v1/opamp",
        "https://staging-publickeys.newrelic.com/r/blob-management/global/agentconfiguration/jwks.json",
        "https://system-identity-oauth.staging-service.newrelic.com/oauth2/token",
        "https://staging-api.newrelic.com/graphql",
    ])]
    fn test_endpoints(
        #[case] region: Region,
        #[case] check_identity_creation: bool,
        #[case] expected: &[&str],
    ) {
        let endpoints: Vec<String> = endpoints(region, check_identity_creation)
            .iter()
            .map(|uri| uri.to_string())
            .collect();

        assert_eq!(endpoints, expected);
    }

    #[test]
    fn test_args() {
        let cmd = Args::augment_args(clap::Command::new("test").no_binary_name(true));
        let matches = cmd
            .try_get_matches_from(
                "--region EU --check-identity-creation --proxy-url http://proxy:3128 --proxy-ca-bundle-file /ca.pem"
                    .split_ascii_whitespace(),
            )
            .expect("arguments should be valid");
        let args = Args::from_arg_matches(&matches).expect("should create the struct back");

        assert_eq!(args.region, Region::EU);
        assert!(args.check_identity_creation);
        assert_eq!(
            args.proxy_config.unwrap().proxy_url,
            Some("http://proxy:3128".to_string())
        );
    }

    #[rstest]
    #[case::ok(200)]
    #[case::unauthorized(401)]
    #[case::method_not_allowed(405)]
    #[case::not_found(404)]
    fn test_probe_reachable_with_any_status_but_gateway_errors(#[case] status: u16) {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/endpoint");
            then.status(status);
        });
        let endpoint: Uri = server.url("/endpoint").parse().unwrap();

        let outcome = probe(&client(HttpProxyConfig::default()), &endpoint);

        assert_eq!(
            outcome,
            ProbeOutcome::Reachable(StatusCode::from_u16(status).unwrap())
        );
    }

    #[rstest]
    #[case::bad_gateway(502)]
    #[case::service_unavailable(503)]
    #[case::gateway_timeout(504)]
    fn test_probe_gateway_errors_are_unreachable(#[case] status: u16) {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/endpoint");
            then.status(status);
        });
        let endpoint: Uri = server.url("/endpoint").parse().unwrap();

        let outcome = probe(&client(HttpProxyConfig::default()), &endpoint);

        assert_matches!(outcome, ProbeOutcome::Unreachable(reason) => {
            assert!(reason.contains(&format!("HTTP {status}")), "unexpected reason: {reason}");
        });
    }

    #[test]
    fn test_probe_connection_refused() {
        let endpoint: Uri = closed_address().parse().unwrap();

        let outcome = probe(&client(HttpProxyConfig::default()), &endpoint);

        assert_eq!(
            outcome,
            ProbeOutcome::Unreachable(
                "the connection was refused before reaching the proxy or the host".to_string()
            )
        );
    }

    #[test]
    fn test_probe_proxy_connection_refused() {
        let proxy = HttpProxyConfig::from_url(closed_address());
        let endpoint: Uri = "https://opamp.service.newrelic.com/v1/opamp"
            .parse()
            .unwrap();

        let outcome = probe(&client(proxy), &endpoint);

        assert_eq!(
            outcome,
            ProbeOutcome::Unreachable(
                "the connection was refused before reaching the proxy or the host".to_string()
            )
        );
    }

    // The messages are the ones reported by the HTTP client for each failure.
    #[rstest]
    #[case::untrusted_certificate(
        &["client error (connect)", "invalid peer certificate: unknownissuer"],
        false,
        Some("the TLS certificate is not trusted. If the proxy inspects TLS, its CA must be in the system trust store or be set with the proxy CA bundle options")
    )]
    #[case::proxy_authentication(
        &["client error (connect)", "tunnel error: proxy authorization required"],
        false,
        Some("the proxy requires authentication (HTTP 407)")
    )]
    #[case::proxy_refuses_tunnel(
        &["client error (connect)", "tunnel error: unsuccessful"],
        false,
        Some("the proxy refused the connection, check that it allows this host")
    )]
    #[case::proxy_unresolved(
        &["client error (connect)", "tunnel error: failed to create underlying connection", "dns error", "failed to lookup address information"],
        false,
        Some("the proxy host name could not be resolved")
    )]
    #[case::host_unresolved(
        &["client error (connect)", "dns error", "failed to lookup address information"],
        false,
        Some("the host name could not be resolved and no proxy is being used for it")
    )]
    #[case::proxy_refused(
        &["client error (connect)", "tunnel error: failed to create underlying connection", "tcp connect error", "connection refused (os error 111)"],
        false,
        Some("the connection was refused before reaching the proxy or the host")
    )]
    #[case::proxy_refused_on_windows(
        &["client error (connect)", "tcp connect error", "no connection could be made because the target machine actively refused it. (os error 10061)"],
        false,
        Some("the connection was refused before reaching the proxy or the host")
    )]
    #[case::timeout(
        &["operation timed out"],
        true,
        Some("the connection timed out")
    )]
    #[case::connect_timeout_on_unix(
        &["client error (connect)", "tcp connect error", "connection timed out (os error 110)"],
        false,
        Some("the connection timed out")
    )]
    #[case::connect_timeout_on_windows(
        &["client error (connect)", "tcp connect error", "a connection attempt failed because the connected party did not properly respond after a period of time, or established connection failed because connected host has failed to respond. (os error 10060)"],
        false,
        Some("the connection timed out")
    )]
    #[case::unknown(&["something else"], false, None)]
    fn test_describe_causes(
        #[case] messages: &[&str],
        #[case] timed_out: bool,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(
            describe_causes(&causes(messages), timed_out),
            expected.map(String::from)
        );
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
