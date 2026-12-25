//! Runs Cargo over a pull request's code without the operator's credentials
//! or network. Its build scripts, tests and Cargo configuration are code
//! somebody else wrote.

use crate::{Error, Step};
use continuum_affected::Inert;
use std::path::Path;
use std::process::Command;

/// How code from a pull request is run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Isolation {
    /// In a bubblewrap sandbox. Linux only; the engine does not start without it.
    Sandbox,
    /// As the caller, with everything the caller can reach: only for code the
    /// caller wrote, such as a test fixture.
    Trusted,
}

/// What the sandbox shows besides the checkout and its target directory.
pub(crate) struct View<'a> {
    /// The directory holding the toolchain's `cargo` and `rustc`.
    pub toolchain: &'a Path,
    /// The bare repository the checkouts belong to.
    pub mirror: &'a Path,
    /// The home directory Cargo is given; only its downloads are shown.
    pub home: &'a Path,
    /// The whole environment but the target directory.
    pub environment: &'a [(String, String)],
    /// Folders of the checkout that no check should need: shown empty.
    pub hidden: &'a Inert,
}

/// The system files a build needs. The rest of `/etc`, `/run`, `/var` and every
/// home directory stay out of sight.
const SYSTEM: [&str; 14] = [
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib32",
    "/lib64",
    "/etc/alternatives",
    "/etc/fonts",
    "/etc/group",
    "/etc/ld.so.cache",
    "/etc/localtime",
    "/etc/passwd",
    // The public CA certificates. On Fedora the first holds only links into
    // the second; the rest of `/etc/pki` can hold private keys.
    "/etc/ssl/certs",
    "/etc/pki/ca-trust/extracted",
];

/// Write a stand-in for `cargo` to `path` that runs the real one in a sandbox:
/// no network, its own processes, no capabilities, and only its checkout and
/// target directory writable. Fails if the sandbox cannot start here.
pub(crate) fn install(path: &Path, view: &View) -> Result<(), Error> {
    write(path, &script(view)?)?;
    let out = Command::new(path)
        .arg("-V")
        .current_dir(view.mirror)
        .output()
        .step("start the sandbox")?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(why).step("start the sandbox (it needs bubblewrap and user namespaces)");
    }
    Ok(())
}

fn script(view: &View) -> Result<String, Error> {
    let root = view.toolchain.parent().ok_or("no parent directory");
    let root = root.step("find the toolchain")?;
    // The caller's environment, tokens included, ends here.
    let mut options = vec!["--clearenv".to_owned()];
    for (name, value) in view.environment {
        options.push(format!("--setenv {} {}", quoted(name), quoted(value)));
    }
    let mut mount = |how: &str, path: &Path| -> Result<(), Error> {
        let path = quoted(crate::utf8(path)?);
        options.push(match how {
            "--tmpfs" => format!("{how} {path}"),
            _ => format!("{how} {path} {path}"),
        });
        Ok(())
    };
    for path in SYSTEM {
        mount("--ro-bind-try", Path::new(path))?;
    }
    // Later mounts cover earlier ones, so what is shown comes after the homes.
    mount("--tmpfs", Path::new("/tmp"))?;
    mount("--tmpfs", view.home)?;
    mount("--ro-bind-try", &view.home.join(".cargo/registry"))?;
    mount("--ro-bind-try", &view.home.join(".cargo/git"))?;
    mount("--ro-bind", root)?;
    mount("--ro-bind", view.mirror)?;
    let cargo = quoted(crate::utf8(&view.toolchain.join("cargo"))?);
    let hidden: String = view.hidden.folders().map(hide).collect();
    Ok(format!(
        "{HEAD}set -- -- {cargo} \"$@\"\ncd -P .\n{hidden}{CHECKOUT}exec bwrap {FLAGS} {} \"$@\"\n",
        options.join(" ")
    ))
}

const HEAD: &str =
    "#!/bin/sh\n# Written by continuum-shadow: cargo over a pull request's code.\nset -eu\n";

/// No network, no view of other processes, no capabilities, no terminal, and
/// an ordinary user. Everything in it ends when the caller does.
const FLAGS: &str = "--unshare-all --unshare-user --uid 1000 --gid 1000 --cap-drop ALL \
    --die-with-parent --new-session --proc /proc --dev /dev";

/// The mounts known only when it runs. A checkout's `.git` names the
/// repository that Git, outside, reads it through, so it stays read-only.
const CHECKOUT: &str = r#"if [ -f "$PWD/.git" ]; then
    set -- --bind "$PWD" "$PWD" --ro-bind "$PWD/.git" "$PWD/.git" "$@"
fi
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    mkdir -p "$CARGO_TARGET_DIR"
    set -- --setenv CARGO_TARGET_DIR "$CARGO_TARGET_DIR" \
        --bind "$CARGO_TARGET_DIR" "$CARGO_TARGET_DIR" "$@"
fi
"#;

/// Cover one folder of the checkout, where it has it as a real folder.
/// Mounts given later cover earlier ones, and what runs last here comes first.
fn hide(folder: &str) -> String {
    let path = format!("\"$PWD\"/{}", quoted(folder));
    format!(
        "if [ -f \"$PWD/.git\" ] && [ -d {path} ] && [ ! -L {path} ]; then\n    set -- --tmpfs {path} \"$@\"\nfi\n"
    )
}

#[cfg(unix)]
fn write(path: &Path, text: &str) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).step("write the sandbox")?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).step("write the sandbox")
}

#[cfg(not(unix))]
fn write(_: &Path, _: &str) -> Result<(), Error> {
    Err("bubblewrap runs on Linux only").step("write the sandbox")
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(all(test, target_os = "linux"))]
#[path = "sandbox_tests.rs"]
mod tests;
