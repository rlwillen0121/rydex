// Checks are confined with the macOS sandbox; other platforms build the
// shared setup but never launch through it.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail, ensure};

pub(super) struct CheckSandbox {
    _scratch: tempfile::TempDir,
    pub(super) scratch: PathBuf,
    pub(super) workspace: PathBuf,
    pub(super) references: Vec<PathBuf>,
    pub(super) protected_roots: Vec<PathBuf>,
    pub(super) host_home: PathBuf,
    pub(super) cargo_bin: Option<PathBuf>,
    pub(super) rustup_home: Option<PathBuf>,
    cargo_cache: HostCargoCache,
    target: CheckTarget,
    developer_dir: Option<PathBuf>,
    launcher: Option<PathBuf>,
}

/// Where a confined check builds. A persistent per-workspace directory keeps
/// later checks incremental; the scratch fallback starts cold every time.
/// The private Cargo home lives beside the build output because Cargo
/// fingerprints dependency source paths, which run through `CARGO_HOME`.
struct CheckTarget {
    /// Owner-only root holding both directories; `None` for the scratch fallback.
    persistent: Option<PathBuf>,
    target_dir: PathBuf,
    cargo_home: PathBuf,
    cold: bool,
}

pub(super) struct PreparedCommand {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub current_dir: PathBuf,
    pub env: Vec<(OsString, OsString)>,
    pub output_safe_to_model: bool,
}

impl CheckSandbox {
    /// Called when a check executes, not when a session opens. Missing platform
    /// support therefore fails the check without blocking read/edit sessions.
    /// `target_cache_root` overrides where persistent build directories live
    /// (tests use it to stay out of the user's cache).
    pub fn new(
        workspace: &Path,
        references: Vec<PathBuf>,
        protected_roots: Vec<PathBuf>,
        target_cache_root: Option<&Path>,
    ) -> Result<Self> {
        let host_home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .context("HOME is required to locate the Rust toolchain safely")?;
        let host_cargo_home = host_cargo_home(std::env::var_os("CARGO_HOME"), &host_home);
        let target_cache_root = target_cache_root
            .map(Path::to_path_buf)
            .unwrap_or_else(|| default_target_cache_root(&host_home));
        Self::with_host_toolchain(
            workspace,
            references,
            protected_roots,
            host_home,
            &host_cargo_home,
            &target_cache_root,
        )
    }

    fn with_host_toolchain(
        workspace: &Path,
        references: Vec<PathBuf>,
        protected_roots: Vec<PathBuf>,
        host_home: PathBuf,
        host_cargo_home: &Path,
        target_cache_root: &Path,
    ) -> Result<Self> {
        let launcher = platform_launcher()?;
        let scratch = tempfile::Builder::new()
            .prefix("rydex-check-")
            .tempdir_in(scratch_parent())
            .context("create private check scratch directory")?;
        let scratch_path = scratch
            .path()
            .canonicalize()
            .context("resolve private check scratch directory")?;
        fs::set_permissions(&scratch_path, fs::Permissions::from_mode(0o700))
            .context("set private check scratch permissions")?;
        let permissions = fs::metadata(&scratch_path)?.permissions();
        ensure!(
            permissions.mode() & 0o077 == 0,
            "private check scratch directory is not owner-only"
        );
        ensure!(
            !is_system_path(workspace),
            "workspace overlaps an OS toolchain directory"
        );
        ensure!(
            !protected_roots
                .iter()
                .any(|private| workspace.starts_with(private)),
            "private Rydex state contains the workspace; confined checks cannot safely read it"
        );
        ensure!(
            !protected_roots
                .iter()
                .any(|private| paths_overlap(private, &scratch_path)),
            "private Rydex state overlaps check scratch"
        );

        let cargo_bin = existing_directory(&host_cargo_home.join("bin"))
            .or_else(|| existing_directory(&host_home.join(".cargo/bin")));
        let rustup_home = existing_directory(&host_home.join(".rustup"));
        let cargo_cache = HostCargoCache::discover(host_cargo_home);
        // A cache that cannot be used safely only costs speed, never confinement.
        let target = persistent_target(
            target_cache_root,
            workspace,
            protected_roots
                .iter()
                .chain(&references)
                .chain(std::iter::once(&scratch_path)),
        )
        .unwrap_or_else(|_| CheckTarget {
            persistent: None,
            target_dir: scratch_path.join("target"),
            cargo_home: scratch_path.join("cargo-home"),
            cold: true,
        });
        let developer_dir = developer_directory();
        let sandbox = Self {
            _scratch: scratch,
            scratch: scratch_path,
            workspace: workspace.to_path_buf(),
            references,
            protected_roots,
            host_home,
            cargo_bin,
            rustup_home,
            cargo_cache,
            target,
            developer_dir,
            launcher,
        };
        sandbox.prepare_directories()?;
        Ok(sandbox)
    }

    pub fn host_home(&self) -> &Path {
        &self.host_home
    }

    /// True when this check must build everything from scratch, so the caller
    /// can allow a first build more time than an incremental one.
    pub fn target_is_cold(&self) -> bool {
        self.target.cold
    }

