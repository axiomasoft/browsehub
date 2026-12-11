use crate::protocol::{ChallengeMarker, ChallengeProfile};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_PREFIX_BYTES: usize = 8192;
pub const MIN_PREFIX_BYTES: usize = 512;
pub const MAX_PREFIX_BYTES: usize = 65536;
pub const MAX_MARKERS_PER_LIST: usize = 32;
pub const MAX_MARKER_VALUE_LEN: usize = 256;
pub const MAX_TITLE_LEN: usize = 256;
pub const REGEX_SIZE_LIMIT: usize = 256 * 1024;
pub const REGEX_DFA_SIZE_LIMIT: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Ok,
    EmptyBody,
    ChallengeRequired,
    UpstreamErrorPage,
    UnexpectedHtml,
}

impl Verdict {
    pub const fn error_code(self) -> Option<&'static str> {
        match self {
            Self::Ok => None,
            Self::EmptyBody => Some("upstream_empty_body"),
            Self::ChallengeRequired => Some("challenge_blocked"),
            Self::UpstreamErrorPage => Some("upstream_error_page"),
            Self::UnexpectedHtml => Some("challenge_or_html_payload"),
        }
    }
}

#[derive(Debug, Error)]
pub enum ChallengeError {
    #[error("invalid title_regex pattern '{pattern}': {source}")]
    InvalidTitleRegex {
        pattern: String,
        #[source]
        source: regex::Error,
    },
}

pub struct ChallengeInput<'a> {
    pub prefix: &'a [u8],
    pub status: Option<u16>,
    pub headers: &'a [(String, String)],
    pub content_type: Option<&'a str>,
    pub allow_html: bool,
    pub cookies: Option<&'a str>,
}

#[derive(Debug, Clone)]
enum CompiledMarker {
    SubstringCi(String),
    TitleRegex(Regex),
    CookieRequired(String),
    HeaderCi { name: String, value_lower: String },
    StatusIn(Vec<u16>),
}

#[derive(Debug, Clone)]
pub struct ChallengeDetector {
    body_prefix_bytes: usize,
    challenge_markers: Vec<CompiledMarker>,
    error_page_markers: Vec<CompiledMarker>,
    allow_html_marker_lower: Option<String>,
    disallow_html_when_binary: bool,
}

impl Default for ChallengeDetector {
    fn default() -> Self {
        Self::default_neutral()
    }
}

impl ChallengeDetector {
    pub fn default_neutral() -> Self {
        Self::from_profile(&ChallengeProfile::default())
            .expect("default neutral ChallengeProfile must compile")
    }

    pub fn from_profile(profile: &ChallengeProfile) -> Result<Self, ChallengeError> {
        let body_prefix_bytes = profile
            .body_prefix_bytes
            .clamp(MIN_PREFIX_BYTES, MAX_PREFIX_BYTES);

        let challenge_markers = compile_markers(&profile.challenge_markers)?;
        let error_page_markers = compile_markers(&profile.error_page_markers)?;
        let allow_html_marker_lower = profile
            .allow_html_marker
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase());

        Ok(Self {
            body_prefix_bytes,
            challenge_markers,
            error_page_markers,
            allow_html_marker_lower,
            disallow_html_when_binary: profile.disallow_html_when_binary,
        })
    }

    pub const fn body_prefix_bytes(&self) -> usize {
        self.body_prefix_bytes
    }

    pub fn classify(&self, input: &ChallengeInput<'_>) -> Verdict {
        if input.prefix.is_empty() {
            return Verdict::EmptyBody;
        }

        let slice = &input.prefix[..input.prefix.len().min(self.body_prefix_bytes)];
        let text = String::from_utf8_lossy(slice);
        let lower = text.to_lowercase();
        let title = extract_title_truncated(&text, &lower);

        if self
            .challenge_markers
            .iter()
            .any(|m| marker_matches(m, &lower, title.as_deref(), input))
        {
            return Verdict::ChallengeRequired;
        }

        let allow_html_marker_matched = self
            .allow_html_marker_lower
            .as_deref()
            .is_some_and(|m| lower.contains(m));

        if !allow_html_marker_matched
            && self
                .error_page_markers
                .iter()
                .any(|m| marker_matches(m, &lower, title.as_deref(), input))
        {
            return Verdict::UpstreamErrorPage;
        }

        if !input.allow_html
            && self.disallow_html_when_binary
            && is_html_payload(slice, input.content_type)
        {
            return Verdict::UnexpectedHtml;
        }

        Verdict::Ok
    }
}

