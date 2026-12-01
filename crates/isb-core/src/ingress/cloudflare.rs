//! The Cloudflare Tunnel provider: an org's hostnames reach its services
//! through the org's own cloudflared instead of public listeners.
//!
//! - The org stores a remotely-managed tunnel's token as the secret
//!   `cloudflare-tunnel-token`. isb runs cloudflared as a stack in the org
//!   ([`tunnel_stack`]): an OCI image pinned by digest, unprivileged, on the
//!   org's bridge behind the org's ACL. It never runs on the host, where a
//!   tunnel configured from the Cloudflare dashboard could reach the host's
//!   loopback services and sockets.
//! - cloudflared sends the org's hostnames to the org's Caddy listener on
//!   the bridge address (`http://<gateway>:<tunnel port>`), which routes
//!   them like the public edge does.
//! - With the secret `cloudflare-api-token` as well, isb manages the
//!   tunnel's ingress rules and the hostnames' CNAMEs through the API
//!   ([`sync`]); without it, the org points the hostnames at the origin URL
//!   in the dashboard itself.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Error, Result};

/// The org secret holding the tunnel token.
pub const TOKEN_SECRET: &str = "cloudflare-tunnel-token";
/// The org secret holding an API token (Tunnel edit, DNS edit).
pub const API_TOKEN_SECRET: &str = "cloudflare-api-token";
/// The stack isb runs cloudflared in, in each tunnel org.
pub const TUNNEL_STACK: &str = "isb-tunnel";
/// cloudflared 2026.9.3, by the digest of its multi-arch index.
pub const CLOUDFLARED_IMAGE: &str = "docker:cloudflare/cloudflared@sha256:072c067d25ccbe61d46e18f0d0723255f2bb5304f7317caa95b27031520ff92c";
pub const API_BASE: &str = "https://api.cloudflare.com/client/v4";
/// Marks the DNS records isb made, so it only ever deletes its own.
pub const RECORD_COMMENT: &str = "managed by isb ingress";

/// What a tunnel token says: account and tunnel ids (and a secret we never
/// look at).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelToken {
    pub account: String,
    pub tunnel: String,
}

/// Decode a tunnel token: base64 of `{"a": account, "t": tunnel, "s": ...}`.
pub fn parse_token(token: &str) -> Result<TunnelToken> {
    let t = token.trim();
    let raw = base64::engine::general_purpose::STANDARD
        .decode(t)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(t))
        .map_err(|_| Error::invalid("the tunnel token is not base64"))?;
    #[derive(Deserialize)]
    struct T {
        a: String,
        t: String,
    }
    let v: T = serde_json::from_slice(&raw)
        .map_err(|_| Error::invalid("the tunnel token is not a Cloudflare tunnel token"))?;
    Ok(TunnelToken {
        account: v.a,
        tunnel: v.t,
    })
}

/// The compose file of an org's cloudflared stack.
pub fn tunnel_stack() -> crate::spec::ComposeFile {
    let y = format!(
        r#"
secrets:
  tunnel_token: {{external: true, name: {TOKEN_SECRET}}}
services:
  cloudflared:
    image: "{CLOUDFLARED_IMAGE}"
    command: [cloudflared, --no-autoupdate, tunnel, run]
    environment:
      TUNNEL_TOKEN: {{secret: tunnel_token}}
    labels: {{isb.ingress: tunnel}}
"#
    );
    serde_yaml_ng::from_str(&y).expect("the tunnel stack parses")
}

/// A Cloudflare API client. Make one per sync pass: it remembers the zones
/// it has looked up for as long as it lives.
pub struct Api {
    base: String,
    token: String,
    agent: ureq::Agent,
    /// `GET /zones?name=` answers by name: a zone id, or `None` when
    /// Cloudflare has no zone by that name. A pass asks for the same few
    /// zones once per hostname otherwise.
    zones: Mutex<HashMap<String, Option<String>>>,
}

/// How long one Cloudflare call may take, end to end.
const CALL_TIMEOUT: Duration = Duration::from_secs(20);

/// How one HTTP exchange failed: before a response, or while reading the
/// body of one with this status.
enum Transport {
    Call(ureq::Error),
    Body(u16, ureq::Error),
}

impl Transport {
    fn timed_out(&self) -> bool {
        matches!(self, Transport::Call(e) | Transport::Body(_, e) if matches!(e, ureq::Error::Timeout(_)))
    }

    fn message(&self) -> String {
        match self {
            Transport::Call(e) => e.to_string(),
            Transport::Body(status, e) => format!("HTTP {status}: {e}"),
        }
    }
}

/// What [`sync`] changed.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncReport {
    pub ingress_rules: usize,
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub deleted: Vec<String>,
    /// Hostnames left alone, and why (a record isb did not make, no zone).
    pub skipped: Vec<String>,
    /// [`Mode::Plan`]: what is listed above would have been done; nothing was.
    pub planned: bool,
    /// Hostnames the tunnel's table gains and loses.
    pub table_added: Vec<String>,
    pub table_removed: Vec<String>,
    /// The table already said exactly this, so it was not written.
    pub table_unchanged: bool,
    /// Live hostnames no Access application covers and not declared public:
    /// kept, since removing them would take them down, and reported.
    pub unprotected: Vec<String>,
    /// With [`Guards::keep_foreign`]: rules isb did not write, kept as they
    /// are when the table is replaced.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<String>,
}

/// How far [`sync`] may go.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Write the table and the records.
    #[default]
    Sync,
    /// Read everything and report the difference; write nothing.
    Plan,
}

/// What [`sync`] refuses before it writes. A refusal is an error and
/// writes nothing.
#[derive(Debug, Clone, Default)]
pub struct Guards {
    /// Tunnels nothing in isb may write: the host's own, locally managed
    /// tunnels and those another controller owns.
    pub deny_tunnels: Vec<String>,
    /// Keep the live rules isb did not write: a row for a hostname the org
    /// does not claim and isb did not publish, and any rule of another shape
    /// (a path, another origin, `originRequest` settings, another catch-all).
    /// They go back first, unchanged, when the table is replaced, so a rule
    /// added by hand outside isb is never deleted. A claimed hostname such a
    /// rule already routes whole is withheld and reported skipped; every
    /// other hostname is still published.
    pub keep_foreign: bool,
    /// Publish a hostname only once a self-hosted Access application covers
    /// it, unless it is in [`SyncPlan::public`]. A hostname whose route went
    /// out first is a window in which the origin answers anyone.
    pub require_access: bool,
}

/// Whether `pattern` (an exact hostname, or `*.suffix` for one label)
/// names `host`.
fn host_matches(pattern: &str, host: &str) -> bool {
    match pattern.strip_prefix("*.") {
        Some(suffix) => host
            .strip_suffix(suffix)
            .and_then(|l| l.strip_suffix('.'))
            .is_some_and(|label| !label.is_empty() && !label.contains('.')),
        None => pattern == host,
    }
}

