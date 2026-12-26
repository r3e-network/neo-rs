//! Maps optional subcommands onto the flat CLI fields.

use super::args::NodeCli;
use super::commands::{DbCommand, NodeCommand, SnapshotCommand, WalletCommand};

impl NodeCli {
    /// Maps optional [`NodeCommand`] subcommands onto the flat CLI fields so
    /// subcommands and legacy top-level flags share one exact execution path.
    pub(crate) fn normalize_subcommand(&mut self) {
        let Some(command) = self.command.take() else {
            return;
        };
        match command {
            NodeCommand::Run {
                network,
                config,
                storage,
                backend,
                health_port,
                health_max_header_lag,
                health_min_peers,
                health_max_block_age_secs,
                shutdown_drain_secs,
                upgrade_dir,
                rpc_user,
                rpc_pass_file,
                rpc_allowed_ips,
                rpc_hardened,
                rpc_exchange,
                check_config,
            } => {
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
                self.init_config = Some(role);
                self.init_output = output;
            }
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
                range,
                traceable_window,
                cutoff_storage,
                tokens_storage,
                zstd_level,
            } => {
                self.export_ncsp = Some(output);
                self.export_ncsp_range = range;
                self.export_ncsp_traceable_window = traceable_window;
                self.export_ncsp_cutoff_storage = cutoff_storage;
                self.export_ncsp_tokens_storage = tokens_storage;
                self.export_ncsp_zstd_level = zstd_level;
            }
            NodeCommand::ImportNcsp { input } => {
                self.import_ncsp = Some(input);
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
            NodeCommand::Mcp { rpc } => {
                self.mcp_rpc = Some(rpc);
            }
            NodeCommand::Db { action } => match action {
                DbCommand::ExportAcc { output, range } => {
                    self.export_acc = Some(output);
                    self.export_range = Some(range);
                }
                DbCommand::ExportNcsp {
                    output,
                    range,
                    traceable_window,
                    cutoff_storage,
                    tokens_storage,
                    zstd_level,
                } => {
                    self.export_ncsp = Some(output);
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
