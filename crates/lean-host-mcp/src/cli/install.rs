//! `lean-host-mcp install`: make one Lake root ready to serve.
//!
//! For `--lake-root <root>` it reads the toolchain from `<root>/lean-toolchain`
//! and, under the install directory (`--dir`, default
//! `<root>/.local/lean-host-mcp`):
//!
//! - copies this executable to `bin/lean-host-mcp`;
//! - creates the private server store `store/` (mode 0700) and holds it, as a
//!   server does, so install refuses to run while a server serves the root;
//! - installs the worker for the toolchain in `workers/`, by the
//!   `install-worker` code path;
//! - builds the semantic search runtime for the toolchain into the store's
//!   `semantic-runtimes/`, which a serving server only opens.
//!
//! Without `--dir`, `LEAN_HOST_MCP_WORKERS_DIR` and `LEAN_HOST_MCP_STORE_DIR`
//! and an earlier install's paths still apply, as they do for the server. The
//! command then records the absolute paths, and elan's home (`ELAN_HOME`, else
//! `$HOME/.elan`), in the `[install]` table of
//! `<root>/.local/lean-host-mcp/config.toml`, the ignored local config file. It
//! never writes a tracked file.

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use clap::Args;

use super::install_worker::{self, Freshness};
use crate::config_file::{self, Env};
use crate::store;
use crate::toolchain::{self, ToolchainId, WindowVerdict, shell_word};

/// File name of the installed server executable.
const SERVER_FILE_NAME: &str = "lean-host-mcp";

/// Comment at the top of the local config file. Install rewrites the file, so
/// it keeps other keys but not comments.
const LOCAL_FILE_HEADER: &str = "\
# Local lean-host-mcp settings for this Lake root; Git ignores this file.
# Keys here win over lean-host-mcp.toml at the root. `lean-host-mcp install`
# rewrites [install] and keeps other keys, but not comments.

";

/// Flags for `install`.
#[derive(Debug, Args)]
pub struct InstallArgs {
    /// Lake root to install for; its `lean-toolchain` picks the worker.
    #[arg(long, value_name = "DIR")]
    pub lake_root: PathBuf,

    /// Install directory for `bin/`, `workers/` and `store/`; defaults to
    /// `<root>/.local/lean-host-mcp`.
    #[arg(long, value_name = "DIR")]
    pub dir: Option<PathBuf>,

    /// Rebuild the worker even when it is current.
    #[arg(long)]
    pub force: bool,

    /// Workspace root to build the worker from. Defaults to the workspace
    /// this binary was compiled in, else the published crate.
    #[arg(long, value_name = "DIR")]
    pub source_dir: Option<PathBuf>,
}

/// Where one install puts things. All paths are absolute.
#[derive(Debug)]
struct Plan {
    root: PathBuf,
    toolchain: ToolchainId,
    bin: PathBuf,
    workers_dir: PathBuf,
    store_dir: PathBuf,
    /// Elan's home, recorded so the server finds the toolchain without `HOME`.
    elan_home: Option<PathBuf>,
}

impl Plan {
    /// Resolve the plan for `args`, with the env lookup and elan's home
    /// passed in.
    fn resolve(args: &InstallArgs, env: Env<'_>, elan_home: Option<PathBuf>) -> anyhow::Result<Self> {
        let root = args
            .lake_root
            .canonicalize()
            .with_context(|| format!("--lake-root {}", args.lake_root.display()))?;
        let toolchain = ToolchainId::from_lake_root(&root)?;
        let dir = match args.dir.as_deref() {
            Some(dir) => std::path::absolute(dir)?,
            None => config_file::local_dir(&root),
        };
        // `--dir` is a CLI flag and beats the env vars and the config files.
        let flag = |name: &str| args.dir.as_ref().map(|_| dir.join(name));
        let workers_dir =
            toolchain::workers_dir_with(&root, flag("workers").as_deref(), env).map_err(anyhow::Error::msg)?;
        let store_dir = store::store_dir_with(&root, flag("store").as_deref(), env).map_err(anyhow::Error::msg)?;
        Ok(Self {
            bin: dir.join("bin"),
            workers_dir: std::path::absolute(workers_dir)?,
            store_dir: std::path::absolute(store_dir)?,
            elan_home: elan_home.map(std::path::absolute).transpose()?,
            root,
            toolchain,
        })
    }