    pub fn host_path(&self) -> OsString {
        let mut paths = Vec::new();
        if let Some(cargo_bin) = &self.cargo_bin {
            paths.push(cargo_bin.clone());
        }
        if let Some(developer_dir) = &self.developer_dir {
            paths.push(developer_dir.join("usr/bin"));
        }
        paths.extend(
            ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
                .into_iter()
                .map(PathBuf::from),
        );
        std::env::join_paths(paths).unwrap_or_else(|_| "/usr/bin:/bin".into())
    }

    pub fn prepare(&self, program: &OsStr, args: &[String]) -> Result<PreparedCommand> {
        ensure_program_is_mounted(
            program,
            &self.workspace,
            self.cargo_bin.as_deref(),
            self.rustup_home.as_deref(),
        )?;
        #[cfg(target_os = "macos")]
        {
            self.prepare_macos(program, args)
        }
        #[cfg(target_os = "linux")]
        {
            let _ = (program, args);
            bail!(
                "native Linux process confinement is unavailable; checks are disabled until the kernel boundary can be validated on Linux"
            )
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (program, args);
            bail!("OS confinement for process checks is unsupported on this platform")
        }
    }

    fn prepare_directories(&self) -> Result<()> {
        for relative in ["home", "tmp", "target", "cargo-home"] {
            fs::create_dir_all(self.scratch.join(relative))
                .with_context(|| format!("create private check directory {relative}"))?;
        }
        fs::create_dir_all(&self.target.cargo_home).context("create private Cargo home")?;
        // Checks of one workspace share its Cargo home; relink under a lock.
        let lock = fs::File::create(self.target.cargo_home.join(".rydex-link-lock"))
            .context("open private Cargo home lock")?;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive)
            .context("lock private Cargo home")?;
        self.cargo_cache
            .link_into(&self.target.cargo_home)
            .context("expose the host Cargo cache to the check")
    }

    fn env(
        &self,
        sandbox_home: &Path,
        sandbox_tmp: &Path,
        cargo_home: &Path,
        target: &Path,
        path: OsString,
    ) -> Vec<(OsString, OsString)> {
        let mut env = vec![
            ("PATH".into(), path),
            ("HOME".into(), sandbox_home.as_os_str().to_owned()),
            ("TMPDIR".into(), sandbox_tmp.as_os_str().to_owned()),
            ("CARGO_HOME".into(), cargo_home.as_os_str().to_owned()),
            ("CARGO_TARGET_DIR".into(), target.as_os_str().to_owned()),
            ("CARGO_NET_OFFLINE".into(), "true".into()),
            ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
            ("RUSTUP_NO_UPDATE_CHECK".into(), "1".into()),
        ];
        if let Some(rustup_home) = &self.rustup_home {
            env.push(("RUSTUP_HOME".into(), rustup_home.as_os_str().to_owned()));
        }
        if let Some(developer_dir) = &self.developer_dir {
            env.push(("DEVELOPER_DIR".into(), developer_dir.as_os_str().to_owned()));
            let sdk = developer_dir.join("SDKs/MacOSX.sdk");
            if sdk.exists() {
                env.push((
                    "SDKROOT".into(),
                    sdk.canonicalize().unwrap_or(sdk).as_os_str().to_owned(),
                ));
            }
        }
        env
    }

    #[cfg(target_os = "macos")]
    fn prepare_macos(&self, program: &OsStr, args: &[String]) -> Result<PreparedCommand> {
        let profile = self.macos_profile()?;
        let mut wrapped_args = vec![
            OsString::from("-p"),
            OsString::from(profile),
            OsString::from("--"),
            program.to_owned(),
        ];
        wrapped_args.extend(args.iter().map(OsString::from));
        Ok(PreparedCommand {
            program: self
                .launcher
                .as_ref()
                .context("macOS check sandbox launcher is unavailable")?
                .as_os_str()
                .to_owned(),
            args: wrapped_args,
            current_dir: self.workspace.clone(),
            env: self.env(
                &self.scratch.join("home"),
                &self.scratch.join("tmp"),
                &self.target.cargo_home,
                &self.target.target_dir,
                self.host_path(),
            ),
            output_safe_to_model: false,
        })
    }

    #[cfg(target_os = "macos")]
    fn macos_profile(&self) -> Result<String> {
        let mut profile = String::from(
            "(version 1)\n(import \"/System/Library/Sandbox/Profiles/dyld-support.sb\")\n(deny default)\n(allow process-fork)\n(allow process-exec)\n(allow process-exec-interpreter)\n(allow signal (target self))\n(allow sysctl-read)\n(deny network*)\n",
        );
        // Loopback only, for tests that start local mock servers. Outbound
        // traffic may reach only this host, and DNS stays unavailable because
        // the resolver's Mach services and Unix sockets remain denied.
        profile.push_str(
            "(allow network-bind network-inbound (local ip \"localhost:*\"))\n(allow network-outbound (remote ip \"localhost:*\"))\n",
        );
        let mut readable = vec![
            self.workspace.clone(),
            self.scratch.clone(),
            PathBuf::from("/System/Library"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/usr/lib"),
            PathBuf::from("/usr/include"),
            PathBuf::from("/usr/share"),
            PathBuf::from("/bin"),
            PathBuf::from("/sbin"),
            PathBuf::from("/Library/Developer/CommandLineTools"),
            PathBuf::from("/Applications/Xcode.app/Contents/Developer"),
        ];
        if let Some(path) = &self.developer_dir {
            readable.push(path.clone());
        }
        readable.extend(self.references.iter().cloned());
        if let Some(path) = &self.cargo_bin {
            readable.push(path.clone());
        }
        if let Some(path) = &self.rustup_home {
            readable.push(path.clone());
        }
        // Read-only: no write or exec rule covers these roots, so the check can
        // resolve already-downloaded dependencies but never alter the host cache.
        readable.extend(self.cargo_cache.roots());
        readable.extend(self.target.persistent.clone());
        let readable: Vec<_> = readable.into_iter().filter(|path| path.exists()).collect();
        for path in &readable {
            profile.push_str(&format!(
                "(allow file-read* (subpath {}))\n",
                seatbelt_string(path)?
            ));
        }
        let openssl_config = Path::new("/private/etc/ssl/openssl.cnf");
        if openssl_config.is_file() {
            profile.push_str(&format!(
                "(allow file-read* (literal {}))\n",
                seatbelt_string(openssl_config)?
            ));
            for path in [
                Path::new("/private"),
                Path::new("/private/etc"),
                Path::new("/private/etc/ssl"),
            ] {
                profile.push_str(&format!(
                    "(allow file-read-metadata (literal {}))\n",
                    seatbelt_string(path)?
                ));
            }
        }
        let mut executable = vec![
            self.workspace.clone(),
            self.scratch.clone(),
            PathBuf::from("/System/Library/Frameworks"),
            PathBuf::from("/System/Library/PrivateFrameworks"),
            PathBuf::from("/System/Library/SubFrameworks"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/usr/lib"),
            PathBuf::from("/bin"),
            PathBuf::from("/sbin"),
            PathBuf::from("/Library/Developer/CommandLineTools"),
            PathBuf::from("/Applications/Xcode.app/Contents/Developer"),
        ];
        if let Some(path) = &self.developer_dir {
            executable.push(path.clone());
        }
        executable.extend(self.references.iter().cloned());
        executable.extend(self.target.persistent.clone());
        if let Some(path) = &self.cargo_bin {
            executable.push(path.clone());
        }
        if let Some(path) = &self.rustup_home {
            executable.push(path.clone());
        }
        for path in executable.into_iter().filter(|path| path.exists()) {
            profile.push_str(&format!(
                "(allow file-map-executable process-exec (subpath {}))\n",
                seatbelt_string(&path)?
            ));
        }
        for root in std::iter::once(&self.workspace).chain(self.references.iter()) {
            let root = case_insensitive_regex(&regex_escape(root)?);
            for pattern in sensitive_regex_patterns() {
                profile.push_str(&format!(
                    "(deny file-read-data file-map-executable (regex #\"^{root}{}$\"))\n",
                    case_insensitive_regex(pattern)
                ));
            }
        }
        for private in &self.protected_roots {
            profile.push_str(&format!(
                "(deny file-read* file-write* file-map-executable (regex #\"^{}(/.*)?$\"))\n",
                case_insensitive_regex(&regex_escape(private)?)
            ));
            profile.push_str(&format!(
                "(deny file-read* file-write* file-map-executable (subpath {}))\n",
                seatbelt_string(private)?
            ));
        }
        // Hard links stay confined to private directories: Seatbelt checks the
        // link source too, so a workspace secret cannot be linked into scratch
        // and read there.
        let mut writable = vec![&self.scratch];
        writable.extend(&self.target.persistent);
        profile.push_str("(deny file-link)\n");
        for path in writable {
            let path = seatbelt_string(path)?;
            profile.push_str(&format!(
                "(allow file-write* (subpath {path}))\n(allow file-link (subpath {path}))\n"
            ));
        }
        // Descriptor-relative tools open every ancestor of a temporary
        // directory starting at "/". Scratch lives in the shared /private/tmp,
        // so these listings expose nothing a local user cannot already see.
        for ancestor in self.scratch.ancestors().skip(1) {
            profile.push_str(&format!(
                "(allow file-read-data (literal {}))\n",
                seatbelt_string(ancestor)?
            ));
        }
        // Git aborts when its system config is unreadable rather than absent,
        // and /bin/sh and the /usr/bin tool shims consult the system selections.
        profile.push_str(
            "(allow file-read-metadata (literal \"/etc\"))\n(allow file-read* (literal \"/private/etc/gitconfig\"))\n(allow file-read* (literal \"/private/var/select/sh\") (literal \"/private/var/select/developer_dir\"))\n",
        );
        profile.push_str(
            "(allow file-read-data file-test-existence file-write-data (subpath \"/dev/fd\"))\n(allow file-read* file-test-existence file-write-data (literal \"/dev/null\"))\n(allow file-read* file-test-existence (literal \"/dev/random\"))\n(allow file-read* file-test-existence (literal \"/dev/urandom\"))\n",
        );

        // Parent metadata permits traversal to readable roots without granting
        // reads of sibling files such as home-directory secrets.
        let mut metadata_paths = std::collections::HashSet::new();
        for root in readable.iter().chain(std::iter::once(&self.scratch)) {
            let mut ancestor = root.parent();
            while let Some(path) = ancestor {
                metadata_paths.insert(path.to_path_buf());
                ancestor = path.parent();
            }
        }
        for path in metadata_paths {
            profile.push_str(&format!(
                "(allow file-read-metadata (literal {}))\n",
                seatbelt_string(&path)?
            ));
        }
        Ok(profile)
    }
}

pub(super) fn is_sensitive_path(path: &Path) -> bool {
    let components: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(name) => Some(name.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    let Some(name) = components.last().map(String::as_str) else {
        return false;
    };
    if components.iter().any(|part| {
        matches!(
            part.as_str(),
            ".git" | ".ssh" | ".gnupg" | ".aws" | ".docker"
        )
    }) {
        return true;
    }
    name == ".env"
        || name.starts_with(".env.")
        || matches!(name, ".netrc" | ".npmrc" | ".pypirc" | ".vault-token")
        || name.contains("secret")
        || name.contains("credential")
        || matches!(name, "id_rsa" | "id_dsa" | "id_ecdsa" | "id_ed25519")
        || Path::new(name).extension().is_some_and(|extension| {
            matches!(
                extension.to_string_lossy().as_ref(),
                "pem" | "key" | "p12" | "pfx" | "p8" | "jks"
            )
        })
        || components.windows(2).any(|pair| {
            (pair[0] == ".kube" && pair[1] == "config")
                || (pair[0] == "gh" && pair[1].starts_with("hosts.yml"))
                || (pair[0] == "gcloud" && pair[1] == "application_default_credentials.json")
        })
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

#[cfg(target_os = "macos")]
fn sensitive_regex_patterns() -> &'static [&'static str] {
    &[
        r"(/.*/)?\.git(/.*)?",
        r"(/.*/)?(\.ssh|\.gnupg|\.aws|\.docker)(/.*)?",
        r"(/.*/)?\.env(\..*)?",
        r"(/.*/)?(\.netrc|\.npmrc|\.pypirc|\.vault-token)",
        r"(/.*/)?[^/]*(secret|credential)[^/]*",
        r"(/.*/)?credentials?(\.[^/]*)?",
        r"(/.*/)?(id_rsa|id_dsa|id_ecdsa|id_ed25519)",
        r"(/.*/)?[^/]+\.(pem|key|p12|pfx|p8|jks)",
        r"(/.*/)?\.config/gh/hosts\.ya?ml",
        r"(/.*/)?\.config/gcloud/application_default_credentials\.json",
        r"(/.*/)?\.kube/config",
    ]
}

#[cfg(target_os = "macos")]
fn regex_escape(path: &Path) -> Result<String> {
    let path = path.to_str().context("sandbox paths must be valid UTF-8")?;
    ensure!(
        !path.chars().any(char::is_control),
        "sandbox paths cannot contain control characters"
    );
    let mut escaped = String::with_capacity(path.len());
    for ch in path.chars() {
        if matches!(
            ch,
            '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$' | '\\'
        ) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    Ok(escaped.replace('"', "\\\""))
}

#[cfg(target_os = "macos")]
fn case_insensitive_regex(pattern: &str) -> String {
    let mut result = String::with_capacity(pattern.len());
    for ch in pattern.chars() {
        if ch.is_ascii_lowercase() {
            result.push('[');
            result.push(ch);
            result.push(ch.to_ascii_uppercase());
            result.push(']');
        } else if ch.is_ascii_uppercase() {
            result.push('[');
            result.push(ch.to_ascii_lowercase());
            result.push(ch);
            result.push(']');
        } else {
            result.push(ch);
        }
    }
    result
}

fn existing_directory(path: &Path) -> Option<PathBuf> {
    path.is_dir()
        .then(|| path.canonicalize().unwrap_or_else(|_| path.to_path_buf()))
}

/// Cargo's own rule: `$CARGO_HOME` when set, otherwise `~/.cargo`.
fn host_cargo_home(configured: Option<OsString>, host_home: &Path) -> PathBuf {
    configured
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| host_home.join(".cargo"))
}

/// Scratch sits in the shared temporary directory on macOS so the ancestors a
/// confined process must open are world-listable rather than the per-user
/// `$TMPDIR`, which reveals the names of other applications' temporary files.
fn scratch_parent() -> PathBuf {
    if cfg!(target_os = "macos") {
        PathBuf::from("/private/tmp")
    } else {
        std::env::temp_dir()
    }
}

fn default_target_cache_root(host_home: &Path) -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                host_home.join("Library/Caches")
            } else {
                host_home.join(".cache")
            }
        })
        .join("rydex/check-targets")
}

