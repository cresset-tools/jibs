//! Jibs Client - CLI for database imports
//!
//! This binary handles:
//! - Parsing .jibs DSL files or JSON configuration files
//! - Resolving variables and evaluating conditions
//! - Managing SSH connections to remote hosts
//! - Uploading server binary (CAS-based)
//! - Coordinating data transfer
//! - Loading data into local MySQL

mod checkpoint;
mod dry_run;
mod dump;
mod error;
mod export;
mod foreign_keys;
mod import;
mod load;
mod loader;
mod preserve;
mod protocol;
mod report;
mod sql;
mod triggers;
mod views;
mod json_config;
mod metrics;
mod progress;
mod resolver;
mod server_binary;
mod ssh;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use crate::import::ImportConfig;

#[derive(Parser)]
#[command(name = "jibs")]
#[command(about = "Jelle's Importer with Better Speed - A MySQL database import tool")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Import data from a remote database
    Import(ImportArgs),
    /// Fetch specific aggregates with custom where clauses
    Get(GetArgs),
    /// Parse and validate a config file (.jibs or .json)
    Check(CheckArgs),
    /// Show resolved execution plan (for debugging)
    Plan(PlanArgs),
    /// Load a .jibsdump file or URL into a local database (parallel)
    Load(LoadArgs),
    /// Print the .jibsdump format version this build writes. It also loads
    /// the version before it.
    DumpFormatVersion,
}

/// Where `import <path>` looks for files
#[derive(Args)]
struct SearchPathArgs {
    /// Directory to look up `import <path>` files in (can be repeated; searched
    /// in order, before the directories in JIBS_PATH)
    #[arg(short = 'I', long = "include-path", value_name = "DIR")]
    include_path: Vec<PathBuf>,
}

impl SearchPathArgs {
    fn dirs(&self) -> Vec<PathBuf> {
        resolver::search_path(&self.include_path)
    }
}

/// Common connection arguments shared between import and get
#[derive(Args)]
struct ConnectionArgs {
    /// Remote host in format user@host (set the SSH port with --port)
    #[arg(long)]
    host: String,

    /// Remote MySQL connection URL (on the remote server)
    #[arg(long, default_value = "mysql://root@localhost:3306")]
    remote_mysql: String,

    /// Local MySQL connection URL
    #[arg(long, default_value = "mysql://root@localhost:3306")]
    local_mysql: String,

    /// Variable assignments (can be repeated)
    #[arg(long = "var", value_parser = parse_var)]
    vars: Vec<(String, String)>,

    /// Path to JSON file with variable values
    #[arg(long = "var-file")]
    var_file: Option<PathBuf>,

    /// Number of parallel server-side workers
    #[arg(long, default_value = "1")]
    parallel: usize,

    /// Number of parallel local MySQL loader workers (defaults to --parallel if not set)
    #[arg(long)]
    client_parallel: Option<usize>,

    /// Disable compression (compression is enabled by default)
    #[arg(long)]
    no_compress: bool,

    /// Path to SSH private key
    #[arg(long)]
    identity: Option<PathBuf>,

    /// SSH port (default: 22)
    #[arg(long, default_value = "22")]
    port: u16,

    /// Strict host key checking: reject unknown host keys
    #[arg(long, conflicts_with_all = ["accept_new_host_keys", "no_host_key_checking"])]
    strict_host_key_checking: bool,

    /// Automatically accept and save new host keys (but reject mismatches)
    #[arg(long, conflicts_with_all = ["strict_host_key_checking", "no_host_key_checking"])]
    accept_new_host_keys: bool,

    /// Disable host key checking entirely (insecure, not recommended)
    #[arg(long, conflicts_with_all = ["strict_host_key_checking", "accept_new_host_keys"])]
    no_host_key_checking: bool,

    /// Maximum message size in bytes (default: 100MB)
    #[arg(long, default_value = "104857600")]
    max_message_size: usize,

    /// Print detailed timing metrics after import
    #[arg(long)]
    metrics: bool,

    /// Print a report of slowest tables after import
    #[arg(long)]
    report: bool,
}

