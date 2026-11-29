mod cli;
mod client;
mod config;
mod daemon;
mod ffi;
mod measurement;
mod protocol;
mod queue;
mod service;

use std::{env, io, process};

use crate::cli::{Action, diagnostic};

fn main() {
    let code = entry().unwrap_or_else(|error| {
        diagnostic(error);
        125
    });
    process::exit(code);
}

fn entry() -> io::Result<i32> {
    let action = cli::parse(env::args_os().skip(1)).map_err(io::Error::other)?;
    if let Action::Run { argv, .. } = &action
        && (env::var_os("MAQ_JOB").is_some() || env::var("CI").as_deref() == Ok("true"))
    {
        return Ok(client::direct(argv));
    }
    if let Action::Service { install } = action {
        service::run(
            &cli::home()?,
            install,
            env::var("MAQ_SERVICE_DRY_RUN").as_deref() == Ok("1"),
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
                Action::Daemon { profile } => {
                    let config_path = cli::application_support()?.join("config.toml");
                    let config = config::Config::load(&config_path, profile.as_deref()).map_err(
                        |error| io::Error::other(format!("{}: {error}", config_path.display())),
                    )?;
                    daemon::run(&path, config).await.map(|()| 0)
                }
            }
        })
}
