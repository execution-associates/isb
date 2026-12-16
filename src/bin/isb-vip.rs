//! Run in the org's dedicated unprivileged VIP container only. The daemon
//! invokes `apply` via Incus exec. No network control port or host aliases.
use isb::balance::Balancer;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::Command;
use std::time::Duration;

const SOCKET: &str = "/run/isb-vip.sock";
type Routes = BTreeMap<SocketAddr, Vec<SocketAddr>>;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("serve") => serve(),
        Some("apply") => {
            let mut socket = UnixStream::connect(SOCKET)?;
            io::copy(&mut io::stdin().lock(), &mut socket)?;
            socket.shutdown(Shutdown::Write)?;
            let mut response = String::new();
            socket.read_to_string(&mut response)?;
            if response != "ok" {
                return Err(format!("worker error: {response}").into());
            }
            Ok(())
        }
        _ => Err("expected serve or apply".into()),
    }
}

fn serve() -> Result<()> {
    let _ = std::fs::remove_file(SOCKET);
    let listener = UnixListener::bind(SOCKET)?;
    let lb = Balancer::new();
    let mut aliases = BTreeSet::new();
    for stream in listener.incoming() {
        let mut stream = stream?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let response = match reconcile(&lb, &mut aliases, &stream) {
            Ok(()) => "ok".to_owned(),
            Err(e) => e.to_string(),
        };
        let _ = stream.write_all(response.as_bytes());
    }
    Ok(())
}

fn reconcile(lb: &Balancer, aliases: &mut BTreeSet<IpAddr>, stream: &UnixStream) -> Result<()> {
    let routes: Routes = serde_json::from_reader(stream)?;
    for old in lb.routes() {
        if !routes.contains_key(&old.listen) {
            lb.remove_route(&old.key);
        }
    }
    for (listen, backends) in routes {
        // Keep the alias after deletion so the kernel refuses new connects
        // immediately instead of leaving clients waiting for ARP.
        if !aliases.contains(&listen.ip()) {
            let addr = format!("{}/32", listen.ip());
            let out = Command::new("ip")
                .args(["-4", "addr", "replace", &addr, "dev", "eth0"])
                .output()?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).into_owned().into());
            }
            aliases.insert(listen.ip());
        }
        lb.set_route(&listen.to_string(), listen, backends)?;
    }
    Ok(())
}
