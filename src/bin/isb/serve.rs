//! `isb serve`: run, install or check the daemon, and its ingress.

use clap::ArgAction;
use clap::builder::BoolishValueParser;

use super::*;

#[derive(Args)]
pub(crate) struct ServeArgs {
    #[command(subcommand)]
    pub(crate) action: Option<ServeAction>,
    /// Addresses for remote MCP (`/mcp`), the web UI and `/healthz`
    /// (comma-separated): loopback, or a tailnet address with
    /// --superadmin-tailnet.
    #[arg(long, env = "ISB_SERVE_LISTEN", value_delimiter = ',')]
    pub(crate) listen: Vec<String>,
    /// Unix socket for the local CLI.
    #[arg(long = "serve-socket", env = "ISB_SERVE_SOCKET")]
    pub(crate) serve_socket: Option<PathBuf>,
    /// Where stack definitions are kept.
    #[arg(long, env = "ISB_SERVE_STATE_DIR")]
    pub(crate) state_dir: Option<PathBuf>,
    /// How often each service is reconciled and health-checked.
    #[arg(long, value_parser = dur, default_value = "5s")]
    pub(crate) interval: Duration,
    /// Instance starts and creates the stack controller runs at once,
    /// across every stack.
    #[arg(long, env = "ISB_START_CONCURRENCY", default_value_t = isb::stack::pacing::DEFAULT_CONCURRENCY, value_parser = clap::value_parser!(u32).range(1..))]
    pub(crate) start_concurrency: u32,
    /// Hold new starts while the host's io pressure (/proc/pressure/io,
    /// full avg10) is at or above this percentage; 0 turns it off.
    #[arg(long, env = "ISB_START_IO_PRESSURE", default_value_t = isb::stack::pacing::DEFAULT_IO_PRESSURE)]
    pub(crate) start_io_pressure: f64,
    /// The storage pool new root disks and new named volumes go on when
    /// their spec says `auto` (stacks, apps, builds, the registry), ahead of
    /// `incus-zfs` and `default`; it must exist. A volume that already exists
    /// is used on the pool it is on.
    #[arg(long, env = "ISB_STORAGE_POOL")]
    pub(crate) storage_pool: Option<String>,
    /// Cloudflare Access team domain (https://TEAM.cloudflareaccess.com).
    #[arg(long, env = "CF_ACCESS_TEAM_DOMAIN")]
    pub(crate) access_team_domain: Option<String>,
    /// Cloudflare Access application audience (AUD tag).
    #[arg(long, env = "CF_ACCESS_AUD")]
    pub(crate) access_aud: Option<String>,
    /// Serve remote MCP with no Access validation (local testing only).
    #[arg(long, env = "ISB_SERVE_ALLOW_UNAUTHENTICATED", value_parser = BoolishValueParser::new(), action = ArgAction::Set, num_args = 0..=1, require_equals = true, default_value = "false", default_missing_value = "true")]
    pub(crate) allow_unauthenticated: bool,
    /// Tools remote callers may use: names or globs, comma-separated.
    #[arg(long, env = "ISB_SERVE_ALLOW_TOOLS", default_value = "")]
    pub(crate) allow_tools: String,
    /// Tools hidden from remote callers (wins over --allow-tools).
    #[arg(long, env = "ISB_SERVE_DENY_TOOLS", default_value = "")]
    pub(crate) deny_tools: String,
    /// Host directories remote callers may bind-mount from (comma-separated).
    #[arg(long, env = "ISB_SERVE_BIND_ROOTS", value_delimiter = ',')]
    pub(crate) bind_root: Vec<PathBuf>,
    /// Host addresses remote callers may publish ports on, besides loopback.
    #[arg(long, env = "ISB_SERVE_PUBLISH_ADDRESSES", value_delimiter = ',')]
    pub(crate) publish_address: Vec<String>,
    /// Let remote callers create privileged containers.
    #[arg(long, env = "ISB_SERVE_ALLOW_PRIVILEGED", value_parser = BoolishValueParser::new(), action = ArgAction::Set, num_args = 0..=1, require_equals = true, default_value = "false", default_missing_value = "true")]
    pub(crate) allow_privileged: bool,
    /// Let remote callers use raw_config, raw_devices, incus_profiles,
    /// idmap maps and guest-bound ports.
    #[arg(long, env = "ISB_SERVE_ALLOW_RAW", value_parser = BoolishValueParser::new(), action = ArgAction::Set, num_args = 0..=1, require_equals = true, default_value = "false", default_missing_value = "true")]
    pub(crate) allow_raw: bool,
    /// Let remote callers reach every instance, not only managed ones.
    #[arg(long, env = "ISB_SERVE_ANY_INSTANCE", value_parser = BoolishValueParser::new(), action = ArgAction::Set, num_args = 0..=1, require_equals = true, default_value = "false", default_missing_value = "true")]
    pub(crate) any_instance: bool,
    /// Superadmins by tailnet identity: login names (someone@example.com)
    /// and node tags (tag:agents), comma-separated. They get the unix
    /// socket's reach from a tailnet --listen address.
    #[arg(long, env = "ISB_SUPERADMIN_TAILNET", value_name = "LIST")]
    pub(crate) superadmin_tailnet: Option<String>,
    /// Superadmins by Cloudflare Access identity: emails and service token
    /// client ids, comma-separated, exact. Needs Access and --public-url.
    #[arg(long, env = "ISB_SUPERADMIN_ACCESS", value_name = "LIST")]
    pub(crate) superadmin_access: Option<String>,
    /// Debug builds: every loopback request with no credential is a
    /// superadmin acting as this email (for developing isb).
    #[arg(long, env = "ISB_DEV_SUPERADMIN", value_name = "EMAIL", hide = true)]
    pub(crate) dev_superadmin: Option<String>,
    /// Where users reach isb (https://isb.example.com), for invitation and
    /// password-reset links.
    #[arg(long, env = "ISB_PUBLIC_URL")]
    pub(crate) public_url: Option<String>,
    /// A dead man's switch: GET this URL every --heartbeat-interval
    /// (healthchecks.io, Uptime Kuma push, ...), so an outside service
    /// alerts when the host or daemon dies. Its path is usually a token:
    /// prefer the environment variable to the flag.
    #[arg(long, env = "ISB_HEARTBEAT_URL", hide_env_values = true)]
    pub(crate) heartbeat_url: Option<String>,
    /// How often the heartbeat is sent.
    #[arg(long, env = "ISB_HEARTBEAT_INTERVAL", value_parser = dur, default_value = "60s")]
    pub(crate) heartbeat_interval: Duration,
    /// A browser session ends this long after sign-in.
    #[arg(long, env = "ISB_SESSION_MAX_AGE", value_parser = dur, default_value = "30d")]
    pub(crate) session_max_age: Duration,
    /// A browser session ends after this long unused.
    #[arg(long, env = "ISB_SESSION_IDLE", value_parser = dur, default_value = "7d")]
    pub(crate) session_idle: Duration,
    /// GitHub OAuth app client id (secret: ISB_GITHUB_CLIENT_SECRET in the
    /// environment, or a secret of that name in the default org).
    #[arg(long, env = "ISB_GITHUB_CLIENT_ID")]
    pub(crate) github_client_id: Option<String>,
    /// GitHub Enterprise Server: its web URL (default https://github.com).
    #[arg(long, env = "ISB_GITHUB_URL", hide = true)]
    pub(crate) github_url: Option<String>,
    /// GitHub Enterprise Server: its API URL (default https://api.github.com).
    #[arg(long, env = "ISB_GITHUB_API_URL", hide = true)]
    pub(crate) github_api_url: Option<String>,
    /// Google OAuth client id (secret: ISB_GOOGLE_CLIENT_SECRET, as for GitHub).
    #[arg(long, env = "ISB_GOOGLE_CLIENT_ID")]
    pub(crate) google_client_id: Option<String>,
    /// Generic OpenID Connect issuer (https://idp.example.com).
    #[arg(long, env = "ISB_OIDC_ISSUER")]
    pub(crate) oidc_issuer: Option<String>,
    /// Generic OIDC client id (secret: ISB_OIDC_CLIENT_SECRET, as for GitHub).
    #[arg(long, env = "ISB_OIDC_CLIENT_ID")]
    pub(crate) oidc_client_id: Option<String>,
    /// The generic OIDC button's label (default "SSO").
    #[arg(long, env = "ISB_OIDC_NAME")]
    pub(crate) oidc_name: Option<String>,
    /// Let a verified provider email make an account without an invitation.
    #[arg(long, env = "ISB_OPEN_SIGNUP", value_parser = BoolishValueParser::new(), action = ArgAction::Set, num_args = 0..=1, require_equals = true, default_value = "false", default_missing_value = "true")]
    pub(crate) open_signup: bool,
    /// How long the audit log keeps entries.
    #[arg(long, value_parser = dur, default_value = "90d", env = "ISB_AUDIT_RETENTION")]
    pub(crate) audit_retention: Duration,
    /// Record read-only tool calls too (secret reads always are).
    #[arg(long, env = "ISB_AUDIT_ALL", value_parser = BoolishValueParser::new(), action = ArgAction::Set, num_args = 0..=1, require_equals = true, default_value = "false", default_missing_value = "true")]
    pub(crate) audit_all: bool,
    /// How long the history keeps rows (controller and incus events).
    #[arg(long, value_parser = dur, default_value = "365d", env = "ISB_HISTORY_RETENTION")]
    pub(crate) history_retention: Duration,
    /// At most this many history rows; past it, the oldest go first.
    #[arg(long, default_value = "5000000", env = "ISB_HISTORY_MAX_ROWS")]
    pub(crate) history_max_rows: i64,
    /// Ingress: serve stack domains over plain HTTP here (and redirect
    /// HTTPS domains), e.g. 0.0.0.0:80. Turns the ingress on.
    #[arg(long, env = "ISB_INGRESS_HTTP", value_name = "ADDR")]
    pub(crate) ingress_http: Option<String>,
    /// Ingress: serve HTTPS domains here, e.g. 0.0.0.0:443. Turns the
    /// ingress on.
    #[arg(long, env = "ISB_INGRESS_HTTPS", value_name = "ADDR")]
    pub(crate) ingress_https: Option<String>,
    /// Ingress: serve Cloudflare-tunnel orgs even without public listeners.
    #[arg(long, env = "ISB_INGRESS_TUNNELS", value_parser = BoolishValueParser::new(), action = ArgAction::Set, num_args = 0..=1, require_equals = true, default_value = "false", default_missing_value = "true")]
    pub(crate) ingress_tunnels: bool,
    /// The port each tunnel org's listener takes on its bridge address.
    #[arg(long, env = "ISB_INGRESS_TUNNEL_PORT", default_value_t = isb::ingress::DEFAULT_TUNNEL_PORT)]
    pub(crate) ingress_tunnel_port: u16,
    /// A Cloudflare account whose tunnels isb manages for orgs set to
    /// `cloudflare_manage` plan or sync (repeatable; comma-separated in the
    /// variable). Its API token is the systemd credential
    /// `cloudflare-<ACCOUNT>` ($CREDENTIALS_DIRECTORY), never a flag or a
    /// variable, and no org can read it.
    #[arg(
        long,
        env = "ISB_CLOUDFLARE_ACCOUNTS",
        value_delimiter = ',',
        value_name = "ACCOUNT"
    )]
    pub(crate) cloudflare_account: Vec<String>,
    /// A tunnel isb never writes, whoever's token: the host's own locally
    /// managed tunnels, and those another controller owns (repeatable).
    #[arg(
        long,
        env = "ISB_CLOUDFLARE_DENY_TUNNELS",
        value_delimiter = ',',
        value_name = "TUNNEL"
    )]
    pub(crate) cloudflare_deny_tunnel: Vec<String>,
    /// What a tunnel isb creates for a platform-managed org is called: this,
    /// then the org's name.
    #[arg(long, env = "ISB_CLOUDFLARE_TUNNEL_PREFIX", default_value = "isb-")]
    pub(crate) cloudflare_tunnel_prefix: String,
    /// The port each org's instances reach isb's API and MCP on, on the
    /// org bridge's address (docs/reference/http-api.md#the-org-api-listener).
    #[arg(long, env = "ISB_ORG_API_PORT", default_value_t = isb::daemon::org_api::DEFAULT_PORT)]
    pub(crate) org_api_port: u16,
    /// Sandbox egress: connect to NAME at this address instead of resolving
    /// it, and allow it to be a private one: `NAME=IP[:PORT]`, comma-separated
    /// (docs/guides/egress.md).
    #[arg(
        long,
        env = "ISB_EGRESS_PINS",
        value_delimiter = ',',
        value_name = "NAME=IP"
    )]
    pub(crate) egress_pin: Vec<String>,
    /// Sandbox egress: PEM certificates to trust for the hosts a sandbox
    /// reaches, besides the system's (a private CA).
    #[arg(
        long,
        env = "ISB_EGRESS_CA",
        value_delimiter = ',',
        value_name = "FILE"
    )]
    pub(crate) egress_ca: Vec<PathBuf>,
    /// The public IPv4 address `host: auto` names resolve to (sslip.io);
    /// default: the default route's source address, if it is public.
    #[arg(long, env = "ISB_INGRESS_PUBLIC_IP", value_name = "IP")]
    pub(crate) ingress_public_ip: Option<String>,
    /// Who certificates come from: letsencrypt (default),
    /// letsencrypt-staging, internal (Caddy's own CA), or an ACME directory URL.
    #[arg(long, env = "ISB_ACME_CA", default_value = "letsencrypt")]
    pub(crate) acme_ca: String,
    /// The ACME account's contact email.
    #[arg(long, env = "ISB_ACME_EMAIL")]
    pub(crate) acme_email: Option<String>,
    /// A Caddy binary to run instead of the pinned release isb downloads.
    #[arg(long, env = "ISB_CADDY_BIN")]
    pub(crate) caddy_bin: Option<PathBuf>,
}

