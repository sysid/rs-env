//! rsenv: Unified development environment manager
//!
//! Consolidates hierarchical environment variables (rsenv), file guarding (confguard),
//! and file swapping (rplc) into a single tool.

use std::io;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{CommandFactory, Parser};
use tracing_subscriber::EnvFilter;

use colored::Colorize;
use rsenv::application::envrc::update_vars_section;
use rsenv::application::services::{
    AttachItem, CommitOptions, DecryptOutcome, DecryptReport, EnvironmentService, GitignoreDiff,
    GitignoreService, ProjectCommit, SkipReason, SopsService, SwapService, VaultCommitService,
    VaultLinkState, VaultListing, VaultService, WorktreeService,
};
use rsenv::application::worktree::{borrowers, Borrower, Checkout};
use rsenv::cli::args::{
    Cli, Commands, ConfigCommands, EnvCommands, GuardCommands, HookCommands, SopsCommands,
    SwapCommands, VaultCommands, WorktreeCommands,
};
use rsenv::cli::editor::is_vim_family;
use rsenv::cli::hook::{pre_commit_hook, HookScope};
use rsenv::cli::output;
use rsenv::config::{global_config_dir, global_config_path, vault_config_path, Settings};
use rsenv::domain::{shell_quote, TreeBuilder, TreeNodeConvert};
use rsenv::exitcode;
use rsenv::infrastructure::traits::RealCommandRunner;
use rsenv::infrastructure::traits::{
    Editor, EnvironmentEditor, RealFileSystem, SelectionItem, Selector, SkimSelector,
};

fn main() -> ExitCode {
    let cli = Cli::parse();

    // Initialize logging - use DEBUG level if verbose flag is set
    let filter = if cli.verbose {
        EnvFilter::new("rsenv=debug")
    } else {
        EnvFilter::from_default_env()
    };
    tracing_subscriber::fmt().with_env_filter(filter).init();

    match run(cli) {
        Ok(()) => ExitCode::from(exitcode::OK as u8),
        Err(e) => {
            output::error(&e);
            ExitCode::from(e.exit_code() as u8)
        }
    }
}

fn run(cli: Cli) -> rsenv::cli::CliResult<()> {
    // Determine project directory
    // Clone for swap commands which need to distinguish "not provided" from "provided"
    let cli_project_dir = cli.project_dir.clone();
    let project_dir = cli.project_dir.or_else(|| std::env::current_dir().ok());

    // Two-phase config loading:
    // 1. Discover vault from project's .envrc symlink (no Settings needed)
    // 2. Load settings with vault path for local config
    let fs = Arc::new(RealFileSystem);
    let vault_path = project_dir
        .as_deref()
        .and_then(|p| VaultService::discover_vault_path(fs.as_ref(), p).ok())
        .flatten();
    // Local config is vault config: a .rsenv.toml in a plain working directory is
    // never read, so results do not depend on the directory rsenv is run from.
    let settings = Settings::load(vault_path.as_deref()).map_err(|e| {
        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
    })?;

    match cli.command {
        Some(Commands::Config { command }) => handle_config(command, &settings, project_dir),
        Some(Commands::Env { command }) => handle_env(command, project_dir, vault_path, &settings),
        Some(Commands::Guard { command }) => handle_guard(command, project_dir, &settings),
        Some(Commands::Hook { command }) => handle_hook(command, &settings),
        Some(Commands::Info { check }) => handle_info(project_dir, &settings, check),
        Some(Commands::Worktree { command }) => handle_worktree(command, project_dir, &settings),
        Some(Commands::Sops { command }) => handle_sops(command, vault_path, &settings),
        Some(Commands::Vault { command }) => handle_vault(command, project_dir, &settings),
        Some(Commands::Swap { command }) => {
            // Pass cli_project_dir directly so vault-wide commands can distinguish
            // between "not provided" (use settings.vault_base_dir) vs "provided" (override)
            handle_swap(command, cli_project_dir, &settings)
        }
        Some(Commands::Completion { shell }) => {
            generate_completions(shell);
            Ok(())
        }
        None => {
            // No command: show help
            Cli::command().print_help().ok();
            println!();
            Ok(())
        }
    }
}

/// Refuse the tree commands on a hierarchy that is not a tree - and say where.
///
/// `env tree`, `branches`, `leaves` and `tree-edit` render a parent chain, so a file with
/// several parents has no place in them. The offending `# rsenv:` lines are the only
/// thing the user can act on, so name each one instead of stating the conclusion.
fn require_tree(service: &EnvironmentService, dir: &std::path::Path) -> rsenv::cli::CliResult<()> {
    const SHOWN: usize = 10;

    let offenders = service.multi_parent_files(dir).map_err(|e| {
        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
    })?;

    if offenders.is_empty() {
        return Ok(());
    }

    let mut message = format!(
        "tree commands need one parent per file, but {} file(s) under {} declare several:",
        offenders.len(),
        dir.display()
    );
    for offender in offenders.iter().take(SHOWN) {
        message.push_str(&format!(
            "\n  {}: {}",
            offender.file.display(),
            offender.parents.join(", ")
        ));
    }
    if offenders.len() > SHOWN {
        message.push_str(&format!("\n  ... and {} more", offenders.len() - SHOWN));
    }
    message.push_str(
        "\nEdit those `# rsenv:` lines down to a single parent, or use the commands that \
         handle a DAG: `rsenv env build`, `rsenv env files`.",
    );

    Err(rsenv::cli::CliError::Usage(message))
}

/// The editor for the vim-driven env commands: `settings.editor`, which already
/// resolves config file over `$EDITOR`.
///
/// `edit-leaf` and `tree-edit` pass vim-only flags (`flag`), so anything else would
/// read the flag as a filename. Refuse with an actionable message instead.
fn vim_family_editor(settings: &Settings, flag: &str) -> rsenv::cli::CliResult<String> {
    let editor = settings.editor.clone();
    if !is_vim_family(&editor) {
        return Err(rsenv::cli::CliError::Usage(format!(
            "editor '{editor}' cannot run this command: it is driven with vim's {flag}.\n  \
             Set a vim-family editor (vim, nvim) in $EDITOR or in rsenv.toml \
             (see: rsenv config path)."
        )));
    }
    Ok(editor)
}

fn handle_env(
    command: EnvCommands,
    project_dir: Option<std::path::PathBuf>,
    vault_path: Option<std::path::PathBuf>,
    settings: &Settings,
) -> rsenv::cli::CliResult<()> {
    let fs = Arc::new(RealFileSystem);
    let service = EnvironmentService::new(fs);

    match command {
        EnvCommands::Build { file } => {
            let result = service.build(&file).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;

            // Output as shell-sourceable format
            for (key, value) in &result.variables {
                let literal = result.literal_keys.contains(key);
                println!("export {}={}", key, shell_quote(value, literal));
            }
            Ok(())
        }
        EnvCommands::Envrc { file, envrc } => {
            let fs: Arc<dyn rsenv::infrastructure::traits::FileSystem> = Arc::new(RealFileSystem);
            let envrc_path = envrc.unwrap_or_else(|| std::path::PathBuf::from(".envrc"));
            // In an attached worktree `.envrc` links to main's vault `dot.envrc`: writing
            // through it switches main and every worktree. A worktree's own plain file
            // is its own business.
            if envrc_path.is_symlink() {
                require_main_checkout(&guard_file_dir(&envrc_path), |m| {
                    rerun_guard_in(m, &format!("env envrc {}", file.display()))
                })?;
            }
            let output = service.build(&file).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;

            let mut exports = String::new();
            for (k, v) in &output.variables {
                let literal = output.literal_keys.contains(k);
                exports.push_str(&format!("export {}={}\n", k, shell_quote(v, literal)));
            }

            update_vars_section(&fs, &envrc_path, &exports).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;
            output::action("Updated", &envrc_path.display());
            Ok(())
        }
        EnvCommands::Files { file } => {
            let files = service.get_files(&file).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;
            for f in files {
                println!("{}", f.display());
            }
            Ok(())
        }
        EnvCommands::Tree { dir } => {
            let search_dir = dir
                .or(project_dir)
                .unwrap_or_else(|| std::env::current_dir().unwrap());

            require_tree(&service, &search_dir)?;

            let mut builder = TreeBuilder::new();
            let trees = builder.build_from_directory(&search_dir).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                    rsenv::application::ApplicationError::Domain(e),
                ))
            })?;

            output::header(&format!("Found {} trees:", trees.len()));
            println!();
            for tree in &trees {
                println!("{}", tree.to_tree_string());
            }
            Ok(())
        }
        EnvCommands::Link { files } => {
            if files.len() < 2 {
                return Err(rsenv::cli::CliError::Usage(
                    "Link requires at least 2 files".to_string(),
                ));
            }
            service.link_chain(&files).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;
            let chain: Vec<_> = files.iter().map(|p| p.display().to_string()).collect();
            output::action("Linked", &chain.join(" <- "));
            Ok(())
        }
        EnvCommands::Unlink { file } => {
            service.unlink(&file).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;
            output::action("Unlinked", &file.display());
            Ok(())
        }
        EnvCommands::Init { clear } => {
            let vault_dir = vault_path.ok_or_else(|| {
                rsenv::cli::CliError::Usage("No vault found. Run 'rsenv vault init' first.".into())
            })?;
            let envs_dir = vault_dir.join("envs");

            let (swept, created) = service.init_files(&envs_dir, clear).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;

            if swept > 0 {
                let label = if clear { "Removed" } else { "Backed up" };
                output::action(label, &format!("{} files", swept));
            }
            output::action(
                "Initialized",
                &format!("{} env files in {}", created, envs_dir.display()),
            );
            Ok(())
        }
        EnvCommands::Select { dir } => {
            let search_dir = dir
                .or(project_dir)
                .unwrap_or_else(|| std::env::current_dir().unwrap());

            let hierarchy = service.get_hierarchy(&search_dir).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;

            if hierarchy.files.is_empty() {
                output::info(&format!("No .env files found in {}", search_dir.display()));
                return Ok(());
            }

            // Build selection items
            let items: Vec<SelectionItem> = hierarchy
                .files
                .iter()
                .map(|f| SelectionItem {
                    display: f
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| f.path.to_string_lossy().to_string()),
                    value: f.path.to_string_lossy().to_string(),
                })
                .collect();

            // Present selector
            let selector = SkimSelector;
            let selected = selector
                .select_one(&items, "Select environment: ")
                .map_err(|e| rsenv::cli::CliError::Usage(format!("selection failed: {e}")))?;

            match selected {
                Some(item) => {
                    // Build the selected environment
                    let result = service
                        .build(&std::path::PathBuf::from(&item.value))
                        .map_err(|e| {
                            rsenv::cli::CliError::Infra(
                                rsenv::infrastructure::InfraError::Application(e),
                            )
                        })?;

                    // Output as shell-sourceable format
                    for (key, value) in &result.variables {
                        let literal = result.literal_keys.contains(key);
                        println!("export {}={}", key, shell_quote(value, literal));
                    }
                }
                None => {
                    // User cancelled
                    output::info(&"Selection cancelled");
                }
            }
            Ok(())
        }
        EnvCommands::Edit { dir } => {
            let search_dir = dir
                .or(project_dir)
                .unwrap_or_else(|| std::env::current_dir().unwrap());

            let hierarchy = service.get_hierarchy(&search_dir).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;

            if hierarchy.files.is_empty() {
                output::info(&format!("No .env files found in {}", search_dir.display()));
                return Ok(());
            }

            // Build selection items
            let items: Vec<SelectionItem> = hierarchy
                .files
                .iter()
                .map(|f| SelectionItem {
                    display: f
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| f.path.to_string_lossy().to_string()),
                    value: f.path.to_string_lossy().to_string(),
                })
                .collect();

            // Present selector
            let selector = SkimSelector;
            let selected = selector
                .select_one(&items, "Edit environment: ")
                .map_err(|e| rsenv::cli::CliError::Usage(format!("selection failed: {e}")))?;

            match selected {
                Some(item) => {
                    // Open in editor
                    let editor = EnvironmentEditor::new(settings.editor.as_str());
                    let path = std::path::PathBuf::from(&item.value);
                    editor.open(&path).map_err(|e| {
                        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::io(
                            format!("open editor for {}", path.display()),
                            e,
                        ))
                    })?;
                    output::action("Edited", &item.display);
                }
                None => {
                    output::info(&"Selection cancelled");
                }
            }
            Ok(())
        }
        EnvCommands::Branches { dir } => {
            let dir = dir
                .or(project_dir)
                .unwrap_or_else(|| std::env::current_dir().unwrap());

            require_tree(&service, &dir)?;

            let mut builder = TreeBuilder::new();
            let trees = builder.build_from_directory(&dir).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                    rsenv::application::ApplicationError::Domain(e),
                ))
            })?;

            output::header(&format!("Found {} trees:", trees.len()));
            for tree in &trees {
                if let Some(root_idx) = tree.root() {
                    if let Some(root_node) = tree.get_node(root_idx) {
                        output::detail(&format!(
                            "Tree Root: {}",
                            root_node.data.file_path.display()
                        ));
                    }
                }
            }
            Ok(())
        }
        EnvCommands::EditLeaf { file } => {
            let files = service.get_files(&file).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;

            if files.is_empty() {
                output::info(&"No files in hierarchy");
                return Ok(());
            }

            // Open all files in editor with -O (vertical split)
            let editor_cmd = vim_family_editor(settings, "-O")?;
            let file_args: Vec<String> = files
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect();

            std::process::Command::new(&editor_cmd)
                .arg("-O")
                .args(&file_args)
                .status()
                .map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::io(
                        format!("open editor {}", editor_cmd),
                        e,
                    ))
                })?;

            output::action("Edited", &format!("{} files", files.len()));
            Ok(())
        }
        EnvCommands::TreeEdit { dir } => {
            // Resolved up front: refusing after building the tree and a temp file would
            // leave the user staring at half-done work.
            let editor_cmd = vim_family_editor(settings, "-S")?;

            let dir = dir
                .or(project_dir)
                .unwrap_or_else(|| std::env::current_dir().unwrap());

            require_tree(&service, &dir)?;

            let mut builder = TreeBuilder::new();
            let trees = builder.build_from_directory(&dir).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                    rsenv::application::ApplicationError::Domain(e),
                ))
            })?;

            // Collect branches: for each leaf, get the parent chain (leaf → root)
            let mut branches: Vec<Vec<std::path::PathBuf>> = Vec::new();
            for tree in &trees {
                for leaf in tree.leaf_nodes() {
                    let leaf_path = std::path::Path::new(&leaf);
                    if let Ok(files) = service.get_files(leaf_path) {
                        if !files.is_empty() {
                            branches.push(files);
                        }
                    }
                }
            }

            if branches.is_empty() {
                output::info(&"No environment files found");
                return Ok(());
            }

            output::header(&format!("Editing {} branches...", branches.len()));

            // Generate vimscript for grid layout
            let vimscript = create_vimscript(&branches);

            // Write vimscript to temp file
            use std::io::Write;
            let mut tmpfile = tempfile::NamedTempFile::new().map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::io(
                    "create temp file".to_string(),
                    e,
                ))
            })?;
            tmpfile.write_all(vimscript.as_bytes()).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::io(
                    "write vimscript".to_string(),
                    e,
                ))
            })?;

            // Run the editor with -S to source the script
            let status = std::process::Command::new(&editor_cmd)
                .arg("-S")
                .arg(tmpfile.path())
                .status()
                .map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::io(
                        format!("run {editor_cmd}"),
                        e,
                    ))
                })?;

            output::info(&format!("{editor_cmd}: {status}"));
            Ok(())
        }
        EnvCommands::Leaves { dir } => {
            let dir = dir
                .or(project_dir)
                .unwrap_or_else(|| std::env::current_dir().unwrap());

            require_tree(&service, &dir)?;

            let mut builder = TreeBuilder::new();
            let trees = builder.build_from_directory(&dir).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                    rsenv::application::ApplicationError::Domain(e),
                ))
            })?;

            for tree in &trees {
                for leaf in tree.leaf_nodes() {
                    println!("{}", leaf);
                }
            }
            Ok(())
        }
    }
}

