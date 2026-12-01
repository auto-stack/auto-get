use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
struct PolicyFile {
    entries: Vec<PolicyEntry>,
}

#[derive(Debug, Deserialize)]
struct PolicyEntry {
    cred: String,
    principal: String,
    #[serde(default = "default_source_app")]
    source_app_id: String,
    #[serde(default)]
    operations: Vec<String>,
    #[serde(default)]
    global_operations: Vec<String>,
    #[serde(default)]
    dir_scopes: Vec<String>,
}

fn default_source_app() -> String {
    "auto-get".to_owned()
}

#[derive(Debug, Clone)]
pub struct AuthorizedCaller {
    pub principal: String,
    pub source_app_id: String,
    pub global_operations: Vec<String>,
    pub dir_scopes: Vec<PathBuf>,
}

impl AuthorizedCaller {
    pub fn can_global(&self, op: &str) -> bool {
        self.global_operations.iter().any(|g| g == op)
    }
}

#[derive(Debug)]
pub enum PolicyError {
    PolicyUnavailable(String),
    PermissionDenied(&'static str),
}

#[derive(Debug, Clone)]
pub struct PolicyLoader {
    path: PathBuf,
}

impl PolicyLoader {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn authorize(&self, cred: &str, operation: &str) -> Result<AuthorizedCaller, PolicyError> {
        self.authorize_any(cred, &[operation])
    }

    pub fn authorize_any(
        &self,
        cred: &str,
        operations: &[&str],
    ) -> Result<AuthorizedCaller, PolicyError> {
        if cred.is_empty() {
            return Err(PolicyError::PermissionDenied("missing credential"));
        }
        let raw = fs::read_to_string(&self.path)
            .map_err(|e| PolicyError::PolicyUnavailable(e.to_string()))?;
        let policy: PolicyFile = serde_json::from_str(&raw)
            .map_err(|e| PolicyError::PolicyUnavailable(e.to_string()))?;

        let entry = policy
            .entries
            .into_iter()
            .find(|e| e.cred == cred)
            .ok_or(PolicyError::PermissionDenied("invalid credential"))?;

        if !operations
            .iter()
            .any(|op| entry.operations.iter().any(|allowed| allowed == op))
        {
            return Err(PolicyError::PermissionDenied("operation not permitted"));
        }

        let dir_scopes = entry
            .dir_scopes
            .into_iter()
            .filter_map(|s| fs::canonicalize(s).ok())
            .collect();

        Ok(AuthorizedCaller {
            principal: entry.principal,
            source_app_id: entry.source_app_id,
            global_operations: entry.global_operations,
            dir_scopes,
        })
    }
}

/// Structural check used by hosted startup: the file must be readable and parse
/// as a policy. Standalone starts keep reading it lazily on each request.
pub fn validate_policy_file(path: &Path) -> Result<(), PolicyError> {
    let raw =
        fs::read_to_string(path).map_err(|e| PolicyError::PolicyUnavailable(e.to_string()))?;
    serde_json::from_str::<PolicyFile>(&raw)
        .map_err(|e| PolicyError::PolicyUnavailable(e.to_string()))?;
    Ok(())
}

/// A directory the caller may write under. Unlike `validate_target_in_scopes`
/// the directory itself must already exist; BitTorrent needs a save root before
/// the torrent's own name is known.
pub fn validate_dir_in_scopes(
    caller: &AuthorizedCaller,
    dir: &Path,
) -> Result<PathBuf, PolicyError> {
    let canon = fs::canonicalize(dir)
        .map_err(|_| PolicyError::PermissionDenied("target directory does not exist"))?;
    if !canon.is_dir() {
        return Err(PolicyError::PermissionDenied("target is not a directory"));
    }
    if !caller.dir_scopes.iter().any(|scope| canon.starts_with(scope)) {
        return Err(PolicyError::PermissionDenied(
            "target path outside authorized dir_scopes",
        ));
    }
    Ok(canon)
}

pub fn validate_target_in_scopes(
    caller: &AuthorizedCaller,
    target: &Path,
) -> Result<PathBuf, PolicyError> {
    let file_name = target
        .file_name()
        .ok_or(PolicyError::PermissionDenied("invalid target filename"))?;
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or(PolicyError::PermissionDenied("target parent is required"))?;
    let canon_parent = fs::canonicalize(parent)
        .map_err(|_| PolicyError::PermissionDenied("target parent does not exist"))?;

    if !caller
        .dir_scopes
        .iter()
        .any(|scope| canon_parent.starts_with(scope))
    {
        return Err(PolicyError::PermissionDenied(
            "target path outside authorized dir_scopes",
        ));
    }
    Ok(canon_parent.join(file_name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn policy_enforces_cred_operation_and_dir_scope() {
        let dir = tempdir().unwrap();
        let allowed = dir.path().join("allowed");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&allowed).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let policy_path = dir.path().join("policy.json");
        let json = serde_json::json!({
            "entries": [{
                "cred": "0123456789abcdef",
                "principal": "fp-explorer",
                "source_app_id": "explorer",
                "operations": ["submit", "get"],
                "dir_scopes": [allowed.to_string_lossy()]
            }]
        });
        fs::write(&policy_path, serde_json::to_string(&json).unwrap()).unwrap();

        let loader = PolicyLoader::new(policy_path);
        assert!(matches!(
            loader.authorize("wrong", "submit"),
            Err(PolicyError::PermissionDenied(_))
        ));
        assert!(matches!(
            loader.authorize("0123456789abcdef", "pause"),
            Err(PolicyError::PermissionDenied(_))
        ));
        let caller = loader.authorize("0123456789abcdef", "submit").unwrap();
        assert_eq!(caller.principal, "fp-explorer");

        assert!(validate_target_in_scopes(&caller, &allowed.join("a.bin")).is_ok());
        assert!(validate_target_in_scopes(&caller, &outside.join("a.bin")).is_err());
        assert!(!caller.can_global("list"));
    }

    #[test]
    fn policy_parses_global_operations_and_authorize_any() {
        let dir = tempdir().unwrap();
        let allowed = dir.path().join("allowed");
        fs::create_dir_all(&allowed).unwrap();

        let policy_path = dir.path().join("policy.json");
        let json = serde_json::json!({
            "entries": [{
                "cred": "fedcba9876543210",
                "principal": "desktop-center",
                "source_app_id": "auto-get",
                "operations": ["submit", "get", "list"],
                "global_operations": ["list", "get"],
                "dir_scopes": [allowed.to_string_lossy()]
            }]
        });
        fs::write(&policy_path, serde_json::to_string(&json).unwrap()).unwrap();

        let loader = PolicyLoader::new(policy_path);
        let caller = loader
            .authorize_any("fedcba9876543210", &["sources", "list"])
            .unwrap();
        assert!(caller.can_global("list"));
        assert!(caller.can_global("get"));
        assert!(!caller.can_global("pause"));
    }
}
