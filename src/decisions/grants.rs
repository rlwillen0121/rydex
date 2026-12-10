//! Durable exact-action approvals scoped to one session or checkout.
//!
//! Grant files contain only a version and an identity hash. The tool request,
//! route, role, workspace, arguments, and optional check/preimage fingerprints
//! are never written to disk.

use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use rustix::fs::{self as rfs, FlockOperation, Mode, OFlags};
use rustix::process::geteuid;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Persistent approval scope. `Project` is bound to the canonical checkout;
/// `Session` additionally requires the caller's stable session identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope<'a> {
    Session(&'a str),
    Project,
}

/// Non-action identity that must remain unchanged for a stored grant to match.
#[derive(Clone, Copy)]
pub struct Context<'a> {
    pub workspace: &'a Path,
    pub role: Option<&'a str>,
    pub connection_id: Option<&'a str>,
    pub endpoint: &'a str,
    pub model: &'a str,
    pub protocol: crate::model::Protocol,
    pub effort: &'a str,
}

/// Exact operation supplied to `add`/`contains`.
#[derive(Clone, Copy)]
pub struct Action<'a> {
    pub tool: &'a str,
    pub arguments: &'a Value,
    pub check_argv: &'a [String],
    /// Current content fingerprint for `edit_file`, required for edit grants,
    /// and for a `write_file` that replaces an existing file.
    pub preimage_sha256: Option<&'a str>,
}

#[derive(Clone, Debug)]
pub struct GrantStore {
    root: PathBuf,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct StoredGrant {
    version: u8,
    key_hash: String,
}

struct Identity {
    scope_hash: String,
    key_hash: String,
}

impl GrantStore {
    pub fn open(data_dir: &Path) -> Result<Self> {
        let root = data_dir.join("approval-grants");
        crate::state::private_dir(&root)?;
        let root = root.canonicalize()?;
        crate::state::private_dir(&root.join("locks"))?;
        Ok(Self { root })
    }

    /// Record a persistent allow for this exact action and identity.
    /// One-time approvals and denials are handled by the caller.
    pub fn add(&self, scope: Scope<'_>, context: &Context<'_>, action: &Action<'_>) -> Result<()> {
        let identity = identity(scope, context, action)?;
        let _lock = self.lock(&identity.scope_hash)?;
        let directory = self.scope_directory(scope, &identity.scope_hash);
        crate::state::private_dir(&directory)?;
        let path = directory.join(format!("{}.json", identity.key_hash));
        let record = StoredGrant {
            version: 1,
            key_hash: identity.key_hash,
        };
        match crate::state::write(&path, &record, true) {
            Ok(()) => Ok(()),
            Err(write_error) => match self.read_record(&path)? {
                Some(existing) if existing == record => Ok(()),
                Some(_) => bail!("approval grant record does not match its key"),
                None => Err(write_error),
            },
        }
    }

    /// Check whether this exact action has a stored allow. Errors are fail-closed.
    pub fn contains(
        &self,
        scope: Scope<'_>,
        context: &Context<'_>,
        action: &Action<'_>,
    ) -> Result<bool> {
        let identity = identity(scope, context, action)?;
        let _lock = self.lock(&identity.scope_hash)?;
        let directory = self.scope_directory(scope, &identity.scope_hash);
        if !self.directory_exists(&directory)? {
            return Ok(false);
        }
        let path = directory.join(format!("{}.json", identity.key_hash));
        Ok(self
            .read_record(&path)?
            .is_some_and(|record| record.key_hash == identity.key_hash))
    }

