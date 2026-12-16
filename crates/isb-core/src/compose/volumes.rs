//! `isb down --volumes`: delete the named volumes a compose file makes.

use super::Project;
use crate::error::Result;
use crate::spec::MountType;

/// Delete every non-external named volume of `project`: one whose pool is
/// named, on that pool; an `auto` one, on the pool it exists on (a new
/// sandbox's may be on the sandbox pool, an older one's on another). A volume
/// still in use is kept and reported.
pub(super) fn remove(
    c: &crate::Client,
    project: &Project,
    report: &mut dyn FnMut(&str),
) -> Result<()> {
    let facts = crate::sandbox::host_facts(c)?;
    let mut seen = std::collections::BTreeSet::new();
    let vol_name = |key: &str| {
        project
            .file
            .volumes
            .get(key)
            .and_then(|d| d.name.clone())
            .unwrap_or_else(|| key.to_string())
    };
    let mut named = std::collections::BTreeSet::new();
    for spec in project.file.services.values() {
        for v in &spec.volumes {
            if v.mount_type != MountType::Volume {
                continue;
            }
            let def = project.file.volumes.get(&v.source);
            if v.external || def.is_some_and(|d| d.external) {
                continue;
            }
            named.insert(vol_name(&v.source));
            seen.insert((
                v.pool.as_deref().or(def.and_then(|d| d.pool.as_deref())),
                vol_name(&v.source),
            ));
        }
    }
    for (key, def) in &project.file.volumes {
        let vname = vol_name(key);
        if !def.external && !named.contains(&vname) {
            seen.insert((def.pool.as_deref(), vname));
        }
    }
    for (pool, vname) in seen {
        match crate::volume::remove_existing(c, &facts.pools, &vname, pool) {
            Ok(()) => report(&format!("volume {vname}: deleted")),
            Err(e) if e.is_not_found() => {}
            Err(e) => report(&format!("volume {vname}: kept ({e})")),
        }
    }
    Ok(())
}
