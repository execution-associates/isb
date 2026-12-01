//! What a spec says about the host's boot and disk: the `boot.autostart`
//! keys an instance gets, and a dev sandbox's root disk I/O caps.

use super::Props;
use crate::flex::parse_duration;
use crate::spec::{RestartMode, SandboxSpec};

/// Seconds incus waits after autostarting a container, or a VM, before it
/// starts the next one. Incus starts autostart instances one at a time, but
/// a start returns as soon as the guest's init runs, so with no delay a host
/// boot wakes every instance in the same few seconds (2026-10-24 on titan:
/// 154 at once, io pressure at 98% for 85 minutes).
pub const BOOT_DELAY_CONTAINER: u64 = 2;
pub const BOOT_DELAY_VM: u64 = 10;

/// The autostart delay key. Incus 7.7 made it a low-level option, which a
/// restricted project (every isb org's) refuses unless it allows low-level
/// keys, and no API extension marks the change. The check covers every
/// instance in the project, so one instance that carries it makes every
/// create and update there fail: see [`delay_allowed`] and
/// [`crate::org::boot_delay`].
pub const KEY_DELAY: &str = "boot.autostart.delay";

/// Whether instances in a project with this config may carry [`KEY_DELAY`]:
/// an unrestricted project, or one whose `restricted.containers.lowlevel`
/// (or `restricted.virtual-machines.lowlevel`) is `allow`. Decided from the
/// project rather than the incus version, so an instance made before an
/// upgrade to 7.7 carries no key that the upgrade then refuses.
pub fn delay_allowed(project_config: &serde_json::Value, vm: bool) -> bool {
    let key = |k: &str| project_config.get(k).and_then(|v| v.as_str());
    if key("restricted") != Some("true") {
        return true;
    }
    let lowlevel = if vm {
        "restricted.virtual-machines.lowlevel"
    } else {
        "restricted.containers.lowlevel"
    };
    key(lowlevel) == Some("allow")
}

/// The instance types whose `boot.autostart.delay` the project refuses
/// ([`delay_allowed`]). The default refuses neither.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoDelay {
    pub container: bool,
    pub vm: bool,
}

impl NoDelay {
    /// From the project's config.
    pub fn of_project(config: &serde_json::Value) -> Self {
        NoDelay {
            container: !delay_allowed(config, false),
            vm: !delay_allowed(config, true),
        }
    }

    /// The client's project's. One that cannot be read refuses it: without
    /// the delay an instance only starts sooner after a reboot, while with
    /// it every change in a restricted project may fail.
    pub fn of_client(client: &crate::client::Client) -> Self {
        let path = format!(
            "/1.0/projects/{}",
            crate::client::encode_segment(client.project_name())
        );
        match client.get(&path) {
            Ok(p) => Self::of_project(&p["config"]),
            Err(e) if e.is_not_found() => Self::default(),
            Err(_) => Self {
                container: true,
                vm: true,
            },
        }
    }

    pub fn refuses(self, vm: bool) -> bool {
        if vm { self.vm } else { self.container }
    }
}

/// The `boot.autostart` keys an instance gets: the spec's `boot`, over the
/// defaults. `always` and `on-failure` start with the host, spaced by
/// [`BOOT_DELAY_CONTAINER`] (or `_VM`); `unless-stopped` leaves autostart
/// unset, which in incus restores the state the instance had at shutdown;
/// anything else is `false`, so a reboot does not bring back every dev
/// sandbox that happened to be running. Applied in place by the stack
/// controller too, so a replica is never replaced for these keys.
///
/// `boot.autorestart` (incus restarting an instance that exited) is on for a
/// long-running sandbox and off for a stack replica, whose controller is its
/// one supervisor: with both reacting to an exit, two starts of one instance
/// overlapped, and one came up with a `/etc/resolv.conf` that named no
/// nameserver (2026-11-05 on titan, DNS lost for 75 hours).
///
/// `delay_ok` is [`delay_allowed`] for the instance's project. Without it
/// there is no delay, the spec's included: incus 7.7 paces the starts
/// itself, at most a quarter of the host's CPUs at once, taking turns
/// between projects, and one at a time within a project for instances with
/// a priority (every stack replica).
pub fn boot_config(spec: &SandboxSpec, vm: bool, delay_ok: bool) -> Result<Props, String> {
    let b = spec.boot.clone().unwrap_or_default();
    let autostart = b.autostart.or(match spec.restart.unwrap_or_default() {
        RestartMode::Always | RestartMode::OnFailure => Some(true),
        RestartMode::UnlessStopped => None,
        RestartMode::No => Some(false),
    });
    let mut out = Props::new();
    if is_replica(spec) {
        out.insert("boot.autorestart".into(), "false".into());
    } else if spec.restart.is_some_and(|r| r.is_long_running()) {
        out.insert("boot.autorestart".into(), "true".into());
    }
    if let Some(a) = autostart {
        out.insert("boot.autostart".into(), a.to_string());
    }
    if let Some(p) = b.priority {
        out.insert("boot.autostart.priority".into(), p.to_string());
    }
    let delay = match &b.delay {
        Some(d) => Some(
            parse_duration(d)
                .map_err(|e| format!("boot.delay: {e}"))?
                .as_secs(),
        ),
        None if autostart == Some(true) => Some(if vm {
            BOOT_DELAY_VM
        } else {
            BOOT_DELAY_CONTAINER
        }),
        None => None,
    };
    if let Some(d) = delay.filter(|_| delay_ok) {
        out.insert(KEY_DELAY.into(), d.to_string());
    }
    Ok(out)
}

