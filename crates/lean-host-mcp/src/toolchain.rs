//! Resolve a Lake project's `lean-toolchain` pin to the matching
//! per-toolchain worker binary on disk.
//!
//! Two value types and one error live here:
//!
//! - [`ToolchainId`] is the canonical short form of a toolchain pin
//!   (e.g. `v4.30.0`, `nightly-2026-05-20`). [`ToolchainId::parse`] accepts
//!   either the bare short form or the elan-style `leanprover/lean4:<id>`.
//!   [`ToolchainId::from_lake_root`] reads `<root>/lean-toolchain` and parses it.
//! - [`WorkerBinary`] is the resolved path to a worker binary that links
//!   the corresponding Lean shared library. It lives in the worker directory
//!   [`workers_dir`] picks for a Lake root, at
//!   `<dir>/<id>/<generation>/lean-host-mcp-worker`, where the file
//!   `<dir>/<id>/current-generation` names the generation.
//! - [`ToolchainError`] is the typed failure surface. Project-open code
//!   maps it into [`crate::error::ServerError::BadProject`] with the
//!   [`install_fix`] command, so the fix flows through to the client.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::config_file::{self, ConfigFile, Env};
use crate::smoke::SmokeOutcome;
use lean_host_mcp_worker::Deployment;

/// Env var that names elan's home, as elan itself reads it.
pub const ELAN_HOME_ENV: &str = "ELAN_HOME";

/// The `[install] elan_home` of the Lake root this process serves, set by
/// [`use_recorded_elan_home`].
static RECORDED_ELAN_HOME: OnceLock<PathBuf> = OnceLock::new();

/// Look for elan in `path` when `ELAN_HOME` is unset.
///
/// `path` is the `[install] elan_home` that `install` recorded for the Lake
/// root this process serves. Call it once, before any toolchain lookup.
///
/// # Errors
///
/// Fails when an earlier call recorded another path.
pub fn use_recorded_elan_home(path: &Path) -> io::Result<()> {
    if RECORDED_ELAN_HOME.get_or_init(|| path.to_path_buf()) == path {
        Ok(())
    } else {
        Err(io::Error::other(
            "the recorded elan home is already set to another path",
        ))
    }
}

/// Elan's home, where the Lean toolchains are.
///
/// It is `ELAN_HOME`, then the recorded `[install] elan_home`, then
/// `$HOME/.elan`. `install`, `install-worker` and the server all resolve it
/// here, and set it as `ELAN_HOME` on the Lean and Lake processes they start.
#[must_use]
pub fn elan_home() -> Option<PathBuf> {
    elan_home_from(
        &config_file::process_env,
        RECORDED_ELAN_HOME.get().map(PathBuf::as_path),
        dirs::home_dir(),
    )
}

/// Set `ELAN_HOME` on `command` to [`elan_home`], so the Lean, Lake or Cargo
/// process it starts finds the same elan whatever its `HOME`.
pub(crate) fn pass_elan_home(command: &mut std::process::Command) {
    if let Some(home) = elan_home() {
        command.env(ELAN_HOME_ENV, home);
    }
}

/// [`elan_home`] with its inputs passed in. An empty `ELAN_HOME` counts as unset.
pub(crate) fn elan_home_from(env: Env<'_>, recorded: Option<&Path>, home: Option<PathBuf>) -> Option<PathBuf> {
    config_file::env_value(env, ELAN_HOME_ENV)
        .map(PathBuf::from)
        .or_else(|| recorded.map(Path::to_path_buf))
        .or_else(|| home.map(|home| home.join(".elan")))
}

/// Canonical short form of a Lean toolchain pin (e.g. `v4.30.0`,
/// `nightly-2026-05-20`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolchainId(String);

/// File name of the per-toolchain worker binary inside a worker directory.
pub const WORKER_FILE_NAME: &str = "lean-host-mcp-worker";

/// What a refusal adds when an older release's install could be the cause:
/// the server reads no install layout or record that an older release left.
pub(crate) const OLDER_INSTALL: &str = "an install by an older lean-host-mcp must be redone";

/// Env var that overrides the worker directory for every Lake root, for
/// example to serve a worker built in this checkout. It beats the config
/// files' `[install] workers_dir`.
pub const WORKERS_DIR_ENV: &str = "LEAN_HOST_MCP_WORKERS_DIR";

/// The worker directory for Lake root `root`: `flag` (a CLI flag), then
/// `LEAN_HOST_MCP_WORKERS_DIR`, then `[install] workers_dir` from the root's
/// config files, then `<root>/.local/lean-host-mcp/workers`.
///
/// `install`, `install-worker` and the server all pick the directory here, so
/// the server looks where install put the worker.
///
/// # Errors
///
/// Names the config file that cannot be read or parsed.
pub fn workers_dir(root: &Path, flag: Option<&Path>) -> Result<PathBuf, String> {
    workers_dir_with(root, flag, &config_file::process_env)
}

/// [`workers_dir`] with the env lookup passed in.
pub(crate) fn workers_dir_with(root: &Path, flag: Option<&Path>, env: Env<'_>) -> Result<PathBuf, String> {
    config_file::pick_dir(
        flag,
        env,
        WORKERS_DIR_ENV,
        || Ok(ConfigFile::load(Some(root))?.install.workers_dir(root)),
        || config_file::local_dir(root).join("workers"),
    )
}

/// The command that installs what Lake root `root` needs to serve:
/// `<this executable> install --lake-root <root>`, quoted for a POSIX shell.
#[must_use]
pub fn install_fix(root: &Path) -> String {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("lean-host-mcp"));
    format!(
        "{} install --lake-root {}",
        shell_word(&exe.to_string_lossy()),
        shell_word(&root.to_string_lossy())
    )
}

