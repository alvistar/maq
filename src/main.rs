mod cli;
mod client;
mod config;
mod daemon;
mod ffi;
mod measurement;
mod protocol;
mod queue;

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
    let path = cli::socket_path()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            match action {
                Action::Run { mem, argv } => client::run(&path, mem, &argv).await,
                Action::Status { json } => client::status(&path, json).await.map(|()| 0),
                Action::Daemon => daemon::run(&path, config::Config::default())
                    .await
                    .map(|()| 0),
            }
        })
}
