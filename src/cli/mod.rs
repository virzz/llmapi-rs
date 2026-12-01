//! Command-line interface definitions and dispatch.

use std::{
    io::{self, IsTerminal},
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use clap::{Args, CommandFactory, Parser, Subcommand};
use clap_complete::{Shell, generate};
use comfy_table::Table;

use crate::config::{Config, Provider, ProviderConfig};
use crate::{codex, redact, server};

mod check;
mod models;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

#[derive(Debug, Parser)]
#[command(name = "llmapi", version = env!("CARGO_PKG_VERSION"), disable_version_flag = true)]
pub struct Cmd {
    /// Print version
    #[arg(short = 'v', long, action = clap::ArgAction::Version)]
    version: Option<bool>,
    /// Config file path
    #[arg(short = 'c', long = "config", global = true)]
    pub(crate) config: Option<PathBuf>,

    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Print version
    Version,
    /// Shell completion scripts
    #[clap(alias = "comp")]
    Completion {
        #[arg(help = "shell type")]
        shell: Option<Shell>,
    },
    /// Print an example configuration
    GenerateConfig,
    /// List configured providers
    #[command(visible_aliases = ["ls", "l"])]
    List,
    /// Check provider reachability
    Check(CheckArgs),
    /// List models exposed by a provider
    #[command(visible_alias = "m")]
    Models(ModelsArgs),
    /// Show recorded token usage by provider and model
    Usage(crate::usage::UsageArgs),
    /// Add a provider
    #[clap(visible_alias = "a")]
    Add(AddArgs),
    /// Remove a provider
    #[command(visible_alias = "rm")]
    Remove(RemoveArgs),
    /// Change llmapi settings
    Set(SetArgs),
    /// Start the HTTP server
    Server(ServerArgs),
    /// Manage the service (launchd on macOS, systemd on Linux)
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Daemon(crate::daemon::DaemonArgs),
}

#[derive(Debug, Args)]
pub(crate) struct AddArgs {
    /// Provider name used in HTTP route prefixes
    name: String,
    /// Provider type: openai-chat|chat, openai-responses|responses, anthropic|messages, llmapi, lb
    #[arg(long = "type")]
    provider_type: Provider,
    /// Upstream API base URL (required unless --members is used)
    #[arg(long, required_unless_present = "members", conflicts_with = "members")]
    baseurl: Option<String>,
    /// Comma-separated member providers for --type lb
    #[arg(
        long,
        value_delimiter = ',',
        required_if_eq("provider_type", "lb"),
        conflicts_with_all = ["baseurl", "apikey", "apikey_stdin"]
    )]
    members: Option<Vec<String>>,
    /// Read the upstream API key interactively without echoing it
    #[arg(long, conflicts_with = "apikey_stdin")]
    apikey: bool,
    /// Read the upstream API key from stdin
    #[arg(long = "apikey-stdin", conflicts_with = "apikey")]
    apikey_stdin: bool,
}

#[derive(Debug, Args)]
pub(crate) struct RemoveArgs {
    /// Provider name
    name: String,
}

#[derive(Debug, Args)]
pub(crate) struct CheckArgs {
    /// Provider name (defaults to the configured default)
    provider: Option<String>,
    /// Check every configured provider
    #[arg(short, long, conflicts_with = "provider")]
    all: bool,
    /// Send a minimal completion request with this model instead of listing models
    #[arg(long)]
    model: Option<String>,
    /// Request timeout per provider in seconds
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..))]
    timeout: u64,
}

#[derive(Debug, Args)]
pub(crate) struct ModelsArgs {
    /// Provider name (defaults to the configured default)
    provider: Option<String>,
    /// List models for every configured provider
    #[arg(short, long, conflicts_with = "provider")]
    all: bool,
    /// Request timeout per provider in seconds
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..))]
    timeout: u64,
}

#[derive(Debug, Args)]
pub(crate) struct SetArgs {
    #[command(subcommand)]
    command: SetCommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum SetCommand {
    /// Set the default provider
    Default { provider: String },
}

#[derive(Debug, Args)]
pub(crate) struct ServerArgs {
    /// Override the server listen address from the config file
    #[arg(long)]
    server: Option<String>,
    /// Override the default provider from the config file
    #[arg(long)]
    default: Option<String>,
}

impl ServerArgs {
    fn apply_to(&self, config: &mut Config) -> Result<()> {
        if let Some(default) = &self.default {
            config.set_default(default)?;
        }
        if let Some(server) = &self.server {
            config.server = server.clone();
        }
        Ok(())
    }
}

impl Cmd {
    fn default_config_path() -> PathBuf {
        dirs::home_dir()
            .map(|home| Self::default_config_path_in(&home))
            .unwrap_or_else(|| PathBuf::from(".config/enyo/llmapi.yaml"))
    }

    fn default_config_path_in(home: &Path) -> PathBuf {
        let directory = home.join(".config/enyo");
        for name in ["llmapi.yaml", "llmapi.toml", "llmapi.yml", "llmapi.json"] {
            let path = directory.join(name);
            if path.is_file() {
                return path;
            }
        }
        directory.join("llmapi.yaml")
    }

    fn config_path(&self) -> PathBuf {
        self.config_path_in(Path::new("."))
    }

    fn config_path_in(&self, directory: &Path) -> PathBuf {
        if let Some(path) = &self.config {
            return path.clone();
        }
        for name in ["config.toml", "config.yaml", "config.yml", "config.json"] {
            let path = directory.join(name);
            if path.is_file() {
                return path;
            }
        }
        Self::default_config_path()
    }