    fn binary(&self) -> PathBuf {
        self.bin.join(SERVER_FILE_NAME)
    }
}

/// Entry point invoked from `main.rs`.
///
/// # Errors
///
/// Returns an error when the Lake root has no readable `lean-toolchain` or
/// pins a toolchain outside the supported window, when the worker install
/// fails, or when a file cannot be written.
pub fn run(args: &InstallArgs) -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("cannot find this executable")?;
    // Nothing recorded the elan home in this process, so this is `ELAN_HOME`,
    // else `$HOME/.elan`: the elan of the shell that runs install.
    let plan = Plan::resolve(args, &config_file::process_env, toolchain::elan_home())?;
    // Refuse a pin this release cannot serve before install changes anything,
    // so the root keeps the server and worker an older release installed.
    if let WindowVerdict::OutOfWindow { window, nearest } = plan.toolchain.window_verdict() {
        anyhow::bail!(
            "{} pins leanprover/lean4:{}, outside this release's supported window {window} (nearest supported: \
             {nearest}); install changed nothing. Pin a supported toolchain, or install a lean-host-mcp release \
             that supports it.",
            plan.root.display(),
            plan.toolchain
        );
    }
    // Read the build tables before install changes anything, so a broken one
    // stops it first. Their `timeout_secs` limits the runtime build.
    let timeout = crate::project::runtime_timeout(&plan.root)?;
    // Install writes what a server reads, so it holds the store as a server
    // does: it refuses while one serves, and waits for the processes a dead
    // one started.
    let held = store::hold(&plan.store_dir, &plan.root)?;
    let config = install(&plan, args, &exe, |workers, id| {
        let source = install_worker::resolve_worker_source(args.source_dir.as_deref())?;
        install_worker::install_one(workers, id, &source).map(drop)
    })?;
    let semantic = build_semantic_runtime(&plan, held.dir(), timeout)?;
    let binary = plan.binary();
    println!(
        "installed lean-host-mcp for {} (leanprover/lean4:{})",
        plan.root.display(),
        plan.toolchain
    );
    println!("  server   {}", binary.display());
    println!("  workers  {}", plan.workers_dir.display());
    println!("  store    {}", plan.store_dir.display());
    println!("  semantic {}", semantic.display());
    println!("  config   {}", config.display());
    println!(
        "serve with: {} --lake-root {}",
        shell_word(&binary.to_string_lossy()),
        shell_word(&plan.root.to_string_lossy())
    );
    Ok(())
}

/// Build the semantic search runtime for the toolchain of `plan`'s root, keyed
/// as the server opens it, into the cache of the held store `store`, waiting
/// at most `timeout` for the cache's lock and then for Lake. Returns the
/// runtime's package directory.
fn build_semantic_runtime(plan: &Plan, store: &Path, timeout: Duration) -> anyhow::Result<PathBuf> {
    let meta = crate::lake_meta::LakeProjectMeta::from_explicit(&plan.root)?;
    let (_, sysroot, _) = crate::project::resolve_worker(&meta)?;
    let runtime = crate::project::build_semantic_runtime(
        &store.join(store::SEMANTIC_CACHE_DIR_NAME),
        &meta.toolchain,
        &sysroot,
        timeout,
    )?;
    Ok(runtime.package_root().to_owned())
}

