use chrono::DateTime;
use chrono::Utc;
use clap::Parser;
use std::path::PathBuf;

#[derive(Debug, Parser)]
pub(crate) struct DiagnosticsCommand {
    #[command(subcommand)]
    command: DiagnosticsSubcommand,
}

#[derive(Debug, clap::Subcommand)]
enum DiagnosticsSubcommand {
    /// Show this executable's exact source identity and diagnostic retention policy
    Info,
    /// Export a session and its children along with shared profile metadata
    Export(ExportCommand),
}

#[derive(Debug, Parser)]
struct ExportCommand {
    #[arg(long, value_name = "UUID")]
    session: String,
    /// UTC/RFC3339 start time. Defaults to the previous 24 hours.
    #[arg(long)]
    since: Option<DateTime<Utc>>,
    /// Include selected conversation text, Guardian feedback, and raw log tails
    #[arg(long)]
    include_content: bool,
    /// Output tar.gz outside CODEX_HOME. Existing files are never overwritten.
    #[arg(long)]
    output: Option<PathBuf>,
    /// Override the state database directory when managed/profile settings relocate it
    #[arg(long)]
    sqlite_home: Option<PathBuf>,
    /// Override the logs database directory when it is relocated
    #[arg(long)]
    logs_home: Option<PathBuf>,
    /// Maximum uncompressed evidence size; omissions are recorded in the manifest
    #[arg(long, default_value_t = 128, value_parser = clap::value_parser!(u32).range(1..=4096))]
    max_mib: u32,
}

pub(crate) async fn run(command: DiagnosticsCommand) -> anyhow::Result<()> {
    let home = codex_core::config::find_codex_home()?;
    match command.command {
        DiagnosticsSubcommand::Info => {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "version": codex_build_info::cli_version(),
                    "build": codex_build_info::BuildInfo::get(),
                    "source_id": codex_build_info::harness_source_id(),
                    "codex_home": home,
                    "diagnostics_directory": codex_diagnostics::harness::directory(&home),
                    "retention_days": codex_diagnostics::harness::RETENTION_DAYS,
                    "retention_bytes": codex_diagnostics::harness::MAX_TOTAL_BYTES,
                    "official_updates": "permanently disabled in this custom build",
                }))?
            );
        }
        DiagnosticsSubcommand::Export(args) => {
            let now = Utc::now();
            let output = args.output.unwrap_or_else(|| {
                PathBuf::from(format!(
                    "codex-diagnostics-{}-{}.tar.gz",
                    now.format("%Y%m%dT%H%M%S%.6fZ"),
                    std::process::id()
                ))
            });
            let result =
                codex_diagnostics::export::collect(codex_diagnostics::export::ExportOptions {
                    codex_home: home.to_path_buf(),
                    sqlite_home: args.sqlite_home,
                    logs_home: args.logs_home,
                    session: args.session,
                    since: args.since.unwrap_or(now - chrono::Duration::hours(24)),
                    include_content: args.include_content,
                    max_bytes: args.max_mib as usize * 1024 * 1024,
                    output,
                })
                .await?;
            println!(
                "Saved {} ({} bytes, {} files).",
                result.output.display(),
                result.bytes,
                result.files
            );
            println!(
                "Coverage and collection notices: {}. See manifest.json in the archive.",
                result.notices
            );
        }
    }
    Ok(())
}
