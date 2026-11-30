mod cli;
mod client;
mod config;
mod daemon;
mod ffi;
mod log;
mod measurement;
mod protocol;
mod queue;
mod service;

use std::path::{Path, PathBuf};
use std::{env, io, process};

use crate::cli::{Action, diagnostic};
use crate::config::Config;

fn main() {
    let code = entry().unwrap_or_else(|error| {
        diagnostic(error);
        125
    });
    process::exit(code);
}

fn entry() -> io::Result<i32> {
    let action = match cli::parse(env::args_os().skip(1)) {
        Ok(action) => action,
        Err(error) if error.use_stderr() => {
            diagnostic(error.render());
            return Ok(125);
        }
        Err(help) => {
            help.print()?;
            return Ok(0);
        }
    };
    if let Action::Run { argv, .. } = &action
        && (env::var_os("MAQ_JOB").is_some() || env::var("CI").as_deref() == Ok("true"))
    {
        return Ok(client::direct(argv));
    }
    if let Action::Service { operation } = action {
        let home = cli::home()?;
        let operation = match operation {
            cli::Service::Install { log, purge } => service::Operation::Install {
                log: load_config(None, log)?.log_path(&home),
                purge,
            },
            cli::Service::Uninstall { purge } => service::Operation::Uninstall { purge },
        };
        service::run(
            &home,
            &operation,
            env::var("MAQ_SERVICE_DRY_RUN").as_deref() == Ok("1"),
            &cli::confirm_delete,
        )?;
        return Ok(0);
    }
    let path = cli::socket_path()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            match action {
                Action::Run { mem, argv } => client::run(&path, mem, &argv).await,
                Action::Status { json } => client::status(&path, json).await.map(|()| 0),
                Action::Service { .. } => unreachable!("service runs before the socket runtime"),
                // Under the service, stderr is the log file: stamp and cap this line too.
                Action::Daemon { profile, log } => {
                    // The config may be what failed: the plist's `--log`, else the default.
                    let failure_log = cli::home().ok().map(|home| {
                        let defaults = Config::default();
                        Config {
                            log_file: log.clone().unwrap_or(defaults.log_file.clone()),
                            ..defaults
                        }
                        .log_path(&home)
                    });
                    Ok(daemon(&path, profile, log).await.map_or_else(
                        |error| {
                            log::startup_failure(&error, failure_log);
                            125
                        },
                        |()| 0,
                    ))
                }
            }
        })
}

async fn daemon(
    path: &Path,
    profile: Option<config::Profile>,
    log: Option<PathBuf>,
) -> io::Result<()> {
    daemon::run(path, load_config(profile, log)?).await
}

/// The command line's `--profile` and `--log` win over the config's keys.
fn load_config(profile: Option<config::Profile>, log: Option<PathBuf>) -> io::Result<Config> {
    let config_path = cli::application_support()?.join("config.toml");
    Config::load(&config_path, profile, log)
        .map_err(|error| io::Error::other(format!("{}: {error}", config_path.display())))
}