fn handle_config(
    command: ConfigCommands,
    settings: &Settings,
    project_dir: Option<std::path::PathBuf>,
) -> rsenv::cli::CliResult<()> {
    match command {
        ConfigCommands::Show => {
            let toml = settings.to_toml().map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;
            println!("{toml}");
            Ok(())
        }
        ConfigCommands::Init { global } => {
            let template = Settings::template();

            if global {
                // Create global config
                if let Some(dir) = global_config_dir() {
                    std::fs::create_dir_all(&dir).map_err(|e| {
                        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::io(
                            format!("create config dir: {}", dir.display()),
                            e,
                        ))
                    })?;

                    let path = dir.join("rsenv.toml");
                    if path.exists() {
                        return Err(rsenv::cli::CliError::Usage(format!(
                            "config already exists: {}",
                            path.display()
                        )));
                    }

                    std::fs::write(&path, &template).map_err(|e| {
                        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::io(
                            format!("write config: {}", path.display()),
                            e,
                        ))
                    })?;

                    output::action("Created", &path.display());
                } else {
                    return Err(rsenv::cli::CliError::Usage(
                        "cannot determine config directory".into(),
                    ));
                }
            } else {
                let current_dir = project_dir.unwrap_or_else(|| std::env::current_dir().unwrap());

                let fs = Arc::new(RealFileSystem);
                let vault_path = VaultService::discover_vault_path(fs.as_ref(), &current_dir)
                    .map_err(|e| {
                        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                            e,
                        ))
                    })?;

                // Local config only exists in a vault; a .rsenv.toml anywhere else is never read.
                let target_dir = vault_path.ok_or_else(|| {
                    rsenv::cli::CliError::Usage(
                        "No vault found. Run 'rsenv vault init' first, or use --global.".into(),
                    )
                })?;
                let path = vault_config_path(&target_dir);

                if path.exists() {
                    return Err(rsenv::cli::CliError::Usage(format!(
                        "config already exists: {}",
                        path.display()
                    )));
                }

                std::fs::write(&path, &template).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::io(
                        format!("write config: {}", path.display()),
                        e,
                    ))
                })?;

                output::action("Created", &path.display());
            }
            Ok(())
        }
        ConfigCommands::Path => {
            match global_config_path() {
                Some(path) => output::info(&format!("Global config: {}", path.display())),
                None => output::info(&"Global config: (no home directory found)"),
            }

            let current_dir = project_dir.unwrap_or_else(|| std::env::current_dir().unwrap());
            let fs = Arc::new(RealFileSystem);

            match VaultService::discover_vault_path(fs.as_ref(), &current_dir) {
                Ok(Some(vault_dir)) => {
                    output::info(&format!(
                        "Local config:  {}",
                        vault_config_path(&vault_dir).display()
                    ));
                }
                _ => {
                    output::info(&"Local config:  (project not initialized)");
                }
            }
            Ok(())
        }
        ConfigCommands::Edit { global } => {
            let fs = Arc::new(RealFileSystem);
            let template = Settings::template();

            // 1. Determine config path
            let (config_path, vault_dir) = if global {
                let path = global_config_path().ok_or_else(|| {
                    rsenv::cli::CliError::Usage("cannot determine global config directory".into())
                })?;
                (path, None)
            } else {
                // Vault-local config requires vault context
                let current_dir = project_dir
                    .clone()
                    .unwrap_or_else(|| std::env::current_dir().unwrap());
                let vault_path = VaultService::discover_vault_path(fs.as_ref(), &current_dir)
                    .map_err(|e| {
                        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                            e,
                        ))
                    })?
                    .ok_or_else(|| {
                        rsenv::cli::CliError::Usage(
                            "not in a vault-initialized project (use --global for global config)"
                                .into(),
                        )
                    })?;
                let path = vault_config_path(&vault_path);
                (path, Some(vault_path))
            };

            // 2. Track if config existed before
            let existed_before = config_path.exists();

            // 3. Create with template if doesn't exist
            if !existed_before {
                if let Some(parent) = config_path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::io(
                            format!("create config dir: {}", parent.display()),
                            e,
                        ))
                    })?;
                }
                std::fs::write(&config_path, &template).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::io(
                        format!("write config template: {}", config_path.display()),
                        e,
                    ))
                })?;
            }

            // 4. Open in editor
            let editor = EnvironmentEditor::new(settings.editor.as_str());
            editor.open(&config_path).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::io(
                    format!("open editor for {}", config_path.display()),
                    e,
                ))
            })?;

            // 5. Check if user actually made changes
            let config_changed = if existed_before {
                true // Assume changes if file existed (can't easily detect)
            } else {
                // Config didn't exist before - check if it was saved with changes
                if config_path.exists() {
                    let content = std::fs::read_to_string(&config_path).unwrap_or_default();
                    content.trim() != template.trim()
                } else {
                    false // File deleted or never saved
                }
            };

            // 6. Clean up if no changes (only for newly created files)
            if !existed_before && !config_changed {
                let _ = std::fs::remove_file(&config_path);
                output::info(&"No changes made");
                return Ok(());
            }

            // 7. Sync gitignore after edit (match edited scope)
            let global_settings = Settings::load_global_only().map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;
            let gitignore_service = GitignoreService::new(fs, global_settings);
            let sync_result: Result<(), _> = if global {
                gitignore_service.sync_global().map(|_| ())
            } else {
                gitignore_service
                    .sync_vault(vault_dir.as_ref().unwrap())
                    .map(|_| ())
            };
            if let Err(e) = sync_result {
                output::warning(&format!("gitignore sync failed: {}", e));
            }

            output::action("Edited", &config_path.display());
            Ok(())
        }
    }
}

fn handle_vault_create(
    project_dir: std::path::PathBuf,
    absolute: bool,
    settings: &Settings,
) -> rsenv::cli::CliResult<()> {
    let fs = Arc::new(RealFileSystem);
    let settings = Arc::new(settings.clone());
    let service = VaultService::new(fs.clone(), settings.clone());

    let vault = service.init(&project_dir, absolute).map_err(|e| {
        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
    })?;

    // Auto-sync gitignore for new vault (silent on success)
    // GitignoreService needs global-only settings to know what goes in global .gitignore
    let global_settings = Settings::load_global_only().map_err(|e| {
        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
    })?;
    let gitignore_service = GitignoreService::new(fs, global_settings);
    let sync_result = gitignore_service.sync_all(Some(&vault.path));
    if let Err(e) = sync_result {
        output::warning(&format!("Failed to sync .gitignore: {}", e));
    }

    output::action("Initialized vault for", &project_dir.display());
    output::detail(&format!("Vault:       {}", vault.path.display()));
    output::detail(&format!("Sentinel ID: {}", vault.sentinel_id));
    Ok(())
}

fn handle_vault_reset(
    project_dir: std::path::PathBuf,
    settings: &Settings,
) -> rsenv::cli::CliResult<()> {
    let fs = Arc::new(RealFileSystem);
    let settings_arc = Arc::new(settings.clone());
    let service = Arc::new(VaultService::new(fs.clone(), settings_arc.clone()));

    // Get vault info before reset for display
    let vault = service.get(&project_dir).map_err(|e| {
        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
    })?;

    let vault_path = vault.as_ref().map(|v| v.path.clone());

    if vault.is_some() {
        let swapped_in: Vec<_> = SwapService::new(fs, service.clone(), settings_arc)
            .status_quiet(&project_dir)
            .map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?
            .into_iter()
            .filter_map(|f| match f.state {
                rsenv::domain::SwapState::In { hostname } => Some((f.project_path, hostname)),
                rsenv::domain::SwapState::Out => None,
            })
            .collect();
        if !swapped_in.is_empty() {
            return Err(rsenv::cli::CliError::ResetWhileSwappedIn(swapped_in));
        }
    }

    // Confirm before reset
    output::header("This will:");
    output::detail(&"- Restore all guarded files to project");
    output::detail(&"- Remove .envrc symlink");
    if let Some(ref path) = vault_path {
        output::detail(&format!("- Leave vault directory at {}", path.display()));
    }
    if !confirm_or_abort()? {
        return Ok(());
    }

    let restored_count = service.reset(&project_dir).map_err(|e| {
        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
    })?;

    output::action("Reset vault for", &project_dir.display());
    output::detail(&format!("Restored {} guarded file(s)", restored_count));
    output::detail(&"Removed .envrc symlink");
    if let Some(path) = vault_path {
        println!();
        output::info(&format!(
            "Note: Vault directory remains at {}",
            path.display()
        ));
        output::info(&"      Delete manually if no longer needed.");
    }
    Ok(())
}