/// Matches the project id scheme in `projects.rs`: SHA-256 of the canonical path.
fn workspace_id(canonical_workspace: &Path) -> String {
    use sha2::{Digest, Sha256};
    use std::os::unix::ffi::OsStrExt;
    format!(
        "{:x}",
        Sha256::digest(canonical_workspace.as_os_str().as_bytes())
    )
}

const TARGET_LAST_USED: &str = ".rydex-last-used";
const TARGET_RETENTION: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// Opens the owner-only build directory reserved for one workspace. Cargo's
/// own build-directory lock serializes concurrent checks of that workspace.
fn persistent_target<'a>(
    root: &Path,
    workspace: &Path,
    mut blocked: impl Iterator<Item = &'a PathBuf>,
) -> Result<CheckTarget> {
    ensure!(root.is_absolute(), "check target cache must be absolute");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)
        .context("create check target cache")?;
    let root = root.canonicalize().context("resolve check target cache")?;
    let uid = rustix::process::geteuid().as_raw();
    let metadata = fs::symlink_metadata(&root)?;
    ensure!(
        metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o022 == 0,
        "check target cache is not a private directory"
    );
    ensure!(
        !is_system_path(&root)
            && !paths_overlap(&root, workspace)
            && !blocked.any(|path| paths_overlap(path, &root)),
        "check target cache overlaps a protected or mounted path"
    );
    let id = workspace_id(workspace);
    let path = root.join(&id);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_dir() && metadata.uid() == uid => {
            if metadata.mode() & 0o077 != 0 {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(metadata) if metadata.uid() == uid => {
            // A stray file or link where the directory belongs.
            fs::remove_file(&path).context("replace corrupt check target cache")?;
            fs::DirBuilder::new().mode(0o700).create(&path)?;
        }
        Ok(_) => bail!("check target cache belongs to another user"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new().mode(0o700).create(&path)?;
        }
        Err(error) => return Err(error).context("inspect check target cache"),
    }
    let target_dir = path.join("target");
    let cold = fs::read_dir(&target_dir).map_or(true, |mut entries| entries.next().is_none());
    fs::write(path.join(TARGET_LAST_USED), b"").context("mark check target cache in use")?;
    evict_stale_targets(&root, &id, uid);
    Ok(CheckTarget {
        cargo_home: path.join("cargo-home"),
        target_dir,
        persistent: Some(path),
        cold,
    })
}

