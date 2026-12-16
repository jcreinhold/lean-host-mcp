//! A small Lake project for build tests: `Chain.C` imports `Chain.B`, which
//! imports `Chain.A` and `Dep` from a path dependency in `dep/`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use lean_host_mcp::ToolchainId;

use super::support::TestResult;

/// The Lean sysroot and `lean-toolchain` pin the ignored toolchain tests use:
/// the fixture's pin from `LEAN_HOST_MCP_TEST_FIXTURE`, or the version of the
/// Lean at `LEAN_SYSROOT`.
fn sysroot_and_pin() -> TestResult<(PathBuf, String)> {
    let fixture_pin = std::env::var_os("LEAN_HOST_MCP_TEST_FIXTURE")
        .map(|root| fs::read_to_string(PathBuf::from(root).join("lean-toolchain")))
        .transpose()?;
    let sysroot = match std::env::var_os("LEAN_SYSROOT") {
        Some(root) => PathBuf::from(root),
        None => ToolchainId::parse(
            fixture_pin
                .as_deref()
                .ok_or("set LEAN_HOST_MCP_TEST_FIXTURE or LEAN_SYSROOT for this ignored test")?,
        )?
        .elan_dir()?,
    };
    let pin = if let Some(pin) = fixture_pin {
        pin.trim().to_owned()
    } else {
        let version = Command::new(sysroot.join("bin/lean")).arg("--version").output()?;
        if !version.status.success() {
            return Err(format!("lean --version failed: {version:?}").into());
        }
        let output = String::from_utf8(version.stdout)?;
        let version = output
            .split_once("version ")
            .and_then(|(_, rest)| rest.split_once(','))
            .map(|(version, _)| version)
            .ok_or("could not identify compiler version")?;
        format!("leanprover/lean4:v{version}")
    };
    Ok((sysroot, pin))
}

/// A built chain project in a temporary directory. The directory goes when
/// the value drops.
pub struct Chain {
    /// The project's Lake root.
    pub root: PathBuf,
    sysroot: PathBuf,
    _dir: tempfile::TempDir,
}

impl Chain {
    /// Write `text` to `relative` under the root.
    ///
    /// # Errors
    ///
    /// Fails when the file or its parent directory cannot be written.
    pub fn write(&self, relative: &str, text: &str) -> TestResult {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, text)?;
        Ok(())
    }

    /// Run the toolchain's `lake` with `args` in the root, outside the server,
    /// with the environment a build step gets.
    ///
    /// # Errors
    ///
    /// Fails when Lake cannot start or does not pass; the error holds Lake's
    /// output.
    pub fn lake(&self, args: &[&str]) -> TestResult {
        let output = Command::new(self.sysroot.join("bin/lake"))
            .args(args)
            .current_dir(&self.root)
            .env("LEAN_SYSROOT", &self.sysroot)
            .env("LAKE_ARTIFACT_CACHE", "false")
            .env_remove("LEAN_PATH")
            .output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "lake {args:?} failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
            .into())
        }
    }

    /// The `.olean` Lake builds for module `module` of the root package.
    pub fn olean(&self, module: &str) -> PathBuf {
        self.root
            .join(".lake/build/lib/lean")
            .join(module.replace('.', "/"))
            .with_extension("olean")
    }
}

const FILES: &[(&str, &str)] = &[
    // A Lean lakefile, as Proofs has: Lake caches its elaborated form under
    // `.lake/config`, which a TOML lakefile never gets.
    (
        "lakefile.lean",
        "import Lake\nopen Lake DSL\n\npackage chain\n\nrequire dep from \"dep\"\n\n@[default_target]\nlean_lib Chain\n",
    ),
    ("Chain.lean", "import Chain.C\n"),
    ("Chain/A.lean", "def a : Nat := 1\n"),
    ("Chain/B.lean", "import Chain.A\nimport Dep\n\ndef b : Nat := a + dep\n"),
    ("Chain/C.lean", "import Chain.B\n\ntheorem b_eq : b = 2 := rfl\n"),
    (
        "dep/lakefile.toml",
        "name = \"dep\"\ndefaultTargets = [\"Dep\"]\n\n[[lean_lib]]\nname = \"Dep\"\n",
    ),
    ("dep/Dep.lean", "def dep : Nat := 1\n"),
    // The dependency's own manifest, which Lake does not write.
    (
        "dep/lake-manifest.json",
        "{\"version\": \"1.3.0\", \"packagesDir\": \".lake/packages\", \"packages\": [], \"name\": \"dep\", \
         \"lakeDir\": \".lake\"}\n",
    ),
];

/// Write a chain project with the fixture's toolchain in a new directory under
/// `tmp`, such as the suite's `CARGO_TARGET_TMPDIR`, and build it.
///
/// # Errors
///
/// Fails when neither `LEAN_HOST_MCP_TEST_FIXTURE` nor `LEAN_SYSROOT` names a
/// Lean, when a file cannot be written, or when `lake build` fails.
pub fn chain_project(tmp: impl AsRef<Path>) -> TestResult<Chain> {
    let (sysroot, pin) = sysroot_and_pin()?;
    let dir = tempfile::tempdir_in(tmp)?;
    let chain = Chain {
        root: dir.path().canonicalize()?,
        sysroot: sysroot.canonicalize()?,
        _dir: dir,
    };
    chain.write("lean-toolchain", &format!("{pin}\n"))?;
    for (path, text) in FILES {
        chain.write(path, text)?;
    }
    chain.lake(&["build"])?;
    Ok(chain)
}
