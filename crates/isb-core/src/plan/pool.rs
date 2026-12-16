//! Which storage pool an instance's root disk and volumes go on.

use std::sync::OnceLock;

use super::HostFacts;
use crate::error::{Error, Result};

/// The pool new plain sandboxes go on when it exists. Make it copy-on-write
/// (zfs or btrfs), so each sandbox shares its image instead of copying it.
/// Stacks, apps, builds and databases never pick it on their own.
pub const SANDBOX_POOL: &str = "isb-sandboxes";

/// The variable that names the pool `auto` picks for new root disks and new
/// volumes, ahead of `incus-zfs` and `default` (`isb serve --storage-pool`).
pub const STORAGE_POOL_ENV: &str = "ISB_STORAGE_POOL";

static STORAGE_POOL: OnceLock<Option<String>> = OnceLock::new();

/// Set the pool `auto` picks ([`STORAGE_POOL_ENV`]) for this process, once:
/// `isb serve --storage-pool`. Unset, [`storage_pool`] reads the variable.
pub fn set_storage_pool(pool: Option<String>) {
    let _ = STORAGE_POOL.set(pool);
}

/// The configured pool for new root disks and volumes, if any: `None`, an
/// empty value and `auto` all mean isb's own choice.
pub fn storage_pool() -> Option<String> {
    STORAGE_POOL
        .get()
        .cloned()
        .unwrap_or_else(|| std::env::var(STORAGE_POOL_ENV).ok())
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty() && p != "auto")
}

impl HostFacts {
    fn has_pool(&self, p: &str) -> bool {
        self.pools.iter().any(|x| x == p)
    }

    /// `auto`: [`HostFacts::prefer`] when it exists, then
    /// [`HostFacts::storage_pool`] (which must exist), then `incus-zfs`, else
    /// `default`, else the first pool.
    ///
    /// This is the pool for something new. A named volume that already
    /// exists is used on the pool it is on ([`crate::volume::pool_for`],
    /// [`crate::sandbox::relocate_volumes`]).
    pub fn pick_pool(&self, requested: Option<&str>) -> Result<String> {
        match requested {
            Some(p) if p != "auto" && !p.is_empty() => {
                if self.pools.is_empty() || self.has_pool(p) {
                    Ok(p.to_string())
                } else {
                    Err(Error::invalid(format!(
                        "storage pool {p:?} does not exist (have: {})",
                        self.pools.join(", ")
                    )))
                }
            }
            _ => {
                if let Some(p) = self.prefer.as_deref().filter(|p| self.has_pool(p)) {
                    return Ok(p.to_string());
                }
                if let Some(p) = &self.storage_pool {
                    if self.pools.is_empty() || self.has_pool(p) {
                        return Ok(p.clone());
                    }
                    return Err(Error::invalid(format!(
                        "storage pool {p:?} ({STORAGE_POOL_ENV}) does not exist (have: {})",
                        self.pools.join(", ")
                    )));
                }
                ["incus-zfs", "default"]
                    .into_iter()
                    .find(|c| self.has_pool(c))
                    .map(str::to_string)
                    .or_else(|| self.pools.first().cloned())
                    .ok_or_else(|| Error::invalid("no storage pools exist"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(pools: &[&str], prefer: Option<&str>) -> HostFacts {
        HostFacts {
            pools: pools.iter().map(|p| p.to_string()).collect(),
            prefer: prefer.map(str::to_string),
            ..HostFacts::default()
        }
    }

    #[test]
    fn the_storage_pool_setting_picks_new_roots_and_volumes() {
        let mut h = host(&["default", "incus-zfs", "fast"], None);
        assert_eq!(h.pick_pool(None).unwrap(), "incus-zfs");
        h.storage_pool = Some("default".into());
        assert_eq!(h.pick_pool(None).unwrap(), "default");
        assert_eq!(h.pick_pool(Some("auto")).unwrap(), "default");
        // An explicit pool still wins.
        assert_eq!(h.pick_pool(Some("fast")).unwrap(), "fast");
        // A plain sandbox keeps its own pool.
        h.prefer = Some("fast".into());
        assert_eq!(h.pick_pool(None).unwrap(), "fast");
        // A setting naming a pool that is not there is an error, not a fallback.
        let mut h = host(&["default"], None);
        h.storage_pool = Some("incus-zfs".into());
        let e = h.pick_pool(None).unwrap_err().to_string();
        assert!(e.contains("ISB_STORAGE_POOL"), "{e}");
    }

    #[test]
    fn a_plain_sandbox_prefers_the_sandbox_pool_only_when_it_exists() {
        let h = host(&["default", SANDBOX_POOL], Some(SANDBOX_POOL));
        assert_eq!(h.pick_pool(None).unwrap(), SANDBOX_POOL);
        assert_eq!(h.pick_pool(Some("auto")).unwrap(), SANDBOX_POOL);
        // An explicit pool always wins.
        assert_eq!(h.pick_pool(Some("default")).unwrap(), "default");
        let h = host(&["default", "incus-zfs"], Some(SANDBOX_POOL));
        assert_eq!(h.pick_pool(None).unwrap(), "incus-zfs");
    }

    #[test]
    fn everything_else_never_picks_the_sandbox_pool() {
        let h = host(&[SANDBOX_POOL, "default"], None);
        assert_eq!(h.pick_pool(None).unwrap(), "default");
    }
}
