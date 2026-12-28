//! Maps optional subcommands onto the flat CLI fields.

use super::args::NodeCli;
use super::commands::{DbCommand, NodeCommand, SnapshotCommand, UpgradeCommand, WalletCommand};

fn devnet_accepts_parent_arg(id: &str) -> bool {
    matches!(
        id,
        "web"
            | "agent"
            | "agent_port"
            | "agent_token_file"
            | "agent_control_token_file"
            | "admin_port"
            | "admin_bind"
            | "admin_token"
            | "admin_token_file"
            | "admin_trusted_proxy"
            | "admin_public_origin"
            | "admin_policy_file"
            | "explorer"
            | "explorer_port"
            | "stop_on_eof"
    )
}

fn autoupgrade_conflict(option: &str) -> clap::Error {
    clap::Error::raw(
        clap::error::ErrorKind::ArgumentConflict,
        format!("--autoupgrade requires a running N3 node and cannot be combined with {option}\n"),
    )
}

/// Check both command-line positions before normalizing. A global clap
/// argument would collapse two explicit values into the last occurrence.
fn check_deployment_arguments(matches: &clap::ArgMatches) -> clap::error::Result<()> {
    use crate::config::NodeRole;
    use clap::parser::ValueSource;
    let Some((command @ ("run" | "init" | "import-ncsp"), child)) = matches.subcommand() else {
        return Ok(());
    };
    let repeated = |id: &str| {
        matches.value_source(id) == Some(ValueSource::CommandLine)
            && child.value_source(id) == Some(ValueSource::CommandLine)
    };
    let conflict = |name: &str| {
        clap::Error::raw(
            clap::error::ErrorKind::ArgumentConflict,
            format!("conflicting --{name} values before and after {command}\n"),
        )
    };
    if command != "init" {
        let pin = "ncsp_package_sha256";
        if repeated(pin) && matches.get_one::<[u8; 32]>(pin) != child.get_one::<[u8; 32]>(pin) {
            return Err(conflict("ncsp-package-sha256"));
        }
        let policy = "ncsp_policy";
        if repeated(policy)
            && matches.get_one::<std::path::PathBuf>(policy)
                != child.get_one::<std::path::PathBuf>(policy)
        {
            return Err(conflict("ncsp-policy"));
        }
        let root = "trusted_state_root";
        if repeated(root)
            && crate::sync::ncsp::resolve_trusted_state_root(
                matches.get_one::<String>(root).map(String::as_str),
                child.get_one::<String>(root).map(String::as_str),
            )
            .is_err()
        {
            return Err(conflict("trusted-state-root"));
        }
        if command == "import-ncsp" {
            return Ok(());
        }
    }
    if repeated("role") && matches.get_one::<NodeRole>("role") != child.get_one::<NodeRole>("role")
    {
        return Err(conflict("role"));
    }
    if command == "run" {
        if repeated("network_magic")
            && matches.get_one::<u32>("network_magic") != child.get_one::<u32>("network_magic")
        {
            return Err(conflict("network-magic"));
        }
        for id in ["network", "role_public_key"] {
            if repeated(id) {
                let normalized = |args: &clap::ArgMatches| {
                    let text = args
                        .get_one::<String>(id)
                        .expect("explicit value")
                        .trim()
                        .to_ascii_lowercase();
                    match (id, text.as_str()) {
                        ("network", "main" | "test") => format!("{text}net"),
                        ("role_public_key", _) => {
                            text.strip_prefix("0x").unwrap_or(&text).to_owned()
                        }
                        _ => text,
                    }
                };
                if normalized(matches) != normalized(child) {
                    return Err(conflict(&id.replace('_', "-")));
                }
            }
        }
    }
    Ok(())
}