/// Build directories are large and worktrees come and go, so drop caches no
/// check has used for two weeks.
fn evict_stale_targets(root: &Path, keep: &str, uid: u32) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let cutoff = SystemTime::now()
        .checked_sub(TARGET_RETENTION)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let owned_dir = fs::symlink_metadata(&path)
            .is_ok_and(|metadata| metadata.is_dir() && metadata.uid() == uid);
        let last_used = fs::metadata(path.join(TARGET_LAST_USED))
            .or_else(|_| fs::metadata(&path))
            .and_then(|metadata| metadata.modified());
        if entry.file_name() != keep && owned_dir && last_used.is_ok_and(|time| time < cutoff) {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// The parts of the host Cargo home a confined check may read: the registry
/// index, downloaded archives, extracted sources, and git dependency stores.
/// Credentials, config files, and installed binaries are never exposed.
struct HostCargoCache {
    registry_index: Option<PathBuf>,
    registry_cache: Option<PathBuf>,
    registry_src: Option<PathBuf>,
    git_db: Option<PathBuf>,
    git_checkouts: Option<PathBuf>,
}

impl HostCargoCache {
    fn discover(cargo_home: &Path) -> Self {
        let find = |relative: &str| existing_directory(&cargo_home.join(relative));
        Self {
            registry_index: find("registry/index"),
            registry_cache: find("registry/cache"),
            registry_src: find("registry/src"),
            git_db: find("git/db"),
            git_checkouts: find("git/checkouts"),
        }
    }

    fn roots(&self) -> impl Iterator<Item = PathBuf> + '_ {
        [
            &self.registry_index,
            &self.registry_cache,
            &self.registry_src,
            &self.git_db,
            &self.git_checkouts,
        ]
        .into_iter()
        .flatten()
        .cloned()
    }

    /// Cargo keeps its locks and usage database at the top of CARGO_HOME and
    /// unpacks archives into `registry/src`, so both stay in the private home.
    /// The index, archives, and git stores are linked whole. Extracted sources
    /// are linked one package at a time, so Cargo can still unpack an archive
    /// whose extracted tree was cleaned from the host into private scratch.
    ///
    /// The private home persists per workspace, so linking is idempotent:
    /// current links stay, missing ones are added, and links to host trees
    /// that no longer exist are dropped. Privately unpacked packages are kept.
    fn link_into(&self, cargo_home: &Path) -> Result<()> {
        for (target, relative) in [
            (&self.registry_index, "registry/index"),
            (&self.registry_cache, "registry/cache"),
            (&self.git_db, "git/db"),
            (&self.git_checkouts, "git/checkouts"),
        ] {
            let link = cargo_home.join(relative);
            match target {
                Some(target) => symlink_into(target, &link)?,
                None => remove_link(&link)?,
            }
        }
        let private_src = cargo_home.join("registry/src");
        if let Ok(registries) = fs::read_dir(&private_src) {
            for package in registries
                .filter_map(Result::ok)
                .filter_map(|registry| fs::read_dir(registry.path()).ok())
                .flatten()
                .filter_map(Result::ok)
            {
                let path = package.path();
                if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_symlink())
                    && fs::metadata(&path).is_err()
                {
                    remove_link(&path)?;
                }
            }
        }
        let Some(src) = &self.registry_src else {
            return Ok(());
        };
        for registry in fs::read_dir(src).context("list host registry sources")? {
            let registry = registry?;
            if !registry.file_type()?.is_dir() {
                continue;
            }
            let private = private_src.join(registry.file_name());
            fs::create_dir_all(&private).context("create private registry sources")?;
            for package in fs::read_dir(registry.path()).context("list host registry sources")? {
                let package = package?;
                let link = private.join(package.file_name());
                if fs::symlink_metadata(&link).is_ok_and(|metadata| metadata.is_dir()) {
                    continue;
                }
                symlink_into(&package.path(), &link)?;
            }
        }
        Ok(())
    }
}

