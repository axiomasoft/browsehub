use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;
use zeroize::Zeroizing;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CookiePartitionKey {
    pub top_level_site: String,
    pub has_cross_site_ancestor: bool,
}

#[derive(Clone)]
pub struct PartitionedCookie {
    pub name: String,
    pub value: Zeroizing<String>,
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub expires_unix: Option<i64>,
    pub partition_key: Option<CookiePartitionKey>,
}

impl fmt::Debug for PartitionedCookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PartitionedCookie")
            .field("name", &self.name)
            .field("value", &"<redacted>")
            .field("domain", &self.domain)
            .field("path", &self.path)
            .field("secure", &self.secure)
            .field("http_only", &self.http_only)
            .field("expires_unix", &self.expires_unix)
            .field("partition_key", &self.partition_key)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CookieKey {
    domain_lower: String,
    path: String,
    name: String,
    partition_key: Option<CookiePartitionKey>,
}

#[derive(Debug, Clone, Default)]
pub struct ChipsCookieJar {
    cookies: HashMap<CookieKey, PartitionedCookie>,
}

impl ChipsCookieJar {
    pub fn new() -> Self {
        Self {
            cookies: HashMap::new(),
        }
    }

    /// Parses the cookie array returned by CDP `Storage.getCookies`.
    pub fn from_cdp_cookies(cookies_json: &[Value]) -> Self {
        let mut jar = Self::new();
        for item in cookies_json {
            let Some(cookie) = parse_cdp_cookie(item) else {
                continue;
            };
            jar.upsert(cookie);
        }
        jar
    }

    pub fn upsert(&mut self, mut cookie: PartitionedCookie) {
        let domain_lower = cookie.domain.trim().to_ascii_lowercase();
        let path = normalize_cookie_path(&cookie.path);
        let partition_key = cookie.partition_key.take().and_then(|pk| {
            let site = normalize_site_origin(&pk.top_level_site)?;
            Some(CookiePartitionKey {
                top_level_site: site,
                has_cross_site_ancestor: pk.has_cross_site_ancestor,
            })
        });

        cookie.domain = domain_lower.clone();
        cookie.path = path.clone();
        cookie.partition_key = partition_key.clone();

        let key = CookieKey {
            domain_lower,
            path,
            name: cookie.name.clone(),
            partition_key,
        };
        self.cookies.insert(key, cookie);
    }

    pub fn build_cookie_header(
        &self,
        host: &str,
        path: &str,
        is_https: bool,
        top_level_site: Option<&str>,
        now_unix: i64,
    ) -> Zeroizing<String> {
        let req_host = normalize_host(host);
        if req_host.is_empty() {
            return Zeroizing::new(String::new());
        }
        let req_path = normalize_request_path(path);
        let req_top_level_site = top_level_site.and_then(normalize_site_origin);

        let mut matched: Vec<&PartitionedCookie> = self
            .cookies
            .values()
            .filter(|c| {
                if c.secure && !is_https {
                    return false;
                }
                if let Some(exp) = c.expires_unix
                    && exp <= now_unix
                {
                    return false;
                }
                if !domain_matches(&req_host, &c.domain) {
                    return false;
                }
                if !path_matches(&req_path, &c.path) {
                    return false;
                }
                match &c.partition_key {
                    None => true,
                    Some(pk) => req_top_level_site
                        .as_deref()
                        .is_some_and(|site| site == pk.top_level_site),
                }
            })
            .collect();

        matched.sort_by(|a, b| {
            b.path
                .len()
                .cmp(&a.path.len())
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.domain.cmp(&b.domain))
                .then_with(|| a.partition_key.is_some().cmp(&b.partition_key.is_some()))
        });

