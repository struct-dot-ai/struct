//! Scrape endpoints whose URL and sign-in a service already fixes: one preset per managed
//! service, and `generic` for any other endpoint.
//!
//! A preset fixes what the service fixes (the URL's shape, basic or bearer, a fixed username) and
//! asks only for what differs per customer. Each shape is the vendor's documented one.

use url::Url;

/// The preset for any endpoint.
pub const GENERIC: &str = "generic";
/// The longest URL an endpoint may have.
pub const MAX_URL_LENGTH: usize = 2000;
/// The longest endpoint name; it becomes `service.name`.
pub const MAX_NAME_LENGTH: usize = 100;

/// One preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub key: &'static str,
    pub label: &'static str,
    /// `basic` or `bearer` when the service fixes it.
    pub auth: Option<&'static str>,
    /// The URL with `{parameter}` places, when the service fixes it.
    pub url: Option<&'static str>,
    pub parameters: &'static [&'static str],
    /// The basic sign-in's username, when the service fixes it.
    pub username: Option<&'static str>,
    /// What the caller supplies as the secret, in the service's own words.
    pub secret: &'static str,
    /// The endpoint's default name, over the same parameters.
    pub name: &'static str,
    pub docs: &'static str,
}

/// Every preset, in the order they are listed.
pub const PRESETS: [Preset; 5] = [
    Preset {
        key: "supabase",
        label: "Supabase",
        auth: Some("basic"),
        url: Some("https://{project_ref}.supabase.co/customer/v1/privileged/metrics"),
        parameters: &["project_ref"],
        username: Some("service_role"),
        secret: "The project's secret API key (sb_secret_...)",
        name: "supabase-{project_ref}",
        docs: "https://supabase.com/docs/guides/telemetry/metrics",
    },
    Preset {
        key: "temporal_cloud",
        label: "Temporal Cloud",
        auth: Some("bearer"),
        url: Some("https://metrics.temporal.io/v1/metrics"),
        parameters: &[],
        username: None,
        secret: "An API key of a service account with the Metrics Read-Only role",
        name: "temporal-cloud",
        docs: "https://docs.temporal.io/cloud/metrics/openmetrics",
    },
    Preset {
        key: "redpanda_cloud",
        label: "Redpanda Cloud",
        auth: Some("basic"),
        url: None,
        parameters: &[],
        username: Some("prometheus"),
        secret: "The Prometheus password from the cluster's Overview page; the URL is the cluster's own (https://console-<id>.<cluster>/api/cloud/prometheus/public_metrics)",
        name: "redpanda-cloud",
        docs: "https://docs.redpanda.com/redpanda-cloud/manage/monitor-cloud/",
    },
    Preset {
        key: "clickhouse_cloud",
        label: "ClickHouse Cloud",
        auth: Some("basic"),
        url: Some("https://api.clickhouse.cloud/v1/organizations/{organization_id}/services/{service_id}/prometheus?filtered_metrics=true"),
        parameters: &["organization_id", "service_id"],
        username: None,
        secret: "A ClickHouse Cloud API key: the key ID as the username, the key secret as the password",
        name: "clickhouse-{service_id}",
        docs: "https://clickhouse.com/docs/products/cloud/features/monitoring/prometheus",
    },
    Preset {
        key: GENERIC,
        label: "Any Prometheus endpoint",
        auth: None,
        url: None,
        parameters: &[],
        username: None,
        secret: "Basic or bearer credentials, or none",
        name: "",
        docs: "https://prometheus.io/docs/instrumenting/exposition_formats/",
    },
];

/// The preset with this key.
pub fn preset(key: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|preset| preset.key == key)
}

/// How a scrape signs in.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum Auth {
    #[default]
    None,
    Basic {
        username: String,
        password: String,
    },
    Bearer {
        token: String,
    },
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.kind())
    }
}

impl Auth {
    /// `none`, `basic` or `bearer`, as stored in `auth_type`.
    pub fn kind(&self) -> &'static str {
        match self {
            Auth::None => "none",
            Auth::Basic { .. } => "basic",
            Auth::Bearer { .. } => "bearer",
        }
    }
}

/// What a caller gives to add or test an endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EndpointRequest {
    pub preset: String,
    pub name: Option<String>,
    pub url: Option<String>,
    /// The preset's parameters, by their snake_case or camelCase names.
    pub parameters: Vec<(String, String)>,
    pub auth_type: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub token: Option<String>,
    pub enabled: bool,
}

/// Why an endpoint can't be stored as given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invalid {
    /// A missing or malformed value: `400 invalid_endpoint`. The text is safe to show.
    Endpoint(String),
    /// A URL Struct does not fetch: `400 unsafe_provider_url`.
    UnsafeUrl,
}

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Invalid::Endpoint(text) => f.write_str(text),
            Invalid::UnsafeUrl => f.write_str(UNSAFE_URL),
        }
    }
}

/// The text of `unsafe_provider_url`.
pub const UNSAFE_URL: &str =
    "The URL must be a public http:// or https:// address without a user name, password or fragment.";

fn invalid(text: impl Into<String>) -> Invalid {
    Invalid::Endpoint(text.into())
}