#[derive(Args)]
struct ImportArgs {
    /// Path to the configuration file (.jibs or .json) - imports all tables if not provided
    config: Option<PathBuf>,

    #[command(flatten)]
    search_path: SearchPathArgs,

    #[command(flatten)]
    connection: ConnectionArgs,

    /// Resume a previously interrupted import
    #[arg(long, conflicts_with = "clean")]
    resume: bool,

    /// Show what would be imported without touching the local database
    #[arg(long, conflicts_with_all = ["resume", "clean"])]
    dry_run: bool,

    /// Clean up backup tables from a previous interrupted import and start fresh
    #[arg(long, conflicts_with = "resume")]
    clean: bool,

    /// Write the import to a .jibsdump file instead of loading into a local
    /// database (ignores --local-mysql). Load it later with `jibs load`.
    #[arg(long, conflicts_with_all = ["resume", "clean", "dry_run"])]
    dump_to: Option<PathBuf>,

    /// Load into the tables that already exist instead of dropping and
    /// recreating them: rows are merged in (REPLACE), existing foreign keys
    /// and triggers stay, and only tables that are missing are created. For a
    /// target prepared in advance (a schema-only template, a clone of one):
    /// creating tables is most of what an import of a small subset costs. A
    /// table whose columns differ from the source is refused.
    #[arg(long, conflicts_with_all = ["dry_run", "dump_to"])]
    keep_tables: bool,

    /// [TEST] Simulate crash after N tables imported (for testing resume)
    /// Only available with --features test-utils
    #[cfg(feature = "test-utils")]
    #[arg(long)]
    fail_after_tables: Option<usize>,
}

#[derive(Args)]
struct GetArgs {
    /// Path to the configuration file (.jibs or .json)
    config: PathBuf,

    #[command(flatten)]
    search_path: SearchPathArgs,

    #[command(flatten)]
    connection: ConnectionArgs,

    /// Discard state (backup tables, checkpoint) left by a previous interrupted import
    #[arg(long)]
    clean: bool,

    /// Get function invocations: func_name --param1 value1 [func_name2 --param2 value2 ...]
    #[arg(last = true, required = true)]
    queries: Vec<String>,
}

#[derive(Args)]
struct CheckArgs {
    /// Path to the configuration file (.jibs or .json)
    config: PathBuf,

    #[command(flatten)]
    search_path: SearchPathArgs,

    /// Variable assignments (can be repeated); variables without a value or
    /// default are reported and checked with placeholder values
    #[arg(long = "var", value_parser = parse_var)]
    vars: Vec<(String, String)>,

    /// Path to JSON file with variable values
    #[arg(long = "var-file")]
    var_file: Option<PathBuf>,
}

#[derive(Args)]
struct LoadArgs {
    /// Path to a .jibsdump file, `-` to read it from stdin, or an http(s) URL
    /// (e.g. a presigned snapshot) to stream and load without a temp-file hop
    dump: PathBuf,

    /// Local MySQL connection URL
    #[arg(long, default_value = "mysql://root@localhost:3306")]
    local_mysql: String,

    /// Number of parallel loader workers
    #[arg(long, default_value = "4")]
    parallel: usize,

    /// Number of parallel local MySQL loader workers (defaults to --parallel)
    #[arg(long)]
    client_parallel: Option<usize>,

    /// Maximum size of a single dump record in bytes (default: 100MB). Raise it
    /// to match a dump exported with a larger --max-message-size.
    #[arg(long, default_value_t = crate::dump::DEFAULT_MAX_RECORD_SIZE)]
    max_message_size: usize,

    /// Discard leftover state (backup tables, checkpoint) from a previous
    /// interrupted import before loading
    #[arg(long)]
    clean: bool,

    /// Load into the tables that already exist instead of dropping and
    /// recreating them (see `jibs import --keep-tables`)
    #[arg(long)]
    keep_tables: bool,
}

#[derive(Args)]
struct PlanArgs {
    /// Path to the configuration file (.jibs or .json)
    config: PathBuf,

    #[command(flatten)]
    search_path: SearchPathArgs,

    /// Variable assignments (can be repeated)
    #[arg(long = "var", value_parser = parse_var)]
    vars: Vec<(String, String)>,

