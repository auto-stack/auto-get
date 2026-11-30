//! Hosted-startup contract for `downloads-service` under the AutoUI daemon host.
//!
//! The host spawns the binary by path with no command line and null stdio, and
//! delivers configuration through the process environment only: the manifest
//! entry's `daemon.env` literals plus its `env_port` key. Hosted mode is opt-in
//! through [`ENV_HOSTED`]; every other start keeps the standalone CLI contract.

use std::path::PathBuf;

/// Opt-in marker. Hosted mode is entered only when this is exactly `1`.
pub const ENV_HOSTED: &str = "DOWNLOADS_HOSTED";
/// Listen port. Declared as the manifest entry's `env_port` key.
pub const ENV_PORT: &str = "DOWNLOADS_SERVICE_PORT";
/// Data root holding `tasks.db` and `service.lock`; equal to the manifest `data_root`.
pub const ENV_DATA_DIR: &str = "DOWNLOADS_DATA_DIR";
/// Managed policy file read on every request.
pub const ENV_POLICY: &str = "DOWNLOADS_POLICY";

/// Hosted instances never leave loopback.
pub const HOSTED_BIND_HOST: &str = "127.0.0.1";

/// Named rejection. The code is stable so hosts and tests can match it; the
/// detail never carries a credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedError {
    pub code: &'static str,
    pub detail: String,
}