    fn list(&self) -> Result<()> {
        let config = self.load_config()?;
        let available = config.injects.codex && codex::available();
        let config = config.with_codex(available);
        print!("{}", format_provider_list(&config));
        Ok(())
    }

    fn add(&self, args: &AddArgs) -> Result<()> {
        let path = self.config_path();
        let mut config = Config::load_for_update(&path)
            .with_context(|| format!("load config {}", path.display()))?;
        let provider = match args.provider_type {
            Provider::Lb => {
                anyhow::ensure!(
                    args.baseurl.is_none() && !args.apikey && !args.apikey_stdin,
                    "lb providers do not accept --baseurl, --apikey or --apikey-stdin"
                );
                let members = args
                    .members
                    .clone()
                    .context("--type lb requires --members")?;
                anyhow::ensure!(!members.is_empty(), "--members cannot be empty");
                ProviderConfig::lb(members)
            }
            provider_type => {
                anyhow::ensure!(args.members.is_none(), "only --type lb accepts --members");
                let baseurl = args
                    .baseurl
                    .clone()
                    .context("non-lb providers require --baseurl")?;
                let api_key = if args.apikey {
                    Some(rpassword::prompt_password("Upstream API key: ")?)
                } else if args.apikey_stdin {
                    anyhow::ensure!(
                        !io::stdin().is_terminal(),
                        "--apikey-stdin requires piped stdin"
                    );
                    let mut key = String::new();
                    io::stdin().read_line(&mut key)?;
                    Some(key.trim_end_matches(['\r', '\n']).to_owned())
                } else {
                    None
                };
                if let Some(key) = &api_key {
                    anyhow::ensure!(!key.is_empty(), "upstream API key cannot be empty");
                }
                ProviderConfig::upstream(
                    provider_type
                        .protocol()
                        .expect("non-lb provider has a protocol"),
                    baseurl,
                    api_key,
                )
            }
        };
        config.add_provider(args.name.clone(), provider)?;
        config
            .save(&path)
            .with_context(|| format!("save config {}", path.display()))?;
        Ok(())
    }

    fn remove(&self, args: &RemoveArgs) -> Result<()> {
        let path = self.config_path();
        let mut config =
            Config::load(&path).with_context(|| format!("load config {}", path.display()))?;
        config.remove_provider(&args.name)?;
        config
            .save(&path)
            .with_context(|| format!("save config {}", path.display()))?;
        Ok(())
    }

    fn set(&self, args: &SetArgs) -> Result<()> {
        let path = self.config_path();
        let mut config = self.load_config()?;
        match &args.command {
            SetCommand::Default { provider } => config.set_default(provider)?,
        }
        config
            .save(&path)
            .with_context(|| format!("save config {}", path.display()))?;
        Ok(())
    }

    fn load_config(&self) -> Result<Config> {
        let path = self.config_path();
        let result = if self.config.is_some() {
            Config::load(&path)
        } else {
            Config::load_for_update(&path)
        };
        result.with_context(|| format!("load config {}", path.display()))
    }

    async fn serve(&self, args: &ServerArgs) -> Result<()> {
        let path = self.config_path();
        let mut config = self.load_config()?;
        args.apply_to(&mut config)?;
        let addr: SocketAddr = config
            .server
            .parse()
            .context("parse server listen address")?;
        server::serve_reloading(
            addr,
            config,
            path,
            args.server.is_some(),
            args.default.clone(),
        )
        .await
    }

    pub async fn execute(&self) -> Result<()> {
        match &self.command {
            Command::Version => {
                println!("llmapi {}", env!("CARGO_PKG_VERSION"));
                Ok(())
            }
            Command::Completion { shell } => {
                let shell = shell.or_else(Shell::from_env).unwrap_or(Shell::Bash);
                generate(shell, &mut Self::command(), "llmapi", &mut io::stdout());
                Ok(())
            }
            Command::GenerateConfig => {
                print!("{}", example_config());
                Ok(())
            }
            Command::List => self.list(),
            Command::Check(args) => self.check(args).await,
            Command::Models(args) => self.models(args).await,
            Command::Usage(args) => {
                let config = self.load_config()?;
                let path = config
                    .usage_db
                    .path()
                    .context("usage recording is disabled in the configuration")?;
                println!("{}", args.report(&path).await?);
                Ok(())
            }
            Command::Add(args) => self.add(args),
            Command::Remove(args) => self.remove(args),
            Command::Set(args) => self.set(args),
            Command::Server(args) => self.serve(args).await,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Command::Daemon(args) => args.execute(),
        }
    }
}

fn example_config() -> &'static str {
    include_str!("../../examples/config.toml")
}

fn format_provider_list(config: &Config) -> String {
    let mut table = Table::new();
    table.set_header(["NAME", "TYPE", "BASEURL / MEMBERS", "DEFAULT"]);
    for (name, provider) in &config.providers {
        let (provider_type, target) = match provider {
            ProviderConfig::Upstream(upstream) => {
                (upstream.protocol.as_str(), redact::url(&upstream.base_url))
            }
            ProviderConfig::Lb(lb) => ("lb", format!("members: {}", lb.members.join(", "))),
        };
        table.add_row([
            name.as_str(),
            provider_type,
            target.as_str(),
            if name == &config.default { "*" } else { "" },
        ]);
    }
    format!("{table}\n")
}