/// `word` as one POSIX shell word: unchanged when it holds only safe
/// characters, else single-quoted.
pub(crate) fn shell_word(word: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "/._-+=:,@%".contains(c);
    if !word.is_empty() && word.chars().all(safe) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

impl ToolchainId {
    /// Parse from a `lean-toolchain` line. Accepts the elan-style
    /// `leanprover/lean4:<id>` and the bare `<id>` short form.
    ///
    /// ```
    /// use lean_host_mcp::ToolchainId;
    ///
    /// let pin = ToolchainId::parse("leanprover/lean4:v4.37.0\n")?;
    /// assert_eq!(pin.as_str(), "v4.37.0");
    /// assert_eq!(pin, ToolchainId::parse("v4.37.0")?);
    /// # Ok::<(), lean_host_mcp::toolchain::ToolchainError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// [`ToolchainError::UnparseableToolchainString`] if the input is
    /// empty, contains whitespace or other unexpected characters, or
    /// names a Lean fork we do not understand.
    pub fn parse(raw: &str) -> Result<Self, ToolchainError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ToolchainError::UnparseableToolchainString(raw.to_owned()));
        }
        let short = if let Some(rest) = trimmed.strip_prefix("leanprover/lean4:") {
            rest
        } else if trimmed.contains(':') || trimmed.contains('/') {
            return Err(ToolchainError::UnparseableToolchainString(raw.to_owned()));
        } else {
            trimmed
        };
        if short.is_empty() || short.chars().any(char::is_whitespace) {
            return Err(ToolchainError::UnparseableToolchainString(raw.to_owned()));
        }
        Ok(Self(short.to_owned()))
    }

    /// Read `<root>/lean-toolchain` and parse it.
    ///
    /// # Errors
    ///
    /// [`ToolchainError::LeanToolchainFileMissing`] if the file is absent
    /// or unreadable. Forwards [`Self::parse`]'s error otherwise.
    pub fn from_lake_root(root: &Path) -> Result<Self, ToolchainError> {
        let path = root.join("lean-toolchain");
        let contents =
            std::fs::read_to_string(&path).map_err(|_| ToolchainError::LeanToolchainFileMissing(path.clone()))?;
        Self::parse(&contents)
    }

    /// Resolved path to the elan toolchain root
    /// (`<elan home>/toolchains/leanprover--lean4---<id>`, with the elan home
    /// from [`elan_home`]).
    ///
    /// # Errors
    ///
    /// [`ToolchainError::ElanToolchainNotInstalled`] if the directory is
    /// absent. Returns the path even when present so callers can build
    /// further on top of it.
    pub fn elan_dir(&self) -> Result<PathBuf, ToolchainError> {
        let name = format!("leanprover--lean4---{}", self.0);
        let Some(home) = elan_home() else {
            return Err(ToolchainError::ElanToolchainNotInstalled {
                toolchain: self.clone(),
                elan_dir: Path::new("$ELAN_HOME/toolchains").join(name),
            });
        };
        let dir = home.join("toolchains").join(name);
        if dir.is_dir() {
            Ok(dir)
        } else {
            Err(ToolchainError::ElanToolchainNotInstalled {
                toolchain: self.clone(),
                elan_dir: dir,
            })
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The Lean version this pin names: the id without one leading `v`
    /// (`v4.31.0-rc1` gives `4.31.0-rc1`, the form lean-rs tabulates and Lean
    /// reports at run time).
    #[must_use]
    pub fn lean_version(&self) -> &str {
        self.0.strip_prefix('v').unwrap_or(&self.0)
    }

    /// The lean-rs supported-window entry for this pin, if it is in the window.
    #[must_use]
    pub fn supported(&self) -> Option<&'static lean_toolchain::SupportedToolchain> {
        lean_toolchain::supported_for(self.lean_version())
    }

    /// Total-order key for presenting toolchains in a sensible order: numbered
    /// releases sorted semantically (a release candidate sorts *before* its
    /// release, e.g. `v4.31.0-rc1 < v4.31.0`), then non-numbered pins
    /// (`nightly-*`) after, ordered by their string (dates sort naturally).
    ///
    /// Reuses `version_key` so the ordering matches the supported-window
    /// logic. Callers (`install-worker` listing/scan) `.cmp()` these keys
    /// instead of comparing the raw strings, whose lexical order wrongly puts
    /// `v4.31.0-rc1` *after* `v4.31.0` (the release is a prefix of the rc).
    #[must_use]
    pub fn sort_key(&self) -> (u8, (u32, u32, u32, u8, u32), String) {
        match version_key(self.lean_version()) {
            Some(k) => (0, k, String::new()),
            None => (1, (0, 0, 0, 0, 0), self.0.clone()),
        }
    }

    /// Classify this pin against the lean-rs supported window.
    ///
    /// Pure: reads only [`lean_toolchain::SUPPORTED_TOOLCHAINS`], no IO, and
    /// queries it with [`Self::lean_version`]. A pin that does not parse as
    /// `X.Y.Z[-rcN]` (e.g. `nightly-2026-05-20`) is
    /// [`WindowVerdict::Unknown`] — allowed, never a crash.
    ///
    /// Used by `install-worker` *before* it spends minutes building (the
    /// worker does not exist yet, so the full [`WorkerBinary::resolve_ready`]
    /// gate cannot answer), by `--list`, and internally by the gate.
    #[must_use]
    pub fn window_verdict(&self) -> WindowVerdict {
        if self.supported().is_some() {
            return WindowVerdict::Supported;
        }
        match version_key(self.lean_version()) {
            Some(pin) => {
                let (window, nearest) = out_of_window_bounds(pin);
                WindowVerdict::OutOfWindow { window, nearest }
            }
            None => WindowVerdict::Unknown,
        }
    }
}

impl fmt::Display for ToolchainId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Resolved path to a per-toolchain worker binary.
#[derive(Debug, Clone)]
pub struct WorkerBinary {
    pub path: PathBuf,
    pub toolchain: ToolchainId,
}

impl WorkerBinary {
    /// Look up the worker binary for `toolchain` in the worker directory
    /// `dir`: the one in the generation that `<dir>/<id>/current-generation`
    /// names.
    ///
    /// # Errors
    ///
    /// [`ToolchainError::WorkerNotInstalled`] when the slot has no valid
    /// selector or its generation holds no worker.
    pub fn resolve_in(toolchain: &ToolchainId, dir: &Path) -> Result<Self, ToolchainError> {
        let not_installed = || ToolchainError::WorkerNotInstalled {
            toolchain: toolchain.clone(),
            dir: dir.to_path_buf(),
        };
        let generation = Self::selected_dir(&dir.join(toolchain.as_str()))
            .ok()
            .flatten()
            .ok_or_else(not_installed)?;
        let path = generation.join(WORKER_FILE_NAME);
        if !path.is_file() {
            return Err(not_installed());
        }
        Ok(Self {
            path,
            toolchain: toolchain.clone(),
        })
    }