fn compile_markers(raw: &[ChallengeMarker]) -> Result<Vec<CompiledMarker>, ChallengeError> {
    let mut compiled = Vec::with_capacity(raw.len().min(MAX_MARKERS_PER_LIST));
    for marker in raw.iter().take(MAX_MARKERS_PER_LIST) {
        match marker.marker_type.as_str() {
            "substring_ci" => {
                if let Some(val) = marker
                    .value
                    .as_deref()
                    .filter(|s| !s.is_empty() && s.chars().count() <= MAX_MARKER_VALUE_LEN)
                {
                    compiled.push(CompiledMarker::SubstringCi(val.to_lowercase()));
                }
            }
            "title_regex" => {
                if let Some(pattern) = marker
                    .value
                    .as_deref()
                    .filter(|s| !s.is_empty() && s.chars().count() <= MAX_MARKER_VALUE_LEN)
                {
                    let regex = RegexBuilder::new(pattern)
                        .case_insensitive(true)
                        .size_limit(REGEX_SIZE_LIMIT)
                        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
                        .build()
                        .map_err(|source| ChallengeError::InvalidTitleRegex {
                            pattern: pattern.to_string(),
                            source,
                        })?;
                    compiled.push(CompiledMarker::TitleRegex(regex));
                }
            }
            "cookie_required" => {
                if let Some(prefix) = marker
                    .value
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.chars().count() <= MAX_MARKER_VALUE_LEN)
                {
                    compiled.push(CompiledMarker::CookieRequired(prefix.to_ascii_lowercase()));
                }
            }
            "header_ci" => {
                if let (Some(name), Some(val)) = (
                    marker
                        .name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty()),
                    marker
                        .value
                        .as_deref()
                        .filter(|s| s.chars().count() <= MAX_MARKER_VALUE_LEN),
                ) {
                    compiled.push(CompiledMarker::HeaderCi {
                        name: name.to_string(),
                        value_lower: val.to_lowercase(),
                    });
                }
            }
            "status_in" => {
                if let Some(values) = &marker.values
                    && !values.is_empty()
                {
                    compiled.push(CompiledMarker::StatusIn(values.clone()));
                }
            }
            unknown => {
                tracing::warn!(
                    marker_type = unknown,
                    "ignoring unknown ChallengeMarker type"
                );
            }
        }
    }
    Ok(compiled)
}

fn marker_matches(
    marker: &CompiledMarker,
    lower_body: &str,
    title: Option<&str>,
    input: &ChallengeInput<'_>,
) -> bool {
    match marker {
        CompiledMarker::SubstringCi(needle) => lower_body.contains(needle),
        CompiledMarker::TitleRegex(re) => title.is_some_and(|t| re.is_match(t)),
        CompiledMarker::CookieRequired(prefix_lower) => {
            let Some(cookie_header) = input.cookies else {
                return false;
            };
            let has_cookie = cookie_header.split(';').any(|part| {
                let Some((name, val)) = part.trim().split_once('=') else {
                    return false;
                };
                name.trim().to_ascii_lowercase().starts_with(prefix_lower) && !val.trim().is_empty()
            });
            !has_cookie
        }
        CompiledMarker::HeaderCi { name, value_lower } => input
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case(name) && v.to_lowercase().contains(value_lower)),
        CompiledMarker::StatusIn(codes) => input.status.is_some_and(|s| codes.contains(&s)),
    }
}

fn extract_title_truncated(original: &str, lower: &str) -> Option<String> {
    let start_tag = lower.find("<title")?;
    let after_tag = &lower[start_tag..];
    let gt_rel = after_tag.find('>')?;
    let content_start_lower = start_tag + gt_rel + 1;
    let close_rel = lower[content_start_lower..].find("</title>")?;
    let content_end_lower = content_start_lower + close_rel;

    // `to_lowercase()` can alter byte offsets for non-ASCII characters; extract via original slice
    // when lengths match, or fall back cleanly to lowercased slice.
    let raw_title = if original.len() == lower.len() {
        &original[content_start_lower..content_end_lower]
    } else {
        &lower[content_start_lower..content_end_lower]
    };

    let trimmed = raw_title.trim();
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(MAX_TITLE_LEN).collect();
    Some(truncated)
}