#[derive(Subcommand)]
pub(crate) enum ServeAction {
    /// Install (or update) `isb serve` as a systemd user service and start it,
    /// first running `isb host setup` through sudo on a host that has not had
    /// it. On macOS, where the daemon runs in the isb machine, install a
    /// LaunchAgent that starts the machine at login instead.
    Install {
        /// The loopback address to serve on (default: the env file's, else 127.0.0.1:8092).
        #[arg(long)]
        listen: Option<String>,
        /// macOS: the machine the LaunchAgent starts.
        #[arg(long, default_value = isb::machine::DEFAULT_NAME)]
        machine: String,
        /// Do not run `isb host setup` (it needs sudo).
        #[arg(long)]
        no_host_setup: bool,
        /// Install a system unit that runs as you, outside your user slice
        /// and its limits, with its own (/etc/systemd/system/isb.service;
        /// uses sudo). For a host where agents run as the same user.
        #[arg(long)]
        system: bool,
    },
}

#[expect(
    clippy::too_many_lines,
    reason = "predates the lint ratchet; split it when next changed"
)]
pub(crate) fn serve(ctx: &Ctx, a: ServeArgs) -> Result<u8> {
    use isb::daemon::{ServeConfig, policy::RemotePolicy};
    if cfg!(target_os = "macos") {
        let Some(ServeAction::Install {
            listen,
            machine,
            system,
            ..
        }) = a.action
        else {
            return Err(Error::Invalid(
                "on macOS, isb serve runs inside the isb machine, next to incus: create it with \
                 `isb machine init` (`isb machine status` shows its socket), and run \
                 `isb serve install` to start the machine at login"
                    .into(),
            ));
        };
        if system {
            return Err(Error::Invalid(
                "--system: on macOS the daemon runs in the isb machine, started by a LaunchAgent"
                    .into(),
            ));
        }
        if listen.is_some() {
            return Err(Error::Invalid(format!(
                "--listen: on macOS the daemon in the machine listens on {}",
                isb::machine::SERVE_LISTEN
            )));
        }
        let r = isb::machine::install_launch_agent(&machine)?;
        println!(
            "installed {} (runs {} machine start {})",
            r.plist.display(),
            r.exe.display(),
            r.machine
        );
        println!("isb serve socket: {}", r.serve_socket.display());
        println!("healthy at {}", r.health_url);
        return Ok(0);
    }
    if let Some(ServeAction::Install {
        listen,
        no_host_setup,
        system,
        ..
    }) = a.action
    {
        if crate::host::host_is_set_up() {
            println!("host setup: done before (`sudo isb host setup` redoes it)");
        } else if !no_host_setup {
            crate::host::host_setup_with_sudo()?;
        }
        let opts = isb::server::service::ServiceOptions {
            listen,
            health_timeout: None,
        };
        let r = if system {
            isb::server::system_service::install_system_service(&opts)?
        } else {
            isb::server::service::install_user_service(&opts)?
        };
        println!(
            "installed {} (runs {})",
            r.unit_path.display(),
            r.exe.display()
        );
        println!("settings: {}", r.env_path.display());
        println!("healthy at {}", r.health_url);
        if let Some(c) = &r.key_credential {
            println!("secrets key: systemd credential {}", c.display());
        }
        for n in r.notes {
            println!("note: {n}");
        }
        return Ok(0);
    }
    // A release build refuses to start with it set, rather than ignore it.
    isb::auth::dev::weak_passwords()?;
    let access = match (a.access_team_domain, a.access_aud) {
        (Some(t), Some(aud)) if !t.is_empty() && !aud.is_empty() => Some((t, aud)),
        (Some(t), None) | (None, Some(t)) if !t.is_empty() => {
            return Err(Error::Invalid(
                "Cloudflare Access needs both CF_ACCESS_TEAM_DOMAIN and CF_ACCESS_AUD".into(),
            ));
        }
        _ => None,
    };
    let mut ingress = ingress_config(
        a.ingress_http,
        a.ingress_https,
        a.ingress_tunnels,
        a.ingress_tunnel_port,
        a.ingress_public_ip,
        &a.acme_ca,
        a.acme_email,
        a.caddy_bin,
    )?;
    match ingress.as_mut() {
        Some(i) => {
            i.cloudflare_accounts = cloudflare_accounts(
                &a.cloudflare_account,
                std::env::var_os("CREDENTIALS_DIRECTORY")
                    .map(PathBuf::from)
                    .as_deref(),
            )?;
            // A name here would never match the id the guard compares, and
            // the guard would be off without a word.
            i.cloudflare_deny_tunnels = a
                .cloudflare_deny_tunnel
                .iter()
                .filter(|t| !t.trim().is_empty())
                .map(|t| {
                    isb::org::check_tunnel_id(t).map_err(|_| {
                        Error::Invalid(format!(
                            "--cloudflare-deny-tunnel {t:?}: a tunnel id (UUID), not a name"
                        ))
                    })
                })
                .collect::<Result<_>>()?;
            i.cloudflare_tunnel_prefix = a.cloudflare_tunnel_prefix;
        }
        None if !a.cloudflare_account.is_empty() => {
            return Err(Error::Invalid(
                "--cloudflare-account needs the ingress on (--ingress-tunnels)".into(),
            ));
        }
        None => {}
    }
    isb::plan::set_storage_pool(a.storage_pool.clone());
    let cfg = ServeConfig {
        listen: a
            .listen
            .into_iter()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        socket: a
            .serve_socket
            .unwrap_or_else(isb::server::default_socket_path),
        access,
        allow_unauthenticated: a.allow_unauthenticated,
        remote_tools: isb::server::ToolPolicy::from_lists(&a.allow_tools, &a.deny_tools),
        policy: RemotePolicy {
            allow_privileged: a.allow_privileged,
            allow_raw: a.allow_raw,
            bind_roots: a.bind_root,
            publish_addresses: a.publish_address,
            any_instance: a.any_instance,
        },
        state_dir: a.state_dir.unwrap_or_else(isb::daemon::default_state_dir),
        interval: a.interval,
        start_pacing: isb::stack::pacing::Pacing {
            concurrency: a.start_concurrency as usize,
            io_pressure: Some(a.start_io_pressure).filter(|p| *p > 0.0),
        },
        keys: isb::secrets::KeySources::from_env(),
        secrets_config: isb::secrets::SecretsConfig::default_path(),
        auth: isb::auth::AuthConfig {
            session_max_age: a.session_max_age,
            session_idle: a.session_idle,
            ..Default::default()
        },
        public_url: a.public_url.filter(|u| !u.is_empty()),
        // Client secrets never come from argv, where `ps` would show them.
        oauth: isb::auth::oauth::OAuthSettings {
            github_client_id: a.github_client_id,
            github_url: a.github_url,
            github_api_url: a.github_api_url,
            google_client_id: a.google_client_id,
            oidc_issuer: a.oidc_issuer,
            oidc_client_id: a.oidc_client_id,
            oidc_name: a.oidc_name,
            ..Default::default()
        }
        .secrets_from_env(),
        open_signup: a.open_signup,
        audit_retention: a.audit_retention,
        audit_all: a.audit_all,
        history_retention: a.history_retention,
        history_max_rows: a.history_max_rows,
        org_api_port: a.org_api_port,
        skills: vec![skill::skill()?],
        ingress,
        // Given but empty is refused: it would read as "superadmins on"
        // while granting nobody.
        superadmin_tailnet: a
            .superadmin_tailnet
            .as_deref()
            .map(isb::server::tailnet::AllowList::parse)
            .transpose()?,
        superadmin_access: a
            .superadmin_access
            .as_deref()
            .map(isb::daemon::superadmin::AccessAllowList::parse)
            .transpose()?,
        dev_superadmin: isb::auth::dev::superadmin(a.dev_superadmin.as_deref())?,
        heartbeat: match a.heartbeat_url.filter(|u| !u.trim().is_empty()) {
            Some(u) => Some(
                isb::monitor::heartbeat::Heartbeat::new(&u, a.heartbeat_interval)
                    .map_err(Error::Invalid)?,
            ),
            None => None,
        },
        egress_pins: a.egress_pin,
        egress_ca: a.egress_ca,
    };
    isb::daemon::serve(ctx.client(None), cfg)?;
    Ok(0)
}

