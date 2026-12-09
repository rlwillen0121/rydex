//! Small native OAuth 2.1 client for HTTP MCP servers.
//!
//! This module uses ordinary HTTP/JSON and the Rydex Vault. Authorization codes, PKCE
//! verifiers, tokens and client secrets never enter registry files or command output.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{AuthRecord, Server, auth_key, auth_lock, save_auth_record_unlocked};

const MAX_BODY: usize = 1 << 20;
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const FIXED_REDIRECT_PORT: u16 = 38917;
const MCP_CLIENT_NAME: &str = "Rydex";

#[derive(Debug)]
struct Discovery {
    resource: String,
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    scopes: Vec<String>,
    iss_parameter_supported: bool,
    pkce_s256_supported: Option<bool>,
}

#[derive(Debug)]
struct Callback {
    code: String,
    issuer: Option<String>,
}

/// Complete OAuth authorization and return the encrypted-vault record to save.
pub async fn authorize(
    server: &Server,
    client_id: Option<&str>,
    client_secret: Option<String>,
    previous: Option<AuthRecord>,
    no_browser: bool,
    browser: bool,
) -> Result<AuthRecord> {
    let print_url = no_browser || (!browser && std::env::var_os("SSH_CONNECTION").is_some());
    authorize_with_opener(server, client_id, client_secret, previous, move |url| {
        if print_url {
            eprintln!("Open this sign-in URL to continue: {url}");
            Ok(())
        } else {
            open_browser(url)
        }
    })
    .await
}

async fn authorize_with_opener(
    server: &Server,
    client_id: Option<&str>,
    client_secret: Option<String>,
    previous: Option<AuthRecord>,
    open_url: impl FnOnce(&str) -> Result<()>,
) -> Result<AuthRecord> {
    let resource_url = server
        .url
        .as_deref()
        .context("OAuth requires a remote HTTP server")?;
    let discovery = discover(resource_url).await?;
    ensure!(
        discovery.pkce_s256_supported != Some(false),
        "authorization server metadata says PKCE S256 is unsupported"
    );
    let previous = previous.filter(|record| {
        record.kind == "oauth"
            && record.url == resource_url
            && record.authorization_server.as_deref() == Some(discovery.issuer.as_str())
    });

    let explicit_id = client_id.map(str::trim).filter(|id| !id.is_empty());
    let reused_id = explicit_id.is_none().then_some(previous.as_ref()).flatten();
    let manual = explicit_id.is_some()
        || reused_id.is_some_and(|record| record.client_source.as_deref() == Some("manual"));
    let saved_redirect = reused_id.and_then(|record| record.redirect_uri.as_deref());
    let listener = if manual {
        bind_loopback(Some(FIXED_REDIRECT_PORT))?
    } else if let Some(uri) = saved_redirect {
        match parse_redirect_port(uri).and_then(|port| bind_loopback(Some(port)).ok()) {
            Some(listener) => listener,
            None => bind_loopback(None)?,
        }
    } else {
        bind_loopback(None)?
    };
    let redirect_uri = format!(
        "http://127.0.0.1:{}/callback",
        listener.local_addr()?.port()
    );

    let (chosen_id, chosen_secret, client_source, registration_redirect) =
        if let Some(id) = explicit_id {
            let saved_secret = previous
                .as_ref()
                .filter(|record| record.client_id.as_deref() == Some(id))
                .and_then(|record| record.client_secret.clone());
            (
                id.to_owned(),
                client_secret.clone().or(saved_secret),
                "manual".to_owned(),
                None,
            )
        } else if let Some(previous) = reused_id {
            if previous.client_source.as_deref() == Some("dcr")
                && previous.redirect_uri.as_deref() == Some(redirect_uri.as_str())
            {
                (
                    previous
                        .client_id
                        .clone()
                        .context("stored OAuth client id is missing")?,
                    previous.client_secret.clone(),
                    "dcr".to_owned(),
                    Some(redirect_uri.clone()),
                )
            } else if previous.client_source.as_deref() == Some("manual") {
                (
                    previous
                        .client_id
                        .clone()
                        .context("stored OAuth client id is missing")?,
                    previous.client_secret.clone(),
                    "manual".to_owned(),
                    None,
                )
            } else {
                let (id, secret) = register_client(&discovery, &redirect_uri).await?;
                (id, secret, "dcr".to_owned(), Some(redirect_uri.clone()))
            }
        } else {
            let (id, secret) = register_client(&discovery, &redirect_uri).await?;
            (id, secret, "dcr".to_owned(), Some(redirect_uri.clone()))
        };
    let chosen_secret = client_secret.or(chosen_secret);

    let verifier = random_b64(32)?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = random_b64(24)?;
    let mut authorize_url = reqwest::Url::parse(&discovery.authorization_endpoint)?;
    {
        let mut query = authorize_url.query_pairs_mut();
        query.append_pair("response_type", "code");
        query.append_pair("client_id", &chosen_id);
        query.append_pair("redirect_uri", &redirect_uri);
        query.append_pair("state", &state);
        query.append_pair("code_challenge", &challenge);
        query.append_pair("code_challenge_method", "S256");
        query.append_pair("resource", &discovery.resource);
        if !discovery.scopes.is_empty() {
            query.append_pair("scope", &discovery.scopes.join(" "));
        }
    }

    let (callback_tx, callback_rx) = mpsc::sync_channel(1);
    let cancel = Arc::new(AtomicBool::new(false));
    let listener_cancel = Arc::clone(&cancel);
    let state_for_listener = state.clone();
    let listener_thread = thread::spawn(move || {
        wait_for_callback(listener, &state_for_listener, &listener_cancel, callback_tx)
    });
    if let Err(error) = open_url(authorize_url.as_str()) {
        cancel.store(true, Ordering::Relaxed);
        let _ = listener_thread.join();
        return Err(error).context("could not open the authorization URL");
    }
    let callback = tokio::task::spawn_blocking(move || callback_rx.recv_timeout(CALLBACK_TIMEOUT));
    let joined = tokio::time::timeout(CALLBACK_TIMEOUT + Duration::from_secs(2), callback)
        .await
        .context("authorization timed out")?;
    let received = joined
        .context("OAuth callback task failed")?
        .map_err(|_| anyhow::anyhow!("authorization timed out"))?;
    let callback = received.map_err(anyhow::Error::msg)?;
    cancel.store(true, Ordering::Relaxed);
    let _ = listener_thread.join();
    if discovery.iss_parameter_supported {
        ensure!(
            callback.issuer.is_some(),
            "authorization response omitted its required issuer"
        );
    }
    if let Some(issuer) = callback.issuer.as_deref() {
        ensure!(
            issuer == discovery.issuer,
            "authorization response came from a different issuer"
        );
    }

    let token = exchange_code(
        &discovery,
        &chosen_id,
        chosen_secret.as_deref(),
        &callback.code,
        &verifier,
        &redirect_uri,
    )
    .await?;
    Ok(AuthRecord {
        kind: "oauth".into(),
        url: resource_url.to_owned(),
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        client_id: Some(chosen_id),
        client_secret: chosen_secret,
        client_source: Some(client_source),
        token_endpoint: Some(discovery.token_endpoint),
        authorization_server: Some(discovery.issuer),
        resource: Some(discovery.resource),
        redirect_uri: registration_redirect,
        expires_at: token.expires_at,
        scopes: token.scopes,
    })
}

