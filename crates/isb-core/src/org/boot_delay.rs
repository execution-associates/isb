//! Taking `boot.autostart.delay` off the instances of org projects that
//! refuse it ([`crate::plan::delay_allowed`]).
//!
//! Incus 7.7 made the key low-level, and a restricted project checks every
//! one of its instances on each create and update: a single instance that
//! still carries the key, from an earlier isb, fails every change in
//! its org. isb no longer sets it there, and [`strip_all`] removes it from
//! what is already there. Run before the upgrade (incus 7.6 or older), each
//! update stands alone. After it, two carriers in one project refuse each
//! other's update, and nothing in the API clears them while the project
//! blocks low-level keys; then the key is deleted through incus' own admin
//! SQL (`incus admin sql`), for that project and key only, which never opens
//! the restriction.

use super::{OrgId, host, of_project};
use crate::client::Client;
use crate::error::Result;
use crate::plan::{KEY_DELAY, NoDelay};
use serde_json::Value;

/// One instance that carried the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carrier {
    pub org: OrgId,
    pub name: String,
    /// Why it could not be taken off; `None` when it was.
    pub error: Option<String>,
}

/// The instances of `project` (from `GET /1.0/instances?recursion=1`) that
/// carry the key the project refuses, by name.
fn carriers(instances: &Value, no_delay: NoDelay) -> Vec<String> {
    instances
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["config"].get(KEY_DELAY).is_some())
        .filter(|i| no_delay.refuses(i["type"].as_str() == Some("virtual-machine")))
        .filter_map(|i| i["name"].as_str().map(String::from))
        .collect()
}

/// Take the key off every instance, in every org, whose project refuses it.
/// An org that cannot be read is skipped; each instance is reported.
pub fn strip_all(base: &Client) -> Result<Vec<Carrier>> {
    let projects = host(base).get("/1.0/projects?recursion=1")?;
    let mut out = Vec::new();
    for p in projects.as_array().into_iter().flatten() {
        let Some(org) = of_project(p) else {
            continue;
        };
        let no_delay = NoDelay::of_project(&p["config"]);
        if no_delay == NoDelay::default() {
            continue;
        }
        let client = super::client(base, &org);
        let Ok(list) = client.get("/1.0/instances?recursion=1") else {
            continue;
        };
        let mut stuck = false;
        for name in carriers(&list, no_delay) {
            let r = crate::sandbox::update_instance(
                &client,
                &name,
                &format!("take {KEY_DELAY} off {name}"),
                &mut |config, _| {
                    config.remove(KEY_DELAY);
                    Ok(())
                },
            );
            let error = r.err().map(|e| e.to_string());
            stuck |= error.as_deref().is_some_and(refused_as_lowlevel);
            out.push(Carrier {
                org: org.clone(),
                name,
                error,
            });
        }
        if !stuck {
            continue;
        }
        // incus 7.7 with several carriers: none can be updated alone.
        let sql = delete_sql(&org.incus_project(), no_delay);
        let body = serde_json::json!({"database": "global", "query": sql});
        let deleted = host(base).mutate(
            "POST",
            "/internal/sql",
            Some(&body),
            &format!("delete {KEY_DELAY} in {}", org.incus_project()),
            base.timeouts.other,
        );
        for c in out.iter_mut().filter(|c| c.org == org && c.error.is_some()) {
            match &deleted {
                Ok(_) => c.error = None,
                Err(e) => {
                    c.error = Some(format!(
                        "{}; and by SQL: {e}",
                        c.error.take().unwrap_or_default()
                    ))
                }
            }
        }
    }
    Ok(out)
}

/// incus refused an update for a low-level key (`Use of low-level config
/// "boot.autostart.delay" on container "x" of project "y" is forbidden`).
fn refused_as_lowlevel(e: &str) -> bool {
    e.contains("low-level config") && e.contains(KEY_DELAY)
}

/// Delete the key from the instances of `project` whose type it refuses
/// (incus' instance types: 0 a container, 1 a VM).
fn delete_sql(project: &str, no_delay: NoDelay) -> String {
    let mut types = Vec::new();
    if no_delay.container {
        types.push("0");
    }
    if no_delay.vm {
        types.push("1");
    }
    format!(
        "DELETE FROM instances_config WHERE key = '{KEY_DELAY}' AND instance_id IN \
         (SELECT instances.id FROM instances JOIN projects ON projects.id = instances.project_id \
         WHERE projects.name = '{}' AND instances.type IN ({}))",
        project.replace('\'', "''"),
        types.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_instances_whose_type_the_project_refuses_are_carriers() {
        let list = json!([
            {"name": "web-1", "type": "container", "config": {KEY_DELAY: "2"}},
            {"name": "db-1", "type": "virtual-machine", "config": {KEY_DELAY: "10"}},
            {"name": "dev", "type": "container", "config": {"boot.autostart": "false"}},
        ]);
        let both = NoDelay {
            container: true,
            vm: true,
        };
        assert_eq!(carriers(&list, both), ["web-1", "db-1"]);
        // A project that allows low-level keys on containers only.
        let vm = NoDelay {
            container: false,
            vm: true,
        };
        assert_eq!(carriers(&list, vm), ["db-1"]);
        assert!(carriers(&list, NoDelay::default()).is_empty());
    }

    #[test]
    fn the_sql_fallback_is_scoped_to_the_project_key_and_types() {
        let e = "Failed checking if instance update allowed: Use of low-level config \"boot.autostart.delay\" on container \"b2\" of project \"isb-acme\" is forbidden";
        assert!(refused_as_lowlevel(e));
        assert!(!refused_as_lowlevel("Instance not found"));
        let q = delete_sql(
            "isb-acme",
            NoDelay {
                container: true,
                vm: false,
            },
        );
        assert!(q.contains("key = 'boot.autostart.delay'"), "{q}");
        assert!(q.contains("projects.name = 'isb-acme'"), "{q}");
        assert!(q.ends_with("instances.type IN (0))"), "{q}");
    }
}
