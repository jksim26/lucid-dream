//! Optional OAuth resource server for a single ChatGPT door. The authorization
//! server owns login, consent, PKCE, registration and token issuance.
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::io::Read;
use std::time::Duration;

pub const RESOURCE_PATH: &str = "/oauth/mcp";
pub const METADATA_PATH: &str = "/.well-known/oauth-protected-resource/oauth/mcp";
pub const SCOPE: &str = "lucid-dream.chatgpt";

pub struct Config {
    resource: url::Url,
    issuer: String,
    introspection: url::Url,
    subject: String,
    client: String,
    introspection_client: String,
    introspection_secret: String,
    gate: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Denial {
    Missing,
    Invalid,
    Scope,
    Unavailable,
}

fn https(value: &str) -> Option<url::Url> {
    let parsed = url::Url::parse(value).ok()?;
    (parsed.scheme() == "https"
        && parsed.host_str().is_some()
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && (parsed.as_str() == value || parsed.as_str().strip_suffix('/') == Some(value)))
    .then_some(parsed)
}

impl Config {
    pub fn from_env(gate: String) -> Result<Self, String> {
        Self::load(gate, |name| std::env::var(name).ok())
    }

    pub(crate) fn load(
        gate: String,
        read: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let required = |name: &str| {
            read(name)
                .filter(|v| !v.is_empty() && !v.chars().any(char::is_control))
                .ok_or_else(|| format!("missing or invalid {name}"))
        };
        let url = |name: &str| {
            https(&required(name)?).ok_or_else(|| format!("invalid HTTPS URL in {name}"))
        };
        let resource = url("LUCID_OAUTH_RESOURCE")?;
        if resource.path() != RESOURCE_PATH {
            return Err("LUCID_OAUTH_RESOURCE must end in /oauth/mcp".into());
        }
        Ok(Self {
            resource,
            issuer: {
                let raw = required("LUCID_OAUTH_ISSUER")?;
                https(&raw).ok_or("invalid HTTPS URL in LUCID_OAUTH_ISSUER")?;
                raw
            },
            introspection: url("LUCID_OAUTH_INTROSPECTION_URL")?,
            subject: required("LUCID_OAUTH_SUBJECT")?,
            client: required("LUCID_OAUTH_CLIENT_ID")?,
            introspection_client: required("LUCID_OAUTH_INTROSPECTION_CLIENT_ID")?,
            introspection_secret: required("LUCID_OAUTH_INTROSPECTION_CLIENT_SECRET")?,
            gate,
        })
    }

    pub fn metadata(&self) -> Value {
        json!({
            "resource": self.resource.as_str(),
            "authorization_servers": [self.issuer.as_str()],
            "scopes_supported": [SCOPE],
            "bearer_methods_supported": ["header"]
        })
    }

    pub fn gate_matches(&self, current: Option<&str>) -> bool {
        current == Some(self.gate.as_str())
    }

    pub fn origin_allowed(&self, headers: &HeaderMap) -> bool {
        let mut origins = headers.get_all(header::ORIGIN).iter();
        match origins.next() {
            None => true,
            Some(origin) => {
                origins.next().is_none()
                    && origin.to_str().ok()
                        == Some(self.resource.origin().ascii_serialization().as_str())
            }
        }
    }

    pub fn denied(&self, reason: Denial) -> Response {
        let mut metadata = self.resource.clone();
        metadata.set_path(METADATA_PATH);
        let challenge = format!(
            "Bearer resource_metadata=\"{}\", scope=\"{}\"",
            metadata, SCOPE
        );
        match reason {
            Denial::Missing => (
                StatusCode::UNAUTHORIZED,
                [
                    (header::WWW_AUTHENTICATE, challenge),
                    (header::CACHE_CONTROL, "no-store".into()),
                ],
                "OAuth access token required",
            )
                .into_response(),
            Denial::Invalid => (
                StatusCode::UNAUTHORIZED,
                [
                    (
                        header::WWW_AUTHENTICATE,
                        format!("{challenge}, error=\"invalid_token\""),
                    ),
                    (header::CACHE_CONTROL, "no-store".into()),
                ],
                "OAuth access token required",
            )
                .into_response(),
            Denial::Scope => (
                StatusCode::FORBIDDEN,
                [
                    (
                        header::WWW_AUTHENTICATE,
                        format!("{challenge}, error=\"insufficient_scope\""),
                    ),
                    (header::CACHE_CONTROL, "no-store".into()),
                ],
                "OAuth scope required",
            )
                .into_response(),
            Denial::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "OAuth validation unavailable",
            )
                .into_response(),
        }
    }

    /// Introspect with the configured, trusted authorization server on every
    /// request. No token caching, redirects, token passthrough or error logging.
    pub fn introspect(&self, access: &str) -> Result<Value, Denial> {
        let encode =
            |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
        let basic = STANDARD.encode(format!(
            "{}:{}",
            encode(&self.introspection_client),
            encode(&self.introspection_secret)
        ));
        let response = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(5))
            .redirects(0)
            .build()
            .post(self.introspection.as_str())
            .set("Authorization", &format!("Basic {basic}"))
            .set("Accept", "application/json")
            .send_form(&[("token", access), ("token_type_hint", "access_token")])
            .map_err(|_| Denial::Unavailable)?;
        if response.status() != 200 {
            return Err(Denial::Unavailable);
        }
        let mut bytes = Vec::new();
        response
            .into_reader()
            .take(65_537)
            .read_to_end(&mut bytes)
            .map_err(|_| Denial::Unavailable)?;
        if bytes.len() > 65_536 {
            return Err(Denial::Unavailable);
        }
        serde_json::from_slice(&bytes).map_err(|_| Denial::Unavailable)
    }

    /// Require the issuer to return an explicit access-token identity, exact
    /// audience, expiry, allowed owner and client. No identity from MCP args.
    pub fn validate(&self, claims: &Value, now: i64) -> Result<(), Denial> {
        let audience = &claims["aud"];
        let expected = self.resource.as_str();
        let audience_ok = audience.as_str() == Some(expected)
            || audience
                .as_array()
                .is_some_and(|a| a.len() == 1 && a[0].as_str() == Some(expected));
        if claims["active"].as_bool() != Some(true)
            || claims["iss"].as_str() != Some(self.issuer.as_str())
            || claims["sub"].as_str() != Some(self.subject.as_str())
            || claims["client_id"].as_str() != Some(self.client.as_str())
            || !audience_ok
            || !claims["token_type"]
                .as_str()
                .is_some_and(|t| t.eq_ignore_ascii_case("bearer"))
            || !claims["exp"].as_i64().is_some_and(|exp| exp > now)
            || claims
                .get("nbf")
                .is_some_and(|v| !v.as_i64().is_some_and(|nbf| nbf <= now))
        {
            return Err(Denial::Invalid);
        }
        if !claims["scope"]
            .as_str()
            .is_some_and(|s| s.split_ascii_whitespace().any(|s| s == SCOPE))
        {
            return Err(Denial::Scope);
        }
        Ok(())
    }
}

pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    let (scheme, token) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("Bearer")
        && !token.is_empty()
        && token.len() <= 8192
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b)))
    .then_some(token)
}

pub fn annotate_tools(reply: &mut Value) {
    if let Some(tools) = reply["result"]["tools"].as_array_mut() {
        for tool in tools {
            let schemes = json!([{"type": "oauth2", "scopes": [SCOPE]}]);
            tool["securitySchemes"] = schemes.clone();
            tool["_meta"]["securitySchemes"] = schemes;
        }
    }
}

pub fn metadata_response(config: &Config) -> Response {
    Json(config.metadata()).into_response()
}