/// Point `link` at `target`, replacing a stale link or stray file.
fn symlink_into(target: &Path, link: &Path) -> Result<()> {
    if fs::read_link(link).is_ok_and(|current| current == target) {
        return Ok(());
    }
    remove_link(link)?;
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create private directory {}", parent.display()))?;
    }
    std::os::unix::fs::symlink(target, link)
        .with_context(|| format!("link {} into the private Cargo home", target.display()))
}

fn remove_link(link: &Path) -> Result<()> {
    match fs::symlink_metadata(link) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(link),
        Ok(_) => fs::remove_file(link),
        Err(_) => return Ok(()),
    }
    .with_context(|| format!("replace {} in the private Cargo home", link.display()))
}

#[cfg(target_os = "macos")]
fn developer_directory() -> Option<PathBuf> {
    let selected = fs::read_link("/var/select/developer_dir").ok().map(|path| {
        if path.is_absolute() {
            path
        } else {
            PathBuf::from("/var/select").join(path)
        }
    });
    selected
        .into_iter()
        .chain([
            PathBuf::from("/Library/Developer/CommandLineTools"),
            PathBuf::from("/Applications/Xcode.app/Contents/Developer"),
        ])
        .find(|path| path.is_dir())
        .map(|path| path.canonicalize().unwrap_or(path))
}

