//! `rust_cargo` action `cached_crates`: lists Anvil's offline Cargo registry cache.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anvil_core::InstallLayout;
use serde::Serialize;

use super::report::is_false;

/// Maximum cached crates returned by default (`verbose: true` returns all). An unfiltered listing
/// over this returns only the total: an alphabetical slice answers nothing.
const MAX_CACHED_CRATES: usize = 100;

#[derive(Debug, Clone, Serialize)]
pub struct CachedCrate {
    pub name: String,
    pub versions: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CachedCratesReport {
    pub ok: bool,
    pub summary: String,
    pub cache_dir: PathBuf,
    pub total: usize,
    #[serde(skip_serializing_if = "is_false")]
    pub truncated: bool,
    pub crates: Vec<CachedCrate>,
}

/// Split a Cargo cache stem such as `windows-sys-0.60.2` or `clap-4.5.32-rc.1`
/// into `(crate_name, semver_version)`.
fn split_crate_name_version(stem: &str) -> Option<(&str, &str)> {
    let bytes = stem.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'-' || idx == 0 {
            continue;
        }
        let ver = &stem[idx + 1..];
        if looks_like_semver(ver) {
            return Some((&stem[..idx], ver));
        }
    }
    None
}

fn semver_sort_key(v: &str) -> (u64, u64, u64, bool, &str) {
    let (core, rest) = match v.find(['-', '+']) {
        Some(i) => (&v[..i], &v[i..]),
        None => (v, ""),
    };
    let mut parts = core.split('.');
    let maj = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let min = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let pat = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    // Stable releases sort after pre-releases of the same major.minor.patch.
    let is_stable = !rest.starts_with('-');
    (maj, min, pat, is_stable, rest)
}

fn looks_like_semver(s: &str) -> bool {
    let core = s.split(['-', '+']).next().unwrap_or("");
    let mut parts = core.split('.');
    let Some(maj) = parts.next() else { return false };
    let Some(min) = parts.next() else { return false };
    let Some(pat) = parts.next() else { return false };
    parts.next().is_none()
        && !maj.is_empty()
        && !min.is_empty()
        && !pat.is_empty()
        && maj.bytes().all(|b| b.is_ascii_digit())
        && min.bytes().all(|b| b.is_ascii_digit())
        && pat.bytes().all(|b| b.is_ascii_digit())
}