    /// The generation that `<slot>/current-generation` names, or `None` when
    /// the slot has no selector. A malformed selector is an error, so it never
    /// revives an old binary.
    pub(crate) fn selected_dir(slot: &Path) -> std::io::Result<Option<PathBuf>> {
        use std::io::Read as _;
        let selector = slot.join("current-generation");
        let invalid = || crate::error::invalid_data("invalid installed worker generation");
        match std::fs::symlink_metadata(&selector) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Ok(meta) if meta.is_file() && meta.len() <= 80 => {}
            Err(e) => return Err(e),
            Ok(_) => return Err(invalid()),
        }
        let mut file = std::fs::File::open(&selector)?;
        let mut name = String::new();
        file.by_ref().take(81).read_to_string(&mut name)?;
        if name.len() > 80
            || !name
                .strip_prefix("generation-")
                .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            return Err(invalid());
        }
        let path = slot.join(name);
        if !std::fs::symlink_metadata(&path)?.is_dir() {
            return Err(invalid());
        }
        Ok(Some(path))
    }

    /// The one answer project-open needs about a pinned toolchain: window
    /// membership, elan + worker install presence, and the generation's
    /// `worker.json`, folded into a single [`Readiness`] verdict the caller
    /// maps to one outcome (spawn, warn-and-spawn, or a typed `BadProject`).
    ///
    /// This hides five independently-volatile decisions behind one call — the
    /// window source ([`ToolchainId::window_verdict`]), the elan layout
    /// ([`ToolchainId::elan_dir`]), the worker install layout
    /// ([`Self::resolve_in`]), the header-digest provenance
    /// mechanism, and the recorded smoke test (both via the private
    /// `WorkerSidecar`) — so no call site consults a classifier and a separate
    /// provenance check. An out-of-window pin short-circuits before any
    /// filesystem probe, so the caller gets the window message even when the
    /// bogus toolchain was never installed.
    ///
    /// On the happy path it hashes `<elan_dir>/include/lean/lean.h` and the
    /// worker binary once; this belongs on the cold resolve/open path, not the
    /// warm per-call path. `dir` is the worker directory.
    #[must_use]
    pub fn resolve_ready(pin: &ToolchainId, dir: &Path) -> Readiness {
        // Window first: an out-of-window pin can never load, and the bogus
        // toolchain is usually not installed, so checking elan first would
        // bury the useful "outside the window" message.
        if let WindowVerdict::OutOfWindow { window, nearest } = pin.window_verdict() {
            return Readiness::Unsupported { window, nearest };
        }
        let elan_dir = match pin.elan_dir() {
            Ok(dir) => dir,
            Err(ToolchainError::ElanToolchainNotInstalled { toolchain, elan_dir }) => {
                return Readiness::ToolchainNotInstalled { toolchain, elan_dir };
            }
            Err(_) => {
                return Readiness::ToolchainNotInstalled {
                    toolchain: pin.clone(),
                    elan_dir: PathBuf::new(),
                };
            }
        };
        let current = hash_lean_header(&elan_dir).ok();
        Self::resolve_ready_with(pin, dir, elan_dir, current.as_deref())
    }

    /// [`Self::resolve_ready`] with the resolved `lean_sysroot` (the
    /// toolchain's `elan_dir`) and the already-computed current `lean.h`
    /// digest injected rather than read from the filesystem. The test suite
    /// drives the gate's window/install/provenance logic through this seam
    /// without a real toolchain on disk.
    #[must_use]
    pub fn resolve_ready_with(
        pin: &ToolchainId,
        dir: &Path,
        lean_sysroot: PathBuf,
        current_digest: Option<&str>,
    ) -> Readiness {
        // Self-contained for direct test callers: re-check the window so the
        // seam alone produces the full verdict set.
        let window = pin.window_verdict();
        if let WindowVerdict::OutOfWindow { window, nearest } = window {
            return Readiness::Unsupported { window, nearest };
        }
        let Ok(worker) = Self::resolve_in(pin, dir) else {
            return Readiness::NotInstalled { toolchain: pin.clone() };
        };
        let unusable = |detail: String| Readiness::Unusable {
            toolchain: pin.clone(),
            detail,
        };
        // The record, then in order of severity: header drift, protocol
        // mismatch, then a generation that did not pass its smoke test or no
        // longer matches its record.
        let generation = worker.path.parent().unwrap_or(&worker.path);
        let Some(record) = WorkerSidecar::load(generation) else {
            return unusable(format!("its worker.json is missing or unreadable; {OLDER_INSTALL}"));
        };
        if let Some(current) = current_digest
            && !record.header_matches(current)
        {
            return Readiness::Stale { toolchain: pin.clone() };
        }
        let worker_protocol = record.protocol_version();
        if worker_protocol != lean_rs_worker_protocol::protocol::PROTOCOL_VERSION {
            return Readiness::Incompatible {
                toolchain: pin.clone(),
                worker_protocol,
                host_protocol: lean_rs_worker_protocol::protocol::PROTOCOL_VERSION,
            };
        }
        if record.smoke().is_none() {
            return unusable("its install did not pass the smoke test".to_owned());
        }
        if !record.deploys(&worker, &lean_sysroot) {
            return unusable("its generation differs from its worker.json".to_owned());
        }
        if matches!(window, WindowVerdict::Unknown) {
            return Readiness::UnknownPin {
                pin: pin.as_str().to_owned(),
                worker,
                lean_sysroot,
            };
        }
        Readiness::Ready { worker, lean_sysroot }
    }
}

/// Where a pin sits relative to the lean-rs supported window. Pure data
/// derived from [`lean_toolchain::SUPPORTED_TOOLCHAINS`] — see
/// [`ToolchainId::window_verdict`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowVerdict {
    /// Pin matches a known supported toolchain exactly.
    Supported,
    /// Numbered pin (`X.Y.Z[-rcN]`) with no matching entry. `window` is the
    /// inclusive `floor ..= head` range; `nearest` is the closest supported
    /// version to migrate to.
    OutOfWindow { window: String, nearest: String },
    /// Pin does not name a numbered release (e.g. `nightly-*`): allowed, but
    /// the host cannot vouch for it.
    Unknown,
}

impl WindowVerdict {
    /// One-word label for the `install-worker --list` `support` column:
    /// `supported` (lean-rs supports this version), `unsupported` (a numbered
    /// release outside the window), or `unknown` (not a numbered release, e.g.
    /// a nightly).
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::OutOfWindow { .. } => "unsupported",
            Self::Unknown => "unknown",
        }
    }
}

/// Single verdict for a pinned toolchain at project-open time.
///
/// Produced by [`WorkerBinary::resolve_ready`]; each variant maps to
/// exactly one caller outcome (spawn, warn-and-spawn, or a typed
/// `BadProject`).
#[derive(Debug)]
pub enum Readiness {
    /// Spawn the worker. `lean_sysroot` is the toolchain's `elan_dir` (the
    /// child's `LEAN_SYSROOT`).
    Ready {
        worker: WorkerBinary,
        lean_sysroot: PathBuf,
    },
    /// Numbered pin outside the supported window. Carries the window range and
    /// the nearest supported version.
    Unsupported { window: String, nearest: String },
    /// The toolchain's `lean.h` changed since the worker was built: rebuild it.
    Stale { toolchain: ToolchainId },
    /// The installed worker records a different wire protocol. Refuse it
    /// before spawn and provide the exact reinstall action.
    Incompatible {
        toolchain: ToolchainId,
        worker_protocol: u16,
        host_protocol: u16,
    },
    /// The selected generation cannot be served: its `worker.json` does not
    /// load, its install did not pass the smoke test, or its worker binary,
    /// toolchain or Lean prefix differs from the record. `detail` says which.
    /// A hard verdict: the server refuses before it starts the worker.
    Unusable { toolchain: ToolchainId, detail: String },
    /// No selected generation with a worker binary for this pin. An older
    /// release's install without a generation selector counts as none.
    NotInstalled { toolchain: ToolchainId },
    /// The pinned elan toolchain itself is not installed under the elan home.
    ToolchainNotInstalled { toolchain: ToolchainId, elan_dir: PathBuf },
    /// Pin is installed and header-fresh but unrecognized (`nightly-*`):
    /// proceed, but flag it to the caller. Carries `lean_sysroot` so the caller
    /// can spawn just like [`Self::Ready`].
    UnknownPin {
        pin: String,
        worker: WorkerBinary,
        lean_sysroot: PathBuf,
    },
}

