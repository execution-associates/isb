//! Prepare pod volume ownership and nested ServiceAccount mounts.
use super::*;

impl Spec {
    /// ServiceAccount files must survive a later disk mount over /run, which
    /// also hides /var/run on images where it is a symlink. Stage them outside
    /// the shared disk so other init stages cannot inherit the credentials.
    pub(super) fn prepare_mounts(&self, uploads: &mut [Upload]) -> Result<String> {
        const ACCOUNT: &str = "/var/run/secrets/kubernetes.io/serviceaccount";
        let mut args = Vec::new();
        for mount in &self.volumes {
            let path = files::clean_path(&mount.path)?;
            if let Some(group) = mount.fs_group {
                if mount.read_only || group == u32::MAX {
                    return Err(Error::invalid(
                        "fs_group needs a writable mount and a valid group",
                    ));
                }
                args.extend(["--fs-group".to_owned(), group.to_string(), path.clone()]);
            }
            if path == "/run" || path == "/var/run" {
                let mut bind = false;
                for upload in uploads.iter_mut() {
                    if let Ok(tail) = Path::new(&upload.path).strip_prefix(ACCOUNT) {
                        upload.path = Path::new("/etc/isb/serviceaccount")
                            .join(tail)
                            .to_string_lossy()
                            .into_owned();
                        bind = true;
                    }
                }
                if bind {
                    args.push("--service-account".to_owned());
                }
            }
        }
        if args.is_empty() {
            return Ok(String::new());
        }
        Ok(format!(
            "{} ",
            plan::oci_command_line(&args).map_err(Error::invalid)?
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stage_service_account_outside_shared_run_and_pass_volume_group() {
        let spec: Spec = args(json!({"image":"docker:alpine", "volumes":[
            {"name":"scratch","path":"/run"}, {"name":"data","path":"/data","fs_group":26}
        ]}))
        .unwrap();
        let mut uploads = [
            "/var/run/secrets/kubernetes.io/serviceaccount/token",
            "/var/run/other",
        ]
        .map(|path| Upload {
            path: path.into(),
            mode: 0o644,
            data: Some(vec![]),
        });
        let args = spec.prepare_mounts(&mut uploads).unwrap();
        assert!(args.contains("--service-account"));
        assert!(args.contains("--fs-group"));
        assert_eq!(uploads[0].path, "/etc/isb/serviceaccount/token");
        assert_eq!(uploads[1].path, "/var/run/other");
    }
}