/// List crates available in Anvil's offline Cargo cache (`ANVIL_HOME\cargo-home\registry`),
/// optionally filtered by case-insensitive crate name substring.
pub fn list_cached_crates(layout: &InstallLayout, filter: Option<&str>, verbose: bool) -> CachedCratesReport {
    let registry_dir = layout.cargo_home().join("registry");
    let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (subdir, expect_crate_file) in [("cache", true), ("src", false)] {
        let base = registry_dir.join(subdir);
        let Ok(index_dirs) = std::fs::read_dir(&base) else {
            continue;
        };
        for idx_entry in index_dirs.flatten() {
            if !idx_entry.path().is_dir() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(idx_entry.path()) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let fname = entry.file_name();
                let Some(fname) = fname.to_str() else { continue };
                let stem = if expect_crate_file {
                    if !path.is_file() {
                        continue;
                    }
                    let Some(s) = fname.strip_suffix(".crate") else {
                        continue;
                    };
                    s
                } else {
                    if !path.is_dir() {
                        continue;
                    }
                    fname
                };
                if let Some((name, ver)) = split_crate_name_version(stem) {
                    let versions = by_name.entry(name.to_string()).or_default();
                    let ver = ver.to_string();
                    if !versions.contains(&ver) {
                        versions.push(ver);
                    }
                }
            }
        }
    }

    let query = filter.map(|f| f.trim().to_ascii_lowercase()).filter(|f| !f.is_empty());
    let mut matched: Vec<(u8, CachedCrate)> = by_name
        .into_iter()
        .filter_map(|(name, mut versions)| {
            versions.sort_by(|a, b| semver_sort_key(a).cmp(&semver_sort_key(b)).then_with(|| a.cmp(b)));
            let rank = match &query {
                None => 0,
                Some(q) => {
                    let low = name.to_ascii_lowercase();
                    if low == *q {
                        0
                    } else if low.starts_with(q) {
                        1
                    } else if low.contains(q) {
                        2
                    } else {
                        return None;
                    }
                }
            };
            Some((rank, CachedCrate { name, versions }))
        })
        .collect();
    matched.sort_by(|(ra, a), (rb, b)| ra.cmp(rb).then_with(|| a.name.cmp(&b.name)));

    let total = matched.len();
    let truncated = !verbose && total > MAX_CACHED_CRATES;
    let limit = match (truncated, &query) {
        (false, _) => total,
        (true, Some(_)) => MAX_CACHED_CRATES,
        (true, None) => 0,
    };
    let crates: Vec<CachedCrate> = matched.into_iter().take(limit).map(|(_, c)| c).collect();

    let mut summary = match (&query, total) {
        (Some(q), 0) => format!("no cached crates matching '{q}' in {}", registry_dir.display()),
        (Some(q), n) => format!("{n} cached crate(s) matching '{q}'"),
        (None, 0) => format!("offline crate cache is empty ({})", registry_dir.display()),
        (None, n) => format!("{n} cached crate(s) in Anvil offline cache"),
    };
    if truncated {
        summary.push_str(match query {
            Some(_) => " (best matches listed; narrow `package`, or `verbose: true` for all)",
            None => " (pass `package` to search by name, or `verbose: true` for all)",
        });
    }

    CachedCratesReport {
        ok: true,
        summary,
        cache_dir: registry_dir,
        total,
        truncated,
        crates,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_cached_crates_parses_semver_ranks_matches_and_dedups() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(tmp.path().join("anvil"));
        let cache = layout
            .cargo_home()
            .join("registry")
            .join("cache")
            .join("index.crates.io-abc");
        let src = layout
            .cargo_home()
            .join("registry")
            .join("src")
            .join("index.crates.io-abc");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        for f in [
            "serde-1.0.219.crate",
            "serde_json-1.0.140.crate",
            "my-serde-helper-0.2.0-rc.1.crate",
            "windows-sys-0.59.0.crate",
            "windows-sys-0.60.2.crate",
            "windows-sys-0.9.0.crate",
        ] {
            std::fs::write(cache.join(f), b"").unwrap();
        }
        // Duplicate version in src/ must be deduplicated.
        std::fs::create_dir_all(src.join("serde-1.0.219")).unwrap();
        std::fs::create_dir_all(src.join("tokio-1.44.0")).unwrap();

        let all = list_cached_crates(&layout, None, false);
        assert!(all.ok);
        assert_eq!(all.total, 5, "{all:?}");
        let win = all.crates.iter().find(|c| c.name == "windows-sys").unwrap();
        assert_eq!(win.versions, vec!["0.9.0", "0.59.0", "0.60.2"]);

        let filtered = list_cached_crates(&layout, Some("serde"), false);
        let names: Vec<&str> = filtered.crates.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["serde", "serde_json", "my-serde-helper"]);
        assert_eq!(filtered.crates[2].versions, vec!["0.2.0-rc.1"]);

        // Big cache: no alphabetical slice without a filter, only the total and how to search.
        for i in 0..MAX_CACHED_CRATES {
            std::fs::write(cache.join(format!("bulk{i}-1.0.0.crate")), b"").unwrap();
        }
        let big = list_cached_crates(&layout, None, false);
        assert!(big.truncated && big.crates.is_empty(), "{big:?}");
        assert_eq!(big.total, MAX_CACHED_CRATES + 5);
        assert!(big.summary.contains("`package`"), "{}", big.summary);
        let all = list_cached_crates(&layout, None, true);
        assert!(!all.truncated);
        assert_eq!(all.crates.len(), all.total);
        std::fs::write(cache.join("my-bulk-1.0.0.crate"), b"").unwrap();
        let many = list_cached_crates(&layout, Some("bulk"), false);
        assert!(many.truncated, "{many:?}");
        assert_eq!(
            (many.total, many.crates.len()),
            (MAX_CACHED_CRATES + 1, MAX_CACHED_CRATES)
        );
    }
}
