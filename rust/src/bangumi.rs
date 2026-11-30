use crate::models::BangumiSubject;
use anyhow::{Context, Result};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::sync::Mutex;

const BASE_OFFICIAL: &str = "https://api.bgm.tv";
/// Compiled primary endpoints. Discovery may replace these at runtime after
/// validating a Mirrox-controlled HTTPS redirect and a real API/image response.
const CURRENT_MIRROR_SITE_HOST: &str = "bgm.lat";
pub const CURRENT_MIRROR_API_HOST: &str = "api.bgm.lat";
pub const CURRENT_MIRROR_IMAGE_HOST: &str = "lain.bgm.lat";
const LEGACY_MIRROR_SITE_HOST: &str = "bangumi.lat";
const LEGACY_MIRROR_API_HOST: &str = "api.bangumi.lat";
pub const BASE_MIRROR: &str = "https://api.bgm.lat";
pub const IMAGE_MIRROR_HOST: &str = CURRENT_MIRROR_IMAGE_HOST;
const MIRROR_PROBE_SUBJECT_ID: i64 = 541285;
/// Official OAuth lives on the main site, not the API host.
const OAUTH_OFFICIAL: &str = "https://bgm.tv/oauth";
/// The reverse proxy mirrors the site, so its authorization *page* can be used
/// when the official one is unreachable. Its token endpoint cannot: Anubis
/// answers every server-side POST there with a challenge page, so the code
/// exchange always goes to the official endpoint. The token itself is valid on
/// both hosts, which is why only the page needs a route choice.
const OAUTH_PAGE_MIRROR: &str = "https://bgm.lat/oauth";

fn mirror_site_discovery_urls() -> [String; 2] {
    [
        format!("https://{CURRENT_MIRROR_SITE_HOST}/"),
        format!("https://{LEGACY_MIRROR_SITE_HOST}/"),
    ]
}

fn derived_api_host(site_host: &str) -> String {
    let host = site_host.trim().trim_end_matches('.').to_ascii_lowercase();
    let root = host.strip_prefix("www.").unwrap_or(&host);
    format!("api.{root}")
}

fn mirror_api_discovery_urls(site_host: &str) -> Vec<String> {
    let mut urls = vec![format!(
        "https://{CURRENT_MIRROR_API_HOST}/v0/subjects/{MIRROR_PROBE_SUBJECT_ID}"
    )];
    let derived = format!(
        "https://{}/v0/subjects/{MIRROR_PROBE_SUBJECT_ID}",
        derived_api_host(site_host)
    );
    if !urls.contains(&derived) {
        urls.push(derived);
    }
    let legacy = format!("https://{LEGACY_MIRROR_API_HOST}/v0/subjects/{MIRROR_PROBE_SUBJECT_ID}");
    if !urls.contains(&legacy) {
        urls.push(legacy);
    }
    urls
}

fn validate_discovered_mirror_url(url: &reqwest::Url) -> Result<()> {
    let host = url
        .host_str()
        .filter(|host| !host.trim().is_empty())
        .context("discovered mirror host missing")?;
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    let blocked_suffix = [
        "localhost",
        ".local",
        ".internal",
        ".home.arpa",
        ".localhost",
    ]
    .iter()
    .any(|suffix| normalized == *suffix || normalized.ends_with(suffix));
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || host.parse::<IpAddr>().is_ok()
        || !normalized.contains('.')
        || normalized.starts_with('.')
        || normalized.ends_with('.')
        || blocked_suffix
    {
        anyhow::bail!("discovered mirror URL is not an allowed public HTTPS host");
    }
    Ok(())
}

fn mirror_discovery_redirect_allowed(previous_len: usize, next: &reqwest::Url) -> bool {
    previous_len < 3 && validate_discovered_mirror_url(next).is_ok()
}

fn mirror_subject_image(body: &[u8]) -> Result<Option<String>> {
    let text = String::from_utf8_lossy(body);
    if is_anubis_page(&text) {
        return Ok(None);
    }
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| anyhow::anyhow!(MIRROR_FAILURE))?;
    if value["id"].as_i64() != Some(MIRROR_PROBE_SUBJECT_ID) {
        anyhow::bail!(MIRROR_FAILURE);
    }
    ["large", "common", "medium", "small"]
        .iter()
        .find_map(|key| value["images"][*key].as_str())
        .map(|image| Some(image.to_string()))
        .ok_or_else(|| anyhow::anyhow!("反向代理 API 返回有效条目但无可验证封面，未开启反向代理。"))
}

/// The validated endpoint set returned to Dart for one discovery attempt.
/// `requires_verification` means the API candidate is known but is serving an
/// Anubis challenge, so the WebView must complete it before account traffic is
/// allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirrorDiscovery {
    pub site_origin: String,
    pub api_origin: String,
    pub api_host: String,
    pub image_url: Option<String>,
    pub image_host: Option<String>,
    pub requires_verification: bool,
}

fn origin_from_url(url: &reqwest::Url) -> Result<String> {
    validate_discovered_mirror_url(url)?;
    let host = url.host_str().context("discovered mirror host missing")?;
    Ok(format!("{}://{host}", url.scheme()))
}

fn canonical_mirror_site_origin(value: &str) -> Result<String> {
    let url = reqwest::Url::parse(value)?;
    validate_discovered_mirror_url(&url)?;
    let host = url
        .host_str()
        .context("discovered mirror host missing")?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    Ok(format!(
        "https://{}",
        host.strip_prefix("www.").unwrap_or(&host)
    ))
}

fn mirror_discovery_client() -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let followed = attempt.previous().len().saturating_sub(1);
            if mirror_discovery_redirect_allowed(followed, attempt.url()) {
                attempt.follow()
            } else {
                attempt.error("mirror discovery redirect rejected")
            }
        }))
        .connect_timeout(std::time::Duration::from_secs(8))
        .timeout(std::time::Duration::from_secs(15));
    builder = crate::tls::configure(builder);
    if let Some(proxy) = detect_system_proxy() {
        builder = builder
            .proxy(reqwest::Proxy::all(proxy).context("invalid mirror discovery system proxy")?);
    }
    builder.build().context("build mirror discovery client")
}