/// The hostnames an Access application covers whole: the host part of each
/// of its domains (`domain`, `self_hosted_domains`, `destinations[].uri`)
/// whose path is empty or `*`. An application on one path leaves the rest of
/// the host open, and one with a Bypass policy lets anyone through, so
/// neither counts. One with no policies at all admits nobody, which does.
fn covered_hosts(app: &Value) -> Vec<String> {
    let bypass = app["policies"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|p| p["decision"] == "bypass");
    if bypass {
        return Vec::new();
    }
    let mut domains: Vec<&str> = app["self_hosted_domains"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    domains.extend(
        app["destinations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["uri"].as_str()),
    );
    if let Some(d) = app["domain"].as_str() {
        domains.push(d);
    }
    domains
        .into_iter()
        .filter_map(|d| {
            let (host, path) = d.split_once('/').unwrap_or((d, ""));
            matches!(path, "" | "*").then(|| host.to_ascii_lowercase())
        })
        .collect()
}

impl Api {
    pub fn new(base: &str, token: &str) -> Api {
        Api::with_timeout(base, token, CALL_TIMEOUT)
    }

    fn with_timeout(base: &str, token: &str, timeout: Duration) -> Api {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .user_agent(concat!("isb/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Api {
            base: base.trim_end_matches('/').to_string(),
            token: token.trim().to_string(),
            agent,
            zones: Mutex::default(),
        }
    }

    /// One call; `result` of a `success: true` envelope.
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        Ok(self.envelope(method, path, body)?["result"].clone())
    }

    /// One call; the whole `success: true` envelope, `result_info` included.
    fn envelope(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let url = format!("{}{path}", self.base);
        let step = format!("cloudflare {method} {path}");
        let fail = |m: String| Error::OperationFailed {
            step: step.clone(),
            message: m,
        };
        let auth = format!("Bearer {}", self.token);
        let payload = match body {
            Some(b) => serde_json::to_vec(b)?,
            None => Vec::new(),
        };
        if !matches!(method, "GET" | "DELETE" | "PUT" | "POST") {
            return Err(fail("bad request".into()));
        }
        // A GET that times out is asked once more: Cloudflare's API now and
        // then stalls a call past the timeout (seen as `timeout: global`,
        // sometimes after a 200's headers), and a sync pass that fails on
        // one stalled read fails the whole org. Writes are not repeated: a
        // POST that timed out may have landed.
        let attempts = if method == "GET" { 2 } else { 1 };
        let mut tries = 0;
        let (status, text) = loop {
            tries += 1;
            match self.send(method, &url, &auth, &payload) {
                Err(e) if tries < attempts && e.timed_out() => {}
                Err(e) => return Err(fail(e.message())),
                Ok(r) => break r,
            }
        };
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| fail(format!("HTTP {status}: not JSON ({e})")))?;
        if v["success"].as_bool() != Some(true) {
            let errs: Vec<String> = v["errors"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|e| format!("{} ({})", e["message"].as_str().unwrap_or("?"), e["code"]))
                .collect();
            return Err(fail(format!("HTTP {status}: {}", errs.join("; "))));
        }
        Ok(v)
    }

    /// One HTTP exchange: the status and the body as text.
    fn send(
        &self,
        method: &str,
        url: &str,
        auth: &str,
        payload: &[u8],
    ) -> std::result::Result<(u16, String), Transport> {
        let resp = match method {
            "GET" => self.agent.get(url).header("Authorization", auth).call(),
            "DELETE" => self.agent.delete(url).header("Authorization", auth).call(),
            "PUT" => self
                .agent
                .put(url)
                .header("Authorization", auth)
                .header("Content-Type", "application/json")
                .send(payload),
            "POST" => self
                .agent
                .post(url)
                .header("Authorization", auth)
                .header("Content-Type", "application/json")
                .send(payload),
            _ => unreachable!("envelope checks the method"),
        };
        let mut resp = resp.map_err(Transport::Call)?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .with_config()
            .limit(8 << 20)
            .read_to_string()
            .map_err(|e| Transport::Body(status, e))?;
        Ok((status, text))
    }

    /// The id of the account's live tunnel named `name`, if it has one.
    pub fn find_tunnel(&self, account: &str, name: &str) -> Result<Option<String>> {
        let r = self.call(
            "GET",
            &format!(
                "/accounts/{}/cfd_tunnel?is_deleted=false&name={}",
                seg(account),
                seg(name)
            ),
            None,
        )?;
        Ok(r.as_array()
            .and_then(|a| a.first())
            .and_then(|t| t["id"].as_str())
            .map(str::to_string))
    }

    /// A new remotely managed tunnel named `name`; its id.
    pub fn new_tunnel(&self, account: &str, name: &str) -> Result<String> {
        let t = self.call(
            "POST",
            &format!("/accounts/{}/cfd_tunnel", seg(account)),
            Some(&json!({"name": name, "config_src": "cloudflare"})),
        )?;
        t["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| Error::Protocol("cloudflare: a created tunnel without an id".into()))
    }

    /// The token cloudflared runs a tunnel with.
    pub fn tunnel_token(&self, account: &str, id: &str) -> Result<String> {
        let token = self.call(
            "GET",
            &format!("/accounts/{}/cfd_tunnel/{}/token", seg(account), seg(id)),
            None,
        )?;
        token
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| Error::Protocol(format!("cloudflare: no token for tunnel {id}")))
    }

    /// Every hostname pattern the account's self-hosted Access applications
    /// cover whole (`covered_hosts`).
    pub fn access_hosts(&self, account: &str) -> Result<Vec<String>> {
        /// More pages than any account should have: a listing that does not
        /// end is an error, not a hang of the ingress loop.
        const MAX_PAGES: u64 = 50;
        let mut out = Vec::new();
        let mut page = 1;
        loop {
            let v = self.envelope(
                "GET",
                &format!(
                    "/accounts/{}/access/apps?per_page=100&page={page}",
                    seg(account)
                ),
                None,
            )?;
            for a in v["result"].as_array().into_iter().flatten() {
                if a["type"] == "self_hosted" {
                    out.extend(covered_hosts(a));
                }
            }
            let total = v["result_info"]["total_pages"].as_u64().unwrap_or(1);
            if page >= total {
                return Ok(out);
            }
            if page >= MAX_PAGES {
                return Err(Error::Protocol(format!(
                    "cloudflare: Access applications run past {MAX_PAGES} pages"
                )));
            }
            page += 1;
        }
    }

    /// Replace the tunnel's ingress rules with `ingress`, in order (the last
    /// must be a catch-all).
    pub fn put_ingress(&self, account: &str, tunnel: &str, ingress: &[Value]) -> Result<()> {
        self.call(
            "PUT",
            &format!(
                "/accounts/{}/cfd_tunnel/{}/configurations",
                seg(account),
                seg(tunnel)
            ),
            Some(&json!({"config": {"ingress": ingress}})),
        )?;
        Ok(())
    }

    /// The tunnel's `config_src`: `cloudflare` for a remotely managed
    /// tunnel, `local` for one whose cloudflared reads a config file.
    pub fn config_src(&self, account: &str, tunnel: &str) -> Result<String> {
        let t = self.call(
            "GET",
            &format!("/accounts/{}/cfd_tunnel/{}", seg(account), seg(tunnel)),
            None,
        )?;
        Ok(t["config_src"].as_str().unwrap_or_default().to_string())
    }

    /// The tunnel's current table, one [`LiveRule`] per rule; the catch-all
    /// has no hostname.
    pub fn ingress(&self, account: &str, tunnel: &str) -> Result<Vec<LiveRule>> {
        let c = self.call(
            "GET",
            &format!(
                "/accounts/{}/cfd_tunnel/{}/configurations",
                seg(account),
                seg(tunnel)
            ),
            None,
        )?;
        Ok(c["config"]["ingress"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| LiveRule {
                host: r["hostname"].as_str().map(str::to_string),
                path: r["path"]
                    .as_str()
                    .filter(|p| !p.is_empty())
                    .map(str::to_string),
                service: r["service"].as_str().unwrap_or_default().to_string(),
                origin_request: r["originRequest"]
                    .as_object()
                    .is_some_and(|o| !o.is_empty()),
                raw: r.clone(),
            })
            .collect())
    }

    /// The zone a hostname is in: the longest suffix Cloudflare has a zone
    /// for.
    pub fn zone_for(&self, host: &str) -> Result<Option<String>> {
        let h = host.trim_start_matches("*.");
        let labels: Vec<&str> = h.split('.').collect();
        for i in 0..labels.len().saturating_sub(1) {
            let name = labels[i..].join(".");
            if let Some(id) = self.zone_named(&name)? {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// The id of the zone called `name`, if Cloudflare has one; asked once
    /// per [`Api`].
    fn zone_named(&self, name: &str) -> Result<Option<String>> {
        if let Some(z) = self
            .zones
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
        {
            return Ok(z.clone());
        }
        let r = self.call("GET", &format!("/zones?name={}", seg(name)), None)?;
        let id = r
            .as_array()
            .and_then(|a| a.first())
            .and_then(|z| z["id"].as_str())
            .map(str::to_string);
        self.zones
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_string(), id.clone());
        Ok(id)
    }

    fn records(&self, zone: &str, query: &str) -> Result<Vec<Value>> {
        let r = self.call(
            "GET",
            &format!("/zones/{}/dns_records?per_page=100&{query}", seg(zone)),
            None,
        )?;
        Ok(r.as_array().cloned().unwrap_or_default())
    }
}

/// One rule of a tunnel's live table.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveRule {
    pub host: Option<String>,
    pub path: Option<String>,
    pub service: String,
    /// The rule carries `originRequest` settings.
    pub origin_request: bool,
    /// The rule as Cloudflare returned it, written back unchanged when kept.
    pub raw: Value,
}

impl LiveRule {
    /// How a refusal names the rule: hostname, path, then where it goes.
    fn describe(&self) -> String {
        let mut d = self.host.clone().unwrap_or_else(|| "(catch-all)".into());
        if let Some(p) = &self.path {
            d.push(' ');
            d.push_str(p);
        }
        d.push_str(" -> ");
        d.push_str(&self.service);
        if self.origin_request {
            d.push_str(" (with originRequest)");
        }
        d
    }
}

impl LiveRule {
    /// Whether isb writes rules of this shape: one plain row per hostname to
    /// the org's origin, or the 404 catch-all. Any other (a path, another
    /// origin, `originRequest` settings, another catch-all) is someone
    /// else's.
    fn isb_shaped(&self, origin: &str) -> bool {
        !self.origin_request
            && self.path.is_none()
            && match &self.host {
                Some(_) => self.service == origin,
                None => self.service == "http_status:404",
            }
    }
}

/// The row isb writes for a hostname.
fn isb_rule(host: &str, origin: &str) -> Value {
    json!({"hostname": host, "service": origin, "originRequest": {}})
}

/// Keep only the hostnames an Access application covers or the org declares
/// public. A live one that is neither stays, reported unprotected; a new one
/// is withheld and reported skipped.
fn withhold_unprotected(
    api: &Api,
    plan: &SyncPlan,
    hosts: &mut Vec<String>,
    live_hosts: &[String],
    report: &mut SyncReport,
) -> Result<()> {
    let covered = api.access_hosts(&plan.account)?;
    let protected = |h: &str| {
        plan.public
            .iter()
            .chain(&covered)
            .any(|p| host_matches(p, h))
    };
    let mut withheld = Vec::new();
    for h in hosts.iter() {
        if protected(h) {
            continue;
        }
        if live_hosts.contains(h) {
            report.unprotected.push(h.clone());
        } else {
            withheld.push(h.clone());
        }
    }
    for h in &withheld {
        report.skipped.push(format!(
            "{h}: not published: no Access application covers it and it is not declared public"
        ));
    }
    hosts.retain(|h| !withheld.contains(h));
    Ok(())
}

/// Percent-encode a path or query segment.
fn seg(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// What an org asks of the API.
#[derive(Debug, Clone, Default)]
pub struct SyncPlan {
    pub account: String,
    pub tunnel: String,
    /// The zone all hostnames are in; looked up per hostname when unset.
    pub zone: Option<String>,
    pub hosts: Vec<String>,
    /// `http://<gateway>:<port>`.
    pub origin: String,
    pub mode: Mode,
    pub guards: Guards,
    /// Hostname patterns published without Access, as a platform admin
    /// declared them (`isb org update --cloudflare-public`).
    pub public: Vec<String>,
}

/// What [`table`] settled.
struct Table {
    /// The hostnames isb routes, sorted.
    hosts: Vec<String>,
    /// Hostnames only kept rules route: their CNAMEs must stay.
    kept_hosts: Vec<String>,
}

/// Whether isb published `host` on the tunnel: its CNAME carries isb's
/// comment. Read from DNS, so it holds across restarts.
fn published_by_isb(api: &Api, plan: &SyncPlan, host: &str) -> Result<bool> {
    let target = format!("{}.cfargotunnel.com", plan.tunnel);
    let zone = match &plan.zone {
        Some(z) => Some(z.clone()),
        None => api.zone_for(host)?,
    };
    Ok(match zone {
        Some(z) => api
            .records(&z, &format!("name={}", seg(host)))?
            .iter()
            .any(|r| r["content"] == json!(target) && r["comment"] == json!(RECORD_COMMENT)),
        None => false,
    })
}

/// Someone else's rules in a live table, which [`Guards::keep_foreign`] keeps.
#[derive(Default)]
struct Foreign<'a> {
    /// In their live order.
    kept: Vec<&'a LiveRule>,
    /// Their catch-all, which stays last.
    catch_all: Option<&'a LiveRule>,
    /// Claimed hostnames a kept rule routes whole, withheld from `hosts`.
    shadowed: Vec<String>,
}

/// Find the rules isb did not write, and withhold from `hosts` (reported
/// skipped) each claimed hostname one of them routes whole, which would never
/// reach isb's row after it.
fn foreign<'a>(
    api: &Api,
    plan: &SyncPlan,
    rules: &'a [LiveRule],
    hosts: &mut Vec<String>,
    report: &mut SyncReport,
) -> Result<Foreign<'a>> {
    let mut f = Foreign::default();
    for r in rules {
        let shaped = r.isb_shaped(&plan.origin);
        match &r.host {
            None if shaped => {}
            None if r.path.is_none() => f.catch_all = Some(r),
            Some(h) if shaped => {
                if !hosts.contains(h) && !published_by_isb(api, plan, h)? {
                    f.kept.push(r);
                }
            }
            _ => f.kept.push(r),
        }
    }
    let shadowed: Vec<(String, String)> = hosts
        .iter()
        .filter_map(|h| {
            f.kept
                .iter()
                .find(|r| {
                    r.path.is_none()
                        && !r.isb_shaped(&plan.origin)
                        && r.host.as_deref().is_some_and(|p| host_matches(p, h))
                })
                .map(|r| (h.clone(), r.describe()))
        })
        .collect();
    for (h, d) in &shadowed {
        report.skipped.push(format!(
            "{h}: not published: the tunnel's table routes it with a rule isb did not write ({d}); remove that rule for isb to publish it"
        ));
    }
    hosts.retain(|h| !shadowed.iter().any(|(s, _)| s == h));
    report.kept = f
        .kept
        .iter()
        .chain(f.catch_all.iter())
        .map(|r| r.describe())
        .collect();
    f.shadowed = shadowed.into_iter().map(|(h, _)| h).collect();
    Ok(f)
}

