//! Offline CLI commands that exit before node configuration is loaded.

#[cfg(feature = "ai-diagnostics")]
use super::offline::verify_audit_log_file;
use super::offline::{inspect_wallet_offline, resolve_offline_wallet_password};
use super::*;

pub(super) async fn handle_offline_cli_commands(cli: &NodeCli) -> Result<bool> {
    if cli.list_roles {
        print!("{}", crate::config::NodeRole::catalog());
        return Ok(true);
    }
    if let Some(role) = cli.init_config {
        if let Some(path) = &cli.init_output {
            crate::ops::init_config::write_role_config(role, path)?;
            println!("Wrote {role} node configuration to {}.", path.display());
        } else {
            print!("{}", crate::ops::init_config::render_role_config(role));
        }
        return Ok(true);
    }
    // Offline backup checksum verification (`neo-node db verify-backup <DIR>`).
    if let Some(backup_dir) = cli.verify_backup_dir.as_deref() {
        let verified =
            crate::sync::backup::verify_backup(backup_dir).map_err(anyhow::Error::msg)?;
        println!(
            "OK: verified backup {} ({verified} file checksum(s))",
            backup_dir.display()
        );
        return Ok(true);
    }

    // Offline verified backup restore (`neo-node db restore <DIR>`).
    if let Some(backup_dir) = cli.restore_backup_dir.as_deref() {
        let verified = crate::sync::backup::restore_backup(
            backup_dir,
            cli.restore_backup_to.as_deref(),
            cli.restore_backup_dry_run,
        )
        .map_err(anyhow::Error::msg)?;
        if cli.restore_backup_dry_run {
            println!(
                "OK: dry-run verified backup {} ({verified} file checksum(s)); nothing changed",
                backup_dir.display()
            );
        } else {
            println!(
                "OK: restored backup {} ({verified} file checksum(s))",
                backup_dir.display()
            );
        }
        return Ok(true);
    }

    // Offline cryptographic audit-chain verification (`neo-node verify-audit <PATH>`).
    if let Some(audit_path) = cli.verify_audit.as_deref() {
        #[cfg(feature = "ai-diagnostics")]
        {
            let count = verify_audit_log_file(audit_path)?;
            println!(
                "OK: verified {count} audit event(s) in {}",
                audit_path.display()
            );
            return Ok(true);
        }
        #[cfg(not(feature = "ai-diagnostics"))]
        {
            let _ = audit_path;
            bail!(
                "AI audit log verification requires building neo-node with --features ai-diagnostics"
            );
        }
    }

    // Offline wallet metadata & bounded account inspection (`neo-node wallet info`).
    if let Some(wallet_path) = cli.wallet_info_path.as_deref() {
        let settings = match cli.network.as_deref() {
            Some("testnet" | "test") => ProtocolSettings::testnet(),
            _ => ProtocolSettings::mainnet(),
        };
        let password = resolve_offline_wallet_password(cli.wallet_password_file.as_deref())?;
        let summary = inspect_wallet_offline(wallet_path, password.as_str(), Arc::new(settings))?;
        println!("{summary}");
        return Ok(true);
    }

    if let Some((url, token)) = cli.mcp_agent.as_ref() {
        #[cfg(feature = "mcp")]
        {
            crate::mcp_stdio::run_agent_stdio(url, token).await?;
            return Ok(true);
        }
        #[cfg(not(feature = "mcp"))]
        {
            let _ = (url, token);
            bail!("MCP support requires building neo-node with --features mcp");
        }
    }

    // Launch read-only MCP stdio bridge (`neo-node mcp --rpc <URL>`).
    if let Some(rpc_url) = cli.mcp_rpc.as_deref() {
        #[cfg(feature = "mcp")]
        {
            crate::mcp_stdio::run_mcp_stdio(rpc_url).await?;
            return Ok(true);
        }
        #[cfg(not(feature = "mcp"))]
        {
            let _ = rpc_url;
            bail!("MCP support requires building neo-node with --features mcp");
        }
    }

    // Launch zero-config terminal dashboard (`neo-node tui`).
    if let Some(rpc_url) = cli.tui_rpc.as_deref() {
        crate::ops::tui::run_tui(rpc_url, cli.tui_interval_ms, cli.tui_once).await?;
        return Ok(true);
    }

    Ok(false)
}