fn handle_vault_list(
    vault_base_dir: &std::path::Path,
    check: bool,
    settings: &Settings,
) -> rsenv::cli::CliResult<()> {
    let fs = Arc::new(RealFileSystem);
    let settings = Arc::new(settings.clone());
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let vaults = SwapService::new(fs, vault_service, settings)
        .list_vaults(vault_base_dir)
        .map_err(|e| {
            rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
        })?;

    if check {
        if vaults.iter().any(|v| v.state != VaultLinkState::Ok) {
            std::process::exit(1);
        }
        return Ok(());
    }
    if vaults.is_empty() {
        output::info(&format!("No vaults in {}", vault_base_dir.display()));
        return Ok(());
    }

    let project = |v: &VaultListing| match &v.project_path {
        Some(p) => p.display().to_string(),
        None => "-".to_string(),
    };
    let id_width = vaults.iter().map(|v| v.vault_id.len()).max().unwrap_or(0);
    let project_width = vaults.iter().map(|v| project(v).len()).max().unwrap_or(0);
    for v in &vaults {
        // Pad before coloring: escape codes would count as width.
        let state = format!("{:<8}", vault_state_name(v.state));
        output::info(&format!(
            "{}  {:<id_width$}  {:<project_width$}  {} in, {} out",
            if v.state == VaultLinkState::Ok {
                state.green()
            } else {
                state.red()
            },
            v.vault_id,
            project(v),
            v.swapped_in,
            v.swapped_out
        ));
        let dot_envrc = v.vault_path.join("dot.envrc");
        match v.state {
            VaultLinkState::Ok => {}
            VaultLinkState::Moved => output::detail(&format!(
                "if it moved, run there: rsenv vault reconnect {}",
                dot_envrc.display()
            )),
            VaultLinkState::Unlinked => output::detail(&format!(
                "to use this vault, run in the project: rsenv vault reconnect {}",
                dot_envrc.display()
            )),
            VaultLinkState::Unknown => output::detail(
                &"`vault reset` leaves a vault like this: delete it if obsolete, else restore dot.envrc",
            ),
        }
    }

    let counts: Vec<String> = [
        VaultLinkState::Ok,
        VaultLinkState::Moved,
        VaultLinkState::Unlinked,
        VaultLinkState::Unknown,
    ]
    .into_iter()
    .map(|state| (state, vaults.iter().filter(|v| v.state == state).count()))
    .filter(|(_, n)| *n > 0)
    .map(|(state, n)| format!("{n} {}", vault_state_name(state)))
    .collect();
    println!();
    output::info(&format!(
        "{} vault{}: {}",
        vaults.len(),
        if vaults.len() == 1 { "" } else { "s" },
        counts.join(", ")
    ));
    Ok(())
}

fn vault_state_name(state: VaultLinkState) -> &'static str {
    match state {
        VaultLinkState::Ok => "ok",
        VaultLinkState::Moved => "moved",
        VaultLinkState::Unlinked => "unlinked",
        VaultLinkState::Unknown => "unknown",
    }
}

fn handle_vault_reconnect(
    envrc_path: std::path::PathBuf,
    project_dir: std::path::PathBuf,
    settings: &Settings,
) -> rsenv::cli::CliResult<()> {
    let fs = Arc::new(RealFileSystem);
    let settings_arc = Arc::new(settings.clone());
    let service = VaultService::new(fs, settings_arc);

    let vault = service.reconnect(&envrc_path, &project_dir).map_err(|e| {
        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
    })?;

    output::action(
        "Reconnected",
        &format!("{} to vault", project_dir.display()),
    );
    output::detail(&format!("Vault:       {}", vault.path.display()));
    output::detail(&format!("Sentinel ID: {}", vault.sentinel_id));
    Ok(())
}

fn handle_guard(
    command: GuardCommands,
    project_dir: Option<std::path::PathBuf>,
    settings: &Settings,
) -> rsenv::cli::CliResult<()> {
    let fs = Arc::new(RealFileSystem);
    let settings = Arc::new(settings.clone());
    let service = VaultService::new(fs.clone(), settings);

    match command {
        GuardCommands::Add { file, absolute } => {
            require_main_checkout(&guard_file_dir(&file), |m| {
                rerun_guard_in(m, &format!("guard add {}", file.display()))
            })?;
            let guarded = service.guard(&file, absolute).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;
            output::action("Guarded", &file.display());
            output::detail(&format!("Vault: {}", guarded.vault_path.display()));
            Ok(())
        }
        GuardCommands::List => {
            let project_dir = project_dir.unwrap_or_else(|| std::env::current_dir().unwrap());

            let vault = service.get(&project_dir).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;

            match vault {
                Some(v) => {
                    let guarded = service.guarded_paths(&v).map_err(|e| {
                        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                            e,
                        ))
                    })?;
                    if guarded.is_empty() {
                        output::info(&"No guarded files");
                        return Ok(());
                    }

                    output::header(&format!("Guarded files in {}:", project_dir.display()));
                    for path in &guarded {
                        output::detail(&path.display());
                    }
                    Ok(())
                }
                None => {
                    output::info(&format!(
                        "Vault not initialized for {}",
                        project_dir.display()
                    ));
                    Ok(())
                }
            }
        }
        GuardCommands::Restore { file } => {
            require_main_checkout(&guard_file_dir(&file), |m| {
                rerun_guard_in(m, &format!("guard restore {}", file.display()))
            })?;
            service.unguard(&file).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;
            output::action("Restored", &file.display());
            Ok(())
        }
        GuardCommands::Delete { files, yes } => {
            if files.is_empty() {
                return Err(rsenv::cli::CliError::Usage("no files specified".into()));
            }
            let project_dir = match project_dir {
                Some(dir) => dir,
                None => std::env::current_dir().map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Io {
                        context: "determine current directory".to_string(),
                        source: e,
                    })
                })?,
            };
            require_main_checkout(&project_dir, |m| {
                rerun_guard_in(m, &format!("guard delete {}", join_paths(&files)))
            })?;

            let plan = service
                .plan_guard_delete(&project_dir, &files)
                .map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;

            if !yes {
                output::header("Will delete from vault:");
                for entry in &plan {
                    output::detail(&describe_guard_deletion(entry));
                }
                output::detail(
                    &"⚠ the vault holds the only copy (recoverable only from committed vault history)"
                        .yellow(),
                );
                if !confirm_or_abort()? {
                    return Ok(());
                }
            }

            service.apply_guard_delete(&plan).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;

            output::info(&format!("Deleted {} guarded files:", plan.len()));
            for entry in &plan {
                output::detail(&entry.relative.display());
            }
            Ok(())
        }
    }
}

/// One plan line for `swap delete`, e.g. `cfg.yml  out  override, 1 encrypted`.
fn describe_swap_deletion(entry: &rsenv::application::services::SwapDeletion) -> String {
    let mut parts: Vec<String> = Vec::new();
    if entry.swapped_in() {
        parts.push("swapped-in content discarded".into());
        parts.push(if entry.backup_path.is_some() {
            "original restored".into()
        } else {
            "no original, path removed".into()
        });
    } else {
        if entry.has_override {
            parts.push("override".into());
        }
        if entry.backup_path.is_some() {
            parts.push("stale backup".into());
        }
    }
    if !entry.encrypted.is_empty() {
        parts.push(format!("{} encrypted", entry.encrypted.len()));
    }
    let state = if entry.swapped_in() { "in " } else { "out" };
    format!(
        "{}  {}  {}",
        entry.relative.display(),
        state,
        parts.join(", ")
    )
}

/// One plan line for `guard delete`, e.g. `id_rsa  vault file, 1 encrypted, project link`.
fn describe_guard_deletion(entry: &rsenv::application::services::GuardDeletion) -> String {
    let mut parts: Vec<String> = Vec::new();
    if entry.has_vault_file {
        parts.push("vault file".into());
    }
    if !entry.encrypted.is_empty() {
        parts.push(format!("{} encrypted", entry.encrypted.len()));
    }
    if entry.has_link {
        parts.push("project link".into());
    }
    format!("{}  {}", entry.relative.display(), parts.join(", "))
}

/// Shared `[y/N]` gate of destructive commands; prints `Aborted.` on anything but `y`.
fn confirm_or_abort() -> rsenv::cli::CliResult<bool> {
    let confirmed = output::confirm("Continue? [y/N]").map_err(|e| {
        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Io {
            context: "read confirmation".to_string(),
            source: e,
        })
    })?;
    if !confirmed {
        output::info(&"Aborted.");
    }
    Ok(confirmed)
}

/// Refuse a vault-changing command in a linked git worktree (design R2).
///
/// The vault records one swapped-in copy per host and that copy lives in the main
/// checkout. Run in a worktree, `swap in` is a silent no-op (the sentinel is keyed by
/// path and host, not by checkout) and `swap out` moves the worktree's borrowed
/// symlinks into the vault. `hint` builds the command to run in main instead.
fn require_main_checkout(
    dir: &std::path::Path,
    hint: impl FnOnce(&std::path::Path) -> String,
) -> rsenv::cli::CliResult<()> {
    let checkout = rsenv::application::worktree::detect(&RealCommandRunner, dir).map_err(|e| {
        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
    })?;
    match checkout {
        Checkout::Linked { dir, main_dir } => {
            let hint = hint(&main_dir);
            Err(rsenv::cli::CliError::LinkedWorktree {
                dir,
                main_dir,
                hint,
            })
        }
        Checkout::NotGit | Checkout::Main { .. } => Ok(()),
    }
}

/// `swap` and `vault` resolve their paths against the project, so `-C <main>` repeats
/// them as typed.
fn rerun_in(main: &std::path::Path, args: &str) -> String {
    format!("rsenv -C {} {}", main.display(), args)
}

/// `guard` resolves files against the cwd, not `-C`: the hint changes directory.
fn rerun_guard_in(main: &std::path::Path, args: &str) -> String {
    format!("cd {} && rsenv {}", main.display(), args)
}

/// Refuse to swap out entries that linked worktrees borrow (design R3).
///
/// Unlike the linked-worktree refusal this one has an override: the outcome is
/// recoverable (the links revive on the next swap-in), and `vault commit` needs a
/// prior swap-out.
fn refuse_if_borrowed(
    project_dir: &std::path::Path,
    paths: &[std::path::PathBuf],
    allow: bool,
) -> rsenv::cli::CliResult<()> {
    if allow {
        return Ok(());
    }
    let found = borrowers_in(project_dir, paths)?;
    if found.is_empty() {
        Ok(())
    } else {
        Err(rsenv::cli::CliError::Borrowed(found))
    }
}

/// Linked worktrees that borrow any of `paths` (project paths, relative or absolute)
/// from the main checkout at `project_dir`. Empty outside git and in a linked worktree.
fn borrowers_in(
    project_dir: &std::path::Path,
    paths: &[std::path::PathBuf],
) -> rsenv::cli::CliResult<Vec<Borrower>> {
    let app_err =
        |e| rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e));
    let Checkout::Main { dir: main_dir } =
        rsenv::application::worktree::detect(&RealCommandRunner, project_dir).map_err(app_err)?
    else {
        return Ok(Vec::new());
    };
    let canonical = std::fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.into());
    let relative: Vec<std::path::PathBuf> = paths
        .iter()
        .map(|p| {
            p.strip_prefix(project_dir)
                .or_else(|_| p.strip_prefix(&canonical))
                .unwrap_or(p)
                .to_path_buf()
        })
        .collect();
    let worktrees = rsenv::application::worktree::linked_worktrees(&RealCommandRunner, &main_dir)
        .map_err(app_err)?;
    Ok(borrowers(&RealFileSystem, &worktrees, &main_dir, &relative))
}