    /// Path to JSON file with variable values
    #[arg(long = "var-file")]
    var_file: Option<PathBuf>,
}

fn parse_var(s: &str) -> Result<(String, String), String> {
    let parts: Vec<&str> = s.splitn(2, '=').collect();
    if parts.len() != 2 {
        return Err("Variable must be in format name=value".to_string());
    }
    Ok((parts[0].to_string(), parts[1].to_string()))
}

/// Determine host key verification mode from CLI args
fn get_host_key_verification(args: &ConnectionArgs) -> ssh::HostKeyVerification {
    if args.no_host_key_checking {
        ssh::HostKeyVerification::AcceptAll
    } else if args.strict_host_key_checking {
        ssh::HostKeyVerification::Strict
    } else if args.accept_new_host_keys {
        ssh::HostKeyVerification::AcceptNew
    } else {
        ssh::HostKeyVerification::WarnUnknown
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var_os(ssh::ASKPASS_ENV).is_some() {
        ssh::askpass();
    }

    // Initialize logging (routes through MultiProgress when progress bars are active)
    tracing_subscriber::fmt()
        .with_writer(progress::ProgressWriter)
        .with_env_filter(EnvFilter::from_default_env().add_directive("jibs=info".parse()?))
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Import(args) => run_import(args).await,
        Commands::Get(args) => run_get(args).await,
        Commands::Check(args) => run_check(args),
        Commands::Plan(args) => run_plan(args),
        Commands::Load(args) => run_load(args),
        Commands::DumpFormatVersion => {
            println!("{}", crate::dump::FORMAT_VERSION);
            Ok(())
        }
    }
}

async fn run_import(args: ImportArgs) -> Result<()> {
    use jibs_protocol::CompressionMode;

    let compression = if args.connection.no_compress {
        CompressionMode::None
    } else {
        CompressionMode::Auto
    };

    let host_key_verification = get_host_key_verification(&args.connection);

    let config = ImportConfig {
        config_path: args.config, // None = import all tables
        search_path: args.search_path.dirs(),
        remote_host: args.connection.host,
        remote_mysql: args.connection.remote_mysql,
        local_mysql: args.connection.local_mysql,
        vars: args.connection.vars.into_iter().collect(),
        var_file: args.connection.var_file,
        resume: args.resume,
        clean: args.clean,
        dry_run: args.dry_run,
        dump_to: args.dump_to,
        parallel: args.connection.parallel,
        client_parallel: args.connection.client_parallel,
        compression,
        identity_file: args.connection.identity,
        ssh_port: args.connection.port,
        get_invocations: None,
        host_key_verification,
        max_message_size: args.connection.max_message_size,
        collect_metrics: args.connection.metrics,
        keep_tables: args.keep_tables,
        show_report: args.connection.report,
        #[cfg(feature = "test-utils")]
        fail_after_tables: args.fail_after_tables,
    };

    import::run_import(config).await
}

async fn run_get(args: GetArgs) -> Result<()> {
    use jibs_protocol::CompressionMode;

    // Parse get function invocations from trailing args
    let get_invocations = parse_get_invocations(&args.queries)?;

    let compression = if args.connection.no_compress {
        CompressionMode::None
    } else {
        CompressionMode::Auto
    };

    let host_key_verification = get_host_key_verification(&args.connection);

    let config = ImportConfig {
        config_path: Some(args.config), // Required for `get` command
        search_path: args.search_path.dirs(),
        remote_host: args.connection.host,
        remote_mysql: args.connection.remote_mysql,
        local_mysql: args.connection.local_mysql,
        vars: args.connection.vars.into_iter().collect(),
        var_file: args.connection.var_file,
        resume: false,
        clean: args.clean,
        dry_run: false,
        dump_to: None,
        parallel: args.connection.parallel,
        client_parallel: args.connection.client_parallel,
        compression,
        identity_file: args.connection.identity,
        ssh_port: args.connection.port,
        get_invocations: Some(get_invocations),
        host_key_verification,
        max_message_size: args.connection.max_message_size,
        collect_metrics: args.connection.metrics,
        keep_tables: false,
        show_report: args.connection.report,
        #[cfg(feature = "test-utils")]
        fail_after_tables: None,
    };

    import::run_import(config).await
}

