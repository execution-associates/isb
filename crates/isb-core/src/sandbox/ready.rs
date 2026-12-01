//! Waiting for a sandbox to be ready: polling its `ready:` checks.

use std::time::{Duration, Instant};

use serde_json::Value;

use super::{get_actual, inst_path, start_instance};
use crate::client::Client;
use crate::error::{Error, Result};
use crate::exec::{self, ExecOptions, ExecOutput, Stdin};
use crate::spec::{ExecDefaults, ReadyCheck};

/// Parse `/proc/net/route` and `/proc/net/ipv6_route` for a default route.
pub fn has_default_route(route_v4: &str, route_v6: &str) -> bool {
    let v4 = route_v4.lines().skip(1).any(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        f.len() > 3
            && f[1] == "00000000"
            && u32::from_str_radix(f[3], 16)
                .map(|fl| fl & 1 == 1)
                .unwrap_or(false)
    });
    let v6 = route_v6.lines().any(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        f.len() >= 10 && f[0].chars().all(|c| c == '0') && f[1] == "00" && f[9] != "lo"
    });
    v4 || v6
}

/// Whether an instance (`GET /1.0/instances/NAME`) has a NIC, its own or a
/// profile's. One without has no network to wait for.
pub(crate) fn has_nic(instance: &Value) -> bool {
    instance["expanded_devices"]
        .as_object()
        .is_some_and(|d| d.values().any(|d| d["type"] == "nic"))
}

/// Whether instance state (`GET /1.0/instances/NAME/state`) shows a global
/// address on an interface other than loopback. A VM's addresses come from its
/// agent, so this is false until the agent answers.
pub(crate) fn has_global_address(state: &Value) -> bool {
    state["network"].as_object().is_some_and(|nets| {
        nets.iter().filter(|(n, _)| *n != "lo").any(|(_, n)| {
            n["addresses"]
                .as_array()
                .is_some_and(|a| a.iter().any(|a| a["scope"] == "global"))
        })
    })
}

/// The resolver addresses systemd-resolved's stub listens on.
const RESOLVED_STUBS: [&str; 2] = ["127.0.0.53", "127.0.0.54"];

/// The nameservers `/etc/resolv.conf` lists.
pub(crate) fn nameservers(resolv_conf: &str) -> Vec<&str> {
    resolv_conf
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            (f.next() == Some("nameserver")).then(|| f.next()).flatten()
        })
        .collect()
}

/// Whether the resolver has somewhere to send a query: `/etc/resolv.conf`
/// lists a nameserver, and when that is only systemd-resolved's stub,
/// `resolvectl dns` names an upstream server (resolved learns it from the
/// DHCP lease, a beat after the address).
pub(crate) fn resolver_configured(resolv_conf: &str, resolvectl_dns: Option<&str>) -> bool {
    let ns = nameservers(resolv_conf);
    if ns.is_empty() {
        return false;
    }
    if !ns.iter().all(|n| RESOLVED_STUBS.contains(n)) {
        return true;
    }
    // `Global:` and `Link 2 (eth0): 10.0.0.1 fd42::1`: a server follows a colon.
    resolvectl_dns.is_some_and(|out| {
        out.lines()
            .any(|l| l.split_once(':').is_some_and(|(_, s)| !s.trim().is_empty()))
    })
}

/// Run readiness checks in order, each polled until the shared deadline.
pub fn wait_ready(
    client: &Client,
    name: &str,
    checks: &[ReadyCheck],
    timeout: Duration,
    exec_defaults: &ExecDefaults,
) -> Result<()> {
    let mut w = Waiter {
        client,
        name,
        started: Instant::now(),
        timeout,
        restarted: false,
    };
    for check in checks {
        w.wait_for(check, exec_defaults)?;
    }
    Ok(())
}

struct Waiter<'a> {
    client: &'a Client,
    name: &'a str,
    started: Instant,
    timeout: Duration,
    /// Whether a stopped instance was already started once more.
    restarted: bool,
}