/// Sortable key for a Lean version string `X.Y.Z` or `X.Y.Z-rcN`.
///
/// The fourth slot orders release candidates *before* their release
/// (`0` = rc, `1` = release), so `4.31.0-rc1 < 4.31.0`. Returns `None` for
/// anything that is not a numbered release (e.g. `nightly-*`).
fn version_key(s: &str) -> Option<(u32, u32, u32, u8, u32)> {
    let (core, rc) = match s.split_once("-rc") {
        Some((core, rc)) => (core, Some(rc.parse::<u32>().ok()?)),
        None => (s, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(match rc {
        Some(n) => (major, minor, patch, 0, n),
        None => (major, minor, patch, 1, 0),
    })
}

/// Collapse a [`version_key`] into a single monotonic scalar, so version
/// nearness is a difference on a number line rather than a per-component
/// comparison.
///
/// Each field gets a positional weight large enough that a higher field always
/// dominates a lower one (major ≫ minor ≫ patch ≫ rc/release split ≫ rc
/// number). This is what makes "nearest" behave: a pin a whole major above the
/// head is closest to the head (largest scalar), not to whichever lower version
/// happens to share a digit, and `4.31.0-rc1` is closest to its own release
/// `4.31.0` (one rc step, weight ~10³) rather than to `4.30.0` (a minor away,
/// weight ~10⁹). The weights assume the realistic ranges of a Lean version
/// (each field < 1000); see the supported-window table.
fn version_scalar((major, minor, patch, rc_flag, rc_num): (u32, u32, u32, u8, u32)) -> u64 {
    // Saturating throughout (workspace denies unchecked arithmetic); the
    // realistic field ranges are nowhere near `u64::MAX`, so saturation never
    // bites — it just keeps the lint happy and the mapping total.
    u64::from(major)
        .saturating_mul(1_000_000_000_000)
        .saturating_add(u64::from(minor).saturating_mul(1_000_000_000))
        .saturating_add(u64::from(patch).saturating_mul(1_000_000))
        .saturating_add(u64::from(rc_flag).saturating_mul(1_000))
        .saturating_add(u64::from(rc_num))
}

/// The `floor ..= head` window string and the nearest supported version for a
/// numbered pin outside the window. Both derive from
/// [`lean_toolchain::SUPPORTED_TOOLCHAINS`] (ordered ascending; each entry's
/// first version is canonical) — never a hardcoded literal list.
///
/// "Nearest" scans every supported version and picks the one whose
/// [`version_scalar`] lies closest to the pin's, ties broken toward the newer
/// version to bias migration forward. This is why `v4.30.0-rc1` resolves to
/// `4.30.0` (one rc step away) rather than the window floor: the old logic only
/// compared the pin against the head and fell back to the floor for everything
/// below it.
fn out_of_window_bounds(pin: (u32, u32, u32, u8, u32)) -> (String, String) {
    let canonical: Vec<&str> = lean_toolchain::SUPPORTED_TOOLCHAINS
        .iter()
        .filter_map(|t| t.versions.first().copied())
        .collect();
    bounds_among(&canonical, pin)
}

/// [`out_of_window_bounds`] for the window `canonical`: each supported entry's
/// canonical version, in ascending order. The tests call it on a window with
/// releases between its floor and head, which lean-rs's table may lack.
fn bounds_among(canonical: &[&str], pin: (u32, u32, u32, u8, u32)) -> (String, String) {
    let floor = canonical.first().copied().unwrap_or_default();
    let head = canonical.last().copied().unwrap_or_default();
    let window = format!("{floor} ..= {head}");
    let pin_scalar = version_scalar(pin);
    let nearest = canonical
        .iter()
        .copied()
        .filter_map(|v| version_key(v).map(|key| (v, version_scalar(key))))
        .min_by(|(_, a), (_, b)| {
            a.abs_diff(pin_scalar)
                .cmp(&b.abs_diff(pin_scalar))
                // Equal distance (pin sits exactly between two releases): prefer
                // the newer supported version, so callers are nudged forward.
                .then_with(|| b.cmp(a))
        })
        .map_or(floor, |(v, _)| v);
    (window, nearest.to_owned())
}

/// Full SHA-256 (lowercase hex) of `<elan_dir>/include/lean/lean.h`. The
/// robust toolchain-identity check: a version string can lie (an rc
/// republished under the same id), the header digest cannot.
pub(crate) fn hash_lean_header(elan_dir: &Path) -> std::io::Result<String> {
    crate::digest::file_sha256_hex(&elan_dir.join("include").join("lean").join("lean.h"))
}

/// The record that `install-worker` writes as `worker.json` in each
/// generation.
///
/// Records what the worker was built against, so [`WorkerBinary::resolve_ready`]
/// can detect header drift (the toolchain's `lean.h` changing under a worker
/// that keeps being selected), and the [`Deployment`] the worker checks itself
/// against. Every field but `smoke` is required, so a record that an older
/// release wrote without one does not load. Fields stay private; callers go
/// through the query methods.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct WorkerSidecar {
    toolchain: String,
    deployment: Deployment,
    /// Full SHA-256 of the `lean.h` the worker was built against.
    header_digest: String,
    /// `lean_toolchain::LEAN_VERSION` the host was built against.
    built_against_lean_version: String,
    /// The `lean-host-mcp` package version that built this worker. The worker
    /// and host crates release together, so install replaces a worker that
    /// another release built. The server's gate still serves one whose
    /// `worker_protocol_version` matches.
    built_by_host_version: String,
    /// `lean-rs-worker-protocol` wire version the worker speaks.
    worker_protocol_version: u16,
    /// Whether `supported_by_digest(header_digest)` matched at build time.
    digest_supported_at_build: bool,
    /// The smoke test's verdict. A candidate's record has none until its
    /// worker passes, and install selects a generation only after that.
    smoke: Option<SmokeOutcome>,
}

/// Non-builtin modules used to bootstrap the installed one-shot batch verifier.
pub const VERIFIER_MODULES: &[&str] = &[
    "LeanRsHostShims.InfoTree",
    "LeanRsHostShims.Elaboration",
    "LeanRsHostShims.Environment",
    "LeanRsInterop.Callback",
    "LeanRsInterop.Callback.String",
    "LeanRsInterop.Callback.Tick",
];

impl WorkerSidecar {
    pub(crate) fn into_deployment(self) -> Deployment {
        self.deployment
    }

    /// A deployment of the worker with digest `worker_sha256`, built against
    /// `sysroot`, with an empty shim set.
    #[cfg(test)]
    pub(crate) fn test_deployment(worker_sha256: &str, sysroot: &Path) -> Deployment {
        Deployment {
            worker_sha256: worker_sha256.to_owned(),
            sysroot: sysroot.to_owned(),
            prepared: lean_rs_worker_protocol::types::LeanWorkerPreparedHostArtifacts {
                protocol: 1,
                shim_manifest_path: "shims/test".into(),
                shim_manifest_json: "{}".into(),
                shim_search_paths: vec![],
            },
            files: std::collections::BTreeMap::new(),
        }
    }

    /// Install a stub generation for `id` in the worker directory `dir`:
    /// `<dir>/<id>/current-generation` selects `generation-test`, which holds a
    /// worker file and a record that passed its smoke test, built against
    /// `sysroot` and the `lean.h` with digest `header`. Returns the generation
    /// and its record.
    #[cfg(test)]
    pub(crate) fn install_stub(
        dir: &Path,
        id: &ToolchainId,
        header: &str,
        sysroot: &Path,
    ) -> anyhow::Result<(PathBuf, Self)> {
        let slot = dir.join(id.as_str());
        let generation = slot.join("generation-test");
        std::fs::create_dir_all(&generation)?;
        let worker = generation.join(WORKER_FILE_NAME);
        std::fs::write(&worker, b"#!/bin/sh\n")?;
        let digest = crate::cli::install_worker::sha256_prefix(&worker, 64)?;
        let mut record = Self::new(id, header.to_owned(), Self::test_deployment(&digest, sysroot));
        record.complete(&digest, SmokeOutcome::Passed)?;
        record.write(&generation)?;
        std::fs::write(slot.join("current-generation"), "generation-test")?;
        Ok((generation, record))
    }

    /// The record of a generation that runs `deployment`, before its smoke
    /// test.
    pub(crate) fn new(id: &ToolchainId, header_digest: String, deployment: Deployment) -> Self {
        Self {
            deployment,
            toolchain: id.as_str().to_owned(),
            digest_supported_at_build: lean_toolchain::supported_by_digest(&header_digest).is_some(),
            built_against_lean_version: lean_toolchain::LEAN_VERSION.to_owned(),
            built_by_host_version: env!("CARGO_PKG_VERSION").to_owned(),
            worker_protocol_version: lean_rs_worker_protocol::protocol::PROTOCOL_VERSION,
            header_digest,
            smoke: None,
        }
    }

    pub(crate) fn complete(&mut self, digest: &str, smoke: SmokeOutcome) -> std::io::Result<()> {
        if self.deployment.worker_sha256 != digest {
            return Err(crate::error::invalid_data("candidate worker changed during smoke"));
        }
        self.smoke = Some(smoke);
        Ok(())
    }

    pub(crate) fn write(&self, install_dir: &Path) -> std::io::Result<()> {
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(install_dir.join(lean_host_mcp_worker::RECORD_FILE_NAME), json)
    }

    /// Load `<install_dir>/worker.json`, with the deployment's paths resolved
    /// there. `None` when the record is missing, too large or malformed, as a
    /// record that an older release wrote can be.
    pub(crate) fn load(install_dir: &Path) -> Option<Self> {
        let bytes = lean_host_mcp_worker::read_record(install_dir).ok()?;
        let mut record: Self = serde_json::from_slice(&bytes).ok()?;
        record.deployment.resolve_in(install_dir).ok()?;
        Some(record)
    }

    /// Whether the record describes `worker` run with the Lean prefix
    /// `lean_sysroot`: the same toolchain and prefix, and a worker binary with
    /// the recorded digest.
    pub(crate) fn deploys(&self, worker: &WorkerBinary, lean_sysroot: &Path) -> bool {
        self.toolchain == worker.toolchain.as_str()
            && self.deployment.sysroot == lean_sysroot
            && std::fs::symlink_metadata(&worker.path).is_ok_and(|meta| meta.is_file())
            && crate::cli::install_worker::sha256_prefix(&worker.path, 64)
                .is_ok_and(|digest| digest == self.deployment.worker_sha256)
    }

    /// Whether the recorded build-time digest still matches the toolchain.
    pub(crate) fn header_matches(&self, current_digest: &str) -> bool {
        self.header_digest == current_digest
    }

    /// Whether this `lean-host-mcp` release built the worker.
    pub(crate) fn built_by_this_host(&self) -> bool {
        self.built_by_host_version == env!("CARGO_PKG_VERSION")
    }

    /// The worker's wire protocol version.
    pub(crate) fn protocol_version(&self) -> u16 {
        self.worker_protocol_version
    }

    /// One-word protocol compatibility label for `install-worker --list`.
    pub(crate) fn protocol_status(&self) -> &'static str {
        if self.worker_protocol_version == lean_rs_worker_protocol::protocol::PROTOCOL_VERSION {
            "compatible"
        } else {
            "incompatible"
        }
    }

    /// One-word label for the `install-worker --list` `build` column, given the
    /// toolchain's current `lean.h` digest (`None` when it could not be read, so
    /// freshness cannot be judged): `fresh` (build still matches its toolchain),
    /// `stale` (the header drifted under it — rebuild), or `unknown`.
    pub(crate) fn header_status(&self, current_digest: Option<&str>) -> &'static str {
        match current_digest {
            Some(current) if self.header_matches(current) => "fresh",
            Some(_) => "stale",
            None => "unknown",
        }
    }

    /// The recorded smoke test verdict, if any.
    pub(crate) fn smoke(&self) -> Option<SmokeOutcome> {
        self.smoke
    }

    /// One-word label for the `install-worker --list` `runtime` column:
    /// `runs` once the worker passed its smoke test, else `untested`.
    pub(crate) fn smoke_status(&self) -> &'static str {
        if self.smoke.is_some() { "runs" } else { "untested" }
    }
}

