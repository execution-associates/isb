//! Incus names the UTS namespace after the instance. Give pod-init a
//! validated canonical name so it can set the guest identity before exec.
use super::*;

pub(super) const APP_UID: &str = "user.isb.pod.app_uid";

pub(super) fn configure_search(search: &[String], config: &mut Map) -> Result<()> {
    if search.iter().any(|s| !crate::discovery::valid_dns_name(s)) {
        return Err(Error::invalid("invalid pod DNS search domain"));
    }
    if !search.is_empty() {
        // Incus writes these on startup and ignores DHCP search domains.
        config.insert("oci.dns.search".into(), search.join(","));
    }
    Ok(())
}

pub(super) fn identity(spec: &Spec, name: &str, namespace: &str) -> Result<Option<String>> {
    if spec.hostname.is_empty() && spec.subdomain.is_empty() {
        return Ok(None);
    }
    let host = if spec.hostname.is_empty() {
        name
    } else {
        &spec.hostname
    };
    let domain = &spec.subdomain;
    let fqdn = if domain.is_empty() {
        host.to_owned()
    } else {
        format!("{host}.{domain}.{namespace}.svc.cluster.local")
    };
    if host.contains('.') || domain.contains('.') || !crate::discovery::valid_dns_name(&fqdn) {
        return Err(Error::invalid("invalid pod hostname or subdomain"));
    }
    Ok(Some(fqdn))
}

// Incus fills oci.entrypoint from the image at creation, before this hook.
// Preserve its quoting and the OCI uid, cwd and environment, even when the
// image contains no shell. LXC only logs nonzero exits at INFO and Incus
// defaults to WARN. The shutdown event carries no wait status.
#[cfg(target_os = "linux")]
pub(super) fn install_init(
    client: &Client,
    name: &str,
    policy: &str,
    args: &str,
    host: Option<&str>,
    mount_args: &str,
) -> Result<()> {
    let raw = client.get(&path(name))?;
    let config = &raw["config"];
    let command = config["oci.entrypoint"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::invalid("pod image has no entrypoint or command"))?;
    let id = |key: &str| {
        config[key]
            .as_str()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    files::make_parents(client, name, INIT, 0, 0)?;
    client.push_file(name, INIT, supervise::POD_INIT, 0, 0, 0o555)?;
    client.push_file(name, RECORD, b"", id("oci.uid"), id("oci.gid"), 0o600)?;
    // The static supervisor prepares /dev/termination-log and optional UTS identity.
    // Keep the OCI gid and drop to the image or requested uid before exec.
    let mut patch = Map::new();
    let mut prefix = String::new();
    if let Some(fqdn) = host {
        let ip = raw["devices"]["eth0"]["ipv4.address"]
            .as_str()
            .and_then(|v| v.parse::<std::net::Ipv4Addr>().ok())
            .ok_or_else(|| Error::invalid("pod needs a pinned IPv4 address"))?;
        let names = match fqdn.split_once('.') {
            Some((short, _)) => format!("{fqdn} {short}"),
            None => fqdn.to_owned(),
        };
        let hosts = format!(
            "127.0.0.1 localhost\n::1 localhost ip6-localhost ip6-loopback\n{ip} {names}\n"
        );
        client.push_file(name, HOSTS, hosts.as_bytes(), 0, 0, 0o644)?;
        prefix = format!("--hostname {fqdn} ");
    }
    let uid = id("oci.uid");
    patch.insert(APP_UID.into(), uid.to_string());
    patch.insert("oci.uid".into(), "0".into());
    patch.insert(
        "oci.entrypoint".into(),
        format!("{INIT} {prefix}{mount_args}--uid {uid} {policy} {command}{args}"),
    );
    client.mutate(
        "PATCH",
        &path(name),
        Some(&json!({"config":patch})),
        "install pod init",
        client.get_timeouts().other,
    )?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(super) fn install_init(
    _: &Client,
    _: &str,
    _: &str,
    _: &str,
    _: Option<&str>,
    _: &str,
) -> Result<()> {
    Err(Error::invalid("pod supervision requires a Linux daemon"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_name_is_safe_as_one_argument() {
        let name = |host: &str, domain: &str| {
            let spec: Spec =
                args(json!({"image":"docker:nginx", "hostname":host, "subdomain":domain})).unwrap();
            identity(&spec, "web-0", "demo")
        };
        assert_eq!(name("", "").unwrap(), None);
        assert_eq!(name("alias", "").unwrap().as_deref(), Some("alias"));
        assert_eq!(
            name("", "web").unwrap().as_deref(),
            Some("web-0.web.demo.svc.cluster.local")
        );
        for invalid in ["-bad", "two.labels", "two words", "x\ny", &"x".repeat(64)] {
            assert!(name(invalid, "web").is_err());
            assert!(name("web-0", invalid).is_err());
        }
    }
}