    /// Remove all stored grants in exactly this session/project scope.
    /// Lock files remain so a concurrent writer cannot race directory removal.
    pub fn clear(&self, scope: Scope<'_>, context: &Context<'_>) -> Result<usize> {
        let workspace = canonical_workspace(context.workspace)?;
        let scope_hash = scope_hash(scope, &workspace)?;
        let _lock = self.lock(&scope_hash)?;
        let directory = self.scope_directory(scope, &scope_hash);
        if !self.directory_exists(&directory)? {
            return Ok(0);
        }
        let mut grant_count = 0;
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .context("approval grant filename is not valid UTF-8")?;
            let Some(key_hash) = name.strip_suffix(".json") else {
                bail!("unexpected file in approval grant scope");
            };
            ensure!(valid_sha256(key_hash), "invalid approval grant filename");
            let record = self
                .read_record(&path)?
                .context("approval grant disappeared during clear")?;
            ensure!(record.key_hash == key_hash, "approval grant key mismatch");
            grant_count += 1;
        }
        // Move the entire validated scope out of the live namespace with one
        // atomic rename. Lookups and writers hold the same scope lock, so no
        // caller can observe a partially cleared scope.
        let quarantine = tempfile::Builder::new()
            .prefix(".revoked-")
            .tempdir_in(&self.root)?;
        let revoked = quarantine.path().join("grants");
        fs::rename(&directory, &revoked)?;
        fs::remove_dir_all(revoked)?;
        Ok(grant_count)
    }

    fn scope_directory(&self, scope: Scope<'_>, scope_hash: &str) -> PathBuf {
        let kind = match scope {
            Scope::Session(_) => "session",
            Scope::Project => "project",
        };
        self.root.join(format!("{kind}-{scope_hash}"))
    }

    fn lock(&self, scope_hash: &str) -> Result<File> {
        let locks = self.root.join("locks");
        crate::state::private_dir(&locks)?;
        let path = locks.join(format!("{scope_hash}.lock"));
        let file = File::from(rfs::open(
            &path,
            OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )?);
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        verify_private_file(&path)?;
        rfs::flock(&file, FlockOperation::LockExclusive).context("lock approval grants")?;
        Ok(file)
    }

    fn directory_exists(&self, path: &Path) -> Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                verify_private_directory_metadata(&metadata, path)?;
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn read_record(&self, path: &Path) -> Result<Option<StoredGrant>> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => verify_private_file_metadata(&metadata, path)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let record: StoredGrant = crate::state::read(path)?;
        ensure!(record.version == 1, "unsupported approval grant version");
        ensure!(valid_sha256(&record.key_hash), "invalid approval grant key");
        Ok(Some(record))
    }
}

fn identity(scope: Scope<'_>, context: &Context<'_>, action: &Action<'_>) -> Result<Identity> {
    let workspace = canonical_workspace(context.workspace)?;
    let scope_hash = scope_hash(scope, &workspace)?;
    ensure!(
        !action.tool.is_empty()
            && action.tool.len() <= 128
            && !action.tool.chars().any(char::is_control),
        "invalid approval tool name"
    );
    validate_optional_text(context.role, 128, "role")?;
    validate_optional_text(context.connection_id, 256, "connection")?;
    validate_text(context.endpoint, 16 * 1024, "endpoint")?;
    validate_text(context.model, 512, "model")?;
    validate_text(context.effort, 128, "effort")?;
    // A shell grant names the exact command; the model's description and
    // time limit do not change what runs.
    let arguments = if action.tool == "bash" {
        let command = action
            .arguments
            .get("command")
            .and_then(Value::as_str)
            .context("shell approvals need a command")?;
        serde_json::to_vec(&serde_json::json!({"command": command}))?
    } else {
        serde_json::to_vec(action.arguments)?
    };
    // Only a hash is stored. A 1 MiB write_file content can serialize to
    // several times its size once escaped.
    ensure!(
        arguments.len() <= 8 * 1024 * 1024,
        "approval arguments are too large"
    );

    let check_argv_hash = if action.tool == "run_check" {
        Some(argv_sha256(action.check_argv)?)
    } else {
        None
    };
    let preimage_hash = if action.tool == "edit_file" {
        let digest = action
            .preimage_sha256
            .context("edit approvals need a current preimage fingerprint")?;
        ensure!(valid_sha256(digest), "invalid edit preimage fingerprint");
        Some(digest)
    } else if action.tool == "write_file" {
        // A replacing write binds the file it replaces; a create has none, so
        // a create grant never covers replacing a file and vice versa.
        if let Some(digest) = action.preimage_sha256 {
            ensure!(valid_sha256(digest), "invalid write preimage fingerprint");
        }
        action.preimage_sha256
    } else {
        ensure!(
            action.preimage_sha256.is_none(),
            "only edit and write approvals accept a preimage fingerprint"
        );
        None
    };
    let protocol = serde_json::to_vec(&context.protocol)?;
    let key_hash = hash_fields(
        b"rydex-scoped-approval-v1",
        &[
            Some(scope_hash.as_bytes()),
            Some(workspace.as_os_str().as_encoded_bytes()),
            context.role.map(str::as_bytes),
            context.connection_id.map(str::as_bytes),
            Some(context.endpoint.as_bytes()),
            Some(context.model.as_bytes()),
            Some(protocol.as_slice()),
            Some(context.effort.as_bytes()),
            Some(action.tool.as_bytes()),
            Some(arguments.as_slice()),
            check_argv_hash.as_deref().map(str::as_bytes),
            preimage_hash.map(str::as_bytes),
        ],
    );
    Ok(Identity {
        scope_hash,
        key_hash,
    })
}