#[cfg(not(target_os = "macos"))]
fn developer_directory() -> Option<PathBuf> {
    None
}

fn is_system_path(path: &Path) -> bool {
    [
        "/System",
        "/usr/bin",
        "/usr/sbin",
        "/usr/lib",
        "/usr/lib64",
        "/usr/include",
        "/usr/share",
        "/usr/libexec",
        "/Library/Developer/CommandLineTools",
        "/Applications/Xcode.app/Contents/Developer",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
    ]
    .iter()
    .any(|root| path.starts_with(root))
}

fn ensure_program_is_mounted(
    program: &OsStr,
    workspace: &Path,
    cargo_bin: Option<&Path>,
    rustup_home: Option<&Path>,
) -> Result<()> {
    let path = Path::new(program);
    if !path.is_absolute()
        || path.starts_with(workspace)
        || is_system_path(path)
        || cargo_bin.is_some_and(|root| path.starts_with(root))
        || rustup_home.is_some_and(|root| path.starts_with(root))
    {
        return Ok(());
    }
    bail!("configured check executable is outside the sandboxed workspace and toolchain")
}

fn platform_launcher() -> Result<Option<PathBuf>> {
    #[cfg(target_os = "macos")]
    {
        let launcher = PathBuf::from("/usr/bin/sandbox-exec");
        ensure!(
            fs::metadata(&launcher).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            }),
            "OS check sandbox is unavailable: /usr/bin/sandbox-exec is missing"
        );
        Ok(Some(launcher))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(None)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        bail!("OS confinement for process checks is unsupported on this platform")
    }
}