async fn read_discovery_body(response: &mut reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("mirror discovery response failed")?
    {
        if body.len().saturating_add(chunk.len()) > limit {
            anyhow::bail!("mirror discovery response too large");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn discover_mirror_site_origin(client: &reqwest::Client) -> Result<String> {
    let mut last_error = None;
    for url in mirror_site_discovery_urls() {
        let parsed = reqwest::Url::parse(&url)?;
        validate_discovered_mirror_url(&parsed)?;
        match client
            .get(parsed)
            .header(reqwest::header::ACCEPT, "text/html,application/xhtml+xml")
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {
                return canonical_mirror_site_origin(response.url().as_str());
            }
            Ok(response) => {
                last_error = Some(format!(
                    "mirror site discovery returned HTTP {}",
                    response.status().as_u16()
                ));
            }
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    Err(anyhow::anyhow!(
        "{}",
        last_error.unwrap_or_else(|| "mirror site discovery failed".to_string())
    ))
}

async fn discover_mirror_image_url(
    client: &reqwest::Client,
    image: &str,
) -> Result<(String, String)> {
    let parsed = reqwest::Url::parse(image).context("反向代理封面地址无效")?;
    validate_discovered_mirror_url(&parsed)?;
    let mut response = client
        .get(parsed)
        .header(reqwest::header::ACCEPT, "image/*")
        .send()
        .await
        .context("mirror image discovery failed")?;
    if !response.status().is_success() {
        anyhow::bail!(MIRROR_FAILURE);
    }
    let final_url = response.url().clone();
    validate_discovered_mirror_url(&final_url)?;
    let is_image = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("image/"));
    if !is_image {
        anyhow::bail!(MIRROR_FAILURE);
    }
    let body = read_discovery_body(&mut response, 8 * 1024 * 1024).await?;
    if body.is_empty() {
        anyhow::bail!(MIRROR_FAILURE);
    }
    let host = final_url
        .host_str()
        .context("mirror image host missing")?
        .to_string();
    Ok((final_url.to_string(), host))
}

fn store_candidate_mirror(discovery: &MirrorDiscovery) {
    let mut state = MIRROR_ENDPOINTS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.candidate = Some(MirrorEndpoints {
        site_origin: discovery.site_origin.clone(),
        api_origin: discovery.api_origin.clone(),
        api_host: discovery.api_host.clone(),
        image_url: discovery.image_url.clone(),
        image_host: discovery.image_host.clone(),
    });
    state.verified = None;
}

fn begin_mirror_discovery() {
    MIRROR.store(false, std::sync::atomic::Ordering::Relaxed);
    let mut state = MIRROR_ENDPOINTS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.candidate = None;
    state.verified = None;
}

async fn discover_mirror_with_client(client: &reqwest::Client) -> Result<MirrorDiscovery> {
    let site_origin = discover_mirror_site_origin(client).await?;
    let site_host = reqwest::Url::parse(&site_origin)?
        .host_str()
        .context("mirror site host missing")?
        .to_string();
    let mut challenged = None;
    let mut last_error = None;
    for url in mirror_api_discovery_urls(&site_host) {
        let parsed = reqwest::Url::parse(&url)?;
        validate_discovered_mirror_url(&parsed)?;
        let mut response = match mirror_discovery_request(client, parsed).send().await {
            Ok(response) => response,
            Err(error) => {
                last_error = Some(error.to_string());
                continue;
            }
        };
        let final_url = response.url().clone();
        let api_origin = match origin_from_url(&final_url) {
            Ok(origin) => origin,
            Err(error) => {
                last_error = Some(error.to_string());
                continue;
            }
        };
        let api_host = final_url
            .host_str()
            .context("mirror API host missing")?
            .to_string();
        let status = response.status();
        let body = read_discovery_body(&mut response, 1024 * 1024).await?;
        let text = String::from_utf8_lossy(&body);
        if is_anubis_page(&text) {
            challenged.get_or_insert_with(|| MirrorDiscovery {
                site_origin: site_origin.clone(),
                api_origin: api_origin.clone(),
                api_host: api_host.clone(),
                image_url: None,
                image_host: None,
                requires_verification: true,
            });
            continue;
        }
        if !status.is_success() {
            last_error = Some(format!(
                "mirror API discovery returned HTTP {}",
                status.as_u16()
            ));
            continue;
        }
        let image = match mirror_subject_image(&body) {
            Ok(Some(image)) => image,
            Ok(None) => {
                last_error =
                    Some("mirror API returned a challenge without Anubis markers".to_string());
                continue;
            }
            Err(error) => {
                last_error = Some(error.to_string());
                continue;
            }
        };
        match discover_mirror_image_url(client, &image).await {
            Ok((image_url, image_host)) => {
                let discovery = MirrorDiscovery {
                    site_origin: site_origin.clone(),
                    api_origin,
                    api_host,
                    image_url: Some(image_url),
                    image_host: Some(image_host),
                    requires_verification: false,
                };
                store_candidate_mirror(&discovery);
                return Ok(discovery);
            }
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    if let Some(discovery) = challenged {
        store_candidate_mirror(&discovery);
        return Ok(discovery);
    }
    Err(anyhow::anyhow!(
        "{}",
        last_error.unwrap_or_else(|| MIRROR_FAILURE.to_string())
    ))
}

pub async fn discover_mirror() -> Result<MirrorDiscovery> {
    begin_mirror_discovery();
    let client = mirror_discovery_client()?;
    discover_mirror_with_client(&client).await
}

/// Mirror is opt-in and only becomes enabled after an application-side probe.
static MIRROR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Independent opt-ins. A token obtained either way works on both hosts, so
/// these only decide which host carries each kind of request.
static OAUTH_VIA_MIRROR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static COLLECTION_VIA_MIRROR: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn set_mirror(enabled: bool) {
    MIRROR.store(
        enabled && mirror_is_verified(),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// Configure which traffic may use the reverse proxy. Both flags are ignored
/// unless the proxy itself is enabled and verified.
///
/// The login flag only affects the authorization *page*; the code exchange is
/// always official (see `oauth_post`). The collection flag covers the reads and
/// writes, which is the only way an account request reaches the proxy.
pub fn set_route_options(oauth_via_mirror: bool, collection_via_mirror: bool) {
    OAUTH_VIA_MIRROR.store(oauth_via_mirror, std::sync::atomic::Ordering::Relaxed);
    COLLECTION_VIA_MIRROR.store(collection_via_mirror, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn mirror_is_enabled() -> bool {
    MIRROR.load(std::sync::atomic::Ordering::Relaxed)
}

/// True only when the proxy is enabled AND the feature opted in.
fn mirror_route(flag: &std::sync::atomic::AtomicBool) -> bool {
    MIRROR.load(std::sync::atomic::Ordering::Relaxed)
        && flag.load(std::sync::atomic::Ordering::Relaxed)
}

fn api_base() -> String {
    if MIRROR.load(std::sync::atomic::Ordering::Relaxed) {
        verified_mirror_endpoints()
            .map(|endpoints| endpoints.api_origin)
            .unwrap_or_else(|| BASE_OFFICIAL.to_string())
    } else {
        BASE_OFFICIAL.to_string()
    }
}

/// The authorization page the browser opens; the only OAuth URL that may be
/// routed through the reverse proxy.
fn oauth_page_base() -> String {
    if mirror_route(&OAUTH_VIA_MIRROR) {
        verified_mirror_endpoints()
            .map(|endpoints| format!("{}/oauth", endpoints.site_origin))
            .unwrap_or_else(|| OAUTH_PAGE_MIRROR.to_string())
    } else {
        OAUTH_OFFICIAL.to_string()
    }
}

/// Collections default to the official API; the per-feature opt-in can route
/// them through the reverse proxy instead.
fn collection_base() -> String {
    if mirror_route(&COLLECTION_VIA_MIRROR) {
        verified_mirror_endpoints()
            .map(|endpoints| endpoints.api_origin)
            .unwrap_or_else(|| BASE_OFFICIAL.to_string())
    } else {
        BASE_OFFICIAL.to_string()
    }
}
const USER_AGENT: &str = "Kurako/1.0";
const MIRROR_FAILURE: &str = "Bangumi 反向代理验证已失效或请求被拦截，请在设置中重新验证或关闭反向代理回退官方；请确保 WebView 与应用使用相同网络/代理出口（UA/IP 改变会使验证失效）。";

#[derive(Clone, Debug, PartialEq, Eq)]
struct MirrorEndpoints {
    site_origin: String,
    api_origin: String,
    api_host: String,
    image_url: Option<String>,
    image_host: Option<String>,
}

#[derive(Default)]
struct MirrorEndpointState {
    candidate: Option<MirrorEndpoints>,
    verified: Option<MirrorEndpoints>,
}

static MIRROR_ENDPOINTS: Lazy<std::sync::RwLock<MirrorEndpointState>> =
    Lazy::new(|| std::sync::RwLock::new(MirrorEndpointState::default()));

fn verified_mirror_endpoints() -> Option<MirrorEndpoints> {
    MIRROR_ENDPOINTS
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .verified
        .clone()
}

fn mirror_is_verified() -> bool {
    if verified_mirror_endpoints().is_none() {
        return false;
    }
    MIRROR_VERIFICATION
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|verification| verification.api_verified && verification.image_verified)
}

fn host_may_receive_account_bearer(host: &str) -> bool {
    mirror_is_verified()
        && verified_mirror_endpoints().is_some_and(|endpoints| endpoints.api_host == host)
}

fn is_mirror_runtime_host(host: &str) -> bool {
    let state = MIRROR_ENDPOINTS
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state
        .candidate
        .as_ref()
        .into_iter()
        .chain(state.verified.as_ref())
        .any(|endpoints| {
            endpoints.api_host == host || endpoints.image_host.as_deref() == Some(host)
        })
}

fn mirror_discovery_request(
    client: &reqwest::Client,
    url: impl reqwest::IntoUrl,
) -> reqwest::RequestBuilder {
    client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
}

#[cfg(test)]
fn set_discovered_mirror_for_test(
    site_origin: &str,
    api_origin: &str,
    image_origin: &str,
    verified: bool,
) {
    let endpoints = MirrorEndpoints {
        site_origin: site_origin.to_string(),
        api_origin: api_origin.to_string(),
        api_host: reqwest::Url::parse(api_origin)
            .unwrap()
            .host_str()
            .unwrap()
            .to_string(),
        image_url: Some(format!("{image_origin}/cover.jpg")),
        image_host: Some(
            reqwest::Url::parse(image_origin)
                .unwrap()
                .host_str()
                .unwrap()
                .to_string(),
        ),
    };
    let mut state = MIRROR_ENDPOINTS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.candidate = Some(endpoints.clone());
    state.verified = verified.then_some(endpoints);
    *MIRROR_VERIFICATION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = verified.then(|| MirrorVerification {
        generation: 0,
        api_cookie: String::new(),
        image_cookie: String::new(),
        user_agent: USER_AGENT.to_string(),
        api_verified: true,
        image_verified: true,
    });
}

// Deliberately no Debug/Serialize: these are local challenge credentials, not OAuth.
#[derive(Clone)]
struct MirrorVerification {
    generation: u64,
    api_cookie: String,
    image_cookie: String,
    user_agent: String,
    api_verified: bool,
    image_verified: bool,
}
static MIRROR_VERIFICATION: Lazy<Mutex<Option<MirrorVerification>>> =
    Lazy::new(|| Mutex::new(None));
static MIRROR_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn validate_challenge_cookie(cookie: &str) -> Result<()> {
    if cookie.len() > 16384 || cookie.contains(['\r', '\n']) {
        anyhow::bail!("反向代理验证 Cookie 无效，请重新验证。");
    }
    if cookie.is_empty() {
        return Ok(());
    }
    for pair in cookie.split(';') {
        let Some((name, value)) = pair.trim().split_once('=') else {
            anyhow::bail!("反向代理验证 Cookie 无效，请重新验证。");
        };
        if !is_anubis_cookie_name(name)
            || value.is_empty()
            || !value
                .bytes()
                .all(|b| (0x21..=0x7e).contains(&b) && b != b';')
        {
            anyhow::bail!("反向代理验证只允许 Anubis Cookie，不接受账户凭据。");
        }
    }
    Ok(())
}

fn is_anubis_cookie_name(name: &str) -> bool {
    const BASES: [&str; 2] = [
        "techaro.lol-anubis-auth",
        "techaro.lol-anubis-cookie-verification",
    ];
    BASES.iter().any(|base| {
        name == *base
            || name.strip_prefix(base).is_some_and(|suffix| {
                suffix.len() == 9
                    && suffix.starts_with('-')
                    && suffix[1..]
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
    })
}

pub fn configure_mirror_verification(
    api_cookie: String,
    image_cookie: String,
    user_agent: String,
) -> Result<()> {
    validate_challenge_cookie(&api_cookie)?;
    validate_challenge_cookie(&image_cookie)?;
    if user_agent.trim().is_empty()
        || user_agent.len() > 2048
        || reqwest::header::HeaderValue::from_str(&user_agent).is_err()
    {
        anyhow::bail!("无法读取有效 WebView User-Agent，请关闭反向代理回退官方。");
    }
    let mut guard = MIRROR_VERIFICATION.lock().unwrap();
    MIRROR.store(false, std::sync::atomic::Ordering::Relaxed);
    MIRROR_ENDPOINTS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .verified = None;
    let api_verified = guard.as_ref().is_some_and(|v| {
        v.api_cookie == api_cookie && v.user_agent == user_agent && v.api_verified
    });
    *guard = Some(MirrorVerification {
        generation: MIRROR_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        api_cookie,
        image_cookie,
        user_agent,
        api_verified,
        image_verified: false,
    });
    Ok(())
}

pub fn clear_mirror_verification() {
    let mut guard = MIRROR_VERIFICATION.lock().unwrap();
    MIRROR.store(false, std::sync::atomic::Ordering::Relaxed);
    *guard = None;
    let mut endpoints = MIRROR_ENDPOINTS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    endpoints.candidate = None;
    endpoints.verified = None;
}

fn proof_headers(
    req: reqwest::RequestBuilder,
    proof: &MirrorVerification,
    image: bool,
) -> reqwest::RequestBuilder {
    let cookie = if image {
        &proof.image_cookie
    } else {
        &proof.api_cookie
    };
    let req = req.header(reqwest::header::USER_AGENT, &proof.user_agent);
    if cookie.is_empty() {
        req
    } else {
        req.header(reqwest::header::COOKIE, cookie)
    }
}

fn mirror_headers(req: reqwest::RequestBuilder, image: bool) -> reqwest::RequestBuilder {
    let guard = MIRROR_VERIFICATION.lock().unwrap();
    if let Some(v) = guard.as_ref() {
        let cookie = if image {
            &v.image_cookie
        } else {
            &v.api_cookie
        };
        let req = req.header(reqwest::header::USER_AGENT, &v.user_agent);
        if cookie.is_empty() {
            req
        } else {
            req.header(reqwest::header::COOKIE, cookie)
        }
    } else {
        req
    }
}

fn mirror_image_url(image: &str) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(image).context("反向代理封面地址无效")?;
    validate_discovered_mirror_url(&url)?;
    let endpoints = MIRROR_ENDPOINTS
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .candidate
        .clone()
        .ok_or_else(|| anyhow::anyhow!(MIRROR_FAILURE))?;
    let site_host = reqwest::Url::parse(&endpoints.site_origin)?
        .host_str()
        .context("反向代理站点主机缺失")?
        .to_string();
    let image_host = url.host_str().context("反向代理封面主机缺失")?.to_string();
    if image_host != site_host && !image_host.ends_with(&format!(".{site_host}")) {
        anyhow::bail!("反向代理返回的封面域名不在已验证站点下，未开启反向代理。");
    }
    url.set_scheme("https")
        .map_err(|_| anyhow::anyhow!("反向代理封面协议无效"))?;
    Ok(url)
}

/// Force the mirror regardless of the preference, without OAuth credentials.
/// Returns a validated image probe URL from this actual subject response.
pub async fn probe_mirror() -> Result<String> {
    let proof = MIRROR_VERIFICATION
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| anyhow::anyhow!(MIRROR_FAILURE))?;
    let endpoints = MIRROR_ENDPOINTS
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .candidate
        .clone()
        .ok_or_else(|| anyhow::anyhow!(MIRROR_FAILURE))?;
    let c = client()?;
    let mut resp = send_with_backoff(
        || {
            proof_headers(
                c.get(format!(
                    "{}/v0/subjects/{MIRROR_PROBE_SUBJECT_ID}",
                    endpoints.api_origin
                )),
                &proof,
                false,
            )
        },
        "bangumi mirror probe",
    )
    .await?;
    if !resp.status().is_success() {
        anyhow::bail!(MIRROR_FAILURE);
    }
    let body = read_discovery_body(&mut resp, 1024 * 1024).await?;
    let image = mirror_subject_image(&body)?.ok_or_else(|| anyhow::anyhow!(MIRROR_FAILURE))?;
    let url = mirror_image_url(&image)?;
    let image_host = url.host_str().context("反向代理封面主机缺失")?.to_string();
    let mut guard = MIRROR_VERIFICATION.lock().unwrap();
    let v = guard
        .as_mut()
        .filter(|v| v.generation == proof.generation)
        .ok_or_else(|| anyhow::anyhow!("反向代理验证配置已改变，请重新开始验证。"))?;
    v.api_verified = true;
    let mut state = MIRROR_ENDPOINTS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let candidate = state
        .candidate
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!(MIRROR_FAILURE))?;
    candidate.image_url = Some(url.to_string());
    candidate.image_host = Some(image_host);
    Ok(url.to_string())
}

pub async fn probe_mirror_image(image_url: String) -> Result<()> {
    let proof = MIRROR_VERIFICATION
        .lock()
        .unwrap()
        .clone()
        .filter(|v| v.api_verified)
        .ok_or_else(|| anyhow::anyhow!(MIRROR_FAILURE))?;
    let candidate = MIRROR_ENDPOINTS
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .candidate
        .clone()
        .ok_or_else(|| anyhow::anyhow!(MIRROR_FAILURE))?;
    let expected_image_host = candidate
        .image_host
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!(MIRROR_FAILURE))?;
    let url = reqwest::Url::parse(&image_url).context("反向代理封面地址无效")?;
    if url.scheme() != "https"
        || url.host_str() != Some(expected_image_host)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        anyhow::bail!("反向代理封面验证仅允许已确认的域名。");
    }
    let c = client()?;
    let mut resp = send_with_backoff(
        || proof_headers(c.get(url.clone()), &proof, true),
        "bangumi mirror image probe",
    )
    .await?;
    let is_image = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("image/"));
    if !resp.status().is_success() || !is_image {
        anyhow::bail!(MIRROR_FAILURE);
    }
    // Limit the actual decompressed body, not only Content-Length.
    let mut bytes = 0usize;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!(MIRROR_FAILURE))?
    {
        bytes = bytes.saturating_add(chunk.len());
        if bytes > 8 * 1024 * 1024 {
            anyhow::bail!("反向代理封面超过验证大小限制，未开启反向代理。");
        }
    }
    if bytes == 0 {
        anyhow::bail!(MIRROR_FAILURE);
    }
    let mut guard = MIRROR_VERIFICATION.lock().unwrap();
    let v = guard
        .as_mut()
        .filter(|v| v.generation == proof.generation && v.api_verified)
        .ok_or_else(|| anyhow::anyhow!("反向代理验证配置已改变，请重新开始验证。"))?;
    v.image_verified = true;
    let mut state = MIRROR_ENDPOINTS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.verified = state.candidate.clone();
    Ok(())
}

// Bangumi OAuth application credentials. The real values live in the
// git-ignored `secrets.rs` (copy `secrets.rs.example` → `secrets.rs`). A desktop
// app is a "public client" — the secret can't be truly confidential in a
// distributed binary — but keeping it out of the public repo avoids scraping
// and lets forks use their own app.
#[path = "secrets.rs"]
mod secrets;
pub use secrets::{OAUTH_CLIENT_ID, OAUTH_CLIENT_SECRET};
/// Must match the "回调地址" registered on the developer console.
/// The single callback URL registered for the KURAKO OAuth application.
///
/// A loopback HTTP callback works on an active desktop process but is not
/// reliable on iOS/iPadOS: launching the browser suspends the app that owns the
/// temporary local server.  A custom scheme lets the OS hand the completed
/// authorization straight back to the active authentication session instead.
pub const OAUTH_REDIRECT_URI: &str = "kurako://oauth/callback";

static TOKEN: Lazy<Mutex<Option<String>>> = Lazy::new(|| Mutex::new(None));
/// Cached username of the logged-in user. The collection *read* endpoints
/// require a real `:username` in the path — the `-` placeholder only works for
/// *writes*. Fetched lazily from `/v0/me` and cleared when the token changes.
static USERNAME: Lazy<Mutex<Option<String>>> = Lazy::new(|| Mutex::new(None));

pub fn set_token(token: Option<String>) {
    let t = token.filter(|s| !s.trim().is_empty());
    *TOKEN.lock().unwrap() = t;
    // Invalidate any cached username; it belongs to the previous token.
    *USERNAME.lock().unwrap() = None;
}

/// The logged-in user's `username` (needed for collection read endpoints),
/// fetched from `/v0/me` and cached for the lifetime of the token.
async fn current_username() -> Result<String> {
    if let Some(u) = USERNAME.lock().unwrap().clone() {
        return Ok(u);
    }
    let client = client()?;
    let resp = send_with_backoff(
        || collection_auth(client.get(format!("{}/v0/me", collection_base()))),
        "bangumi me",
    )
    .await?;
    if !resp.status().is_success() {
        anyhow::bail!("bangumi /v0/me failed: {}", resp.status());
    }
    #[derive(Deserialize)]
    struct Me {
        username: String,
    }
    let me: Me = resp.json().await.context("parse /v0/me")?;
    *USERNAME.lock().unwrap() = Some(me.username.clone());
    Ok(me.username)
}

/// Process-wide HTTP client, built once and reused. A `reqwest::Client` owns a
/// connection pool with keep-alive, so reusing it lets the many per-scan
/// requests (each anime does several sequential search/detail calls) share warm
/// TCP+TLS connections instead of paying a fresh handshake every time — the real
/// reason auto-match felt slow despite matching animes concurrently. Cloning a
/// Client is cheap (it's `Arc` inside). Cleared by `reset_http_client` when the
/// proxy environment may have changed.
static HTTP_CLIENT: Lazy<Mutex<Option<reqwest::Client>>> = Lazy::new(|| Mutex::new(None));

/// Drop the cached client so the next `client()` rebuilds it (e.g. after the
/// system proxy changes). Cheap; the pool is re-established lazily.
pub fn reset_http_client() {
    *HTTP_CLIENT.lock().unwrap() = None;
}

fn client() -> Result<reqwest::Client> {
    let mut guard = HTTP_CLIENT.lock().unwrap();
    if let Some(c) = guard.as_ref() {
        return Ok(c.clone());
    }

    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        // Mirror challenge credentials never follow a Location. Preserve the
        // existing bounded redirect behavior for official API/OAuth traffic.
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let mirror = attempt
                .previous()
                .iter()
                .any(|url| url.host_str().is_some_and(is_mirror_runtime_host));
            if mirror || attempt.previous().len() >= 10 {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }))
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(30))
        // Keep idle connections warm across the burst of scan requests.
        .pool_idle_timeout(std::time::Duration::from_secs(90));
    builder = crate::tls::configure(builder);

    // Bangumi (api.bgm.tv / lain.bgm.tv) is frequently DNS-poisoned in mainland
    // China, so a direct connection times out. Auto-detect the system HTTP proxy
    // (e.g. clash/v2rayN at 127.0.0.1:7890) and route requests through it.
    if let Some(proxy_url) = detect_system_proxy() {
        if let Ok(p) = reqwest::Proxy::all(&proxy_url) {
            builder = builder.proxy(p);
        }
    }

    let built = builder.build().context("build http client")?;
    *guard = Some(built.clone());
    Ok(built)
}

/// Detect a system HTTP proxy: environment variables first, then the native
/// desktop setting used by the current platform.
pub fn detect_system_proxy() -> Option<String> {
    for var in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(val) = std::env::var(var) {
            let v = val.trim();
            if !v.is_empty() {
                return Some(normalize_proxy(v));
            }
        }
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        if let Some(p) = crate::apple_proxy::system_proxy() {
            return Some(p);
        }
    }
    #[cfg(windows)]
    {
        if let Some(p) = read_windows_proxy() {
            return Some(p);
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(p) = read_linux_desktop_proxy() {
            return Some(p);
        }
    }
    None
}

fn normalize_proxy(v: &str) -> String {
    let v = v.trim();
    if v.contains("://") {
        v.to_string()
    } else {
        format!("http://{}", v)
    }
}

#[cfg(target_os = "linux")]
fn read_linux_desktop_proxy() -> Option<String> {
    let mode = gsettings_value(&["get", "org.gnome.system.proxy", "mode"])?;
    let https = gsettings_proxy_endpoint("org.gnome.system.proxy.https");
    let http = gsettings_proxy_endpoint("org.gnome.system.proxy.http");
    desktop_proxy_from_values(&mode, https.as_ref(), http.as_ref())
}

#[cfg(target_os = "linux")]
fn gsettings_proxy_endpoint(schema: &str) -> Option<(String, u16)> {
    let host = gsettings_value(&["get", schema, "host"])?;
    let host = host.trim_matches('\'').trim().to_string();
    let port = gsettings_value(&["get", schema, "port"])?;
    let port = port.trim().parse::<u16>().ok()?;
    Some((host, port))
}

#[cfg(any(target_os = "linux", test))]
fn desktop_proxy_from_values(
    mode: &str,
    https: Option<&(String, u16)>,
    http: Option<&(String, u16)>,
) -> Option<String> {
    if mode.trim_matches('\'') != "manual" {
        return None;
    }

    // HTTPS URLs use an HTTP CONNECT proxy in the standard GNOME settings.
    // Prefer the HTTPS entry, then fall back to the HTTP entry when desktops
    // are configured to use the same proxy for all protocols.
    for (host, port) in [https, http].into_iter().flatten() {
        let host = host.trim();
        if host.is_empty() || *port == 0 {
            continue;
        }
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        return Some(format!("http://{host}:{port}"));
    }
    None
}

#[cfg(target_os = "linux")]
fn gsettings_value(args: &[&str]) -> Option<String> {
    use std::process::Command;

    let output = Command::new("gsettings").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(windows)]
fn read_windows_proxy() -> Option<String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = hkcu
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
        .ok()?;
    let enabled: u32 = key.get_value("ProxyEnable").unwrap_or(0);
    if enabled == 0 {
        return None;
    }
    let server: String = key.get_value("ProxyServer").ok()?;
    let server = server.trim();
    if server.is_empty() {
        return None;
    }
    // "127.0.0.1:7890" (simple) or "http=host:port;https=host:port;socks=..."
    if !server.contains('=') {
        return Some(normalize_proxy(server));
    }
    // Prefer https entry, then http.
    let mut http_val: Option<String> = None;
    for part in server.split(';') {
        let part = part.trim();
        if let Some((scheme, addr)) = part.split_once('=') {
            let addr = addr.trim();
            if addr.is_empty() {
                continue;
            }
            match scheme.trim().to_ascii_lowercase().as_str() {
                "https" => return Some(normalize_proxy(addr)),
                "http" => http_val = Some(normalize_proxy(addr)),
                _ => {}
            }
        }
    }
    http_val
}

fn auth(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    // Inspect the actual URL, rather than the mutable preference, so concurrent
    // toggles cannot leak a bearer to an already-created mirror request.
    let host = req
        .try_clone()
        .and_then(|r| r.build().ok())
        .and_then(|r| r.url().host_str().map(str::to_owned));
    if host.as_deref().is_some_and(host_may_receive_account_bearer) {
        return mirror_headers(req, false);
    }
    if host.as_deref() != Some("api.bgm.tv") {
        return req;
    }
    let tok = TOKEN.lock().unwrap().clone();
    match tok {
        Some(t) => req.bearer_auth(t),
        None => req,
    }
}

/// Auth for the collection endpoints, which follow their own route choice.
///
/// `auth()` keeps the bearer on the official host because public search/subject
/// traffic can go through the proxy without credentials. Collections are the
/// one case where the user asked the proxy to carry account requests, so the
/// bearer follows the route they picked — and only that one host receives it.
fn collection_auth(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    // Decide from the actual URL so a concurrent toggle cannot send the bearer
    // to a host the request was not built for.
    let host = req
        .try_clone()
        .and_then(|r| r.build().ok())
        .and_then(|r| r.url().host_str().map(str::to_owned));
    let req = if host.as_deref().is_some_and(host_may_receive_account_bearer) {
        mirror_headers(req, false)
    } else if host.as_deref() == Some("api.bgm.tv") {
        req
    } else {
        // Never attach account credentials to any other host.
        return req;
    };
    let tok = TOKEN.lock().unwrap().clone();
    match tok {
        Some(t) => req.bearer_auth(t),
        None => req,
    }
}