/// Carry out `plan`. `build_worker` installs the worker for a toolchain in a
/// worker directory; tests replace it. Returns the local config file it
/// wrote.
fn install(
    plan: &Plan,
    args: &InstallArgs,
    exe: &Path,
    build_worker: impl FnOnce(&Path, &ToolchainId) -> anyhow::Result<()>,
) -> anyhow::Result<PathBuf> {
    // Read the local file first, so a broken one stops install before it
    // builds anything.
    let local = read_local_config(&plan.root)?;
    config_file::ensure_local_dir(&plan.root)?;
    fs::create_dir_all(&plan.bin).with_context(|| format!("creating {}", plan.bin.display()))?;
    store::create_store_dir(&plan.store_dir, &plan.root)
        .with_context(|| format!("creating store {}", plan.store_dir.display()))?;

    // The copy is the file the server will run as.
    let binary = plan.binary();
    copy_executable(exe, &binary)?;

    fs::create_dir_all(&plan.workers_dir).with_context(|| format!("creating {}", plan.workers_dir.display()))?;
    match install_worker::worker_freshness_in(&plan.workers_dir, &plan.toolchain) {
        Freshness::Current if !args.force => {
            println!("worker for {}: current (use --force to rebuild)", plan.toolchain);
        }
        Freshness::Current | Freshness::Absent | Freshness::Stale(_) => {
            build_worker(&plan.workers_dir, &plan.toolchain)?;
        }
    }

    let mut paths = vec![
        ("binary", binary),
        ("workers_dir", plan.workers_dir.clone()),
        ("store_dir", plan.store_dir.clone()),
    ];
    if let Some(home) = &plan.elan_home {
        paths.push(("elan_home", home.clone()));
    }
    write_local_config(&plan.root, local, &paths)
}

/// Copy the executable `source` to `dest` with mode 0755, replacing `dest`
/// by rename so a running copy keeps its file. Copying a file onto itself
/// does nothing.
fn copy_executable(source: &Path, dest: &Path) -> anyhow::Result<()> {
    if let (Ok(from), Ok(to)) = (fs::metadata(source), fs::metadata(dest))
        && (from.dev(), from.ino()) == (to.dev(), to.ino())
    {
        return Ok(());
    }
    let dir = dest.parent().context("destination has no directory")?;
    let mut temp = tempfile::Builder::new().prefix(".install-").tempfile_in(dir)?;
    let mut from = fs::File::open(source).with_context(|| format!("opening {}", source.display()))?;
    io::copy(&mut from, temp.as_file_mut())?;
    temp.as_file().set_permissions(fs::Permissions::from_mode(0o755))?;
    temp.as_file().sync_all()?;
    temp.persist(dest)?;
    Ok(())
}