/// Each platform Cloudflare account's API token, read from the systemd
/// credential `cloudflare-<ACCOUNT>`. A missing or empty one is refused at
/// start, rather than surfacing later as a sync that cannot authenticate.
pub(crate) fn cloudflare_accounts(
    ids: &[String],
    creds: Option<&std::path::Path>,
) -> Result<std::collections::BTreeMap<String, String>> {
    let mut out = std::collections::BTreeMap::new();
    for id in ids.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if !id.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(Error::Invalid(format!(
                "--cloudflare-account {id:?}: an account id, letters and digits only"
            )));
        }
        let Some(dir) = creds else {
            return Err(Error::Invalid(format!(
                "--cloudflare-account {id}: no $CREDENTIALS_DIRECTORY; give the token as the systemd credential cloudflare-{id}"
            )));
        };
        let path = dir.join(format!("cloudflare-{id}"));
        let token = std::fs::read_to_string(&path)
            .map_err(|e| {
                Error::Invalid(format!(
                    "--cloudflare-account {id}: {}: {e}",
                    path.display()
                ))
            })?
            .trim()
            .to_string();
        if token.is_empty() {
            return Err(Error::Invalid(format!(
                "--cloudflare-account {id}: {} is empty",
                path.display()
            )));
        }
        out.insert(id.to_string(), token);
    }
    Ok(out)
}