// ---- Bangumi API response shapes ----

#[derive(Deserialize)]
struct SearchResponse {
    #[serde(default)]
    data: Vec<RawSubject>,
}

#[derive(Deserialize)]
struct RawSubject {
    id: i64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    name_cn: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    eps: Option<i64>,
    #[serde(default)]
    images: Option<Images>,
    #[serde(default)]
    rating: Option<RawRating>,
    #[serde(default)]
    tags: Option<Vec<RawTag>>,
}

#[derive(Deserialize)]
struct RawRating {
    #[serde(default)]
    score: Option<f64>,
    #[serde(default)]
    total: Option<i64>,
    #[serde(default)]
    rank: Option<i64>,
    /// Vote histogram keyed "1".."10".
    #[serde(default)]
    count: Option<std::collections::HashMap<String, i64>>,
}

impl RawRating {
    /// Histogram as a fixed "n1,n2,...,n10" string (score 1 → 10), or None if
    /// the API sent no votes.
    fn counts_csv(&self) -> Option<String> {
        let map = self.count.as_ref()?;
        let counts: Vec<i64> = (1..=10)
            .map(|i| *map.get(&i.to_string()).unwrap_or(&0))
            .collect();
        if counts.iter().all(|c| *c == 0) {
            return None;
        }
        Some(
            counts
                .iter()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .join(","),
        )
    }
}

#[derive(Deserialize, Serialize)]
struct RawTag {
    #[serde(default)]
    name: String,
    #[serde(default)]
    count: i64,
}

#[derive(Deserialize)]
struct Images {
    #[serde(default)]
    large: Option<String>,
    #[serde(default)]
    common: Option<String>,
    #[serde(default)]
    medium: Option<String>,
}

impl Images {
    fn best(&self) -> Option<String> {
        self.large
            .clone()
            .or_else(|| self.common.clone())
            .or_else(|| self.medium.clone())
    }
}

impl From<RawSubject> for BangumiSubject {
    fn from(r: RawSubject) -> Self {
        let tags = r
            .tags
            .unwrap_or_default()
            .into_iter()
            .filter(|tag| !tag.name.is_empty())
            .take(10)
            .collect::<Vec<_>>();
        let tag_counts = (!tags.is_empty())
            .then(|| serde_json::to_string(&tags).ok())
            .flatten();
        BangumiSubject {
            id: r.id,
            name: r.name,
            name_cn: r.name_cn,
            summary: r.summary,
            cover_url: r.images.and_then(|i| i.best()),
            air_date: r.date,
            eps: r.eps,
            rating: r.rating.as_ref().and_then(|x| x.score).filter(|s| *s > 0.0),
            rating_total: r.rating.as_ref().and_then(|x| x.total).filter(|t| *t > 0),
            rating_rank: r.rating.as_ref().and_then(|x| x.rank).filter(|k| *k > 0),
            rating_counts: r.rating.as_ref().and_then(|x| x.counts_csv()),
            tags: tags.into_iter().map(|tag| tag.name).collect(),
            tag_counts,
        }
    }
}

/// Broadcast weekday derived from an air date "YYYY-MM-DD": 1=Mon .. 7=Sun.
pub fn weekday_of(date: &str) -> Option<i64> {
    let mut it = date.split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let d: i64 = it.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Zeller's congruence (Gregorian), mapped to ISO weekday.
    let (m2, y2) = if m < 3 { (m + 12, y - 1) } else { (m, y) };
    let k = y2 % 100;
    let j = y2 / 100;
    let h = (d + 13 * (m2 + 1) / 5 + k + k / 4 + j / 4 + 5 * j) % 7; // 0=Sat
    Some(((h + 5) % 7) + 1)
}

/// Send a request, retrying on 429 (Bangumi rate-limits aggressively during a
/// batch match run). Returns the first non-429 response.
async fn send_with_backoff(
    mk: impl Fn() -> reqwest::RequestBuilder,
    what: &str,
) -> Result<reqwest::Response> {
    for attempt in 0..4 {
        let builder = mk();
        let mirror_request = builder
            .try_clone()
            .and_then(|r| r.build().ok())
            .is_some_and(|r| r.url().host_str().is_some_and(is_mirror_runtime_host));
        let resp = builder.send().await.map_err(|e| {
            if mirror_request {
                anyhow::anyhow!(MIRROR_FAILURE)
            } else {
                anyhow::Error::new(e).context(format!("{what} request"))
            }
        })?;
        let mirror = resp.url().host_str().is_some_and(is_mirror_runtime_host);
        let html = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("text/html"));
        if mirror && (resp.status().as_u16() == 403 || html) {
            anyhow::bail!(MIRROR_FAILURE);
        }
        if resp.status().as_u16() != 429 {
            return Ok(resp);
        }
        tokio::time::sleep(std::time::Duration::from_millis(900 * (attempt + 1))).await;
    }
    anyhow::bail!("{what}: rate limited (429) after retries");
}

/// Search anime subjects (type=2) by keyword, sorted by relevance.
pub async fn search(keyword: &str, limit: u32) -> Result<Vec<BangumiSubject>> {
    let url = format!("{}/v0/search/subjects?limit={limit}", api_base());
    let body = serde_json::json!({
        "keyword": keyword,
        "sort": "match",
        "filter": { "type": [2] }
    });
    let client = client()?;
    let resp = send_with_backoff(|| auth(client.post(&url).json(&body)), "bangumi search").await?;
    if !resp.status().is_success() {
        anyhow::bail!("bangumi search failed: {}", resp.status());
    }
    let parsed: SearchResponse = resp.json().await.context("parse bangumi search")?;
    Ok(parsed.data.into_iter().map(Into::into).collect())
}

// ---- Legacy search API (GET /search/subject/{kw}) ----
// The v0 search endpoint returns empty for many CJK keywords (especially
// partial or traditional-Chinese titles) where the legacy endpoint still finds
// them, so we fall back to it per keyword.

#[derive(Deserialize)]
struct LegacySearchResponse {
    #[serde(default)]
    list: Option<Vec<LegacySubject>>,
}

#[derive(Deserialize)]
struct LegacySubject {
    id: i64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    name_cn: String,
    #[serde(default)]
    images: Option<Images>,
}