/// Refresh an OAuth access token shortly before it expires, persisting rotations to the Vault.
pub async fn refresh_if_needed(
    data_dir: &std::path::Path,
    scope: Option<&str>,
    server_id: &str,
    server: &Server,
    record: &mut AuthRecord,
) -> Result<()> {
    let Some(expires_at) = record.expires_at else {
        return Ok(());
    };
    let now = now_ms();
    if expires_at > now.saturating_add(60_000) {
        return Ok(());
    }
    if record.refresh_token.is_none() && expires_at > now {
        return Ok(());
    }

    let key = auth_key(scope, server_id);
    let _lock = auth_lock(data_dir, &key).await?;
    let endpoint_url = server
        .url
        .as_deref()
        .context("OAuth requires a remote HTTP server")?;
    let vault = crate::vault::Vault::new(data_dir);
    let serialized = vault
        .connection_key(&key, endpoint_url)?
        .context("MCP authorization was removed while a request was starting")?;
    let current: AuthRecord = serde_json::from_str(&serialized)
        .context("MCP authorization record in vault is invalid")?;
    ensure!(
        current.url == endpoint_url,
        "MCP authorization belongs to a different URL"
    );
    let now = now_ms();
    if current
        .expires_at
        .is_none_or(|expiry| expiry > now.saturating_add(60_000))
        || (current.refresh_token.is_none()
            && current.expires_at.is_some_and(|expiry| expiry > now))
    {
        *record = current;
        return Ok(());
    }
    let Some(refresh_token) = current.refresh_token.as_deref() else {
        *record = current;
        bail!(
            "MCP authorization expired; run `mcp auth {}` again",
            server.id
        )
    };
    let endpoint = current
        .token_endpoint
        .as_deref()
        .context("stored OAuth token endpoint is missing")?;
    let client_id = current
        .client_id
        .as_deref()
        .context("stored OAuth client id is missing")?;
    let mut fields = vec![
        ("grant_type", "refresh_token".to_owned()),
        ("refresh_token", refresh_token.to_owned()),
        ("client_id", client_id.to_owned()),
    ];
    if let Some(secret) = current.client_secret.as_deref() {
        fields.push(("client_secret", secret.to_owned()));
    }
    if let Some(resource) = current.resource.as_deref() {
        fields.push(("resource", resource.to_owned()));
    }
    let allow_local = server
        .url
        .as_deref()
        .and_then(|url| reqwest::Url::parse(url).ok())
        .is_some_and(|url| is_loopback(&url));
    let response = post_form(endpoint, &fields, server.url.as_deref(), allow_local).await?;
    let access = response["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("token refresh response omitted access_token")?;
    validate_token_type(&response)?;
    validate_access_token(access)?;

    let latest_json = vault
        .connection_key(&key, endpoint_url)?
        .context("MCP authorization was removed during token refresh")?;
    let latest: AuthRecord = serde_json::from_str(&latest_json)
        .context("MCP authorization record in vault is invalid")?;
    if latest.access_token != current.access_token || latest.refresh_token != current.refresh_token
    {
        *record = latest;
        return Ok(());
    }

    record.kind = current.kind.clone();
    record.url = current.url.clone();
    record.access_token = access.to_owned();
    record.client_id = current.client_id.clone();
    record.client_source = current.client_source.clone();
    record.client_secret = current.client_secret.clone();
    record.token_endpoint = current.token_endpoint.clone();
    record.authorization_server = current.authorization_server.clone();
    record.resource = current.resource.clone();
    record.redirect_uri = current.redirect_uri.clone();
    record.scopes = current.scopes.clone();
    if let Some(refresh) = response["refresh_token"].as_str().filter(|s| !s.is_empty()) {
        record.refresh_token = Some(refresh.to_owned());
    } else {
        record.refresh_token = current.refresh_token.clone();
    }
    record.expires_at = response["expires_in"]
        .as_u64()
        .map(|seconds| now.saturating_add(seconds.saturating_mul(1000)))
        .or(current.expires_at);
    if let Some(scope) = response["scope"].as_str() {
        record.scopes = scope.split_whitespace().map(str::to_owned).collect();
    }
    save_auth_record_unlocked(data_dir, scope, server_id, server, record)?;
    Ok(())
}

struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: Option<u64>,
    scopes: Vec<String>,
}

