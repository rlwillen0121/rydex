use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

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
    developer_dir: Option<PathBuf>,
    launcher: Option<PathBuf>,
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
    pub fn new(
        workspace: &Path,
        references: Vec<PathBuf>,
        protected_roots: Vec<PathBuf>,
    ) -> Result<Self> {
        let launcher = platform_launcher()?;
        let scratch = tempfile::Builder::new()
            .prefix("rydex-check-")
            .tempdir()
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

        let host_home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .context("HOME is required to locate the Rust toolchain safely")?;
        let cargo_bin = existing_directory(&host_home.join(".cargo/bin"));
        let rustup_home = existing_directory(&host_home.join(".rustup"));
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
            developer_dir,
            launcher,
        };
        sandbox.prepare_directories()?;
        Ok(sandbox)
    }

    pub fn host_home(&self) -> &Path {
        &self.host_home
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
        Ok(())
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
                &self.scratch.join("cargo-home"),
                &self.scratch.join("target"),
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
        profile.push_str(&format!(
            "(allow file-write* (subpath {}))\n(deny file-link)\n",
            seatbelt_string(&self.scratch)?
        ));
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