pub async fn search_legacy(keyword: &str, limit: u32) -> Result<Vec<BangumiSubject>> {
    let encoded = urlencode(keyword);
    let url = format!(
        "{}/search/subject/{encoded}?type=2&max_results={limit}&responseGroup=small",
        api_base()
    );
    let client = client()?;
    let resp = send_with_backoff(|| auth(client.get(&url)), "bangumi legacy search").await?;
    if !resp.status().is_success() {
        anyhow::bail!("bangumi legacy search failed: {}", resp.status());
    }
    // On no results this endpoint can return junk/absent fields; be lenient.
    let parsed: LegacySearchResponse = match resp.json().await {
        Ok(p) => p,
        Err(_) => return Ok(Vec::new()),
    };
    Ok(parsed
        .list
        .unwrap_or_default()
        .into_iter()
        .map(|s| BangumiSubject {
            id: s.id,
            name: s.name,
            name_cn: s.name_cn,
            summary: String::new(),
            cover_url: s.images.and_then(|i| i.best()),
            air_date: None,
            eps: None,
            rating: None,
            rating_total: None,
            rating_rank: None,
            rating_counts: None,
            tags: Vec::new(),
            tag_counts: None,
        })
        .collect())
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Generate progressively looser keyword variants from a raw title, so a title
/// like "Hina Logi from Luck & Logic" also tries "Hina Logi from Luck Logic",
/// "Hina Logi", "Luck Logic", etc. Ordered most-specific first, de-duplicated.
fn keyword_variants(title: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push = |s: String, out: &mut Vec<String>| {
        let s = s.trim().to_string();
        if s.len() >= 2 && !out.iter().any(|e| e.eq_ignore_ascii_case(&s)) {
            out.push(s);
        }
    };

    push(title.to_string(), &mut out);

    // Bangumi is simplified-Chinese native: for traditional-Chinese filenames
    // the simplified full title is the single best keyword — try it right
    // after the original, not last.
    let simp_full = simplet2s::convert(title);
    push(simp_full, &mut out);

    // Drop punctuation (& , : ~ -) -> spaces.
    let depunct: String = title
        .chars()
        .map(|c| {
            if "&,:~-_!！？?・/".contains(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    let depunct = depunct.split_whitespace().collect::<Vec<_>>().join(" ");
    push(depunct.clone(), &mut out);

    // Split on connective words ("from", "the", "no", "wa", "to") and keep the
    // longer halves as separate keywords.
    let lower = depunct.to_lowercase();
    for sep in [" from ", " the ", " feat ", " x "] {
        if let Some(idx) = lower.find(sep) {
            let (a, b) = depunct.split_at(idx);
            let b = &b[sep.len()..];
            push(a.to_string(), &mut out);
            push(b.to_string(), &mut out);
        }
    }

    // First 1-3 words (helps when a subtitle is appended).
    let words: Vec<&str> = depunct.split_whitespace().collect();
    if words.len() > 3 {
        push(words[..3].join(" "), &mut out);
    }
    if words.len() > 2 {
        push(words[..2].join(" "), &mut out);
    }
    // Last two words (often the distinctive part, e.g. "Luck Logic", "U149").
    if words.len() >= 2 {
        push(words[words.len() - 2..].join(" "), &mut out);
    }
    if let Some(last) = words.last() {
        if last.len() >= 3 {
            push(last.to_string(), &mut out);
        }
    }

    // Mixed CJK+Latin titles ("我们不可能成为恋人 ... Watanare Next Sunshine"):
    // also try the CJK-only and Latin-only portions on their own.
    let is_cjk_word = |w: &&str| w.chars().any(|c| (c as u32) > 0x2E7F);
    let cjk: Vec<&str> = words.iter().filter(|w| is_cjk_word(w)).copied().collect();
    let latin: Vec<&str> = words.iter().filter(|w| !is_cjk_word(w)).copied().collect();
    if !cjk.is_empty() && !latin.is_empty() {
        push(cjk.join(" "), &mut out);
        push(latin.join(" "), &mut out);
    }

    // Filenames from Taiwan/HK groups use traditional Chinese while Bangumi's
    // name_cn is simplified — add simplified versions of every variant.
    for i in 0..out.len() {
        let simp = simplet2s::convert(&out[i]);
        if simp != out[i] {
            push(simp, &mut out);
        }
    }

    out
}

/// Find the best Bangumi match for a raw parsed title.
///
/// Strategy (calibrated against real library failures): the API's own ranking
/// for a FULL-title query is trustworthy — for romaji titles v0 almost always
/// puts the right show in the top hits even when our text similarity to the
/// JP/CN names is zero. Truncated keyword variants ("Riddle", "Another World",
/// "Witches") exist only to rescue titles the full query can't find, and their
/// hits must pass a hard evidence gate, otherwise fragments match unrelated
/// shows. Returns None below a confidence floor — unmatched beats wrong.
pub async fn best_match(title: &str) -> Result<Option<BangumiSubject>> {
    let variants = keyword_variants(title);
    let norm_title = normalize_for_match(title);
    let t_len = norm_title.chars().count().max(1);

    let mut best: Option<(f64, BangumiSubject)> = None;
    let mut seen_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();

    for kw in variants.iter() {
        let coverage = (normalize_for_match(kw).chars().count() as f64 / t_len as f64).min(1.0);
        // v0 search first. IMPORTANT: only fall back to the legacy fuzzy
        // endpoint when v0 *successfully* returned nothing — a transient v0
        // error (rate limit) must NOT reroute to the much looser legacy
        // matcher at full trust, that's how "Bocchi the Rock!" once matched a
        // GoBots movie. Retry the error once instead.
        let mut hits = Vec::new();
        let mut v0_confirmed_empty = false;
        let mut last_v0_error = None;
        for attempt in 0..2 {
            match search(kw, 5).await {
                Ok(h) if h.is_empty() => {
                    v0_confirmed_empty = true;
                    break;
                }
                Ok(h) => {
                    hits = h;
                    break;
                }
                Err(error) if attempt == 0 => {
                    last_v0_error = Some(error);
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                Err(error) => last_v0_error = Some(error),
            }
        }
        // Trying more keyword variants cannot repair a dead API connection.
        // Propagate the transport failure so the scan-level circuit breaker can
        // stop the remaining library after three failed titles. `Ok(None)` is
        // reserved for requests which actually reached Bangumi but found no
        // sufficiently reliable match.
        if hits.is_empty() && !v0_confirmed_empty {
            return Err(last_v0_error
                .unwrap_or_else(|| anyhow::anyhow!("bangumi search failed without a response")));
        }
        let mut legacy = false;
        if hits.is_empty() && v0_confirmed_empty {
            hits = search_legacy(kw, 5).await.unwrap_or_default();
            legacy = true;
        }
        // Legacy fuzzy matching is decent for CJK keywords (v0's blind spot)
        // and for abbreviation lookups, but noticeably looser — trust its
        // top hit a bit less, latin keywords least.
        let full_base = if !legacy {
            0.55
        } else if kw.chars().any(|c| (c as u32) > 0x2E7F) {
            0.50
        } else {
            0.42
        };
        for (hi, cand) in hits.into_iter().enumerate() {
            if !seen_ids.insert(cand.id) {
                continue;
            }
            // An exact normalized-title match is unbeatable — take it and stop.
            let exact = normalize_for_match(&cand.name) == norm_title
                || normalize_for_match(&cand.name_cn) == norm_title;
            let score = score_candidate(&norm_title, title, &cand, coverage, full_base, hi);
            let better = match &best {
                Some((bs, _)) => score > *bs,
                None => true,
            };
            if better {
                best = Some((score, cand));
            }
            if exact {
                return Ok(best.map(|(_, c)| c));
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }

    // Below the floor, report no match instead of a guess.
    Ok(best.filter(|(s, _)| *s >= 0.38).map(|(_, c)| c))
}

/// Normalize a string for fuzzy title comparison: fold traditional Chinese to
/// simplified (filenames from TW/HK groups vs Bangumi's simplified name_cn),
/// lowercase, keep only alphanumeric.
fn normalize_for_match(s: &str) -> String {
    simplet2s::convert(s)
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_lowercase()
}

/// Score a candidate against the parsed title.
///
/// `coverage` is how much of the title the search keyword covered (1.0 = the
/// full title was queried). Full-title hits get a rank-based trust prior;
/// truncated-keyword hits get NO prior and must clear a hard text-evidence
/// gate instead, because a fragment like "Riddle" or "Another World" happily
/// returns real-but-unrelated shows.
fn score_candidate(
    norm_title: &str,
    raw_title: &str,
    cand: &BangumiSubject,
    coverage: f64,
    full_base: f64,
    hit_idx: usize,
) -> f64 {
    let n_name = normalize_for_match(&cand.name);
    let n_cn = normalize_for_match(&cand.name_cn);

    // An exact normalized-title match trumps everything, regardless of which
    // keyword variant or API rank surfaced it — the sequel "…再次闪耀" must
    // never outrank the identically-titled base show.
    if n_name == *norm_title || n_cn == *norm_title {
        return 2.0 - 0.02 * hit_idx as f64;
    }

    // Raw text overlap, before any bonuses — this is what the truncated-variant
    // evidence gate checks.
    let raw_overlap = overlap(norm_title, &n_name).max(overlap(norm_title, &n_cn));
    let mut sim = raw_overlap;

    // Distinctive shared token bonus: parsed titles are romaji while Bangumi
    // names are JP/CN, so bigram overlap is weak — but a shared Latin/digit
    // token like "u149"/"086" is a very strong signal. Extract tokens from the
    // raw (separator-preserving) title so "u149" stays whole.
    let name_blob = format!("{}{}", n_name, n_cn);
    let mut token_bonus: f64 = 0.0;
    let mut shared_digit_token = false;
    for t in latin_tokens(raw_title) {
        let t = t.to_lowercase();
        // ignore generic short words
        if t.len() < 3 || GENERIC_TOKENS.contains(&t.as_str()) {
            continue;
        }
        // digit-bearing tokens (u149, 086, 100) are near-unique identifiers:
        // shared -> strong bonus; missing from candidate -> strong penalty
        // (separates a show from its spin-offs/specials).
        let has_digit = t.chars().any(|c| c.is_ascii_digit());
        if name_blob.contains(&t) {
            token_bonus += if has_digit { 0.6 } else { 0.35 };
            shared_digit_token |= has_digit;
        } else if has_digit {
            token_bonus -= 0.6;
        }
    }
    sim += token_bonus.clamp(-0.7, 0.7);

    // Penalise candidates carrying extra distinctive Latin tokens the title does
    // NOT have — these are usually spin-offs/compilations (e.g. "Spin-off",
    // "8th anniversary") or plain different shows sharing one word.
    let title_toks: std::collections::HashSet<String> = latin_tokens(raw_title)
        .into_iter()
        .map(|t| t.to_lowercase())
        .collect();
    let mut extra: f64 = 0.0;
    let mut cand_distinctive: std::collections::HashSet<String> = std::collections::HashSet::new();
    for t in latin_tokens(&cand.name)
        .into_iter()
        .chain(latin_tokens(&cand.name_cn))
    {
        let t = t.to_lowercase();
        if t.len() >= 3 && !GENERIC_TOKENS.contains(&t.as_str()) {
            if !title_toks.contains(&t) && !cand_distinctive.contains(&t) {
                extra += 1.0;
            }
            cand_distinctive.insert(t);
        }
    }
    sim -= (extra * 0.15).min(0.6);

    // And the mirror: when the candidate's name is itself mostly Latin text,
    // the TITLE's distinctive words should appear in it — "This Way Up" or
    // "Cosmic Baton Girl" sharing one word with a long romaji title is a
    // different show. JP/CN-named candidates are exempt (romaji title vs
    // kanji name with zero overlap is the normal correct case).
    let latinish = |s: &str| {
        let total = s.chars().filter(|c| c.is_alphanumeric()).count();
        if total == 0 {
            return false;
        }
        let ascii = s.chars().filter(|c| c.is_ascii_alphanumeric()).count();
        ascii * 10 >= total * 6
    };
    let cand_is_latin = latinish(&cand.name) || latinish(&cand.name_cn);
    let mut missing_title_tokens: f64 = 0.0;
    for t in latin_tokens(raw_title) {
        let t = t.to_lowercase();
        if t.len() >= 3
            && !GENERIC_TOKENS.contains(&t.as_str())
            && !t.chars().any(|c| c.is_ascii_digit())
            && !name_blob.contains(&t)
        {
            missing_title_tokens += 1.0;
        }
    }
    if !cand_distinctive.is_empty() && cand_is_latin {
        sim -= (missing_title_tokens * 0.2).min(0.5);
    }

    // When the title contains CJK, a candidate whose own CJK text is mostly
    // absent from the title is a different show that merely shares a Latin
    // word (e.g. "宝石宠物 Sunshine" matching "…Watanare Next Sunshine") —
    // penalise by the fraction of missing CJK chars, using the better of
    // name/name_cn.
    let title_cjk: std::collections::HashSet<char> = norm_title
        .chars()
        .filter(|c| (*c as u32) > 0x2E7F)
        .collect();
    if !title_cjk.is_empty() {
        let miss_frac = |n: &str| {
            let chars: Vec<char> = n.chars().filter(|c| (*c as u32) > 0x2E7F).collect();
            if chars.len() < 2 {
                return 0.0;
            }
            let missing = chars.iter().filter(|c| !title_cjk.contains(c)).count();
            missing as f64 / chars.len() as f64
        };
        sim -= 0.5 * miss_frac(&n_name).min(miss_frac(&n_cn));
    }

    // A candidate whose entire name is a tiny fragment of the title can rack up
    // containment + token bonuses while explaining almost none of the title.
    let cand_len = n_name.chars().count().max(n_cn.chars().count());
    let t_len = norm_title.chars().count();
    if cand_len * 3 < t_len && !shared_digit_token {
        sim = sim.min(0.45);
    }

    // Season discrimination: when the title names a season, a candidate naming
    // a DIFFERENT season is the wrong entry no matter how similar the rest is
    // ("…S04E10" files once landed inside the season-3 entry). A candidate
    // with no season marker is usually the season-1/base entry — also wrong
    // for an explicit season ≥2, but less certainly.
    if let Some(ts) = season_marker(raw_title) {
        let cs = season_marker(&cand.name).or_else(|| season_marker(&cand.name_cn));
        match cs {
            Some(c) if c == ts => sim += 0.35,
            Some(_) => sim -= 0.5,
            None => {
                if ts >= 2 {
                    sim -= 0.25;
                }
            }
        }
    }

    if coverage >= 0.85 {
        // Full-title query: the API's #1 hit for the complete title is right
        // far more often than our text similarity can tell (romaji title vs
        // kanji names has zero overlap), so the top hit gets a dominant prior
        // and later hits only a small one — they must win on real evidence.
        let prior = if hit_idx == 0 {
            full_base
        } else {
            (0.16 - 0.03 * (hit_idx as f64 - 1.0)).max(0.0)
        };
        sim += prior;
    } else {
        // Truncated-keyword hit: no prior, and unless anchored by a shared
        // digit-bearing token (the "U149" case), demand strong raw text
        // overlap — a shared English word plus its bonus is NOT enough. A
        // mostly-Latin candidate must also cover every distinctive title
        // word: "Defective Detective" has high bigram noise against
        // "Star-Detective Precure" but is missing "precure".
        if !shared_digit_token
            && (raw_overlap < 0.65 || (cand_is_latin && missing_title_tokens > 0.0))
        {
            return sim.min(0.2);
        }
        sim -= 0.10 * (1.0 - coverage);
        sim -= 0.02 * hit_idx as f64;
    }

    sim
}

const GENERIC_TOKENS: &[&str] = &[
    "the", "and", "from", "season", "part", "movie", "tv", "ova", "special", "girls", "boys",
    "story", "world", "life", "love", "no", "wa", "to", "ni", "star", "next", "new", "girl",
    "this", "that",
];

/// Extract a season number from a title or subject name: "Season 4",
/// "4th season", "S04", "第四季", "第4季". Returns None when no marker.
fn season_marker(s: &str) -> Option<u32> {
    static RE_EN: Lazy<regex::Regex> = Lazy::new(|| {
        regex::Regex::new(
            r"(?i)(?:season\s*(\d{1,2})|(\d{1,2})(?:st|nd|rd|th)\s*season|\bS(\d{2})\b)",
        )
        .unwrap()
    });
    static RE_CJK: Lazy<regex::Regex> =
        Lazy::new(|| regex::Regex::new(r"第\s*([0-9一二三四五六七八九十]{1,3})\s*[季期]").unwrap());
    if let Some(c) = RE_EN.captures(s) {
        let g = c.get(1).or_else(|| c.get(2)).or_else(|| c.get(3))?;
        return g.as_str().parse().ok();
    }
    if let Some(c) = RE_CJK.captures(s) {
        let v = c.get(1)?.as_str();
        if let Ok(n) = v.parse::<u32>() {
            return Some(n);
        }
        return match v {
            "一" => Some(1),
            "二" => Some(2),
            "三" => Some(3),
            "四" => Some(4),
            "五" => Some(5),
            "六" => Some(6),
            "七" => Some(7),
            "八" => Some(8),
            "九" => Some(9),
            "十" => Some(10),
            _ => None,
        };
    }
    None
}

/// Extract alnum tokens from a title, splitting on separators/spaces but keeping
/// letter+digit combos whole, e.g. "U149" / "0080" / "Gundam".
fn latin_tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_string())
        .collect()
}

/// Rough similarity: fraction of the shorter string's character-bigrams that
/// appear in the other. Cheap and good enough to disambiguate candidates.
fn overlap(a: &str, b: &str) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    // Direct containment is a strong signal, scaled by how much of the longer
    // string is covered — a short fragment contained in a long title (or vice
    // versa) is weak evidence, near-equal strings are near-exact.
    if b.contains(a) || a.contains(b) {
        let la = a.chars().count() as f64;
        let lb = b.chars().count() as f64;
        let ratio = la.min(lb) / la.max(lb);
        return 0.15 + 0.85 * ratio;
    }
    let ab = bigrams(a);
    let bb = bigrams(b);
    if ab.is_empty() || bb.is_empty() {
        return 0.0;
    }
    // Fraction of the shorter string's UNIQUE bigrams found in the longer one.
    // (Counting the longer side's duplicate bigrams against the shorter length
    // once scored "This Way Up" a perfect 1.0 against a 50-char title.)
    let (short, long) = if ab.len() <= bb.len() {
        (&ab, &bb)
    } else {
        (&bb, &ab)
    };
    let uniq: std::collections::HashSet<&String> = short.iter().collect();
    let common = uniq.iter().filter(|g| long.contains(**g)).count();
    common as f64 / uniq.len() as f64
}

fn bigrams(s: &str) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() < 2 {
        return vec![s.to_string()];
    }
    chars.windows(2).map(|w| w.iter().collect()).collect()
}

/// Fetch full subject detail by id.
pub async fn subject(id: i64) -> Result<BangumiSubject> {
    let url = format!("{}/v0/subjects/{id}", api_base());
    let client = client()?;
    let resp = send_with_backoff(|| auth(client.get(&url)), "bangumi subject").await?;
    if !resp.status().is_success() {
        anyhow::bail!("bangumi subject failed: {}", resp.status());
    }
    let raw: RawSubject = resp.json().await.context("parse bangumi subject")?;
    Ok(raw.into())
}

pub fn has_token() -> bool {
    TOKEN.lock().unwrap().is_some()
}

// ---- OAuth 2.0 (authorization code flow) ----
//
// Bangumi's OAuth endpoints live on the main site (bgm.tv/oauth), not the API
// host. Flow: open `authorize_url()` in a browser, user approves, Bangumi
// redirects to the registered callback with `?code=...`, then we exchange the
// code for an access + refresh token via `exchange_code()`.
// Docs: https://github.com/bangumi/api/blob/master/docs-raw/How-to-Auth.md

/// Build the browser authorization URL for the given app id and callback.
///
/// Only this page follows the login route choice. The code exchange afterwards
/// is always official: see `oauth_post`.
pub fn authorize_url(client_id: &str, redirect_uri: &str) -> String {
    format!(
        "{}/authorize?client_id={}&response_type=code&redirect_uri={}",
        oauth_page_base(),
        urlencode(client_id),
        urlencode(redirect_uri),
    )
}

/// The token payload returned by the OAuth token endpoint. Field names match
/// Bangumi's JSON so it deserializes directly. Deliberately not `Debug`: this
/// value holds credentials that must never reach a log or panic message.
/// Test-only Debug: shows shape metadata but never the credential fields, so
/// a panic message still cannot leak a token while `unwrap_err()` stays usable.
#[cfg(test)]
impl std::fmt::Debug for OAuthToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthToken")
            .field("expires_in", &self.expires_in)
            .field("user_id", &self.user_id)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Deserialize)]
pub struct OAuthToken {
    pub access_token: String,
    pub refresh_token: String,
    /// Lifetime in seconds (Bangumi returns ~604800 = 7 days).
    pub expires_in: i64,
    #[serde(default)]
    pub user_id: i64,
}

#[derive(Deserialize)]
struct RawOAuthToken {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    #[serde(default)]
    user_id: serde_json::Value,
    error: Option<String>,
    token_type: Option<String>,
}

/// Map a provider error code onto a fixed, client-safe set. Unknown codes and
/// any provider-authored text are collapsed into `unknown_error` so a response
/// body can never be reflected into the UI.
fn oauth_protocol_error(code: &str) -> anyhow::Error {
    let known = match code {
        "invalid_grant"
        | "invalid_token"
        | "invalid_client"
        | "invalid_request"
        | "access_denied"
        | "unauthorized_client"
        | "server_error"
        | "temporarily_unavailable"
        | "unsupported_grant_type" => code,
        _ => "unknown_error",
    };
    anyhow::anyhow!("oauth error: {known}")
}

impl RawOAuthToken {
    fn into_token(self) -> Result<OAuthToken> {
        if let Some(err) = self.error {
            return Err(oauth_protocol_error(&err));
        }
        let user_id = match self.user_id {
            serde_json::Value::Number(n) => n.as_i64().unwrap_or(0),
            serde_json::Value::String(s) => s.parse().unwrap_or(0),
            _ => 0,
        };
        // Bangumi returns a 7-day token; treat an absent or absurd lifetime as
        // a malformed response rather than silently storing an expired token.
        let access_token = self
            .access_token
            .filter(|v| !v.trim().is_empty())
            .context("oauth response missing access_token")?;
        let refresh_token = self
            .refresh_token
            .filter(|v| !v.trim().is_empty())
            .context("oauth response missing refresh_token")?;
        let expires_in = self
            .expires_in
            .filter(|v| *v > 0 && *v <= 366 * 86400)
            .context("oauth response invalid expires_in")?;
        if !self
            .token_type
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("bearer"))
        {
            anyhow::bail!("oauth response invalid token_type");
        }
        Ok(OAuthToken {
            access_token,
            refresh_token,
            expires_in,
            user_id,
        })
    }
}

/// Exchange an authorization `code` for an access + refresh token.
///
/// The `state` echoed back here is the same value the app sent to `/authorize`
/// and already validated against the callback.
///
/// With the mirror login opt-in the token requests go to the reverse proxy,
/// clearing its Anubis challenge first (see [`MirrorChallengeSession`]);
/// every other route keeps the direct official transport.
pub async fn exchange_code(
    client_id: &str,
    client_secret: &str,
    code: &str,
    redirect_uri: &str,
    state: &str,
) -> Result<OAuthToken> {
    let params = [
        ("grant_type", "authorization_code"),
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("state", state),
    ];
    if mirror_route(&OAUTH_VIA_MIRROR) {
        return exchange_code_mirror(&params, client_id).await;
    }
    let mut token = post_token(&params).await?;
    // The exchange alone only proves *a* token was issued. token_status proves
    // it belongs to this client, is still valid, and reports the user id the
    // refresh response omits.
    let status = oauth_post(
        "token_status",
        &[("access_token", token.access_token.as_str())],
    )
    .await?;
    validate_token_status(&status, client_id, &mut token)?;
    Ok(token)
}

/// Refresh an expired access token using the stored refresh token.
///
/// Mirrors [`exchange_code`]'s route choice: the reverse proxy after the
/// explicit login opt-in, the official endpoint otherwise.
pub async fn refresh_token(
    client_id: &str,
    client_secret: &str,
    refresh: &str,
    redirect_uri: &str,
) -> Result<OAuthToken> {
    let params = [
        ("grant_type", "refresh_token"),
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("refresh_token", refresh),
        ("redirect_uri", redirect_uri),
    ];
    if mirror_route(&OAUTH_VIA_MIRROR) {
        let session = MirrorChallengeSession::establish(OAUTH_PAGE_MIRROR).await?;
        let value = session
            .post_form("access_token", &params)
            .await
            .and_then(post_token_from_value)?;
        return Ok(value);
    }
    post_token(&params).await
}

// ---- Mirror OAuth transport with the Anubis challenge solved in-process ----
//
// The reverse proxy fronts the whole site with Anubis, which answers every
// cookie-less request with a proof-of-work challenge page. Its "fast"
// challenge is a plain sha256 PoW meant to be solved by any capable client —
// browser or not. We solve it per the public protocol; the session cookie
// lives only inside the client's in-memory cookie store and nothing about
// the challenge, the cookie or the form bodies is ever logged.

/// Highest Anubis difficulty solved locally. Each hex digit is 16x the work;
/// the deployed site uses 5 (~10^6 hashes, well under a second). Above 6 the
/// solve stops being interactive, so it fails closed instead.
const ANUBIS_MAX_DIFFICULTY: u32 = 6;
/// Wall-clock budget for the PoW loop, so a hostile difficulty cannot pin a
/// core forever.
const ANUBIS_POW_BUDGET: std::time::Duration = std::time::Duration::from_secs(15);

struct AnubisChallenge {
    id: String,
    random_data: String,
    difficulty: u32,
}

fn is_anubis_page(body: &str) -> bool {
    body.contains("/.within.website/x/cmd/anubis/")
}

