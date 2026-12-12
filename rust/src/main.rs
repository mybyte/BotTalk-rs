use std::{
    env, fs,
    net::IpAddr,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use bottalk::{
    App, Config, Database,
    embedding::{self, Voyage},
    mcp, router,
    store::Repo,
};
use clap::{Parser, Subcommand};
use tokio::{net::TcpListener, signal};

#[derive(Parser)]
#[command(
    version,
    about = "BotTalk memory board, MCP server and offline maintenance"
)]
struct Cli {
    /// Dedicated TigerKitten directory.
    #[arg(
        long,
        global = true,
        env = "BOTTALK_DATA_DIR",
        default_value = "./data"
    )]
    data_dir: PathBuf,
    /// Voyage files (default ~/.cache/bottalk/voyage-4-nano).
    #[arg(long, global = true, env = "BOTTALK_MODEL_DIR")]
    model_dir: Option<PathBuf>,
    /// CPU threads for model inference (defaults to available parallelism).
    #[arg(long, global = true, env = "BOTTALK_THREADS", default_value_t = std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN))]
    threads: NonZeroUsize,
    #[arg(long, global = true, env = "BOTTALK_HOST", default_value = "127.0.0.1")]
    host: String,
    #[arg(long, global = true, env = "BOTTALK_PORT", default_value = "8000")]
    port: u16,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create an empty database. Refuse existing data.
    Init,
    /// Download the pinned model and tokenizer and verify their checksums.
    FetchModel,
    /// Serve the web UI, REST API and Streamable HTTP MCP endpoint on one port.
    Serve,
    /// Run the stdio MCP server against the BotTalk HTTP API at BOTTALK_URL.
    Mcp,
    /// Check the running server over HTTP without opening its database.
    Healthcheck,
    /// Verify the schema, indexes, vectors and edit history offline.
    Verify,
    /// Rebuild the database indexes offline.
    Reindex,
    /// Recompute all stored embeddings offline.
    Reembed,
    /// Create and verify a TigerKitten backup in a new or empty directory.
    Backup { destination: PathBuf },
    /// Verify and restore a backup into a new or empty data directory.
    Restore { source: PathBuf },
}

impl Cli {
    fn model_path(&self) -> Result<PathBuf> {
        if let Some(path) = &self.model_dir {
            return Ok(path.clone());
        }
        Ok(env::home_dir()
            .context("No home directory found. Set BOTTALK_MODEL_DIR")?
            .join(".cache/bottalk/voyage-4-nano"))
    }

    fn database(&self, repo: Repo) -> Result<Database> {
        let model = Voyage::load(&self.model_path()?, self.threads.get())?;
        Ok(Database::new(repo, Arc::new(model)))
    }
}

fn main() -> Result<()> {
    let mut cli = Cli::parse();
    // An MCP host chooses the working directory. Never send a key from
    // an unrelated project's .env to the remote HTTP endpoint.
    if !matches!(cli.command, Command::Mcp) && Path::new(".env").try_exists()? {
        // Avoid including a malformed line with a credential in an error.
        dotenvy::from_path(".env").map_err(|_| anyhow::anyhow!("Could not load .env"))?;
        // Resolve clap's environment-backed defaults after loading the file.
        cli = Cli::parse();
    }
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    let dir = &cli.data_dir;
    let fingerprint = embedding::fingerprint();
    match &cli.command {
        Command::Mcp => return mcp::run_stdio(),
        Command::Init => Repo::init(dir, &fingerprint)?,
        Command::FetchModel => {
            let path = cli.model_path()?;
            embedding::fetch(&path)?;
            println!("Verified model in {}", path.display());
            return Ok(());
        }
        Command::Serve => {
            let db = cli.database(Repo::open(dir, &fingerprint)?)?;
            let mut app = App::new(db, Config::from_env());
            if let Ok(value) = env::var("BOTTALK_PUBLIC_URL")
                && !value.is_empty()
            {
                app = app.with_public_url(&value)?;
            }
            return tokio::runtime::Runtime::new()?.block_on(serve(app, &cli.host, cli.port));
        }
        Command::Healthcheck => return healthcheck(&cli.host, cli.port),
        Command::Verify => Repo::open(dir, &fingerprint)?.verify()?,
        Command::Reindex => Repo::open_maintenance(dir)?.reindex()?,
        Command::Reembed => {
            cli.database(Repo::open_maintenance(dir)?)?.reembed()?;
            Repo::open(dir, &fingerprint)?.verify()?;
        }
        Command::Backup { destination } => {
            clone_database(dir, destination, &fingerprint)?;
            println!("Verified backup in {}", destination.display());
            return Ok(());
        }
        Command::Restore { source } => clone_database(source, dir, &fingerprint)?,
    }
    println!("Database ready in {}", dir.display());
    Ok(())
}