/// Only explicit root paths apply to upgrade actions. Keep their existing
/// environment defaults, with both CLI positions taking precedence.
fn normalize_upgrade_paths(
    root: &clap::ArgMatches,
    action: &mut UpgradeCommand,
) -> clap::error::Result<()> {
    use clap::parser::ValueSource;
    use std::path::PathBuf;

    let (name, child) = root
        .subcommand_matches("upgrade")
        .and_then(clap::ArgMatches::subcommand)
        .expect("parsed upgrade action");
    let (directory, storage, config) = match action {
        UpgradeCommand::Check { storage, .. } => (None, Some(storage), None),
        UpgradeCommand::Stage {
            upgrade_dir,
            config,
            ..
        } => (Some(upgrade_dir), None, Some(config)),
        UpgradeCommand::Apply { upgrade_dir, .. }
        | UpgradeCommand::Rollback { upgrade_dir, .. } => (Some(upgrade_dir), None, None),
        UpgradeCommand::Status {
            upgrade_dir,
            storage,
            ..
        } => (Some(upgrade_dir), Some(storage), None),
    };
    for (id, slot) in [
        ("upgrade_dir", directory),
        ("storage", storage),
        ("config", config),
    ] {
        if root.value_source(id) != Some(ValueSource::CommandLine) {
            continue;
        }
        let flag = id.replace('_', "-");
        let Some(slot) = slot else {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                format!("--{flag} cannot be combined with upgrade {name}\n"),
            ));
        };
        let value = root.get_one::<PathBuf>(id).expect("explicit path");
        if child.value_source(id) == Some(ValueSource::CommandLine) && slot.as_ref() != Some(value)
        {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                format!("conflicting --{flag} values before and after upgrade {name}\n"),
            ));
        }
        *slot = Some(value.clone());
    }
    Ok(())
}

fn ncsp_accepts_parent_arg(id: &str, stage: bool) -> bool {
    matches!(
        id,
        "role"
            | "config"
            | "network"
            | "network_magic"
            | "trusted_state_root"
            | "state_root_full_state"
            | "backend"
            | "trust_ncsp_indexes"
            | "ncsp_policy"
    ) || (stage && matches!(id, "storage" | "ncsp_package_sha256"))
}

/// Only explicitly supplied targets belong to the offline receiver. In
/// particular, NEO_CONFIG and the machine's default role are not selectors.
fn normalize_ncsp_target(
    command: &clap::Command,
    root: &clap::ArgMatches,
    action: &mut super::NcspCommand,
) -> clap::error::Result<()> {
    use clap::parser::ValueSource::CommandLine;
    let ncsp = root.subcommand_matches("ncsp").expect("parsed ncsp action");
    fn inherit<T: Send + Sync + Clone + PartialEq + 'static>(
        args: &clap::ArgMatches,
        id: &str,
        field: &mut Option<T>,
    ) -> clap::error::Result<()> {
        inherit_with(args, id, field, T::eq)
    }
    fn inherit_with<T: Send + Sync + Clone + 'static>(
        args: &clap::ArgMatches,
        id: &str,
        field: &mut Option<T>,
        same: impl FnOnce(&T, &T) -> bool,
    ) -> clap::error::Result<()> {
        if args.value_source(id) == Some(CommandLine) {
            let value = args.get_one::<T>(id).expect("explicit target value");
            if field.as_ref().is_some_and(|v| !same(v, value)) {
                return Err(clap::Error::raw(
                    clap::error::ErrorKind::ArgumentConflict,
                    format!(
                        "conflicting --{} values for the ncsp target\n",
                        id.replace('_', "-")
                    ),
                ));
            }
            *field = Some(value.clone());
        }
        Ok(())
    }
    let (name, leaf) = ncsp.subcommand().expect("parsed ncsp action");
    let (target, write_policy) = match action {
        super::NcspCommand::Inspect { target, pins, .. } => {
            (target.as_mut(), pins.write_checkpoint_policy.is_some())
        }
        super::NcspCommand::Stage(stage) => {
            inherit(root, "storage", &mut stage.storage)?;
            inherit(root, "ncsp_package_sha256", &mut stage.ncsp_package_sha256)?;
            (&mut stage.target, false)
        }
        _ => return Ok(()),
    };
    // Both commands can write before startup. Never silently turn a node
    // check or unrelated option into a restore or an inspection artifact.
    for arg in command.get_arguments() {
        let id = arg.get_id().as_str();
        if !ncsp_accepts_parent_arg(id, name == "stage")
            && [root, ncsp, leaf].into_iter().any(|args| {
                args.try_contains_id(id).unwrap_or(false)
                    && args.value_source(id) == Some(CommandLine)
            })
        {
            let flag = arg.get_long().unwrap_or(id);
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                format!("--{flag} cannot be combined with ncsp {name}\n"),
            ));
        }
    }
    inherit(leaf, "role", &mut target.role)?;
    inherit(ncsp, "role", &mut target.role)?;
    inherit(root, "role", &mut target.role)?;
    inherit(root, "config", &mut target.config)?;
    inherit_with(root, "network", &mut target.network, |a, b| {
        let magic = |name: &str| {
            crate::config::NodeConfig::built_in_profile(name)
                .ok()
                .and_then(|profile| profile.network.network_magic)
        };
        matches!((magic(a), magic(b)), (Some(x), Some(y)) if x == y)
    })?;
    inherit(root, "network_magic", &mut target.network_magic)?;
    inherit(root, "backend", &mut target.backend)?;
    inherit_with(
        root,
        "trusted_state_root",
        &mut target.trusted_state_root,
        |a, b| crate::sync::ncsp::resolve_trusted_state_root(Some(a), Some(b)).is_ok(),
    )?;
    inherit(root, "ncsp_policy", &mut target.ncsp_policy)?;
    target.trust_ncsp_indexes |= root.value_source("trust_ncsp_indexes") == Some(CommandLine);
    if write_policy {
        if target.ncsp_policy.is_some() {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                "--write-checkpoint-policy cannot be combined with --ncsp-policy. Generate a separate policy without modifying the existing policy or SP1 requirements\n",
            ));
        }
        if target.trusted_state_root.is_none() {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::MissingRequiredArgument,
                "--write-checkpoint-policy requires an explicit --trusted-state-root\n",
            ));
        }
    }
    if root.value_source("state_root_full_state") == Some(CommandLine) {
        target.state_root_full_state = true;
    }
    Ok(())
}