        let mut header = Zeroizing::new(String::new());
        for (idx, cookie) in matched.iter().enumerate() {
            if idx > 0 {
                header.push_str("; ");
            }
            header.push_str(&cookie.name);
            header.push('=');
            header.push_str(cookie.value.as_str());
        }
        header
    }

    pub fn cookie_count(&self) -> usize {
        self.cookies.len()
    }

    pub fn partitioned_count(&self) -> usize {
        self.cookies
            .values()
            .filter(|c| c.partition_key.is_some())
            .count()
    }

    /// Extracts `scheme://host` (lowercase, without port, userinfo, path, query, or fragment)
    /// for matching against CHIPS `topLevelSite`.
    pub fn extract_site_origin(url: &str) -> Option<String> {
        let trimmed = url.trim();
        let scheme_end = trimmed.find("://")?;
        let scheme = &trimmed[..scheme_end];
        if !is_valid_scheme(scheme) {
            return None;
        }

        let after_scheme = &trimmed[scheme_end + 3..];
        let authority_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];
        if authority.is_empty() {
            return None;
        }

        let host_port = authority
            .rsplit_once('@')
            .map(|(_, hp)| hp)
            .unwrap_or(authority);
        if host_port.is_empty() {
            return None;
        }

        let host = if let Some(rest) = host_port.strip_prefix('[') {
            let close = rest.find(']')?;
            let ipv6 = &rest[..close];
            if ipv6.is_empty() {
                return None;
            }
            format!("[{}]", ipv6.to_ascii_lowercase())
        } else {
            let h = host_port.split(':').next().unwrap_or("");
            if h.is_empty() || h.contains(char::is_whitespace) {
                return None;
            }
            h.to_ascii_lowercase()
        };

        Some(format!("{}://{}", scheme.to_ascii_lowercase(), host))
    }
}

