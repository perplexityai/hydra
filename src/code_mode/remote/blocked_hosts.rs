//! Optional host filtering for retrieval. This is not a system firewall.
use anyhow::{Context, Result, bail, ensure};
use reqwest::Url;
use serde::Serialize;
use std::{collections::HashSet, env::VarError, sync::atomic::AtomicU64};

pub const ENV_VAR: &str = "HYDRA_BLOCKED_HOSTS";

#[derive(Default, Serialize)]
pub(super) struct BlockedEvents {
    pub(super) search_web: AtomicU64,
    pub(super) search_hits_filtered: AtomicU64,
    pub(super) fetch_url: AtomicU64,
    pub(super) fetch_url_snippets: AtomicU64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockedHosts {
    hosts: Vec<String>,
}

impl BlockedHosts {
    pub fn from_env() -> Result<Self> {
        match std::env::var(ENV_VAR) {
            Err(VarError::NotPresent) => Ok(Self::default()),
            Err(VarError::NotUnicode(_)) => bail!("{ENV_VAR} must be valid UTF-8"),
            Ok(raw) => Self::parse_json(&raw),
        }
    }

    pub fn parse_json(raw: &str) -> Result<Self> {
        let entries: Vec<String> = serde_json::from_str(raw)
            .with_context(|| format!("{ENV_VAR} must be a JSON array of hostnames"))?;
        Self::from_hosts(entries)
    }

    pub fn from_hosts<I, S>(entries: I) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut hosts = Vec::new();
        let mut seen = HashSet::new();
        for entry in entries {
            let canonical = canonical_host(entry.as_ref())?;
            if seen.insert(canonical.clone()) {
                hosts.push(canonical);
            }
        }
        Ok(Self { hosts })
    }

    pub fn is_empty(&self) -> bool {
        self.hosts.is_empty()
    }

    pub fn hosts(&self) -> &[String] {
        &self.hosts
    }

    pub fn matches_host(&self, host: &str) -> bool {
        if self.hosts.is_empty() {
            return false;
        }
        let Some(normalized) = normalize_host_candidate(host) else {
            return false;
        };
        self.hosts
            .iter()
            .any(|blocked| host_matches_rule(&normalized, blocked))
    }

    pub fn matched_url_host(&self, raw: &str) -> Option<String> {
        if self.hosts.is_empty() {
            return None;
        }
        let host = extract_url_host(raw)?;
        self.matches_host(&host).then_some(host)
    }

    pub fn is_domain_filter_blocked(&self, raw: &str) -> bool {
        self.blocked_domain_filter_host(raw).is_some()
    }

    pub fn blocked_domain_filter_host(&self, raw: &str) -> Option<String> {
        if self.hosts.is_empty() {
            return None;
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') {
            return None;
        }
        let candidate = trimmed
            .strip_prefix('+')
            .unwrap_or(trimmed)
            .trim_start_matches("*.")
            .trim_start_matches('.');
        let host = extract_url_host(candidate)?;
        self.matches_host(&host).then_some(host)
    }

    pub fn is_exclusion_for(raw: &str, blocked_host: &str) -> bool {
        let Some(rest) = raw.trim().strip_prefix('-') else {
            return false;
        };
        let candidate = rest.trim_start_matches("*.").trim_start_matches('.');
        extract_url_host(candidate).is_some_and(|host| host == blocked_host)
    }

    /// Inspect positive `site:<host>` operators in a search query.
    /// Returns `(blocked_hosts, has_allowed_alternative)` where `has_allowed_alternative`
    /// is true when the query also contains an allowed positive `site:` operator or an
    /// explicit `OR` clause so the search may still return accessible results.
    pub fn blocked_site_operators(&self, query: &str) -> (Vec<String>, bool) {
        if self.hosts.is_empty() {
            return (Vec::new(), false);
        }
        let mut blocked = Vec::new();
        let mut seen = HashSet::new();
        let mut has_allowed_site = false;
        let mut has_or = false;
        for raw_token in query.split_whitespace() {
            let unpunct = raw_token.trim_matches(|c: char| matches!(c, '(' | ')' | '"' | '\''));
            if unpunct == "OR" {
                has_or = true;
                continue;
            }
            if unpunct.starts_with('-') {
                continue;
            }
            let token = unpunct.strip_prefix('+').unwrap_or(unpunct);
            let Some(target) = strip_ascii_prefix_ignore_case(token, "site:") else {
                continue;
            };
            let target = target.trim_matches(|c: char| {
                matches!(c, '"' | '\'' | '(' | ')' | ',' | ';' | '[' | ']')
            });
            let Some(host) = extract_url_host(target) else {
                continue;
            };
            if self.matches_host(&host) {
                if seen.insert(host.clone()) {
                    blocked.push(host);
                }
            } else {
                has_allowed_site = true;
            }
        }
        (blocked, has_allowed_site || has_or)
    }