/// The ingress settings from `isb serve`'s flags; `None` when it is off.
#[expect(clippy::too_many_arguments)]
pub(crate) fn ingress_config(
    http: Option<String>,
    https: Option<String>,
    tunnels: bool,
    tunnel_port: u16,
    public_ip: Option<String>,
    ca: &str,
    email: Option<String>,
    caddy_bin: Option<PathBuf>,
) -> Result<Option<isb::ingress::IngressConfig>> {
    let addr = |flag: &str, v: Option<String>| -> Result<Option<std::net::SocketAddr>> {
        match v.filter(|s| !s.is_empty()) {
            None => Ok(None),
            Some(s) => {
                // `:80` means every address, as Caddy spells it.
                let full = if s.starts_with(':') {
                    format!("0.0.0.0{s}")
                } else {
                    s
                };
                full.parse().map(Some).map_err(|_| {
                    Error::Invalid(format!("{flag} {full:?}: want IP:PORT, e.g. 0.0.0.0:443"))
                })
            }
        }
    };
    let http = addr("--ingress-http", http)?;
    let https = addr("--ingress-https", https)?;
    if http.is_none() && https.is_none() && !tunnels {
        return Ok(None);
    }
    let public_ip = match public_ip.filter(|s| !s.is_empty()) {
        Some(s) => Some(s.parse().map_err(|_| {
            Error::Invalid(format!("--ingress-public-ip {s:?}: not an IP address"))
        })?),
        None => isb::ingress::detect_public_ip(),
    };
    Ok(Some(isb::ingress::IngressConfig {
        http,
        https,
        ca: isb::ingress::caddy::Ca::parse(ca)?,
        email: email.filter(|e| !e.is_empty()),
        public_ip,
        tunnel_port,
        caddy_bin,
        ..Default::default()
    }))
}

