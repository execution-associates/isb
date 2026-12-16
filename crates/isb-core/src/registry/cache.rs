//! incus' cached copies of registry images.
//!
//! An instance made from a `registry:` image has incus pull it from the local
//! registry, and incus keeps the pulled image in its store, one per digest,
//! until `images.remote_cache_expiry` days after its last use. These are
//! copies: the registry keeps the image, and incus pulls it again when an
//! instance needs it.

use std::collections::BTreeSet;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use super::{GcReport, Registry, oci};
use crate::client::encode_segment;
use crate::error::Result;

/// An image incus cached when it pulled a `registry:` image for an instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CachedImage {
    pub project: String,
    pub fingerprint: String,
    /// `repo@digest`, what was pulled.
    pub image: String,
    pub size: u64,
}

/// How long a cached image is spared after it was pulled or last used, so the
/// image of an instance still being created is not taken from under it.
pub const CACHE_GRACE: Duration = Duration::from_secs(3600);

/// Which of incus' cached images (`/1.0/images?recursion=1&all-projects=true`)
/// may go: those pulled from the local registry at `registry_url` that no
/// instance (`/1.0/instances?recursion=1&all-projects=true`) was created
/// from, that are not a `protected` `repo@digest` (what deployed stacks run or
/// would roll back to), and that nothing pulled or used within `grace` seconds
/// of `now`.
///
/// Every pull of a new digest caches one more image, and incus only drops it
/// `images.remote_cache_expiry` days (10 by default) after its last use, so
/// a stack deployed often keeps hundreds. They are copies: the registry
/// keeps the image, and an instance made from it again pulls it back.
pub fn select_stale_cached(
    images: &[Value],
    instances: &[Value],
    registry_url: &str,
    protected: &BTreeSet<String>,
    now: u64,
    grace: u64,
) -> Vec<CachedImage> {
    let url = registry_url.trim_end_matches('/');
    let in_use: BTreeSet<&str> = instances
        .iter()
        .filter_map(|i| i["config"]["volatile.base_image"].as_str())
        .collect();
    let mut out = Vec::new();
    for im in images {
        if im["cached"].as_bool() != Some(true)
            || im["aliases"].as_array().is_some_and(|a| !a.is_empty())
            || im["update_source"]["server"]
                .as_str()
                .map(|s| s.trim_end_matches('/'))
                != Some(url)
        {
            continue;
        }
        let Some(fp) = im["fingerprint"].as_str().filter(|f| !f.is_empty()) else {
            continue;
        };
        // Pulled by digest (`org/app@sha256:...`); one pulled by tag cannot be
        // matched to a deployment, and incus' own expiry is left to it.
        let Some(image) = im["update_source"]["alias"]
            .as_str()
            .or_else(|| im["properties"]["id"].as_str())
            .filter(|a| a.split_once('@').is_some_and(|(_, d)| oci::valid_digest(d)))
        else {
            continue;
        };
        if in_use.contains(fp) || protected.contains(image) {
            continue;
        }
        let ts = |k: &str| {
            im[k]
                .as_str()
                .and_then(crate::secrets::onepassword::rfc3339_to_unix)
        };
        let (Some(created), last) = (ts("created_at"), ts("last_used_at")) else {
            continue;
        };
        let latest = created.max(last.unwrap_or(0));
        if latest.saturating_add(grace) > now {
            continue;
        }
        out.push(CachedImage {
            project: im["project"].as_str().unwrap_or("default").to_string(),
            fingerprint: fp.to_string(),
            image: image.to_string(),
            size: im["size"].as_u64().unwrap_or(0),
        });
    }
    out
}

impl Registry {
    /// [`Registry::prune_image_cache`] for [`Registry::gc`]: what it did goes
    /// in `report`, and a failure only in the log.
    pub(super) fn prune_image_cache_into(
        &self,
        report: &mut GcReport,
        protected: &BTreeSet<String>,
        log: &mut dyn FnMut(&str),
    ) {
        match self.prune_image_cache(protected, report.dry_run, log) {
            Ok((cached, bytes)) => {
                report.cached_images = cached;
                report.cached_bytes = bytes;
            }
            Err(e) => log(&format!("incus image cache: {e}")),
        }
    }

    /// Delete incus' cached copies of registry images that nothing needs
    /// ([`select_stale_cached`]): no instance was made from them and no
    /// deployed stack runs or would roll back to them. `dry_run` only lists
    /// them. Returns them and their total size. An image incus refuses to
    /// delete is logged and skipped.
    pub fn prune_image_cache(
        &self,
        protected: &BTreeSet<String>,
        dry_run: bool,
        log: &mut dyn FnMut(&str),
    ) -> Result<(Vec<CachedImage>, u64)> {
        let images = self.base.get("/1.0/images?recursion=1&all-projects=true")?;
        let instances = self
            .base
            .get("/1.0/instances?recursion=1&all-projects=true")?;
        let empty = Vec::new();
        let stale = select_stale_cached(
            images.as_array().unwrap_or(&empty),
            instances.as_array().unwrap_or(&empty),
            &self.info.url(),
            protected,
            crate::stack::now_secs(),
            CACHE_GRACE.as_secs(),
        );
        let mut done = Vec::new();
        let mut bytes = 0;
        for c in stale {
            let what = format!(
                "cached image {} ({}, {} MB)",
                &c.fingerprint[..c.fingerprint.len().min(12)],
                c.image,
                c.size / 1_000_000
            );
            if dry_run {
                log(&format!("would delete {what}"));
            } else {
                let p = self.base.clone().project(c.project.clone());
                let path = format!("/1.0/images/{}", encode_segment(&c.fingerprint));
                match p.mutate(
                    "DELETE",
                    &path,
                    None,
                    "delete cached image",
                    p.get_timeouts().other,
                ) {
                    Ok(_) => log(&format!("deleted {what}")),
                    Err(e) if e.is_not_found() => continue,
                    Err(e) => {
                        log(&format!("could not delete {what}: {e}"));
                        continue;
                    }
                }
            }
            bytes += c.size;
            done.push(c);
        }
        Ok((done, bytes))
    }
}