    /// Find deduplicated hostnames in arbitrary text (search queries or text
    /// containing URLs) that match a blocked host rule at strict hostname boundaries.
    pub fn matched_hosts_in_text(&self, text: &str) -> Vec<String> {
        if self.hosts.is_empty() || text.is_empty() {
            return Vec::new();
        }
        let bytes = text.as_bytes();
        let mut matched = Vec::new();
        let mut seen = HashSet::new();
        let mut i = 0;
        while i < bytes.len() {
            if !is_text_host_char(bytes[i]) {
                // Skip percent-encoded byte sequences (e.g. `%2F`) so URL-encoded
                // hostnames like `https%3A%2F%2Fblocked.example` split cleanly.
                if bytes[i] == b'%'
                    && i + 2 < bytes.len()
                    && bytes[i + 1].is_ascii_hexdigit()
                    && bytes[i + 2].is_ascii_hexdigit()
                {
                    i += 3;
                } else {
                    i += 1;
                }
                continue;
            }
            let start = i;
            while i < bytes.len() && is_text_host_char(bytes[i]) {
                i += 1;
            }
            let candidate = text[start..i].trim_matches(|c: char| matches!(c, '.' | '-'));
            if !candidate.contains('.') || candidate.contains('_') {
                continue;
            }
            if self.matches_host(candidate) {
                let normalized = candidate.to_ascii_lowercase();
                if seen.insert(normalized.clone()) {
                    matched.push(normalized);
                }
            }
        }
        matched
    }

    /// System-prompt guidance describing active host blocks, or `None` when no hosts are blocked.
    pub fn instructions(&self) -> Option<String> {
        if self.hosts.is_empty() {
            return None;
        }
        let hosts = self
            .hosts
            .iter()
            .map(|host| format!("`{host}`"))
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!(
            "## Network access policy\n\n\
             Access to the following hosts (including their subdomains) is disallowed for this task: {hosts}.\n\n\
             - Search and page retrieval exclude these hosts.\n\
             - Check `note` on `search_web` responses when present; it reports domains or results excluded by policy.\n\
             - Do not attempt to reach blocked hosts directly, query them via `domains` or `site:` filters, or circumvent the block using mirrors, proxies, web archives, or alternate hostnames.\n\
             - Use primary and other accessible sources instead."
        ))
    }
}

fn is_text_host_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')
}

pub fn canonical_host(raw: &str) -> Result<String> {
    ensure!(
        !raw.is_empty()
            && !raw.bytes().any(|b| {
                b.is_ascii_whitespace()
                    || matches!(
                        b,
                        b'/' | b'\\' | b':' | b'?' | b'#' | b'@' | b'*' | b'[' | b']' | b'%'
                    )
            }),
        "blocked host must be a bare hostname without URL, port, or wildcard: {raw:?}"
    );
    let trimmed = raw.trim_end_matches('.');
    ensure!(
        !trimmed.is_empty(),
        "blocked host must not be empty: {raw:?}"
    );
    let parsed = Url::parse(&format!("http://{trimmed}"))
        .with_context(|| format!("invalid blocked host: {raw:?}"))?;
    ensure!(
        parsed.path() == "/"
            && parsed.port().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none()
            && parsed.username().is_empty()
            && parsed.password().is_none(),
        "blocked host must be a bare hostname without URL, port, or wildcard: {raw:?}"
    );
    let host = parsed
        .host_str()
        .context("blocked host lacks a hostname")?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    ensure!(
        is_valid_dns_hostname(&host),
        "blocked host must contain valid hostname labels: {raw:?}"
    );
    Ok(host)
}