/// A stack replica: the controller labels every instance it creates.
pub(super) fn is_replica(spec: &SandboxSpec) -> bool {
    spec.labels.contains_key(crate::stack::LABEL_STACK)
}

/// The root disk's default I/O caps for a sandbox that is not a stack
/// replica, merged under `raw_devices.root`. They bound one runaway sandbox
/// (a build, a test suite, a stuck loop) on a host whose instances share one
/// disk, without starving it: titan-iac measured a 2MiB/s cap breaking a
/// k3s control plane, and caps its org guests at 128MiB/s read and 32MiB/s
/// write. A dev sandbox writes more (cargo targets, package installs), so
/// its write cap is twice that.
pub fn dev_disk_limits() -> Props {
    Props::from([
        ("limits.read".into(), "128MiB".into()),
        ("limits.write".into(), "64MiB".into()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replica_is_never_restarted_by_incus() {
        let mut s = SandboxSpec::new("web", "docker:nginx:1.27");
        s.restart = Some(RestartMode::Always);
        assert_eq!(
            boot_config(&s, false, true).unwrap()["boot.autorestart"],
            "true"
        );
        s.labels
            .insert(crate::stack::LABEL_STACK.into(), "shop".into());
        let b = boot_config(&s, false, true).unwrap();
        // The stack controller restarts it, alone.
        assert_eq!(b["boot.autorestart"], "false");
        // It still starts with the host.
        assert_eq!(b["boot.autostart"], "true");
        s.labels.clear();
        s.restart = Some(RestartMode::No);
        assert!(
            !boot_config(&s, false, true)
                .unwrap()
                .contains_key("boot.autorestart")
        );
    }

    #[test]
    fn a_project_that_forbids_low_level_keys_gets_no_delay() {
        use serde_json::json;
        let mut s = SandboxSpec::new("web", "docker:nginx:1.27");
        s.restart = Some(RestartMode::Always);
        assert_eq!(boot_config(&s, false, true).unwrap()[KEY_DELAY], "2");
        let b = boot_config(&s, false, false).unwrap();
        assert!(!b.contains_key(KEY_DELAY));
        // Still starts with the host.
        assert_eq!(b["boot.autostart"], "true");
        // The spec's own delay too: incus would refuse it.
        s.boot = Some(crate::spec::BootSpec {
            delay: Some("5s".into()),
            ..Default::default()
        });
        assert!(
            !boot_config(&s, false, false)
                .unwrap()
                .contains_key(KEY_DELAY)
        );

        // Every isb org's project: restricted, low-level keys blocked.
        let org = json!({"restricted": "true", "restricted.containers.privilege": "unprivileged"});
        assert!(!delay_allowed(&org, false));
        assert!(!delay_allowed(&org, true));
        assert!(delay_allowed(&json!({}), false));
        assert!(delay_allowed(&json!({"restricted": "false"}), true));
        let c = json!({"restricted": "true", "restricted.containers.lowlevel": "allow"});
        assert!(delay_allowed(&c, false));
        assert!(!delay_allowed(&c, true));
        let v = json!({"restricted": "true", "restricted.virtual-machines.lowlevel": "allow"});
        assert!(delay_allowed(&v, true));
    }

    #[test]
    fn an_org_project_resolves_with_no_delay() {
        let mut s = SandboxSpec::new("web", "dev-base");
        s.restart = Some(RestartMode::Always);
        let at = |no_delay| {
            let h = crate::plan::HostFacts {
                pools: vec!["default".into()],
                no_delay,
                ..Default::default()
            };
            let d = crate::plan::resolve(&s, &Default::default(), &h, std::path::Path::new("/"));
            d.unwrap()
        };
        let d = at(NoDelay::default());
        assert!(d.delay_ok);
        assert_eq!(d.config[KEY_DELAY], "2");
        let d = at(NoDelay {
            container: true,
            vm: true,
        });
        assert!(!d.delay_ok);
        assert!(!d.config.contains_key(KEY_DELAY));
        assert_eq!(d.config["boot.autostart"], "true");
    }
}