fn parse_cdp_cookie(item: &Value) -> Option<PartitionedCookie> {
    let obj = item.as_object()?;
    let name = obj.get("name").and_then(Value::as_str)?.trim();
    let domain = obj.get("domain").and_then(Value::as_str)?.trim();
    if name.is_empty() || domain.is_empty() {
        return None;
    }

    let value = obj
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let path = obj
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("/")
        .to_string();
    let secure = obj.get("secure").and_then(Value::as_bool).unwrap_or(false);
    let http_only = obj
        .get("httpOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let is_session = obj.get("session").and_then(Value::as_bool).unwrap_or(false);
    let expires_unix = if is_session {
        None
    } else {
        obj.get("expires").and_then(|v| {
            let raw = v.as_f64()?;
            if raw.is_finite() && raw > 0.0 {
                Some(raw.floor() as i64)
            } else {
                None
            }
        })
    };

    let partition_key = parse_partition_key(obj.get("partitionKey"));

    Some(PartitionedCookie {
        name: name.to_string(),
        value: Zeroizing::new(value),
        domain: domain.to_string(),
        path,
        secure,
        http_only,
        expires_unix,
        partition_key,
    })
}

fn parse_partition_key(val: Option<&Value>) -> Option<CookiePartitionKey> {
    let v = val?;
    match v {
        Value::Null => None,
        Value::String(s) => {
            let site = normalize_site_origin(s)?;
            Some(CookiePartitionKey {
                top_level_site: site,
                has_cross_site_ancestor: false,
            })
        }
        Value::Object(map) => {
            let raw_site = map.get("topLevelSite").and_then(Value::as_str)?;
            let site = normalize_site_origin(raw_site)?;
            let has_cross_site_ancestor = map
                .get("hasCrossSiteAncestor")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Some(CookiePartitionKey {
                top_level_site: site,
                has_cross_site_ancestor,
            })
        }
        _ => None,
    }
}

fn normalize_site_origin(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(origin) = ChipsCookieJar::extract_site_origin(trimmed) {
        return Some(origin);
    }
    let lowered = trimmed.trim_end_matches('/').to_ascii_lowercase();
    if lowered.is_empty() {
        None
    } else {
        Some(lowered)
    }
}

fn is_valid_scheme(scheme: &str) -> bool {
    let mut bytes = scheme.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn normalize_host(host: &str) -> String {
    let trimmed = host.trim();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some(close) = rest.find(']')
    {
        return rest[..close].to_ascii_lowercase();
    }
    trimmed
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn normalize_cookie_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || !trimmed.starts_with('/') {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn normalize_request_path(path: &str) -> String {
    let without_qf = path.split(['?', '#']).next().unwrap_or("");
    if without_qf.is_empty() || !without_qf.starts_with('/') {
        "/".to_string()
    } else {
        without_qf.to_string()
    }
}

fn domain_matches(request_host: &str, cookie_domain: &str) -> bool {
    let domain = cookie_domain
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if domain.is_empty() {
        return false;
    }

    if request_host == domain {
        return true;
    }

    if request_host.parse::<IpAddr>().is_ok() {
        return false;
    }

    if request_host.len() > domain.len() && request_host.ends_with(&domain) {
        let boundary_idx = request_host.len() - domain.len() - 1;
        return request_host.as_bytes()[boundary_idx] == b'.';
    }

    false
}

fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    if request_path == cookie_path {
        return true;
    }
    if let Some(rest) = request_path.strip_prefix(cookie_path) {
        return cookie_path.ends_with('/') || rest.starts_with('/');
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn jar_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ChipsCookieJar>();
        assert_send_sync::<PartitionedCookie>();
    }

    #[test]
    fn parses_cdp_cookies_with_object_string_and_unpartitioned_keys() {
        let raw = vec![
            json!({
                "name": "sid",
                "value": "plain-123",
                "domain": ".portal.example.test",
                "path": "/",
                "secure": true,
                "httpOnly": true,
                "expires": 2_000_000_000.0
            }),
            json!({
                "name": "chips_obj",
                "value": "part-a",
                "domain": "portal.example.test",
                "path": "/docs",
                "secure": true,
                "httpOnly": false,
                "expires": -1,
                "partitionKey": {
                    "topLevelSite": "https://portal.example.test",
                    "hasCrossSiteAncestor": false
                }
            }),
            json!({
                "name": "chips_str",
                "value": "part-b",
                "domain": ".partner.example.test",
                "path": "/",
                "secure": true,
                "httpOnly": false,
                "expires": 0,
                "partitionKey": "https://portal.example.test"
            }),
        ];

        let jar = ChipsCookieJar::from_cdp_cookies(&raw);
        assert_eq!(jar.cookie_count(), 3);
        assert_eq!(jar.partitioned_count(), 2);

        let header = jar.build_cookie_header(
            "portal.example.test",
            "/docs/search/results.html",
            true,
            Some("https://portal.example.test"),
            1_700_000_000,
        );
        assert_eq!(header.as_str(), "chips_obj=part-a; sid=plain-123");
    }

    #[test]
    fn isolates_partitioned_cookies_across_top_level_sites() {
        let raw = vec![
            json!({
                "name": "shared",
                "value": "always",
                "domain": ".cdn.example.test",
                "path": "/",
                "secure": true,
                "httpOnly": false,
                "expires": -1
            }),
            json!({
                "name": "token",
                "value": "for-site-a",
                "domain": ".cdn.example.test",
                "path": "/",
                "secure": true,
                "httpOnly": true,
                "expires": -1,
                "partitionKey": {
                    "topLevelSite": "https://site-a.example.test",
                    "hasCrossSiteAncestor": true
                }
            }),
            json!({
                "name": "token",
                "value": "for-site-b",
                "domain": ".cdn.example.test",
                "path": "/",
                "secure": true,
                "httpOnly": true,
                "expires": -1,
                "partitionKey": {
                    "topLevelSite": "https://site-b.example.test",
                    "hasCrossSiteAncestor": true
                }
            }),
        ];

        let jar = ChipsCookieJar::from_cdp_cookies(&raw);
        assert_eq!(jar.cookie_count(), 3);
        assert_eq!(jar.partitioned_count(), 2);

        let h_a = jar.build_cookie_header(
            "assets.cdn.example.test",
            "/",
            true,
            Some("https://site-a.example.test"),
            1_700_000_000,
        );
        assert_eq!(h_a.as_str(), "shared=always; token=for-site-a");

        let h_b = jar.build_cookie_header(
            "assets.cdn.example.test",
            "/",
            true,
            Some("https://site-b.example.test"),
            1_700_000_000,
        );
        assert_eq!(h_b.as_str(), "shared=always; token=for-site-b");

        let h_other = jar.build_cookie_header(
            "assets.cdn.example.test",
            "/",
            true,
            Some("https://site-c.example.test"),
            1_700_000_000,
        );
        assert_eq!(h_other.as_str(), "shared=always");

        let h_none =
            jar.build_cookie_header("assets.cdn.example.test", "/", true, None, 1_700_000_000);
        assert_eq!(h_none.as_str(), "shared=always");
    }

    #[test]
    fn filters_expired_secure_domain_and_path_rules() {
        let mut jar = ChipsCookieJar::new();
        jar.upsert(PartitionedCookie {
            name: "expired".to_string(),
            value: Zeroizing::new("old".to_string()),
            domain: ".portal.example.test".to_string(),
            path: "/".to_string(),
            secure: false,
            http_only: false,
            expires_unix: Some(1000),
            partition_key: None,
        });
        jar.upsert(PartitionedCookie {
            name: "https_only".to_string(),
            value: Zeroizing::new("secret".to_string()),
            domain: ".portal.example.test".to_string(),
            path: "/".to_string(),
            secure: true,
            http_only: true,
            expires_unix: Some(5000),
            partition_key: None,
        });
        jar.upsert(PartitionedCookie {
            name: "docs_only".to_string(),
            value: Zeroizing::new("scoped".to_string()),
            domain: "portal.example.test".to_string(),
            path: "/docs".to_string(),
            secure: false,
            http_only: false,
            expires_unix: None,
            partition_key: None,
        });

        let http_hdr =
            jar.build_cookie_header("sub.portal.example.test", "/docs/list", false, None, 2000);
        assert_eq!(http_hdr.as_str(), "docs_only=scoped");

        let https_hdr =
            jar.build_cookie_header("sub.portal.example.test", "/docs", true, None, 2000);
        assert_eq!(https_hdr.as_str(), "docs_only=scoped; https_only=secret");

        let wrong_path = jar.build_cookie_header("portal.example.test", "/docs2", true, None, 2000);
        assert_eq!(wrong_path.as_str(), "https_only=secret");

        let wrong_domain =
            jar.build_cookie_header("evilportal.example.test", "/docs", true, None, 2000);
        assert_eq!(wrong_domain.as_str(), "");

        jar.upsert(PartitionedCookie {
            name: "docs_only".to_string(),
            value: Zeroizing::new("updated".to_string()),
            domain: "PORTAL.EXAMPLE.TEST".to_string(),
            path: "/docs".to_string(),
            secure: false,
            http_only: false,
            expires_unix: None,
            partition_key: None,
        });
        assert_eq!(jar.cookie_count(), 3);
        let updated_hdr =
            jar.build_cookie_header("portal.example.test", "/docs/card", false, None, 2000);
        assert_eq!(updated_hdr.as_str(), "docs_only=updated");
    }

    #[test]
    fn extracts_site_origin_without_port_or_path() {
        assert_eq!(
            ChipsCookieJar::extract_site_origin(
                "https://PORTAL.example.test:443/docs/main?a=1#top"
            ),
            Some("https://portal.example.test".to_string())
        );
        assert_eq!(
            ChipsCookieJar::extract_site_origin("http://user:pass@localhost:8080/test"),
            Some("http://localhost".to_string())
        );
        assert_eq!(
            ChipsCookieJar::extract_site_origin("http://[::1]:8080/path"),
            Some("http://[::1]".to_string())
        );
        assert_eq!(ChipsCookieJar::extract_site_origin("not-a-url"), None);
        assert_eq!(ChipsCookieJar::extract_site_origin("https://"), None);
    }

    #[test]
    fn debug_redacts_cookie_value() {
        let c = PartitionedCookie {
            name: "auth".to_string(),
            value: Zeroizing::new("super-secret-token".to_string()),
            domain: "portal.example.test".to_string(),
            path: "/".to_string(),
            secure: true,
            http_only: true,
            expires_unix: None,
            partition_key: None,
        };
        let rendered = format!("{:?}", c);
        assert!(!rendered.contains("super-secret-token"));
        assert!(rendered.contains("<redacted>"));
    }
}
