//! Content permission only. Account and provider authority are separate gates.
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::common::errors::{HarnessError, Result};

/// URLs or patterns one request may name: one grant, `/web fetch`, `/web check`
/// or research `--url` starts. The policy's total is `web.max_rules`.
pub const MAX_BATCH_URLS: usize = 32;
/// Default and ceiling of the restart-only `web.max_rules` total rule cap. The
/// default matches the shipped 256 (2026-11-22), so a home whose file lacks the
/// key gets the same cap as a fresh one.
pub const DEFAULT_MAX_RULES: usize = 256;
pub const MAX_RULES_CEILING: usize = 256;
/// The policy file grows 4 KiB per allowed rule, never below the original 64 KiB.
const POLICY_BYTES_PER_RULE: u64 = 4_096;
const MIN_POLICY_BYTES: u64 = 65_536;
pub const MAX_URL_BYTES: usize = 2048;

/// Largest policy file `max_rules` admits.
pub fn max_policy_bytes(max_rules: usize) -> u64 {
    (max_rules as u64)
        .saturating_mul(POLICY_BYTES_PER_RULE)
        .max(MIN_POLICY_BYTES)
}

/// More rules than `web.max_rules` (a lowered cap or a hand edit) refuses the
/// whole policy; the message names the recovery and never echoes file content.
fn over_cap(rules: usize, max_rules: usize) -> HarnessError {
    error(
        "WEB_POLICY_INVALID",
        &format!(
            "policy has {rules} rules but web.max_rules is {max_rules}; raise web.max_rules and restart, then /web deny extra rules"
        ),
    )
}

pub fn error(code: &str, message: &str) -> HarnessError {
    HarnessError::new(code, message)
}

/// Canonical fetch identity. Reject ambiguous input before URL parsing erases it.
pub fn canonical_url(raw: &str) -> Result<Url> {
    canonical_http_url(raw, false)
}

// Parsing a configured webhook may admit a private spelling. This grants no
// connection: the notifier separately checks its exact URL grant and DNS answers.
pub(super) fn canonical_http_url(raw: &str, admit_private: bool) -> Result<Url> {
    let bad = || {
        error(
            "WEB_BAD_URL",
            "use an explicit, unambiguous HTTP(S) URL without credentials",
        )
    };
    let text = raw.trim();
    if text.is_empty()
        || text.len() > MAX_URL_BYTES
        || text.chars().any(|c| c.is_control() || c.is_whitespace())
        || text.contains(['\\', '*'])
    {
        return Err(bad());
    }
    let (scheme, rest) = text.split_once("://").ok_or_else(bad)?;
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") || rest.starts_with('/') {
        return Err(bad());
    }
    let authority = rest.split(['/', '?', '#']).next().ok_or_else(bad)?;
    if authority.contains(['@', '%']) || authority.is_empty() || authority.ends_with(':') {
        return Err(bad());
    }
    let path = rest
        .strip_prefix(authority)
        .unwrap_or("")
        .split(['?', '#'])
        .next()
        .unwrap_or("");
    // A dot segment stays one with a path parameter after it: servlet
    // containers (Tomcat, Jetty) drop `;…` before resolving, so `/public/..;/x`
    // is `/x` there, outside a `/public/*` rule.
    if path
        .split('/')
        .any(|s| matches!(s.split(';').next().unwrap_or(s), "." | ".."))
    {
        return Err(bad());
    }
    // Percent escapes retain their identity (including query order). Refuse
    // nested escapes and encoded dot/separator/space bytes in paths. Query data
    // may encode these characters; it cannot change the parsed URL authority.
    // Encoded controls and malformed escapes are refused everywhere.
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars();
    let mut query = false;
    while let Some(c) = chars.next() {
        if c == '?' {
            query = true;
        }
        if c == '#' {
            query = false;
        }
        normalized.push(c);
        if c == '%' {
            let a = chars.next().and_then(|x| x.to_digit(16)).ok_or_else(bad)?;
            let b = chars.next().and_then(|x| x.to_digit(16)).ok_or_else(bad)?;
            let byte = a * 16 + b;
            if byte < 32 || byte == 127 || !query && matches!(byte, 32 | 37 | 46 | 47 | 92) {
                return Err(bad());
            }
            let _ = write!(normalized, "{byte:02X}");
        }
    }
    let mut url = Url::parse(&normalized).map_err(|_| bad())?;
    if !url.username().is_empty() || url.password().is_some() || url.port() == Some(0) {
        return Err(bad());
    }
    let host = url.host_str().ok_or_else(bad)?;
    if host.ends_with('.') || host.contains("..") {
        return Err(bad());
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) if !admit_private && !is_public_ip(ip.into()) => {
            return Err(error("WEB_SSRF_DENIED", "non-public address refused"))
        }
        Some(url::Host::Ipv6(ip)) if !admit_private && !is_public_ip(ip.into()) => {
            return Err(error("WEB_SSRF_DENIED", "non-public address refused"))
        }
        Some(url::Host::Domain(host))
            if !admit_private
                && (!host.contains('.')
                    || [
                        "localhost", // DevSkim: ignore DS162092 because this is the SSRF deny list for loopback names, not leftover debug access.
                        "local",
                        "internal",
                        "localhost.localdomain", // DevSkim: ignore DS162092 because this is the SSRF deny list for loopback names, not leftover debug access.
                        "metadata.goog",
                    ]
                    .iter()
                    .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))) =>
        {
            return Err(error("WEB_SSRF_DENIED", "local or metadata host refused"))
        }
        _ => {}
    }
    // WHATWG parsing accepts nonstandard IPv4 such as 127.1 or hexadecimal.
    // Refuse these alternate authority spellings, even for public addresses.
    if let Some(url::Host::Ipv4(ip)) = url.host() {
        if authority.split(':').next() != Some(ip.to_string().as_str()) {
            return Err(bad());
        }
    }
    url.set_fragment(None);
    Ok(url)
}

/// Conservative global-unicast subset; reject transition and special-use ranges.
pub fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => {
            let b = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_documentation()
                || b[0] == 0
                || b[0] >= 224
                || b[0] == 100 && (64..=127).contains(&b[1])
                || b[0] == 192 && (b[1] == 0 && b[2] == 0 || b[1] == 88 && b[2] == 99)
                || b[0] == 198 && matches!(b[1], 18 | 19))
        }
        std::net::IpAddr::V6(ip) => {
            let s = ip.segments();
            // 2000::/3 only; exclude special-purpose 2001::/23, docs and 6to4.
            s[0] & 0xe000 == 0x2000
                && !(s[0] == 0x2001 && (s[1] < 0x200 || s[1] == 0xdb8)
                    || s[0] == 0x2002
                    || s[0] == 0x3fff && s[1] < 0x1000)
        }
    }
}