/// Project paths of the entries this host has swapped in.
fn swapped_in_paths(
    service: &SwapService,
    project_dir: &std::path::Path,
) -> rsenv::cli::CliResult<Vec<std::path::PathBuf>> {
    Ok(service
        .swapped_in_here(project_dir)
        .map_err(|e| {
            rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
        })?
        .into_iter()
        .map(|f| f.project_path)
        .collect())
}

fn join_paths(files: &[std::path::PathBuf]) -> String {
    files
        .iter()
        .map(|f| f.display().to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Directory to run worktree detection in for a `guard` file argument: its parent,
/// resolved against the cwd like the file itself.
fn guard_file_dir(file: &std::path::Path) -> std::path::PathBuf {
    let abs = if file.is_absolute() {
        file.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(file))
            .unwrap_or_else(|_| file.to_path_buf())
    };
    abs.parent().map(|p| p.to_path_buf()).unwrap_or(abs)
}

fn handle_worktree(
    command: WorktreeCommands,
    project_dir: Option<std::path::PathBuf>,
    settings: &Settings,
) -> rsenv::cli::CliResult<()> {
    let app_err =
        |e| rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e));
    let dir_arg = match &command {
        WorktreeCommands::Attach { dir } | WorktreeCommands::Detach { dir } => dir.clone(),
    };
    let dir = dir_arg
        .or(project_dir)
        .unwrap_or_else(|| std::env::current_dir().unwrap());

    let fs = Arc::new(RealFileSystem);
    let runner = Arc::new(RealCommandRunner);
    let settings_arc = Arc::new(settings.clone());
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings_arc.clone()));
    let swap_service = Arc::new(SwapService::new(
        fs.clone(),
        vault_service.clone(),
        settings_arc,
    ));
    let service = WorktreeService::new(fs.clone(), vault_service, swap_service, runner.clone());

    // The borrow list comes from MAIN's vault config: the worktree may not be attached
    // yet, so the settings loaded for the cwd can lack the vault layer.
    let extra = match rsenv::application::worktree::detect(runner.as_ref(), &dir) {
        Ok(Checkout::Linked { main_dir, .. }) => {
            match VaultService::discover_vault_path(fs.as_ref(), &main_dir)
                .ok()
                .flatten()
            {
                Some(vault) => {
                    Settings::load(Some(&vault))
                        .map_err(app_err)?
                        .worktree
                        .borrow
                }
                None => settings.worktree.borrow.clone(),
            }
        }
        _ => settings.worktree.borrow.clone(),
    };

    match command {
        WorktreeCommands::Attach { .. } => {
            let plan = service.plan_attach(&dir, &extra).map_err(app_err)?;
            let linked = service.apply_attach(&plan).map_err(app_err)?;

            output::action(
                "Attached",
                &format!("{} to {}", plan.worktree.display(), plan.main_dir.display()),
            );
            if linked.is_empty() {
                output::detail(&"linked:  nothing new");
            }
            for p in &linked {
                output::detail(&format!("linked:  {}", p.display()));
            }
            for item in &plan.items {
                if let AttachItem::Skip { path, reason } = item {
                    let why = match reason {
                        SkipReason::NotInMain => "not in main",
                        SkipReason::Tracked => {
                            "tracked in git: the worktree keeps the committed version"
                        }
                        SkipReason::AlreadyLinked => continue,
                    };
                    output::detail(&format!("skipped: {} ({})", path.display(), why));
                }
            }
            if linked.iter().any(|p| p == std::path::Path::new(".envrc")) {
                output::info(&format!("next: direnv allow {}", plan.worktree.display()));
            } else {
                output::info(&format!(
                    "next: direnv allow {}  (if not done yet)",
                    plan.worktree.display()
                ));
            }
            Ok(())
        }
        WorktreeCommands::Detach { .. } => {
            let report = service.detach(&dir, &extra).map_err(app_err)?;
            output::action("Detached", &report.worktree.display());
            if report.removed.is_empty() {
                output::detail(&"removed: nothing");
            }
            for p in &report.removed {
                output::detail(&format!("removed: {}", p.display()));
            }
            for p in &report.kept {
                output::detail(&format!(
                    "kept:    {} (not a link into main or the vault)",
                    p.display()
                ));
            }
            output::info(&format!(
                "next: git worktree remove {}",
                report.worktree.display()
            ));
            Ok(())
        }
    }
}

fn handle_info(
    project_dir: Option<std::path::PathBuf>,
    settings: &Settings,
    check: bool,
) -> rsenv::cli::CliResult<()> {
    let project_dir = project_dir.unwrap_or_else(|| std::env::current_dir().unwrap());

    let fs = Arc::new(RealFileSystem);
    let settings_arc = Arc::new(settings.clone());
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings_arc.clone()));

    // --check mode: silent, just return exit code
    if check {
        let vault = vault_service.get(&project_dir);
        match vault {
            Ok(Some(_)) => return Ok(()),      // Valid vault → exit 0
            Ok(None) => std::process::exit(1), // Not initialized → exit 1
            Err(_) => std::process::exit(1),   // Invalid → exit 1
        }
    }

    output::header(&format!("Project: {}", project_dir.display()));

    let runner = Arc::new(RealCommandRunner);
    let checkout = rsenv::application::worktree::detect(runner.as_ref(), &project_dir)
        .unwrap_or(Checkout::NotGit);
    let linked_main = match &checkout {
        Checkout::Linked { main_dir, .. } => Some(main_dir.clone()),
        _ => None,
    };
    // Main's linked worktrees, listed once for the count and the `Worktrees:` section.
    let worktrees = match &checkout {
        Checkout::Main { dir } => {
            rsenv::application::worktree::linked_worktrees(runner.as_ref(), dir).unwrap_or_default()
        }
        _ => Vec::new(),
    };
    match &checkout {
        Checkout::Main { .. } => {
            let n = worktrees.len();
            output::info(&format!(
                "Checkout: main checkout, {} linked worktree{}",
                n,
                if n == 1 { "" } else { "s" }
            ));
        }
        Checkout::Linked { main_dir, .. } => {
            output::info(&format!(
                "Checkout: linked worktree of {}",
                main_dir.display()
            ));
        }
        Checkout::NotGit => {}
    }

    let swap_service = Arc::new(SwapService::new(
        fs.clone(),
        vault_service.clone(),
        settings_arc.clone(),
    ));
    let worktree_service = WorktreeService::new(
        fs.clone(),
        vault_service.clone(),
        swap_service.clone(),
        runner.clone(),
    );

    // In a linked worktree a broken .envrc link is a reported problem, not a failure.
    let vault = match vault_service.get(&project_dir) {
        Ok(v) => v,
        Err(_) if linked_main.is_some() => None,
        Err(e) => {
            return Err(rsenv::cli::CliError::Infra(
                rsenv::infrastructure::InfraError::Application(e),
            ))
        }
    };

    match vault {
        Some(v) => {
            output::info(&format!("Vault:   {}", v.path.display()));
            output::info(&format!("ID:      {}", v.sentinel_id));

            // Guarded files, not files in guarded/: ciphertexts belong to their plaintext.
            let guarded_count = vault_service
                .guarded_paths(&v)
                .map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?
                .len();
            output::info(&format!(
                "Guarded: {} file{}",
                guarded_count,
                if guarded_count == 1 { "" } else { "s" }
            ));

            // Swap status summary. In a worktree the vault's state is main's; the quiet
            // variant skips the sourceDir check, whose reconnect advice would re-point
            // the vault at the worktree.
            let swap_files = if linked_main.is_some() {
                swap_service.status_quiet(&project_dir)
            } else {
                swap_service.status(&project_dir)
            };
            let borrowed_note = if linked_main.is_some() {
                " — main's state, borrowed here"
            } else {
                ""
            };
            if let Ok(swap_files) = &swap_files {
                if !swap_files.is_empty() {
                    let in_count = swap_files
                        .iter()
                        .filter(|f| matches!(f.state, rsenv::domain::SwapState::In { .. }))
                        .count();
                    let out_count = swap_files.len() - in_count;
                    output::info(&format!(
                        "Swap:    {} files ({} in, {} out){}",
                        swap_files.len(),
                        in_count,
                        out_count,
                        borrowed_note
                    ));
                } else {
                    output::info(&format!("Swap:    0 files{borrowed_note}"));
                }
            }

            if let Checkout::Main { dir } = &checkout {
                let borrow_set = worktree_service
                    .borrow_set(dir, &v, &settings.worktree.borrow)
                    .unwrap_or_default();
                print_worktrees(&worktrees, dir, &borrow_set.into_iter().collect::<Vec<_>>());
            }
            print_problems(&worktree_service.problems(&project_dir));

            // Gitignore status
            if let Ok(global_settings) = Settings::load_global_only() {
                let gitignore_service = GitignoreService::new(fs.clone(), global_settings);
                if let Ok(status) = gitignore_service.status(Some(&v.path)) {
                    println!();
                    output::info(".gitignore (rsenv block):");
                    let global_status = if status.global_diff.in_sync {
                        "in sync".to_string()
                    } else {
                        format!(
                            "{} to add, {} to remove",
                            status.global_diff.to_add.len(),
                            status.global_diff.to_remove.len()
                        )
                    };
                    output::detail(&format!("Base dir: {}", global_status));

                    if let Some(vault_status) = &status.vault {
                        let vault_sync = if vault_status.diff.in_sync {
                            "in sync".to_string()
                        } else {
                            format!(
                                "{} to add, {} to remove",
                                vault_status.diff.to_add.len(),
                                vault_status.diff.to_remove.len()
                            )
                        };
                        output::detail(&format!("Vault:    {}", vault_sync));
                    }
                }
            }

            // Configuration summary
            println!();
            output::info("Config:");
            output::detail(&format!("base_dir: {}", settings.base_dir.display()));
            output::detail(&format!("editor: {}", settings.editor));
            if let Some(ref gpg_key) = settings.sops.gpg_key {
                let truncated = if gpg_key.len() > 16 {
                    format!("{}...", &gpg_key[..16])
                } else {
                    gpg_key.clone()
                };
                output::detail(&format!("sops.gpg_key: {}", truncated));
            }
            if let Some(ref age_key) = settings.sops.age_key {
                let truncated = if age_key.len() > 20 {
                    format!("{}...", &age_key[..20])
                } else {
                    age_key.clone()
                };
                output::detail(&format!("sops.age_key: {}", truncated));
            }
        }
        None if linked_main.is_some() => {
            // `vault init` here would create a second vault for the worktree.
            output::info(&"Vault:   (not attached)");
            print_problems(&worktree_service.problems(&project_dir));
        }
        None => {
            output::info(&"Vault:   (not initialized)");
            println!();
            output::info(&"Run 'rsenv vault init' to create a vault for this project.");
        }
    }

    Ok(())
}

