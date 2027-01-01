use clap::Parser;
use dtnpm_core::cli_security::{KeyStore, VerifyPolicy};
use dtnpm_core::secure_fs::{
    DEFAULT_MAX_TOKEN_FILE_BYTES, open_regular_nofollow, resolve_cli_token, warn_if_permissive_mode,
};
use dtnpm_core::{ExposeSecret, SecretString};
use hardy_bpa::bpa::BpaRegistration;
use hardy_bpv7::eid::Service;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use template_dtnpm_app::{AppConfig, AppService};
use tracing::info;

#[derive(Parser, Debug)]
#[command(
    name = "template-dtnpm-app",
    about = "DTN application and service daemon (template-dtnpm-app)",
    version
)]
struct Args {
    /// Port of the Hardy BPA gRPC server
    #[arg(short, long, default_value_t = 50051, env = "HARDY_GRPC_PORT")]
    port: u16,

    /// Optional path to a Unix Domain Socket for connecting to the BPA
    #[arg(long, env = "DTN_HDY_SOCKET")]
    socket: Option<String>,

    /// Path to file containing the bearer token (recommended for security)
    #[arg(long, env = "DTN_HDY_TOKEN_FILE")]
    token_file: Option<PathBuf>,

    /// Direct bearer token string (deprecated; prefer --token-file to avoid /proc leaks)
    #[arg(long, env = "DTN_HDY_TOKEN")]
    token: Option<SecretString>,

    /// Optional configuration file path (YAML or TOML)
    #[arg(short, long, env = "DTN_APP_CONFIG")]
    config: Option<PathBuf>,

    /// Service endpoint to register (overrides config if specified)
    #[arg(short, long)]
    service: Option<String>,

    /// Path to BPSec keystore file
    #[arg(short, long)]
    keystore: Option<PathBuf>,

    /// BPSec verification policy: strict, warn, or ignore (overrides config if specified; default: strict)
    #[arg(long, ignore_case = true, value_parser = ["strict", "warn", "ignore"])]
    verify_policy: Option<String>,

    /// Explicitly allow unsigned/unauthenticated bundles under strict policy
    #[arg(long)]
    allow_unauthenticated: bool,

    /// Enable verbose logging
    #[arg(short, long)]
    verbose: bool,
}

fn resolve_bearer_token(
    inline_token: Option<SecretString>,
    token_file: Option<&Path>,
) -> anyhow::Result<Option<SecretString>> {
    resolve_cli_token(inline_token, token_file, DEFAULT_MAX_TOKEN_FILE_BYTES)
}

fn load_keystore(path_opt: Option<&Path>) -> anyhow::Result<KeyStore> {
    let Some(path) = path_opt else {
        return Ok(KeyStore::empty());
    };
    let _ = open_regular_nofollow(path)
        .map_err(|e| anyhow::anyhow!("Failed to open keystore file {}: {e}", path.display()))?;
    warn_if_permissive_mode(path, "Keystore file");
    KeyStore::load_file(path)
        .map_err(|e| anyhow::anyhow!("Failed to load keystore from {}: {e}", path.display()))
}

fn load_config(path_opt: Option<&Path>) -> anyhow::Result<AppConfig> {
    let Some(path) = path_opt else {
        return Ok(AppConfig::default());
    };
    let content = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("Failed to read config file {}: {e}", path.display()))?;

    let is_toml = path.extension().and_then(|s| s.to_str()) == Some("toml");
    let cfg: AppConfig = if is_toml {
        toml::from_str(&content)
            .map_err(|e| anyhow::anyhow!("Failed to parse TOML config {}: {e}", path.display()))?
    } else {
        yaml_serde::from_str(&content)
            .map_err(|e| anyhow::anyhow!("Failed to parse YAML config {}: {e}", path.display()))?
    };

    cfg.validate()
        .map_err(|e| anyhow::anyhow!("Invalid configuration: {e}"))?;
    Ok(cfg)
}

fn parse_verify_policy(policy: &str) -> anyhow::Result<VerifyPolicy> {
    match policy.to_ascii_lowercase().as_str() {
        "strict" => Ok(VerifyPolicy::Strict),
        "warn" => Ok(VerifyPolicy::Warn),
        "ignore" => Ok(VerifyPolicy::Ignore),
        _ => {
            anyhow::bail!(
                "Invalid verify_policy '{policy}', expected 'strict', 'warn', or 'ignore'"
            )
        }
    }
}