/// The local config file of `root` as a table: empty when the file is
/// missing, an error when it does not parse, so install never replaces it.
fn read_local_config(root: &Path) -> anyhow::Result<toml::Table> {
    let path = config_file::local_file(root);
    match fs::read_to_string(&path) {
        Ok(text) => text.parse::<toml::Table>().with_context(|| {
            format!(
                "{} is not valid TOML; fix or remove it, then rerun install",
                path.display()
            )
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(toml::Table::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Write `table`, the local config file of `root`, with its `[install]` table
/// set to `paths`.
fn write_local_config(root: &Path, mut table: toml::Table, paths: &[(&str, PathBuf)]) -> anyhow::Result<PathBuf> {
    let path = config_file::local_file(root);
    let mut install = toml::Table::new();
    for (key, value) in paths {
        let value = value
            .to_str()
            .with_context(|| format!("{} is not UTF-8; TOML cannot hold it", value.display()))?;
        install.insert((*key).to_owned(), toml::Value::String(value.to_owned()));
    }
    table.insert("install".to_owned(), toml::Value::Table(install));
    let dir = path.parent().context("config file has no directory")?;
    let mut temp = tempfile::Builder::new().prefix(".config-").tempfile_in(dir)?;
    io::Write::write_all(temp.as_file_mut(), format!("{LOCAL_FILE_HEADER}{table}").as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(&path)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_file::ConfigFile;

    struct Fixture {
        _tmp: tempfile::TempDir,
        base: PathBuf,
        root: PathBuf,
        exe: PathBuf,
    }

    fn fixture() -> anyhow::Result<Fixture> {
        let tmp = tempfile::tempdir()?;
        let base = tmp.path().canonicalize()?;
        let root = base.join("project");
        fs::create_dir(&root)?;
        fs::write(root.join("lean-toolchain"), "leanprover/lean4:v4.36.0\n")?;
        fs::write(root.join("lean-host-mcp.toml"), "[broker]\nmax_workers = 2\n")?;
        let exe = base.join("built-lean-host-mcp");
        fs::write(&exe, b"server")?;
        Ok(Fixture {
            _tmp: tmp,
            base,
            root,
            exe,
        })
    }

    fn args(fixture: &Fixture, dir: Option<PathBuf>) -> InstallArgs {
        InstallArgs {
            lake_root: fixture.root.clone(),
            dir,
            force: false,
            source_dir: None,
        }
    }

    /// The elan home the tests install with.
    const ELAN_HOME: &str = "/opt/elan";

    /// Install with a fake worker build that records its inputs.
    fn run_install(args: &InstallArgs, exe: &Path) -> anyhow::Result<(Plan, Vec<(PathBuf, String)>)> {
        let plan = Plan::resolve(args, &|_| None, Some(PathBuf::from(ELAN_HOME)))?;
        let mut builds = Vec::new();
        install(&plan, args, exe, |workers, id| {
            builds.push((workers.to_path_buf(), id.to_string()));
            crate::toolchain::WorkerSidecar::install_stub(workers, id, "header", workers).map(drop)
        })?;
        Ok((plan, builds))
    }

    fn mode(path: &Path) -> anyhow::Result<u32> {
        Ok(fs::metadata(path)?.permissions().mode() & 0o777)
    }

    #[test]
    fn install_records_its_paths_in_the_local_file_only() -> anyhow::Result<()> {
        let fixture = fixture()?;
        let root = &fixture.root;
        let tracked = fs::read(root.join("lean-host-mcp.toml"))?;
        config_file::ensure_local_dir(root)?;
        fs::write(config_file::local_file(root), "[runtime]\nworker_restart_limit = 5\n")?;

        let (_, builds) = run_install(&args(&fixture, None), &fixture.exe)?;

        let local = config_file::local_dir(root);
        assert_eq!(builds, [(local.join("workers"), "v4.36.0".to_owned())]);
        let text = fs::read_to_string(config_file::local_file(root))?;
        assert!(text.starts_with(LOCAL_FILE_HEADER), "{text}");
        let config = ConfigFile::load(Some(root)).map_err(anyhow::Error::msg)?;
        let install = &config.install;
        assert_eq!(
            install.binary.as_deref(),
            Some(local.join("bin/lean-host-mcp").as_path())
        );
        assert_eq!(install.workers_dir(root), Some(local.join("workers")));
        assert_eq!(install.store_dir(root), Some(local.join("store")));
        assert_eq!(
            install.elan_home(root),
            Some(PathBuf::from(ELAN_HOME)),
            "the server finds the toolchain without HOME"
        );
        assert_eq!(
            config.runtime.worker_restart_limit,
            Some(5),
            "install keeps other local keys"
        );
        assert_eq!(config.broker.max_workers, Some(2), "the tracked file still applies");

        assert_eq!(fs::read(local.join("bin/lean-host-mcp"))?, b"server");
        assert_eq!(mode(&local.join("bin/lean-host-mcp"))?, 0o755);
        let bin: Vec<_> = fs::read_dir(local.join("bin"))?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<_>>()?;
        assert_eq!(bin, ["lean-host-mcp"], "install copies only the server");
        assert_eq!(mode(&local.join("store"))?, 0o700);
        assert_eq!(fs::read_to_string(local.join(".gitignore"))?, "*\n");
        assert_eq!(
            fs::read(root.join("lean-host-mcp.toml"))?,
            tracked,
            "tracked file unchanged"
        );
        let mut top: Vec<_> = fs::read_dir(root)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<_>>()?;
        top.sort();
        assert_eq!(top, [".local", "lean-host-mcp.toml", "lean-toolchain"]);
        Ok(())
    }

    #[test]
    fn install_dir_holds_everything_but_the_local_config() -> anyhow::Result<()> {
        let fixture = fixture()?;
        let dir = fixture.base.join("tools");
        let (plan, builds) = run_install(&args(&fixture, Some(dir.clone())), &fixture.exe)?;
        assert_eq!(plan.binary(), dir.join("bin/lean-host-mcp"));
        assert_eq!(builds.len(), 1);
        assert_eq!(builds.first().map(|build| build.0.clone()), Some(dir.join("workers")));
        let install = ConfigFile::load(Some(&fixture.root))
            .map_err(anyhow::Error::msg)?
            .install;
        assert_eq!(install.workers_dir(&fixture.root), Some(dir.join("workers")));
        assert_eq!(install.store_dir(&fixture.root), Some(dir.join("store")));
        assert!(config_file::local_file(&fixture.root).is_file());

        // Without `--dir`, a reinstall uses the recorded worker and store paths,
        // as the server does.
        let again = Plan::resolve(&args(&fixture, None), &|_| None, None)?;
        assert_eq!(again.workers_dir, dir.join("workers"));
        assert_eq!(again.store_dir, dir.join("store"));
        assert_eq!(again.bin, config_file::local_dir(&fixture.root).join("bin"));
        Ok(())
    }

    #[test]
    fn install_refuses_to_rewrite_a_broken_local_file() -> anyhow::Result<()> {
        let fixture = fixture()?;
        config_file::ensure_local_dir(&fixture.root)?;
        fs::write(config_file::local_file(&fixture.root), "[runtime\n")?;
        let Err(error) = run_install(&args(&fixture, None), &fixture.exe) else {
            anyhow::bail!("install rewrote a broken local file");
        };
        let path = config_file::local_file(&fixture.root);
        assert!(error.to_string().contains(&path.display().to_string()), "{error}");
        assert_eq!(
            fs::read_to_string(config_file::local_file(&fixture.root))?,
            "[runtime\n"
        );
        let local = config_file::local_dir(&fixture.root);
        assert!(!local.join("bin").exists(), "install stopped before it built anything");
        Ok(())
    }

    /// A root that pins a toolchain outside the window keeps what an older
    /// release installed for it: install refuses before it copies the server.
    #[test]
    fn install_refuses_a_pin_outside_the_window_before_changing_the_root() -> anyhow::Result<()> {
        let fixture = fixture()?;
        fs::write(fixture.root.join("lean-toolchain"), "leanprover/lean4:v4.23.0\n")?;
        let args = args(&fixture, None);
        let plan = Plan::resolve(&args, &config_file::process_env, toolchain::elan_home())?;
        fs::create_dir_all(&plan.bin)?;
        fs::write(plan.binary(), b"older server")?;

        let refusal = run(&args).err().map(|error| error.to_string()).unwrap_or_default();

        assert!(
            refusal.starts_with(&format!(
                "{} pins leanprover/lean4:v4.23.0, outside this release's supported window",
                plan.root.display()
            )),
            "{refusal}"
        );
        assert_eq!(fs::read(plan.binary())?, b"older server", "install replaced the server");
        assert!(!plan.store_dir.exists(), "install created the store");
        assert!(
            !config_file::local_file(&plan.root).exists(),
            "install wrote the local file"
        );
        Ok(())
    }

    /// Install takes the store as a server does, so while a server holds it,
    /// install names that server and writes neither the server copy nor the
    /// local file.
    #[test]
    fn install_refuses_while_a_server_serves_the_root() -> anyhow::Result<()> {
        let fixture = fixture()?;
        let args = args(&fixture, None);
        let plan = Plan::resolve(&args, &config_file::process_env, toolchain::elan_home())?;
        let _server = store::StoreLock::acquire(&plan.store_dir, &plan.root)?;

        let refusal = run(&args).err().map(|error| error.to_string());

        let expected = format!(
            "another lean-host-mcp (pid {}, lake root {}) holds the store {}; stop it first",
            std::process::id(),
            plan.root.display(),
            plan.store_dir.display()
        );
        assert_eq!(refusal, Some(expected));
        assert!(!plan.binary().exists(), "install copied the server");
        assert!(
            !config_file::local_file(&plan.root).exists(),
            "install wrote the local file"
        );
        Ok(())
    }
}