impl HostedError {
    fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for HostedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedConfig {
    pub port: u16,
    pub bind: String,
    pub data_dir: PathBuf,
    pub policy_path: PathBuf,
}

/// Whether the environment asks for hosted mode. Any non-empty marker is a
/// request; only `"1"` is accepted by [`parse_hosted`].
pub fn hosted_requested(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env(ENV_HOSTED).is_some_and(|v| !v.is_empty())
}

/// Resolve the hosted configuration from the process environment.
///
/// `args` are the command-line arguments after the program name; hosted mode
/// rejects all of them so a stray flag can never override host configuration.
pub fn parse_hosted(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<HostedConfig, HostedError> {
    if let Some(value) = env(ENV_HOSTED) {
        if value != "1" {
            return Err(HostedError::new(
                "hosted_marker_invalid",
                format!("{ENV_HOSTED} must be 1"),
            ));
        }
    }
    if let Some(arg) = args.first() {
        return Err(HostedError::new(
            "hosted_cli_rejected",
            format!("hosted mode does not accept command-line arguments ({arg})"),
        ));
    }

    let port_raw = required(env, ENV_PORT, "hosted_port_missing")?;
    let port = match port_raw.parse::<u16>() {
        Ok(p) if p != 0 => p,
        _ => {
            return Err(HostedError::new(
                "hosted_port_invalid",
                format!("{ENV_PORT} must be a port number in 1..=65535, got {port_raw:?}"),
            ))
        }
    };

    let data_dir = expanded_path(
        env,
        ENV_DATA_DIR,
        "hosted_data_dir_missing",
        "hosted_data_dir_invalid",
    )?;
    let policy_path = expanded_path(
        env,
        ENV_POLICY,
        "hosted_policy_missing",
        "hosted_policy_invalid",
    )?;

    if !policy_path.is_file() {
        return Err(HostedError::new(
            "hosted_policy_invalid",
            format!("{ENV_POLICY} is not a file: {}", policy_path.display()),
        ));
    }
    crate::policy::validate_policy_file(&policy_path).map_err(|e| {
        HostedError::new(
            "hosted_policy_invalid",
            format!("{}: {e:?}", policy_path.display()),
        )
    })?;

    Ok(HostedConfig {
        port,
        bind: format!("{HOSTED_BIND_HOST}:{port}"),
        data_dir,
        policy_path,
    })
}

fn required(
    env: &dyn Fn(&str) -> Option<String>,
    key: &str,
    missing: &'static str,
) -> Result<String, HostedError> {
    match env(key) {
        Some(v) if !v.trim().is_empty() => Ok(v),
        _ => Err(HostedError::new(
            missing,
            format!("{key} is required in hosted mode"),
        )),
    }
}

fn expanded_path(
    env: &dyn Fn(&str) -> Option<String>,
    key: &str,
    missing: &'static str,
    invalid: &'static str,
) -> Result<PathBuf, HostedError> {
    let raw = required(env, key, missing)?;
    let expanded = expand_env_vars(&raw, env);
    // Unknown variables stay verbatim; a path that still carries one is a
    // misconfiguration, not a directory name.
    if expanded.contains('%') || expanded.contains('$') {
        return Err(HostedError::new(
            invalid,
            format!("{key} references an undefined environment variable"),
        ));
    }
    let path = PathBuf::from(&expanded);
    if !path.is_absolute() {
        return Err(HostedError::new(
            invalid,
            format!("{key} must be an absolute path after expansion"),
        ));
    }
    Ok(path)
}

/// Expand `%VAR%`, `$VAR` and `${VAR}` (the forms the host accepts for
/// `data_root`), because `daemon.env` values arrive as unexpanded literals.
pub fn expand_env_vars(raw: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '%' {
            if let Some(rel_end) = chars[i + 1..].iter().position(|ch| *ch == '%') {
                let name: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                if let Some(value) = env(&name) {
                    out.push_str(&value);
                    i += name.chars().count() + 2;
                    continue;
                }
            }
            out.push(c);
            i += 1;
            continue;
        }
        if c == '$' {
            let (name_len, name) = if chars.get(i + 1) == Some(&'{') {
                match chars[i + 2..].iter().position(|ch| *ch == '}') {
                    Some(rel_end) => {
                        let name: String = chars[i + 2..i + 2 + rel_end].iter().collect();
                        (name.chars().count() + 3, name)
                    }
                    None => (0, String::new()),
                }
            } else {
                let name: String = chars[i + 1..]
                    .iter()
                    .take_while(|ch| ch.is_ascii_alphanumeric() || **ch == '_')
                    .collect();
                (name.chars().count() + 1, name)
            };
            if let Some(value) = env(&name) {
                out.push_str(&value);
                i += name_len;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::validate_policy_file;
    use std::path::Path;

    fn env_of<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        }
    }

    fn valid_env(tmp: &Path) -> Vec<(String, String)> {
        vec![
            (ENV_HOSTED.to_string(), "1".to_string()),
            (ENV_PORT.to_string(), "17854".to_string()),
            (
                ENV_DATA_DIR.to_string(),
                tmp.join("data").to_string_lossy().into_owned(),
            ),
            (ENV_POLICY.to_string(), policy_at(tmp)),
        ]
    }

    fn policy_at(tmp: &Path) -> String {
        let path = tmp.join("policy.json");
        std::fs::write(
            &path,
            r#"{"entries":[{"cred":"0123456789abcdef","principal":"p","operations":["get"]}]}"#,
        )
        .unwrap();
        path.to_string_lossy().into_owned()
    }

    fn lookup(pairs: &[(String, String)]) -> impl Fn(&str) -> Option<String> + '_ {
        move |key| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn hosted_mode_binds_loopback_on_the_declared_port() {
        let tmp = tempfile::tempdir().unwrap();
        let pairs = valid_env(tmp.path());
        let cfg = parse_hosted(&[], &lookup(&pairs)).unwrap();
        assert_eq!(cfg.port, 17854);
        assert_eq!(cfg.bind, "127.0.0.1:17854");
        assert_eq!(cfg.data_dir, tmp.path().join("data"));
        assert_eq!(cfg.policy_path, tmp.path().join("policy.json"));
    }

    #[test]
    fn hosted_mode_requires_every_item_and_rejects_cli_arguments() {
        let tmp = tempfile::tempdir().unwrap();
        for (drop_key, code) in [
            (ENV_PORT, "hosted_port_missing"),
            (ENV_DATA_DIR, "hosted_data_dir_missing"),
            (ENV_POLICY, "hosted_policy_missing"),
        ] {
            let pairs: Vec<_> = valid_env(tmp.path())
                .into_iter()
                .filter(|(k, _)| k != drop_key)
                .collect();
            assert_eq!(parse_hosted(&[], &lookup(&pairs)).unwrap_err().code, code);
        }
        let pairs = valid_env(tmp.path());
        let cli = ["--bind".to_string(), "0.0.0.0:17854".to_string()];
        let err = parse_hosted(&cli, &lookup(&pairs)).unwrap_err();
        assert_eq!(err.code, "hosted_cli_rejected");
        assert!(err.detail.contains("--bind"), "{err}");
    }

    #[test]
    fn hosted_mode_names_invalid_values() {
        let tmp = tempfile::tempdir().unwrap();
        let base = valid_env(tmp.path());
        let with = |key: &str, value: &str| -> Vec<(String, String)> {
            base.iter()
                .map(|(k, v)| {
                    if k == key {
                        (k.clone(), value.to_string())
                    } else {
                        (k.clone(), v.clone())
                    }
                })
                .collect()
        };
        let missing_policy = tmp
            .path()
            .join("missing.json")
            .to_string_lossy()
            .into_owned();
        let cases = [
            (with(ENV_HOSTED, "true"), "hosted_marker_invalid"),
            (with(ENV_PORT, "0"), "hosted_port_invalid"),
            (with(ENV_PORT, "70000"), "hosted_port_invalid"),
            (with(ENV_PORT, "abc"), "hosted_port_invalid"),
            (
                with(ENV_DATA_DIR, "relative/data"),
                "hosted_data_dir_invalid",
            ),
            (
                with(ENV_DATA_DIR, "%PLAN004_UNDEFINED%/data"),
                "hosted_data_dir_invalid",
            ),
            (
                with(ENV_POLICY, missing_policy.as_str()),
                "hosted_policy_invalid",
            ),
        ];
        for (pairs, code) in cases {
            assert_eq!(
                parse_hosted(&[], &lookup(&pairs)).unwrap_err().code,
                code,
                "{pairs:?}"
            );
        }
        let mut bad_json = valid_env(tmp.path());
        let broken = tmp.path().join("broken.json");
        std::fs::write(&broken, "{ not json").unwrap();
        bad_json.retain(|(k, _)| k != ENV_POLICY);
        bad_json.push((
            ENV_POLICY.to_string(),
            broken.to_string_lossy().into_owned(),
        ));
        assert_eq!(
            parse_hosted(&[], &lookup(&bad_json)).unwrap_err().code,
            "hosted_policy_invalid"
        );
        assert!(validate_policy_file(&broken).is_err());
    }

    #[test]
    fn hosted_mode_expands_variables_in_literal_env_values() {
        let tmp = tempfile::tempdir().unwrap();
        policy_at(tmp.path());
        let base = tmp.path().to_string_lossy().replace('\\', "/");
        let pairs = vec![
            (ENV_HOSTED.to_string(), "1".to_string()),
            (ENV_PORT.to_string(), "17854".to_string()),
            (ENV_DATA_DIR.to_string(), "%PLAN004_ROOT%/data".to_string()),
            (
                ENV_POLICY.to_string(),
                "${PLAN004_ROOT}/policy.json".to_string(),
            ),
            ("PLAN004_ROOT".to_string(), base.clone()),
        ];
        let cfg = parse_hosted(&[], &lookup(&pairs)).unwrap();
        assert_eq!(cfg.data_dir, tmp.path().join("data"));
        assert_eq!(cfg.policy_path, tmp.path().join("policy.json"));
        let home = [("HOME", "C:/Users/u")];
        let env = env_of(&home);
        assert_eq!(
            expand_env_vars("%HOME%/a $HOME/b ${HOME}/c", &env),
            "C:/Users/u/a C:/Users/u/b C:/Users/u/c"
        );
        assert_eq!(expand_env_vars("%NOPE%/x", &env), "%NOPE%/x");
        assert_eq!(expand_env_vars("100%", &env), "100%");
    }

    #[test]
    fn hosted_mode_is_only_entered_on_request() {
        let empty = env_of(&[]);
        assert!(!hosted_requested(&empty));
        assert!(!hosted_requested(&env_of(&[("OTHER", "1")])));
        assert!(hosted_requested(&env_of(&[(ENV_HOSTED, "1")])));
        assert!(hosted_requested(&env_of(&[(ENV_HOSTED, "yes")])));
    }
}