/// Pull the embedded `anubis_challenge` JSON out of a challenge page. String
/// scanning, not HTML parsing: the marker is stable and an HTML parser would
/// be a new dependency for one page shape.
fn extract_anubis_challenge(html: &str) -> Result<AnubisChallenge> {
    let idx = html
        .find("id=\"anubis_challenge\"")
        .context("mirror challenge page missing challenge data")?;
    let start = html[idx..]
        .find('{')
        .map(|offset| idx + offset)
        .context("mirror challenge page missing challenge data")?;
    let end = html[start..]
        .find("</script>")
        .map(|offset| start + offset)
        .context("mirror challenge page missing challenge data")?;
    let value: serde_json::Value = serde_json::from_str(&html[start..end])
        .map_err(|_| anyhow::anyhow!("mirror challenge page malformed"))?;
    if value["rules"]["algorithm"].as_str() != Some("fast") {
        anyhow::bail!("mirror challenge algorithm unsupported");
    }
    let difficulty = value["rules"]["difficulty"].as_u64().unwrap_or(0) as u32;
    if difficulty == 0 || difficulty > ANUBIS_MAX_DIFFICULTY {
        anyhow::bail!("mirror challenge difficulty out of range");
    }
    let id = value["challenge"]["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("mirror challenge page missing challenge data")?;
    let random_data = value["challenge"]["randomData"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("mirror challenge page missing challenge data")?;
    Ok(AnubisChallenge {
        id: id.to_owned(),
        random_data: random_data.to_owned(),
        difficulty,
    })
}

fn sha256_hex(input: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Solve the PoW: find the nonce whose sha256(random_data + nonce) starts
/// with `difficulty` hex zeros. Bounded by the wall-clock budget.
fn solve_anubis_pow(random_data: &str, difficulty: u32) -> Result<(String, u64)> {
    let prefix = "0".repeat(difficulty as usize);
    let started = std::time::Instant::now();
    let mut nonce: u64 = 0;
    loop {
        let hash = sha256_hex(&format!("{random_data}{nonce}"));
        if hash.starts_with(&prefix) {
            return Ok((hash, nonce));
        }
        nonce = nonce.wrapping_add(1);
        if nonce & 0xFFFFF == 0 && started.elapsed() > ANUBIS_POW_BUDGET {
            anyhow::bail!("mirror challenge solve exceeded time budget");
        }
        if nonce == 0 {
            anyhow::bail!("mirror challenge solve exhausted nonce space");
        }
    }
}

/// One challenge-cleared HTTP client for the mirror OAuth endpoints. `base`
/// is the OAuth base (the site origin plus `/oauth`); tests inject a
/// loopback server, production passes [`OAUTH_PAGE_MIRROR`]. `origin` is the
/// site root the Anubis challenge endpoints live under.
struct MirrorChallengeSession {
    client: reqwest::Client,
    base: String,
    origin: String,
}

/// Test-only Debug so `unwrap()` stays usable; shows no credentials.
#[cfg(test)]
impl std::fmt::Debug for MirrorChallengeSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MirrorChallengeSession")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl MirrorChallengeSession {
    /// Build a cookie-carrying client against `base` and clear one Anubis
    /// challenge.
    async fn establish(base: &str) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .cookie_store(true)
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(30));
        builder = crate::tls::configure(builder);
        // Loopback bases only exist in tests; the system proxy must not sit
        // between the session and its scripted endpoint.
        let is_loopback =
            base.starts_with("http://127.0.0.1") || base.starts_with("http://localhost");
        if !is_loopback {
            if let Some(proxy) = detect_system_proxy() {
                builder =
                    builder.proxy(reqwest::Proxy::all(proxy).context("oauth proxy configuration")?);
            }
        }
        // The Anubis endpoints live at the site root, not under /oauth.
        let origin = base.split('/').take(3).collect::<Vec<_>>().join("/");
        let session = Self {
            client: builder.build().context("oauth client initialization")?,
            base: base.to_owned(),
            origin,
        };
        // One protected request fetches the challenge page.
        let first = session.get_text("access_token").await?;
        if !is_anubis_page(&first) {
            return Ok(session);
        }
        let challenge = extract_anubis_challenge(&first)?;
        let started = std::time::Instant::now();
        let (hash, nonce) = solve_anubis_pow(&challenge.random_data, challenge.difficulty)?;
        // pass-challenge answers 302 and sets the session cookies; the
        // cookie store keeps them for the POSTs below.
        let url = format!(
            "{}/.within.website/x/cmd/anubis/api/pass-challenge?id={}&response={}&nonce={}&redir=%2F&elapsedTime={}",
            session.origin,
            urlencode(&challenge.id),
            urlencode(&hash),
            nonce,
            started.elapsed().as_millis(),
        );
        let resp = session
            .client
            .get(&url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("mirror challenge request failed"))?;
        // Any 2xx/3xx with cookies set is fine; a challenge page back means
        // the solve was rejected.
        if resp.status().as_u16() >= 400 {
            anyhow::bail!("mirror challenge rejected");
        }
        Ok(session)
    }

    async fn get_text(&self, endpoint: &str) -> Result<String> {
        let resp = self
            .client
            .get(format!("{}/{endpoint}", self.base))
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("oauth token request failed"))?;
        read_bounded(resp)
            .await
            .map(|body| String::from_utf8_lossy(&body).into_owned())
    }

    /// POST one OAuth form through the cleared session. The response body is
    /// returned for the same strict parsing as the official transport; a
    /// challenge page still in the way is reported as such.
    async fn post_form(
        &self,
        endpoint: &str,
        params: &[(&str, &str)],
    ) -> Result<serde_json::Value> {
        let resp = self
            .client
            .post(format!("{}/{endpoint}", self.base))
            .header(reqwest::header::ACCEPT, "application/json")
            .form(params)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("oauth token request failed"))?;
        let status = resp.status();
        let body = read_bounded(resp).await?;
        if is_anubis_page(&String::from_utf8_lossy(&body)) {
            anyhow::bail!("mirror challenge expired");
        }
        parse_oauth_response(status, &body)
    }
}

/// Read a response body with the shared 64 KiB bound.
async fn read_bounded(mut resp: reqwest::Response) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("oauth token request failed"))?
    {
        if body.len().saturating_add(chunk.len()) > 64 * 1024 {
            anyhow::bail!("oauth response too large");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn post_token_from_value(value: serde_json::Value) -> Result<OAuthToken> {
    let raw: RawOAuthToken = serde_json::from_value(value)
        .map_err(|_| anyhow::anyhow!("oauth response invalid fields"))?;
    raw.into_token()
}

/// The mirror-route exchange: challenge-cleared POSTs for access_token and
/// token_status, parsed and validated exactly like the official flow.
async fn exchange_code_mirror(params: &[(&str, &str)], client_id: &str) -> Result<OAuthToken> {
    let session = MirrorChallengeSession::establish(OAUTH_PAGE_MIRROR).await?;
    let mut token = session
        .post_form("access_token", params)
        .await
        .and_then(post_token_from_value)?;
    let status = session
        .post_form(
            "token_status",
            &[("access_token", token.access_token.as_str())],
        )
        .await?;
    validate_token_status(&status, client_id, &mut token)?;
    Ok(token)
}

async fn post_token(params: &[(&str, &str)]) -> Result<OAuthToken> {
    let value = oauth_post("access_token", params).await?;
    let raw: RawOAuthToken = serde_json::from_value(value)
        .map_err(|_| anyhow::anyhow!("oauth response invalid fields"))?;
    raw.into_token()
}

/// Parse a token-endpoint response without ever logging or echoing its body:
/// a successful body contains the access and refresh tokens themselves.
fn parse_oauth_response(status: reqwest::StatusCode, body: &[u8]) -> Result<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_slice(body)
        .map_err(|_| anyhow::anyhow!("oauth response invalid JSON (http {})", status.as_u16()))?;
    if let Some(error) = value["error"].as_str() {
        return Err(oauth_protocol_error(error));
    }
    if !status.is_success() {
        anyhow::bail!("oauth request http {}", status.as_u16());
    }
    Ok(value)
}

/// POST to the OAuth endpoints with a dedicated client.
///
/// Deliberately separate from the shared `client()`: that client follows up to
/// ten redirects, and a redirect on a form POST can drop the body or change the
/// method, which turns a valid exchange into an unexplained failure. The token
/// endpoints also need `Accept: application/json`, otherwise Rails may answer
/// with HTML that cannot be parsed.
///
/// Always posts to the official endpoint, even when the authorization page was
/// opened through the reverse proxy: Anubis answers a server-side POST on
/// the current Mirrox site's `/oauth/*` with a challenge page, so that route cannot
/// exchange a code. A code issued after a proxied authorization is accepted
/// here because it comes from the same Bangumi account, not from the host that
/// rendered the form.
async fn oauth_post(endpoint: &str, params: &[(&str, &str)]) -> Result<serde_json::Value> {
    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(30));
    builder = crate::tls::configure(builder);
    if let Some(proxy) = detect_system_proxy() {
        builder = builder.proxy(reqwest::Proxy::all(proxy).context("oauth proxy configuration")?);
    }
    let mut resp = builder
        .build()
        .context("oauth client initialization")?
        .post(format!("{OAUTH_OFFICIAL}/{endpoint}"))
        .header(reqwest::header::ACCEPT, "application/json")
        .form(params)
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("oauth token request failed"))?;
    let status = resp.status();
    // Bound the read: an HTML error page or a proxy captive portal must not be
    // buffered without limit.
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("oauth token request failed"))?
    {
        if body.len().saturating_add(chunk.len()) > 64 * 1024 {
            anyhow::bail!("oauth response too large");
        }
        body.extend_from_slice(&chunk);
    }
    parse_oauth_response(status, &body)
}

/// Confirm the freshly issued token really belongs to this client and is live.
///
/// `token_status` returns the client id, an absolute expiry and the user id;
/// the documented refresh response omits `user_id`, so this is also where a
/// refreshed session recovers its identity.
fn validate_token_status(
    value: &serde_json::Value,
    client_id: &str,
    token: &mut OAuthToken,
) -> Result<()> {
    let number = |v: &serde_json::Value| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    };
    let client = value["client_id"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| value["client_id"].as_i64().map(|v| v.to_string()));
    let user_id = number(&value["user_id"]).filter(|v| *v > 0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    let expires = number(&value["expires"]).filter(|v| *v > now);
    if client.as_deref() != Some(client_id)
        || user_id.is_none()
        || expires.is_none()
        || value["access_token"].as_str() != Some(token.access_token.as_str())
        || (token.user_id > 0 && Some(token.user_id) != user_id)
    {
        anyhow::bail!("oauth token verification failed");
    }
    token.user_id = user_id.unwrap();
    // Trust whichever lifetime is shorter.
    token.expires_in = token.expires_in.min(expires.unwrap() - now);
    Ok(())
}

// ---- Collection endpoints ----

#[derive(Deserialize)]
struct RawCollection {
    #[serde(rename = "type", default)]
    kind: Option<i64>,
}

#[derive(Deserialize)]
struct RawUserCollection {
    subject_id: i64,
    #[serde(rename = "type", default)]
    kind: i64,
}

#[derive(Deserialize)]
struct CollectionPage {
    #[serde(default)]
    data: Vec<RawUserCollection>,
    total: i64,
    #[serde(default)]
    offset: i64,
}

/// Validate one page of a collection listing. A failure here must reach the
/// caller: silently returning the pages fetched so far would let the UI report
/// a complete sync while the library is only partially updated.
///
/// A 404 on the *first* page is the endpoint's answer for an account with no
/// collections and is reported as an empty page; later 404s are real failures.
fn parse_collection_page(
    status: reqwest::StatusCode,
    body: &[u8],
    offset: i64,
) -> Result<Option<CollectionPage>> {
    if status == reqwest::StatusCode::NOT_FOUND && offset == 0 {
        return Ok(None);
    }
    if !status.is_success() {
        anyhow::bail!("bangumi collections http {}", status.as_u16());
    }
    let page: CollectionPage = serde_json::from_slice(body)
        .map_err(|_| anyhow::anyhow!("bangumi collections invalid response"))?;
    if page.offset != offset || page.total < 0 || (page.data.is_empty() && offset < page.total) {
        anyhow::bail!("bangumi collections incomplete page");
    }
    Ok(Some(page))
}

/// Fetch all anime subjects the user has collected, as (subject_id, type).
/// type: 1=想看, 2=看过, 3=在看, 4=搁置, 5=抛弃.
/// Requires a token; returns empty vec when unauthenticated.
pub async fn all_collections() -> Result<Vec<(i64, i64)>> {
    if !has_token() {
        return Ok(Vec::new());
    }
    // Read endpoints need the real username; `-` only works for writes.
    let username = current_username().await?;
    let mut out = Vec::new();
    let limit = 50u32;
    let mut offset = 0i64;
    let client = client()?;
    loop {
        let url = format!(
            "{}/v0/users/{username}/collections?subject_type=2&limit={limit}&offset={offset}",
            collection_base()
        );
        let resp = send_with_backoff(
            || collection_auth(client.get(&url)),
            "bangumi all_collections",
        )
        .await?;
        let Some(page) = parse_collection_page(resp.status(), &resp.bytes().await?, offset)? else {
            return Ok(out);
        };
        for item in &page.data {
            if item.kind > 0 {
                out.push((item.subject_id, item.kind));
            }
        }
        offset += page.data.len() as i64;
        if offset >= page.total || page.data.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    Ok(out)
}

/// The logged-in user's collection type for ONE subject (fast, for just-bound entries).
pub async fn collection_status(subject_id: i64) -> Result<Option<i64>> {
    if !has_token() {
        return Ok(None);
    }
    // Read endpoint needs the real username; `-` only works for writes.
    let username = current_username().await?;
    let url = format!(
        "{}/v0/users/{username}/collections/{subject_id}",
        collection_base()
    );
    let client = client()?;
    let resp =
        send_with_backoff(|| collection_auth(client.get(&url)), "bangumi collection").await?;
    match resp.status().as_u16() {
        404 | 401 | 403 => Ok(None),
        s if (200..300).contains(&s) => {
            let raw: RawCollection = resp.json().await.context("parse bangumi collection")?;
            Ok(raw.kind)
        }
        s => anyhow::bail!("bangumi collection failed: {s}"),
    }
}

/// Update (or create) the user's collection for a subject.
/// collection_type: 1=想看, 2=看过, 3=在看, 4=搁置, 5=抛弃.
///
/// Uses POST, which both creates a new collection (202) and updates an existing
/// one. PATCH only works on already-collected subjects (404 "subject not
/// collected" otherwise), so POST is the single correct verb for both cases.
pub async fn update_collection(subject_id: i64, collection_type: i64) -> Result<()> {
    if !has_token() {
        anyhow::bail!("no token set");
    }
    let url = format!("{}/v0/users/-/collections/{subject_id}", collection_base());
    let body = serde_json::json!({ "type": collection_type });
    let client = client()?;
    let resp = send_with_backoff(
        || collection_auth(client.post(&url).json(&body)),
        "bangumi update_collection",
    )
    .await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("bangumi update_collection failed: {status} {text}");
    }
    Ok(())
}

// ---- Episode titles from Bangumi ----

#[derive(Deserialize)]
struct RawEpisodePage {
    #[serde(default)]
    total: Option<u32>,
    #[serde(default)]
    data: Vec<RawEpisode>,
}

#[derive(Deserialize)]
struct RawEpisode {
    /// 0=本篇, 1=SP, 2=OP, 3=ED, 4=预告CM, 5=MAD, 6=其他
    #[serde(rename = "type", default)]
    kind: i64,
    #[serde(default)]
    ep: Option<f64>,
    #[serde(default)]
    sort: Option<f64>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    name_cn: String,
}

pub struct EpisodeTitle {
    pub ep: i64,
    /// Absolute number across seasons when Bangumi reports one (`sort`). A
    /// later season restarts `ep` at 1 while releases keep counting on.
    pub sort: Option<i64>,
    pub name: String,
    pub name_cn: String,
}

fn whole_number(v: f64) -> Option<i64> {
    (v.is_finite() && v > 0.0 && v.fract() == 0.0 && v < i64::MAX as f64).then_some(v as i64)
}

/// Numbers a title should be filed under: every `ep` first, then each `sort`
/// that no `ep` already claims. Both numbering schemes name real files, but an
/// `ep` match must never be displaced by another episode's `sort`.
pub fn episode_title_numbers(titles: &[EpisodeTitle]) -> Vec<(i64, &EpisodeTitle)> {
    let claimed: std::collections::HashSet<i64> = titles.iter().map(|t| t.ep).collect();
    let mut out: Vec<(i64, &EpisodeTitle)> = titles.iter().map(|t| (t.ep, t)).collect();
    let mut seen = claimed.clone();
    for t in titles {
        if let Some(s) = t.sort.filter(|s| *s != t.ep && !claimed.contains(s)) {
            if seen.insert(s) {
                out.push((s, t));
            }
        }
    }
    out
}

/// Fetch episode titles for a subject's main episodes (type=0).
pub async fn subject_episode_titles(subject_id: i64, limit: u32) -> Result<Vec<EpisodeTitle>> {
    let client = client()?;
    subject_episode_titles_at(&client, &api_base(), subject_id, limit).await
}

async fn subject_episode_titles_at(
    client: &reqwest::Client,
    base: &str,
    subject_id: i64,
    limit: u32,
) -> Result<Vec<EpisodeTitle>> {
    let mut titles = Vec::new();
    let mut offset = 0;
    while offset < limit {
        // Bangumi v0 lists episodes at /episodes; the maximum page is 200.
        let page_limit = (limit - offset).min(200);
        let url = format!(
            "{base}/v0/episodes?subject_id={subject_id}&type=0&limit={page_limit}&offset={offset}"
        );
        let resp = send_with_backoff(|| auth(client.get(&url)), "bangumi episode titles").await?;
        if !resp.status().is_success() {
            anyhow::bail!("bangumi episode titles failed: {}", resp.status());
        }
        let page: RawEpisodePage = resp.json().await.context("parse bangumi episode titles")?;
        let received = page.data.len().min(page_limit as usize) as u32;
        titles.extend(
            page.data
                .into_iter()
                .take(page_limit as usize)
                .filter(|e| e.kind == 0)
                .filter_map(|e| {
                    let number = e.ep.filter(|n| *n > 0.0).or(e.sort)?;
                    // Never turn episode 12.5 into episode 12's title.
                    let number = whole_number(number)?;
                    Some(EpisodeTitle {
                        ep: number,
                        sort: e.sort.and_then(whole_number),
                        name: e.name.trim().to_owned(),
                        name_cn: e.name_cn.trim().to_owned(),
                    })
                }),
        );
        offset += received;
        if received < page_limit || page.total.is_some_and(|total| offset >= total) {
            break;
        }
    }
    Ok(titles)
}

#[cfg(test)]
mod episode_title_tests {
    use super::*;
    use crate::test_http::{respond_json, MockHttpServer};

    #[tokio::test]
    async fn titles_use_official_endpoint_and_bounded_pagination() {
        let data = (1..=200).map(|n| serde_json::json!({"ep":n,"sort":n,"type":0,"name":"Original","name_cn":"中文标题"})).collect::<Vec<_>>();
        let server = MockHttpServer::start(vec![
            respond_json(
                200,
                serde_json::json!({"total":201,"data":data}).to_string(),
            ),
            respond_json(
                200,
                r#"{"total":201,"data":[{"sort":201,"type":0,"name":"Last","name_cn":""}]}"#,
            ),
        ])
        .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let titles = subject_episode_titles_at(&client, &server.base_url(), 7, 500)
            .await
            .unwrap();
        assert_eq!(titles.len(), 201);
        assert_eq!(titles[0].name_cn, "中文标题");
        assert_eq!(titles[200].ep, 201);
        assert_eq!(titles[200].name, "Last");
        assert_eq!(
            server.request_lines(),
            [
                "GET /v0/episodes?subject_id=7&type=0&limit=200&offset=0",
                "GET /v0/episodes?subject_id=7&type=0&limit=200&offset=200",
            ]
        );
    }