pub fn valid_group(group: &str) -> bool {
    !group.is_empty()
        && group.len() <= 48
        && group
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

/// The form block rules match: escapes of unreserved characters decoded
/// (RFC 3986 6.2.2.2 makes `%61` and `a` the same URL) in the path and query,
/// path parameters (`;…` up to the segment's end) dropped, as servlet
/// containers (Tomcat, Jetty) do before mapping a path, and runs of `/` in the
/// path merged, as nginx and Apache do by default. Only matching uses it: a
/// read still sends the URL as written. Case is kept, so a case-insensitive
/// server's `/PRIVATE/` is not covered by `/private/*`.
fn block_match_form(url: &Url) -> Url {
    fn strip_path_params(path: &str) -> String {
        path.split('/')
            .map(|segment| segment.split_once(';').map_or(segment, |(kept, _)| kept))
            .collect::<Vec<_>>()
            .join("/")
    }
    fn decode_unreserved(text: &str, merge_slashes: bool) -> String {
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        while i < bytes.len() {
            // `Url` paths and queries are ASCII; the byte slice keeps a
            // multibyte character from splitting a str boundary regardless.
            let decoded = (bytes[i] == b'%' && i + 2 < bytes.len())
                .then(|| std::str::from_utf8(&bytes[i + 1..i + 3]).ok())
                .flatten()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                // An escaped dot reaches only a query: paths refuse it.
                .filter(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'~') || (!merge_slashes && *b == b'.')
                });
            if let Some(b) = decoded {
                out.push(b as char);
                i += 3;
                continue;
            }
            let c = text[i..].chars().next().unwrap_or('/');
            if !(merge_slashes && c == '/' && out.ends_with('/')) {
                out.push(c);
            }
            i += c.len_utf8();
        }
        out
    }
    let mut form = url.clone();
    // Parameters go first: `/;x/private/` is `//private/`, then `/private/`.
    form.set_path(&decode_unreserved(&strip_path_params(url.path()), true));
    if let Some(query) = url.query() {
        form.set_query(Some(&decode_unreserved(query, false)));
    }
    form
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub id: String,
    pub pattern: String,
    #[serde(default = "default_group")]
    pub group: String,
    #[serde(default)]
    pub seeds: Vec<String>,
}

fn default_group() -> String {
    "default".into()
}

#[derive(Debug)]
struct Pattern {
    url: Url,
    subdomains: bool,
    subtree: bool,
}

impl Pattern {
    fn parse(raw: &str) -> Result<Self> {
        let bad = || {
            error(
                "WEB_BAD_URL",
                "wildcards require an explicit host or /path/*; wildcard queries are refused",
            )
        };
        let raw = raw.trim();
        let (scheme, rest) = raw.split_once("://").ok_or_else(|| {
            error(
                "WEB_BAD_URL",
                "missing scheme: URL patterns start with https:// (e.g. https://*.example.org/* or https://www.example.org/*)",
            )
        })?;
        let subdomains = rest.starts_with("*.");
        let rest = rest.strip_prefix("*.").unwrap_or(rest);
        let subtree = rest.ends_with("/*");
        let rest = if subtree { &rest[..rest.len() - 1] } else { rest };
        let url = canonical_url(&format!("{scheme}://{rest}"))?;
        if (subdomains || subtree) && (url.query().is_some() || raw.contains('#')) {
            return Err(bad());
        }
        if subdomains && !matches!(url.host(), Some(url::Host::Domain(d)) if d.contains('.')) {
            return Err(bad());
        }
        Ok(Self {
            url,
            subdomains,
            subtree,
        })
    }

    fn rendered(&self) -> String {
        let mut url = self.url.to_string();
        if self.subdomains {
            url.insert_str(url.find("://").unwrap() + 3, "*.");
        }
        if self.subtree {
            url.push('*');
        }
        url
    }

    /// Scheme/port/host match only, ignoring path and query: an origin's
    /// robots.txt is politeness metadata the fetcher must read, never evidence.
    fn permits_host(&self, target: &Url) -> bool {
        if self.url.scheme() != target.scheme() || self.url.port_or_known_default() != target.port_or_known_default() {
            return false;
        }
        let host = target.host_str().unwrap_or("");
        let allowed_host = self.url.host_str().unwrap_or("");
        if self.subdomains {
            host != allowed_host && host.ends_with(&format!(".{allowed_host}"))
        } else {
            host == allowed_host
        }
    }

    fn permits(&self, target: &Url) -> bool {
        self.permits_host(target)
            && if self.subtree {
                target.path().starts_with(self.url.path())
            } else {
                target.path() == self.url.path() && target.query() == self.url.query()
            }
    }
}

impl Rule {
    pub fn new(pattern: &str, group: &str, seeds: &[String]) -> Result<Self> {
        let parsed = Pattern::parse(pattern)?;
        let pattern = parsed.rendered();
        let rule = Self {
            id: crate::common::sha256_hex(&format!("{group}\n{pattern}"))[..32].into(),
            pattern,
            group: group.into(),
            seeds: seeds.to_vec(),
        };
        rule.validate()?;
        Ok(rule)
    }

    fn validate(&self) -> Result<()> {
        if self.id.len() != 32
            || !self.id.bytes().all(|c| c.is_ascii_hexdigit())
            || !valid_group(&self.group)
            || self.seeds.len() > 16
        {
            return Err(error("WEB_POLICY_INVALID", "invalid rule ID, group, or seed count"));
        }
        let pattern = Pattern::parse(&self.pattern)?;
        for seed in &self.seeds {
            if !pattern.permits(&canonical_url(seed)?) {
                return Err(error("WEB_POLICY_INVALID", "seed is outside its rule"));
            }
        }
        Ok(())
    }

    pub fn permits(&self, target: &Url) -> bool {
        Pattern::parse(&self.pattern).is_ok_and(|p| p.permits(target))
    }

    /// Whether this rule names `target` exactly: no `*.` host and no `/*` path.
    fn names_exactly(&self, target: &Url) -> bool {
        Pattern::parse(&self.pattern).is_ok_and(|p| !p.subdomains && !p.subtree && p.permits(target))
    }

    pub fn start_urls(&self) -> Vec<String> {
        if !self.seeds.is_empty() {
            return self.seeds.clone();
        }
        match Pattern::parse(&self.pattern) {
            // The literal prefix ending in '/' is itself inside a path wildcard.
            // Host wildcards still need an explicit concrete host seed.
            Ok(p) if !p.subdomains => vec![p.url.to_string()],
            _ => Vec::new(),
        }
    }
}