#[cfg(target_os = "macos")]
fn seatbelt_string(path: &Path) -> Result<String> {
    let path = path.to_str().context("sandbox paths must be valid UTF-8")?;
    ensure!(
        !path.chars().any(char::is_control),
        "sandbox paths cannot contain control characters"
    );
    Ok(format!(
        "\"{}\"",
        path.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

/// Seatbelt cannot be applied from inside a sandbox, so tests that launch
/// confined checks skip themselves when the suite itself runs as a check.
#[cfg(all(test, target_os = "macos"))]
pub(super) fn nested_sandbox_unavailable() -> bool {
    let nested = !std::process::Command::new("/usr/bin/sandbox-exec")
        .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if nested {
        eprintln!("skipping: already running inside a confined check");
    }
    nested
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::process::{Command, Output};
    use std::time::SystemTime;

    use super::*;

    fn run(command: PreparedCommand) -> Output {
        Command::new(&command.program)
            .args(&command.args)
            .current_dir(&command.current_dir)
            .env_clear()
            .envs(command.env)
            .output()
            .unwrap()
    }

    fn snapshot(root: &Path, entries: &mut Vec<(PathBuf, Option<SystemTime>, u64)>) {
        let metadata = fs::symlink_metadata(root).unwrap();
        entries.push((root.to_path_buf(), metadata.modified().ok(), metadata.len()));
        if metadata.is_dir() {
            let mut children: Vec<_> = fs::read_dir(root)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            children.sort();
            for child in children {
                snapshot(&child, entries);
            }
        }
    }

    fn git(repo: &Path, args: &[&str]) {
        let status = Command::new("/usr/bin/git")
            .args([
                "-c",
                "user.name=rydex",
                "-c",
                "user.email=rydex@example.invalid",
            ])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(repo)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn host_cargo_home_prefers_absolute_cargo_home() {
        let home = Path::new("/Users/someone");
        assert_eq!(
            host_cargo_home(Some("/opt/cargo".into()), home),
            Path::new("/opt/cargo")
        );
        assert_eq!(
            host_cargo_home(Some("relative".into()), home),
            home.join(".cargo")
        );
        assert_eq!(host_cargo_home(None, home), home.join(".cargo"));
    }

    #[test]
    fn persistent_target_is_private_repairs_corruption_and_evicts_stale_caches() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("cache");
        let workspace = temp.path().canonicalize().unwrap().join("workspace");
        let id = workspace_id(&workspace);
        let none = std::iter::empty();

        let first = persistent_target(&root, &workspace, none.clone()).unwrap();
        let path = root.join(&id);
        assert!(first.cold);
        assert_eq!(first.persistent.as_deref(), Some(path.as_path()));
        assert_eq!(first.target_dir, path.join("target"));
        assert_eq!(first.cargo_home, path.join("cargo-home"));
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o700);
        fs::create_dir_all(&first.target_dir).unwrap();
        fs::write(first.target_dir.join("CACHEDIR.TAG"), "").unwrap();
        assert!(
            !persistent_target(&root, &workspace, none.clone())
                .unwrap()
                .cold
        );

        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        persistent_target(&root, &workspace, none.clone()).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o700);

        // A link planted where the cache belongs is replaced, never followed.
        let elsewhere = temp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::remove_dir_all(&path).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        let repaired = persistent_target(&root, &workspace, none.clone()).unwrap();
        assert!(repaired.cold);
        assert!(fs::symlink_metadata(&path).unwrap().is_dir());
        assert!(fs::read_dir(&elsewhere).unwrap().next().is_none());

        let stale = root.join("stale");
        fs::create_dir(&stale).unwrap();
        fs::File::create(stale.join(TARGET_LAST_USED))
            .unwrap()
            .set_modified(SystemTime::now() - TARGET_RETENTION - Duration::from_secs(60))
            .unwrap();
        let recent = root.join("recent");
        fs::create_dir(&recent).unwrap();
        fs::write(recent.join(TARGET_LAST_USED), "").unwrap();
        persistent_target(&root, &workspace, none.clone()).unwrap();
        assert!(!stale.exists());
        assert!(recent.exists());

        // The cache may not overlap the workspace or protected state.
        assert!(persistent_target(&workspace.join("cache"), &workspace, none).is_err());
        let protected = [root.clone()];
        assert!(persistent_target(&root, &workspace, protected.iter()).is_err());
    }

    #[test]
    fn confined_cargo_uses_host_cache_read_only_without_secrets_or_network() {
        if nested_sandbox_unavailable() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let host_home = PathBuf::from(std::env::var_os("HOME").unwrap());

        // A fake host CARGO_HOME holding a token next to the cache.
        let cargo_home = root.join("host-cargo-home");
        let credentials = cargo_home.join("credentials.toml");
        let config = cargo_home.join("config.toml");
        let index_canary = cargo_home.join("registry/index/fake-index/config.json");
        let extracted = cargo_home.join("registry/src/fake-index/pkg-0.1.0");
        fs::create_dir_all(index_canary.parent().unwrap()).unwrap();
        fs::create_dir_all(cargo_home.join("registry/cache/fake-index")).unwrap();
        fs::create_dir_all(&extracted).unwrap();
        fs::write(
            &credentials,
            "[registry]\ntoken = \"DUMMY_CARGO_TOKEN_CANARY\"\n",
        )
        .unwrap();
        fs::write(&config, "# DUMMY_CARGO_CONFIG_CANARY\n").unwrap();
        fs::write(&index_canary, "{}").unwrap();
        fs::write(extracted.join(".cargo-ok"), "{\"v\":1}").unwrap();

        // A git dependency fetched once outside the sandbox into the host cache.
        let dependency = root.join("gitdep");
        fs::create_dir_all(dependency.join("src")).unwrap();
        fs::write(
            dependency.join("Cargo.toml"),
            "[package]\nname='gitdep'\nversion='0.1.0'\nedition='2024'\n",
        )
        .unwrap();
        fs::write(
            dependency.join("src/lib.rs"),
            "pub fn value() -> u32 { 7 }\n",
        )
        .unwrap();
        git(&dependency, &["init", "--quiet"]);
        git(&dependency, &["add", "."]);
        git(&dependency, &["commit", "--quiet", "-m", "init"]);

        let target_cache = root.join("target-cache");
        let other_workspace_cache = target_cache.join("other-workspace");
        fs::create_dir_all(&other_workspace_cache).unwrap();
        let project = root.join("project");
        fs::create_dir_all(project.join("src")).unwrap();
        fs::write(
            project.join("Cargo.toml"),
            format!(
                "[package]\nname='cache_fixture'\nversion='0.1.0'\nedition='2024'\n\n[dependencies]\ngitdep = {{ git = \"file://{}\" }}\n",
                dependency.display()
            ),
        )
        .unwrap();
        let host_git_db = cargo_home.join("git/db");
        fs::write(
            project.join("src/lib.rs"),
            format!(
                r#"
#[cfg(test)]
mod tests {{
    use std::io::{{ErrorKind, Read, Write}};
    use std::net::{{SocketAddr, TcpListener, TcpStream, ToSocketAddrs}};
    use std::path::Path;
    use std::time::Duration;

    #[test]
    fn host_cache_is_read_only_and_secrets_stay_hidden() {{
        assert_eq!(gitdep::value(), 7);
        assert_eq!(std::fs::read_to_string({index_canary:?}).unwrap(), "{{}}");
        assert!(std::fs::read({credentials:?}).is_err());
        assert!(std::fs::read({config:?}).is_err());
        let link = std::env::temp_dir().join("credentials-link");
        std::os::unix::fs::symlink({credentials:?}, &link).unwrap();
        assert!(std::fs::read(&link).is_err());

        let private = std::env::var("CARGO_HOME").unwrap();
        let private = Path::new(&private);
        for target in [
            Path::new({extracted:?}).join("escape"),
            private.join("registry/src/fake-index/pkg-0.1.0/escape"),
            private.join("registry/cache/fake-index/escape"),
            private.join("registry/index/fake-index/escape"),
            private.join("git/db/escape"),
            Path::new({host_git_db:?}).join("escape"),
            Path::new({credentials:?}).to_path_buf(),
        ] {{
            assert!(std::fs::write(&target, b"escape").is_err(), "{{}}", target.display());
        }}
        assert!(std::fs::remove_file(Path::new({extracted:?}).join(".cargo-ok")).is_err());
        assert!(std::fs::write(Path::new({other_workspace_cache:?}).join("escape"), b"x").is_err());

        // Hard links work inside scratch but cannot pull host files into it.
        let scratch_file = std::env::temp_dir().join("linked-source");
        std::fs::write(&scratch_file, b"scratch").unwrap();
        std::fs::hard_link(&scratch_file, std::env::temp_dir().join("linked-copy")).unwrap();
        assert!(std::fs::hard_link({credentials:?}, std::env::temp_dir().join("token")).is_err());

        // Loopback servers work; nothing else on the network is reachable.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        client.write_all(b"ping").unwrap();
        let mut reply = [0; 4];
        server.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"ping");
        if let Ok(listener) = TcpListener::bind(("::1", 0)) {{
            TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        }}
        let external = SocketAddr::from(([1, 1, 1, 1], 443));
        let error = TcpStream::connect_timeout(&external, Duration::from_secs(2)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied, "{{error}}");
        assert!(("example.com", 443).to_socket_addrs().is_err());
    }}
}}
"#,
                index_canary = index_canary.to_string_lossy(),
                credentials = credentials.to_string_lossy(),
                config = config.to_string_lossy(),
                extracted = extracted.to_string_lossy(),
                host_git_db = host_git_db.to_string_lossy(),
                other_workspace_cache = other_workspace_cache.to_string_lossy(),
            ),
        )
        .unwrap();

        let Some(cargo_bin) = existing_directory(&host_home.join(".cargo/bin")) else {
            return;
        };
        let cargo = cargo_bin.join("cargo");
        let fetch = Command::new(&cargo)
            .arg("fetch")
            .current_dir(&project)
            .env("CARGO_HOME", &cargo_home)
            .output()
            .unwrap();
        assert!(
            fetch.status.success(),
            "{}",
            String::from_utf8_lossy(&fetch.stderr)
        );
        let sandbox = CheckSandbox::with_host_toolchain(
            &project,
            Vec::new(),
            Vec::new(),
            host_home.clone(),
            &cargo_home,
            &target_cache,
        )
        .unwrap();
        assert!(sandbox.target_is_cold());
        let mut before = Vec::new();
        snapshot(&cargo_home, &mut before);

        let args = ["test".into(), "--locked".into(), "--offline".into()];
        let command = sandbox.prepare(cargo.as_os_str(), &args).unwrap();
        let output = run(command);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(stdout.contains("host_cache_is_read_only_and_secrets_stay_hidden ... ok"));
        assert!(!stdout.contains("DUMMY_CARGO_") && !stderr.contains("DUMMY_CARGO_"));

        let mut after = Vec::new();
        snapshot(&cargo_home, &mut after);
        assert_eq!(before, after, "the host Cargo home changed");
        assert!(
            fs::read_dir(&other_workspace_cache)
                .unwrap()
                .next()
                .is_none()
        );

        // A second check of the same workspace reuses the build.
        drop(sandbox);
        let sandbox = CheckSandbox::with_host_toolchain(
            &project,
            Vec::new(),
            Vec::new(),
            host_home,
            &cargo_home,
            &target_cache,
        )
        .unwrap();
        assert!(!sandbox.target_is_cold());
        let output = run(sandbox.prepare(cargo.as_os_str(), &args).unwrap());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(!stderr.contains("Compiling"), "{stderr}");
    }

    #[test]
    fn confined_cargo_resolves_this_crate_from_the_host_cache_offline() {
        if nested_sandbox_unavailable() {
            return;
        }
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .canonicalize()
            .unwrap();
        let cache = tempfile::tempdir().unwrap();
        let sandbox =
            CheckSandbox::new(&workspace, Vec::new(), Vec::new(), Some(cache.path())).unwrap();
        let Some(cargo_bin) = &sandbox.cargo_bin else {
            return;
        };
        let command = sandbox
            .prepare(
                cargo_bin.join("cargo").as_os_str(),
                &[
                    "metadata".into(),
                    "--format-version=1".into(),
                    "--locked".into(),
                    "--offline".into(),
                ],
            )
            .unwrap();
        let output = run(command);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("\"name\":\"anyhow\""));
    }
}
