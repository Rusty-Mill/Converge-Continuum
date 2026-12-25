//! What the sandbox shows of Fedora's certificate layout, on any Linux host.

use super::{View, script, write};
use continuum_affected::Inert;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Stands in for the toolchain's `cargo`, so it runs where a check would.
const PROBE: &str = "#!/bin/sh
cat /etc/ssl/certs/ca-bundle.crt || echo NO CERTIFICATES
cat /etc/pki/tls/private/host.key || echo NO KEY
touch /etc/pki/ca-trust/extracted/pem/planted && echo PLANTED
exit 0
";

const NEW_BIND: &str = "--ro-bind-try '/etc/pki/ca-trust/extracted' '/etc/pki/ca-trust/extracted'";

/// A computer whose `/etc/ssl/certs` holds only a link into `/etc/pki`.
struct Fedora {
    root: PathBuf,
}

impl Fedora {
    fn new() -> Self {
        let name = format!("continuum-fedora-{}", std::process::id());
        let root = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&root);
        for dir in [
            "pki/ca-trust/extracted/pem",
            "pki/tls/private",
            "certs",
            "toolchain/bin",
            "mirror",
            "home",
        ] {
            fs::create_dir_all(root.join(dir)).expect("layout");
        }
        let bundle = "ca-trust/extracted/pem/tls-ca-bundle.pem";
        fs::write(root.join("pki").join(bundle), "FAKE CA\n").expect("bundle");
        fs::write(root.join("pki/tls/private/host.key"), "FAKE KEY\n").expect("key");
        symlink(
            Path::new("/etc/pki").join(bundle),
            root.join("certs/ca-bundle.crt"),
        )
        .expect("link");
        write(&root.join("toolchain/bin/cargo"), PROBE).expect("probe");
        Self { root }
    }

    fn sandbox(&self) -> String {
        script(&View {
            toolchain: &self.root.join("toolchain/bin"),
            mirror: &self.root.join("mirror"),
            home: &self.root.join("home"),
            environment: &[("PATH".to_owned(), "/usr/bin:/bin".to_owned())],
            hidden: &Inert::default(),
        })
        .expect("script")
    }

    /// A command on this computer: the real one, but for its `/etc`.
    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new("bwrap");
        command.args(["--dev-bind", "/", "/", "--tmpfs", "/etc"]);
        for file in ["/etc/passwd", "/etc/group", "/etc/ld.so.cache"] {
            command.args(["--ro-bind-try", file, file]);
        }
        // Writable here, so only the sandbox under test can refuse a write.
        for (from, to) in [("pki", "/etc/pki"), ("certs", "/etc/ssl/certs")] {
            command.arg("--bind").arg(self.root.join(from)).arg(to);
        }
        command.current_dir(self.root.join("mirror")).arg(program);
        command
    }

    /// What the probe prints when `script` is what runs it.
    fn probe(&self, script: &str) -> String {
        let path = self.root.join("sandboxed-cargo");
        write(&path, script).expect("sandbox");
        let out = self.command(&path).output().expect("bwrap");
        let printed = [out.stdout, out.stderr].concat();
        let printed = String::from_utf8_lossy(&printed).into_owned();
        assert!(out.status.success(), "{printed}");
        printed
    }
}

impl Drop for Fedora {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Whether one sandbox can start inside another here. Written past the test
/// harness's capture, so that a log tells a skipped test from a passed one.
fn can_nest(fedora: &Fedora) -> bool {
    let path = fedora.root.join("nested");
    let nested =
        "#!/bin/sh\nexec bwrap --unshare-all --unshare-user --ro-bind / / --proc /proc true\n";
    write(&path, nested).expect("nested");
    let runs = fedora
        .command(&path)
        .output()
        .is_ok_and(|out| out.status.success());
    if !runs {
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED: fedoras_certificates_are_shown_and_its_keys_are_not (no nested bubblewrap here)"
        );
    }
    runs
}

#[test]
fn fedoras_certificates_are_shown_and_its_keys_are_not() {
    let fedora = Fedora::new();
    if !can_nest(&fedora) {
        return;
    }
    let sandbox = fedora.sandbox();
    let shown = fedora.probe(&sandbox);
    assert!(shown.contains("FAKE CA"), "{shown}");
    assert!(shown.contains("NO KEY"), "{shown}");
    assert!(!shown.contains("FAKE KEY"), "{shown}");
    assert!(shown.contains("Read-only file system"), "{shown}");
    assert!(!shown.contains("PLANTED"), "{shown}");

    // Without its mount the link leads nowhere, so the probe does look.
    let old = sandbox.replace(NEW_BIND, "");
    assert_ne!(old, sandbox);
    let shown = fedora.probe(&old);
    assert!(shown.contains("NO CERTIFICATES"), "{shown}");
}