/// `info`'s worktree list: every linked worktree of `main` and what it borrows.
fn print_worktrees(
    worktrees: &[rsenv::application::worktree::WorktreeEntry],
    main: &std::path::Path,
    borrow_set: &[std::path::PathBuf],
) {
    if worktrees.is_empty() {
        return;
    }
    let found = borrowers(&RealFileSystem, worktrees, main, borrow_set);
    println!();
    output::info(&"Worktrees:");
    for wt in worktrees {
        let borrows = found
            .iter()
            .find(|b| b.dir == wt.dir)
            .map(|b| {
                b.paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_else(|| "nothing (not attached)".to_string());
        output::detail(&format!(
            "{}  {}  borrows: {}",
            wt.branch.as_deref().unwrap_or("(detached)"),
            wt.dir.display(),
            borrows
        ));
    }
}

/// `info`'s health section; prints nothing when healthy.
fn print_problems(problems: &[rsenv::application::services::Problem]) {
    if problems.is_empty() {
        return;
    }
    println!();
    output::info(&"Problems:");
    for p in problems {
        let mark = match p.severity {
            rsenv::application::services::Severity::Error => "✗".red(),
            rsenv::application::services::Severity::Warn => "!".yellow(),
        };
        output::detail(&format!("{} {}  {}", mark, p.code, p.message));
        if let Some(hint) = &p.hint {
            output::detail(&format!("    fix: {hint}"));
        }
    }
}

/// The directories a directory-wide `sops` command works on, each with the service that
/// has its settings.
///
/// One, except with `--global`: a vault's config applies to that vault only. So vaults
/// with a config of their own are handled one by one, and everything else below
/// `vault_base_dir` with the global config - not with the config of the vault that the
/// command happens to run in.
fn sops_scopes(
    service: SopsService,
    dir: Option<std::path::PathBuf>,
    global: bool,
    vault_path: Option<&std::path::Path>,
    vault_base_dir: &std::path::Path,
) -> rsenv::cli::CliResult<Vec<(std::path::PathBuf, SopsService)>> {
    let base_dir = resolve_sops_dir(dir, global, vault_path, vault_base_dir)?;
    if !global {
        return Ok(vec![(base_dir, service)]);
    }
    let load = |vault: Option<&std::path::Path>| {
        Settings::load(vault).map(Arc::new).map_err(|e| {
            rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
        })
    };
    let configured: Vec<_> = walkdir::WalkDir::new(&base_dir)
        .min_depth(1)
        .max_depth(1)
        .sort_by_file_name()
        .into_iter()
        .filter_map(|e| e.ok())
        .map(|e| e.into_path())
        .filter(|p| rsenv::config::vault_config_path(p).exists())
        .collect();

    let mut scopes = Vec::new();
    for vault in &configured {
        scopes.push((vault.clone(), service.with_settings(load(Some(vault))?)));
    }
    let rest = service.with_settings(load(None)?).excluding(configured);
    scopes.insert(0, (base_dir, rest));
    Ok(scopes)
}

fn resolve_sops_dir(
    dir: Option<std::path::PathBuf>,
    global: bool,
    vault_path: Option<&std::path::Path>,
    vault_base_dir: &std::path::Path,
) -> rsenv::cli::CliResult<std::path::PathBuf> {
    if global {
        Ok(vault_base_dir.to_path_buf())
    } else if let Some(d) = dir {
        Ok(d)
    } else if let Some(v) = vault_path {
        Ok(v.to_path_buf())
    } else {
        Err(rsenv::cli::CliError::Usage(
            "No vault found. Run 'rsenv vault init' first, or use --dir or --global.".into(),
        ))
    }
}

/// Name the vaults a `--global` command cannot reach, instead of passing over them silently.
fn warn_unrecorded_vaults(service: &SwapService, vault_base_dir: &std::path::Path) {
    for vault in service.unrecorded_vaults(vault_base_dir) {
        output::warning(&format!(
            "Skipping vault {}: its project is unknown, because dot.envrc is missing or has \
             no rsenv section.\n  `vault reset` leaves a vault like this: delete it if obsolete, else restore dot.envrc",
            vault.display()
        ));
    }
}

/// Name every vault that `swap --global` cannot act on: project unknown, or gone from its
/// recorded path.
fn warn_unreachable_vaults(service: &SwapService, vault_base_dir: &std::path::Path) {
    warn_unrecorded_vaults(service, vault_base_dir);
    for vault in service.recorded_vaults(vault_base_dir) {
        if !vault.project_path.exists() {
            output::warning(&format!(
                "Skipping vault {}: its project {} does not exist.\n  \
                 If it moved, run there: rsenv vault reconnect {}",
                vault.vault_id,
                vault.project_path.display(),
                vault.vault_path.join("dot.envrc").display()
            ));
        }
    }
}

/// `rsenv vault <command>`.
fn handle_vault(
    command: VaultCommands,
    project_dir_opt: Option<std::path::PathBuf>,
    settings: &Settings,
) -> rsenv::cli::CliResult<()> {
    match command {
        VaultCommands::Init { project, absolute } => {
            let project_dir = project
                .or(project_dir_opt)
                .unwrap_or_else(|| std::env::current_dir().unwrap());
            require_main_checkout(&project_dir, |m| rerun_in(m, "vault init"))?;
            handle_vault_create(project_dir, absolute, settings)
        }
        VaultCommands::Reset { project } => {
            let project_dir = project
                .or(project_dir_opt)
                .unwrap_or_else(|| std::env::current_dir().unwrap());
            require_main_checkout(&project_dir, |m| rerun_in(m, "vault reset"))?;
            handle_vault_reset(project_dir, settings)
        }
        VaultCommands::List { check, vault_base } => handle_vault_list(
            &vault_base.unwrap_or_else(|| settings.vaults_dir()),
            check,
            settings,
        ),
        VaultCommands::Reconnect { envrc_path } => {
            let project_dir = project_dir_opt.unwrap_or_else(|| std::env::current_dir().unwrap());
            require_main_checkout(&project_dir, |m| {
                rerun_in(m, &format!("vault reconnect {}", envrc_path.display()))
            })?;
            handle_vault_reconnect(envrc_path, project_dir, settings)
        }
        VaultCommands::Commit {
            auto,
            global,
            vault_base,
            push,
            no_encrypt,
        } => {
            let project_dir = project_dir_opt.unwrap_or_else(|| std::env::current_dir().unwrap());
            // --global reaches each project through its vault's sourceDir, never the cwd.
            if !global {
                require_main_checkout(&project_dir, |m| rerun_in(m, "vault commit"))?;
            }

            // No borrower check: commit syncs but never swaps out, so worktree links into
            // swapped-in entries stay valid.
            let fs = Arc::new(RealFileSystem);
            // --global: without the config of the vault it runs in, see `commit_global`.
            let settings = Arc::new(if global {
                Settings::load(None).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?
            } else {
                settings.clone()
            });
            let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
            let swap_service = Arc::new(SwapService::new(
                fs.clone(),
                vault_service.clone(),
                settings.clone(),
            ));
            let cmd = Arc::new(RealCommandRunner);
            let sops = Arc::new(SopsService::new(
                Arc::new(RealFileSystem),
                cmd.clone(),
                settings.clone(),
            ));
            let commit_service = VaultCommitService::new(
                swap_service.clone(),
                vault_service,
                sops,
                cmd,
                settings.clone(),
            );
            let opts = CommitOptions {
                auto,
                push,
                no_encrypt,
            };

            if global {
                let vault_base_dir = vault_base.unwrap_or_else(|| settings.vaults_dir());
                warn_unrecorded_vaults(&swap_service, &vault_base_dir);
                let outcome = commit_service
                    .commit_global(&vault_base_dir, &opts)
                    .map_err(|e| {
                        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                            e,
                        ))
                    })?;
                for (vault, result) in &outcome.committed {
                    let sha = result.commit.as_deref().unwrap_or_default();
                    output::success(&format!(
                        "Committed {} to {} ({} files)",
                        &sha[..7.min(sha.len())],
                        vault,
                        result.staged.len()
                    ));
                }
                if outcome.committed.is_empty() && outcome.failures.is_empty() {
                    output::info(&"All vaults up to date - nothing to commit");
                }
                if !outcome.failures.is_empty() {
                    return Err(rsenv::cli::CliError::VaultsFailed(
                        outcome
                            .failures
                            .iter()
                            .map(|(vault, e)| (vault.clone(), e.to_string()))
                            .collect(),
                    ));
                }
                if outcome.pushed {
                    output::success(&"Pushed vault repo");
                }
                return Ok(());
            }

            let outcome = commit_service.commit(&project_dir, &opts).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;

            if !outcome.encrypted.is_empty() {
                output::info(&format!("Re-encrypted {} files:", outcome.encrypted.len()));
                for path in &outcome.encrypted {
                    output::detail(&path.display());
                }
            }

            match &outcome.commit {
                Some(sha) => {
                    output::success(&format!(
                        "Committed {} to vault ({} files)",
                        &sha[..7.min(sha.len())],
                        outcome.staged.len()
                    ));
                    for change in &outcome.staged {
                        output::detail(&format!("{} {}", change.status, change.path.display()));
                    }
                    match &outcome.project_commit {
                        ProjectCommit::Commit { sha, branch, dirty } => output::action(
                            "Linked to",
                            &format!(
                                "{} ({}{})",
                                &sha[..7.min(sha.len())],
                                branch,
                                if *dirty { ", dirty" } else { "" }
                            ),
                        ),
                        ProjectCommit::Unborn { branch } => {
                            output::warning(&format!("Project has no commits yet on {}", branch))
                        }
                        ProjectCommit::NotARepo => {
                            output::warning(&"Project is not a git repository - no link recorded")
                        }
                    }
                    if outcome.pushed {
                        output::success(&"Pushed vault repo");
                    }
                }
                None if outcome.staged.is_empty() => {
                    output::info(&"Vault already up to date - nothing to commit");
                }
                None => output::warning(&"Commit aborted - nothing was committed"),
            }
            Ok(())
        }
    }
}