fn scope_hash(scope: Scope<'_>, workspace: &Path) -> Result<String> {
    let (kind, session_id) = match scope {
        Scope::Session(id) => {
            ensure!(
                !id.is_empty()
                    && id.len() <= 128
                    && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                    && id.chars().any(|c| c != '-'),
                "invalid stable session identifier"
            );
            (b"session".as_slice(), Some(id.as_bytes()))
        }
        Scope::Project => (b"project".as_slice(), None),
    };
    Ok(hash_fields(
        b"rydex-approval-scope-v1",
        &[
            Some(kind),
            Some(workspace.as_os_str().as_encoded_bytes()),
            session_id,
        ],
    ))
}

fn canonical_workspace(workspace: &Path) -> Result<PathBuf> {
    let workspace = workspace
        .canonicalize()
        .context("resolve approval workspace")?;
    ensure!(workspace.is_dir(), "approval workspace is not a directory");
    Ok(workspace)
}

fn argv_sha256(argv: &[String]) -> Result<String> {
    ensure!(
        !argv.is_empty(),
        "check approvals need a configured command"
    );
    ensure!(argv.len() <= 128, "configured check has too many arguments");
    let mut total = 0usize;
    for argument in argv {
        ensure!(
            argument.len() <= 16 * 1024 && !argument.contains('\0'),
            "configured check argument is invalid or too large"
        );
        total = total.saturating_add(argument.len());
    }
    ensure!(
        total <= 64 * 1024,
        "configured check arguments are too large"
    );
    let encoded = serde_json::to_vec(argv)?;
    Ok(format!("{:x}", Sha256::digest(encoded)))
}

fn validate_text(value: &str, max: usize, name: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control),
        "invalid approval {name}"
    );
    Ok(())
}

fn validate_optional_text(value: Option<&str>, max: usize, name: &str) -> Result<()> {
    if let Some(value) = value {
        ensure!(
            value.len() <= max && !value.chars().any(char::is_control),
            "invalid approval {name}"
        );
    }
    Ok(())
}

fn hash_fields(domain: &[u8], fields: &[Option<&[u8]>]) -> String {
    let mut hasher = Sha256::new();
    hash_field(&mut hasher, Some(domain));
    for field in fields {
        hash_field(&mut hasher, *field);
    }
    format!("{:x}", hasher.finalize())
}

