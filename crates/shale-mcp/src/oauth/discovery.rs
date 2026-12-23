//! Protected-resource (RFC 9728) and authorization-server (RFC 8414 / OpenID
//! Connect Discovery) metadata discovery.

use reqwest::Url;
use serde::Deserialize;

use super::net::OAuthHttp;
use crate::error::{McpError, McpResult};

/// Authorization servers tried per sign-in, so a long list cannot stall it.
const MAX_AUTHORIZATION_SERVERS: usize = 3;
/// Longest issuer accepted. It becomes part of a keychain account name.
const MAX_ISSUER_BYTES: usize = 512;

#[derive(Debug, Deserialize)]
struct RawProtectedResource {
    resource: String,
    #[serde(default)]
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Option<Vec<String>>,
}

/// Validated protected-resource metadata.
#[derive(Debug)]
pub(super) struct ProtectedResource {
    pub(super) resource: String,
    pub(super) authorization_servers: Vec<String>,
    pub(super) scopes_supported: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RawAuthorizationServer {
    issuer: String,
    authorization_endpoint: Option<String>,
    token_endpoint: Option<String>,
    registration_endpoint: Option<String>,
    #[serde(default)]
    response_types_supported: Option<Vec<String>>,
    #[serde(default)]
    code_challenge_methods_supported: Option<Vec<String>>,
    #[serde(default)]
    scopes_supported: Option<Vec<String>>,
    #[serde(default)]
    client_id_metadata_document_supported: Option<bool>,
    #[serde(default)]
    authorization_response_iss_parameter_supported: Option<bool>,
}

/// Validated authorization-server metadata.
#[derive(Debug)]
pub(super) struct AuthorizationServer {
    pub(super) issuer: String,
    pub(super) authorization_endpoint: Url,
    pub(super) token_endpoint: Url,
    pub(super) registration_endpoint: Option<Url>,
    pub(super) supports_offline_access: bool,
    pub(super) supports_client_id_metadata: bool,
    pub(super) sends_issuer: bool,
}

/// The MCP server's own URL without query or fragment. The query may hold a
/// secret, so it must not travel to the authorization server.
pub(super) fn canonical_server_url(url: &Url) -> Url {
    let mut canonical = url.clone();
    canonical.set_query(None);
    canonical.set_fragment(None);
    canonical
}

/// Whether metadata for `resource` covers `server_url`: the same origin, and
/// the same path or a parent of it on a segment boundary.
fn resource_covers_server(resource: &str, server_url: &Url) -> bool {
    let Ok(resource) = Url::parse(resource) else {
        return false;
    };
    if resource.origin() != server_url.origin()
        || resource.query().is_some()
        || resource.fragment().is_some()
        || !resource.username().is_empty()
        || resource.password().is_some()
    {
        return false;
    }
    let parent = resource.path().trim_end_matches('/');
    server_url
        .path()
        .strip_prefix(parent)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn well_known(base: &Url, suffix: &str, path: &str) -> Url {
    let mut url = base.clone();
    url.set_query(None);
    url.set_fragment(None);
    url.set_path(&format!(
        "/.well-known/{suffix}{}",
        path.trim_end_matches('/')
    ));
    url
}

/// Finds and validates the protected-resource metadata for `server_url`.
pub(super) async fn protected_resource(
    http: &OAuthHttp,
    server_url: &Url,
    advertised: Option<&str>,
) -> McpResult<ProtectedResource> {
    const SUFFIX: &str = "oauth-protected-resource";
    const WHAT: &str = "protected resource metadata";
    let candidates = match advertised {
        Some(raw) => vec![http.check_url(raw, "protected resource metadata URL")?],
        None => {
            let mut urls = vec![
                well_known(server_url, SUFFIX, server_url.path()),
                well_known(server_url, SUFFIX, ""),
            ];
            urls.dedup();
            urls
        }
    };
    for url in candidates {
        let Some(raw) = http.get_json::<RawProtectedResource>(&url, WHAT).await? else {
            continue;
        };
        if !resource_covers_server(&raw.resource, server_url) {
            return Err(McpError::Auth(
                "protected resource metadata describes a different resource than this server"
                    .into(),
            ));
        }
        if raw.authorization_servers.is_empty() {
            return Err(McpError::Auth(
                "protected resource metadata lists no authorization server".into(),
            ));
        }
        return Ok(ProtectedResource {
            resource: raw.resource,
            authorization_servers: raw.authorization_servers,
            scopes_supported: raw.scopes_supported.unwrap_or_default(),
        });
    }
    Err(McpError::Auth(
        "the server does not publish OAuth metadata; add an Authorization header instead".into(),
    ))
}

/// Fetches metadata for the first usable issuer in `issuers`.
pub(super) async fn authorization_server(
    http: &OAuthHttp,
    issuers: &[String],
) -> McpResult<AuthorizationServer> {
    let mut last_error = None;
    for issuer in issuers.iter().take(MAX_AUTHORIZATION_SERVERS) {
        match server_for_issuer(http, issuer).await {
            Ok(server) => return Ok(server),
            Err(err) => last_error = Some(err),
        }
    }
    Err(last_error.unwrap_or_else(|| McpError::Auth("no authorization server is available".into())))
}

async fn server_for_issuer(http: &OAuthHttp, issuer: &str) -> McpResult<AuthorizationServer> {
    const WHAT: &str = "authorization server metadata";
    if issuer.len() > MAX_ISSUER_BYTES {
        return Err(McpError::Auth("issuer identifier is too long".into()));
    }
    let issuer_url = http.check_url(issuer, "issuer identifier")?;
    if issuer_url.query().is_some() {
        return Err(McpError::Auth(
            "issuer identifier must not contain a query".into(),
        ));
    }
    let path = issuer_url.path().trim_end_matches('/');
    let mut candidates = vec![
        well_known(&issuer_url, "oauth-authorization-server", path),
        well_known(&issuer_url, "openid-configuration", path),
    ];
    if !path.is_empty() {
        let mut appended = issuer_url.clone();
        appended.set_path(&format!("{path}/.well-known/openid-configuration"));
        candidates.push(appended);
    }

    let mut last_error = None;
    for url in candidates {
        match http.get_json::<RawAuthorizationServer>(&url, WHAT).await {
            Ok(None) => {}
            // RFC 8414 §3.3: compared as strings. A document that names another
            // issuer must not be used, whatever else it says.
            Ok(Some(raw)) if raw.issuer != issuer => {
                last_error = Some(McpError::Auth(
                    "authorization server metadata names a different issuer".into(),
                ));
            }
            Ok(Some(raw)) => return validate_server(http, raw),
            Err(err) => last_error = Some(err),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        McpError::Auth("the authorization server does not publish metadata".into())
    }))
}

fn validate_server(
    http: &OAuthHttp,
    raw: RawAuthorizationServer,
) -> McpResult<AuthorizationServer> {
    let has = |list: &Option<Vec<String>>, value: &str| {
        list.as_ref()
            .is_some_and(|items| items.iter().any(|item| item == value))
    };
    if !has(&raw.code_challenge_methods_supported, "S256") {
        return Err(McpError::Auth(
            "the authorization server does not advertise PKCE with S256".into(),
        ));
    }
    if raw.response_types_supported.is_some() && !has(&raw.response_types_supported, "code") {
        return Err(McpError::Auth(
            "the authorization server does not support the authorization code flow".into(),
        ));
    }
    let required = |value: Option<String>, what: &str| {
        let value = value.ok_or_else(|| McpError::Auth(format!("{what} is missing")))?;
        http.check_url(&value, what)
    };
    Ok(AuthorizationServer {
        supports_offline_access: has(&raw.scopes_supported, "offline_access"),
        authorization_endpoint: required(raw.authorization_endpoint, "authorization endpoint")?,
        token_endpoint: required(raw.token_endpoint, "token endpoint")?,
        registration_endpoint: raw
            .registration_endpoint
            .map(|value| http.check_url(&value, "registration endpoint"))
            .transpose()?,
        supports_client_id_metadata: raw.client_id_metadata_document_supported == Some(true),
        sends_issuer: raw.authorization_response_iss_parameter_supported == Some(true),
        issuer: raw.issuer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_must_share_the_origin_and_a_path_boundary() {
        let server = Url::parse("https://mcp.example.com/team/mcp").unwrap();
        for ok in [
            "https://mcp.example.com/team/mcp",
            "https://MCP.example.com/team",
            "https://mcp.example.com/",
            "https://mcp.example.com",
        ] {
            assert!(resource_covers_server(ok, &server), "{ok}");
        }
        for bad in [
            "https://mcp.example.com/tea",
            "https://mcp.example.com/team/mcp/admin",
            "https://mcp.example.com:8443/team/mcp",
            "http://mcp.example.com/team/mcp",
            "https://mcp.example.com.evil.test/team/mcp",
            "https://mcp.example.com/team/mcp?x=1",
            "mcp.example.com",
        ] {
            assert!(!resource_covers_server(bad, &server), "{bad}");
        }
    }

    #[test]
    fn server_url_sent_to_the_authorization_server_never_carries_the_query() {
        let url = Url::parse("https://mcp.example.com/mcp?token=secret#f").unwrap();
        assert_eq!(
            canonical_server_url(&url).as_str(),
            "https://mcp.example.com/mcp"
        );
    }
}
