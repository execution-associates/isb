//! Embed a static supervisor for OCI pods, including images with no shell or libc.
use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=pod-init.c");
    if env::var("CARGO_CFG_TARGET_OS").unwrap() != "linux" {
        return;
    }
    let target = env::var("TARGET").unwrap();
    let compiler = [
        format!("CC_{target}"),
        format!("CC_{}", target.replace('-', "_")),
        "TARGET_CC".into(),
        "CC".into(),
    ]
    .into_iter()
    .find_map(|key| {
        println!("cargo:rerun-if-env-changed={key}");
        env::var_os(key)
    })
    .unwrap_or_else(|| "cc".into());
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("pod-init");
    assert!(
        Command::new(compiler)
            .args([
                "-static",
                "-Os",
                "-s",
                "-Wall",
                "-Wextra",
                "pod-init.c",
                "-o"
            ])
            .arg(out)
            .status()
            .expect("compile pod-init")
            .success(),
        "failed to link static pod-init"
    );
}