fn is_valid_dns_hostname(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

fn normalize_host_candidate(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.is_ascii()
        && !trimmed.bytes().any(|b| {
            b.is_ascii_whitespace() || matches!(b, b'/' | b'\\' | b':' | b'?' | b'#' | b'%')
        })
    {
        return Some(trimmed.to_ascii_lowercase());
    }
    let parsed = Url::parse(&format!("http://{trimmed}")).ok()?;
    let host = parsed
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

fn host_matches_rule(host: &str, blocked: &str) -> bool {
    host == blocked
        || (host.len() > blocked.len()
            && host.ends_with(blocked)
            && host.as_bytes()[host.len() - blocked.len() - 1] == b'.')
}

/// Extract a lowercased, IDNA-normalized host (without trailing dot) from an HTTP(S),
/// protocol-relative, `view-source:`, `blob:`, or bare-hostname URL.
pub fn extract_url_host(raw: &str) -> Option<String> {
    let mut current = raw.trim();
    loop {
        if let Some(rest) = strip_ascii_prefix_ignore_case(current, "view-source:") {
            current = rest.trim();
            continue;
        }
        if let Some(rest) = strip_ascii_prefix_ignore_case(current, "blob:") {
            current = rest.trim();
            continue;
        }
        break;
    }
    if current.is_empty() {
        return None;
    }
    let parsed = if current.starts_with("//") {
        Url::parse(&format!("https:{current}")).ok()?
    } else if current.contains("://") {
        Url::parse(current).ok()?
    } else {
        if has_non_hierarchical_scheme(current) {
            return None;
        }
        Url::parse(&format!("https://{current}")).ok()?
    };
    let host = parsed
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

fn strip_ascii_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    if value.len() >= prefix.len() && value.is_char_boundary(prefix.len()) {
        let (head, tail) = value.split_at(prefix.len());
        if head.eq_ignore_ascii_case(prefix) {
            return Some(tail);
        }
    }
    None
}

fn has_non_hierarchical_scheme(value: &str) -> bool {
    const SCHEMES: [&str; 10] = [
        "about:",
        "data:",
        "javascript:",
        "mailto:",
        "file:",
        "chrome:",
        "chrome-extension:",
        "edge:",
        "devtools:",
        "vbscript:",
    ];
    SCHEMES
        .iter()
        .any(|prefix| strip_ascii_prefix_ignore_case(value, prefix).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Malformed HYDRA_BLOCKED_HOSTS values must fail closed rather than silently disabling blocking.
    #[test]
    fn parse_json_fails_closed_on_malformed_or_non_hostname_inputs() {
        for bad in [
            "",
            "blocked.example",
            "{}",
            r#"["https://blocked.example"]"#,
            r#"["*.blocked.example"]"#,
            r#"["blocked.example:443"]"#,
            r#"["blocked.example/pages"]"#,
            r#"["-bad.example"]"#,
            r#"[""]"#,
        ] {
            assert!(
                BlockedHosts::parse_json(bad).is_err(),
                "expected failure for {bad:?}"
            );
        }
        let parsed =
            BlockedHosts::parse_json(r#"["Blocked.example.", "other.example", "blocked.example"]"#)
                .unwrap();
        assert_eq!(parsed.hosts(), &["blocked.example", "other.example"]);
    }

    // Matching must cover subdomains, trailing dots, case, view-source, blob, and bare hosts
    // without over-matching lookalike suffix domains.
    #[test]
    fn matching_covers_evasion_forms_without_suffix_false_positives() {
        let blocked = BlockedHosts::from_hosts(["blocked.example"]).unwrap();
        for url in [
            "https://blocked.example/pages/x",
            "https://BLOCKED.EXAMPLE./pages/x",
            "https://data.blocked.example:443/rows",
            "view-source:https://blocked.example/pages/x",
            "blob:https://blocked.example/550e8400-e29b-41d4-a716-446655440000",
            "//blocked.example/pages/x",
            "blocked.example/pages/x",
            "blocked.example:443/pages/x",
            "https://blocked%2eexample/pages/x",
        ] {
            assert!(
                blocked.matched_url_host(url).is_some(),
                "expected {url:?} to be blocked"
            );
        }
        assert!(blocked.matches_host("blocked%2eexample"));
        for allowed in [
            "https://notblocked.example/pages/x",
            "https://blocked.example.example.com/pages/x",
            "https://example.com/?next=https://blocked.example",
            "about:blank",
            "data:text/html,<h1>hi</h1>",
        ] {
            assert!(
                blocked.matched_url_host(allowed).is_none(),
                "expected {allowed:?} to be allowed"
            );
        }
    }

    // Invariant: site: operator parsing and text host matching detect blocked hosts
    // (including subdomains and URL-encoded forms) without suffix false positives.
    #[test]
    fn site_operators_text_matching_and_instructions_behave_precisely() {
        let blocked = BlockedHosts::from_hosts(["blocked.example", "alt.example"]).unwrap();
        assert_eq!(
            blocked.blocked_site_operators("site:blocked.example topic"),
            (vec!["blocked.example".into()], false)
        );
        assert_eq!(
            blocked.blocked_site_operators("SITE:pages.blocked.example/pages foo"),
            (vec!["pages.blocked.example".into()], false)
        );
        assert_eq!(
            blocked.blocked_site_operators("site:blocked.example OR site:permitted.example foo"),
            (vec!["blocked.example".into()], true)
        );
        assert_eq!(
            blocked.blocked_site_operators("-site:blocked.example foo"),
            (Vec::<String>::new(), false)
        );
        assert_eq!(
            blocked.blocked_site_operators("site:notblocked.example foo"),
            (Vec::<String>::new(), true)
        );

        assert_eq!(
            blocked.matched_hosts_in_text(
                "curl https://data.blocked.example/splits and https%3A%2F%2Falt.example%2Fpages"
            ),
            vec!["data.blocked.example", "alt.example"]
        );
        assert!(
            blocked
                .matched_hosts_in_text(
                    "notblocked.example blocked.example.example.com foo_alt.example"
                )
                .is_empty()
        );

        assert!(BlockedHosts::default().instructions().is_none());
        let prompt = blocked.instructions().unwrap();
        assert!(prompt.contains("## Network access policy"));
        assert!(prompt.contains("`blocked.example`, `alt.example`"));
    }
}