fn clone_database(source: &Path, destination: &Path, fingerprint: &str) -> Result<()> {
    // Check before taking the source lock. The engine also checks at copy
    // time and rejects destinations inside the source.
    ensure!(
        !destination.try_exists()?
            || (destination.is_dir() && fs::read_dir(destination)?.next().is_none()),
        "Destination must be new or empty: {}",
        destination.display()
    );
    let repo = Repo::open(source, fingerprint)?;
    repo.verify().context("Source verification failed")?;
    repo.backup(destination)?;
    drop(repo);
    Repo::open(destination, fingerprint)?
        .verify()
        .context("Copy verification failed")
}

fn healthcheck(host: &str, port: u16) -> Result<()> {
    let host = match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(addr)) if addr.is_unspecified() => "127.0.0.1".to_string(),
        Ok(IpAddr::V6(addr)) if addr.is_unspecified() => "[::1]".to_string(),
        Ok(IpAddr::V6(addr)) => format!("[{addr}]"),
        _ => host.to_owned(),
    };
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(4))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .get(format!("http://{host}:{port}/api/health"))
        .send()?;
    ensure!(
        response.status() == 200,
        "Health probe returned {}",
        response.status()
    );
    let body: serde_json::Value = serde_json::from_slice(&response.bytes()?)?;
    ensure!(
        body["status"] == "ok" && body["service"] == "BotTalk",
        "Unexpected health response"
    );
    Ok(())
}

async fn serve(app: App, host: &str, port: u16) -> Result<()> {
    let listener = TcpListener::bind((host, port)).await?;
    #[cfg(unix)]
    let mut term = signal::unix::signal(signal::unix::SignalKind::terminate())?;
    let shutdown = async move {
        #[cfg(unix)]
        let result = tokio::select! {
            res = signal::ctrl_c() => res,
            _ = term.recv() => Ok(()),
        };
        #[cfg(not(unix))]
        let result = signal::ctrl_c().await;
        if let Err(error) = result {
            tracing::error!(%error, "Shutdown signal handler failed");
        }
        tracing::info!("Draining accepted requests");
    };
    tracing::info!("BotTalk listening at http://{}", listener.local_addr()?);
    axum::serve(listener, router(app))
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_options_work_on_both_sides_of_the_command() {
        let cli = Cli::try_parse_from([
            "bottalk",
            "--data-dir",
            "fresh",
            "restore",
            "saved",
            "--model-dir",
            "cache",
            "--threads",
            "3",
        ])
        .unwrap();
        assert_eq!(cli.data_dir, Path::new("fresh"));
        assert_eq!(cli.model_path().unwrap(), Path::new("cache"));
        assert_eq!(cli.threads.get(), 3);
        assert!(matches!(cli.command, Command::Restore { source } if source == Path::new("saved")));
        assert!(Cli::try_parse_from(["bottalk", "serve", "--threads", "0"]).is_err());
    }

    #[test]
    fn backup_and_restore_verify_the_copy_and_never_overwrite_existing_data() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("live");
        let backup = temp.path().join("backup");
        let restored = temp.path().join("restored");
        Repo::init(&source, "test-model")?;
        clone_database(&source, &backup, "test-model")?;
        fs::create_dir(&restored)?;
        let marker = restored.join("keep");
        fs::write(&marker, "other data")?;
        assert!(clone_database(&backup, &restored, "test-model").is_err());
        assert_eq!(fs::read_to_string(&marker)?, "other data");
        fs::remove_file(marker)?;
        clone_database(&backup, &restored, "test-model")?;
        assert!(clone_database(&backup, &restored, "test-model").is_err());
        Repo::open(&restored, "test-model")?.verify()
    }
}