/// `Allowlist` (the shipped default) reads only URLs an allow rule permits.
/// `Denylist`, set only by an administrator's confirmed switch, reads any
/// public URL no blocked rule covers; allow rules are kept for groups, research
/// starts and a later switch back. Neither mode admits private addresses:
/// `canonical_url` and the fetcher's DNS checks refuse them in both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Allowlist,
    Denylist,
}

impl Mode {
    fn is_allowlist(&self) -> bool {
        *self == Mode::Allowlist
    }
}

/// How a permitted chat read is authorized ([`Policy::read_authority`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadAuthority {
    /// A URL this turn's or run's own search listed (`web.search.result_reads`).
    Listed,
    /// An allow rule names exactly this URL.
    ExactRule,
    /// Only a subtree or subdomain rule, or denylist mode, permits it.
    Composed,
}

/// Group name every blocked rule carries; it is never an allow group.
pub const BLOCKED_GROUP: &str = "blocked";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub version: u32,
    pub rules: Vec<Rule>,
    /// Absent in an allowlist file, so its bytes and revision are unchanged.
    #[serde(default, skip_serializing_if = "Mode::is_allowlist")]
    pub mode: Mode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked: Vec<Rule>,
    #[serde(skip)]
    pub revision: String,
    /// Exact URLs one chat turn's or loop run's own search listings returned
    /// (`web.search.result_reads`, on as shipped). Memory only: never read
    /// from or written to the policy file, and no part of `revision`. Only
    /// `WebTool::policy` on that turn's snapshot fills it.
    #[serde(skip)]
    pub granted: std::sync::Arc<std::collections::BTreeSet<String>>,
}

impl Policy {
    pub fn empty() -> Self {
        Self {
            version: 1,
            rules: Vec::new(),
            mode: Mode::Allowlist,
            blocked: Vec::new(),
            revision: String::new(),
            granted: Default::default(),
        }
    }

    /// Nothing is readable: an allowlist with no rules. A denylist with no
    /// blocked rules reads every public URL.
    pub fn refuses_all(&self) -> bool {
        self.mode == Mode::Allowlist && self.rules.is_empty()
    }

    /// A blocked rule covers the target over HTTP or HTTPS alike, so blocking
    /// `https://example.org/*` also blocks `http://example.org/`. It also
    /// covers the spellings a server resolves to the same path (see
    /// [`block_match_form`]), on both the rule's and the target's side.
    pub fn blocks(&self, target: &Url) -> bool {
        let forms = [target.clone(), block_match_form(target)];
        let mut swapped = Vec::with_capacity(2);
        for form in &forms {
            let mut other = form.clone();
            let ok = match form.scheme() {
                "https" => other.set_scheme("http").is_ok(),
                "http" => other.set_scheme("https").is_ok(),
                _ => false,
            };
            if ok {
                swapped.push(other);
            }
        }
        self.blocked.iter().any(|r| {
            Pattern::parse(&r.pattern).is_ok_and(|p| {
                let normal = Pattern {
                    url: block_match_form(&p.url),
                    subdomains: p.subdomains,
                    subtree: p.subtree,
                };
                forms.iter().chain(&swapped).any(|t| p.permits(t) || normal.permits(t))
            })
        })
    }

    /// Whether a browser task must not send a request to `raw`, a URL Chrome is
    /// about to request inside a granted origin. A URL the canonicalizer
    /// accepts gets the same answer as `blocks`. One it refuses to judge (over
    /// `MAX_URL_BYTES`, an encoded separator, a `*`) could be a covered path
    /// under another spelling, so it is refused on any host a blocked rule
    /// names and sent everywhere else: ordinary sites use such URLs daily.
    pub fn blocks_request(&self, raw: &str) -> bool {
        match canonical_url(raw) {
            Ok(url) => self.blocks(&url),
            Err(_) => Url::parse(raw).map_or(true, |url| self.blocks_host(&url)),
        }
    }

    /// A blocked rule names the target's host and port, whatever its path.
    /// `example.com.` is `example.com` (the browser grant drops the dot), so
    /// trailing dots are trimmed here; this check only refuses, never grants.
    fn blocks_host(&self, target: &Url) -> bool {
        let mut target = target.clone();
        if let Some(host) = target
            .host_str()
            .filter(|h| h.ends_with('.'))
            .map(|h| h.trim_end_matches('.').to_owned())
        {
            if target.set_host(Some(&host)).is_err() {
                return true;
            }
        }
        let target = &target;
        let mut other = target.clone();
        let swapped = match target.scheme() {
            "https" => other.set_scheme("http").is_ok(),
            "http" => other.set_scheme("https").is_ok(),
            _ => false,
        };
        self.blocked.iter().any(|r| {
            Pattern::parse(&r.pattern).is_ok_and(|p| p.permits_host(target) || swapped && p.permits_host(&other))
        })
    }

    /// Blocked rules use the same pattern grammar as allow rules, scheme aside:
    /// `blocks` checks both schemes. One entry per pattern; the ID ignores group.
    pub fn block_rule(pattern: &str) -> Result<Rule> {
        Rule::new(pattern, BLOCKED_GROUP, &[])
    }