fn handle_sops(
    command: SopsCommands,
    vault_path: Option<std::path::PathBuf>,
    settings: &Settings,
) -> rsenv::cli::CliResult<()> {
    let fs = Arc::new(RealFileSystem);
    let cmd = Arc::new(RealCommandRunner);
    let settings_arc = Arc::new(settings.clone());
    let service = SopsService::new(fs, cmd, settings_arc);

    match command {
        SopsCommands::Encrypt {
            file,
            dir,
            global,
            vault_base,
        } => {
            if let Some(file_path) = file {
                // File-level: encrypt single file
                output::header(&format!("Encrypting: {}", file_path.display()));
                let result = service.encrypt_file(&file_path).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;
                output::success(&format!("Created: {}", result.display()));
            } else {
                // Directory/vault/global level
                let plain_dir = dir.is_some();
                let vault_base_dir = vault_base.unwrap_or_else(|| settings.vaults_dir());
                let scopes =
                    sops_scopes(service, dir, global, vault_path.as_deref(), &vault_base_dir)?;
                let base_dir = scopes[0].0.clone();
                output::header(&format!("Encrypting in: {}", base_dir.display()));

                // A plain directory is its own repo: once the user opted in (rsenv section
                // present), protect new patterns BEFORE encrypting, so a new secret is
                // gitignored even if its encryption fails.
                if plain_dir {
                    let global_settings = Settings::load_global_only().map_err(|e| {
                        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                            e,
                        ))
                    })?;
                    let gitignore_service =
                        GitignoreService::new(Arc::new(RealFileSystem), global_settings);
                    let opted_in =
                        gitignore_service
                            .has_managed_section(&base_dir)
                            .map_err(|e| {
                                rsenv::cli::CliError::Infra(
                                    rsenv::infrastructure::InfraError::Application(e),
                                )
                            })?;
                    if opted_in {
                        let diff = gitignore_service.sync_dir(&base_dir).map_err(|e| {
                            rsenv::cli::CliError::Infra(
                                rsenv::infrastructure::InfraError::Application(e),
                            )
                        })?;
                        if !diff.in_sync {
                            output::action(
                                "Updated",
                                &gitignore_service.dir_gitignore_path(&base_dir).display(),
                            );
                        }
                    }
                }

                // Try every scope before reporting the first error, as within one scope.
                let results: Vec<_> = scopes
                    .iter()
                    .map(|(dir, service)| service.encrypt_all(Some(dir)))
                    .collect();
                let mut encrypted = Vec::new();
                for result in results {
                    encrypted.extend(result.map_err(|e| {
                        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                            e,
                        ))
                    })?);
                }

                if encrypted.is_empty() {
                    output::info(&"No files to encrypt");
                } else {
                    output::info(&format!("Encrypted {} files:", encrypted.len()));
                    for path in &encrypted {
                        output::detail(&path.display());
                    }
                }
            }
            Ok(())
        }
        SopsCommands::Decrypt {
            file,
            dir,
            global,
            vault_base,
            force,
        } => {
            if let Some(file_path) = file {
                // File-level: decrypt single file
                output::header(&format!("Decrypting: {}", file_path.display()));
                let outcome = service.decrypt(&file_path, force).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;
                match outcome {
                    DecryptOutcome::Decrypted(path) => {
                        output::success(&format!("Created: {}", path.display()))
                    }
                    DecryptOutcome::UpToDate(path) => {
                        output::info(&format!("Already up to date: {}", path.display()))
                    }
                    DecryptOutcome::Kept { plaintext } => {
                        return Err(rsenv::cli::CliError::Usage(format!(
                            "{} exists and differs from {}; not overwritten (use --force)",
                            plaintext.display(),
                            file_path.display()
                        )));
                    }
                }
            } else {
                // Directory/vault/global level
                let vault_base_dir = vault_base.unwrap_or_else(|| settings.vaults_dir());
                let scopes =
                    sops_scopes(service, dir, global, vault_path.as_deref(), &vault_base_dir)?;
                let base_dir = scopes[0].0.clone();
                output::header(&format!("Decrypting in: {}", base_dir.display()));
                let mut report = DecryptReport::default();
                for (dir, service) in &scopes {
                    report.merge(service.decrypt_all(Some(dir), force).map_err(|e| {
                        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                            e,
                        ))
                    })?);
                }

                if report.decrypted.is_empty() && report.kept.is_empty() && report.failed.is_empty()
                {
                    output::info(&"No files to decrypt");
                }
                if !report.decrypted.is_empty() {
                    output::info(&format!("Decrypted {} files:", report.decrypted.len()));
                    for path in &report.decrypted {
                        output::detail(&path.display());
                    }
                }
                if !report.up_to_date.is_empty() {
                    output::info(&format!(
                        "Already up to date: {} files",
                        report.up_to_date.len()
                    ));
                }
                // Listed last so they are what the user sees when the run ends.
                if !report.kept.is_empty() {
                    // stdout like the list below: `warning` goes to stderr and would split them.
                    output::info(&format!(
                        "Not decrypted, existing plaintext differs ({}; use --force to overwrite):",
                        report.kept.len()
                    ));
                    for path in &report.kept {
                        output::detail(&path.display());
                    }
                }
                if !report.failed.is_empty() {
                    output::failure(&format!("Failed ({}):", report.failed.len()));
                    for (path, message) in &report.failed {
                        output::detail(&format!("{}: {}", path.display(), message));
                    }
                    return Err(rsenv::cli::CliError::Infra(
                        rsenv::infrastructure::InfraError::Sops {
                            message: format!("{} files failed to decrypt", report.failed.len()),
                            exit_code: None,
                        },
                    ));
                }
            }
            Ok(())
        }
        SopsCommands::Clean {
            dir,
            global,
            vault_base,
        } => {
            let vault_base_dir = vault_base.unwrap_or_else(|| settings.vaults_dir());
            let scopes = sops_scopes(service, dir, global, vault_path.as_deref(), &vault_base_dir)?;
            let base_dir = scopes[0].0.clone();
            output::header(&format!("Cleaning in: {}", base_dir.display()));
            let mut deleted = Vec::new();
            for (dir, service) in &scopes {
                deleted.extend(service.clean(Some(dir)).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?);
            }

            if deleted.is_empty() {
                output::info(&"No plaintext files to clean");
            } else {
                output::info(&format!("Deleted {} plaintext files:", deleted.len()));
                for path in &deleted {
                    output::detail(&path.display());
                }
            }
            Ok(())
        }
        SopsCommands::Status {
            dir,
            global,
            vault_base,
            check,
        } => {
            let vault_base_dir = vault_base.unwrap_or_else(|| settings.vaults_dir());
            let scopes = sops_scopes(service, dir, global, vault_path.as_deref(), &vault_base_dir)?;
            let base_dir = scopes[0].0.clone();
            let mut status = rsenv::domain::SopsStatus::default();
            for (dir, service) in &scopes {
                status.merge(service.status(Some(dir)).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?);
            }

            // --check mode: silent, just return exit code
            if check {
                if status.needs_encryption() {
                    std::process::exit(1);
                } else {
                    return Ok(());
                }
            }

            output::header(&format!("SOPS Status for: {}", base_dir.display()));
            println!();

            if !status.current.is_empty() {
                output::success(&format!("Current (up-to-date) ({}):", status.current.len()));
                for path in &status.current {
                    output::detail(&path.display());
                }
                println!();
            }

            if !status.orphaned.is_empty() {
                output::info(&format!("Orphaned .enc files ({}):", status.orphaned.len()));
                for path in &status.orphaned {
                    output::detail(&path.display());
                }
                println!();
            }

            if !status.pending_encrypt.is_empty() {
                output::warning(&format!(
                    "Pending encryption ({}):",
                    status.pending_encrypt.len()
                ));
                for path in &status.pending_encrypt {
                    output::detail(&path.display());
                }
                println!();
            }

            if !status.stale.is_empty() {
                output::warning(&format!(
                    "Stale (needs re-encryption) ({}):",
                    status.stale.len()
                ));
                for stale_file in &status.stale {
                    output::detail(&format!(
                        "{} (hash: {} → {})",
                        stale_file.plaintext.display(),
                        stale_file.old_hash,
                        stale_file.new_hash
                    ));
                }
                println!();
            }

            if status.pending_encrypt.is_empty()
                && status.stale.is_empty()
                && status.current.is_empty()
                && status.orphaned.is_empty()
            {
                output::detail(&"No matching files found");
            } else {
                // Last line on purpose: the section counts scroll away on a long list.
                output::info(&format!(
                    "Summary: {} current, {} orphaned, {} pending, {} stale",
                    status.current.len(),
                    status.orphaned.len(),
                    status.pending_encrypt.len(),
                    status.stale.len()
                ));
            }

            Ok(())
        }
        SopsCommands::GitignoreSync { yes, global, dir } => {
            let global_settings = Settings::load_global_only().map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;
            let fs = Arc::new(RealFileSystem);
            let gitignore_service = GitignoreService::new(fs, global_settings);

            if let Some(dir) = dir {
                // Plain directory: its own repo, so it gets all global patterns
                let diff = gitignore_service.status_dir(&dir).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;
                let path = gitignore_service.dir_gitignore_path(&dir);
                if confirm_gitignore_update(
                    "Directory .gitignore",
                    "global config",
                    &path,
                    &diff,
                    yes,
                ) {
                    gitignore_service.sync_dir(&dir).map_err(|e| {
                        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                            e,
                        ))
                    })?;
                    output::success(&format!("Directory .gitignore updated: {}", path.display()));
                }
            } else if global {
                // Base-dir .gitignore only
                let status = gitignore_service.status(None).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;
                if confirm_gitignore_update(
                    "Base-dir .gitignore",
                    "global config",
                    &status.global_path,
                    &status.global_diff,
                    yes,
                ) {
                    gitignore_service.sync_global().map_err(|e| {
                        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                            e,
                        ))
                    })?;
                    output::success(&format!(
                        "Base-dir .gitignore updated: {}",
                        status.global_path.display()
                    ));
                }
            } else {
                // Vault .gitignore only
                let vault_dir = vault_path.clone().ok_or_else(|| {
                    rsenv::cli::CliError::Usage(
                        "No vault found. Run 'rsenv vault init' first, or use --global or --dir."
                            .into(),
                    )
                })?;

                let status = gitignore_service.status(Some(&vault_dir)).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;

                let vault_status = status.vault.as_ref().ok_or_else(|| {
                    rsenv::cli::CliError::Usage(
                        "No vault .gitignore to sync: the vault has no .rsenv.toml.".into(),
                    )
                })?;

                if confirm_gitignore_update(
                    "Vault .gitignore",
                    "vault config",
                    &vault_status.path,
                    &vault_status.diff,
                    yes,
                ) {
                    gitignore_service.sync_vault(&vault_dir).map_err(|e| {
                        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                            e,
                        ))
                    })?;
                    output::success(&format!(
                        "Vault .gitignore updated: {}",
                        vault_status.path.display()
                    ));
                }
            }

            Ok(())
        }
        SopsCommands::GitignoreStatus { global, dir } => {
            let global_settings = Settings::load_global_only().map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;
            let fs = Arc::new(RealFileSystem);
            let gitignore_service = GitignoreService::new(fs, global_settings);

            if let Some(dir) = dir {
                let diff = gitignore_service.status_dir(&dir).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;
                output::header("Directory .gitignore status:");
                println!();
                print_gitignore_status(
                    &gitignore_service.dir_gitignore_path(&dir),
                    &diff,
                    "In sync with global config",
                );
            } else if global {
                // Base-dir .gitignore only
                let status = gitignore_service.status(None).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;

                output::header("Base-dir .gitignore status:");
                println!();
                print_gitignore_status(
                    &status.global_path,
                    &status.global_diff,
                    "In sync with global config",
                );
            } else {
                // Vault .gitignore only
                let vault_dir = vault_path.clone().ok_or_else(|| {
                    rsenv::cli::CliError::Usage(
                        "No vault found. Run 'rsenv vault init' first, or use --global or --dir."
                            .into(),
                    )
                })?;

                let status = gitignore_service.status(Some(&vault_dir)).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;

                output::header("Vault .gitignore status:");
                println!();

                if let Some(vault_status) = &status.vault {
                    print_gitignore_status(
                        &vault_status.path,
                        &vault_status.diff,
                        "In sync with vault config",
                    );
                } else {
                    output::info(&"No vault .gitignore: the vault has no .rsenv.toml");
                }
            }

            Ok(())
        }
        SopsCommands::GitignoreClean { global, dir } => {
            let global_settings = Settings::load_global_only().map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;
            let fs = Arc::new(RealFileSystem);
            let gitignore_service = GitignoreService::new(fs, global_settings);

            if let Some(dir) = dir {
                let cleaned = gitignore_service.clean_dir(&dir).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;

                if cleaned {
                    output::success(&format!(
                        "Removed rsenv-managed section from directory .gitignore: {}",
                        gitignore_service.dir_gitignore_path(&dir).display()
                    ));
                } else {
                    output::info(&"Directory .gitignore: no managed section to remove");
                }
            } else if global {
                // Base-dir .gitignore only
                let cleaned = gitignore_service.clean_global().map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;

                if cleaned {
                    output::success(&format!(
                        "Removed rsenv-managed section from base-dir .gitignore: {}",
                        gitignore_service.global_gitignore_path().display()
                    ));
                } else {
                    output::info(&"Base-dir .gitignore: no managed section to remove");
                }
            } else {
                // Vault .gitignore only
                let vault_dir = vault_path.clone().ok_or_else(|| {
                    rsenv::cli::CliError::Usage(
                        "No vault found. Run 'rsenv vault init' first, or use --global or --dir."
                            .into(),
                    )
                })?;

                let cleaned = gitignore_service.clean_vault(&vault_dir).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;

                if cleaned {
                    output::success(&format!(
                        "Removed rsenv-managed section from vault .gitignore: {}",
                        gitignore_service.vault_gitignore_path(&vault_dir).display()
                    ));
                } else {
                    output::info(&"Vault .gitignore: no managed section to remove");
                }
            }

            Ok(())
        }
    }
}

/// Show a pending gitignore change and ask before applying it.
///
/// Returns false when there is nothing to do or the user declined.
fn confirm_gitignore_update(
    label: &str,
    source: &str,
    path: &std::path::Path,
    diff: &GitignoreDiff,
    yes: bool,
) -> bool {
    if diff.in_sync {
        output::success(&format!(
            "{label} is in sync with the {source}: {}",
            path.display()
        ));
        return false;
    }

    output::info(&format!("{label} ({}):", path.display()));
    for pattern in &diff.to_add {
        output::diff_add(pattern);
    }
    for pattern in &diff.to_remove {
        output::diff_remove(pattern);
    }

    if yes {
        return true;
    }
    println!();
    output::prompt(&format!("Update {}? [Y/n]", label.to_lowercase()));
    use std::io::Write;
    std::io::stdout().flush().unwrap();
    let mut input = String::new();
    std::io::stdin().read_line(&mut input).unwrap();
    let input = input.trim().to_lowercase();
    if !input.is_empty() && input != "y" && input != "yes" {
        output::info(&"Aborted");
        return false;
    }
    true
}