pub(crate) fn ingress_status(json: bool) -> Result<u8> {
    let r = call("ingress_status", serde_json::json!({}), SHORT)?;
    if json {
        print_json(&r);
        return Ok(0);
    }
    if r["enabled"] != true {
        println!("{}", r["message"].as_str().unwrap_or("ingress off"));
        return Ok(0);
    }
    let caddy = &r["caddy"];
    println!(
        "edge: caddy {} {} (http {}, https {}, ca {}){}",
        caddy["version"].as_str().unwrap_or("?"),
        if caddy["running"] == true {
            "running"
        } else {
            "down"
        },
        r["http"].as_str().unwrap_or("-"),
        r["https"].as_str().unwrap_or("-"),
        r["ca"].as_str().unwrap_or("-"),
        r["error"]
            .as_str()
            .or(caddy["last_error"].as_str())
            .map(|e| format!(": {e}"))
            .unwrap_or_default()
    );
    let mut rows = vec![vec![
        "URL".to_string(),
        "STACK".into(),
        "SERVICE".into(),
        "STATE".into(),
        "CERT".into(),
        "UPSTREAMS".into(),
    ]];
    for x in r["routes"].as_array().into_iter().flatten() {
        let d = &x["domain"];
        rows.push(vec![
            d["url"].as_str().unwrap_or("").to_string(),
            format!(
                "{}/{}",
                x["org"].as_str().unwrap_or(""),
                x["stack"].as_str().unwrap_or("")
            ),
            x["service"].as_str().unwrap_or("").into(),
            d["state"].as_str().unwrap_or("").into(),
            d["cert"].as_str().unwrap_or("").into(),
            d["upstreams"]
                .as_array()
                .map(|a| a.len())
                .unwrap_or(0)
                .to_string(),
        ]);
    }
    table(rows);
    for c in r["conflicts"].as_array().into_iter().flatten() {
        eprintln!(
            "conflict: {}/{} {}: {}",
            c["stack"].as_str().unwrap_or(""),
            c["service"].as_str().unwrap_or(""),
            c["host"].as_str().unwrap_or(""),
            c["reason"].as_str().unwrap_or("")
        );
    }
    for c in r["refused"].as_array().into_iter().flatten() {
        eprintln!(
            "refused: {}/{}: {}",
            c["stack"].as_str().unwrap_or(""),
            c["service"].as_str().unwrap_or(""),
            c["reason"].as_str().unwrap_or("")
        );
    }
    for t in r["tunnels"].as_array().into_iter().flatten() {
        eprintln!(
            "tunnel {}: origin {}, cloudflared {}, {}{}",
            t["org"].as_str().unwrap_or(""),
            t["origin"].as_str().unwrap_or("-"),
            if t["stack"] == true {
                "deployed"
            } else {
                "not deployed"
            },
            tunnel_mode(t),
            t["error"]
                .as_str()
                .map(|e| format!(": {e}"))
                .unwrap_or_default()
        );
        if let Some(line) = sync_summary(&t["last_sync"]) {
            eprintln!("  {line}");
        }
        for line in sync_details(&t["last_sync"]) {
            eprintln!("  {line}");
        }
    }
    Ok(0)
}