async fn discover(resource_url: &str) -> Result<Discovery> {
    let resource_url = reqwest::Url::parse(resource_url).context("invalid MCP URL")?;
    let allow_local = is_loopback(&resource_url);
    ensure!(
        acceptable_url(&resource_url, allow_local, None),
        "OAuth discovery requires a secure MCP URL"
    );
    let resource = canonical_resource(&resource_url);
    let client = http_client()?;

    let mut metadata_url = None;
    let mut challenge_scopes = Vec::new();
    if let Ok(response) = client
        .get(resource_url.clone())
        .header("Accept", "application/json, text/event-stream")
        .send()
        .await
        && response.status().as_u16() == 401
    {
        let challenges = response
            .headers()
            .get_all(reqwest::header::WWW_AUTHENTICATE);
        for value in challenges {
            if let Ok(value) = value.to_str() {
                let (url, scopes) = parse_bearer_challenge(value);
                if metadata_url.is_none() {
                    metadata_url = url;
                }
                if challenge_scopes.is_empty() {
                    challenge_scopes = scopes;
                }
            }
        }
    }

    let mut candidates = Vec::new();
    if let Some(url) = metadata_url {
        candidates.push(url);
    }
    let mut path_url = resource_url.clone();
    path_url.set_query(None);
    path_url.set_fragment(None);
    let path = path_url.path().trim_end_matches('/');
    let origin = resource_url.origin().ascii_serialization();
    if !path.is_empty() {
        candidates.push(format!(
            "{origin}/.well-known/oauth-protected-resource{path}"
        ));
    }
    candidates.push(format!("{origin}/.well-known/oauth-protected-resource"));
    let mut prm = None;
    for candidate in candidates {
        let url =
            reqwest::Url::parse(&candidate).context("invalid protected resource metadata URL")?;
        if !acceptable_url(
            &url,
            allow_local,
            Some(&resource_url.origin().ascii_serialization()),
        ) {
            continue;
        }
        if let Ok(value) = get_json(&client, url).await {
            prm = Some(value);
            break;
        }
    }
    let prm = prm.context("MCP server does not publish protected resource metadata")?;
    if let Some(advertised_resource) = prm["resource"].as_str() {
        ensure!(
            advertised_resource == resource,
            "protected resource metadata describes a different MCP server"
        );
    }
    let issuer = prm["authorization_servers"]
        .as_array()
        .and_then(|servers| servers.first())
        .and_then(Value::as_str)
        .context("protected resource metadata names no authorization server")?;
    let issuer_url = reqwest::Url::parse(issuer).context("invalid authorization server issuer")?;
    ensure!(
        acceptable_url(
            &issuer_url,
            allow_local,
            Some(&resource_url.origin().ascii_serialization())
        ),
        "authorization server issuer is not a secure URL"
    );

    let issuer_path = issuer_url.path().trim_end_matches('/');
    let issuer_origin = issuer_url.origin().ascii_serialization();
    let mut as_candidates = vec![
        format!("{issuer_origin}/.well-known/oauth-authorization-server{issuer_path}"),
        format!("{issuer_origin}/.well-known/openid-configuration{issuer_path}"),
    ];
    if !issuer_path.is_empty() {
        as_candidates.push(format!(
            "{issuer_origin}{issuer_path}/.well-known/openid-configuration"
        ));
    }
    let mut as_meta = None;
    for candidate in as_candidates {
        let url = reqwest::Url::parse(&candidate)?;
        if !acceptable_url(
            &url,
            allow_local,
            Some(&issuer_url.origin().ascii_serialization()),
        ) {
            continue;
        }
        if let Ok(value) = get_json(&client, url).await {
            as_meta = Some(value);
            break;
        }
    }
    let as_meta = as_meta.context("authorization server does not publish OAuth metadata")?;
    if let Some(advertised) = as_meta["issuer"].as_str() {
        ensure!(
            advertised == issuer,
            "authorization server metadata issuer does not match its discovery URL"
        );
    }
    let authorization_endpoint = endpoint_field(
        &as_meta,
        "authorization_endpoint",
        allow_local,
        Some(&issuer_origin),
    )?;
    let token_endpoint = endpoint_field(
        &as_meta,
        "token_endpoint",
        allow_local,
        Some(&issuer_origin),
    )?;
    let registration_endpoint = as_meta["registration_endpoint"]
        .as_str()
        .map(|url| validate_discovered_endpoint(url, allow_local, Some(&issuer_origin)))
        .transpose()?;
    let scopes = challenge_scopes
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    let scopes = if scopes.is_empty() {
        string_array(&prm["scopes_supported"])
            .or_else(|| string_array(&as_meta["scopes_supported"]))
            .unwrap_or_default()
    } else {
        scopes
    };
    let pkce_s256_supported =
        string_array(&as_meta["code_challenge_methods_supported"]).map(|methods| {
            methods
                .iter()
                .any(|method| method.eq_ignore_ascii_case("S256"))
        });
    Ok(Discovery {
        resource,
        issuer: issuer.to_owned(),
        authorization_endpoint,
        token_endpoint,
        registration_endpoint,
        scopes,
        iss_parameter_supported: as_meta["authorization_response_iss_parameter_supported"]
            .as_bool()
            .unwrap_or(false),
        pkce_s256_supported,
    })
}