fn is_parameter(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 100
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

fn is_query(query: &str) -> bool {
    let key = |b: u8| b.is_ascii_alphanumeric() || b"_.~*-".contains(&b);
    let value = |b: u8| key(b) || b == b',';
    query.split('&').all(|pair| match pair.split_once('=') {
        Some((name, text)) => !name.is_empty() && name.bytes().all(key) && text.bytes().all(value),
        None => false,
    })
}

/// The URL as stored and fetched: an `http://` or `https://` URL with a host, without a user
/// name, password or fragment, of at most [`MAX_URL_LENGTH`] characters, its scheme and host
/// written as the URL standard writes them. A query string is refused unless `allow_query` is
/// set, which only a preset's own template does. Whether its addresses may be reached is the
/// fetch's check, made on every scrape.
pub fn scrape_url(value: &str, allow_query: bool) -> Result<String, Invalid> {
    if value.chars().count() > MAX_URL_LENGTH
        || value
            .chars()
            .any(|c| c.is_whitespace() || c == '\\' || c.is_control())
    {
        return Err(Invalid::UnsafeUrl);
    }
    let Ok(parsed) = Url::parse(value) else {
        return Err(Invalid::UnsafeUrl);
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none_or(str::is_empty)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
        || value.contains('#')
        || parsed.port() == Some(0)
    {
        return Err(Invalid::UnsafeUrl);
    }
    if let Some(query) = parsed.query() {
        if !allow_query || !is_query(query) {
            return Err(Invalid::UnsafeUrl);
        }
    }
    Ok(parsed.to_string())
}

fn snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for c in name.chars() {
        if c.is_ascii_uppercase() {
            out.push('_');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

fn fill(template: &str, values: &[(&str, String)]) -> String {
    let mut out = template.to_owned();
    for (name, value) in values {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

/// What an endpoint resolves to: its name, URL and sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub name: String,
    pub url: String,
    pub auth: Auth,
}

/// The name, URL and sign-in of an endpoint, from its preset and what the caller supplied.
pub fn resolve(request: &EndpointRequest) -> Result<Resolved, Invalid> {
    let Some(preset) = preset(&request.preset) else {
        let mut keys: Vec<&str> = PRESETS.iter().map(|preset| preset.key).collect();
        keys.sort_unstable();
        return Err(invalid(format!(
            "Unknown preset. Use one of: {}.",
            keys.join(", ")
        )));
    };
    // A parameter arrives in the API's camelCase or in the preset's own spelling; the latter wins.
    let given = |name: &str| -> String {
        let mut found = None;
        for (key, value) in &request.parameters {
            if key == name {
                found = Some(value.clone());
            }
        }
        if found.is_none() {
            for (key, value) in &request.parameters {
                if snake(key) == name {
                    found = Some(value.clone());
                }
            }
        }
        found.unwrap_or_default()
    };
    let mut values: Vec<(&str, String)> = Vec::new();
    for parameter in preset.parameters {
        let value = given(parameter).trim().to_owned();
        if !is_parameter(&value) {
            return Err(invalid(format!(
                "{} needs {parameter}: letters, digits and hyphens.",
                preset.label
            )));
        }
        values.push((parameter, value));
    }
    let url_given = request.url.as_deref().unwrap_or("");
    let url = match preset.url {
        Some(template) => {
            if !url_given.is_empty() {
                let needs = if preset.parameters.is_empty() {
                    "no URL".to_owned()
                } else {
                    preset.parameters.join(", ")
                };
                return Err(invalid(format!(
                    "{} has a fixed URL: supply {needs}.",
                    preset.label
                )));
            }
            scrape_url(&fill(template, &values), true)?
        }
        None => {
            if url_given.trim().is_empty() {
                return Err(invalid(format!(
                    "{} needs the endpoint's URL.",
                    preset.label
                )));
            }
            if url_given.contains('?') {
                return Err(invalid(
                    "A scrape URL can't carry a query string: the URL is stored and shown as given. \
                     Credentials go in the sign-in.",
                ));
            }
            scrape_url(url_given, false)?
        }
    };
    let asked = request.auth_type.as_deref().filter(|kind| !kind.is_empty());
    let kind = preset.auth.or(asked).unwrap_or("none");
    if let (Some(asked), Some(fixed)) = (asked, preset.auth) {
        if asked != fixed {
            return Err(invalid(format!(
                "{} signs in with {fixed} credentials.",
                preset.label
            )));
        }
    }
    let username = request.username.as_deref().unwrap_or("").trim();
    let auth = match kind {
        "basic" => {
            if let Some(fixed) = preset.username {
                if !username.is_empty() && username != fixed {
                    return Err(invalid(format!(
                        "{} uses the username {fixed}.",
                        preset.label
                    )));
                }
            }
            let user = preset.username.unwrap_or(username);
            let password = request.password.clone().unwrap_or_default();
            if user.is_empty() || password.is_empty() {
                return Err(invalid("Basic credentials need a username and a password."));
            }
            Auth::Basic {
                username: user.to_owned(),
                password,
            }
        }
        "bearer" => {
            let token = request.token.clone().unwrap_or_default();
            if token.is_empty() {
                return Err(invalid("Bearer credentials need a token."));
            }
            Auth::Bearer { token }
        }
        "none" => Auth::None,
        _ => return Err(invalid("Credentials are basic, bearer or none.")),
    };
    let chosen = match request.name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => fill(preset.name, &values),
    };
    let well_formed = {
        let bytes = chosen.as_bytes();
        !bytes.is_empty()
            && chosen.chars().count() <= MAX_NAME_LENGTH
            && bytes[0].is_ascii_alphanumeric()
            && bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(b))
    };
    if !well_formed {
        return Err(invalid(
            "An endpoint needs a name of letters, digits, dots, hyphens and underscores (it becomes service.name).",
        ));
    }
    Ok(Resolved {
        name: chosen,
        url,
        auth,
    })
}