impl Waiter<'_> {
    fn wait_for(&mut self, check: &ReadyCheck, defaults: &ExecDefaults) -> Result<()> {
        let mut stopped_since: Option<Instant> = None;
        loop {
            let last = match run_check(self.client, self.name, check, defaults) {
                Ok(true) => return Ok(()),
                Ok(false) => "not yet".to_string(),
                Err(e) => e.to_string(),
            };
            if self.stopped_for_good(check, &mut stopped_since)? {
                continue;
            }
            if self.started.elapsed() >= self.timeout {
                return Err(Error::NotReady {
                    sandbox: self.name.into(),
                    check: check.to_string(),
                    detail: last,
                    waited: self.started.elapsed(),
                });
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// An instance that stopped (crashed, powered off) will not get ready by
    /// waiting. A reboot (common on a VM's first boot) passes through Stopped
    /// briefly, so only a sustained stop counts. incus 7.0.1 sometimes fails to
    /// complete a guest-initiated reboot (two concurrent onStop hooks; fixed
    /// upstream in lxc/incus#3997), leaving it Stopped, so start it once more
    /// before failing fast instead of at the deadline. True when it was just
    /// started again, so the check should run at once.
    fn stopped_for_good(
        &mut self,
        check: &ReadyCheck,
        stopped_since: &mut Option<Instant>,
    ) -> Result<bool> {
        let Ok(Some(a)) = get_actual(self.client, self.name) else {
            return Ok(false);
        };
        if a.running() || a.status.eq_ignore_ascii_case("starting") {
            *stopped_since = None;
            return Ok(false);
        }
        if stopped_since.get_or_insert_with(Instant::now).elapsed() < Duration::from_secs(30) {
            return Ok(false);
        }
        if !self.restarted {
            self.restarted = true;
            *stopped_since = None;
            if start_instance(self.client, self.name).is_ok() {
                return Ok(true);
            }
        }
        let name = self.name;
        Err(Error::NotReady {
            sandbox: name.into(),
            check: check.to_string(),
            detail: format!(
                "instance is {} (it stopped while getting ready{}; see `incus info --show-log {name}`)",
                a.status,
                if self.restarted {
                    ", and a restart did not stick"
                } else {
                    ""
                }
            ),
            waited: self.started.elapsed(),
        })
    }
}

/// Run argv in the guest as root, capturing its output.
fn capture(client: &Client, name: &str, argv: &[&str]) -> Result<ExecOutput> {
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    exec::run_captured(
        client,
        name,
        &argv,
        &exec::Request::default(),
        Stdin::Null,
        Some(Duration::from_secs(20)),
    )
}

fn run_check(
    client: &Client,
    name: &str,
    check: &ReadyCheck,
    defaults: &ExecDefaults,
) -> Result<bool> {
    let cap = |argv: &[&str]| capture(client, name, argv);
    Ok(match check {
        ReadyCheck::Running => get_actual(client, name)?.is_some_and(|a| a.running()),
        ReadyCheck::Agent => cap(&["true"])?.success(),
        ReadyCheck::DefaultRoute => {
            let v4 = cap(&["cat", "/proc/net/route"])?;
            let v6 = cap(&["cat", "/proc/net/ipv6_route"]).unwrap_or_default();
            has_default_route(&v4.stdout_text(), &v6.stdout_text())
        }
        ReadyCheck::Network => network_ready(client, name)?,
        ReadyCheck::UserExists(u) => cap(&["getent", "passwd", u])?.success(),
        ReadyCheck::PathWritable(p) => path_writable(client, name, p, defaults)?,
        ReadyCheck::Command(argv) => {
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            cap(&argv)?.success()
        }
    })
}

/// The `network` check: an instance with a NIC has a global address and, in a
/// system container or VM, a resolver with somewhere to send queries. An OCI
/// container's resolver is incus' to set up (and its image may have no `cat`),
/// so its address is enough.
fn network_ready(client: &Client, name: &str) -> Result<bool> {
    let path = inst_path(name);
    let Some(inst) = client.get_opt(&path)? else {
        return Ok(false);
    };
    if !has_nic(&inst) {
        return Ok(true);
    }
    if !has_global_address(&client.get(&format!("{path}/state"))?) {
        return Ok(false);
    }
    if inst["config"]["volatile.container.oci"] == "true" {
        return Ok(true);
    }
    let resolv = capture(client, name, &["cat", "/etc/resolv.conf"])?;
    if !resolv.success() {
        return Ok(false);
    }
    let resolv = resolv.stdout_text();
    let ns = nameservers(&resolv);
    let stub_only = !ns.is_empty() && ns.iter().all(|n| RESOLVED_STUBS.contains(n));
    let dns = if stub_only {
        capture(client, name, &["resolvectl", "dns"])
            .ok()
            .filter(ExecOutput::success)
            .map(|o| o.stdout_text())
    } else {
        None
    };
    Ok(resolver_configured(&resolv, dns.as_deref()))
}

fn path_writable(client: &Client, name: &str, path: &str, defaults: &ExecDefaults) -> Result<bool> {
    let argv = vec!["test".to_string(), "-w".into(), path.to_string()];
    let req = exec::build_request(
        client,
        name,
        &argv,
        &ExecDefaults {
            user: defaults.user.clone(),
            ..Default::default()
        },
        &ExecOptions::default(),
    )?;
    Ok(exec::start_with_timeout(
        client,
        name,
        req,
        Stdin::Null,
        Some(Duration::from_secs(20)),
    )?
    .collect_output()?
    .success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_default_waits_for_the_network() {
        // `isb up -d` then `isb exec` at once found no address or resolver:
        // DHCP lands about a second after Running.
        use ReadyCheck::*;
        assert_eq!(crate::plan::default_ready(false), [Running, Network]);
        assert_eq!(crate::plan::default_ready(true), [Running, Agent, Network]);
    }

    #[test]
    fn a_nic_from_a_profile_counts() {
        assert!(has_nic(&json!({"expanded_devices": {
            "root": {"type": "disk"}, "eth0": {"type": "nic", "network": "incusbr0"}}})));
        assert!(!has_nic(
            &json!({"expanded_devices": {"root": {"type": "disk"}}})
        ));
        assert!(!has_nic(&json!({})));
    }

    #[test]
    fn only_a_global_address_off_loopback_counts() {
        // Right after start: eth0 is up with only its link-local address.
        let early = json!({"network": {
            "lo": {"addresses": [{"family": "inet", "address": "127.0.0.1", "scope": "local"}]},
            "eth0": {"addresses": [{"family": "inet6", "address": "fe80::1", "scope": "link"}]}}});
        assert!(!has_global_address(&early));
        let leased = json!({"network": {"eth0": {"addresses": [
            {"family": "inet", "address": "10.0.0.2", "scope": "global"}]}}});
        assert!(has_global_address(&leased));
        let v6 = json!({"network": {"eth0": {"addresses": [
            {"family": "inet6", "address": "fd42::2", "scope": "global"}]}}});
        assert!(has_global_address(&v6));
        // A VM before its agent answers has no network section.
        assert!(!has_global_address(&json!({"network": null})));
    }

    #[test]
    fn the_resolved_stub_needs_an_upstream_server() {
        let stub = "# generated\nnameserver 127.0.0.53\noptions edns0 trust-ad\nsearch incus\n";
        assert_eq!(nameservers(stub), ["127.0.0.53"]);
        // resolved has not heard from DHCP yet.
        assert!(!resolver_configured(
            stub,
            Some("Global:\nLink 2 (eth0):\n")
        ));
        assert!(!resolver_configured(stub, None));
        assert!(resolver_configured(
            stub,
            Some("Global:\nLink 2 (eth0): 10.180.199.1 fd42::1\n")
        ));
    }

    #[test]
    fn a_plain_nameserver_is_enough_and_none_is_not() {
        assert!(resolver_configured("nameserver 10.0.0.1\n", None));
        assert!(!resolver_configured("", None));
        assert!(!resolver_configured(
            "search incus\n# nameserver 1.1.1.1\n",
            None
        ));
    }
}