/// Print one gitignore's path and how its managed section differs from the config.
fn print_gitignore_status(path: &std::path::Path, diff: &GitignoreDiff, in_sync_msg: &str) {
    output::info(&format!("Path: {}", path.display()));
    if diff.in_sync {
        output::success_detail(in_sync_msg);
    } else {
        output::failure("Out of sync:");
        for pattern in &diff.to_add {
            println!("    {} {} (missing)", "+".green(), pattern);
        }
        for pattern in &diff.to_remove {
            println!("    {} {} (extra)", "-".red(), pattern);
        }
    }
}

fn handle_hook(command: HookCommands, settings: &Settings) -> rsenv::cli::CliResult<()> {
    // Extract dir override from command and determine target directory
    let dir_override = match &command {
        HookCommands::Install { dir, .. } => dir.clone(),
        HookCommands::Remove { dir } => dir.clone(),
        HookCommands::Status { dir } => dir.clone(),
    };

    // Default: base_dir (e.g., ~/.rsenv where .git typically lives)
    let target_dir = dir_override.unwrap_or_else(|| settings.base_dir.clone());
    // Any repo other than the base dir is checked as itself, not as the vault store.
    let scope = if target_dir == settings.base_dir {
        HookScope::Vaults
    } else {
        HookScope::Dir
    };

    // Verify target directory exists
    if !target_dir.exists() {
        return Err(rsenv::cli::CliError::Usage(format!(
            "Target directory does not exist: {}",
            target_dir.display()
        )));
    }

    let git_dir = target_dir.join(".git");
    let hooks_dir = git_dir.join("hooks");
    let hook_path = hooks_dir.join("pre-commit");

    match command {
        HookCommands::Install { force, .. } => {
            if !git_dir.exists() {
                return Err(rsenv::cli::CliError::Usage(format!(
                    "Not a git repository: {}",
                    target_dir.display()
                )));
            }

            if hook_path.exists() && !force {
                return Err(rsenv::cli::CliError::Usage(format!(
                    "Pre-commit hook already exists: {}\nUse --force to overwrite.",
                    hook_path.display()
                )));
            }

            // Create hooks directory if needed
            std::fs::create_dir_all(&hooks_dir).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                    rsenv::application::ApplicationError::OperationFailed {
                        context: format!("create hooks dir: {}", hooks_dir.display()),
                        source: Box::new(e),
                    },
                ))
            })?;

            // Write hook file
            std::fs::write(&hook_path, pre_commit_hook(scope)).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                    rsenv::application::ApplicationError::OperationFailed {
                        context: format!("write hook: {}", hook_path.display()),
                        source: Box::new(e),
                    },
                ))
            })?;

            // Make executable (Unix)
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&hook_path)
                    .map_err(|e| {
                        rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                            rsenv::application::ApplicationError::OperationFailed {
                                context: "get hook permissions".into(),
                                source: Box::new(e),
                            },
                        ))
                    })?
                    .permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&hook_path, perms).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                        rsenv::application::ApplicationError::OperationFailed {
                            context: "set hook permissions".into(),
                            source: Box::new(e),
                        },
                    ))
                })?;
            }

            output::success(&format!(
                "Installed pre-commit hook: {}",
                hook_path.display()
            ));
            output::info("Hook will block commits when unencrypted files exist in any vault.");
        }
        HookCommands::Remove { .. } => {
            if !hook_path.exists() {
                output::info("No pre-commit hook found");
                return Ok(());
            }

            // Check if it's our hook
            let content = std::fs::read_to_string(&hook_path).unwrap_or_default();
            if !content.contains("rsenv pre-commit hook") {
                return Err(rsenv::cli::CliError::Usage(format!(
                    "Pre-commit hook exists but was not installed by rsenv: {}",
                    hook_path.display()
                )));
            }

            std::fs::remove_file(&hook_path).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(
                    rsenv::application::ApplicationError::OperationFailed {
                        context: format!("remove hook: {}", hook_path.display()),
                        source: Box::new(e),
                    },
                ))
            })?;

            output::success(&format!("Removed pre-commit hook: {}", hook_path.display()));
        }
        HookCommands::Status { .. } => {
            if !git_dir.exists() {
                output::warning(&format!("Not a git repository: {}", target_dir.display()));
                return Ok(());
            }

            if !hook_path.exists() {
                output::info("No pre-commit hook installed");
                output::detail("Run 'rsenv hook install' to install encryption check hook");
            } else {
                let content = std::fs::read_to_string(&hook_path).unwrap_or_default();
                if content.contains("rsenv pre-commit hook") {
                    output::success(&format!(
                        "rsenv pre-commit hook installed: {}",
                        hook_path.display()
                    ));
                } else {
                    output::warning(&format!(
                        "Pre-commit hook exists but not managed by rsenv: {}",
                        hook_path.display()
                    ));
                }
            }
        }
    }

    Ok(())
}

/// Write the whole `swap diff` report - per-entry summary, and the patch below it.
///
/// Everything goes through one writer so the pager receives a single stream.
fn write_diff_report(
    out: &mut impl io::Write,
    diffs: &[rsenv::application::services::SwapEntryDiff],
    display: &impl Fn(&std::path::Path) -> String,
    show_patch: bool,
) -> io::Result<()> {
    use rsenv::application::services::SwapChangeKind;
    use rsenv::cli::diff_render::patch_label;

    for entry in diffs.iter().filter(|e| !e.changes.is_empty()) {
        let entry_label = display(&entry.project_path);
        writeln!(out, "{}", format!("{}:", entry_label).cyan().bold())?;

        for change in &entry.changes {
            // For a flat file the entry root IS the change; show its own path.
            let summary_label = if change.relative_path.as_os_str().is_empty() {
                display(&change.project_path)
            } else {
                change.relative_path.display().to_string()
            };
            let marker = match change.kind {
                SwapChangeKind::Added => "A".green(),
                SwapChangeKind::Deleted => "D".red(),
                SwapChangeKind::Modified => "M".yellow(),
                SwapChangeKind::TypeChanged => "T".yellow(),
            };
            writeln!(out, "  {} {}", marker, summary_label)?;

            if show_patch {
                // The patch header must be project-relative or a viewer cannot open it.
                let label = patch_label(std::path::Path::new(&entry_label), &change.relative_path);
                write_patch(out, change, &label)?;
            }
        }
    }
    Ok(())
}

/// Write the unified diff for one swap change in git's patch format.
///
/// The `diff --git a/X b/X` header and `a/`/`b/` prefixes are what let a diff viewer
/// (delta, diff-so-fancy) recognise this as a git patch and render it accordingly.
///
/// Each side is read only when it is about to be rendered, so a large payload never sits in
/// memory longer than the hunk it produces. Directories and symlinks read as empty, which
/// renders nothing - the summary line above already carries the fact.
fn write_patch(
    out: &mut impl io::Write,
    change: &rsenv::application::services::SwapChange,
    label: &str,
) -> io::Result<()> {
    use rsenv::application::services::SwapChangeKind;
    use rsenv::cli::diff_render;

    let read = |p: &std::path::Path| -> Vec<u8> { std::fs::read(p).unwrap_or_default() };
    let old_label = format!("a/{}", label);
    let new_label = format!("b/{}", label);

    let patch = match change.kind {
        // A file/dir/symlink transition has no meaningful line-level rendering.
        SwapChangeKind::TypeChanged => return Ok(()),
        SwapChangeKind::Added => {
            diff_render::render_unified(&[], &read(&change.project_path), "/dev/null", &new_label)
        }
        SwapChangeKind::Deleted => {
            diff_render::render_unified(&read(&change.baseline_path), &[], &old_label, "/dev/null")
        }
        SwapChangeKind::Modified => {
            if change.is_binary {
                diff_render::binary_marker(&old_label, &new_label)
            } else {
                diff_render::render_unified(
                    &read(&change.baseline_path),
                    &read(&change.project_path),
                    &old_label,
                    &new_label,
                )
            }
        }
    };

    if patch.is_empty() {
        return Ok(());
    }
    writeln!(out, "diff --git a/{} b/{}", label, label)?;
    write!(out, "{}", patch)
}

