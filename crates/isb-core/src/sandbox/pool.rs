//! Plain sandboxes on [`SANDBOX_POOL`] ([`EnsureOptions::sandbox_pool`]).
//!
//! A new sandbox whose spec leaves `storage` at `auto` gets its root disk
//! there, and so do its new `auto` volumes. A sandbox that already exists
//! keeps the pool its root disk is on.
//!
//! For every instance, a plain sandbox's or a stack's, an `auto` volume that
//! already exists on another pool (a shared cache, an external volume, a
//! database's data left on the old pool) is used where it is
//! ([`relocate_volumes`]).
//!
//! [`EnsureOptions::sandbox_pool`]: super::EnsureOptions::sandbox_pool

use std::path::Path;

use crate::client::Client;
use crate::error::Result;
use crate::plan::{self, Desired, SANDBOX_POOL, VolumeDefs};
use crate::spec::SandboxSpec;

/// [`super::resolve`], on [`SANDBOX_POOL`] when `sandbox_pool` and the pool
/// exists.
pub fn resolve_for(
    client: &Client,
    spec: &SandboxSpec,
    defs: &VolumeDefs,
    base: &Path,
    sandbox_pool: bool,
) -> Result<Desired> {
    let mut host = super::host_facts(client)?;
    if !sandbox_pool || !host.pools.iter().any(|p| p == SANDBOX_POOL) {
        let mut d = plan::resolve(spec, defs, &host, base)?;
        relocate_volumes(client, &host.pools, &mut d)?;
        return Ok(d);
    }
    host.prefer = Some(match &spec.name {
        Some(n) => root_pool(client, n)?.unwrap_or_else(|| SANDBOX_POOL.into()),
        None => SANDBOX_POOL.into(),
    });
    let mut d = plan::resolve(spec, defs, &host, base)?;
    relocate_volumes(client, &host.pools, &mut d)?;
    Ok(d)
}

/// Point every `auto` volume of `d` ([`EnsureVolume::auto_pool`]) at the pool
/// it already exists on, when that is not the root disk's: a volume is
/// attached where its data is, and created on the root disk's pool only
/// when it exists nowhere. One that exists on two pools is an error
/// ([`crate::volume::locate_with`]).
///
/// [`EnsureVolume::auto_pool`]: crate::plan::EnsureVolume::auto_pool
pub fn relocate_volumes(client: &Client, pools: &[String], d: &mut Desired) -> Result<()> {
    relocate_with(pools, d, |pool, name| {
        super::volume_exists(client, pool, name)
    })
}

/// [`relocate_volumes`], asking `exists(pool, volume)`.
pub(crate) fn relocate_with(
    pools: &[String],
    d: &mut Desired,
    mut exists: impl FnMut(&str, &str) -> Result<bool>,
) -> Result<()> {
    for i in 0..d.volumes.len() {
        if !d.volumes[i].auto_pool {
            continue;
        }
        let (from, name) = (d.volumes[i].pool.clone(), d.volumes[i].name.clone());
        let Some(to) = crate::volume::locate_with(pools, &name, |p| exists(p, &name))? else {
            continue;
        };
        if to == from {
            continue;
        }
        for dev in d.devices.values_mut() {
            let props = &mut dev.props;
            if props.get("source") == Some(&name) && props.get("pool") == Some(&from) {
                props.insert("pool".into(), to.clone());
            }
        }
        for o in &mut d.owners {
            if o.new_volume.as_ref() == Some(&(from.clone(), name.clone())) {
                o.new_volume = Some((to.clone(), name.clone()));
            }
        }
        d.volumes[i].pool = to;
    }
    let mut seen = std::collections::BTreeSet::new();
    d.volumes
        .retain(|v| seen.insert((v.pool.clone(), v.name.clone())));
    Ok(())
}