/// Who manages a tunnel's rules and DNS, as `isb ingress` says it.
fn tunnel_mode(t: &serde_json::Value) -> &'static str {
    if t["platform_managed"] == true && t["last_sync"]["planned"] == true {
        "platform-managed, plan only: nothing written"
    } else if t["platform_managed"] == true {
        "rules and DNS managed by isb with the platform's credential"
    } else if t["api_managed"] == true {
        "rules and DNS managed by isb"
    } else {
        "rules and DNS set in the Cloudflare dashboard"
    }
}

/// One line for a tunnel's last sync or plan: what its table and DNS
/// gain and lose. `None` when it changed nothing.
fn sync_summary(r: &serde_json::Value) -> Option<String> {
    let list = |k: &str| -> Vec<String> {
        r[k].as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    };
    let mut parts = Vec::new();
    for (k, label) in [
        ("table_added", "table +"),
        ("table_removed", "table -"),
        ("created", "DNS +"),
        ("updated", "DNS ~"),
        ("deleted", "DNS -"),
        ("unprotected", "no Access: "),
    ] {
        let v = list(k);
        if !v.is_empty() {
            parts.push(format!("{label}{}", v.join(" ")));
        }
    }
    if parts.is_empty() {
        return None;
    }
    let verb = if r["planned"] == true {
        "plan, nothing written"
    } else {
        "last sync"
    };
    Some(format!("{verb}: {}", parts.join("; ")))
}