pub fn is_html_payload(prefix: &[u8], content_type: Option<&str>) -> bool {
    if let Some(ct) = content_type {
        let lower_ct = ct.trim().to_ascii_lowercase();
        if lower_ct.starts_with("text/html") || lower_ct.starts_with("application/xhtml+xml") {
            return true;
        }
    }

    let without_bom = prefix.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(prefix);
    let trimmed = trim_ascii_leading_whitespace(without_bom);
    has_html_leading_tag(trimmed)
}

fn trim_ascii_leading_whitespace(bytes: &[u8]) -> &[u8] {
    let idx = bytes
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0C))
        .unwrap_or(bytes.len());
    &bytes[idx..]
}

fn has_html_leading_tag(trimmed: &[u8]) -> bool {
    let head_len = trimmed.len().min(32);
    let head_lower: String = trimmed[..head_len]
        .iter()
        .map(|b| b.to_ascii_lowercase() as char)
        .collect();

    if let Some(rest) = head_lower.strip_prefix("<!doctype") {
        let rest_trimmed = rest.trim_start_matches([' ', '\t', '\r', '\n']);
        if let Some(after_html) = rest_trimmed.strip_prefix("html")
            && after_html
                .bytes()
                .next()
                .is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_')
        {
            return true;
        }
    }

    if let Some(rest) = head_lower.strip_prefix("<html")
        && rest
            .bytes()
            .next()
            .is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_')
    {
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use std::collections::HashMap;
    use std::path::Path;

    #[derive(Deserialize)]
    struct VectorCase {
        name: String,
        profile: ChallengeProfile,
        status: Option<u16>,
        #[serde(default)]
        headers: HashMap<String, String>,
        content_type: Option<String>,
        prefix_b64: String,
        allow_html: bool,
        #[serde(default)]
        cookies: Option<String>,
        expected_verdict: Verdict,
    }

    #[test]
    fn conformance_vectors_match_expected_verdicts() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/challenge-vectors.json");
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let cases: Vec<VectorCase> = serde_json::from_str(&raw).unwrap();
        assert!(!cases.is_empty());

        for case in cases {
            let detector = ChallengeDetector::from_profile(&case.profile)
                .unwrap_or_else(|e| panic!("case '{}' profile compile failed: {e}", case.name));
            let prefix = STANDARD.decode(&case.prefix_b64).unwrap();
            let headers: Vec<(String, String)> = case.headers.into_iter().collect();
            let verdict = detector.classify(&ChallengeInput {
                prefix: &prefix,
                status: case.status,
                headers: &headers,
                content_type: case.content_type.as_deref(),
                allow_html: case.allow_html,
                cookies: case.cookies.as_deref(),
            });
            assert_eq!(
                verdict, case.expected_verdict,
                "conformance mismatch for case '{}'",
                case.name
            );
        }
    }

    #[test]
    fn enforces_regex_size_limit_and_unknown_marker_forward_compat() {
        let mut profile = ChallengeProfile::default();
        profile.challenge_markers.push(ChallengeMarker {
            marker_type: "future_unknown_marker".to_string(),
            value: Some("anything".to_string()),
            name: None,
            values: None,
        });
        let detector = ChallengeDetector::from_profile(&profile).unwrap();
        let verdict = detector.classify(&ChallengeInput {
            prefix: b"%PDF-1.7\nhello",
            status: Some(200),
            headers: &[],
            content_type: Some("application/pdf"),
            allow_html: false,
            cookies: None,
        });
        assert_eq!(verdict, Verdict::Ok);

        // Oversized regex hitting NFA/DFA limit must return ChallengeError rather than panicking.
        let mut evil = ChallengeProfile::default();
        evil.challenge_markers.push(ChallengeMarker {
            marker_type: "title_regex".to_string(),
            value: Some(r"\w{500}\w{500}".to_string()),
            name: None,
            values: None,
        });
        let err = ChallengeDetector::from_profile(&evil);
        assert!(err.is_err());
    }
}