async fn register_client(
    discovery: &Discovery,
    redirect_uri: &str,
) -> Result<(String, Option<String>)> {
    let endpoint = discovery
        .registration_endpoint
        .as_deref()
        .context("this server needs a pre-registered OAuth client; provide --client-id")?;
    let response = post_json(
        endpoint,
        &json!({
            "client_name": MCP_CLIENT_NAME,
            "redirect_uris": [redirect_uri],
            "application_type": "native",
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none"
        }),
        Some(&discovery.issuer),
        is_loopback(&reqwest::Url::parse(&discovery.resource)?),
    )
    .await?;
    let id = response["client_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("dynamic client registration omitted client_id")?
        .to_owned();
    let secret = response["client_secret"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok((id, secret))
}

async fn exchange_code(
    discovery: &Discovery,
    client_id: &str,
    client_secret: Option<&str>,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<TokenResponse> {
    let mut fields = vec![
        ("grant_type", "authorization_code".to_owned()),
        ("code", code.to_owned()),
        ("redirect_uri", redirect_uri.to_owned()),
        ("client_id", client_id.to_owned()),
        ("code_verifier", verifier.to_owned()),
        ("resource", discovery.resource.clone()),
    ];
    if let Some(secret) = client_secret {
        fields.push(("client_secret", secret.to_owned()));
    }
    let response = post_form(
        &discovery.token_endpoint,
        &fields,
        Some(&discovery.issuer),
        is_loopback(&reqwest::Url::parse(&discovery.resource)?),
    )
    .await?;
    validate_token_type(&response)?;
    let access_token = response["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("token response omitted access_token")?
        .to_owned();
    validate_access_token(&access_token)?;
    let refresh_token = response["refresh_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let expires_at = response["expires_in"]
        .as_u64()
        .map(|seconds| now_ms().saturating_add(seconds.saturating_mul(1000)));
    let scopes = response["scope"]
        .as_str()
        .map(|scope| scope.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_else(|| discovery.scopes.clone());
    Ok(TokenResponse {
        access_token,
        refresh_token,
        expires_at,
        scopes,
    })
}

fn validate_token_type(response: &Value) -> Result<()> {
    let token_type = response["token_type"]
        .as_str()
        .context("OAuth token response omitted token_type")?;
    ensure!(
        token_type.eq_ignore_ascii_case("bearer"),
        "OAuth server returned an unsupported token type"
    );
    Ok(())
}

fn validate_access_token(token: &str) -> Result<()> {
    ensure!(
        token.bytes().all(|byte| byte.is_ascii_graphic()),
        "OAuth token response contained an invalid access token"
    );
    Ok(())
}

async fn post_form(
    endpoint: &str,
    fields: &[(&str, String)],
    trusted_origin: Option<&str>,
    allow_local: bool,
) -> Result<Value> {
    let url = validate_discovered_endpoint(endpoint, allow_local, trusted_origin)?;
    let mut encoded = reqwest::Url::parse("https://form.invalid/")?;
    {
        let mut pairs = encoded.query_pairs_mut();
        for (key, value) in fields {
            pairs.append_pair(key, value);
        }
    }
    let body = encoded.query().unwrap_or_default().to_owned();
    let client = http_client()?;
    let response = client
        .post(url)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .header(reqwest::header::ACCEPT, "application/json")
        .body(body)
        .send()
        .await
        .context("OAuth token request failed")?;
    json_response(response, "OAuth token request").await
}

async fn post_json(
    endpoint: &str,
    body: &Value,
    trusted_origin: Option<&str>,
    allow_local: bool,
) -> Result<Value> {
    let url = validate_discovered_endpoint(endpoint, allow_local, trusted_origin)?;
    let client = http_client()?;
    let response = client
        .post(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .json(body)
        .send()
        .await
        .context("OAuth client registration failed")?;
    json_response(response, "OAuth client registration").await
}

async fn get_json(client: &reqwest::Client, url: reqwest::Url) -> Result<Value> {
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await?;
    json_response(response, "OAuth metadata request").await
}

async fn json_response(mut response: reqwest::Response, label: &str) -> Result<Value> {
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("OAuth response read failed")?
    {
        ensure!(
            bytes.len().saturating_add(chunk.len()) <= MAX_BODY,
            "OAuth response is too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    ensure!(
        status.is_success(),
        "{label} failed with HTTP {}",
        status.as_u16()
    );
    serde_json::from_slice(&bytes).with_context(|| format!("{label} returned invalid JSON"))
}

fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("create OAuth HTTP client")
}

fn endpoint_field(
    meta: &Value,
    key: &str,
    allow_local: bool,
    origin: Option<&str>,
) -> Result<String> {
    let value = meta[key]
        .as_str()
        .context("OAuth metadata omitted a required endpoint")?;
    validate_discovered_endpoint(value, allow_local, origin)
}

fn validate_discovered_endpoint(
    value: &str,
    allow_local: bool,
    trusted_origin: Option<&str>,
) -> Result<String> {
    let url = reqwest::Url::parse(value).context("OAuth metadata contained an invalid URL")?;
    ensure!(
        acceptable_url(&url, allow_local, trusted_origin),
        "OAuth metadata contained an insecure endpoint URL"
    );
    Ok(url.to_string())
}

fn acceptable_url(url: &reqwest::Url, allow_local: bool, trusted_origin: Option<&str>) -> bool {
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return false;
    }
    let scheme_ok =
        url.scheme() == "https" || (allow_local && url.scheme() == "http" && is_loopback(url));
    if !scheme_ok {
        return false;
    }
    if is_private_host(url.host_str().unwrap_or_default()) {
        return trusted_origin.is_some_and(|origin| url.origin().ascii_serialization() == origin)
            || (allow_local && is_loopback(url));
    }
    true
}

fn is_loopback(url: &reqwest::Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

fn is_private_host(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") || host == "::1" || host == "::" {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(ip) => {
                ip.is_private()
                    || ip.is_loopback()
                    || ip.is_link_local()
                    || ip.is_unspecified()
                    || ip.is_multicast()
            }
            std::net::IpAddr::V6(ip) => {
                ip.is_loopback()
                    || ip.is_unique_local()
                    || ip.is_unicast_link_local()
                    || ip.is_unspecified()
                    || ip.is_multicast()
            }
        };
    }
    false
}

fn canonical_resource(url: &reqwest::Url) -> String {
    let mut url = url.clone();
    url.set_fragment(None);
    let root_without_query = url.path() == "/" && url.query().is_none();
    let value = url.to_string();
    if root_without_query {
        value.strip_suffix('/').unwrap_or(&value).to_owned()
    } else {
        value
    }
}

fn parse_bearer_challenge(header: &str) -> (Option<String>, Vec<String>) {
    let mut metadata = None;
    let mut scopes = Vec::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut start = 0;
    let mut parts = Vec::new();
    for (index, byte) in header.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if byte == b'\\' && quoted {
            escaped = true;
        } else if byte == b'"' {
            quoted = !quoted;
        } else if byte == b',' && !quoted {
            parts.push(&header[start..index]);
            start = index + 1;
        }
    }
    parts.push(&header[start..]);
    let mut bearer = false;
    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((raw_key, raw_value)) = part.split_once('=') else {
            // A bare auth-scheme starts a new challenge; never read metadata from Basic/Digest.
            bearer = part.eq_ignore_ascii_case("bearer");
            continue;
        };
        let raw_key = raw_key.trim();
        let (scheme, key) = match raw_key.split_once(char::is_whitespace) {
            Some((scheme, key)) => (Some(scheme.trim()), key.trim()),
            None => (None, raw_key),
        };
        if let Some(scheme) = scheme {
            bearer = scheme.eq_ignore_ascii_case("bearer");
        }
        if !bearer {
            continue;
        }
        let value = raw_value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .unwrap_or(value);
        match key.to_ascii_lowercase().as_str() {
            "resource_metadata" => metadata = Some(value.replace("\\\"", "\"")),
            "scope" => scopes = value.split_whitespace().map(str::to_owned).collect(),
            _ => {}
        }
    }
    (metadata, scopes)
}

fn string_array(value: &Value) -> Option<Vec<String>> {
    let items = value
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    (!items.is_empty()).then_some(items)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

fn random_b64(size: usize) -> Result<String> {
    let mut bytes = vec![0; size];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("system random source unavailable"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn bind_loopback(port: Option<u16>) -> Result<TcpListener> {
    let listener = TcpListener::bind(("127.0.0.1", port.unwrap_or(0)))
        .context("could not listen on the MCP OAuth loopback address")?;
    listener
        .set_nonblocking(true)
        .context("configure OAuth callback listener")?;
    Ok(listener)
}

fn parse_redirect_port(uri: &str) -> Option<u16> {
    reqwest::Url::parse(uri).ok()?.port()
}

fn wait_for_callback(
    listener: TcpListener,
    expected_state: &str,
    cancel: &AtomicBool,
    tx: mpsc::SyncSender<Result<Callback, String>>,
) {
    let started = std::time::Instant::now();
    while !cancel.load(Ordering::Relaxed) && started.elapsed() < CALLBACK_TIMEOUT {
        match listener.accept() {
            Ok((mut stream, _)) => {
                if let Some(result) = handle_callback(&mut stream, expected_state) {
                    let _ = tx.send(result);
                    return;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25))
            }
            Err(_) => {
                let _ = tx.send(Err("OAuth callback listener failed".into()));
                return;
            }
        }
    }
}

fn handle_callback(
    stream: &mut TcpStream,
    expected_state: &str,
) -> Option<Result<Callback, String>> {
    // On BSD-derived systems an accepted socket can inherit the listener's
    // nonblocking mode. A browser may connect before its headers are ready.
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .ok()?;
    let mut request = Vec::new();
    let mut chunk = [0u8; 1024];
    while request.len() < 8192 && !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let count = stream.read(&mut chunk).ok()?;
        if count == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..count.min(8192 - request.len())]);
    }
    if !request.windows(4).any(|window| window == b"\r\n\r\n") {
        return None;
    }
    let text = std::str::from_utf8(&request).ok()?;
    let mut request_line = text.lines().next()?.split_whitespace();
    if request_line.next()? != "GET" {
        return None;
    }
    let path = request_line.next()?;
    let url = reqwest::Url::parse(&format!("http://127.0.0.1{path}")).ok()?;
    let (status, result) = if url.path() != "/callback" {
        (404, None)
    } else {
        let state = url
            .query_pairs()
            .find(|(key, _)| key == "state")
            .map(|(_, value)| value.into_owned());
        if state
            .as_deref()
            .is_none_or(|state| !constant_time_eq(state.as_bytes(), expected_state.as_bytes()))
        {
            (400, None)
        } else if let Some(error) = url
            .query_pairs()
            .find(|(key, _)| key == "error")
            .map(|(_, value)| value.into_owned())
        {
            let error = error
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .take(48)
                .collect::<String>();
            (
                400,
                Some(Err(format!("authorization was denied ({error})"))),
            )
        } else {
            let code = url
                .query_pairs()
                .find(|(key, _)| key == "code")
                .map(|(_, value)| value.into_owned());
            let issuer = url
                .query_pairs()
                .find(|(key, _)| key == "iss")
                .map(|(_, value)| value.into_owned());
            match code.filter(|code| !code.is_empty()) {
                Some(code) => (200, Some(Ok(Callback { code, issuer }))),
                None => (
                    400,
                    Some(Err("authorization response omitted its code".into())),
                ),
            }
        }
    };
    let (reason, body) = if status == 200 {
        (
            "OK",
            "Authorization received. You can close this window and return to the terminal.",
        )
    } else {
        (
            "Bad Request",
            "Authorization could not be completed. Return to the terminal for details.",
        )
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    result
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}

fn open_browser(url: &str) -> Result<()> {
    let mut command = if cfg!(target_os = "macos") {
        let mut command = Command::new("open");
        command.arg(url);
        command
    } else if cfg!(target_os = "linux") {
        let mut command = Command::new("xdg-open");
        command.arg(url);
        command
    } else {
        bail!("automatic browser opening is unsupported; retry with --no-browser")
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("start browser")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_parser_handles_quoted_commas_and_scopes() {
        let (url, scopes) = parse_bearer_challenge(
            r#"Bearer realm="mcp", resource_metadata="https://mcp.example/.well-known/prm?a=b,c", scope="files:read notes:read""#,
        );
        assert_eq!(
            url.as_deref(),
            Some("https://mcp.example/.well-known/prm?a=b,c")
        );
        assert_eq!(scopes, ["files:read", "notes:read"]);
    }

    #[test]
    fn challenge_parser_accepts_resource_metadata_as_first_bearer_parameter() {
        let (url, scopes) = parse_bearer_challenge(
            r#"Bearer resource_metadata="https://mcp.example/.well-known/prm", scope="read write", Basic resource_metadata="https://evil.example/prm""#,
        );
        assert_eq!(url.as_deref(), Some("https://mcp.example/.well-known/prm"));
        assert_eq!(scopes, ["read", "write"]);
    }

    #[tokio::test]
    async fn discovery_uses_local_metadata_and_advertised_pkce() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let resource = format!("{origin}/mcp");
        let thread_origin = origin.clone();
        let server = thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = [0u8; 4096];
                let count = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..count]);
                let path = request
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap();
                let (status, headers, body) = match path {
                    "/mcp" => (
                        "401 Unauthorized",
                        format!("WWW-Authenticate: Bearer resource_metadata=\"{thread_origin}/.well-known/oauth-protected-resource/mcp\", scope=\"files:read\"\r\n"),
                        String::new(),
                    ),
                    "/.well-known/oauth-protected-resource/mcp" => (
                        "200 OK",
                        String::new(),
                        json!({"authorization_servers":[thread_origin],"scopes_supported":["resource:default"]}).to_string(),
                    ),
                    "/.well-known/oauth-authorization-server" => (
                        "200 OK",
                        String::new(),
                        json!({
                            "issuer":thread_origin,
                            "authorization_endpoint":format!("{thread_origin}/authorize"),
                            "token_endpoint":format!("{thread_origin}/token"),
                            "registration_endpoint":format!("{thread_origin}/register"),
                            "code_challenge_methods_supported":["S256"],
                            "authorization_response_iss_parameter_supported":true
                        }).to_string(),
                    ),
                    other => panic!("unexpected local OAuth request path: {other}"),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });

        let found = discover(&resource).await.unwrap();
        server.join().unwrap();
        assert_eq!(found.resource, resource);
        assert_eq!(found.scopes, ["files:read"]);
        assert_eq!(found.pkce_s256_supported, Some(true));
        assert!(found.iss_parameter_supported);
    }

    #[tokio::test]
    async fn local_mock_completes_registration_pkce_callback_and_token_exchange() {
        use std::sync::Mutex;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let resource_url = format!("{origin}/mcp");
        let expected_challenge = Arc::new(Mutex::new(None::<String>));
        let registration_redirect = Arc::new(Mutex::new(None::<String>));
        let server_challenge = Arc::clone(&expected_challenge);
        let server_redirect = Arc::clone(&registration_redirect);
        let server_origin = origin.clone();
        let mock = thread::spawn(move || {
            for _ in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let request = read_http_request(&mut stream);
                let line = request.lines().next().unwrap_or_default().to_owned();
                let path = line.split_whitespace().nth(1).unwrap_or_default();
                let (status, headers, body) = match path {
                    "/mcp" => (
                        "401 Unauthorized",
                        format!("WWW-Authenticate: Bearer resource_metadata=\"{server_origin}/.well-known/oauth-protected-resource/mcp\", scope=\"files:read\"\r\n"),
                        String::new(),
                    ),
                    "/.well-known/oauth-protected-resource/mcp" => (
                        "200 OK",
                        String::new(),
                        json!({"resource":format!("{server_origin}/mcp"),"authorization_servers":[server_origin],"scopes_supported":["files:read"]}).to_string(),
                    ),
                    "/.well-known/oauth-authorization-server" => (
                        "200 OK",
                        String::new(),
                        json!({
                            "issuer":server_origin,
                            "authorization_endpoint":format!("{server_origin}/authorize"),
                            "token_endpoint":format!("{server_origin}/token"),
                            "registration_endpoint":format!("{server_origin}/register"),
                            "code_challenge_methods_supported":["S256"],
                            "authorization_response_iss_parameter_supported":true
                        }).to_string(),
                    ),
                    "/register" => {
                        let payload = request_body(&request);
                        let body: Value = serde_json::from_str(payload).unwrap();
                        let redirect = body["redirect_uris"][0].as_str().unwrap().to_owned();
                        assert!(redirect.starts_with("http://127.0.0.1:"));
                        *server_redirect.lock().unwrap() = Some(redirect);
                        ("201 Created", String::new(), json!({"client_id":"local-client"}).to_string())
                    }
                    "/token" => {
                        let body = request_body(&request);
                        let body_url = reqwest::Url::parse(&format!("http://local/?{body}")) .unwrap();
                        let params = body_url.query_pairs().collect::<std::collections::HashMap<_, _>>();
                        assert_eq!(params.get("grant_type").map(|s| s.as_ref()), Some("authorization_code"));
                        assert_eq!(params.get("code").map(|s| s.as_ref()), Some("one-time-code"));
                        assert_eq!(params.get("client_id").map(|s| s.as_ref()), Some("local-client"));
                        assert_eq!(params.get("resource").map(|s| s.as_ref()), Some(format!("{server_origin}/mcp").as_str()));
                        assert_eq!(params.get("redirect_uri").map(|s| s.as_ref()), server_redirect.lock().unwrap().as_deref());
                        let verifier = params.get("code_verifier").unwrap();
                        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
                        assert_eq!(Some(challenge), server_challenge.lock().unwrap().clone());
                        ("200 OK", String::new(), json!({
                            "token_type":"Bearer",
                            "access_token":"local-access-token",
                            "refresh_token":"local-refresh-token",
                            "expires_in":3600,
                            "scope":"files:read"
                        }).to_string())
                    }
                    other => panic!("unexpected local OAuth request: {other}"),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });

        let mut server = Server::new("mock-oauth");
        server.url = Some(resource_url.clone());
        let callback_origin = origin.clone();
        let record = authorize_with_opener(&server, None, None, None, move |url| {
            let authorize = reqwest::Url::parse(url)?;
            let value = authorize
                .query_pairs()
                .find(|(key, _)| key == "state")
                .unwrap()
                .1
                .into_owned();
            let challenge = authorize
                .query_pairs()
                .find(|(key, _)| key == "code_challenge")
                .unwrap()
                .1
                .into_owned();
            *expected_challenge.lock().unwrap() = Some(challenge);
            let redirect = authorize
                .query_pairs()
                .find(|(key, _)| key == "redirect_uri")
                .unwrap()
                .1
                .into_owned();
            let mut callback = reqwest::Url::parse(&redirect)?;
            callback
                .query_pairs_mut()
                .append_pair("state", &value)
                .append_pair("code", "one-time-code")
                .append_pair("iss", &callback_origin);
            let address = format!("127.0.0.1:{}", callback.port().unwrap());
            let mut stream = TcpStream::connect(address)?;
            // Exercise the browser opening its connection before sending the callback.
            thread::sleep(Duration::from_millis(75));
            let request_target = format!(
                "{}?{}",
                callback.path(),
                callback.query().unwrap_or_default()
            );
            stream.write_all(
                format!(
                    "GET {request_target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )?;
            let mut response = [0u8; 512];
            let _ = stream.read(&mut response)?;
            Ok(())
        })
        .await
        .unwrap();
        mock.join().unwrap();
        assert_eq!(record.url, resource_url);
        assert_eq!(record.access_token, "local-access-token");
        assert_eq!(record.refresh_token.as_deref(), Some("local-refresh-token"));
        assert_eq!(record.client_id.as_deref(), Some("local-client"));
        assert_eq!(record.scopes, ["files:read"]);
    }

    fn read_http_request(stream: &mut TcpStream) -> String {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 2048];
        let mut header_end = None;
        let mut content_length = 0usize;
        loop {
            let count = stream.read(&mut chunk).unwrap();
            assert!(count > 0, "mock request ended early");
            bytes.extend_from_slice(&chunk[..count]);
            if header_end.is_none()
                && let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n")
            {
                let end = index + 4;
                let headers = String::from_utf8_lossy(&bytes[..end]);
                content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                header_end = Some(end);
            }
            if header_end.is_some_and(|end| bytes.len() >= end + content_length) {
                break;
            }
        }
        String::from_utf8(bytes).unwrap()
    }

    fn request_body(request: &str) -> &str {
        request
            .split_once("\r\n\r\n")
            .map(|(_, body)| body)
            .unwrap_or_default()
    }

    #[test]
    fn canonical_resource_drops_only_root_slash_and_fragment() {
        let root = reqwest::Url::parse("https://MCP.example/#fragment").unwrap();
        assert_eq!(canonical_resource(&root), "https://mcp.example");
        let nested = reqwest::Url::parse("https://mcp.example/mcp?mode=full#fragment").unwrap();
        assert_eq!(
            canonical_resource(&nested),
            "https://mcp.example/mcp?mode=full"
        );
    }

    #[test]
    fn discovered_endpoints_reject_downgrade_and_untrusted_private_hosts() {
        let trusted = Some("https://auth.example");
        assert!(validate_discovered_endpoint("https://auth.example/token", false, trusted).is_ok());
        assert!(validate_discovered_endpoint("http://auth.example/token", false, trusted).is_err());
        assert!(validate_discovered_endpoint("https://127.0.0.1/token", false, trusted).is_err());
    }

    #[test]
    fn callback_state_is_required_and_code_is_never_reflected() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream.write_all(b"GET /callback?state=wrong&code=secret-code HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
            let mut reply = [0u8; 512];
            let count = stream.read(&mut reply).unwrap();
            String::from_utf8_lossy(&reply[..count]).into_owned()
        });
        let (mut stream, _) = listener.accept().unwrap();
        let result = handle_callback(&mut stream, "expected-state");
        let reply = client.join().unwrap();
        assert!(result.is_none());
        assert!(!reply.contains("secret-code"));
    }

    #[test]
    fn callback_accepts_only_the_expected_state_and_returns_the_code() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream.write_all(b"GET /callback?state=expected-state&code=one-time-code&iss=https%3A%2F%2Fauth.example HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
            let mut reply = [0u8; 512];
            let count = stream.read(&mut reply).unwrap();
            String::from_utf8_lossy(&reply[..count]).into_owned()
        });
        let (mut stream, _) = listener.accept().unwrap();
        let result = handle_callback(&mut stream, "expected-state")
            .unwrap()
            .unwrap();
        let reply = client.join().unwrap();
        assert_eq!(result.code, "one-time-code");
        assert_eq!(result.issuer.as_deref(), Some("https://auth.example"));
        assert!(!reply.contains("one-time-code"));
    }
}