/// Load a previously exported .jibsdump file into a local database.
fn run_load(args: LoadArgs) -> Result<()> {
    load::run_load(load::LoadConfig {
        dump_path: args.dump,
        local_mysql: args.local_mysql,
        parallel: args.parallel,
        client_parallel: args.client_parallel,
        max_message_size: args.max_message_size,
        clean: args.clean,
        keep_tables: args.keep_tables,
    })
}

/// Parse get function invocations from command line args.
///
/// Format: func_name [--param1 value1 --param2 value2] [func_name2 ...]
/// Function names don't start with "--", so they act as separators.
fn parse_get_invocations(args: &[String]) -> Result<Vec<import::GetInvocation>> {
    use std::collections::HashMap;

    if args.is_empty() {
        anyhow::bail!("Expected at least one get function name");
    }

    let mut invocations = Vec::new();
    let mut i = 0;

    while i < args.len() {
        // First token should be a function name (not starting with --)
        let func_name = &args[i];
        if func_name.starts_with("--") {
            anyhow::bail!(
                "Expected get function name, got flag '{}'. Function names must not start with '--'",
                func_name
            );
        }
        i += 1;

        // Collect --key value pairs until next function name or end
        let mut params = HashMap::new();
        while i < args.len() && args[i].starts_with("--") {
            let key = args[i]
                .strip_prefix("--")
                .unwrap()
                .to_string();
            i += 1;
            if i >= args.len() {
                anyhow::bail!("Expected value for --{}", key);
            }
            let value = args[i].clone();
            i += 1;
            params.insert(key, value);
        }

        invocations.push(import::GetInvocation {
            func_name: func_name.clone(),
            args: params,
        });
    }

    Ok(invocations)
}

/// Merge --var flags with a --var-file (flags win)
fn collect_vars(
    vars: Vec<(String, String)>,
    var_file: Option<&PathBuf>,
) -> Result<std::collections::HashMap<String, String>> {
    let mut merged: std::collections::HashMap<String, String> = vars.into_iter().collect();
    if let Some(var_file) = var_file {
        let content = std::fs::read_to_string(var_file)
            .with_context(|| format!("cannot read var file {}", var_file.display()))?;
        let file_vars: std::collections::HashMap<String, serde_json::Value> =
            serde_json::from_str(&content)
                .with_context(|| format!("invalid var file {}", var_file.display()))?;
        for (k, v) in file_vars {
            merged.entry(k).or_insert_with(|| match v {
                serde_json::Value::String(s) => s,
                other => other.to_string(),
            });
        }
    }
    Ok(merged)
}