/// The pool an existing instance's root disk is on.
fn root_pool(client: &Client, name: &str) -> Result<Option<String>> {
    Ok(client.get_opt(&super::inst_path(name))?.and_then(|i| {
        i["expanded_devices"]["root"]["pool"]
            .as_str()
            .map(str::to_string)
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::plan::HostFacts;
    use crate::spec::Volume;

    const DATA: &str = "shop_db-data";

    fn pools() -> Vec<String> {
        vec!["default".into(), "incus-zfs".into()]
    }

    /// A stack replica mounting `DATA` (`auto`) and `pinned` on `default`,
    /// resolved where `incus-zfs` exists, so its root disk goes there.
    fn replica() -> Desired {
        let spec = SandboxSpec::new("shop-db-1-abcd", "dev-base")
            .volume("/var/lib/postgresql", Volume::named(DATA))
            .volume("/pinned", Volume::named("pinned").pool("default"));
        let host = HostFacts {
            pools: pools(),
            project: "default".into(),
            ..Default::default()
        };
        let d = plan::resolve(&spec, &VolumeDefs::new(), &host, Path::new("/")).unwrap();
        assert_eq!(d.pool, "incus-zfs");
        d
    }

    /// Where `d` mounts the volume `name` from, and where it would create it.
    fn pool_of(d: &Desired, name: &str) -> (String, String) {
        let dev = d
            .devices
            .values()
            .find(|dev| dev.props.get("source").map(String::as_str) == Some(name))
            .expect("mounted");
        let v = d.volumes.iter().find(|v| v.name == name).expect("ensured");
        (dev.props["pool"].clone(), v.pool.clone())
    }

    fn relocated(on: &[(&str, &str)]) -> Result<Desired> {
        let on: BTreeSet<(String, String)> = on
            .iter()
            .map(|(p, n)| (p.to_string(), n.to_string()))
            .collect();
        let mut d = replica();
        relocate_with(&pools(), &mut d, |p, n| {
            Ok(on.contains(&(p.to_string(), n.to_string())))
        })?;
        Ok(d)
    }

    fn both(p: &str) -> (String, String) {
        (p.into(), p.into())
    }

    #[test]
    fn a_volume_on_the_old_pool_only_is_attached_there() {
        let d = relocated(&[("default", DATA)]).unwrap();
        assert_eq!(pool_of(&d, DATA), both("default"));
        // The root disk is still new, on the new pool.
        assert_eq!(d.pool, "incus-zfs");
    }

    #[test]
    fn a_volume_on_the_new_pool_only_stays_there() {
        let d = relocated(&[("incus-zfs", DATA)]).unwrap();
        assert_eq!(pool_of(&d, DATA), both("incus-zfs"));
    }

    #[test]
    fn a_volume_on_no_pool_is_created_on_the_root_disks() {
        let d = relocated(&[]).unwrap();
        assert_eq!(pool_of(&d, DATA), both("incus-zfs"));
    }

    #[test]
    fn a_volume_on_two_pools_is_an_error_not_a_guess() {
        let e = relocated(&[("default", DATA), ("incus-zfs", DATA)])
            .unwrap_err()
            .to_string();
        assert!(e.contains(DATA) && e.contains("default, incus-zfs"), "{e}");
    }

    #[test]
    fn a_volume_whose_pool_is_named_is_never_moved() {
        // Even when it exists only elsewhere, and even on two pools: the
        // spec chose.
        let d = relocated(&[("incus-zfs", "pinned")]).unwrap();
        assert_eq!(pool_of(&d, "pinned"), both("default"));
        let d = relocated(&[("default", "pinned"), ("incus-zfs", "pinned")]).unwrap();
        assert_eq!(pool_of(&d, "pinned"), both("default"));
    }

    fn on(set: &'static [&'static str]) -> impl FnMut(&str) -> Result<bool> {
        move |p| Ok(set.contains(&p))
    }

    #[test]
    fn locate_names_the_one_pool_holding_a_volume() {
        let p = pools();
        assert_eq!(
            crate::volume::locate_with(&p, DATA, on(&["default"])).unwrap(),
            Some("default".into())
        );
        assert_eq!(
            crate::volume::locate_with(&p, DATA, on(&["incus-zfs"])).unwrap(),
            Some("incus-zfs".into())
        );
        assert_eq!(crate::volume::locate_with(&p, DATA, on(&[])).unwrap(), None);
        assert!(crate::volume::locate_with(&p, DATA, on(&["default", "incus-zfs"])).is_err());
    }
}