    /// `max_rules` is the configured `web.max_rules`; it also sizes the byte cap.
    pub fn parse(bytes: &[u8], max_rules: usize) -> Result<Self> {
        let bad = || {
            error(
                "WEB_POLICY_INVALID",
                "policy must be a supported, valid, bounded rule document",
            )
        };
        if bytes.len() as u64 > max_policy_bytes(max_rules) {
            return Err(bad());
        }
        let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| bad())?;
        let mut policy = if value.get("version").is_some() {
            serde_json::from_value::<Self>(value).map_err(|_| bad())?
        } else {
            Self::legacy(value, max_rules)?
        };
        if policy.version != 1 {
            return Err(bad());
        }
        if policy.rules.len() > max_rules {
            return Err(over_cap(policy.rules.len(), max_rules));
        }
        if policy.blocked.len() > max_rules {
            return Err(over_cap(policy.blocked.len(), max_rules));
        }
        let mut ids = BTreeSet::new();
        for rule in &policy.rules {
            rule.validate()?;
            if !ids.insert(&rule.id) {
                return Err(bad());
            }
        }
        for rule in &policy.blocked {
            rule.validate()?;
            if rule.group != BLOCKED_GROUP || !rule.seeds.is_empty() || !ids.insert(&rule.id) {
                return Err(bad());
            }
        }
        policy.revision = crate::common::sha256_bytes_hex(bytes);
        Ok(policy)
    }

    fn legacy(value: serde_json::Value, max_rules: usize) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Legacy {
            scheme: String,
            host: String,
            port: String,
            path: String,
            raw: String,
        }
        let bad = || {
            error(
                "WEB_POLICY_INVALID",
                "legacy policy is malformed; preserve it and correct it manually",
            )
        };
        let rows = if value.is_array() {
            value
        } else {
            let map = value.as_object().ok_or_else(bad)?;
            if map.len() != 1 {
                return Err(bad());
            }
            map.get("entries").cloned().ok_or_else(bad)?
        };
        let rows: Vec<Legacy> = serde_json::from_value(rows).map_err(|_| bad())?;
        if rows.len() > max_rules {
            return Err(over_cap(rows.len(), max_rules));
        }
        let mut policy = Self::empty();
        for row in rows {
            // The old network target used stored components, never raw aliases.
            // Reject rows the old target builder could not fetch; never widen.
            if !matches!(row.scheme.as_str(), "http" | "https")
                || row.host.is_empty()
                || row
                    .path
                    .chars()
                    .any(|c| !"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789._~/=+-".contains(c))
                || (!row.port.is_empty() && row.port.parse::<u16>().ok().filter(|p| *p > 0).is_none())
            {
                return Err(bad());
            }
            let _ = row.raw;
            let host = if row.host.parse::<std::net::Ipv6Addr>().is_ok() {
                format!("[{}]", row.host)
            } else {
                row.host
            };
            let port = if row.port.is_empty() {
                String::new()
            } else {
                format!(":{}", row.port)
            };
            let path = if row.path.starts_with('/') {
                row.path
            } else {
                format!("/{}", row.path)
            };
            let rule = Rule::new(&format!("{}://{host}{port}{path}", row.scheme), "default", &[])?;
            if !policy.rules.iter().any(|r| r.id == rule.id) {
                policy.rules.push(rule);
            }
        }
        Ok(policy)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn load(path: &Path, max_rules: usize) -> Result<Self> {
        Self::parse(&Self::read(path, max_rules)?, max_rules)
    }

    /// The policy file's bytes, one over the cap at most; `parse` judges them.
    /// A caller that keeps the last bytes can skip parsing an unchanged file.
    pub fn read(path: &Path, max_rules: usize) -> Result<Vec<u8>> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
        }
        let file = options.open(path).map_err(|_| {
            error(
                "WEB_POLICY_UNAVAILABLE",
                "policy is missing or unreadable; web access refused",
            )
        })?;
        if !file.metadata()?.is_file() {
            return Err(error("WEB_POLICY_INVALID", "policy must be a regular file"));
        }
        let mut bytes = Vec::new();
        file.take(max_policy_bytes(max_rules) + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// A named group always narrows to that group's allow rules, in either
    /// mode. Without one, a denylist permits whatever no blocked rule covers.
    /// Blocked rules win over allow rules in both modes, and over `granted`:
    /// a granted URL is one exact canonical URL, read without a group only.
    pub fn permits(&self, target: &Url, group: Option<&str>) -> bool {
        if self.blocks(target) {
            return false;
        }
        (group.is_none() && self.grants(target)) || self.rules_permit(target, group)
    }

    /// A grant outlives no emptied allowlist: a recheck after a wait reloads
    /// the policy without asking `refuses_all` again.
    fn grants(&self, target: &Url) -> bool {
        !self.refuses_all() && self.granted.contains(target.as_str())
    }

    /// Mark a listed URL only when this read needed its grant. Check the
    /// same snapshot that admitted the read, including its blocked rules.
    pub(super) fn read_by_search_grant(&self, target: &Url) -> bool {
        self.grants(target) && !self.blocks(target) && !self.rules_permit(target, None)
    }

    fn rules_permit(&self, target: &Url, group: Option<&str>) -> bool {
        if self.mode == Mode::Denylist && group.is_none() {
            return true;
        }
        self.rules
            .iter()
            .any(|r| group.is_none_or(|g| r.group == g) && r.permits(target))
    }

    /// Why a chat read of `target` (no group) is permitted, or `None` when it
    /// is not. `Composed` is a URL only a subtree or subdomain rule, or
    /// denylist mode, permits: the model could have built its path or query
    /// (#901 step 4).
    pub fn read_authority(&self, target: &Url) -> Option<ReadAuthority> {
        if !self.permits(target, None) {
            return None;
        }
        Some(if self.granted.contains(target.as_str()) {
            ReadAuthority::Listed
        } else if self.rules.iter().any(|rule| rule.names_exactly(target)) {
            ReadAuthority::ExactRule
        } else {
            ReadAuthority::Composed
        })
    }

    pub fn authorize(&self, raw: &str, group: Option<&str>) -> Result<Url> {
        let target = canonical_url(raw)?;
        if self.blocks(&target) {
            return Err(error("WEB_BLOCKED", "URL is blocked by the web block list"));
        }
        if !self.permits(&target, group) {
            return Err(error("WEB_HOST_DENIED", "URL is not permitted by current policy"));
        }
        Ok(target)
    }

    /// Direct page reads only. Neither a temporary search grant nor denylist
    /// mode gives a server permission to choose the next request. A wildcard
    /// may cover the original request, never the server's choice of URL.
    pub(super) fn redirect_target(&self, from: &Url, location: &str, group: Option<&str>) -> Option<Url> {
        use url::Position;

        if from.scheme() != "https"
            || location.is_empty()
            || location.len() > MAX_URL_BYTES
            || location.trim() != location
            || self.blocks(from)
        {
            return None;
        }
        // Preserve the spelling until canonical_url has checked it. Url::join
        // alone would silently remove ambiguous dot segments and backslashes.
        let absolute = if location.starts_with("//") {
            format!("https:{location}")
        } else if location.starts_with('/') {
            format!("{}{location}", &from[..Position::BeforePath])
        } else if location.starts_with('?') {
            format!("{}{location}", &from[..Position::AfterPath])
        } else if location.split(['/', '?', '#']).next()?.contains(':') {
            location.to_string()
        } else if location.starts_with('#') {
            return None;
        } else {
            let (directory, _) = from[..Position::AfterPath].rsplit_once('/')?;
            format!("{directory}/{location}")
        };
        let to = canonical_url(&absolute).ok()?;
        let mut rules = self.rules.iter().filter(|r| group.is_none_or(|g| r.group == g));
        (to.scheme() == "https"
            && &to != from
            && !self.blocks(&to)
            && rules.clone().any(|r| r.permits(from))
            && rules.any(|r| r.names_exactly(&to)))
        .then_some(to)
    }

    /// Authorize reading an origin's `/robots.txt` when any rule in the group
    /// covers that origin, even a path-restricted one. Robots text feeds only
    /// the allow/deny decision; discovery never caches it as evidence. Only the
    /// literal `/robots.txt` path widens this way.
    pub fn authorize_robots(&self, raw: &str, group: Option<&str>) -> Result<Url> {
        let target = canonical_url(raw)?;
        let covered = target.path() == "/robots.txt"
            && target.query().is_none()
            && !self.blocks(&target)
            && (self.mode == Mode::Denylist && group.is_none()
                || self.rules.iter().any(|r| {
                    group.is_none_or(|g| r.group == g)
                        && Pattern::parse(&r.pattern).is_ok_and(|p| p.permits_host(&target))
                }));
        if !covered {
            return Err(error("WEB_HOST_DENIED", "URL is not permitted by current policy"));
        }
        Ok(target)
    }

    /// The fetch pipeline's read boundary: content reads need `authorize`; an
    /// origin's robots.txt is also fetchable so discovery can make the
    /// politeness decision. Caching and evidence still require `authorize`.
    pub fn authorize_read(&self, raw: &str, group: Option<&str>) -> Result<Url> {
        self.authorize(raw, group)
            .or_else(|_| self.authorize_robots(raw, group))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permitted_redirects_require_saved_rules_in_scope_and_respect_blocks() {
        let start = canonical_url("https://example.org/start").unwrap();
        let end = "https://www.example.org/article?lang=en";
        let mut policy = Policy::empty();
        policy.mode = Mode::Denylist;
        policy.granted = std::sync::Arc::new([start.to_string(), end.to_string()].into());
        assert!(policy.redirect_target(&start, end, None).is_none());
        for rule in ["https://example.org/*", "https://www.example.org/*"] {
            policy.rules.push(Rule::new(rule, "docs", &[]).unwrap());
        }
        assert!(policy.redirect_target(&start, end, None).is_none());
        policy.rules.push(Rule::new(end, "other", &[]).unwrap());
        assert!(policy.redirect_target(&start, end, Some("docs")).is_none());
        policy.rules.push(Rule::new(end, "docs", &[]).unwrap());
        assert_eq!(
            policy.redirect_target(&start, end, Some("docs")),
            canonical_url(end).ok()
        );
        assert!(policy.redirect_target(&start, &end.replace("en", "fr"), None).is_none());
        policy.blocked.push(Rule::new(end, BLOCKED_GROUP, &[]).unwrap());
        assert!(policy.redirect_target(&start, end, None).is_none());
        policy.blocked.clear();
        policy.rules.retain(|r| r.pattern == end);
        assert!(policy.redirect_target(&start, end, None).is_none());
    }

    #[test]
    fn permitted_redirects_keep_https_and_canonical_path_and_query_identity() {
        let start = canonical_url("https://example.org/kb/start").unwrap();
        let end = canonical_url("https://example.org/kb/article?version=2").unwrap();
        let mut policy = Policy::empty();
        let plain = end.as_str().replacen("https:", "http:", 1);
        for rule in [start.as_str(), end.as_str(), &plain] {
            policy.rules.push(Rule::new(rule, "docs", &[]).unwrap());
        }
        for location in [
            "article?version=2",
            "/kb/article?version=2#here",
            "//example.org/kb/article?version=2",
        ] {
            assert_eq!(policy.redirect_target(&start, location, None).as_ref(), Some(&end));
        }
        assert!(policy
            .redirect_target(&canonical_url(&plain).unwrap(), end.as_str(), None)
            .is_none());
        for bad in [
            &plain[..],
            "",
            "#fragment",
            start.as_str(),
            " article?version=2",
            "x/../article?version=2",
            "/kb/%2e/article?version=2",
            "///example.org/kb/article?version=2",
            "//@example.org/kb/article?version=2",
            "/kb/article?version=2&extra=1",
        ] {
            assert!(policy.redirect_target(&start, bad, None).is_none());
        }
    }

    #[test]
    fn read_authority_separates_listed_exact_and_composed_reads() {
        let url = |raw: &str| canonical_url(raw).unwrap();
        let mut policy = Policy::empty();
        policy
            .rules
            .push(Rule::new("https://example.com/docs/*", "default", &[]).unwrap());
        policy
            .rules
            .push(Rule::new("https://example.com/exact?q=1", "default", &[]).unwrap());
        policy
            .rules
            .push(Rule::new("https://*.example.org/page", "default", &[]).unwrap());
        policy
            .blocked
            .push(Policy::block_rule("https://example.com/docs/private/*").unwrap());
        policy.granted = std::sync::Arc::new(["https://example.com/docs/listed".to_string()].into());
        assert_eq!(
            policy.read_authority(&url("https://example.com/exact?q=1")),
            Some(ReadAuthority::ExactRule)
        );
        assert_eq!(
            policy.read_authority(&url("https://example.com/docs/listed")),
            Some(ReadAuthority::Listed)
        );
        for composed in ["https://example.com/docs/a?d=memo", "https://a.example.org/page"] {
            assert_eq!(
                policy.read_authority(&url(composed)),
                Some(ReadAuthority::Composed),
                "{composed}"
            );
        }
        assert_eq!(
            policy.read_authority(&url("https://example.com/exact?q=2")),
            None,
            "not permitted"
        );
        assert_eq!(
            policy.read_authority(&url("https://example.com/docs/private/x")),
            None,
            "blocked"
        );
        policy.mode = Mode::Denylist;
        assert_eq!(
            policy.read_authority(&url("https://elsewhere.example/x")),
            Some(ReadAuthority::Composed)
        );
        assert_eq!(
            policy.read_authority(&url("https://example.com/exact?q=1")),
            Some(ReadAuthority::ExactRule)
        );
    }

    #[test]
    fn exact_and_explicit_wildcards_preserve_authority_and_query_boundaries() {
        let rule = Rule::new("https://example.com/article?q=1#section", "docs", &[]).unwrap();
        assert!(rule.permits(&canonical_url("https://EXAMPLE.com:443/article?q=1#other").unwrap()));
        for bad in [
            "http://example.com/article?q=1",
            "https://www.example.com/article?q=1",
            "https://example.com/article",
            "https://example.com/article/child?q=1",
            "https://example.com:444/article?q=1",
        ] {
            assert!(!rule.permits(&canonical_url(bad).unwrap()), "{bad}");
        }
        for (pattern, yes, no) in [
            (
                "https://example.com/docs/*",
                "https://example.com/docs/",
                "https://example.com/docs",
            ),
            (
                "https://example.com/*",
                "https://example.com/nested/page?q=1",
                "https://www.example.com/nested/page?q=1",
            ),
            (
                "https://*.example.com/docs/*",
                "https://a.b.example.com/docs/page",
                "https://example.com/docs/page",
            ),
        ] {
            let rule = Rule::new(pattern, "docs", &[]).unwrap();
            assert!(rule.permits(&canonical_url(yes).unwrap()));
            assert!(!rule.permits(&canonical_url(no).unwrap()));
            assert!(!rule.permits(&canonical_url("https://example.com.evil.test/docs/page").unwrap()));
            if pattern.contains("/docs/") {
                assert!(!rule.permits(&canonical_url("https://example.com/docs-other/page").unwrap()));
            }
        }
        assert_eq!(
            canonical_url("https://bücher.example/a").unwrap().host_str(),
            Some("xn--bcher-kva.example")
        );
        assert_eq!(
            canonical_url("https://[2606:4700:4700::1111]:443/a").unwrap().as_str(),
            "https://[2606:4700:4700::1111]/a"
        );
        for bad in [
            "example.com/a",
            "//example.com/a",
            "https://u:p@example.com/a",
            "https://example.com./a",
            "https://example.com/a/../b",
            // A dot segment behind a path parameter (Tomcat resolves `..;` as `..`).
            "https://example.com/public/..;/private/a",
            "https://example.com/public/..;x=1/b",
            "https://example.com/a/.;/b",
            "https://example.com/%2e%2e/b",
            "https://example.com/a%2fb",
            "https://example.com/a%5cb",
            "https://example.com/%252f",
            "https://example.com/%zz",
            "https://example.com:0/",
            "https://0x08080808/",
            "https://example.com\\evil/a",
        ] {
            assert!(canonical_url(bad).is_err(), "{bad}");
        }
        assert!(Rule::new("https://example.com/docs/*?q=1", "docs", &[]).is_err());
        assert!(
            Rule::new("https://*/*", "docs", &[]).is_err(),
            "bare host wildcard is invalid grammar"
        );
        assert!(Rule::new("https://*.com/*", "docs", &[]).is_err());
        let query = canonical_url("https://example.com/search?q=TCP%2fIP%20%2520").unwrap();
        assert_eq!(query.host_str(), Some("example.com"));
        assert_eq!(query.path(), "/search");
        assert_eq!(query.query(), Some("q=TCP%2FIP%20%2520"));
        assert!(canonical_url("https://example.com/search?q=%0A").is_err());
        assert!(Rule::new("https://example.com/*", "default", &[])
            .unwrap()
            .permits(&query));
    }

    #[test]
    fn robots_txt_follows_origin_coverage_not_path_scope() {
        let mut policy = Policy::empty();
        policy
            .rules
            .push(Rule::new("https://example.com/docs/*", "docs", &[]).unwrap());
        policy
            .rules
            .push(Rule::new("https://*.wild.example/*", "docs", &[]).unwrap());
        // A path-restricted rule still covers its origin's robots.txt.
        assert!(policy.authorize_robots("https://example.com/robots.txt", None).is_ok());
        assert!(policy
            .authorize_robots("https://example.com/robots.txt", Some("docs"))
            .is_ok());
        // A host wildcard covers each matched subdomain's robots.txt, not the apex.
        assert!(policy
            .authorize_robots("https://a.wild.example/robots.txt", Some("docs"))
            .is_ok());
        assert!(policy
            .authorize_robots("https://wild.example/robots.txt", Some("docs"))
            .is_err());
        // The widening applies to the literal robots path only.
        assert!(policy
            .authorize_robots("https://example.com/other/robots.txt", None)
            .is_err());
        assert!(policy
            .authorize_robots("https://example.com/robots.txt?x=1", None)
            .is_err());
        // Content reads are unchanged: path scope and group scope still bind.
        assert!(policy.authorize("https://example.com/", None).is_err());
        assert!(policy
            .authorize_robots("https://example.com/robots.txt", Some("other"))
            .is_err());
        assert!(policy
            .authorize_robots("https://elsewhere.test/robots.txt", None)
            .is_err());
        let denied = policy
            .authorize_robots("https://elsewhere.test/robots.txt", None)
            .unwrap_err();
        assert_eq!(denied.code, "WEB_HOST_DENIED");
    }

    #[test]
    fn legacy_rows_become_only_saved_targets_and_invalid_policy_fails_whole() {
        let bytes = br#"{"entries":[{"scheme":"https","host":"example.com","port":"","path":"/docs","raw":"https://www.example.com/"}]}"#;
        let p = Policy::parse(bytes, DEFAULT_MAX_RULES).unwrap();
        assert!(p.authorize("https://example.com/docs", None).is_ok());
        assert!(p.authorize("https://example.com/docs/child", None).is_err());
        assert!(p.authorize("https://www.example.com/", None).is_err());
        assert!(p.authorize("https://example.com/docs", Some("other")).is_err());
        let mut value = serde_json::to_value(&p).unwrap();
        value["rules"][0]["pattern"] = serde_json::json!("https://example.com/docs/*");
        let wildcard = Policy::parse(&serde_json::to_vec(&value).unwrap(), DEFAULT_MAX_RULES).unwrap();
        assert_eq!(wildcard.rules[0].start_urls(), vec!["https://example.com/docs/"]);
        assert!(wildcard.rules[0].permits(&canonical_url(&wildcard.rules[0].start_urls()[0]).unwrap()));
        assert!(Rule::new("https://*.example.com/docs/*", "docs", &[])
            .unwrap()
            .start_urls()
            .is_empty());
        value["rules"][0]["seeds"] = serde_json::json!(["https://other.test/"]);
        assert!(Policy::parse(&serde_json::to_vec(&value).unwrap(), DEFAULT_MAX_RULES).is_err());
        for bad in [
            br#"{}"#.as_slice(),
            br#"{"version":9,"rules":[]}"#,
            br#"{"entries":[{}]}"#,
            br#"{"version":1,"rules":[],"typo":true}"#,
        ] {
            assert!(Policy::parse(bad, DEFAULT_MAX_RULES).is_err());
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("web_allowlist.json");
        assert!(Policy::load(&path, DEFAULT_MAX_RULES).is_err());
        std::fs::write(&path, vec![b' '; max_policy_bytes(DEFAULT_MAX_RULES) as usize + 1]).unwrap();
        assert!(Policy::load(&path, DEFAULT_MAX_RULES).is_err());
    }

    #[test]
    fn the_configured_rule_cap_bounds_the_policy_and_scales_its_byte_cap() {
        assert_eq!(max_policy_bytes(1), 65_536);
        assert_eq!(max_policy_bytes(16), 65_536);
        assert_eq!(max_policy_bytes(64), 262_144);
        assert_eq!(max_policy_bytes(DEFAULT_MAX_RULES), 1_048_576);
        assert_eq!(max_policy_bytes(100), 409_600);
        assert_eq!(max_policy_bytes(MAX_RULES_CEILING), 1_048_576);
        let mut policy = Policy::empty();
        for i in 0..3 {
            policy
                .rules
                .push(Rule::new(&format!("https://site{i}.example/*"), "docs", &[]).unwrap());
        }
        let bytes = serde_json::to_vec(&policy).unwrap();
        assert_eq!(Policy::parse(&bytes, 3).unwrap().rules.len(), 3);
        let over = Policy::parse(&bytes, 2).unwrap_err();
        assert_eq!(over.code, "WEB_POLICY_INVALID");
        assert!(over.message.contains("web.max_rules is 2"), "{}", over.message);
        let rows: Vec<_> = (0..3)
            .map(|i| serde_json::json!({"scheme":"https","host":format!("site{i}.example"),"port":"","path":"/","raw":""}))
            .collect();
        let legacy = serde_json::to_vec(&rows).unwrap();
        assert_eq!(Policy::parse(&legacy, 3).unwrap().rules.len(), 3);
        assert!(Policy::parse(&legacy, 2).unwrap_err().message.contains("web.max_rules"));
        // The byte cap follows the configured rule count above its 64 KiB floor.
        let padded = [bytes.as_slice(), &vec![b' '; 70_000]].concat();
        assert!(Policy::parse(&padded, 3).is_err());
        assert_eq!(Policy::parse(&padded, DEFAULT_MAX_RULES).unwrap().rules.len(), 3);
    }

    #[test]
    fn a_browser_request_gets_the_block_lists_answer_and_ambiguity_is_refused_only_on_a_blocked_host() {
        let mut policy = Policy::empty();
        policy.mode = Mode::Denylist;
        policy
            .blocked
            .push(Policy::block_rule("https://docs.example.org/private/*").unwrap());
        // Parity: whatever the canonicalizer accepts gets exactly `blocks`.
        for url in [
            "https://docs.example.org/private/a?x=1",
            "http://docs.example.org/private/", // DevSkim: ignore DS137138 because a rule must cover both schemes
            "https://docs.example.org/public/a",
            "https://docs.example.org/privateer",
            "https://other.example.org/private/a",
            "https://docs.example.org:8443/private/a",
        ] {
            assert_eq!(
                policy.blocks_request(url),
                policy.blocks(&canonical_url(url).unwrap()),
                "{url}"
            );
        }
        assert!(policy.blocks_request("https://docs.example.org/private/a#frag"));
        assert!(!policy.blocks_request("https://docs.example.org/public/a"));
        // Spellings the canonicalizer will not judge: refused where a rule
        // names the host, since they could be the covered path renamed.
        let long = format!("https://docs.example.org/public/{}", "a".repeat(MAX_URL_BYTES));
        for url in [
            "https://docs.example.org/public%2Fprivate/a",
            "https://docs.example.org/a%20b",
            "https://docs.example.org/public/a?glob=*",
            long.as_str(),
        ] {
            assert!(canonical_url(url).is_err() && policy.blocks_request(url), "{url}");
            // The same spelling on a host no rule names is ordinary browsing.
            let elsewhere = url.replace("docs.example.org", "cdn.example.net");
            assert!(!policy.blocks_request(&elsewhere), "{elsewhere}");
        }
        // Spellings the canonicalizer accepts but a server resolves to the
        // covered path: escaped unreserved characters (RFC 3986 6.2.2.2) and
        // doubled slashes (nginx and Apache merge them by default).
        for url in [
            "https://docs.example.org/priv%61te/a",
            "https://docs.example.org/%70%72%69%76%61%74%65/a",
            "https://docs.example.org//private/a",
            "https://docs.example.org///private//a",
            "http://docs.example.org//priv%61te/", // DevSkim: ignore DS137138 because a rule must cover both schemes
            // Path parameters, which servlet containers drop before mapping.
            "https://docs.example.org/private;jsessionid=1/a",
            "https://docs.example.org/private/a;v=2",
            "https://docs.example.org/;x/private/a",
            "https://docs.example.org/priv%61te;x//a",
        ] {
            assert!(canonical_url(url).is_ok(), "{url}");
            assert!(policy.blocks(&canonical_url(url).unwrap()), "{url}");
            assert!(policy.blocks_request(url), "{url}");
        }
        // Reserved escapes keep their meaning, and other paths stay open.
        for url in [
            "https://docs.example.org/private%3Fa",
            "https://docs.example.org//public/private/a",
            "https://docs.example.org/priv%61teer",
        ] {
            assert!(!policy.blocks(&canonical_url(url).unwrap()), "{url}");
        }
        // A rule written with escapes covers the plain spelling too.
        let mut escaped = Policy::empty();
        escaped.mode = Mode::Denylist;
        escaped
            .blocked
            .push(Policy::block_rule("https://docs.example.org/%70rivate/*").unwrap());
        assert!(escaped.blocks(&canonical_url("https://docs.example.org/private/a").unwrap()));
        // Chrome keeps a trailing dot (`docs.example.org.`), the grant check drops
        // it, and the canonicalizer refuses it: the fallback must still see the
        // blocked host, on any path, and leave hosts no rule names alone.
        for url in [
            "https://docs.example.org./private/a",
            "https://docs.example.org../private/a",
            "https://docs.example.org./public/a",
        ] {
            assert!(canonical_url(url).is_err() && policy.blocks_request(url), "{url}");
        }
        assert!(!policy.blocks_request("https://cdn.example.net./private/a"));
        // Another port is another origin; no URL at all is refused.
        assert!(!policy.blocks_request("https://docs.example.org:8443/a%20b"));
        assert!(policy.blocks_request("not a url"));
        assert!(!Policy::empty().blocks_request("https://docs.example.org/a%20b"));
    }

    #[test]
    fn denylist_reads_unblocked_public_urls_and_blocks_win_in_both_modes() {
        let mut policy = Policy::empty();
        policy
            .rules
            .push(Rule::new("https://docs.example.org/*", "docs", &[]).unwrap());
        assert!(!policy.refuses_all() && Policy::empty().refuses_all());
        // The allowlist is unchanged by the new fields.
        assert!(policy.authorize("https://docs.example.org/a", None).is_ok());
        assert_eq!(
            policy.authorize("https://news.example.net/", None).unwrap_err().code,
            "WEB_HOST_DENIED"
        );
        policy.mode = Mode::Denylist;
        assert!(!Policy {
            mode: Mode::Denylist,
            ..Policy::empty()
        }
        .refuses_all());
        assert!(policy.authorize("https://news.example.net/story?id=1", None).is_ok());
        // A named group still narrows to its allow rules.
        assert!(policy.authorize("https://docs.example.org/a", Some("docs")).is_ok());
        assert_eq!(
            policy
                .authorize("https://news.example.net/", Some("docs"))
                .unwrap_err()
                .code,
            "WEB_HOST_DENIED"
        );
        // Private, local and metadata hosts stay refused before any policy check.
        for raw in [
            "http://127.0.0.1/",
            "http://192.168.1.10/",
            "http://localhost/",
            "http://metadata.goog/",
        ] {
            assert_eq!(
                policy.authorize(raw, None).unwrap_err().code,
                "WEB_SSRF_DENIED",
                "{raw}"
            );
        }
        // A blocked HTTPS pattern also covers HTTP, and wins over an allow rule.
        policy
            .blocked
            .push(Policy::block_rule("https://*.example.net/*").unwrap());
        policy
            .blocked
            .push(Policy::block_rule("https://docs.example.org/private/*").unwrap());
        for raw in [
            "https://news.example.net/",
            "http://news.example.net/x",
            "https://docs.example.org/private/k",
        ] {
            assert_eq!(policy.authorize(raw, None).unwrap_err().code, "WEB_BLOCKED", "{raw}");
        }
        assert!(
            policy.authorize("https://example.net/", None).is_ok(),
            "a subdomain block excludes the apex"
        );
        assert!(policy
            .authorize_robots("https://other.example.com/robots.txt", None)
            .is_ok());
        assert!(policy
            .authorize_robots("https://news.example.net/robots.txt", None)
            .is_err());
        policy.mode = Mode::Allowlist;
        assert_eq!(
            policy
                .authorize("https://docs.example.org/private/k", None)
                .unwrap_err()
                .code,
            "WEB_BLOCKED",
            "kept blocks still apply after returning to the allowlist"
        );
        assert!(policy.authorize("https://docs.example.org/public", None).is_ok());
    }

    #[test]
    fn a_granted_url_is_exact_ungrouped_blockable_and_never_serialized() {
        let mut policy = Policy {
            rules: vec![Rule::new("https://docs.example.org/*", "docs", &[]).unwrap()],
            blocked: vec![Policy::block_rule("https://blocked.example.net/*").unwrap()],
            ..Policy::empty()
        };
        let before = serde_json::to_string(&policy).unwrap();
        policy.granted = std::sync::Arc::new(
            [
                "https://news.example.net/story?id=1",
                "https://blocked.example.net/page",
            ]
            .map(String::from)
            .into(),
        );
        assert!(policy.authorize("https://news.example.net/story?id=1", None).is_ok());
        // Exact: no other path, query or scheme on that host, and no group.
        let other_scheme = "http://news.example.net/story?id=1"; // DevSkim: ignore DS137138 because this URL is only parsed and refused, never contacted.
        for other in [
            "https://news.example.net/story?id=2",
            "https://news.example.net/story",
            "https://news.example.net/",
            other_scheme,
        ] {
            assert_eq!(
                policy.authorize(other, None).unwrap_err().code,
                "WEB_HOST_DENIED",
                "{other}"
            );
        }
        assert_eq!(
            policy
                .authorize("https://news.example.net/story?id=1", Some("docs"))
                .unwrap_err()
                .code,
            "WEB_HOST_DENIED"
        );
        // A blocked rule wins over a grant.
        assert_eq!(
            policy
                .authorize("https://blocked.example.net/page", None)
                .unwrap_err()
                .code,
            "WEB_BLOCKED"
        );
        // A private spelling is refused before any grant is consulted.
        policy.granted = std::sync::Arc::new(["http://127.0.0.1/".to_string()].into());
        assert!(policy.authorize("http://127.0.0.1/", None).is_err()); // DevSkim: ignore DS162092 because this asserts a loopback URL is refused.
                                                                       // Grants never reach the file, and an empty allowlist still refuses all.
        assert_eq!(serde_json::to_string(&policy).unwrap(), before);
        let empty = Policy {
            granted: policy.granted.clone(),
            ..Policy::empty()
        };
        assert!(empty.refuses_all());
    }

    #[test]
    fn a_grant_permits_nothing_once_the_allowlist_is_empty() {
        let listed = "https://news.example.net/story";
        let target = canonical_url(listed).unwrap();
        let mut policy = Policy {
            rules: vec![Rule::new("https://docs.example.org/*", "docs", &[]).unwrap()],
            granted: std::sync::Arc::new([listed.to_string()].into()),
            ..Policy::empty()
        };
        assert!(policy.permits(&target, None) && policy.read_by_search_grant(&target));
        policy.rules.clear();
        assert!(!policy.permits(&target, None));
        assert!(!policy.read_by_search_grant(&target));
        assert_eq!(policy.authorize(listed, None).unwrap_err().code, "WEB_HOST_DENIED");
    }

    #[test]
    fn an_escaped_dot_in_a_query_stays_blocked() {
        let mut policy = Policy::empty();
        policy.mode = Mode::Denylist;
        policy
            .blocked
            .push(Policy::block_rule("https://docs.example.org/export?file=report.csv").unwrap());
        for url in [
            "https://docs.example.org/export?file=report%2Ecsv",
            "https://docs.example.org/export?file=report%2ecsv",
        ] {
            assert_eq!(policy.authorize(url, None).unwrap_err().code, "WEB_BLOCKED", "{url}");
            assert!(policy.blocks_request(url), "{url}");
        }
        assert!(policy
            .authorize("https://docs.example.org/export?file=report%2Etxt", None)
            .is_ok());
    }

    #[test]
    fn mode_and_blocked_rules_round_trip_and_an_allowlist_file_is_unchanged() {
        let mut policy = Policy::empty();
        policy
            .rules
            .push(Rule::new("https://docs.example.org/*", "docs", &[]).unwrap());
        let allow = serde_json::to_string(&policy).unwrap();
        assert!(!allow.contains("mode") && !allow.contains("blocked"), "{allow}");
        assert_eq!(Policy::parse(allow.as_bytes(), 8).unwrap().mode, Mode::Allowlist);
        policy.mode = Mode::Denylist;
        policy
            .blocked
            .push(Policy::block_rule("https://*.example.net/*").unwrap());
        let deny = serde_json::to_vec(&policy).unwrap();
        let back = Policy::parse(&deny, 8).unwrap();
        assert_eq!((back.mode, back.blocked.len()), (Mode::Denylist, 1));
        // A blocked rule must carry the blocked group, no seeds, and fit the cap.
        let mut value: serde_json::Value = serde_json::from_slice(&deny).unwrap();
        value["blocked"][0]["group"] = "docs".into();
        assert!(Policy::parse(&serde_json::to_vec(&value).unwrap(), 8).is_err());
        let mut value: serde_json::Value = serde_json::from_slice(&deny).unwrap();
        value["mode"] = "open".into();
        assert!(Policy::parse(&serde_json::to_vec(&value).unwrap(), 8).is_err());
        policy
            .blocked
            .push(Policy::block_rule("https://example.net/*").unwrap());
        let two = serde_json::to_vec(&policy).unwrap();
        assert!(Policy::parse(&two, 1)
            .unwrap_err()
            .message
            .contains("web.max_rules is 1"));
    }
}