/// The guards, then the tunnel's table: refuses, or writes it (unless it is
/// unchanged or this is a plan) and returns the hostnames it routes.
fn table(api: &Api, plan: &SyncPlan, report: &mut SyncReport) -> Result<Table> {
    let refuse = |m: String| Error::Forbidden(format!("cloudflare tunnel {}: {m}", plan.tunnel));
    if plan
        .guards
        .deny_tunnels
        .iter()
        .any(|t| t.eq_ignore_ascii_case(&plan.tunnel))
    {
        return Err(refuse("on the deny list; isb never writes it".into()));
    }
    let src = api.config_src(&plan.account, &plan.tunnel)?;
    if src != "cloudflare" {
        return Err(refuse(format!(
            "config_src is {src:?}, not \"cloudflare\": writing its configuration would convert a locally managed tunnel to remotely managed, with no way back"
        )));
    }
    let mut hosts = plan.hosts.clone();
    hosts.sort();
    hosts.dedup();
    let rules = api.ingress(&plan.account, &plan.tunnel)?;
    let mut live_hosts: Vec<String> = rules.iter().filter_map(|r| r.host.clone()).collect();
    live_hosts.sort();
    live_hosts.dedup();
    let Foreign {
        kept,
        catch_all,
        shadowed: shadowed_hosts,
    } = if plan.guards.keep_foreign {
        foreign(api, plan, &rules, &mut hosts, report)?
    } else {
        Foreign::default()
    };
    let mut kept_hosts: Vec<String> = kept
        .iter()
        .filter_map(|r| r.host.clone())
        .chain(shadowed_hosts)
        .collect();
    kept_hosts.sort();
    kept_hosts.dedup();
    if plan.guards.require_access {
        withhold_unprotected(api, plan, &mut hosts, &live_hosts, report)?;
    }
    report.table_removed = live_hosts
        .iter()
        .filter(|h| !hosts.contains(h) && !kept_hosts.contains(h))
        .cloned()
        .collect();
    report.table_added = hosts
        .iter()
        .filter(|h| !live_hosts.contains(h))
        .cloned()
        .collect();
    let mut ingress: Vec<Value> = kept.iter().map(|r| r.raw.clone()).collect();
    ingress.extend(hosts.iter().map(|h| isb_rule(h, &plan.origin)));
    ingress
        .push(catch_all.map_or_else(|| json!({"service": "http_status:404"}), |r| r.raw.clone()));
    let mut have: Vec<String> = rules.iter().map(LiveRule::describe).collect();
    let mut want: Vec<String> = kept
        .iter()
        .map(|r| r.describe())
        .chain(hosts.iter().map(|h| format!("{h} -> {}", plan.origin)))
        .chain(std::iter::once(catch_all.map_or_else(
            || "(catch-all) -> http_status:404".to_string(),
            |r| r.describe(),
        )))
        .collect();
    have.sort();
    want.sort();
    report.table_unchanged = have == want;
    if plan.mode == Mode::Sync && !report.table_unchanged {
        api.put_ingress(&plan.account, &plan.tunnel, &ingress)?;
    }
    Ok(Table { hosts, kept_hosts })
}