fn handle_swap(
    command: SwapCommands,
    project_dir_opt: Option<std::path::PathBuf>,
    settings: &Settings,
) -> rsenv::cli::CliResult<()> {
    // For project commands: resolve to cwd if not provided
    // For vault-wide commands: -C overrides vault_base_dir
    let project_dir = project_dir_opt
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap());

    let fs = Arc::new(RealFileSystem);
    let settings = Arc::new(settings.clone());
    let vault_service = Arc::new(VaultService::new(fs.clone(), settings.clone()));
    let vault_service_for_check = vault_service.clone();
    let service = Arc::new(SwapService::new(
        fs,
        vault_service.clone(),
        settings.clone(),
    ));

    match command {
        SwapCommands::In { files } => {
            if files.is_empty() {
                return Err(rsenv::cli::CliError::Usage("no files specified".into()));
            }
            require_main_checkout(&project_dir, |m| {
                rerun_in(m, &format!("swap in {}", join_paths(&files)))
            })?;

            let swapped = service.swap_in(&project_dir, &files).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;

            output::info(&format!("Swapped in {} files:", swapped.len()));
            for file in &swapped {
                output::detail(&format!(
                    "{} <- {}",
                    file.project_path.display(),
                    file.vault_path.display()
                ));
            }
            Ok(())
        }
        SwapCommands::Out {
            files,
            global,
            vault_base,
            allow_borrowed,
        } => {
            // --global walks vaults by their recorded sourceDir, never by the cwd.
            if !global {
                require_main_checkout(&project_dir, |m| {
                    rerun_in(m, format!("swap out {}", join_paths(&files)).trim_end())
                })?;
                let affected = if files.is_empty() {
                    swapped_in_paths(&service, &project_dir)?
                } else {
                    files.clone()
                };
                refuse_if_borrowed(&project_dir, &affected, allow_borrowed)?;
            }
            if global {
                // Global: swap out all vaults
                let vault_base_dir = vault_base.unwrap_or_else(|| settings.vaults_dir());
                warn_unreachable_vaults(&service, &vault_base_dir);

                // Runs unattended, so it warns instead of refusing: a refusal would
                // silently skip a vault, dangling links revive on the next swap-in.
                if let Ok(statuses) = service.status_all_vaults(&vault_base_dir) {
                    for status in &statuses {
                        let Some(project) = &status.project_path else {
                            continue;
                        };
                        let paths: Vec<_> = status
                            .active_swaps
                            .iter()
                            .map(|f| f.project_path.clone())
                            .collect();
                        for b in borrowers_in(project, &paths).unwrap_or_default() {
                            let names: Vec<_> =
                                b.paths.iter().map(|p| p.display().to_string()).collect();
                            output::warning(&format!(
                                "{}: linked worktree {} borrows {}; its links dangle until the next swap in",
                                status.vault_id,
                                b.dir.display(),
                                names.join(", ")
                            ));
                        }
                    }
                }

                let outcome = service.swap_out_all_vaults(&vault_base_dir).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;
                let results = &outcome.swapped_out;

                if results.is_empty() && outcome.failures.is_empty() {
                    output::info(&"No active swaps across all vaults");
                } else if !results.is_empty() {
                    output::info(&format!("Swapped out files in {} vaults:", results.len()));
                    for status in results {
                        output::detail(&format!(
                            "{}: {} files",
                            status.vault_id,
                            status.active_swaps.len()
                        ));
                    }
                }
                if !outcome.failures.is_empty() {
                    return Err(rsenv::cli::CliError::VaultsFailed(
                        outcome
                            .failures
                            .iter()
                            .map(|(vault, e)| (vault.clone(), e.to_string()))
                            .collect(),
                    ));
                }
                Ok(())
            } else if files.is_empty() {
                // Vault-level (default): swap out all files in current project's vault
                let swapped = service.swap_out_vault(&project_dir).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;

                if swapped.is_empty() {
                    output::info(&"No files swapped in");
                } else {
                    output::info(&format!("Swapped out {} files:", swapped.len()));
                    for file in &swapped {
                        output::detail(&file.project_path.display());
                    }
                }
                Ok(())
            } else {
                // File-level: swap out specific files
                let swapped = service.swap_out(&project_dir, &files).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;

                output::info(&format!("Swapped out {} files:", swapped.len()));
                for file in &swapped {
                    output::detail(&format!(
                        "{} (restored original)",
                        file.project_path.display()
                    ));
                }
                Ok(())
            }
        }
        SwapCommands::Init { files } => {
            if files.is_empty() {
                return Err(rsenv::cli::CliError::Usage("no files specified".into()));
            }
            require_main_checkout(&project_dir, |m| {
                rerun_in(m, &format!("swap init {}", join_paths(&files)))
            })?;

            let initialized = service.swap_init(&project_dir, &files).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;

            output::info(&format!(
                "Initialized {} files in vault:",
                initialized.len()
            ));
            for file in &initialized {
                output::detail(&format!(
                    "{} -> {}",
                    file.project_path.display(),
                    file.vault_path.display()
                ));
            }
            Ok(())
        }
        SwapCommands::Status {
            absolute,
            global,
            silent,
            vault_base,
        } => {
            if global {
                // Global: show status across all vaults
                let vault_base_dir = vault_base.unwrap_or_else(|| settings.vaults_dir());

                let statuses = service.status_all_vaults(&vault_base_dir).map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;

                let has_active = !statuses.is_empty();

                if silent {
                    if has_active {
                        std::process::exit(1);
                    }
                    return Ok(());
                }

                warn_unreachable_vaults(&service, &vault_base_dir);
                if statuses.is_empty() {
                    output::info(&"No active swaps across all vaults");
                } else {
                    output::header("Active Swaps:");
                    for status in &statuses {
                        println!();
                        output::info(&format!("{}:", status.vault_id));
                        for file in &status.active_swaps {
                            let display_path = status
                                .project_path
                                .as_ref()
                                .filter(|_| !absolute)
                                .and_then(|p| file.project_path.strip_prefix(p).ok())
                                .map(|p| p.to_path_buf())
                                .unwrap_or_else(|| file.project_path.clone());
                            let hostname = match &file.state {
                                rsenv::domain::SwapState::In { hostname } => hostname,
                                _ => "unknown",
                            };
                            let marker = format!("in ({})", hostname).green();
                            output::detail(&format!("{} [{}]", display_path.display(), marker));
                        }
                    }
                }
                Ok(())
            } else if silent {
                // Project-level silent: exit code only (0=clean, 1=dirty, 2=unmanaged)
                match vault_service_for_check.get(&project_dir) {
                    Ok(Some(_)) => {
                        let status = service.status_quiet(&project_dir).map_err(|e| {
                            rsenv::cli::CliError::Infra(
                                rsenv::infrastructure::InfraError::Application(e),
                            )
                        })?;
                        let has_active = status
                            .iter()
                            .any(|f| matches!(&f.state, rsenv::domain::SwapState::In { .. }));
                        if has_active {
                            std::process::exit(1);
                        }
                        Ok(()) // exit 0: clean
                    }
                    _ => std::process::exit(rsenv::exitcode::UNMANAGED),
                }
            } else {
                // Project-level: show status for current project. In a linked worktree the
                // vault's state is main's; the quiet variant skips the sourceDir check,
                // whose reconnect advice would re-point the vault at the worktree.
                let linked_main =
                    match rsenv::application::worktree::detect(&RealCommandRunner, &project_dir) {
                        Ok(Checkout::Linked { main_dir, .. }) => Some(main_dir),
                        _ => None,
                    };
                let status = match &linked_main {
                    Some(_) => service.status_quiet(&project_dir),
                    None => service.status(&project_dir),
                }
                .map_err(|e| {
                    rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
                })?;
                if let Some(main) = &linked_main {
                    output::info(&format!(
                        "(linked worktree: showing the state of {})",
                        main.display()
                    ));
                }

                if status.is_empty() {
                    output::info(&"No swappable files found");
                    return Ok(());
                }

                output::header("Swap Status:");
                for file in &status {
                    let display_path = if absolute {
                        file.project_path.display().to_string()
                    } else {
                        file.project_path
                            .strip_prefix(&project_dir)
                            .unwrap_or(&file.project_path)
                            .display()
                            .to_string()
                    };
                    let state_str = match &file.state {
                        rsenv::domain::SwapState::Out => "out".red(),
                        rsenv::domain::SwapState::In { hostname } => {
                            format!("in ({})", hostname).green()
                        }
                    };
                    println!("  {} [{}]", display_path, state_str);
                }
                Ok(())
            }
        }
        SwapCommands::Sync { files, force } => {
            require_main_checkout(&project_dir, |m| {
                let force = if force { "--force " } else { "" };
                rerun_in(
                    m,
                    format!("swap sync {force}{}", join_paths(&files)).trim_end(),
                )
            })?;
            let synced = service.sync(&project_dir, &files, force).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;
            if synced.is_empty() {
                output::info(&"No files swapped in - nothing to sync");
                return Ok(());
            }
            output::info(&format!("Synced {} entries:", synced.len()));
            for file in &synced {
                output::detail(&format!(
                    "{} -> {}",
                    file.project_path.display(),
                    file.vault_path.display()
                ));
            }
            Ok(())
        }
        SwapCommands::Diff {
            files,
            patch: _,
            stat,
            no_pager,
            absolute,
            silent,
        } => {
            // Unmanaged is decided before touching swap state, as `status --silent` does.
            if vault_service_for_check
                .get(&project_dir)
                .ok()
                .flatten()
                .is_none()
            {
                if silent {
                    std::process::exit(rsenv::exitcode::UNMANAGED);
                }
                return Err(rsenv::cli::CliError::Infra(
                    rsenv::infrastructure::InfraError::Application(
                        rsenv::application::ApplicationError::VaultNotInitialized(project_dir),
                    ),
                ));
            }

            let diffs = service.diff(&project_dir, &files).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;

            let has_changes = diffs
                .iter()
                .any(|d| d.project_root_missing || !d.changes.is_empty());

            if silent {
                if has_changes {
                    std::process::exit(1);
                }
                return Ok(());
            }

            if diffs.is_empty() {
                // Distinguish "nothing is swapped in" from "your path matched no swap unit" -
                // conflating them makes the command look broken.
                if files.is_empty() {
                    output::info(&"No files swapped in - nothing to diff");
                } else {
                    output::info(&"No swapped-in entry matches the given path(s)");
                }
                return Ok(());
            }

            let display = |path: &std::path::Path| -> String {
                if absolute {
                    path.display().to_string()
                } else {
                    path.strip_prefix(&project_dir)
                        .unwrap_or(path)
                        .display()
                        .to_string()
                }
            };

            // Shown even without changes: the next sync of these entries will refuse.
            for entry in diffs.iter().filter(|e| e.vault_changed) {
                output::warning(&format!(
                    "{}: vault copy changed since the last sync; `rsenv swap sync` will \
                     refuse it (`--force` makes the project content win)",
                    display(&entry.project_path)
                ));
            }

            if !has_changes {
                output::info(&"No changes since the last swap-in or sync");
                return Ok(());
            }

            // Warnings go to stderr, outside the paged stream, so they stay visible.
            for entry in diffs.iter().filter(|e| e.project_root_missing) {
                output::warning(&format!(
                    "{}: entry missing from project (interrupted swap-in?)",
                    display(&entry.project_path)
                ));
            }

            // The patch is the default view, as in `git diff`; --stat asks for the
            // summary alone, and only a patch is worth paging.
            let show_patch = !stat;
            let mut out = rsenv::cli::pager::Pager::new(show_patch && !no_pager);
            let rendered = write_diff_report(&mut out, &diffs, &display, show_patch);
            out.finish();

            rsenv::cli::pager::ignore_broken_pipe(rendered).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::io(
                    "write diff output",
                    e,
                ))
            })?;
            Ok(())
        }
        SwapCommands::Log {
            files,
            patch,
            no_pager,
        } => {
            use std::io::{IsTerminal, Write};

            let log_service = rsenv::application::services::SwapLogService::new(
                service.clone(),
                Arc::new(RealCommandRunner),
            );
            let opts = rsenv::application::services::LogOptions {
                patch,
                color: std::io::stdout().is_terminal(),
            };
            let text = log_service.log(&project_dir, &files, &opts).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;
            if text.is_empty() {
                output::info(&"No commits touch these swap entries");
                return Ok(());
            }

            let mut out = rsenv::cli::pager::Pager::new(!no_pager);
            let written = out.write_all(text.as_bytes());
            out.finish();
            rsenv::cli::pager::ignore_broken_pipe(written).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::io(
                    "write log output",
                    e,
                ))
            })?;
            Ok(())
        }
        SwapCommands::Delete {
            files,
            yes,
            allow_borrowed,
        } => {
            if files.is_empty() {
                return Err(rsenv::cli::CliError::Usage("no files specified".into()));
            }
            require_main_checkout(&project_dir, |m| {
                rerun_in(m, &format!("swap delete {}", join_paths(&files)))
            })?;
            refuse_if_borrowed(&project_dir, &files, allow_borrowed)?;

            let plan = service.plan_delete(&project_dir, &files).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;

            if !yes {
                output::header("Will delete from vault:");
                for entry in &plan {
                    output::detail(&describe_swap_deletion(entry));
                    if entry.modified {
                        output::detail(
                            &"      ⚠ modified since swap-in — those edits are lost".yellow(),
                        );
                    }
                }
                if !confirm_or_abort()? {
                    return Ok(());
                }
            }

            service.apply_delete(&project_dir, &plan).map_err(|e| {
                rsenv::cli::CliError::Infra(rsenv::infrastructure::InfraError::Application(e))
            })?;

            output::info(&format!("Deleted {} entries from vault:", plan.len()));
            for entry in &plan {
                match (entry.swapped_in(), entry.backup_path.is_some()) {
                    (true, true) => output::detail(&format!(
                        "{}  (original restored)",
                        entry.relative.display()
                    )),
                    (true, false) => output::detail(&format!(
                        "{}  (swapped-in content removed, there was no original)",
                        entry.relative.display()
                    )),
                    (false, _) => output::detail(&entry.relative.display()),
                }
            }
            Ok(())
        }
    }
}

fn generate_completions(shell: clap_complete::Shell) {
    let mut cmd = Cli::command();
    clap_complete::generate(shell, &mut cmd, "rsenv", &mut io::stdout());
}

/// Generate vimscript for grid layout of env file branches.
///
/// Each branch (leaf → root chain) becomes a column.
/// Files within each column are stacked vertically.
fn create_vimscript(branches: &[Vec<std::path::PathBuf>]) -> String {
    let mut script = String::new();

    for (col_idx, col_files) in branches.iter().enumerate() {
        if col_files.is_empty() {
            continue;
        }

        if col_idx == 0 {
            // First column: start with 'edit' for the first file
            script.push_str(&format!("edit {}\n", col_files[0].display()));
        } else {
            // Subsequent columns: split and move right
            script.push_str(&format!("split {}\n", col_files[0].display()));
            script.push_str("wincmd L\n");
        }

        // Rest of files in this column: add as vertical splits
        for file in &col_files[1..] {
            script.push_str(&format!("split {}\n", file.display()));
        }
    }

    // Equalize window sizes and jump to top-left
    script.push_str("\nwincmd =\n");
    script.push_str("1wincmd w\n");

    script
}