/// One line per hostname a tunnel's last sync withheld, and per rule it kept
/// for someone else.
fn sync_details(r: &serde_json::Value) -> Vec<String> {
    let lines = |k: &str, label: &str| -> Vec<String> {
        r[k].as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(|s| format!("{label}{s}")))
            .collect()
    };
    let mut out = lines("skipped", "skipped: ");
    out.extend(lines("kept", "kept, not isb's: "));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn withheld_hostnames_and_kept_rules_are_listed() {
        let r = serde_json::json!({
            "skipped": ["a.example.com: not published: no Access application covers it"],
            "kept": ["b.example.com -> http://10.0.0.9:80"],
        });
        assert_eq!(
            sync_details(&r),
            vec![
                "skipped: a.example.com: not published: no Access application covers it",
                "kept, not isb's: b.example.com -> http://10.0.0.9:80",
            ]
        );
        assert!(sync_details(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn a_plan_says_it_wrote_nothing() {
        let r = serde_json::json!({"planned": true, "table_removed": ["pm.example.com"], "created": []});
        assert_eq!(
            sync_summary(&r).unwrap(),
            "plan, nothing written: table -pm.example.com"
        );
        assert!(sync_summary(&serde_json::json!({"planned": false})).is_none());
    }

    #[test]
    fn cloudflare_account_tokens_come_from_credentials() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("cloudflare-acc1"), "tok-1\n").unwrap();
        std::fs::write(d.path().join("cloudflare-acc2"), "  ").unwrap();
        let m = cloudflare_accounts(&["acc1".into()], Some(d.path())).unwrap();
        assert_eq!(m["acc1"], "tok-1");
        assert!(cloudflare_accounts(&["acc2".into()], Some(d.path())).is_err());
        assert!(cloudflare_accounts(&["acc3".into()], Some(d.path())).is_err());
        assert!(cloudflare_accounts(&["acc1".into()], None).is_err());
        assert!(cloudflare_accounts(&["../x".into()], Some(d.path())).is_err());
        assert!(cloudflare_accounts(&[], None).unwrap().is_empty());
    }

    #[derive(Parser)]
    struct Wrap {
        #[command(flatten)]
        serve: ServeArgs,
    }

    fn parse(args: &[&str], env: &[(&str, &str)]) -> Result<bool, clap::Error> {
        // clap reads the real environment; set it for this call only.
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for (k, v) in env {
            // SAFETY: serialised by LOCK; no other test touches these.
            unsafe { std::env::set_var(k, v) };
        }
        let r = Wrap::try_parse_from(std::iter::once("isb").chain(args.iter().copied()))
            .map(|w| w.serve.ingress_tunnels);
        for (k, _) in env {
            // SAFETY: as above.
            unsafe { std::env::remove_var(k) };
        }
        r
    }

    #[test]
    fn booleans_take_the_usual_spellings_from_the_environment() {
        for v in ["1", "true", "TRUE", "yes", "On", "y"] {
            assert!(parse(&[], &[("ISB_INGRESS_TUNNELS", v)]).unwrap(), "{v}");
        }
        for v in ["0", "false", "No", "OFF", "n"] {
            assert!(!parse(&[], &[("ISB_INGRESS_TUNNELS", v)]).unwrap(), "{v}");
        }
        assert!(!parse(&[], &[]).unwrap());
    }

    #[test]
    fn booleans_take_the_usual_spellings_on_the_command_line() {
        assert!(parse(&["--ingress-tunnels"], &[]).unwrap());
        assert!(parse(&["--ingress-tunnels=yes"], &[]).unwrap());
        assert!(!parse(&["--ingress-tunnels=0"], &[]).unwrap());
        assert!(!parse(&["--ingress-tunnels=off"], &[]).unwrap());
    }

    #[test]
    fn nonsense_is_rejected_clearly() {
        let e = parse(&[], &[("ISB_INGRESS_TUNNELS", "maybe")]).unwrap_err();
        let m = e.to_string();
        assert!(
            m.contains("maybe") && m.contains("--ingress-tunnels"),
            "{m}"
        );
    }
}
