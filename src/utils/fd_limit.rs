// Copyright 2025 Lablup Inc. and Jeongkyu Shin
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The process's open-file limit, and how many remote connections fit in it
//! (issue #576).

/// Descriptors kept free for stdio, the terminal, logs, the energy WAL, and DNS.
pub const FD_HEADROOM: u64 = 64;

/// Fewest concurrent scrapes, however low the limit is.
const MIN_CONCURRENT_SCRAPES: usize = 8;

/// Soft limit asked for when the hard limit allows it. macOS rejects values
/// above its per-process maximum even when the hard limit is unlimited.
#[cfg(all(unix, target_os = "macos"))]
const SOFT_LIMIT_TARGET: libc::rlim_t = 10_240;
#[cfg(all(unix, not(target_os = "macos")))]
const SOFT_LIMIT_TARGET: libc::rlim_t = 65_536;

/// Raise the RLIMIT_NOFILE soft limit toward the hard limit and return the
/// soft limit now in effect. `None` on platforms without the limit (Windows).
///
/// The limit is never lowered, and child processes inherit it.
#[cfg(unix)]
pub fn raise_nofile_soft_limit() -> Option<u64> {
    let mut limit = nofile_limit()?;
    let target = limit.rlim_max.min(SOFT_LIMIT_TARGET);
    if target > limit.rlim_cur {
        let raised = libc::rlimit {
            rlim_cur: target,
            rlim_max: limit.rlim_max,
        };
        // SAFETY: `raised` is a valid `rlimit` that outlives the call.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } == 0 {
            limit = nofile_limit()?;
        }
    }
    // `rlim_t` is narrower than 64 bits on some targets.
    #[allow(clippy::unnecessary_cast)]
    Some(limit.rlim_cur as u64)
}

/// Raise the RLIMIT_NOFILE soft limit toward the hard limit and return the
/// soft limit now in effect. `None` on platforms without the limit (Windows).
#[cfg(not(unix))]
pub fn raise_nofile_soft_limit() -> Option<u64> {
    None
}

#[cfg(unix)]
fn nofile_limit() -> Option<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid `rlimit` that `getrlimit` may write to.
    (unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0).then_some(limit)
}

/// Whether `connections` open at once, plus [`FD_HEADROOM`], fit in the limit.
pub(crate) fn fits_nofile_limit(soft_limit: Option<u64>, connections: usize) -> bool {
    soft_limit.is_none_or(|soft| (connections as u64).saturating_add(FD_HEADROOM) <= soft)
}

/// How the HTTP scrape client uses connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrapeConnections {
    /// Keep one idle connection per host between refreshes.
    pub keep_idle: bool,
    /// Most hosts contacted at the same time.
    pub max_concurrent: usize,
}

/// Fit scraping up to `hosts` hosts into `soft_limit`. Connections are closed
/// after use when an idle one per host does not fit, and never more hosts are
/// contacted at once than descriptors are free.
pub fn scrape_connections(
    soft_limit: Option<u64>,
    hosts: usize,
    max_concurrent: usize,
) -> ScrapeConnections {
    let available = soft_limit.map_or(usize::MAX, |soft| {
        usize::try_from(soft.saturating_sub(FD_HEADROOM)).unwrap_or(usize::MAX)
    });
    ScrapeConnections {
        keep_idle: fits_nofile_limit(soft_limit, hosts),
        max_concurrent: max_concurrent.min(available.max(MIN_CONCURRENT_SCRAPES)),
    }
}

/// Why `targets` SSH sessions, which stay open, do not fit in `soft_limit`.
pub fn ssh_limit_error(soft_limit: Option<u64>, targets: usize) -> Option<String> {
    let soft = soft_limit.filter(|_| !fits_nofile_limit(soft_limit, targets))?;
    Some(format!(
        "{targets} SSH targets need {} open files, but the limit of this process is {soft}. \
         Raise it with `ulimit -n`, or use fewer targets",
        (targets as u64).saturating_add(FD_HEADROOM)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn raising_reports_the_limit_in_effect_and_never_lowers_it() {
        let before = nofile_limit().unwrap().rlim_cur;
        let raised = raise_nofile_soft_limit().unwrap();
        let after = nofile_limit().unwrap().rlim_cur;
        #[allow(clippy::unnecessary_cast)]
        let (before, after) = (before as u64, after as u64);
        assert_eq!(raised, after);
        assert!(raised >= before, "{raised} < {before}");
    }

    #[test]
    fn scraping_is_unchanged_while_every_host_fits() {
        let normal = ScrapeConnections {
            keep_idle: true,
            max_concurrent: 128,
        };
        assert_eq!(scrape_connections(None, 1000, 128), normal);
        assert_eq!(scrape_connections(Some(1064), 1000, 128), normal);
    }

    #[test]
    fn concurrency_stays_within_the_free_descriptors_even_when_hosts_fit() {
        let connections = scrape_connections(Some(100), 10, 128);
        assert!(connections.keep_idle);
        assert_eq!(connections.max_concurrent, 36);
    }

    #[test]
    fn scraping_closes_connections_and_caps_concurrency_over_the_limit() {
        let capped = |max_concurrent| ScrapeConnections {
            keep_idle: false,
            max_concurrent,
        };
        assert_eq!(scrape_connections(Some(1063), 1000, 128), capped(128));
        assert_eq!(scrape_connections(Some(256), 300, 500), capped(192));
        assert_eq!(scrape_connections(Some(100), 300, 128), capped(36));
        assert_eq!(scrape_connections(Some(10), 300, 128), capped(8));
        assert_eq!(scrape_connections(Some(10), 300, 1), capped(1));
    }

    #[test]
    fn ssh_targets_over_the_limit_are_refused_with_both_numbers() {
        assert_eq!(ssh_limit_error(None, 1000), None);
        assert_eq!(ssh_limit_error(Some(256), 192), None);
        let error = ssh_limit_error(Some(256), 193).unwrap();
        for part in ["193 SSH targets", "257", "256", "ulimit -n"] {
            assert!(error.contains(part), "{error}");
        }
    }
}