fn hash_field(hasher: &mut Sha256, field: Option<&[u8]>) {
    match field {
        Some(field) => {
            hasher.update([1]);
            hasher.update((field.len() as u64).to_be_bytes());
            hasher.update(field);
        }
        None => {
            hasher.update([0]);
        }
    }
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn verify_private_file(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    verify_private_file_metadata(&metadata, path)
}

fn verify_private_file_metadata(metadata: &fs::Metadata, path: &Path) -> Result<()> {
    let owner = geteuid().as_raw();
    ensure!(metadata.is_file(), "approval grant record is not a file");
    ensure!(
        metadata.uid() == owner,
        "approval grant file owner mismatch"
    );
    ensure!(
        metadata.permissions().mode() & 0o077 == 0,
        "approval grant file is not owner-only: {}",
        path.display()
    );
    Ok(())
}

fn verify_private_directory_metadata(metadata: &fs::Metadata, path: &Path) -> Result<()> {
    let owner = geteuid().as_raw();
    ensure!(metadata.is_dir(), "approval grant scope is not a directory");
    ensure!(
        metadata.uid() == owner,
        "approval grant directory owner mismatch"
    );
    ensure!(
        metadata.permissions().mode() & 0o077 == 0,
        "approval grant directory is not owner-only: {}",
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_context<'a>(workspace: &'a Path) -> Context<'a> {
        Context {
            workspace,
            role: Some("assistant"),
            connection_id: Some("connection-a"),
            endpoint: "https://provider.invalid/v1",
            model: "model-a",
            protocol: crate::model::Protocol::ChatCompletions,
            effort: "medium",
        }
    }

    fn make_action<'a>(arguments: &'a Value) -> Action<'a> {
        Action {
            tool: "read_file",
            arguments,
            check_argv: &[],
            preimage_sha256: None,
        }
    }

    fn store() -> (tempfile::TempDir, GrantStore) {
        let data = tempfile::tempdir().unwrap();
        let store = GrantStore::open(data.path()).unwrap();
        (data, store)
    }

    #[test]
    fn project_grants_match_exact_action_route_role_and_checkout() {
        let (_data, store) = store();
        let checkout = tempfile::tempdir().unwrap();
        let workspace = checkout.path().canonicalize().unwrap();
        let context = make_context(&workspace);
        let args = json!({"path":".env"});
        let action = make_action(&args);
        assert!(!store.contains(Scope::Project, &context, &action).unwrap());
        store.add(Scope::Project, &context, &action).unwrap();
        assert!(store.contains(Scope::Project, &context, &action).unwrap());

        let changed_args = json!({"path":".env.local"});
        assert!(
            !store
                .contains(Scope::Project, &context, &make_action(&changed_args))
                .unwrap()
        );
        let other_checkout = tempfile::tempdir().unwrap();
        assert!(
            !store
                .contains(
                    Scope::Project,
                    &make_context(other_checkout.path()),
                    &action,
                )
                .unwrap()
        );
        let changed_route = Context {
            model: "model-b",
            ..context
        };
        assert!(
            !store
                .contains(Scope::Project, &changed_route, &action)
                .unwrap()
        );
        let changed_connection = Context {
            connection_id: Some("connection-b"),
            ..context
        };
        assert!(
            !store
                .contains(Scope::Project, &changed_connection, &action)
                .unwrap()
        );
        let changed_endpoint = Context {
            endpoint: "https://other-provider.invalid/v1",
            ..context
        };
        assert!(
            !store
                .contains(Scope::Project, &changed_endpoint, &action)
                .unwrap()
        );
        let changed_protocol = Context {
            protocol: crate::model::Protocol::OpenAiResponses,
            ..context
        };
        assert!(
            !store
                .contains(Scope::Project, &changed_protocol, &action)
                .unwrap()
        );
        let changed_role = Context {
            role: Some("reviewer"),
            ..context
        };
        assert!(
            !store
                .contains(Scope::Project, &changed_role, &action)
                .unwrap()
        );
    }

    #[test]
    fn session_and_project_scopes_are_distinct_and_clear_is_targeted() {
        let (data, store) = store();
        let checkout = tempfile::tempdir().unwrap();
        let workspace = checkout.path().canonicalize().unwrap();
        let context = make_context(&workspace);
        let args = json!({"path":".env"});
        let action = make_action(&args);
        store
            .add(Scope::Session("session-a"), &context, &action)
            .unwrap();
        store.add(Scope::Project, &context, &action).unwrap();
        assert!(
            store
                .contains(Scope::Session("session-a"), &context, &action)
                .unwrap()
        );
        assert!(
            !store
                .contains(Scope::Session("session-b"), &context, &action)
                .unwrap()
        );
        let reopened = GrantStore::open(data.path()).unwrap();
        assert!(
            reopened
                .contains(Scope::Project, &context, &action)
                .unwrap()
        );
        assert!(
            reopened
                .contains(Scope::Session("session-a"), &context, &action)
                .unwrap()
        );

        assert_eq!(store.clear(Scope::Project, &context).unwrap(), 1);
        assert!(!store.contains(Scope::Project, &context, &action).unwrap());
        assert!(
            store
                .contains(Scope::Session("session-a"), &context, &action)
                .unwrap()
        );
        assert!(
            !reopened
                .contains(Scope::Project, &context, &action)
                .unwrap()
        );
        assert!(
            reopened
                .contains(Scope::Session("session-a"), &context, &action)
                .unwrap()
        );
        assert_eq!(
            store.clear(Scope::Session("session-a"), &context).unwrap(),
            1
        );
        assert!(
            !store
                .contains(Scope::Session("session-a"), &context, &action)
                .unwrap()
        );
        assert!(
            !reopened
                .contains(Scope::Session("session-a"), &context, &action)
                .unwrap()
        );
    }

    #[test]
    fn check_argv_and_edit_preimage_are_identity_fields() {
        let (_data, store) = store();
        let checkout = tempfile::tempdir().unwrap();
        let workspace = checkout.path().canonicalize().unwrap();
        let context = make_context(&workspace);
        let args = json!({});
        let argv = vec!["cargo".into(), "test".into()];
        let check = Action {
            tool: "run_check",
            arguments: &args,
            check_argv: &argv,
            preimage_sha256: None,
        };
        store.add(Scope::Project, &context, &check).unwrap();
        assert!(store.contains(Scope::Project, &context, &check).unwrap());
        let unexpected_arguments = json!({"unexpected":true});
        let changed_check_arguments = Action {
            arguments: &unexpected_arguments,
            ..check
        };
        assert!(
            !store
                .contains(Scope::Project, &context, &changed_check_arguments)
                .unwrap()
        );
        let changed_argv = vec!["cargo".into(), "fmt".into()];
        let changed_check = Action {
            check_argv: &changed_argv,
            ..check
        };
        assert!(
            !store
                .contains(Scope::Project, &context, &changed_check)
                .unwrap()
        );

        let edit_args = json!({"path":"src/lib.rs","old":"old","new":"new"});
        let old_digest = "a".repeat(64);
        let edit = Action {
            tool: "edit_file",
            arguments: &edit_args,
            check_argv: &[],
            preimage_sha256: Some(&old_digest),
        };
        store.add(Scope::Project, &context, &edit).unwrap();
        assert!(store.contains(Scope::Project, &context, &edit).unwrap());
        let changed_digest = "b".repeat(64);
        let changed_preimage = Action {
            preimage_sha256: Some(&changed_digest),
            ..edit
        };
        assert!(
            !store
                .contains(Scope::Project, &context, &changed_preimage)
                .unwrap()
        );
        let missing_preimage = Action {
            preimage_sha256: None,
            ..edit
        };
        assert!(
            store
                .contains(Scope::Project, &context, &missing_preimage)
                .is_err()
        );

        // A create grant never covers replacing a file, nor the reverse, and
        // a replacement grant is bound to the replaced file's contents.
        let write_args = json!({"path":"src/lib.rs","content":"new"});
        let create = Action {
            tool: "write_file",
            arguments: &write_args,
            check_argv: &[],
            preimage_sha256: None,
        };
        store.add(Scope::Project, &context, &create).unwrap();
        assert!(store.contains(Scope::Project, &context, &create).unwrap());
        let replace = Action {
            preimage_sha256: Some(&old_digest),
            ..create
        };
        assert!(!store.contains(Scope::Project, &context, &replace).unwrap());
        store.add(Scope::Project, &context, &replace).unwrap();
        assert!(store.contains(Scope::Project, &context, &replace).unwrap());
        let replace_changed = Action {
            preimage_sha256: Some(&changed_digest),
            ..create
        };
        assert!(
            !store
                .contains(Scope::Project, &context, &replace_changed)
                .unwrap()
        );
        let invalid = Action {
            preimage_sha256: Some("short"),
            ..create
        };
        assert!(store.contains(Scope::Project, &context, &invalid).is_err());
        let read_args = json!({"path":"src/lib.rs"});
        let read_with_preimage = Action {
            tool: "read_file",
            arguments: &read_args,
            check_argv: &[],
            preimage_sha256: Some(&old_digest),
        };
        assert!(
            store
                .contains(Scope::Project, &context, &read_with_preimage)
                .is_err()
        );
    }

    #[test]
    fn grant_files_store_only_hashes_and_are_owner_only() {
        let (data, store) = store();
        let checkout = tempfile::tempdir().unwrap();
        let workspace = checkout.path().canonicalize().unwrap();
        let context = make_context(&workspace);
        let args = json!({"path":"/sensitive/.env","secret":"do-not-store-this"});
        let action = make_action(&args);
        store.add(Scope::Project, &context, &action).unwrap();
        let scope = fs::read_dir(data.path().join("approval-grants"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("project-"))
            })
            .unwrap();
        let grant = fs::read_dir(scope).unwrap().next().unwrap().unwrap().path();
        let stored = fs::read_to_string(&grant).unwrap();
        assert!(!stored.contains("do-not-store-this"));
        assert!(!stored.contains("sensitive"));
        assert!(!stored.contains("connection-a"));
        assert_eq!(
            fs::metadata(grant).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn concurrent_adds_are_idempotent_and_clear_serializes_with_them() {
        let (_data, store) = store();
        let checkout = tempfile::tempdir().unwrap();
        let workspace = checkout.path().canonicalize().unwrap();
        let args = json!({"path":".env"});
        let handles = (0..8)
            .map(|_| {
                let store = store.clone();
                let workspace = workspace.clone();
                let args = args.clone();
                std::thread::spawn(move || {
                    let context = make_context(&workspace);
                    let action = make_action(&args);
                    store.add(Scope::Project, &context, &action).unwrap();
                })
            })
            .collect::<Vec<_>>();
        for handle in handles {
            handle.join().unwrap();
        }
        let context = make_context(&workspace);
        let action = make_action(&args);
        assert!(store.contains(Scope::Project, &context, &action).unwrap());
        assert_eq!(store.clear(Scope::Project, &context).unwrap(), 1);
        assert!(!store.contains(Scope::Project, &context, &action).unwrap());
    }

    #[test]
    fn tampered_records_and_symlinks_fail_closed() {
        use std::os::unix::fs::symlink;

        let (data, store) = store();
        let checkout = tempfile::tempdir().unwrap();
        let workspace = checkout.path().canonicalize().unwrap();
        let context = make_context(&workspace);
        let args = json!({"path":".env"});
        let action = make_action(&args);
        store.add(Scope::Project, &context, &action).unwrap();
        let root = data.path().join("approval-grants");
        let scope = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("project-"))
            })
            .unwrap();
        let grant = fs::read_dir(&scope)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let backup = fs::read(&grant).unwrap();
        fs::remove_file(&grant).unwrap();
        let target = data.path().join("outside.json");
        fs::write(&target, backup).unwrap();
        symlink(&target, &grant).unwrap();
        assert!(store.contains(Scope::Project, &context, &action).is_err());
    }
}