impl NodeCli {
    /// Called again after the startup profile has resolved a role from TOML.
    pub(crate) fn check_autoupgrade_role(
        &self,
        role: Option<crate::config::NodeRole>,
    ) -> clap::error::Result<()> {
        if self.autoupgrade && role == Some(crate::config::NodeRole::NeoFs) {
            return Err(autoupgrade_conflict("--role neofs"));
        }
        Ok(())
    }

    /// Check the actual normalized mode before the watchdog can start. A
    /// regular .acc import or fast sync continues into a live N3 node.
    fn check_autoupgrade(&self, command: Option<&str>) -> clap::error::Result<()> {
        if let Some(other) = command.filter(|&name| name != "run") {
            return Err(autoupgrade_conflict(other));
        }
        self.check_autoupgrade_role(self.role)?;
        if let Some(option) = self.non_daemon_option(false) {
            return Err(autoupgrade_conflict(option));
        }
        Ok(())
    }

    /// Both persistent services and the upgrade watcher require a process
    /// that stays online and can safely start again with the same arguments.
    pub(crate) fn non_daemon_option(&self, allow_neofs: bool) -> Option<&'static str> {
        self.incompatible_operation(allow_neofs, false)
    }

    fn incompatible_operation(
        &self,
        allow_neofs: bool,
        allow_import: bool,
    ) -> Option<&'static str> {
        for (active, option) in [
            (self.devnet_member, "--devnet-member"),
            (self.show_role, "--show-role"),
            (
                !allow_neofs && self.neofs_config.is_some(),
                "--neofs-config",
            ),
            (
                !allow_neofs && self.neofs_binary.is_some(),
                "--neofs-binary",
            ),
            (
                !allow_neofs && self.neofs_wallet_pass_file.is_some(),
                "--neofs-wallet-pass-file",
            ),
            (self.check_storage, "--check-storage"),
            (self.check_all, "--check-all"),
            (self.doctor, "--doctor"),
            (self.init_config.is_some(), "--init-config"),
            (self.decode_id.is_some(), "--decode-id"),
            (self.import_only && !allow_import, "--import-only"),
            // A completed NCSP import cannot run again on the next restart.
            (self.import_ncsp.is_some() && !allow_import, "--import-ncsp"),
            (self.export_acc.is_some(), "--export-acc"),
            (self.export_ncsp.is_some(), "--export-ncsp"),
            (self.backup_dir.is_some(), "--backup-dir"),
            (self.db_stat, "--db-stat"),
            (self.dump_storage.is_some(), "--dump-storage"),
            (self.migrate_engine_from.is_some(), "--migrate-engine-from"),
            // Internal offline flags are also accepted as flat arguments.
            (self.tui_rpc.is_some(), "--tui-rpc"),
            (self.mcp_rpc.is_some(), "--mcp-rpc"),
            (self.verify_audit.is_some(), "--verify-audit"),
            (self.wallet_info_path.is_some(), "--wallet-info-path"),
            (self.verify_backup_dir.is_some(), "--verify-backup-dir"),
            (self.restore_backup_dir.is_some(), "--restore-backup-dir"),
            (self.rebuild_mpt, "--rebuild-mpt"),
            (
                self.prune_history_keep_from.is_some(),
                "--prune-history-keep-from",
            ),
            (self.snap_sync_peer.is_some(), "--snap-sync-peer"),
            (self.snapshot_export_dir.is_some(), "--snapshot-export-dir"),
            (self.snapshot_import_dir.is_some(), "--snapshot-import-dir"),
            (
                self.neofs_snap_container.is_some(),
                "--neofs-snap-container",
            ),
        ] {
            if active {
                return Some(option);
            }
        }
        [
            "NEO_EXIT_AFTER_GENESIS",
            "NEO_REWRITE_PERSIST_VMSTATE",
            "NEO_REWRITE_GAS_EXCEPTION",
            "NEO_LIVE_STOP_HEIGHT",
        ]
        .into_iter()
        .find(|name| (!allow_import || *name != "NEO_LIVE_STOP_HEIGHT") && crate::env::is_set(name))
    }

    /// Retain which arguments were supplied before normalization fills in
    /// defaults. A NeoFS storage node must never silently ignore N3 options.
    pub(crate) fn parse_startup_from(
        args: impl IntoIterator<Item = std::ffi::OsString>,
    ) -> clap::error::Result<Self> {
        Self::parse_for_launch(args, true)
    }

    pub(crate) fn parse_service_args(args: &[String]) -> clap::error::Result<Self> {
        let argv = std::iter::once(std::ffi::OsString::from("neo-node"))
            .chain(args.iter().map(std::ffi::OsString::from));
        Self::parse_for_launch(argv, false)
    }

    fn parse_for_launch(
        args: impl IntoIterator<Item = std::ffi::OsString>,
        inherit_env: bool,
    ) -> clap::error::Result<Self> {
        use clap::{CommandFactory, FromArgMatches, parser::ValueSource};
        fn explicit_only(cmd: clap::Command) -> clap::Command {
            cmd.mut_args(|arg| arg.env(None::<&'static str>))
                .mut_subcommands(explicit_only)
        }
        let args: Vec<_> = args.into_iter().collect();
        let mut command = Self::command();
        // This offline reader accepts no parent options. Even a stale or
        // invalid node environment must not select or block its directory.
        if !inherit_env || args.get(1).is_some_and(|arg| arg == "sync-status") {
            command = explicit_only(command);
        }
        // Maintenance commands can also resolve role-specific storage paths.
        // Keep their inherited flags (including nested db/snapshot actions).
        // Only run/init define local options so we can compare both positions.
        let inherited = command
            .get_arguments()
            .filter(|arg| matches!(arg.get_id().as_str(), "role" | "role_public_key"))
            .cloned()
            .map(|arg| arg.global(true))
            .collect::<Vec<_>>();
        // clap skips propagating a global when the child has the same ID.
        // Keep parsing these flags on either side for the conflict below.
        let devnet_hidden = command
            .get_arguments()
            .filter(|arg| arg.is_global_set())
            .chain(inherited.iter())
            .filter(|arg| !devnet_accepts_parent_arg(arg.get_id().as_str()))
            .cloned()
            .map(|arg| arg.hide(true))
            .collect::<Vec<_>>();
        // Keep the explicit role visible on inspect and stage, with no environment
        // default. Accept the other globals only to diagnose conflicts.
        let receiver_options = command
            .get_arguments()
            .filter(|arg| arg.is_global_set())
            .chain(inherited.iter())
            .cloned()
            .map(|arg| {
                let hidden = !ncsp_accepts_parent_arg(arg.get_id().as_str(), false);
                arg.env(None::<&'static str>).global(false).hide(hidden)
            })
            .collect::<Vec<_>>();
        // Keep explicit conflicts in both argument positions. Only the root
        // and run start an N3 node. In particular, mcp is a client.
        let hidden_node_options = command
            .get_arguments()
            .filter(|arg| {
                matches!(
                    arg.get_id().as_str(),
                    "autoupgrade"
                        | "agent"
                        | "agent_port"
                        | "agent_token_file"
                        | "agent_control_token_file"
                )
            })
            .cloned()
            .map(|arg| arg.hide(true))
            .collect::<Vec<_>>();
        command = command.mut_subcommands(|cmd| match cmd.get_name() {
            "run" => cmd,
            "init" => cmd.args(hidden_node_options.iter().cloned()),
            "devnet" => cmd.args(devnet_hidden.iter().cloned()),
            "sync-status" => cmd.args(receiver_options.iter().cloned().map(|arg| arg.hide(true))),
            // Separate matches let us reject conflicting roles supplied
            // before ncsp, between ncsp and its action, or after the action.
            "ncsp" => {
                let local = || inherited.iter().cloned().map(|a| a.global(false));
                cmd.args(local())
                    .mut_subcommands(|action| {
                        if matches!(action.get_name(), "inspect" | "stage") {
                            action.args(receiver_options.iter().cloned())
                        } else {
                            action.args(local())
                        }
                    })
                    .args(hidden_node_options.iter().cloned())
            }
            _ => cmd
                .args(inherited.iter().cloned())
                .args(hidden_node_options.iter().cloned()),
        });
        let matches = command.try_get_matches_from_mut(args)?;
        check_deployment_arguments(&matches)?;
        if !inherit_env
            && matches
                .subcommand_name()
                .is_some_and(|name| !matches!(name, "run" | "devnet"))
        {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                "service arguments must start a node or devnet\n",
            ));
        }
        if let Some((name @ ("service" | "agent" | "sync-status"), child)) = matches.subcommand() {
            for arg in command.get_arguments() {
                let id = arg.get_id().as_str();
                if matches.value_source(id) == Some(ValueSource::CommandLine)
                    || (child.try_contains_id(id).unwrap_or(false)
                        && child.value_source(id) == Some(ValueSource::CommandLine))
                {
                    return Err(clap::Error::raw(
                        clap::error::ErrorKind::ArgumentConflict,
                        match name {
                            "service" => "place node options after -- in service plan or install\n",
                            "agent" => "agent init accepts provisioning options only\n",
                            _ => {
                                "sync-status accepts only --storage LEDGER_DIR and --json after the command\n"
                            }
                        },
                    ));
                }
            }
        }
        if matches.subcommand_name() == Some("devnet") {
            for arg in command.get_arguments() {
                let id = arg.get_id().as_str();
                if matches.value_source(id) == Some(ValueSource::CommandLine)
                    && !devnet_accepts_parent_arg(id)
                {
                    let name = arg.get_long().unwrap_or(id);
                    return Err(clap::Error::raw(
                        clap::error::ErrorKind::ArgumentConflict,
                        format!(
                            "--{name} cannot be combined with devnet. Use devnet --help for local network options\n"
                        ),
                    ));
                }
            }
        }
        let incompatible = |cmd: &clap::Command, matches: &clap::ArgMatches| {
            cmd.get_arguments().find_map(|arg| {
                let id = arg.get_id().as_str();
                if matches!(
                    id,
                    "config"
                        | "role"
                        | "show_role"
                        | "neofs_config"
                        | "neofs_binary"
                        | "neofs_wallet_pass_file"
                        | "check_config"
                        | "check_all"
                        | "web"
                        | "agent"
                        | "agent_port"
                        | "agent_token_file"
                        | "agent_control_token_file"
                        | "admin_port"
                        | "admin_bind"
                        | "admin_token"
                        | "admin_token_file"
                        | "admin_trusted_proxy"
                        | "admin_public_origin"
                        | "admin_policy_file"
                ) || !matches!(
                    matches.value_source(id),
                    Some(ValueSource::CommandLine | ValueSource::EnvVariable)
                ) {
                    return None;
                }
                Some(format!("--{}", arg.get_long().unwrap_or(id)))
            })
        };
        let mut cli = Self::from_arg_matches(&matches)?;
        cli.n3_only_option = incompatible(&command, &matches).or_else(|| {
            let (name, child) = matches.subcommand()?;
            if name != "run" {
                return Some(name.to_owned());
            }
            incompatible(command.find_subcommand(name)?, child)
        });
        #[cfg(all(feature = "mcp", feature = "admin"))]
        if cli.agent
            && matches
                .subcommand_name()
                .is_some_and(|name| !matches!(name, "run" | "devnet"))
        {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                "--agent is a node listener. Connect with neo-node mcp --agent-url URL --token-file PATH\n",
            ));
        }
        let parent_export = cli.export_ncsp.is_some();
        cli.normalize_subcommand();
        if let Some(action) = cli.ncsp_command.as_mut() {
            normalize_ncsp_target(&command, &matches, action)?;
            if matches!(
                action,
                super::NcspCommand::Stage(_) | super::NcspCommand::Inspect { .. }
            ) {
                // Receiver commands already checked all explicit node options.
                // Their remaining requirements can come from the receiver TOML.
                return Ok(cli);
            }
        }
        if (cli.ncsp_package_sha256.is_some() || cli.ncsp_policy.is_some())
            && (cli.list_roles
                || cli.incompatible_operation(false, true).is_some()
                || matches
                    .subcommand_name()
                    .is_some_and(|name| !matches!(name, "run" | "import-ncsp")))
        {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                "--ncsp-package-sha256 and --ncsp-policy cannot be combined with this operation\n",
            ));
        }
        // Clap checks conflicts within each command. Check both positions
        // before a subcommand can silently replace the operator's package mode.
        if cli.import_ncsp.is_some() && cli.import_acc.is_some() {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                "--import-ncsp cannot be combined with --import-acc\n",
            ));
        }
        if cli.trust_ncsp_indexes
            && (cli.export_ncsp.is_some()
                || matches
                    .subcommand_name()
                    .is_some_and(|name| !matches!(name, "run" | "import-ncsp")))
        {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                "--trust-ncsp-indexes cannot be combined with this operation\n",
            ));
        }
        if cli.export_ncsp_indexes
            && (cli.import_ncsp.is_some()
                || cli.import_acc.is_some()
                || (parent_export && matches.subcommand_name().is_some_and(|name| name != "run")))
        {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                "indexed NCSP export cannot be combined with an import or another command\n",
            ));
        }
        if let Some(action) = cli.upgrade_command.as_mut() {
            normalize_upgrade_paths(&matches, action)?;
        }
        if cli.autoupgrade {
            cli.check_autoupgrade(matches.subcommand_name())?;
            cli.supervise = true;
        }
        // A preflight may reuse all of the live node's arguments. Validate
        // them once without starting a watchdog, even for --supervise alone.
        if cli.check_config {
            cli.supervise = false;
        }
        Ok(cli)
    }

    /// Maps optional [`NodeCommand`] subcommands onto the flat CLI fields so
    /// subcommands and legacy top-level flags share one exact execution path.
    pub(crate) fn normalize_subcommand(&mut self) {
        let Some(command) = self.command.take() else {
            return;
        };
        match command {
            #[cfg(all(feature = "mcp", feature = "admin"))]
            NodeCommand::Agent { action } => self.agent_command = Some(action),
            NodeCommand::Service { action } => self.service_command = Some(action),
            NodeCommand::SyncStatus { ledger_dir, json } => {
                self.sync_status = Some((ledger_dir, json));
            }
            NodeCommand::Devnet(args) => self.devnet = Some(args),
            NodeCommand::Run {
                role,
                role_public_key,
                network,
                network_magic,
                config,
                storage,
                backend,
                trust_ncsp_indexes,
                ncsp_package_sha256,
                ncsp_policy,
                trusted_state_root,
                health_port,
                health_max_header_lag,
                health_min_peers,
                health_max_block_age_secs,
                shutdown_drain_secs,
                supervise,
                upgrade_dir,
                rpc_user,
                rpc_pass_file,
                rpc_allowed_ips,
                rpc_hardened,
                rpc_exchange,
                check_config,
            } => {
                self.role = role.or(self.role);
                self.trust_ncsp_indexes |= trust_ncsp_indexes;
                self.ncsp_package_sha256 = ncsp_package_sha256.or(self.ncsp_package_sha256);
                self.ncsp_policy = ncsp_policy.or(self.ncsp_policy.take());
                self.trusted_state_root = trusted_state_root.or(self.trusted_state_root.take());
                if role_public_key.is_some() {
                    self.role_public_key = role_public_key;
                }
                self.network_magic = network_magic.or(self.network_magic);
                if network.is_some() {
                    self.network = network;
                }
                if config.is_some() {
                    self.config = config;
                }
                if storage.is_some() {
                    self.storage = storage;
                }
                if backend.is_some() {
                    self.backend = backend;
                }
                if health_port.is_some() {
                    self.health_port = health_port;
                }
                if health_max_header_lag.is_some() {
                    self.health_max_header_lag = health_max_header_lag;
                }
                if health_min_peers.is_some() {
                    self.health_min_peers = health_min_peers;
                }
                if health_max_block_age_secs.is_some() {
                    self.health_max_block_age_secs = health_max_block_age_secs;
                }
                if let Some(secs) = shutdown_drain_secs {
                    self.shutdown_drain_secs = secs;
                }
                self.supervise |= supervise;
                if upgrade_dir.is_some() {
                    self.upgrade_dir = upgrade_dir;
                }
                if rpc_user.is_some() {
                    self.rpc_user = rpc_user;
                }
                if rpc_pass_file.is_some() {
                    self.rpc_pass_file = rpc_pass_file;
                }
                if !rpc_allowed_ips.is_empty() {
                    self.rpc_allowed_ips = rpc_allowed_ips;
                }
                if rpc_hardened {
                    self.rpc_hardened = true;
                }
                if rpc_exchange {
                    self.rpc_exchange = true;
                }
                if check_config {
                    self.check_config = true;
                }
            }
            NodeCommand::Init { role, output } => {
                self.init_config = Some(role.or(self.role.take()).unwrap_or_default());
                self.init_output = output;
            }
            NodeCommand::Roles => self.list_roles = true,
            NodeCommand::Doctor { repair } => {
                self.doctor = true;
                self.doctor_repair = repair;
            }
            NodeCommand::DecodeId { id } => self.decode_id = Some(id),
            NodeCommand::ExportAcc { output, range } => {
                self.export_acc = Some(output);
                self.export_range = Some(range);
            }
            NodeCommand::ExportNcsp {
                output,
                indexes,
                range,
                traceable_window,
                cutoff_storage,
                tokens_storage,
                zstd_level,
            } => {
                self.export_ncsp = Some(output);
                self.export_ncsp_indexes |= indexes;
                self.export_ncsp_range = range;
                self.export_ncsp_traceable_window = traceable_window;
                self.export_ncsp_cutoff_storage = cutoff_storage;
                self.export_ncsp_tokens_storage = tokens_storage;
                self.export_ncsp_zstd_level = zstd_level;
            }
            NodeCommand::ImportNcsp {
                input,
                trust_indexes,
                ncsp_package_sha256,
                ncsp_policy,
                trusted_state_root,
            } => {
                self.import_ncsp = Some(input);
                self.trust_ncsp_indexes |= trust_indexes;
                self.ncsp_package_sha256 = ncsp_package_sha256.or(self.ncsp_package_sha256);
                self.ncsp_policy = ncsp_policy.or(self.ncsp_policy.take());
                self.trusted_state_root = trusted_state_root.or(self.trusted_state_root.take());
            }
            NodeCommand::Ncsp { action } => {
                self.ncsp_command = Some(action);
            }
            NodeCommand::DumpStorage {
                output,
                format,
                contract,
            } => {
                self.dump_storage = Some(output);
                self.dump_format = format;
                self.dump_contract = contract;
            }
            NodeCommand::MigrateEngine { from, to } => {
                self.migrate_engine_from = Some(from);
                self.migrate_engine_to = Some(to);
            }
            NodeCommand::Tui {
                rpc,
                interval_ms,
                once,
            }
            | NodeCommand::Attach {
                rpc,
                interval_ms,
                once,
            } => {
                self.tui_rpc = Some(rpc);
                self.tui_interval_ms = interval_ms;
                self.tui_once = once;
            }
            NodeCommand::Mcp {
                rpc,
                agent_url,
                token_file,
            } => {
                if let Some(connection) = agent_url.zip(token_file) {
                    self.mcp_agent = Some(connection);
                } else {
                    self.mcp_rpc = Some(rpc);
                }
            }
            NodeCommand::Db { action } => match action {
                DbCommand::ExportAcc { output, range } => {
                    self.export_acc = Some(output);
                    self.export_range = Some(range);
                }
                DbCommand::ExportNcsp {
                    output,
                    indexes,
                    range,
                    traceable_window,
                    cutoff_storage,
                    tokens_storage,
                    zstd_level,
                } => {
                    self.export_ncsp = Some(output);
                    self.export_ncsp_indexes |= indexes;
                    self.export_ncsp_range = range;
                    self.export_ncsp_traceable_window = traceable_window;
                    self.export_ncsp_cutoff_storage = cutoff_storage;
                    self.export_ncsp_tokens_storage = tokens_storage;
                    self.export_ncsp_zstd_level = zstd_level;
                }
                DbCommand::DumpStorage {
                    output,
                    format,
                    contract,
                } => {
                    self.dump_storage = Some(output);
                    self.dump_format = format;
                    self.dump_contract = contract;
                }
                DbCommand::MigrateEngine { from, to } => {
                    self.migrate_engine_from = Some(from);
                    self.migrate_engine_to = Some(to);
                }
                DbCommand::RebuildMpt {
                    storage,
                    backend,
                    height,
                    full_state,
                } => {
                    self.rebuild_mpt = true;
                    self.storage = Some(storage);
                    self.backend = Some(backend);
                    self.rebuild_mpt_height = height;
                    self.rebuild_mpt_full_state = full_state;
                }
                DbCommand::PruneHistory {
                    storage,
                    keep_from_height,
                } => {
                    self.storage = Some(storage);
                    self.backend = Some("mdbx".to_string());
                    self.prune_history_keep_from = Some(keep_from_height);
                }
                DbCommand::Backup { target } => {
                    self.backup_dir = Some(target);
                }
                DbCommand::VerifyBackup { backup_dir } => {
                    self.verify_backup_dir = Some(backup_dir);
                }
                DbCommand::Restore {
                    backup_dir,
                    to,
                    dry_run,
                } => {
                    self.restore_backup_dir = Some(backup_dir);
                    self.restore_backup_to = to;
                    self.restore_backup_dry_run = dry_run;
                }
            },
            NodeCommand::Snapshot { action } => match action {
                SnapshotCommand::Export {
                    storage,
                    out,
                    network_magic,
                    root_index,
                    root,
                    chunk_size,
                } => {
                    self.storage = Some(storage);
                    self.snapshot_export_dir = Some(out);
                    self.snapshot_network_magic = network_magic;
                    self.snapshot_root_index = Some(root_index);
                    self.snapshot_root_hash = Some(root);
                    self.snap_sync_chunk_size = chunk_size;
                }
                SnapshotCommand::Import {
                    input,
                    storage,
                    backend,
                    network_magic,
                    root_index,
                    root,
                } => {
                    self.snapshot_import_dir = Some(input);
                    self.storage = Some(storage);
                    self.backend = Some(backend);
                    self.snapshot_network_magic = network_magic;
                    self.snapshot_root_index = Some(root_index);
                    self.snapshot_root_hash = Some(root);
                }
                SnapshotCommand::SnapSync {
                    peer,
                    root,
                    storage,
                    backend,
                    chunk_size,
                } => {
                    self.snap_sync_peer = Some(peer);
                    self.snap_sync_root = Some(root);
                    self.storage = Some(storage);
                    self.backend = Some(backend);
                    self.snap_sync_chunk_size = chunk_size;
                }
                SnapshotCommand::NeofsSync {
                    container,
                    address,
                    storage,
                    backend,
                    network_magic,
                    root_index,
                    root,
                    workers,
                } => {
                    self.neofs_snap_container = Some(container);
                    self.neofs_snap_addresses = address;
                    self.storage = Some(storage);
                    self.backend = Some(backend);
                    self.snapshot_network_magic = network_magic;
                    self.snapshot_root_index = Some(root_index);
                    self.snapshot_root_hash = Some(root);
                    self.neofs_snap_workers = workers;
                }
            },
            NodeCommand::VerifyAudit { path } => {
                self.verify_audit = Some(path);
            }
            NodeCommand::Wallet { action } => match action {
                WalletCommand::Info {
                    path,
                    password_file,
                } => {
                    self.wallet_info_path = Some(path);
                    if password_file.is_some() {
                        self.wallet_password_file = password_file;
                    }
                }
            },
            NodeCommand::RebuildMpt {
                storage,
                backend,
                height,
                full_state,
            } => {
                self.rebuild_mpt = true;
                self.storage = Some(storage);
                self.backend = Some(backend);
                self.rebuild_mpt_height = height;
                self.rebuild_mpt_full_state = full_state;
            }
            NodeCommand::SnapSync {
                peer,
                root,
                storage,
                backend,
                chunk_size,
            } => {
                self.snap_sync_peer = Some(peer);
                self.snap_sync_root = Some(root);
                self.storage = Some(storage);
                self.backend = Some(backend);
                self.snap_sync_chunk_size = chunk_size;
            }
            NodeCommand::PruneHistory {
                storage,
                keep_from_height,
            } => {
                self.storage = Some(storage);
                self.backend = Some("mdbx".to_string());
                self.prune_history_keep_from = Some(keep_from_height);
            }
            NodeCommand::SnapshotExport {
                storage,
                out,
                network_magic,
                root_index,
                root,
                chunk_size,
            } => {
                self.storage = Some(storage);
                self.snapshot_export_dir = Some(out);
                self.snapshot_network_magic = network_magic;
                self.snapshot_root_index = Some(root_index);
                self.snapshot_root_hash = Some(root);
                self.snap_sync_chunk_size = chunk_size;
            }
            NodeCommand::SnapshotImport {
                input,
                storage,
                backend,
                network_magic,
                root_index,
                root,
            } => {
                self.snapshot_import_dir = Some(input);
                self.storage = Some(storage);
                self.backend = Some(backend);
                self.snapshot_network_magic = network_magic;
                self.snapshot_root_index = Some(root_index);
                self.snapshot_root_hash = Some(root);
            }
            NodeCommand::NeofsSnapSync {
                container,
                address,
                storage,
                backend,
                network_magic,
                root_index,
                root,
                workers,
            } => {
                self.neofs_snap_container = Some(container);
                self.neofs_snap_addresses = address;
                self.storage = Some(storage);
                self.backend = Some(backend);
                self.snapshot_network_magic = network_magic;
                self.snapshot_root_index = Some(root_index);
                self.snapshot_root_hash = Some(root);
                self.neofs_snap_workers = workers;
            }
            NodeCommand::Upgrade { action } => {
                self.upgrade_command = Some(action);
            }
        }
    }
}