/// Typed failures during toolchain resolution. Project-open code maps
/// these into [`crate::error::ServerError::BadProject`].
#[derive(Debug)]
pub enum ToolchainError {
    UnparseableToolchainString(String),
    LeanToolchainFileMissing(PathBuf),
    ElanToolchainNotInstalled { toolchain: ToolchainId, elan_dir: PathBuf },
    WorkerNotInstalled { toolchain: ToolchainId, dir: PathBuf },
}

impl fmt::Display for ToolchainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnparseableToolchainString(raw) => {
                write!(f, "could not parse lean-toolchain string: {raw:?}")
            }
            Self::LeanToolchainFileMissing(path) => {
                write!(f, "lean-toolchain file not found at {}", path.display())
            }
            Self::ElanToolchainNotInstalled { toolchain, elan_dir } => write!(
                f,
                "elan toolchain {} is not installed (expected {})",
                toolchain,
                elan_dir.display()
            ),
            Self::WorkerNotInstalled { toolchain, dir } => write!(
                f,
                "no worker for leanprover/lean4:{toolchain} in {} ({OLDER_INSTALL})",
                dir.display()
            ),
        }
    }
}

impl std::error::Error for ToolchainError {}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code uses unwrap/expect/panic to surface failure paths concisely"
)]
mod tests {
    use std::ffi::OsString;
    use std::fs;

    use super::*;

    #[test]
    fn elan_home_prefers_the_env_then_the_recorded_path_then_home() {
        let env = |value: &'static str| move |name: &str| (name == ELAN_HOME_ENV).then(|| OsString::from(value));
        let unset = |_: &str| None;
        let recorded = Some(Path::new("/recorded/elan"));
        let home = || Some(PathBuf::from("/home/user"));
        assert_eq!(
            elan_home_from(&env("/env/elan"), recorded, home()),
            Some(PathBuf::from("/env/elan"))
        );
        assert_eq!(
            elan_home_from(&unset, recorded, home()),
            Some(PathBuf::from("/recorded/elan"))
        );
        assert_eq!(
            elan_home_from(&env(""), recorded, home()),
            Some(PathBuf::from("/recorded/elan")),
            "an empty ELAN_HOME counts as unset"
        );
        assert_eq!(
            elan_home_from(&unset, None, home()),
            Some(PathBuf::from("/home/user/.elan"))
        );
        assert_eq!(elan_home_from(&unset, None, None), None);
    }