/// Point the tunnel's ingress at the org's listener and keep a proxied
/// CNAME to the tunnel for each hostname. Records isb did not make are
/// never changed; isb's own are deleted when their hostname goes.
///
/// Before anything is written it refuses a tunnel on the deny list and a
/// tunnel that is not remotely managed: a PUT to a locally managed tunnel's
/// configuration converts it to remotely managed, with no way back, and the
/// cloudflared reading its config file stops being what routes it. With
/// [`Guards::keep_foreign`] it keeps the live rules isb did not write, and
/// their hostnames' records. In [`Mode::Plan`] it reads all of that and
/// reports what it would change, writing nothing.
pub fn sync(api: &Api, plan: &SyncPlan) -> Result<SyncReport> {
    let mut report = SyncReport {
        planned: plan.mode == Mode::Plan,
        ..SyncReport::default()
    };
    let Table { hosts, kept_hosts } = table(api, plan, &mut report)?;
    let write = plan.mode == Mode::Sync;
    report.ingress_rules = hosts.len();
    let target = format!("{}.cfargotunnel.com", plan.tunnel);
    let mut zones: Vec<String> = Vec::new();
    for h in &hosts {
        let zone = match &plan.zone {
            Some(z) => z.clone(),
            None => match api.zone_for(h)? {
                Some(z) => z,
                None => {
                    report
                        .skipped
                        .push(format!("{h}: no Cloudflare zone for it"));
                    continue;
                }
            },
        };
        if !zones.contains(&zone) {
            zones.push(zone.clone());
        }
        let existing = api.records(&zone, &format!("name={}", seg(h)))?;
        let body = json!({
            "type": "CNAME",
            "name": h,
            "content": target,
            "proxied": true,
            "ttl": 1,
            "comment": RECORD_COMMENT,
        });
        match existing.first() {
            None => {
                if write {
                    api.call(
                        "POST",
                        &format!("/zones/{}/dns_records", seg(&zone)),
                        Some(&body),
                    )?;
                }
                report.created.push(h.clone());
            }
            Some(r) if r["type"] == "CNAME" && r["content"] == json!(target) => {}
            Some(r) if r["comment"] == json!(RECORD_COMMENT) => {
                let id = r["id"].as_str().unwrap_or_default();
                if write {
                    api.call(
                        "PUT",
                        &format!("/zones/{}/dns_records/{}", seg(&zone), seg(id)),
                        Some(&body),
                    )?;
                }
                report.updated.push(h.clone());
            }
            Some(r) => report.skipped.push(format!(
                "{h}: a {} record isb did not make exists; point it at {target} yourself",
                r["type"].as_str().unwrap_or("DNS")
            )),
        }
    }
    // isb's records for this tunnel whose hostname went away.
    if let Some(z) = &plan.zone {
        if !zones.contains(z) {
            zones.push(z.clone());
        }
    }
    for zone in zones {
        let ours = api.records(&zone, &format!("type=CNAME&content={}", seg(&target)))?;
        for r in ours {
            let name = r["name"].as_str().unwrap_or_default().to_string();
            if r["comment"] == json!(RECORD_COMMENT)
                && !hosts.contains(&name)
                && !kept_hosts.contains(&name)
            {
                let id = r["id"].as_str().unwrap_or_default();
                if write {
                    api.call(
                        "DELETE",
                        &format!("/zones/{}/dns_records/{}", seg(&zone), seg(id)),
                        None,
                    )?;
                }
                report.deleted.push(name);
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// A fake Cloudflare API: records requests, keeps DNS records in memory.
    struct Fake {
        log: Arc<Mutex<Vec<(String, String, Value)>>>,
        records: Arc<Mutex<Vec<Value>>>,
        /// tun-1's `config_src` and its live ingress rules.
        config_src: Arc<Mutex<String>>,
        table: Arc<Mutex<Vec<Value>>>,
        base: String,
    }

    #[expect(
        clippy::too_many_lines,
        clippy::excessive_nesting,
        reason = "predates the lint ratchet; split it when next changed"
    )]
    fn fake() -> Fake {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/client/v4", l.local_addr().unwrap());
        let log: Arc<Mutex<Vec<(String, String, Value)>>> = Arc::default();
        let records: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![
            // Someone's own record: never touched.
            json!({"id": "r-user", "type": "A", "name": "keep.example.com", "content": "192.0.2.1", "comment": null}),
            // isb's, for a hostname no longer served.
            json!({"id": "r-old", "type": "CNAME", "name": "old.example.com", "content": "tun-1.cfargotunnel.com", "comment": RECORD_COMMENT}),
        ]));
        let config_src: Arc<Mutex<String>> = Arc::new(Mutex::new("cloudflare".into()));
        let table: Arc<Mutex<Vec<Value>>> =
            Arc::new(Mutex::new(vec![json!({"service": "http_status:404"})]));
        let (lg, rs) = (log.clone(), records.clone());
        let (cs, tb) = (config_src.clone(), table.clone());
        std::thread::spawn(move || {
            let mut next = 0;
            for s in l.incoming() {
                let Ok(mut s) = s else { break };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                // Read the head and a Content-Length body.
                let (head, body) = loop {
                    let n = s.read(&mut chunk).unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_string();
                        let len: usize = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse().unwrap())
                            })
                            .unwrap_or(0);
                        while buf.len() < i + 4 + len {
                            let n = s.read(&mut chunk).unwrap();
                            buf.extend_from_slice(&chunk[..n]);
                        }
                        break (head, buf[i + 4..i + 4 + len].to_vec());
                    }
                };
                let line = head.lines().next().unwrap().to_string();
                let mut parts = line.split(' ');
                let method = parts.next().unwrap().to_string();
                let path = parts
                    .next()
                    .unwrap()
                    .trim_start_matches("/client/v4")
                    .to_string();
                assert!(head.contains("Bearer api-tok"), "{head}");
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                lg.lock()
                    .unwrap()
                    .push((method.clone(), path.clone(), body.clone()));
                let (p, q) = path.split_once('?').unwrap_or((&path, ""));
                let param = |k: &str| {
                    q.split('&')
                        .find_map(|kv| kv.strip_prefix(&format!("{k}=")))
                        .map(|v| v.replace("%2A", "*"))
                };
                let result = match (method.as_str(), p) {
                    ("GET", "/zones") => match param("name").as_deref() {
                        Some("example.com") => json!([{"id": "zone-1"}]),
                        _ => json!([]),
                    },
                    ("GET", "/zones/zone-1/dns_records") => {
                        let rs = rs.lock().unwrap();
                        let v: Vec<Value> = rs
                            .iter()
                            .filter(|r| param("name").is_none_or(|n| r["name"] == json!(n)))
                            .filter(|r| param("type").is_none_or(|t| r["type"] == json!(t)))
                            .filter(|r| param("content").is_none_or(|c| r["content"] == json!(c)))
                            .cloned()
                            .collect();
                        json!(v)
                    }
                    ("POST", "/zones/zone-1/dns_records") => {
                        next += 1;
                        let mut r = body.clone();
                        r["id"] = json!(format!("r-new-{next}"));
                        rs.lock().unwrap().push(r.clone());
                        r
                    }
                    ("DELETE", p) if p.starts_with("/zones/zone-1/dns_records/") => {
                        let id = p.rsplit('/').next().unwrap().to_string();
                        rs.lock().unwrap().retain(|r| r["id"] != json!(id));
                        json!({"id": id})
                    }
                    ("GET", "/accounts/acc-1/cfd_tunnel") => match param("name").as_deref() {
                        Some("taken") => json!([{"id": "tun-9", "name": "taken"}]),
                        _ => json!([]),
                    },
                    ("POST", "/accounts/acc-1/cfd_tunnel") => {
                        assert_eq!(body["config_src"], "cloudflare");
                        json!({"id": "tun-new", "name": body["name"]})
                    }
                    ("GET", "/accounts/acc-1/cfd_tunnel/tun-new/token") => json!("tok-new"),
                    ("GET", "/accounts/acc-1/access/apps") => match param("page").as_deref() {
                        Some("2") => json!([
                            {"type": "self_hosted", "destinations": [{"type": "public", "uri": "dest.example.com"}]},
                        ]),
                        _ => json!([
                            {"type": "self_hosted", "domain": "app.example.com", "self_hosted_domains": ["app.example.com", "*.apps.example.com"]},
                            {"type": "self_hosted", "domain": "half.example.com/admin"},
                            {"type": "self_hosted", "domain": "open.example.com", "policies": [{"decision": "bypass"}]},
                            {"type": "bookmark", "domain": "bm.example.com"},
                        ]),
                    },
                    ("GET", "/accounts/acc-1/cfd_tunnel/tun-1") => {
                        json!({"id": "tun-1", "config_src": cs.lock().unwrap().clone()})
                    }
                    ("GET", "/accounts/acc-1/cfd_tunnel/tun-1/configurations") => {
                        json!({"config": {"ingress": tb.lock().unwrap().clone()}})
                    }
                    ("PUT", "/accounts/acc-1/cfd_tunnel/tun-1/configurations") => {
                        *tb.lock().unwrap() = body["config"]["ingress"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default();
                        json!({})
                    }
                    _ => {
                        let resp = json!({"success": false, "errors": [{"code": 7003, "message": "no route"}]});
                        let b = resp.to_string();
                        let _ = write!(
                            s,
                            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                            b.len()
                        );
                        continue;
                    }
                };
                let info = if p == "/accounts/acc-1/access/apps" {
                    json!({"total_pages": 2})
                } else {
                    json!({"total_pages": 1})
                };
                let b =
                    json!({"success": true, "errors": [], "result": result, "result_info": info})
                        .to_string();
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                    b.len()
                );
            }
        });
        Fake {
            log,
            records,
            config_src,
            table,
            base,
        }
    }

    #[test]
    fn tokens() {
        let raw = r#"{"a":"acc-1","t":"tun-1","s":"c2VjcmV0"}"#;
        let tok = base64::engine::general_purpose::STANDARD.encode(raw);
        assert_eq!(
            parse_token(&format!(" {tok}\n")).unwrap(),
            TunnelToken {
                account: "acc-1".into(),
                tunnel: "tun-1".into()
            }
        );
        assert!(parse_token("nope!").is_err());
        assert!(parse_token(&base64::engine::general_purpose::STANDARD.encode("{}")).is_err());
    }

    #[test]
    fn the_tunnel_stack() {
        let f = tunnel_stack();
        let s = &f.services["cloudflared"];
        assert_eq!(s.image, CLOUDFLARED_IMAGE);
        assert_eq!(s.env.secrets["TUNNEL_TOKEN"], "tunnel_token");
        assert!(f.secrets["tunnel_token"].external);
        assert!(s.domains.is_empty());
    }

    #[test]
    fn sync_against_a_fake_api() {
        let f = fake();
        let api = Api::new(&f.base, "api-tok");
        let plan = SyncPlan {
            account: "acc-1".into(),
            tunnel: "tun-1".into(),
            zone: None,
            hosts: vec![
                "app.example.com".into(),
                "keep.example.com".into(),
                "app.example.com".into(),
                "other.example.net".into(),
            ],
            origin: "http://10.70.1.1:8480".into(),
            ..SyncPlan::default()
        };
        let r = sync(&api, &plan).unwrap();
        assert_eq!(r.ingress_rules, 3);
        assert_eq!(r.created, vec!["app.example.com"]);
        assert_eq!(r.deleted, vec!["old.example.com"]);
        assert_eq!(r.skipped.len(), 2, "{:?}", r.skipped);
        assert!(
            r.skipped
                .iter()
                .any(|s| s.contains("keep.example.com: a A record"))
        );
        assert!(
            r.skipped
                .iter()
                .any(|s| s.contains("other.example.net: no Cloudflare zone"))
        );

        let log = f.log.lock().unwrap().clone();
        let (m, p, body) = log.iter().find(|(m, _, _)| m == "PUT").unwrap();
        assert_eq!(
            (m.as_str(), p.as_str()),
            ("PUT", "/accounts/acc-1/cfd_tunnel/tun-1/configurations")
        );
        assert_eq!(
            body,
            &json!({"config": {"ingress": [
                {"hostname": "app.example.com", "service": "http://10.70.1.1:8480", "originRequest": {}},
                {"hostname": "keep.example.com", "service": "http://10.70.1.1:8480", "originRequest": {}},
                {"hostname": "other.example.net", "service": "http://10.70.1.1:8480", "originRequest": {}},
                {"service": "http_status:404"},
            ]}})
        );
        let created = log.iter().find(|(m, _, _)| m == "POST").unwrap();
        assert_eq!(created.2["content"], "tun-1.cfargotunnel.com");
        assert_eq!(created.2["proxied"], true);
        assert_eq!(created.2["comment"], RECORD_COMMENT);
        let recs = f.records.lock().unwrap().clone();
        assert!(
            recs.iter().any(|r| r["id"] == "r-user"),
            "the user's record stays"
        );
        assert!(!recs.iter().any(|r| r["id"] == "r-old"));

        // Second run: nothing to do, and the unchanged table is not rewritten.
        let puts = |f: &Fake| {
            f.log
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _, _)| m == "PUT")
                .count()
        };
        let before = puts(&f);
        let r = sync(&api, &plan).unwrap();
        assert!(r.created.is_empty() && r.updated.is_empty() && r.deleted.is_empty());
        assert!(r.table_unchanged);
        assert_eq!(puts(&f), before);
    }

    fn plan_for(hosts: &[&str]) -> SyncPlan {
        SyncPlan {
            account: "acc-1".into(),
            tunnel: "tun-1".into(),
            hosts: hosts.iter().map(|h| (*h).to_string()).collect(),
            origin: "http://10.70.1.1:8480".into(),
            ..SyncPlan::default()
        }
    }

    fn writes(f: &Fake) -> Vec<(String, String)> {
        f.log
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _, _)| m != "GET")
            .map(|(m, p, _)| (m.clone(), p.clone()))
            .collect()
    }

    #[test]
    fn a_locally_managed_tunnel_is_refused_before_any_write() {
        let f = fake();
        *f.config_src.lock().unwrap() = "local".into();
        let api = Api::new(&f.base, "api-tok");
        let e = sync(&api, &plan_for(&["app.example.com"])).unwrap_err();
        assert!(matches!(e, Error::Forbidden(_)), "{e}");
        assert!(e.to_string().contains("locally managed"), "{e}");
        assert!(writes(&f).is_empty(), "{:?}", writes(&f));
    }

    #[test]
    fn a_denied_tunnel_is_refused_without_a_call() {
        let f = fake();
        let api = Api::new(&f.base, "api-tok");
        let mut plan = plan_for(&["app.example.com"]);
        plan.guards.deny_tunnels = vec!["tun-1".into()];
        let e = sync(&api, &plan).unwrap_err();
        assert!(e.to_string().contains("deny list"), "{e}");
        assert!(f.log.lock().unwrap().is_empty());
    }

    /// The table's rules, as written.
    fn live(f: &Fake) -> Vec<Value> {
        f.table.lock().unwrap().clone()
    }

    #[test]
    fn unclaimed_live_rows_are_kept_when_guarded() {
        let f = fake();
        *f.table.lock().unwrap() = vec![
            json!({"hostname": "app.example.com", "service": "http://10.70.1.1:8480"}),
            json!({"hostname": "pm.example.com", "service": "http://10.70.1.1:8480"}),
            json!({"service": "http_status:404"}),
        ];
        let api = Api::new(&f.base, "api-tok");
        let mut plan = plan_for(&["app.example.com", "new.example.com"]);
        plan.guards.keep_foreign = true;
        let r = sync(&api, &plan).unwrap();
        assert!(r.table_removed.is_empty(), "{:?}", r.table_removed);
        assert_eq!(r.kept, vec!["pm.example.com -> http://10.70.1.1:8480"]);
        assert_eq!(r.table_added, vec!["new.example.com"]);
        assert_eq!(
            live(&f),
            vec![
                json!({"hostname": "pm.example.com", "service": "http://10.70.1.1:8480"}),
                isb_rule("app.example.com", "http://10.70.1.1:8480"),
                isb_rule("new.example.com", "http://10.70.1.1:8480"),
                json!({"service": "http_status:404"}),
            ]
        );
        // The next pass finds it unchanged.
        let r = sync(&api, &plan).unwrap();
        assert!(r.table_unchanged);

        // Unguarded, the same table is replaced and the report names the loss.
        plan.guards.keep_foreign = false;
        let r = sync(&api, &plan).unwrap();
        assert_eq!(r.table_removed, vec!["pm.example.com"]);
    }

    #[test]
    fn a_rule_isb_does_not_write_is_kept_and_withholds_only_what_it_routes() {
        let row = |h: &str| json!({"hostname": h, "service": "http://10.70.1.1:8480"});
        // (the rule, the claimed hostname it keeps off isb's row, if any)
        for (odd, shadowed) in [
            (
                json!({"hostname": "app.example.com", "path": "^/_daemon/", "service": "http://10.70.1.40:34096"}),
                None,
            ),
            (
                json!({"hostname": "other.example.com", "service": "http://10.70.1.9:80"}),
                Some("other.example.com"),
            ),
            (
                json!({"hostname": "app.example.com", "service": "http://10.70.1.1:8480", "originRequest": {"noTLSVerify": true}}),
                Some("app.example.com"),
            ),
        ] {
            let f = fake();
            *f.table.lock().unwrap() = vec![
                odd.clone(),
                row("app.example.com"),
                json!({"service": "http_status:404"}),
            ];
            let api = Api::new(&f.base, "api-tok");
            let mut plan = plan_for(&["app.example.com", "other.example.com"]);
            plan.guards.keep_foreign = true;
            let r = sync(&api, &plan).unwrap();
            let t = live(&f);
            assert_eq!(t[0], odd, "the kept rule goes first, unchanged");
            assert_eq!(r.kept.len(), 1, "{odd}: {:?}", r.kept);
            let published: Vec<&str> = t[1..]
                .iter()
                .filter_map(|r| r["hostname"].as_str())
                .collect();
            for h in ["app.example.com", "other.example.com"] {
                assert_eq!(
                    published.contains(&h),
                    shadowed != Some(h),
                    "{odd}: {h} in {published:?}"
                );
            }
            match shadowed {
                Some(h) => assert!(
                    r.skipped.iter().any(|s| s
                        .starts_with(&format!("{h}: not published: the tunnel's table routes it"))),
                    "{:?}",
                    r.skipped
                ),
                None => assert!(r.skipped.is_empty(), "{:?}", r.skipped),
            }
        }
    }

    #[test]
    fn a_kept_rule_keeps_its_record_and_a_kept_catch_all_stays_last() {
        let f = fake();
        f.records.lock().unwrap().push(json!({"id": "r-mine", "type": "CNAME", "name": "mine.example.com", "content": "tun-1.cfargotunnel.com", "comment": RECORD_COMMENT}));
        let path = json!({"hostname": "mine.example.com", "path": "^/x/", "service": "http://10.70.1.40:9"});
        let last = json!({"service": "http://10.70.1.9:80"});
        *f.table.lock().unwrap() = vec![
            path.clone(),
            json!({"hostname": "mine.example.com", "service": "http://10.70.1.1:8480"}),
            last.clone(),
        ];
        let api = Api::new(&f.base, "api-tok");
        let mut plan = plan_for(&["app.example.com"]);
        plan.guards.keep_foreign = true;
        let r = sync(&api, &plan).unwrap();
        // isb's own row for a hostname no longer claimed goes; the path rule
        // routing it stays, and so does its record.
        assert!(r.table_removed.is_empty(), "{:?}", r.table_removed);
        assert!(!r.deleted.contains(&"mine.example.com".to_string()));
        assert!(
            f.records
                .lock()
                .unwrap()
                .iter()
                .any(|r| r["id"] == "r-mine")
        );
        assert_eq!(
            live(&f),
            vec![
                path,
                isb_rule("app.example.com", "http://10.70.1.1:8480"),
                last
            ]
        );
    }

    #[test]
    fn a_tunnel_is_created_remotely_managed() {
        let f = fake();
        let api = Api::new(&f.base, "api-tok");
        assert_eq!(api.find_tunnel("acc-1", "isb-acme").unwrap(), None);
        assert_eq!(
            api.find_tunnel("acc-1", "taken").unwrap().as_deref(),
            Some("tun-9")
        );
        let id = api.new_tunnel("acc-1", "isb-acme").unwrap();
        assert_eq!(api.tunnel_token("acc-1", &id).unwrap(), "tok-new");
    }

    #[test]
    fn a_row_isb_published_may_go_and_anyone_elses_may_not() {
        let f = fake();
        f.records.lock().unwrap().push(json!({"id": "r-mine", "type": "CNAME", "name": "mine.example.com", "content": "tun-1.cfargotunnel.com", "comment": RECORD_COMMENT}));
        f.records.lock().unwrap().push(json!({"id": "r-theirs", "type": "CNAME", "name": "theirs.example.com", "content": "tun-1.cfargotunnel.com", "comment": "someone"}));
        let row = |h: &str| json!({"hostname": h, "service": "http://10.70.1.1:8480"});
        *f.table.lock().unwrap() = vec![
            row("app.example.com"),
            row("mine.example.com"),
            json!({"service": "http_status:404"}),
        ];
        let api = Api::new(&f.base, "api-tok");
        let mut plan = plan_for(&["app.example.com"]);
        plan.guards.keep_foreign = true;
        let r = sync(&api, &plan).unwrap();
        assert_eq!(r.table_removed, vec!["mine.example.com"]);

        *f.table.lock().unwrap() = vec![
            row("app.example.com"),
            row("theirs.example.com"),
            json!({"service": "http_status:404"}),
        ];
        let r = sync(&api, &plan).unwrap();
        assert_eq!(r.kept, vec!["theirs.example.com -> http://10.70.1.1:8480"]);
        assert!(r.table_removed.is_empty(), "{:?}", r.table_removed);
    }

    #[test]
    fn hosts_are_matched_exactly_or_by_one_wildcard_label() {
        assert!(host_matches("a.example.com", "a.example.com"));
        assert!(host_matches("*.example.com", "a.example.com"));
        assert!(!host_matches("*.example.com", "a.b.example.com"));
        assert!(!host_matches("*.example.com", "example.com"));
        assert!(!host_matches("*.example.com", "xexample.com"));
    }

    #[test]
    fn a_new_hostname_waits_for_its_access_application() {
        let f = fake();
        *f.table.lock().unwrap() = vec![
            json!({"hostname": "open.example.com", "service": "http://10.70.1.1:8480"}),
            json!({"service": "http_status:404"}),
        ];
        let api = Api::new(&f.base, "api-tok");
        let mut plan = plan_for(&[
            "app.example.com",    // covered by an application
            "x.apps.example.com", // covered by its wildcard
            "half.example.com",   // only /admin is covered
            "bm.example.com",     // a bookmark protects nothing
            "pub.example.com",    // declared public
            "open.example.com",   // already live; its only app bypasses
            "dest.example.com",   // covered on the second page, by destination
        ]);
        plan.guards.require_access = true;
        plan.public = vec!["pub.example.com".into()];
        let r = sync(&api, &plan).unwrap();
        let table: Vec<String> = f
            .table
            .lock()
            .unwrap()
            .iter()
            .filter_map(|r| r["hostname"].as_str().map(str::to_string))
            .collect();
        assert_eq!(
            table,
            vec![
                "app.example.com",
                "dest.example.com",
                "open.example.com",
                "pub.example.com",
                "x.apps.example.com"
            ]
        );
        assert_eq!(r.unprotected, vec!["open.example.com"]);
        for h in ["half.example.com", "bm.example.com"] {
            assert!(
                r.skipped
                    .iter()
                    .any(|s| s.starts_with(&format!("{h}: not published"))),
                "{:?}",
                r.skipped
            );
            assert!(!r.created.contains(&h.to_string()), "no CNAME for {h}");
        }
    }

    #[test]
    fn plan_mode_reports_and_writes_nothing() {
        let f = fake();
        let api = Api::new(&f.base, "api-tok");
        let mut plan = plan_for(&["app.example.com"]);
        plan.mode = Mode::Plan;
        let r = sync(&api, &plan).unwrap();
        assert!(r.planned);
        assert_eq!(r.table_added, vec!["app.example.com"]);
        assert_eq!(r.created, vec!["app.example.com"]);
        assert_eq!(r.deleted, vec!["old.example.com"]);
        assert!(writes(&f).is_empty(), "{:?}", writes(&f));
    }

    #[test]
    fn api_errors_name_the_step() {
        let f = fake();
        let api = Api::new(&f.base, "api-tok");
        let e = api.put_ingress("acc-x", "tun-1", &[]).unwrap_err();
        let s = e.to_string();
        assert!(s.contains("cloudflare PUT /accounts/acc-x"), "{s}");
        assert!(s.contains("no route (7003)"), "{s}");
    }

    #[test]
    fn zone_lookups_are_asked_once_per_api() {
        let f = fake();
        let api = Api::new(&f.base, "api-tok");
        for h in [
            "a.example.com",
            "b.example.com",
            "a.example.com",
            "example.com",
        ] {
            assert_eq!(api.zone_for(h).unwrap().as_deref(), Some("zone-1"), "{h}");
        }
        let zones: Vec<String> = f
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p, _)| m == "GET" && p.starts_with("/zones?"))
            .map(|(_, p, _)| p.clone())
            .collect();
        assert_eq!(
            zones,
            [
                "/zones?name=a.example.com",
                "/zones?name=example.com",
                "/zones?name=b.example.com",
            ]
        );
    }

    /// A server whose first `stalls` connections get a request read and no
    /// answer; later ones get `body`. Returns its base URL and a request count.
    fn stalling(stalls: usize, body: &'static str) -> (String, Arc<Mutex<usize>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let seen: Arc<Mutex<usize>> = Arc::default();
        let n = seen.clone();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for s in l.incoming() {
                let Ok(mut s) = s else { break };
                let mut chunk = [0u8; 8192];
                let _ = s.read(&mut chunk);
                let i = {
                    let mut n = n.lock().unwrap();
                    *n += 1;
                    *n
                };
                if i <= stalls {
                    held.push(s);
                    continue;
                }
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (base, seen)
    }

    #[test]
    fn a_get_that_times_out_is_asked_once_more() {
        let (base, seen) = stalling(1, r#"{"success":true,"result":[{"id":"zone-1"}]}"#);
        let api = Api::with_timeout(&base, "t", Duration::from_millis(300));
        assert_eq!(
            api.zone_for("example.com").unwrap().as_deref(),
            Some("zone-1")
        );
        assert_eq!(*seen.lock().unwrap(), 2);

        // Twice in a row is still a failure, after exactly two tries.
        let (base, seen) = stalling(2, r#"{"success":true,"result":[]}"#);
        let api = Api::with_timeout(&base, "t", Duration::from_millis(300));
        let e = api.zone_for("example.com").unwrap_err().to_string();
        assert!(e.contains("timeout"), "{e}");
        assert_eq!(*seen.lock().unwrap(), 2);
    }

    #[test]
    fn a_write_that_times_out_is_not_repeated() {
        let (base, seen) = stalling(1, r#"{"success":true,"result":{}}"#);
        let api = Api::with_timeout(&base, "t", Duration::from_millis(300));
        let e = api
            .call("POST", "/zones/z/dns_records", Some(&json!({})))
            .unwrap_err();
        assert!(e.to_string().contains("timeout"), "{e}");
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(*seen.lock().unwrap(), 1);
    }
}