fn resolve_config(args: &Args) -> anyhow::Result<(AppConfig, VerifyPolicy)> {
    let mut config = load_config(args.config.as_deref())?;
    if let Some(ref svc) = args.service {
        config.service_name = svc.clone();
    }
    if args.allow_unauthenticated {
        config.allow_unauthenticated = true;
    }
    if let Some(ref policy) = args.verify_policy {
        config.verify_policy = policy.clone();
    }
    if let Some(ref keystore) = args.keystore {
        config.keystore_path = Some(keystore.clone());
    }
    config
        .validate()
        .map_err(|e| anyhow::anyhow!("Invalid configuration: {e}"))?;

    config.verify_policy = config.verify_policy.to_ascii_lowercase();
    let policy = parse_verify_policy(&config.verify_policy)?;
    Ok((config, policy))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    let env_filter = if args.verbose {
        "info,template_dtnpm_app=debug"
    } else {
        "info"
    };
    tracing_subscriber::fmt().with_env_filter(env_filter).init();

    info!("Starting template-dtnpm-app daemon");

    let (config, policy) = resolve_config(&args)?;

    let keystore = load_keystore(config.keystore_path.as_deref())?;

    let bearer_token = resolve_bearer_token(args.token, args.token_file.as_deref())?;
    let grpc_addr = format!("http://127.0.0.1:{}", args.port);

    info!(
        grpc_addr = %grpc_addr,
        socket = ?args.socket,
        service = %config.service_name,
        policy = ?policy,
        "Connecting to BPA daemon"
    );

    let (remote_bpa, _grpc_guard) = dtnpm_core::create_remote_bpa(
        &grpc_addr,
        bearer_token.as_ref().map(ExposeSecret::expose_secret),
        args.socket.as_deref(),
    )
    .map_err(|e| anyhow::anyhow!("Failed to initialize BPA connection: {e}"))?;

    let service_id = if let Ok(num) = config.service_name.parse::<u32>() {
        Service::Ipn(num)
    } else {
        Service::Dtn(config.service_name.clone().into())
    };

    let app_service = Arc::new(AppService::new(config, policy, keystore));

    let registered_eid = remote_bpa
        .register_service(service_id, app_service.clone())
        .await
        .map_err(|e| anyhow::anyhow!("Failed to register service with BPA: {e}"))?;

    info!(eid = %registered_eid, "Service registration confirmed by BPA");
    info!("Running. Press Ctrl+C to terminate.");

    tokio::signal::ctrl_c().await?;
    info!("Shutdown signal received, unregistering service...");

    if let Some(sink) = app_service.sink() {
        sink.unregister().await;
    }

    info!("template-dtnpm-app exited cleanly");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn test_resolve_bearer_token() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let tok_path = dir.path().join("secret.token");
        std::fs::write(&tok_path, "  my-secret-token  \n")?;

        let resolved = resolve_bearer_token(None, Some(&tok_path))?;
        assert_eq!(
            resolved.as_ref().map(ExposeSecret::expose_secret),
            Some("my-secret-token")
        );
        let dbg_tok = format!("{resolved:?}");
        assert!(!dbg_tok.contains("my-secret-token"));
        assert!(dbg_tok.contains("REDACTED"));

        let empty_path = dir.path().join("empty.token");
        std::fs::write(&empty_path, "   \n")?;
        assert!(resolve_bearer_token(None, Some(&empty_path)).is_err());

        let oversized_path = dir.path().join("oversized.token");
        std::fs::write(&oversized_path, "a".repeat(4097))?;
        assert!(resolve_bearer_token(None, Some(&oversized_path)).is_err());

        #[cfg(unix)]
        {
            let link_path = dir.path().join("link.token");
            std::os::unix::fs::symlink(&tok_path, &link_path)?;
            assert!(resolve_bearer_token(None, Some(&link_path)).is_err());
        }

        Ok(())
    }

    #[test]
    fn test_args_debug_redacts_token_and_keystore_rejects_symlink() -> anyhow::Result<()> {
        let secret = "app-secret-bearer-token-98765";
        let args = Args::try_parse_from(["template-dtnpm-app", "--token", secret])?;
        let dbg = format!("{args:?}");
        assert!(!dbg.contains(secret));
        assert!(dbg.contains("REDACTED"));

        #[cfg(unix)]
        {
            let dir = tempfile::tempdir()?;
            let real = dir.path().join("keystore.toml");
            let link = dir.path().join("keystore-link.toml");
            std::fs::write(&real, "keys = []\n")?;
            std::os::unix::fs::symlink(&real, &link)?;
            assert!(load_keystore(Some(&real)).is_ok());
            assert!(load_keystore(Some(&link)).is_err());
        }

        Ok(())
    }

    #[test]
    fn test_verify_policy_omitted_preserves_config_override() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;

        // TOML config specifying verify-policy = "warn"
        let toml_path = dir.path().join("config.toml");
        std::fs::write(&toml_path, "verify-policy = \"warn\"\n")?;

        let args = Args::try_parse_from([
            OsStr::new("template-dtnpm-app"),
            OsStr::new("--config"),
            toml_path.as_os_str(),
        ])?;
        assert!(args.verify_policy.is_none());

        let (config, policy) = resolve_config(&args)?;
        assert_eq!(config.verify_policy, "warn");
        assert_eq!(policy, VerifyPolicy::Warn);

        // YAML config specifying verify-policy: ignore
        let yaml_path = dir.path().join("config.yaml");
        std::fs::write(&yaml_path, "verify-policy: ignore\n")?;

        let yaml_args = Args::try_parse_from([
            OsStr::new("template-dtnpm-app"),
            OsStr::new("--config"),
            yaml_path.as_os_str(),
        ])?;
        assert!(yaml_args.verify_policy.is_none());

        let (yaml_config, yaml_policy) = resolve_config(&yaml_args)?;
        assert_eq!(yaml_config.verify_policy, "ignore");
        assert_eq!(yaml_policy, VerifyPolicy::Ignore);

        Ok(())
    }

    #[test]
    fn test_verify_policy_defaults_to_strict_when_omitted_everywhere() -> anyhow::Result<()> {
        // 1. Neither --config nor --verify-policy supplied
        let mut no_cfg_args = Args::try_parse_from(["template-dtnpm-app"])?;
        assert!(no_cfg_args.verify_policy.is_none());
        // Isolate from any ambient DTN_APP_CONFIG environment variable.
        no_cfg_args.config = None;

        let (default_config, default_policy) = resolve_config(&no_cfg_args)?;
        assert_eq!(default_config.verify_policy, "strict");
        assert_eq!(default_policy, VerifyPolicy::Strict);

        // 2. Config file supplied without verify-policy field, and --verify-policy omitted
        let dir = tempfile::tempdir()?;
        let cfg_path = dir.path().join("minimal.toml");
        std::fs::write(&cfg_path, "service-name = \"custom-svc\"\n")?;

        let cfg_args = Args::try_parse_from([
            OsStr::new("template-dtnpm-app"),
            OsStr::new("--config"),
            cfg_path.as_os_str(),
        ])?;
        assert!(cfg_args.verify_policy.is_none());

        let (config, policy) = resolve_config(&cfg_args)?;
        assert_eq!(config.service_name, "custom-svc");
        assert_eq!(config.verify_policy, "strict");
        assert_eq!(policy, VerifyPolicy::Strict);

        Ok(())
    }

    #[test]
    fn test_verify_policy_cli_overrides_config() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg_path = dir.path().join("warn.toml");
        std::fs::write(&cfg_path, "verify-policy = \"warn\"\n")?;

        // Explicit --verify-policy strict overrides config-file "warn"
        let args = Args::try_parse_from([
            OsStr::new("template-dtnpm-app"),
            OsStr::new("--config"),
            cfg_path.as_os_str(),
            OsStr::new("--verify-policy"),
            OsStr::new("strict"),
        ])?;
        assert_eq!(args.verify_policy.as_deref(), Some("strict"));

        let (config, policy) = resolve_config(&args)?;
        assert_eq!(config.verify_policy, "strict");
        assert_eq!(policy, VerifyPolicy::Strict);

        // Case-insensitive CLI override
        let upper_args = Args::try_parse_from([
            OsStr::new("template-dtnpm-app"),
            OsStr::new("--config"),
            cfg_path.as_os_str(),
            OsStr::new("--verify-policy"),
            OsStr::new("STRICT"),
        ])?;
        let (upper_config, upper_policy) = resolve_config(&upper_args)?;
        assert_eq!(upper_config.verify_policy, "strict");
        assert_eq!(upper_policy, VerifyPolicy::Strict);

        // Explicit --verify-policy warn overrides config-file "strict"
        let strict_path = dir.path().join("strict.toml");
        std::fs::write(&strict_path, "verify-policy = \"strict\"\n")?;
        let warn_args = Args::try_parse_from([
            OsStr::new("template-dtnpm-app"),
            OsStr::new("--config"),
            strict_path.as_os_str(),
            OsStr::new("--verify-policy"),
            OsStr::new("warn"),
        ])?;
        let (warn_config, warn_policy) = resolve_config(&warn_args)?;
        assert_eq!(warn_config.verify_policy, "warn");
        assert_eq!(warn_policy, VerifyPolicy::Warn);

        Ok(())
    }

    #[test]
    fn test_verify_policy_rejects_invalid_values() {
        assert!(
            Args::try_parse_from(["template-dtnpm-app", "--verify-policy", "invalid"]).is_err()
        );
        assert!(Args::try_parse_from(["template-dtnpm-app", "--verify-policy", ""]).is_err());
        assert!(parse_verify_policy("invalid").is_err());
    }
}
