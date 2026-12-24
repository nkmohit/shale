//! Semantic versions and their order.

use std::cmp::Ordering;
use std::fmt;

use serde::{Deserialize, Serialize};

use super::UpdateError;

// ---------------------------------------------------------------------------
// SemVer 2.0.0 parser and ordering
// ---------------------------------------------------------------------------

/// Semantic version (`MAJOR.MINOR.PATCH[-PRERELEASE]`) with SemVer 2.0.0 ordering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl SemVer {
    /// Parses a version string or Git release tag (optional leading `v`/`V`,
    /// optional `-prerelease`, optional ignored `+build` metadata).
    ///
    /// # Errors
    /// Returns [`UpdateError::InvalidVersion`] for malformed version strings.
    pub fn parse_tag(raw: &str) -> Result<Self, UpdateError> {
        let trimmed = raw.trim();
        let without_v = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);

        if without_v.is_empty() {
            return Err(UpdateError::InvalidVersion(
                "empty version string".to_owned(),
            ));
        }

        // Strip optional `+build` metadata (validated, ignored for precedence).
        let main_and_pre = match without_v.split_once('+') {
            Some((head, build)) => {
                if !is_valid_build_metadata(build) {
                    return Err(UpdateError::InvalidVersion(format!(
                        "invalid build metadata in `{trimmed}`"
                    )));
                }
                head
            }
            None => without_v,
        };

        let (core, pre) = match main_and_pre.split_once('-') {
            Some((core, pre_str)) => {
                if !is_valid_prerelease(pre_str) {
                    return Err(UpdateError::InvalidVersion(format!(
                        "invalid pre-release identifier in `{trimmed}`"
                    )));
                }
                (core, Some(pre_str.to_owned()))
            }
            None => (main_and_pre, None),
        };

        let mut parts = core.split('.');
        let major_str = parts
            .next()
            .ok_or_else(|| UpdateError::InvalidVersion(format!("missing major in `{trimmed}`")))?;
        let minor_str = parts
            .next()
            .ok_or_else(|| UpdateError::InvalidVersion(format!("missing minor in `{trimmed}`")))?;
        let patch_str = parts
            .next()
            .ok_or_else(|| UpdateError::InvalidVersion(format!("missing patch in `{trimmed}`")))?;
        if parts.next().is_some() {
            return Err(UpdateError::InvalidVersion(format!(
                "too many numeric components in `{trimmed}`"
            )));
        }

        let major = parse_semver_num(major_str, trimmed)?;
        let minor = parse_semver_num(minor_str, trimmed)?;
        let patch = parse_semver_num(patch_str, trimmed)?;

        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

fn parse_semver_num(part: &str, full: &str) -> Result<u64, UpdateError> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(UpdateError::InvalidVersion(format!(
            "non-numeric version component `{part}` in `{full}`"
        )));
    }
    if part.len() > 1 && part.starts_with('0') {
        return Err(UpdateError::InvalidVersion(format!(
            "leading zero in version component `{part}` in `{full}`"
        )));
    }
    part.parse::<u64>()
        .map_err(|_| UpdateError::InvalidVersion(format!("version component overflow in `{full}`")))
}

fn is_valid_prerelease(pre: &str) -> bool {
    if pre.is_empty() {
        return false;
    }
    pre.split('.').all(|ident| {
        if ident.is_empty() {
            return false;
        }
        let valid_chars = ident
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !valid_chars {
            return false;
        }
        // Numeric pre-release identifiers must not include leading zeros.
        let all_digits = ident.bytes().all(|b| b.is_ascii_digit());
        !(all_digits && ident.len() > 1 && ident.starts_with('0'))
    })
}

fn is_valid_build_metadata(build: &str) -> bool {
    !build.is_empty()
        && build.split('.').all(|ident| {
            !ident.is_empty()
                && ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.pre {
            Some(pre) => write!(f, "{}.{}.{}-{pre}", self.major, self.minor, self.patch),
            None => write!(f, "{}.{}.{}", self.major, self.minor, self.patch),
        }
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| compare_prerelease(self.pre.as_deref(), other.pre.as_deref()))
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_prerelease(a: Option<&str>, b: Option<&str>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        // Stable release always sorts higher than pre-release of the same version.
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(lhs), Some(rhs)) => {
            let mut l_iter = lhs.split('.');
            let mut r_iter = rhs.split('.');
            loop {
                match (l_iter.next(), r_iter.next()) {
                    (None, None) => return Ordering::Equal,
                    (None, Some(_)) => return Ordering::Less,
                    (Some(_), None) => return Ordering::Greater,
                    (Some(li), Some(ri)) => {
                        let ord = compare_pre_ident(li, ri);
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                }
            }
        }
    }
}

fn compare_pre_ident(a: &str, b: &str) -> Ordering {
    let a_num = !a.is_empty() && a.bytes().all(|c| c.is_ascii_digit());
    let b_num = !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit());
    match (a_num, b_num) {
        (true, true) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
        // SemVer 2.0.0 §11.4.3: numeric identifiers always have lower precedence.
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => a.cmp(b),
    }
}