    #[tokio::test]
    async fn fractional_special_and_missing_numbers_do_not_overwrite_main_episodes() {
        let server = MockHttpServer::start(vec![respond_json(200,
            r#"{"total":5,"data":[{"ep":1.5,"type":0,"name":"Recap"},{"ep":1,"type":1,"name":"Special"},{"name":"Unknown"},{"ep":0,"sort":2,"type":0,"name":"Original"},{"ep":3,"type":0,"name_cn":"Title"}]}"#)]).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let titles = subject_episode_titles_at(&client, &server.base_url(), 7, 5)
            .await
            .unwrap();
        assert_eq!(titles.iter().map(|t| t.ep).collect::<Vec<_>>(), [2, 3]);
        assert_eq!(server.requests().len(), 1);
    }

    fn title(ep: i64, sort: Option<i64>, name: &str) -> EpisodeTitle {
        EpisodeTitle {
            ep,
            sort,
            name: name.into(),
            name_cn: String::new(),
        }
    }

    #[test]
    fn later_season_titles_are_filed_under_ep_and_absolute_numbers() {
        // Subject 568244: ep 1..12 carries sort 49..60.
        let titles: Vec<_> = (1..=12)
            .map(|n| title(n, Some(n + 48), &format!("t{n}")))
            .collect();
        let numbers = episode_title_numbers(&titles);
        assert_eq!(numbers.len(), 24);
        let find = |n: i64| {
            numbers
                .iter()
                .find(|(k, _)| *k == n)
                .unwrap()
                .1
                .name
                .clone()
        };
        assert_eq!(find(1), "t1");
        assert_eq!(find(49), "t1");
        assert_eq!(find(60), "t12");
    }

    #[test]
    fn sort_never_displaces_another_episodes_ep() {
        // Episode 2 has sort 1 while episode 1 owns ep 1.
        let titles = vec![title(1, Some(1), "a"), title(2, Some(1), "b")];
        let numbers = episode_title_numbers(&titles);
        assert_eq!(numbers.len(), 2);
        assert_eq!(numbers.iter().find(|(k, _)| *k == 1).unwrap().1.name, "a");
        // Two episodes sharing one sort: the first wins, no duplicate keys.
        let titles = vec![title(1, Some(9), "a"), title(2, Some(9), "b")];
        let numbers = episode_title_numbers(&titles);
        assert_eq!(numbers.iter().filter(|(k, _)| *k == 9).count(), 1);
        assert_eq!(numbers.iter().find(|(k, _)| *k == 9).unwrap().1.name, "a");
    }

    #[tokio::test]
    async fn failed_title_request_is_an_error_not_an_empty_list() {
        let server = MockHttpServer::start(vec![respond_json(503, r#"{"error":"busy"}"#)]).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        assert!(subject_episode_titles_at(&client, &server.base_url(), 7, 5)
            .await
            .is_err());

        let server = MockHttpServer::start(vec![respond_json(200, "not json")]).await;
        assert!(subject_episode_titles_at(&client, &server.base_url(), 7, 5)
            .await
            .is_err());
    }
}

#[cfg(test)]
mod match_tests {
    use super::*;

    #[test]
    fn mirror_site_discovery_prefers_bgm_and_keeps_legacy_only_as_fallback() {
        assert_eq!(CURRENT_MIRROR_SITE_HOST, "bgm.lat");
        assert_eq!(CURRENT_MIRROR_API_HOST, "api.bgm.lat");
        assert_eq!(CURRENT_MIRROR_IMAGE_HOST, "lain.bgm.lat");
        assert_eq!(
            mirror_site_discovery_urls(),
            [
                "https://bgm.lat/".to_string(),
                "https://bangumi.lat/".to_string()
            ]
        );
    }

    #[test]
    fn mirror_api_discovery_derives_site_siblings_and_deduplicates() {
        assert_eq!(
            mirror_api_discovery_urls("bgm.lat"),
            [
                "https://api.bgm.lat/v0/subjects/541285",
                "https://api.bangumi.lat/v0/subjects/541285",
            ]
        );
        assert_eq!(
            mirror_api_discovery_urls("www.example.com"),
            [
                "https://api.bgm.lat/v0/subjects/541285",
                "https://api.example.com/v0/subjects/541285",
                "https://api.bangumi.lat/v0/subjects/541285",
            ]
        );
        assert_eq!(derived_api_host("bgm.lat"), "api.bgm.lat");
        assert_eq!(derived_api_host("www.example.com"), "api.example.com");
    }

    #[test]
    fn discovered_mirror_urls_reject_non_public_or_credentialed_forms() {
        for value in [
            "http://api.bgm.lat/v0/subjects/541285",
            "https://user@api.bgm.lat/v0/subjects/541285",
            "https://api.bgm.lat:444/v0/subjects/541285",
            "https://127.0.0.1/v0/subjects/541285",
            "https://localhost/v0/subjects/541285",
            "https://api.local/v0/subjects/541285",
            "https://api.internal/v0/subjects/541285",
            "https://api.home.arpa/v0/subjects/541285",
        ] {
            let url = reqwest::Url::parse(value).unwrap();
            assert!(
                validate_discovered_mirror_url(&url).is_err(),
                "accepted {value}"
            );
        }
        for value in [
            "https://api.bgm.lat/v0/subjects/541285",
            "https://lain.bgm.lat/pic/cover/l/test.jpg",
        ] {
            let url = reqwest::Url::parse(value).unwrap();
            assert!(
                validate_discovered_mirror_url(&url).is_ok(),
                "rejected {value}"
            );
        }
    }

    #[test]
    fn mirror_discovery_state_promotes_only_exact_verified_hosts() {
        let _guard = route_test_guard();
        reset_routes();
        clear_mirror_verification();
        set_discovered_mirror_for_test(
            "https://mirror.example",
            "https://api.mirror.example",
            "https://lain.mirror.example",
            false,
        );
        MIRROR.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(!mirror_is_verified());
        assert!(!host_may_receive_account_bearer("api.mirror.example"));
        assert_eq!(api_base(), BASE_OFFICIAL);

        set_discovered_mirror_for_test(
            "https://mirror.example",
            "https://api.mirror.example",
            "https://lain.mirror.example",
            true,
        );
        MIRROR.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(mirror_is_verified());
        assert!(host_may_receive_account_bearer("api.mirror.example"));
        assert!(!host_may_receive_account_bearer(
            "api.mirror.example.evil.test"
        ));
        assert!(!host_may_receive_account_bearer("api.bangumi.lat"));
        assert_eq!(api_base(), "https://api.mirror.example");
        set_route_options(true, false);
        assert_eq!(
            oauth_page_base(),
            "https://mirror.example/oauth",
            "site origin must follow the verified discovery result"
        );

        set_route_options(false, true);
        assert_eq!(collection_base(), "https://api.mirror.example");

        clear_mirror_verification();
        assert!(!mirror_is_verified());
        assert!(!host_may_receive_account_bearer("api.mirror.example"));
        assert_eq!(api_base(), BASE_OFFICIAL);
        reset_routes();
    }

    #[test]
    fn mirror_discovery_requests_start_without_credentials() {
        let client = reqwest::Client::new();
        let request = mirror_discovery_request(&client, "https://api.bgm.lat/v0/subjects/541285")
            .build()
            .unwrap();
        assert!(!request
            .headers()
            .contains_key(reqwest::header::AUTHORIZATION));
        assert!(!request.headers().contains_key(reqwest::header::COOKIE));
        assert_eq!(
            request
                .headers()
                .get(reqwest::header::ACCEPT)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
    }

    #[test]
    fn mirror_discovery_api_body_validates_subject_and_recognizes_anubis() {
        let image = mirror_subject_image(
            br#"{"id":541285,"name":"probe","images":{"large":"https://lain.bgm.lat/c.jpg"}}"#,
        )
        .unwrap();
        assert_eq!(image.as_deref(), Some("https://lain.bgm.lat/c.jpg"));
        assert_eq!(
            mirror_subject_image(br#"{"id":1,"name":"wrong"}"#)
                .unwrap_err()
                .to_string(),
            MIRROR_FAILURE
        );
        assert_eq!(
            mirror_subject_image(
                br#"<html><script src="/.within.website/x/cmd/anubis/main.mjs"></script></html>"#
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn mirror_discovery_redirects_are_public_https_and_depth_bounded() {
        let next = reqwest::Url::parse("https://api.bgm.lat/v0/subjects/541285").unwrap();
        assert!(mirror_discovery_redirect_allowed(0, &next));
        assert!(mirror_discovery_redirect_allowed(2, &next));
        assert!(!mirror_discovery_redirect_allowed(3, &next));
        let private = reqwest::Url::parse("https://127.0.0.1/probe").unwrap();
        assert!(!mirror_discovery_redirect_allowed(0, &private));
    }

    #[test]
    fn mirror_site_origin_is_canonicalized_before_sibling_discovery() {
        assert_eq!(
            canonical_mirror_site_origin("https://www.example.com/landing").unwrap(),
            "https://example.com"
        );
        assert_eq!(
            canonical_mirror_site_origin("https://bgm.lat/").unwrap(),
            "https://bgm.lat"
        );
    }

    #[test]
    fn starting_discovery_clears_stale_runtime_hosts() {
        let _guard = route_test_guard();
        reset_routes();
        set_discovered_mirror_for_test(
            "https://old.example",
            "https://api.old.example",
            "https://lain.old.example",
            true,
        );
        assert!(is_mirror_runtime_host("api.old.example"));
        begin_mirror_discovery();
        assert!(!is_mirror_runtime_host("api.old.example"));
        assert!(!mirror_is_verified());
        assert_eq!(api_base(), BASE_OFFICIAL);
    }

    #[test]
    fn mirror_only_accepts_anubis_cookie_headers() {
        assert!(validate_challenge_cookie("").is_ok());
        assert!(validate_challenge_cookie(
            "techaro.lol-anubis-auth=proof; techaro.lol-anubis-cookie-verification=ok"
        )
        .is_ok());
        assert!(validate_challenge_cookie("session=account").is_err());
        assert!(
            validate_challenge_cookie("techaro.lol-anubis-auth=proof\r\nX-Injected: value")
                .is_err()
        );
        assert!(validate_challenge_cookie("techaro.lol-anubis-auth=").is_err());
        assert!(validate_challenge_cookie(
            "techaro.lol-anubis-auth-8702d140=proof; \
             techaro.lol-anubis-cookie-verification-0a1b2c3d=ok"
        )
        .is_ok());
        assert!(validate_challenge_cookie("techaro.lol-anubis-auth-zzzzzzzz=proof").is_err());
        assert!(validate_challenge_cookie("techaro.lol-anubis-auth-8702d1400=proof").is_err());
    }

    #[test]
    fn mirror_image_alias_must_stay_under_the_discovered_site() {
        let _guard = route_test_guard();
        reset_routes();
        set_discovered_mirror_for_test(
            "https://mirror.example",
            "https://api.mirror.example",
            "https://lain.mirror.example",
            false,
        );
        let url = mirror_image_url("https://lain.mirror.example/pic/cover/l/test.jpg").unwrap();
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("lain.mirror.example"));
        assert_eq!(url.path(), "/pic/cover/l/test.jpg");
        assert!(mirror_image_url("https://lain.mirror.example.evil.test/test.jpg").is_err());
        assert!(mirror_image_url("https://lain.mirror.example:444/test.jpg").is_err());
        assert!(mirror_image_url("https://lain.other.example/test.jpg").is_err());
        clear_mirror_verification();
    }

    #[test]
    fn mirror_and_unknown_requests_never_receive_bearer() {
        let c = reqwest::Client::new();
        let mirror = auth(c.get(format!("{BASE_MIRROR}/v0/subjects/1")))
            .build()
            .unwrap();
        assert!(!mirror
            .headers()
            .contains_key(reqwest::header::AUTHORIZATION));
        let unknown = auth(c.get("https://example.invalid/v0/me"))
            .build()
            .unwrap();
        assert!(!unknown
            .headers()
            .contains_key(reqwest::header::AUTHORIZATION));
        assert!(!unknown.headers().contains_key(reqwest::header::COOKIE));
    }

    #[test]
    fn mirror_probe_uses_the_configured_subject() {
        assert_eq!(MIRROR_PROBE_SUBJECT_ID, 541285);
        assert_eq!(
            format!("{BASE_MIRROR}/v0/subjects/{MIRROR_PROBE_SUBJECT_ID}"),
            "https://api.bgm.lat/v0/subjects/541285"
        );
    }

    #[test]
    fn desktop_proxy_prefers_https_and_requires_manual_mode() {
        let https = ("127.0.0.1".to_string(), 7890);
        let http = ("127.0.0.1".to_string(), 8080);
        assert_eq!(
            desktop_proxy_from_values("'manual'", Some(&https), Some(&http)),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(
            desktop_proxy_from_values("'none'", Some(&https), Some(&http)),
            None
        );
    }

    #[test]
    fn desktop_proxy_falls_back_to_http_and_formats_ipv6() {
        let empty_https = (String::new(), 0);
        let http = ("::1".to_string(), 7890);
        assert_eq!(
            desktop_proxy_from_values("manual", Some(&empty_https), Some(&http)),
            Some("http://[::1]:7890".to_string())
        );
    }

    fn subj(id: i64, name: &str, cn: &str) -> BangumiSubject {
        BangumiSubject {
            id,
            name: name.into(),
            name_cn: cn.into(),
            summary: String::new(),
            cover_url: None,
            air_date: None,
            eps: None,
            rating: None,
            rating_total: None,
            rating_rank: None,
            rating_counts: None,
            tags: Vec::new(),
            tag_counts: None,
        }
    }

    #[test]
    fn subject_keeps_per_entry_tag_counts() {
        let raw: RawSubject = serde_json::from_str(
            r#"{
                "id": 42,
                "tags": [
                    {"name": "校园", "count": 328, "total_count": 999},
                    {"name": "日常", "count": 215}
                ]
            }"#,
        )
        .unwrap();
        let subject = BangumiSubject::from(raw);

        assert_eq!(subject.tags, vec!["校园", "日常"]);
        let counts: serde_json::Value =
            serde_json::from_str(subject.tag_counts.as_deref().unwrap()).unwrap();
        assert_eq!(counts[0]["count"], 328);
        assert_eq!(counts[1]["count"], 215);
        assert!(counts[0].get("total_count").is_none());
    }

    #[test]
    fn variants_generated() {
        let v = keyword_variants("Hina Logi from Luck & Logic");
        assert!(v.iter().any(|s| s == "Hina Logi from Luck & Logic"));
        assert!(v.iter().any(|s| s.eq_ignore_ascii_case("Hina Logi")));
        assert!(v.iter().any(|s| s.eq_ignore_ascii_case("Luck Logic")));
    }

    /// The route flags are process-wide, so any test that flips them has to
    /// hold this lock; otherwise parallel tests observe each other's choices.
    /// A failed assertion poisons the lock, so recover the inner guard instead
    /// of turning one failure into three.
    static ROUTE_TEST_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn route_test_guard() -> std::sync::MutexGuard<'static, ()> {
        ROUTE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn reset_routes() {
        set_route_options(false, false);
        clear_mirror_verification();
    }

    #[test]
    fn oauth_authorize_url_keeps_encoded_custom_scheme_redirect() {
        let _guard = route_test_guard();
        reset_routes();
        let url = authorize_url("client id", "kurako://oauth/callback");
        assert_eq!(
            url,
            "https://bgm.tv/oauth/authorize?client_id=client%20id&response_type=code&redirect_uri=kurako%3A%2F%2Foauth%2Fcallback"
        );
    }

    #[test]
    fn oauth_page_route_switches_only_the_authorization_page() {
        let _guard = route_test_guard();
        reset_routes();
        set_discovered_mirror_for_test(
            "https://bgm.lat",
            "https://api.bgm.lat",
            "https://lain.bgm.lat",
            true,
        );
        MIRROR.store(true, std::sync::atomic::Ordering::Relaxed);
        let callback = "kurako://oauth/callback";

        // Both flags off: the page stays official even with the proxy enabled.
        assert!(authorize_url("id", callback).starts_with("https://bgm.tv/oauth/authorize"));

        set_route_options(true, false);
        assert!(authorize_url("id", callback).starts_with("https://bgm.lat/oauth/authorize"));
        // Login opt-in must not move collections.
        assert_eq!(collection_base(), BASE_OFFICIAL);

        set_route_options(false, true);
        assert!(authorize_url("id", callback).starts_with("https://bgm.tv/oauth/authorize"));
        assert_eq!(collection_base(), BASE_MIRROR);

        // A route flag alone never enables the proxy.
        MIRROR.store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(authorize_url("id", callback).starts_with("https://bgm.tv/oauth/authorize"));
        assert_eq!(collection_base(), BASE_OFFICIAL);
        reset_routes();
    }

    #[test]
    fn collection_auth_attaches_bearer_only_to_a_known_host() {
        let _guard = route_test_guard();
        reset_routes();
        set_discovered_mirror_for_test(
            "https://bgm.lat",
            "https://api.bgm.lat",
            "https://lain.bgm.lat",
            true,
        );
        set_token(Some("route-test-token".into()));
        let client = reqwest::Client::new();
        for host in ["https://api.bgm.lat", "https://api.bgm.tv"] {
            let request = collection_auth(client.get(format!("{host}/v0/me")))
                .build()
                .unwrap();
            assert_eq!(
                request
                    .headers()
                    .get(reqwest::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok()),
                Some("Bearer route-test-token"),
                "{host} should receive the bearer"
            );
        }
        let retired = collection_auth(client.get("https://api.bangumi.lat/v0/me"))
            .build()
            .unwrap();
        assert!(retired
            .headers()
            .get(reqwest::header::AUTHORIZATION)
            .is_none());
        // Credentials must not follow a route to an unrelated host.
        let request = collection_auth(client.get("https://example.com/"))
            .build()
            .unwrap();
        assert!(request
            .headers()
            .get(reqwest::header::AUTHORIZATION)
            .is_none());
        set_token(None);
    }

    const V0: f64 = 0.55; // full-title v0 hit-0 prior

    #[test]
    fn scores_correct_candidate_higher() {
        let raw = "Hina Logi from Luck & Logic";
        let title = normalize_for_match(raw);
        let correct = subj(
            175362,
            "ひなろじ 〜from Luck & Logic〜",
            "雏逻辑 〜from Luck & Logic〜",
        );
        let wrong = subj(2121, "ラブひな", "爱情房东俏房客");
        // correct found at rank 3 of the full-title query, wrong at rank 0
        let sc = score_candidate(&title, raw, &correct, 1.0, V0, 3);
        let sw = score_candidate(&title, raw, &wrong, 1.0, V0, 0);
        assert!(sc > sw, "correct {sc} should beat wrong {sw}");
        assert!(sc >= 0.38, "correct must clear accept floor, got {sc}");
    }

    #[test]
    fn u149_exact() {
        let raw = "THE IDOLM@STER CINDERELLA GIRLS U149";
        let title = normalize_for_match(raw);
        let correct = subj(
            376703,
            "アイドルマスター シンデレラガールズ U149",
            "偶像大师 灰姑娘 U149",
        );
        let s = score_candidate(&title, raw, &correct, 1.0, V0, 0);
        assert!(s > 0.4, "got {s}");
    }

    #[test]
    fn full_title_rank_prior_clears_floor_without_text_overlap() {
        // Romaji title, JP/CN candidate names: zero text overlap, but a #1 hit
        // on the full-title query must still be accepted.
        let raw = "Maebashi Witches";
        let title = normalize_for_match(raw);
        let correct = subj(511207, "前橋ウィッチーズ", "前桥魔女");
        let s = score_candidate(&title, raw, &correct, 1.0, V0, 0);
        assert!(s >= 0.38, "got {s}");
    }

    #[test]
    fn full_title_top_hit_beats_word_sharing_later_hit() {
        // "Cosmic Princess Kaguya": correct 超时空辉夜姬 is v0 hit 0 with zero
        // text overlap; "Cosmic Baton Girl コメットさん" at hit 1 shares the
        // word "Cosmic" — the top hit must still win.
        let raw = "Cosmic Princess Kaguya";
        let title = normalize_for_match(raw);
        let correct = subj(604826, "コズミック☆プリンセスかぐや!", "超时空辉夜姬！");
        let comet = subj(14646, "Cosmic Baton Girl コメットさん☆", "彗星公主");
        let sc = score_candidate(&title, raw, &correct, 1.0, V0, 0);
        let sw = score_candidate(&title, raw, &comet, 1.0, V0, 1);
        assert!(sc > sw, "correct {sc} should beat comet {sw}");

        // Same shape: STAR DRIVER at hit 1 vs 名侦探光之美少女 at hit 0.
        let raw2 = "Star-Detective Precure";
        let title2 = normalize_for_match(raw2);
        let correct2 = subj(611077, "キミとアイドルプリキュア♪", "名侦探光之美少女！");
        let driver = subj(7348, "STAR DRIVER 輝きのタクト", "驭星者 闪亮的拓人");
        let sc2 = score_candidate(&title2, raw2, &correct2, 1.0, V0, 0);
        let sw2 = score_candidate(&title2, raw2, &driver, 1.0, V0, 1);
        assert!(sc2 > sw2, "correct {sc2} should beat star driver {sw2}");
    }

    #[test]
    fn truncated_variant_fragment_is_gated() {
        // Junk discovered via a truncated keyword must NOT clear the floor:
        // "ANOTHER WORLD" found via the "Another World" fragment of Re:Zero.
        let raw = "ReZERO Starting Life in Another World";
        let title = normalize_for_match(raw);
        let junk = subj(1, "ANOTHER WORLD", "");
        let s = score_candidate(&title, raw, &junk, 0.38, V0, 0);
        assert!(s < 0.38, "junk must be gated, got {s}");

        // The Isekai Quartet movie also carries "Another World" in its name.
        let junk1b = subj(
            303126,
            "劇場版 異世界かるてっと ～あなざーわーるど～",
            "剧场版 异世界四重奏 ～Another World～",
        );
        let s1b = score_candidate(&title, raw, &junk1b, 0.38, V0, 0);
        assert!(s1b < 0.38, "quartet movie must be gated, got {s1b}");

        // "Tentacle Witches" via the "Witches" fragment of Maebashi Witches.
        let raw2 = "Maebashi Witches";
        let title2 = normalize_for_match(raw2);
        let junk2 = subj(2, "Tentacle Witches", "触手和巫女");
        let s2 = score_candidate(&title2, raw2, &junk2, 0.47, V0, 0);
        assert!(s2 < 0.38, "junk must be gated, got {s2}");

        // "GoBots: Battle of the Rock Lords" via "the Rock" from Bocchi.
        let raw3 = "Bocchi the Rock!";
        let title3 = normalize_for_match(raw3);
        let junk3 = subj(387970, "GoBots: Battle of the Rock Lords", "百变雄师剧场版");
        let s3 = score_candidate(&title3, raw3, &junk3, 0.55, V0, 0);
        assert!(s3 < 0.38, "junk must be gated, got {s3}");

        // "The Bird Store" via "Blue Bird" from Liz and the Blue Bird.
        let raw4 = "Liz and the Blue Bird";
        let title4 = normalize_for_match(raw4);
        let junk4 = subj(149118, "The Bird Store", "鸟店");
        let s4 = score_candidate(&title4, raw4, &junk4, 0.5, V0, 0);
        assert!(s4 < 0.38, "junk must be gated, got {s4}");
    }

    #[test]
    fn digit_token_bypasses_gate() {
        // The "U149" fragment query is legitimate because the shared
        // digit-bearing token is a near-unique identifier.
        let raw = "THE IDOLM@STER CINDERELLA GIRLS U149";
        let title = normalize_for_match(raw);
        let correct = subj(
            376703,
            "アイドルマスター シンデレラガールズ U149",
            "偶像大师 灰姑娘 U149",
        );
        let s = score_candidate(&title, raw, &correct, 0.13, V0, 0);
        assert!(s >= 0.38, "got {s}");
    }

    #[test]
    fn season_mismatch_rejected() {
        // S04 files must not land in the season-3 entry: the API ranks the
        // 3rd-season subject first for this query, but the season marker
        // disagrees, so it must fall below the accept floor.
        let raw = "ReZERO Starting Life in Another World Season 4";
        let title = normalize_for_match(raw);
        let s3 = subj(
            425998,
            "Re:ゼロから始める異世界生活 3rd season 襲擊編",
            "Re：从零开始的异世界生活 第三季 袭击篇",
        );
        let base = subj(
            140001,
            "Re:ゼロから始める異世界生活",
            "Re：从零开始的异世界生活",
        );
        let s4 = subj(
            547888,
            "Re:ゼロから始める異世界生活 4th season",
            "Re：从零开始的异世界生活 第四季 丧失篇",
        );
        let sc3 = score_candidate(&title, raw, &s3, 1.0, V0, 0);
        let scb = score_candidate(&title, raw, &base, 1.0, V0, 3);
        let sc4 = score_candidate(&title, raw, &s4, 1.0, V0, 4);
        assert!(sc3 < 0.38, "wrong season must be rejected, got {sc3}");
        assert!(
            scb < 0.38,
            "base entry must not absorb explicit S4, got {scb}"
        );
        assert!(
            sc4 > sc3 && sc4 > scb,
            "matching season must win: s4={sc4} s3={sc3} base={scb}"
        );
    }

    #[test]
    fn season_markers_parsed() {
        assert_eq!(season_marker("Foo Season 4"), Some(4));
        assert_eq!(season_marker("Foo 3rd season Bar"), Some(3));
        assert_eq!(
            season_marker("Re：从零开始的异世界生活 第三季 袭击篇"),
            Some(3)
        );
        assert_eq!(
            season_marker("Re：从零开始的异世界生活 第四季 丧失篇"),
            Some(4)
        );
        assert_eq!(season_marker("Mob Psycho 100"), None);
        assert_eq!(season_marker("THE IDOLM@STER CINDERELLA GIRLS U149"), None);
    }

    #[test]
    fn shared_stopword_junk_loses_to_top_hit() {
        // "This Way Up" shares only the stopword "This" with the title; the
        // zero-overlap #1 hit must still win, and the junk must sink below
        // the floor on its missing-token penalty.
        let raw = "This Monster Wants To Eat Me - Watashi wo Tabetai, Hitodenashi";
        let title = normalize_for_match(raw);
        let correct = subj(520842, "私を喰べたい、ひとでなし", "对我垂涎欲滴的非人少女");
        let junk = subj(160678, "This Way Up", "厄运葬礼");
        // legacy full-title list: correct at hit 0, junk at hit 2
        let sc = score_candidate(&title, raw, &correct, 1.0, 0.42, 0);
        let sj = score_candidate(&title, raw, &junk, 1.0, 0.42, 2);
        assert!(sc > sj, "correct {sc} must beat junk {sj}");
        assert!(sj < 0.38, "junk must sink below floor, got {sj}");
    }
}

#[cfg(test)]
mod oauth_tests {
    use super::*;

    fn raw(json: &str) -> RawOAuthToken {
        serde_json::from_str(json).unwrap()
    }

    fn token() -> OAuthToken {
        OAuthToken {
            access_token: "access".into(),
            refresh_token: "refresh".into(),
            expires_in: 604800,
            user_id: 0,
        }
    }

    #[test]
    fn protocol_errors_are_allowlisted() {
        for known in [
            "invalid_grant",
            "invalid_token",
            "invalid_client",
            "invalid_request",
            "access_denied",
            "unauthorized_client",
            "server_error",
            "temporarily_unavailable",
            "unsupported_grant_type",
        ] {
            assert_eq!(
                oauth_protocol_error(known).to_string(),
                format!("oauth error: {known}")
            );
        }
        // Provider-authored text and unknown codes must never be reflected.
        let injected = oauth_protocol_error("<b>invalid</b> secret-token").to_string();
        assert_eq!(injected, "oauth error: unknown_error");
        assert!(!injected.contains("secret-token"));
    }

    #[test]
    fn token_response_requires_real_credentials() {
        let ok = raw(
            r#"{"access_token":"a","refresh_token":"r","expires_in":604800,
                "token_type":"Bearer","user_id":7}"#,
        )
        .into_token()
        .unwrap();
        assert_eq!(ok.user_id, 7);
        assert_eq!(ok.expires_in, 604800);
        // Lowercase is accepted; Bangumi sends "Bearer".
        assert!(raw(
            r#"{"access_token":"a","refresh_token":"r","expires_in":600,"token_type":"bearer"}"#
        )
        .into_token()
        .is_ok());

        for json in [
            // blank access token
            r#"{"access_token":"  ","refresh_token":"r","expires_in":600,"token_type":"Bearer"}"#,
            // missing refresh token must not silently become ""
            r#"{"access_token":"a","expires_in":600,"token_type":"Bearer"}"#,
            // missing / zero / absurd lifetime
            r#"{"access_token":"a","refresh_token":"r","token_type":"Bearer"}"#,
            r#"{"access_token":"a","refresh_token":"r","expires_in":0,"token_type":"Bearer"}"#,
            r#"{"access_token":"a","refresh_token":"r","expires_in":999999999,"token_type":"Bearer"}"#,
            // wrong or missing token_type
            r#"{"access_token":"a","refresh_token":"r","expires_in":600,"token_type":"mac"}"#,
            r#"{"access_token":"a","refresh_token":"r","expires_in":600}"#,
        ] {
            assert!(raw(json).into_token().is_err(), "{json}");
        }
    }

    #[test]
    fn token_error_body_is_reported_by_code_only() {
        // OAuthToken deliberately has no Debug, so extract the error by match.
        let err = match raw(
            r#"{"error":"invalid_grant","error_description":"code has expired for user xyz"}"#,
        )
        .into_token()
        {
            Ok(_) => panic!("an error payload must not produce a token"),
            Err(error) => error.to_string(),
        };
        assert_eq!(err, "oauth error: invalid_grant");
        assert!(!err.contains("xyz"));
    }

    #[test]
    fn response_bodies_are_never_echoed_in_errors() {
        // A successful HTTP status with a non-JSON body (captive portal HTML).
        let err = parse_oauth_response(reqwest::StatusCode::OK, b"<html>portal</html>")
            .unwrap_err()
            .to_string();
        assert!(!err.contains("portal"), "{err}");
        assert!(err.contains("oauth response invalid JSON"));

        // An error payload on a 200 still reports only the allowlisted code.
        let err = parse_oauth_response(
            reqwest::StatusCode::OK,
            br#"{"error":"invalid_client","error_description":"client abc-secret"}"#,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "oauth error: invalid_client");

        // A non-success status without an error field reports the status only.
        let err = parse_oauth_response(reqwest::StatusCode::BAD_GATEWAY, b"{}")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "oauth request http 502");
    }

    #[test]
    fn token_status_must_match_client_token_and_expiry() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        let good = serde_json::json!({
            "access_token": "access",
            "client_id": "app-id",
            "expires": now + 3600,
            "user_id": 42,
        });
        let mut t = token();
        validate_token_status(&good, "app-id", &mut t).unwrap();
        assert_eq!(t.user_id, 42);
        assert!(t.expires_in <= 3600);

        // Wrong client.
        let mut t = token();
        assert!(validate_token_status(&good, "other-id", &mut t).is_err());

        // Token from a different exchange.
        let mut t = token();
        let other = serde_json::json!({
            "access_token": "different",
            "client_id": "app-id",
            "expires": now + 3600,
            "user_id": 42,
        });
        assert!(validate_token_status(&other, "app-id", &mut t).is_err());

        // Already expired / missing identity.
        for bad in [
            serde_json::json!({"access_token":"access","client_id":"app-id","expires":now-1,"user_id":42}),
            serde_json::json!({"access_token":"access","client_id":"app-id","expires":now+3600}),
            serde_json::json!({"access_token":"access","client_id":"app-id","expires":now+3600,"user_id":0}),
        ] {
            let mut t = token();
            assert!(
                validate_token_status(&bad, "app-id", &mut t).is_err(),
                "{bad}"
            );
        }

        // Numeric client id and string user id are tolerated.
        let loose = serde_json::json!({
            "access_token": "access",
            "client_id": 12345,
            "expires": (now + 3600).to_string(),
            "user_id": "42",
        });
        let mut t = token();
        validate_token_status(&loose, "12345", &mut t).unwrap();
        assert_eq!(t.user_id, 42);
    }

    #[test]
    fn collection_pages_fail_loudly_but_empty_account_is_ok() {
        // First page 404 = account has no collections.
        assert!(
            parse_collection_page(reqwest::StatusCode::NOT_FOUND, b"", 0)
                .unwrap()
                .is_none()
        );
        // A 404 after the first page is a real failure, not "no collections".
        assert!(parse_collection_page(reqwest::StatusCode::NOT_FOUND, b"", 50).is_err());

        for status in [
            reqwest::StatusCode::UNAUTHORIZED,
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            assert!(parse_collection_page(status, b"{}", 0).is_err(), "{status}");
        }

        // Malformed JSON must not be mistaken for an empty result.
        assert!(parse_collection_page(reqwest::StatusCode::OK, b"not json", 0).is_err());

        // A page that claims a different offset is not usable.
        let shifted = br#"{"data":[],"total":10,"limit":50,"offset":50}"#;
        assert!(parse_collection_page(reqwest::StatusCode::OK, shifted, 0).is_err());

        // An empty page before the reported total means the listing is broken.
        let short = br#"{"data":[],"total":10,"limit":50,"offset":0}"#;
        assert!(parse_collection_page(reqwest::StatusCode::OK, short, 0).is_err());

        // A well-formed final page is accepted.
        let page = br#"{"data":[{"subject_id":1,"type":2}],"total":1,"limit":50,"offset":0}"#;
        let parsed = parse_collection_page(reqwest::StatusCode::OK, page, 0)
            .unwrap()
            .unwrap();
        assert_eq!(parsed.data.len(), 1);
        assert_eq!(parsed.total, 1);
    }
}

// ---- Personal access token (manual backup login path) ----
//
// A personal access token is created by the user on Bangumi's official token
// page and pasted into the app. It is NOT an OAuth session: no refresh token,
// no client binding, no queryable expiry. Validation is therefore one read of
// `/v0/me` on the selected API host, and that is all the app can ever know.

/// The identity a personal access token was proven to carry. Deliberately
/// carries no token value.
#[derive(Clone, Deserialize)]
pub struct PersonalAccessTokenProfile {
    pub user_id: i64,
    pub username: String,
}

/// Validate a personal access token via `/v0/me`.
///
/// The token goes to exactly one host — the collection route choice
/// (`api.bgm.tv`, or the verified Mirrox API after the explicit collection opt-in)
/// — and is never retried against a second host. Errors are fixed strings:
/// neither the token nor any response body can reach them.
pub async fn validate_personal_access_token(token: &str) -> Result<PersonalAccessTokenProfile> {
    validate_personal_access_token_via(&collection_base(), HttpTimeouts::default(), token).await
}

/// The injectable variant used by transport tests: the endpoint base and
/// timeouts come from the caller. Production passes the collection base.
pub(crate) async fn validate_personal_access_token_via(
    base: &str,
    timeouts: HttpTimeouts,
    token: &str,
) -> Result<PersonalAccessTokenProfile> {
    let token = token.trim();
    if token.is_empty() {
        anyhow::bail!("personal token empty");
    }
    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(timeouts.connect)
        .timeout(timeouts.total);
    builder = crate::tls::configure(builder);
    let is_loopback = base.starts_with("http://127.0.0.1") || base.starts_with("http://localhost");
    if !is_loopback {
        if let Some(proxy) = detect_system_proxy() {
            builder = builder.proxy(reqwest::Proxy::all(proxy).context("personal token proxy")?);
        }
    }
    let mut resp = builder
        .build()
        .context("personal token client")?
        .get(format!("{base}/v0/me"))
        .header(reqwest::header::ACCEPT, "application/json")
        .bearer_auth(token)
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("personal token request failed"))?;
    let status = resp.status();
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("personal token request failed"))?
    {
        if body.len().saturating_add(chunk.len()) > 64 * 1024 {
            anyhow::bail!("personal token response too large");
        }
        body.extend_from_slice(&chunk);
    }
    if status.as_u16() == 401 || status.as_u16() == 403 {
        anyhow::bail!("personal token rejected (http {})", status.as_u16());
    }
    if !status.is_success() {
        anyhow::bail!("personal token endpoint http {}", status.as_u16());
    }
    #[derive(Deserialize)]
    struct Me {
        #[serde(default)]
        id: serde_json::Value,
        username: Option<String>,
    }
    let me: Me = serde_json::from_slice(&body)
        .map_err(|_| anyhow::anyhow!("personal token endpoint invalid response"))?;
    let user_id = match &me.id {
        serde_json::Value::Number(n) => n.as_i64().unwrap_or(0),
        serde_json::Value::String(s) => s.parse().unwrap_or(0),
        _ => 0,
    };
    let username = me
        .username
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_owned);
    match (user_id > 0, username) {
        (true, Some(username)) => Ok(PersonalAccessTokenProfile { user_id, username }),
        _ => anyhow::bail!("personal token profile invalid"),
    }
}

/// Timeouts for one authenticated endpoint round trip (personal-token
/// `/v0/me`), injectable so tests can reach the fail-closed paths quickly
/// instead of waiting 15/30 s.
#[derive(Clone, Copy)]
pub(crate) struct HttpTimeouts {
    pub(crate) connect: std::time::Duration,
    pub(crate) total: std::time::Duration,
}

impl Default for HttpTimeouts {
    fn default() -> Self {
        Self {
            connect: std::time::Duration::from_secs(15),
            total: std::time::Duration::from_secs(30),
        }
    }
}

/// Personal-access-token validation tests against a scripted loopback
/// endpoint. The token is synthetic; nothing reaches a real provider.
#[cfg(test)]
mod personal_token_tests {
    use super::match_tests::{reset_routes, route_test_guard};
    use super::*;
    use crate::test_http::{respond, respond_json, MockHttpServer, ScriptedStep};

    const PAT: &str = "synthetic-personal-token";

    fn fast_timeouts() -> HttpTimeouts {
        HttpTimeouts {
            connect: std::time::Duration::from_millis(400),
            total: std::time::Duration::from_millis(800),
        }
    }

    fn err_text(result: Result<PersonalAccessTokenProfile>) -> String {
        match result {
            Ok(_) => panic!("expected an error, got a profile"),
            Err(e) => e.to_string(),
        }
    }

    #[tokio::test]
    async fn me_returns_a_profile_and_sends_only_the_bearer() {
        let server = MockHttpServer::start(vec![respond_json(
            200,
            r#"{"id":42,"username":"synthetic-user"}"#,
        )])
        .await;
        let profile = validate_personal_access_token_via(&server.base_url(), fast_timeouts(), PAT)
            .await
            .unwrap();
        server.abort();

        assert_eq!(server.request_lines(), ["GET /v0/me"]);
        let request = &server.requests()[0];
        assert_eq!(
            request.header("authorization"),
            Some("Bearer synthetic-personal-token")
        );
        assert_eq!(request.header("accept"), Some("application/json"));
        assert_eq!(profile.user_id, 42);
        assert_eq!(profile.username, "synthetic-user");
    }

    #[tokio::test]
    async fn me_requires_a_real_identity() {
        for body in [
            r#"{"id":0,"username":"u"}"#,
            r#"{"id":-1,"username":"u"}"#,
            r#"{"id":42}"#,
            r#"{"username":"u"}"#,
            r#"{"id":42,"username":"   "}"#,
            r#"{}"#,
            r#"{"id":"not-a-number","username":"u"}"#,
        ] {
            let server = MockHttpServer::start(vec![respond_json(200, body)]).await;
            let err = err_text(
                validate_personal_access_token_via(&server.base_url(), fast_timeouts(), PAT).await,
            );
            server.abort();
            assert_eq!(err, "personal token profile invalid", "{body}");
        }
    }

    #[tokio::test]
    async fn me_rejected_credentials_report_a_fixed_error() {
        for status in [401u16, 403] {
            let server = MockHttpServer::start(vec![respond(
                status,
                "application/json",
                br#"{"error":"unauthorized","detail":"token abc-secret"}"#.to_vec(),
            )])
            .await;
            let err = err_text(
                validate_personal_access_token_via(&server.base_url(), fast_timeouts(), PAT).await,
            );
            server.abort();
            assert_eq!(err, format!("personal token rejected (http {status})"));
            assert!(!err.contains("abc-secret"), "{err}");
        }
    }

    #[tokio::test]
    async fn me_html_is_rejected_without_echoing_the_page() {
        let server = MockHttpServer::start(vec![respond(
            200,
            "text/html",
            b"<html>challenge page mentioning synthetic-personal-token</html>".to_vec(),
        )])
        .await;
        let err = err_text(
            validate_personal_access_token_via(&server.base_url(), fast_timeouts(), PAT).await,
        );
        server.abort();
        assert_eq!(err, "personal token endpoint invalid response");
        assert!(!err.contains(PAT), "{err}");
        assert!(!err.contains("<"), "{err}");
    }

    #[tokio::test]
    async fn me_redirect_is_not_followed() {
        let server = MockHttpServer::start(vec![ScriptedStep::Respond {
            status: 302,
            headers: vec![(
                "Location".to_string(),
                "https://example.invalid/v0/me".to_string(),
            )],
            body: Vec::new(),
        }])
        .await;
        let err = err_text(
            validate_personal_access_token_via(&server.base_url(), fast_timeouts(), PAT).await,
        );
        server.abort();
        assert!(err.contains("302"), "{err}");
        assert_eq!(server.requests().len(), 1, "must not follow the redirect");
    }

    #[tokio::test]
    async fn me_transport_failures_fail_closed() {
        for step in [ScriptedStep::Silence, ScriptedStep::Close] {
            let server = MockHttpServer::start(vec![step]).await;
            let err = err_text(
                validate_personal_access_token_via(&server.base_url(), fast_timeouts(), PAT).await,
            );
            server.abort();
            assert_eq!(err, "personal token request failed");
        }
    }

    #[tokio::test]
    async fn me_rejects_an_empty_token_without_a_request() {
        let server = MockHttpServer::start(vec![]).await;
        for bad in ["", "   "] {
            let err = err_text(
                validate_personal_access_token_via(&server.base_url(), fast_timeouts(), bad).await,
            );
            assert_eq!(err, "personal token empty", "{bad:?}");
        }
        server.abort();
        assert!(
            server.requests().is_empty(),
            "no request may leave for an empty token"
        );
    }

    #[test]
    fn pat_api_base_follows_only_the_collection_route_flag() {
        let _guard = route_test_guard();
        reset_routes();
        // Default: official API.
        assert_eq!(collection_base(), BASE_OFFICIAL);
        set_discovered_mirror_for_test(
            "https://bgm.lat",
            "https://api.bgm.lat",
            "https://lain.bgm.lat",
            true,
        );
        // The OAuth page flag never moves the account API host.
        MIRROR.store(true, std::sync::atomic::Ordering::Relaxed);
        set_route_options(true, false);
        assert_eq!(
            collection_base(),
            BASE_OFFICIAL,
            "the login page flag must not route the personal-token API"
        );
        // The collection opt-in does.
        set_route_options(true, true);
        assert_eq!(collection_base(), BASE_MIRROR);
        // ...only while the proxy is enabled.
        MIRROR.store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(collection_base(), BASE_OFFICIAL);
        reset_routes();
    }
}

/// Mirror-route transport tests: a scripted loopback plays the Anubis
/// challenge flow. Every value below is synthetic.
#[cfg(test)]
mod mirror_challenge_tests {
    use super::*;
    use crate::test_http::{respond, respond_json, MockHttpServer, ScriptedStep};

    const CLIENT_ID: &str = "synthetic-client-id";

    fn challenge_page(difficulty: u64, algorithm: &str) -> String {
        format!(
            r#"<html><body><script id="anubis_challenge" type="application/json">{{"rules":{{"algorithm":"{algorithm}","difficulty":{difficulty}}},"challenge":{{"id":"synthetic-challenge-id","randomData":"deadbeefcafe"}}}}</script><script src="/.within.website/x/cmd/anubis/static/js/main.mjs"></script></body></html>"#
        )
    }

    fn token_body() -> String {
        r#"{"access_token":"synthetic-access","refresh_token":"synthetic-refresh","expires_in":604800,"token_type":"Bearer","user_id":42}"#.into()
    }

    fn status_body() -> String {
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + 3600;
        format!(
            r#"{{"access_token":"synthetic-access","client_id":"{CLIENT_ID}","expires":{expires},"user_id":42}}"#
        )
    }

    fn pass_challenge_step() -> ScriptedStep {
        ScriptedStep::Respond {
            status: 302,
            headers: vec![(
                "Set-Cookie".into(),
                "techaro.lol-anubis-auth-test=solved; Path=/".into(),
            )],
            body: Vec::new(),
        }
    }

    fn mirror_base(server: &MockHttpServer) -> String {
        format!("{}/oauth", server.base_url())
    }

    #[tokio::test]
    async fn exchange_solves_the_challenge_then_posts_with_the_session() {
        let server = MockHttpServer::start(vec![
            // 1) first touch of the token endpoint answers with a challenge
            respond(200, "text/html", challenge_page(1, "fast").into_bytes()),
            // 2) pass-challenge sets the session cookie
            pass_challenge_step(),
            // 3) exchange POST (cookie attached by the client's store)
            respond_json(200, token_body()),
            // 4) token_status POST
            respond_json(200, status_body()),
        ])
        .await;
        let base = mirror_base(&server);
        let session = MirrorChallengeSession::establish(&base).await.unwrap();

        let params = [
            ("grant_type", "authorization_code"),
            ("client_id", CLIENT_ID),
            ("client_secret", "synthetic-secret"),
            ("code", "synthetic-code"),
            ("redirect_uri", OAUTH_REDIRECT_URI),
            ("state", "synthetic-state"),
        ];
        let mut token = session
            .post_form("access_token", &params)
            .await
            .and_then(post_token_from_value)
            .unwrap();
        let status = session
            .post_form(
                "token_status",
                &[("access_token", token.access_token.as_str())],
            )
            .await
            .unwrap();
        validate_token_status(&status, CLIENT_ID, &mut token).unwrap();
        server.abort();

        let requests = server.requests();
        let lines: Vec<String> = server
            .request_lines()
            .into_iter()
            .map(|line| line.split('?').next().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(
            lines,
            [
                "GET /oauth/access_token".to_owned(),
                "GET /.within.website/x/cmd/anubis/api/pass-challenge".to_owned(),
                "POST /oauth/access_token".to_owned(),
                "POST /oauth/token_status".to_owned(),
            ]
        );
        // The pass-challenge call carries the solved proof.
        let pass = &requests[1];
        let query = pass.path.split('?').nth(1).unwrap_or_default();
        assert!(query.contains("id=synthetic-challenge-id"), "{query}");
        assert!(query.contains("nonce="), "{query}");
        assert!(query.contains("response="), "{query}");
        // The OAuth POSTs ride the cleared session cookie.
        for request in &requests[2..] {
            let cookie = request.header("cookie").unwrap_or_default();
            assert!(
                cookie.contains("techaro.lol-anubis-auth-test=solved"),
                "{cookie}"
            );
        }
        assert_eq!(token.user_id, 42);
    }

    #[tokio::test]
    async fn a_session_that_starts_clear_skips_the_challenge() {
        let server = MockHttpServer::start(vec![
            respond_json(200, token_body()),
            respond_json(200, token_body()),
        ])
        .await;
        let base = mirror_base(&server);
        let session = MirrorChallengeSession::establish(&base).await.unwrap();
        let value = session
            .post_form("access_token", &[("grant_type", "refresh_token")])
            .await
            .and_then(post_token_from_value);
        server.abort();
        assert!(value.is_ok(), "{:?}", value.err());
        assert_eq!(
            server.request_lines(),
            ["GET /oauth/access_token", "POST /oauth/access_token"],
            "no challenge means no pass-challenge round trip"
        );
    }

    #[tokio::test]
    async fn malformed_or_unsupported_challenges_fail_closed() {
        for (page, expected) in [
            (
                challenge_page(9, "fast"),
                "mirror challenge difficulty out of range",
            ),
            (
                challenge_page(5, "wasm-sha256"),
                "mirror challenge algorithm unsupported",
            ),
            (
                r#"<html><script id="anubis_challenge" type="application/json">{oops}</script><script src="/.within.website/x/cmd/anubis/static/js/main.mjs"></script></html>"#
                    .to_owned(),
                "mirror challenge page malformed",
            ),
        ] {
            let server = MockHttpServer::start(vec![respond(
                200,
                "text/html",
                page.as_bytes().to_vec(),
            )])
            .await;
            let err = MirrorChallengeSession::establish(&mirror_base(&server))
                .await
                .unwrap_err()
                .to_string();
            server.abort();
            assert!(err.contains(expected), "{err}");
        }
    }

    #[tokio::test]
    async fn a_challenge_page_after_passing_is_reported_as_expired() {
        let server = MockHttpServer::start(vec![
            respond(200, "text/html", challenge_page(1, "fast").into_bytes()),
            pass_challenge_step(),
            // The POST is still answered by a challenge page.
            respond(200, "text/html", challenge_page(1, "fast").into_bytes()),
        ])
        .await;
        let base = mirror_base(&server);
        let session = MirrorChallengeSession::establish(&base).await.unwrap();
        let err = session
            .post_form("access_token", &[("grant_type", "refresh_token")])
            .await
            .unwrap_err()
            .to_string();
        server.abort();
        assert_eq!(err, "mirror challenge expired");
    }

    #[tokio::test]
    async fn the_pow_solver_finds_a_valid_nonce() {
        let (hash, nonce) = solve_anubis_pow("deadbeefcafe", 1).unwrap();
        assert!(hash.starts_with('0'), "{hash}");
        let check = sha256_hex(&format!("deadbeefcafe{nonce}"));
        assert_eq!(hash, check);
    }
}

/// Manual live check of the mirror challenge chain. Run explicitly:
/// `cargo test --manifest-path rust/Cargo.toml --lib -- --ignored`.
///
/// Solves the real Anubis challenge with production code and posts synthetic
/// OAuth parameters (never a real credential). The expected outcome is the
/// provider's rejection of the fake client — anything challenge-shaped means
/// the chain is broken.
#[cfg(test)]
mod mirror_live_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "hits the live mirror; run manually"]
    async fn live_discovery_finds_current_bgm_endpoints() {
        let discovery = discover_mirror().await.unwrap();
        assert_eq!(discovery.site_origin, "https://bgm.lat");
        assert_eq!(discovery.api_origin, "https://api.bgm.lat");
        assert_eq!(discovery.api_host, "api.bgm.lat");
        assert_eq!(discovery.image_host.as_deref(), Some("lain.bgm.lat"));
        assert!(!discovery.requires_verification);
    }

    #[tokio::test]
    #[ignore = "hits the live mirror; run manually"]
    async fn live_discovery_probes_api_and_image_without_credentials() {
        let discovery = discover_mirror().await.unwrap();
        configure_mirror_verification(String::new(), String::new(), USER_AGENT.to_string())
            .unwrap();
        let image_url = probe_mirror().await.unwrap();
        assert_eq!(
            reqwest::Url::parse(&image_url).unwrap().host_str(),
            discovery.image_host.as_deref()
        );
        probe_mirror_image(image_url).await.unwrap();
        assert!(mirror_is_verified());
        clear_mirror_verification();
    }

    #[tokio::test]
    #[ignore = "hits the live mirror; run manually"]
    async fn live_mirror_challenge_round_trip() {
        let session = MirrorChallengeSession::establish(OAUTH_PAGE_MIRROR)
            .await
            .expect("challenge must clear against the live mirror");
        let params = [
            ("grant_type", "authorization_code"),
            ("client_id", "probe"),
            ("client_secret", "probe"),
            ("code", "probe"),
            ("redirect_uri", OAUTH_REDIRECT_URI),
            ("state", "probe"),
        ];
        let err = session
            .post_form("access_token", &params)
            .await
            .and_then(post_token_from_value)
            .expect_err("the fake client must be rejected")
            .to_string();
        // mirrox wraps the upstream 400 in an HTML error page, so the parser
        // sees invalid JSON; a JSON protocol error would also be acceptable.
        assert!(
            err.contains("invalid JSON") || err.contains("oauth error"),
            "unexpected failure mode: {err}"
        );
    }
}