    #[test]
    fn parse_accepts_elan_prefix_and_bare_short_form() {
        assert_eq!(
            ToolchainId::parse("leanprover/lean4:v4.30.0").unwrap().as_str(),
            "v4.30.0",
        );
        assert_eq!(ToolchainId::parse("v4.30.0").unwrap().as_str(), "v4.30.0",);
        assert_eq!(
            ToolchainId::parse("nightly-2026-05-20").unwrap().as_str(),
            "nightly-2026-05-20",
        );
        assert_eq!(
            ToolchainId::parse("  leanprover/lean4:v4.30.0  \n").unwrap().as_str(),
            "v4.30.0",
        );
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(matches!(
            ToolchainId::parse(""),
            Err(ToolchainError::UnparseableToolchainString(_))
        ));
        assert!(matches!(
            ToolchainId::parse("v4 .30"),
            Err(ToolchainError::UnparseableToolchainString(_))
        ));
        // Unknown fork.
        assert!(matches!(
            ToolchainId::parse("acme/lean5:v6.0"),
            Err(ToolchainError::UnparseableToolchainString(_))
        ));
    }

    #[test]
    fn from_lake_root_reads_lean_toolchain_file() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("lean-toolchain"), "leanprover/lean4:v4.30.0\n").unwrap();
        let id = ToolchainId::from_lake_root(tmp.path()).unwrap();
        assert_eq!(id.as_str(), "v4.30.0");
    }

    #[test]
    fn from_lake_root_reports_missing_file() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(matches!(
            ToolchainId::from_lake_root(tmp.path()),
            Err(ToolchainError::LeanToolchainFileMissing(_))
        ));
    }

    #[test]
    fn missing_worker_names_the_toolchain_and_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::parse("v4.30.0").unwrap();
        let err = WorkerBinary::resolve_in(&id, tmp.path()).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "no worker for leanprover/lean4:v4.30.0 in {} ({OLDER_INSTALL})",
                tmp.path().display()
            )
        );
    }

    #[test]
    fn workers_dir_reads_the_lake_root_config() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let pick = |flag: Option<&Path>| workers_dir_with(root, flag, &|_| None).unwrap();
        assert_eq!(pick(None), root.join(".local/lean-host-mcp/workers"));
        fs::write(root.join("lean-host-mcp.toml"), "[install]\nworkers_dir = 'tracked'\n").unwrap();
        assert_eq!(pick(None), root.join("tracked"));
        config_file::ensure_local_dir(root).unwrap();
        fs::write(
            config_file::local_file(root),
            "[install]\nworkers_dir = '/local/workers'\n",
        )
        .unwrap();
        assert_eq!(pick(None), Path::new("/local/workers"));
        let env = |name: &str| (name == WORKERS_DIR_ENV).then(|| OsString::from("/env"));
        assert_eq!(
            workers_dir_with(root, None, &env).unwrap(),
            Path::new("/env"),
            "the env var beats both files"
        );
        assert_eq!(pick(Some(Path::new("/flag"))), Path::new("/flag"));
    }

    #[test]
    fn install_fix_is_one_shell_command() {
        let fix = install_fix(Path::new("/work/my project"));
        assert!(fix.ends_with(" install --lake-root '/work/my project'"), "got: {fix}");
        assert_eq!(shell_word("/plain/path-1.2"), "/plain/path-1.2");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
    }

    #[test]
    fn worker_binary_is_the_selected_generations() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::parse("v4.30.0").unwrap();
        let (generation, _) = WorkerSidecar::install_stub(tmp.path(), &id, "header", tmp.path()).unwrap();
        let resolved = WorkerBinary::resolve_in(&id, tmp.path()).unwrap();
        assert_eq!(resolved.path, generation.join(WORKER_FILE_NAME));
    }

    #[test]
    fn layouts_an_older_release_made_are_not_installed() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::parse(&format!("v{}", window_bounds().1)).unwrap();
        // A bare worker in the worker directory, and one in a slot that has no
        // generation selector.
        fs::write(tmp.path().join(WORKER_FILE_NAME), b"#!/bin/sh\n").unwrap();
        let slot = tmp.path().join(id.as_str());
        fs::create_dir_all(&slot).unwrap();
        fs::write(slot.join(WORKER_FILE_NAME), b"#!/bin/sh\n").unwrap();
        WorkerSidecar::new(&id, "d".into(), WorkerSidecar::test_deployment("x", tmp.path()))
            .write(&slot)
            .unwrap();
        assert!(matches!(
            WorkerBinary::resolve_in(&id, tmp.path()),
            Err(ToolchainError::WorkerNotInstalled { .. })
        ));
        assert_eq!(WorkerBinary::selected_dir(&slot).unwrap(), None);
        assert!(matches!(
            WorkerBinary::resolve_ready_with(&id, tmp.path(), tmp.path().to_owned(), Some("d")),
            Readiness::NotInstalled { .. }
        ));
    }

    /// The supported window's floor and head, read live from
    /// `SUPPORTED_TOOLCHAINS` so these tests track lean-rs rather than pin a
    /// literal that silently rots.
    fn window_bounds() -> (&'static str, &'static str) {
        let entries = lean_toolchain::SUPPORTED_TOOLCHAINS;
        let floor = entries.first().unwrap().versions.first().unwrap();
        let head = entries.last().unwrap().versions.first().unwrap();
        (floor, head)
    }

    #[test]
    fn lean_version_drops_the_elan_prefix_and_one_leading_v() {
        let (_, head) = window_bounds();
        let id = ToolchainId::parse(&format!("leanprover/lean4:v{head}")).unwrap();
        assert_eq!(id.lean_version(), head);
        assert_eq!(id.supported(), lean_toolchain::supported_for(head));
        assert!(id.supported().is_some());
        assert_eq!(
            ToolchainId::parse("nightly-2026-05-20").unwrap().lean_version(),
            "nightly-2026-05-20"
        );
    }

    #[test]
    fn window_verdict_accepts_in_window_pin_stripping_leading_v() {
        let (_, head) = window_bounds();
        let id = ToolchainId::parse(&format!("v{head}")).unwrap();
        assert_eq!(id.window_verdict(), WindowVerdict::Supported);
    }

    #[test]
    fn window_verdict_flags_above_head_pin_with_nearest_head() {
        let (floor, head) = window_bounds();
        let major: u32 = head.split('.').next().unwrap().parse().unwrap();
        let id = ToolchainId::parse(&format!("v{}.0.0", major + 1)).unwrap();
        match id.window_verdict() {
            WindowVerdict::OutOfWindow { window, nearest } => {
                assert_eq!(window, format!("{floor} ..= {head}"));
                assert_eq!(nearest, head);
            }
            other @ (WindowVerdict::Supported | WindowVerdict::Unknown) => {
                panic!("expected OutOfWindow, got {other:?}")
            }
        }
    }

    #[test]
    fn window_verdict_flags_below_floor_pin_with_nearest_floor() {
        let (floor, head) = window_bounds();
        let id = ToolchainId::parse("v0.0.0").unwrap();
        match id.window_verdict() {
            WindowVerdict::OutOfWindow { window, nearest } => {
                assert_eq!(window, format!("{floor} ..= {head}"));
                assert_eq!(nearest, floor);
            }
            other @ (WindowVerdict::Supported | WindowVerdict::Unknown) => {
                panic!("expected OutOfWindow, got {other:?}")
            }
        }
    }

    #[test]
    fn window_verdict_flags_in_between_patch_with_nearest_release() {
        // A patch above an interior supported release (`4.31.1` when the
        // window holds `4.31.0`) is out of window, and its nearest supported
        // version is that release, not the window floor or head. lean-rs may
        // support a single release, so the scan runs on a window with interior
        // releases, each paired with its rc as lean-rs tabulates them.
        let window = ["4.31.0-rc1", "4.31.0", "4.32.0-rc1", "4.32.0", "4.33.0-rc1", "4.33.0"];
        let (bounds, nearest) = super::bounds_among(&window, version_key("4.31.1").unwrap());
        assert_eq!(bounds, "4.31.0-rc1 ..= 4.33.0");
        assert_eq!(nearest, "4.31.0");
        // The live table gives the same scan: a patch above the head names it.
        let (_, head) = window_bounds();
        let mut parts = head.split("-rc").next().unwrap().split('.');
        let (major, minor) = (parts.next().unwrap(), parts.next().unwrap());
        let patch: u32 = parts.next().unwrap().parse().unwrap();
        let gap = format!("{major}.{minor}.{}", patch + 1);
        assert!(
            lean_toolchain::supported_for(&gap).is_none(),
            "{gap} unexpectedly supported"
        );
        match ToolchainId::parse(&format!("v{gap}")).unwrap().window_verdict() {
            WindowVerdict::OutOfWindow { nearest, .. } => assert_eq!(nearest, head),
            other @ (WindowVerdict::Supported | WindowVerdict::Unknown) => {
                panic!("expected OutOfWindow, got {other:?}")
            }
        }
    }

    #[test]
    fn window_verdict_treats_nightly_as_unknown() {
        let id = ToolchainId::parse("nightly-2026-05-20").unwrap();
        assert_eq!(id.window_verdict(), WindowVerdict::Unknown);
    }

    #[test]
    fn window_string_derives_from_supported_toolchains_not_a_literal() {
        let (floor, head) = window_bounds();
        let WindowVerdict::OutOfWindow { window, .. } = ToolchainId::parse("v0.0.0").unwrap().window_verdict() else {
            panic!("expected OutOfWindow");
        };
        // If the bounds were hardcoded, this would drift when lean-rs bumps.
        assert_eq!(window, format!("{floor} ..= {head}"));
        assert!(window.contains(floor) && window.contains(head));
    }

    #[test]
    fn version_key_orders_rc_before_release() {
        assert!(version_key("4.31.0-rc1") < version_key("4.31.0"));
        assert!(version_key("4.30.0") < version_key("4.31.0-rc1"));
        assert_eq!(version_key("nightly-2026-05-20"), None);
        assert_eq!(version_key("4.31"), None);
    }

    #[test]
    fn sort_key_orders_rc_before_release() {
        let rc = ToolchainId::parse("v4.31.0-rc1").unwrap();
        let rel = ToolchainId::parse("v4.31.0").unwrap();
        let rc2 = ToolchainId::parse("v4.31.0-rc2").unwrap();
        let prev = ToolchainId::parse("v4.30.0").unwrap();
        let ngt = ToolchainId::parse("nightly-2026-05-20").unwrap();
        assert!(rc.sort_key() < rel.sort_key(), "rc before its release");
        assert!(rc.sort_key() < rc2.sort_key(), "rc1 before rc2");
        assert!(prev.sort_key() < rc.sort_key(), "older release before the next rc");
        assert!(rel.sort_key() < ngt.sort_key(), "numbered release before a nightly");

        // The lexical order this replaces would sort to [prev, rel, rc, rc2].
        let mut ids = vec![rel.clone(), prev.clone(), rc2.clone(), rc.clone()];
        ids.sort_by_key(ToolchainId::sort_key);
        assert_eq!(ids, vec![prev, rc, rc2, rel]);
    }

    #[test]
    fn sidecar_round_trips_record_then_load() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::parse("v4.30.0").unwrap();
        let (generation, _) = WorkerSidecar::install_stub(tmp.path(), &id, "abc123", tmp.path()).unwrap();
        let loaded = WorkerSidecar::load(&generation).expect("sidecar should load");
        assert!(loaded.header_matches("abc123"));
        assert!(!loaded.header_matches("different"));
        assert_eq!(loaded.header_status(Some("abc123")), "fresh");
        assert_eq!(loaded.header_status(Some("different")), "stale");
        assert_eq!(loaded.header_status(None), "unknown");
        assert_eq!(loaded.smoke_status(), "runs");
        assert_eq!(loaded.smoke(), Some(SmokeOutcome::Passed));
        assert!(loaded.built_by_this_host());
        assert_eq!(
            loaded.into_deployment().prepared.shim_manifest_path,
            generation.join("shims/test").to_string_lossy(),
            "load resolves the stored paths in the generation"
        );
    }

    #[test]
    fn records_an_older_release_wrote_do_not_load() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::parse(&format!("v{}", window_bounds().1)).unwrap();
        let (generation, record) = WorkerSidecar::install_stub(tmp.path(), &id, "d", tmp.path()).unwrap();
        let current = serde_json::to_value(&record).unwrap();
        let without = |key: &str| {
            let mut value = current.clone();
            value.as_object_mut().unwrap().remove(key);
            value
        };
        let mut absolute = current.clone();
        *absolute.pointer_mut("/deployment/prepared/shim_manifest_path").unwrap() =
            generation.join("shims/test").to_string_lossy().into();
        let mut failed = current.clone();
        *failed.pointer_mut("/smoke").unwrap() =
            serde_json::json!({ "result": "failed", "detail": "signal: 11 (SIGSEGV)" });
        let older = [
            without("deployment"),
            without("built_by_host_version"),
            without("worker_protocol_version"),
            absolute,
            failed,
        ];
        for value in older {
            fs::write(
                generation.join(lean_host_mcp_worker::RECORD_FILE_NAME),
                serde_json::to_vec(&value).unwrap(),
            )
            .unwrap();
            assert!(WorkerSidecar::load(&generation).is_none(), "{value}");
            let readiness = WorkerBinary::resolve_ready_with(&id, tmp.path(), tmp.path().to_owned(), Some("d"));
            let Readiness::Unusable { detail, .. } = readiness else {
                panic!("expected Unusable, got {readiness:?}");
            };
            assert!(detail.ends_with(OLDER_INSTALL), "got: {detail}");
        }
    }

    #[test]
    fn selected_generation_requires_the_installed_worker_before_admission() {
        let root = tempfile::tempdir().unwrap();
        let pin = ToolchainId::parse("v4.37.0").unwrap();
        let slot = root.path().join(pin.as_str());
        let generation = slot.join("generation-example");
        fs::create_dir_all(&generation).unwrap();
        fs::write(slot.join("current-generation"), "generation-example").unwrap();
        let worker = generation.join(WORKER_FILE_NAME);
        fs::write(&worker, b"qualified worker").unwrap();
        let ready = || WorkerBinary::resolve_ready_with(&pin, root.path(), root.path().to_owned(), Some("header"));
        assert!(matches!(ready(), Readiness::Unusable { .. }));
        let digest = crate::cli::install_worker::sha256_prefix(&worker, 64).unwrap();
        let deployment = WorkerSidecar::test_deployment(&digest, root.path());
        let mut record = WorkerSidecar::new(&pin, "header".into(), deployment);
        record.complete(&digest, SmokeOutcome::Passed).unwrap();
        record.write(&generation).unwrap();
        assert!(matches!(ready(), Readiness::Ready { .. }));
        fs::write(&worker, b"different worker").unwrap();
        assert!(matches!(ready(), Readiness::Unusable { .. }));
        fs::write(&worker, b"qualified worker").unwrap();
        assert!(matches!(ready(), Readiness::Ready { .. }));
        let elsewhere =
            WorkerBinary::resolve_ready_with(&pin, root.path(), PathBuf::from("/other/lean"), Some("header"));
        assert!(
            matches!(elsewhere, Readiness::Unusable { .. }),
            "another Lean prefix than the record's: {elsewhere:?}"
        );
    }

    #[test]
    fn a_record_without_a_smoke_verdict_is_unusable() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::parse(&format!("v{}", window_bounds().1)).unwrap();
        let (generation, mut record) = WorkerSidecar::install_stub(tmp.path(), &id, "digest", tmp.path()).unwrap();
        record.smoke = None;
        record.write(&generation).unwrap();
        let readiness = WorkerBinary::resolve_ready_with(&id, tmp.path(), tmp.path().to_owned(), Some("digest"));
        let Readiness::Unusable { detail, .. } = readiness else {
            panic!("expected Unusable, got {readiness:?}");
        };
        assert!(detail.contains("smoke test"), "got: {detail}");
    }

    #[test]
    fn a_qualified_generation_is_ready() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::parse(&format!("v{}", window_bounds().1)).unwrap();
        WorkerSidecar::install_stub(tmp.path(), &id, "digest", tmp.path()).unwrap();
        let readiness = WorkerBinary::resolve_ready_with(&id, tmp.path(), tmp.path().to_owned(), Some("digest"));
        assert!(
            matches!(readiness, Readiness::Ready { .. }),
            "expected Ready, got {readiness:?}"
        );
    }

    #[test]
    fn protocol_status_compares_the_recorded_protocol() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::parse("v4.30.0").unwrap();
        let (generation, mut record) = WorkerSidecar::install_stub(tmp.path(), &id, "abc", tmp.path()).unwrap();
        let loaded = WorkerSidecar::load(&generation).unwrap();
        assert_eq!(
            loaded.protocol_version(),
            lean_rs_worker_protocol::protocol::PROTOCOL_VERSION
        );
        assert_eq!(loaded.protocol_status(), "compatible");
        record.worker_protocol_version = 999;
        assert_eq!(record.protocol_status(), "incompatible");
    }

    #[test]
    fn package_version_skew_is_ready_when_protocol_is_compatible() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::parse(&format!("v{}", window_bounds().1)).unwrap();
        let (generation, mut record) = WorkerSidecar::install_stub(tmp.path(), &id, "digest", tmp.path()).unwrap();
        record.built_by_host_version = "0.0.1-old".into();
        record.write(&generation).unwrap();
        let readiness = WorkerBinary::resolve_ready_with(&id, tmp.path(), tmp.path().to_owned(), Some("digest"));
        assert!(
            matches!(readiness, Readiness::Ready { .. }),
            "expected compatible package skew to be silent, got {readiness:?}"
        );
    }

    #[test]
    fn protocol_mismatch_is_a_hard_incompatibility() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::parse(&format!("v{}", window_bounds().1)).unwrap();
        let (generation, mut record) = WorkerSidecar::install_stub(tmp.path(), &id, "digest", tmp.path()).unwrap();
        record.worker_protocol_version = 999;
        record.write(&generation).unwrap();
        let readiness = WorkerBinary::resolve_ready_with(&id, tmp.path(), tmp.path().to_owned(), Some("digest"));
        assert!(matches!(
            readiness,
            Readiness::Incompatible {
                worker_protocol: 999,
                ..
            }
        ));
    }

    #[test]
    fn forged_mismatching_digest_is_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::parse(&format!("v{}", window_bounds().1)).unwrap();
        WorkerSidecar::install_stub(tmp.path(), &id, "built-digest", tmp.path()).unwrap();
        assert!(matches!(
            WorkerBinary::resolve_ready_with(&id, tmp.path(), tmp.path().to_owned(), Some("drifted-digest")),
            Readiness::Stale { .. }
        ));
    }

    #[test]
    fn a_missing_record_is_unusable_and_says_to_redo_the_install() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::parse(&format!("v{}", window_bounds().1)).unwrap();
        let (generation, _) = WorkerSidecar::install_stub(tmp.path(), &id, "d", tmp.path()).unwrap();
        fs::remove_file(generation.join(lean_host_mcp_worker::RECORD_FILE_NAME)).unwrap();
        let readiness = WorkerBinary::resolve_ready_with(&id, tmp.path(), tmp.path().to_owned(), Some("d"));
        let Readiness::Unusable { detail, .. } = readiness else {
            panic!("expected Unusable, got {readiness:?}");
        };
        assert_eq!(
            detail,
            format!("its worker.json is missing or unreadable; {OLDER_INSTALL}")
        );
    }

    #[test]
    fn unknown_nightly_pin_installed_and_fresh_is_unknown_pin() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::parse("nightly-2026-05-20").unwrap();
        WorkerSidecar::install_stub(tmp.path(), &id, "d", tmp.path()).unwrap();
        assert!(matches!(
            WorkerBinary::resolve_ready_with(&id, tmp.path(), tmp.path().to_owned(), Some("d")),
            Readiness::UnknownPin { .. }
        ));
    }

    #[test]
    fn missing_worker_is_not_installed() {
        let tmp = tempfile::tempdir().unwrap();
        let id = ToolchainId::parse(&format!("v{}", window_bounds().1)).unwrap();
        let sysroot = tmp.path().to_path_buf();
        assert!(matches!(
            WorkerBinary::resolve_ready_with(&id, tmp.path(), sysroot, None),
            Readiness::NotInstalled { .. }
        ));
    }

    #[test]
    fn out_of_window_pin_is_unsupported_before_install_check() {
        let tmp = tempfile::tempdir().unwrap();
        // No worker installed, yet the window check fires first.
        let id = ToolchainId::parse("v0.0.0").unwrap();
        let sysroot = tmp.path().to_path_buf();
        assert!(matches!(
            WorkerBinary::resolve_ready_with(&id, tmp.path(), sysroot, None),
            Readiness::Unsupported { .. }
        ));
    }
}
