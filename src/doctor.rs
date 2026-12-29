//! Read-only checks of the host and the Apple container installation.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde::Serialize;

use crate::config::Store;
use crate::image::DEFAULT_REFERENCE;
use crate::runtime::{MIN_VERSION, Runtime, parse_version, strings};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub level: Level,
    pub detail: String,
    pub fix: Option<&'static str>,
}

fn check(name: &'static str, level: Level, detail: String, fix: &'static str) -> Check {
    Check {
        name,
        level,
        detail,
        fix: (level != Level::Ok).then_some(fix),
    }
}

fn pass_if(ok: bool) -> Level {
    if ok { Level::Ok } else { Level::Fail }
}

pub fn run(rt: &Runtime, store: &Store) -> Vec<Check> {
    let mut checks = vec![architecture(), macos(), policy(store)];
    let version = match rt.client_version() {
        Ok(version) => version,
        Err(e) => {
            checks.push(check(
                "container",
                Level::Fail,
                e.to_string(),
                "install Apple container 1.8.0 or newer",
            ));
            return checks;
        }
    };
    let supported = parse_version(&version).is_some_and(|v| v >= MIN_VERSION);
    checks.push(check(
        "container",
        pass_if(supported),
        version,
        "upgrade Apple container to 1.8.0 or newer",
    ));
    if supported {
        checks.push(features(rt));
        checks.extend(service(rt));
    }
    checks
}

fn architecture() -> Check {
    // A translated process reports x86_64, so ask the hardware.
    let arm = output("/usr/sbin/sysctl", &["-n", "hw.optional.arm64"]);
    let ok = arm.as_deref() == Some("1");
    let detail = if ok {
        "Apple Silicon"
    } else {
        "not Apple Silicon"
    };
    check(
        "architecture",
        pass_if(ok),
        detail.into(),
        "cwrap needs an Apple Silicon Mac",
    )
}

fn macos() -> Check {
    let version = output("/usr/bin/sw_vers", &["-productVersion"]).unwrap_or_default();
    let major = version
        .split('.')
        .next()
        .and_then(|v| v.parse::<u32>().ok());
    check(
        "macos",
        pass_if(major.is_some_and(|v| v >= 26)),
        format!("macOS {version}"),
        "upgrade to macOS 26 or newer",
    )
}

fn policy(store: &Store) -> Check {
    match store.global() {
        Ok(global) => check(
            "policy",
            Level::Ok,
            format!("default profile {}", global.default_profile),
            "",
        ),
        Err(e) => check(
            "policy",
            Level::Fail,
            format!("{e:#}"),
            "correct the policy file",
        ),
    }
}

fn features(rt: &Runtime) -> Check {
    let mut missing = Vec::new();
    for (args, flags) in [
        (
            ["create", "--help"],
            &[
                "--cap-drop",
                "--init",
                "--masked-path",
                "--network",
                "--ssh",
            ][..],
        ),
        (["list", "--help"], &["--label"][..]),
        (["exec", "--help"], &["--tty", "--workdir"][..]),
    ] {
        let help = rt
            .capture(&strings(&args), Duration::from_secs(10))
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
            .unwrap_or_default();
        missing.extend(
            flags
                .iter()
                .filter(|flag| !help.contains(**flag))
                .map(|flag| format!("{} {flag}", args[0])),
        );
    }
    let detail = if missing.is_empty() {
        "all required options are present".into()
    } else {
        format!("missing: {}", missing.join(", "))
    };
    check(
        "features",
        pass_if(missing.is_empty()),
        detail,
        "upgrade Apple container to 1.8.0 or newer",
    )
}

fn service(rt: &Runtime) -> Vec<Check> {
    let status = match rt.system_status() {
        Ok(Some(status)) => status,
        Ok(None) => {
            return vec![check(
                "service",
                Level::Warn,
                "stopped".into(),
                "cwrap starts it on demand, or run `container system start`",
            )];
        }
        Err(e) => {
            return vec![check(
                "service",
                Level::Fail,
                e.to_string(),
                "run `container system start`",
            )];
        }
    };
    let server = status
        .server
        .map_or_else(|| "unknown".into(), |s| s.version);
    let supported = parse_version(&server).is_some_and(|v| v >= MIN_VERSION);
    let kernel = status.paths.is_some_and(|p| has_kernel(&p.app_root));
    let image = rt.image(DEFAULT_REFERENCE);
    vec![
        check(
            "service",
            pass_if(supported),
            format!("running, version {server}"),
            "run `container system stop`, then `container system start`",
        ),
        check(
            "kernel",
            pass_if(kernel),
            if kernel { "installed" } else { "not installed" }.into(),
            "run `container system kernel set --recommended`",
        ),
        match image {
            Ok(Some(image)) => check(
                "image",
                Level::Ok,
                format!("{DEFAULT_REFERENCE} {}", image.digest()),
                "",
            ),
            Ok(None) => check(
                "image",
                Level::Warn,
                format!("{DEFAULT_REFERENCE} is not built"),
                "run `cwrap image build`",
            ),
            Err(e) => check(
                "image",
                Level::Fail,
                e.to_string(),
                "run `cwrap image build`",
            ),
        },
    ]
}

fn has_kernel(app_root: &Path) -> bool {
    app_root.join("kernels/default.kernel-arm64").exists()
}

fn output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}
