//! Netscape cookies.txt parser and minimal cookie jar for iCloud web sessions.
//! Never logs or prints cookie values in error messages.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredCookie {
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub expires: Option<i64>,
    pub name: String,
    pub value: String,
}

/// Parse a Netscape `cookies.txt` file, keeping only Apple / iCloud cookies.
pub fn parse_netscape_file(path: &Path) -> Result<Vec<StoredCookie>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read cookies file {}", path.display()))?;
    parse_netscape_str(&raw)
}

pub fn parse_netscape_str(raw: &str) -> Result<Vec<StoredCookie>> {
    let mut cookies = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Standard Netscape comment, except `#HttpOnly_` prefix used by curl/browser extensions
        let effective = if let Some(rest) = trimmed.strip_prefix("#HttpOnly_") {
            rest
        } else if trimmed.starts_with('#') {
            continue;
        } else {
            trimmed
        };

        let parts: Vec<&str> = effective.split('\t').collect();
        if parts.len() < 7 {
            continue;
        }
        let domain = parts[0].trim().to_ascii_lowercase();
        if !is_icloud_domain(&domain) {
            continue;
        }
        let path = parts[2].trim().to_string();
        let secure = parts[3].trim().eq_ignore_ascii_case("TRUE");
        let expires = parts[4].trim().parse::<i64>().ok().filter(|&v| v > 0);
        let name = parts[5].trim().to_string();
        let value = parts[6].to_string();
        if name.is_empty() {
            continue;
        }
        cookies.push(StoredCookie {
            domain,
            path,
            secure,
            expires,
            name,
            value,
        });
    }

    if cookies.is_empty() {
        bail!(
            "no icloud.com / apple.com cookies found in file; sign in at https://www.icloud.com/notes first"
        );
    }
    Ok(cookies)
}

pub fn is_icloud_domain(domain: &str) -> bool {
    let d = domain.trim_start_matches('.').to_ascii_lowercase();
    d == "icloud.com" || d.ends_with(".icloud.com") || d == "apple.com" || d.ends_with(".apple.com")
}

/// Build an HTTP `Cookie` request header for a target host.
pub fn cookie_header_for_host(cookies: &[StoredCookie], host: &str) -> String {
    let host_lc = host.to_ascii_lowercase();
    let mut dedup: BTreeMap<&str, &str> = BTreeMap::new();
    for c in cookies {
        let cd = c.domain.trim_start_matches('.');
        if host_lc == cd
            || host_lc.ends_with(&format!(".{cd}"))
            || host_lc == "127.0.0.1"
            || host_lc == "localhost"
        {
            dedup.insert(c.name.as_str(), c.value.as_str());
        }
    }
    dedup
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Apply `Set-Cookie` header values returned by iCloud to rotate/refresh cookies in place.
pub fn apply_set_cookies(cookies: &mut Vec<StoredCookie>, set_cookie_headers: &[String]) -> usize {
    let mut updated = 0;
    for header in set_cookie_headers {
        let mut parts = header.split(';');
        let Some(first) = parts.next() else {
            continue;
        };
        let Some((name, value)) = first.split_once('=') else {
            continue;
        };
        let name = name.trim().to_string();
        let value = value.trim().to_string();
        if name.is_empty() {
            continue;
        }
        let mut domain = ".icloud.com".to_string();
        let mut path = "/".to_string();
        let mut secure = true;
        for attr in parts {
            let attr = attr.trim();
            if let Some((k, v)) = attr.split_once('=') {
                if k.eq_ignore_ascii_case("domain") {
                    domain = v.trim().to_ascii_lowercase();
                } else if k.eq_ignore_ascii_case("path") {
                    path = v.trim().to_string();
                }
            } else if attr.eq_ignore_ascii_case("secure") {
                secure = true;
            }
        }
        if let Some(existing) = cookies
            .iter_mut()
            .find(|c| c.name == name && c.domain == domain)
        {
            if existing.value != value {
                existing.value = value;
                updated += 1;
            }
        } else {
            cookies.push(StoredCookie {
                domain,
                path,
                secure,
                expires: None,
                name,
                value,
            });
            updated += 1;
        }
    }
    updated
}

/// Return true if the cookie list includes core iCloud web auth cookies.
pub fn has_webauth_cookie(cookies: &[StoredCookie]) -> bool {
    cookies.iter().any(|c| {
        c.name.starts_with("X-APPLE-WEBAUTH-TOKEN") || c.name.starts_with("X-APPLE-WEBAUTH-USER")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_netscape_and_filters_domains() {
        let raw = "\
# Netscape HTTP Cookie File
.example.com\tTRUE\t/\tTRUE\t1999999999\tOTHER\tignore
#HttpOnly_.icloud.com\tTRUE\t/\tTRUE\t1999999999\tX-APPLE-WEBAUTH-TOKEN\tfake-token
.icloud.com\tTRUE\t/\tTRUE\t1999999999\tX-APPLE-WEBAUTH-USER\tfake-user
";
        let cookies = parse_netscape_str(raw).unwrap();
        assert_eq!(cookies.len(), 2);
        assert!(has_webauth_cookie(&cookies));
        let hdr = cookie_header_for_host(&cookies, "setup.icloud.com");
        assert!(hdr.contains("X-APPLE-WEBAUTH-TOKEN=fake-token"));
        assert!(hdr.contains("X-APPLE-WEBAUTH-USER=fake-user"));
    }

    #[test]
    fn applies_rotated_set_cookie_headers() {
        let mut cookies = vec![StoredCookie {
            domain: ".icloud.com".into(),
            path: "/".into(),
            secure: true,
            expires: None,
            name: "X-APPLE-WEBAUTH-TOKEN".into(),
            value: "old".into(),
        }];
        let n = apply_set_cookies(
            &mut cookies,
            &["X-APPLE-WEBAUTH-TOKEN=new; Domain=.icloud.com; Path=/; Secure".into()],
        );
        assert_eq!(n, 1);
        assert_eq!(cookies[0].value, "new");
    }
}