fn run_check(args: CheckArgs) -> Result<()> {
    let vars = collect_vars(args.vars, args.var_file.as_ref())?;

    let extension = args
        .config
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");

    if extension == "json" {
        // Fully parse and validate the JSON config (previously this only
        // checked that the file was syntactically valid JSON)
        let plan = json_config::parse_json_config(&args.config, &vars, &args.search_path.dirs())
            .map_err(|e| anyhow::anyhow!("JSON config error: {}", e))?;
        resolver::validate_plan(&plan, &[])?;
        println!(
            "OK: {} aggregate(s), {} relation(s), {} anonymized table(s)",
            plan.aggregates.len(),
            plan.relations.len(),
            plan.anonymization.len()
        );
        return Ok(());
    }

    // Validate .jibs DSL: parse, then fully resolve. Declared variables
    // without a value get placeholders and are reported below.
    let source = std::fs::read_to_string(&args.config)
        .with_context(|| format!("cannot read jibs file {}", args.config.display()))?;

    let program = match jibs_parser::parse(&source) {
        Ok(program) => program,
        Err(errors) => {
            eprint!("{}", render_parse_errors(&args.config, &source, &errors));
            anyhow::bail!(
                "{} parse error{} in {}",
                errors.len(),
                if errors.len() == 1 { "" } else { "s" },
                args.config.display()
            );
        }
    };
    println!("parsed:   {} statement(s)", program.statements.len());

    let resolved =
        resolver::resolve_lenient(&args.config, &program, &vars, &args.search_path.dirs())?;

    println!(
        "resolved: {} aggregate(s), {} get function(s), {} relation(s), \
         {} anonymized table(s), {} faker pool(s)",
        resolved.plan.aggregates.len(),
        resolved.get_functions.len(),
        resolved.plan.relations.len(),
        resolved.plan.anonymization.len(),
        resolved.plan.fakers.len(),
    );
    println!(
        "post:     {} preserve rule(s), {} set block(s), {} after statement(s)",
        resolved.plan.preserves.len(),
        resolved.plan.sets.len(),
        resolved.plan.after_statements.len(),
    );

    if !resolved.imports.is_empty() {
        println!();
        println!("imports:");
        for import in &resolved.imports {
            println!(
                "  {} -> {} (sha256 {})",
                import.spec,
                import.path.display(),
                import.sha256
            );
        }
    }

    if !resolved.missing_vars.is_empty() {
        println!();
        println!("variables that must be provided at import time (--var/--var-file):");
        let mut missing = resolved.missing_vars.clone();
        missing.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, var_type) in &missing {
            println!("  {}: {:?}", name, var_type);
        }
        let has_bool = missing.iter().any(|(_, t)| matches!(t, jibs_parser::ast::VarType::Bool));
        if has_bool {
            println!(
                "  note: missing bool variables are checked as false, so statements\n  \
                 gated on them with #[when(...)] were not validated"
            );
        }
    }

    println!();
    println!("OK");
    Ok(())
}

/// Render parse errors with source snippets (colored when stderr is a tty)
fn render_parse_errors(
    path: &std::path::Path,
    source: &str,
    errors: &[jibs_parser::ParseError],
) -> String {
    use std::io::IsTerminal;
    jibs_parser::render_errors(
        &path.display().to_string(),
        source,
        errors,
        std::io::stderr().is_terminal(),
    )
}

fn run_plan(args: PlanArgs) -> Result<()> {
    let vars = collect_vars(args.vars, args.var_file.as_ref())?;

    // Detect file type by extension
    let extension = args
        .config
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");

    if extension == "json" {
        // Parse as JSON config
        let plan = json_config::parse_json_config(&args.config, &vars, &args.search_path.dirs())
            .map_err(|e| anyhow::anyhow!("JSON config error: {}", e))?;
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        // Parse as .jibs DSL
        let source = std::fs::read_to_string(&args.config)
            .with_context(|| format!("cannot read jibs file {}", args.config.display()))?;

        let program = jibs_parser::parse(&source).map_err(|errors| {
            eprint!("{}", render_parse_errors(&args.config, &source, &errors));
            anyhow::anyhow!(
                "{} parse error{} in {}",
                errors.len(),
                if errors.len() == 1 { "" } else { "s" },
                args.config.display()
            )
        })?;

        // Resolve the plan
        let resolved = resolver::resolve(&args.config, &program, &vars, &args.search_path.dirs())?;

        // Print the plan as JSON
        println!("{}", serde_json::to_string_pretty(&resolved.plan)?);

        // Print get functions if any
        if !resolved.get_functions.is_empty() {
            println!("\nGet functions:");
            for func in &resolved.get_functions {
                let params: Vec<String> = func
                    .params
                    .iter()
                    .map(|p| {
                        if let Some(default) = &p.default {
                            format!("{}: {:?} = {}", p.name, p.param_type, default.as_string())
                        } else {
                            format!("{}: {:?}", p.name, p.param_type)
                        }
                    })
                    .collect();
                println!("  {}({}) -> {}", func.name, params.join(", "), func.aggregate_name);
                if let Some(where_template) = &func.where_template {
                    println!("    where \"{}\"", where_template);
                }
                if let Some(limit) = &func.limit {
                    match limit {
                        resolver::LimitOverride::Concrete(n) => println!("    limit {}", n),
                        resolver::LimitOverride::Param(p) => println!("    limit ${}", p),
                    }
                }
            }
        }
    };

    Ok(())
}
