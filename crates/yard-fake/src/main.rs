//! `yard-fake`: the fake on two ports, for clients' tests and for trying a client by hand.
//!
//! ```text
//! yard-fake [--api ADDR] [--control ADDR] [--config FILE]
//! ```
//!
//! Without `--config` it runs `Config::example()` (tenants `yard` and `other`, tokens such as
//! `yard-full`). A config file is JSON in the same shape. The clock is the system's, moved
//! forward by `POST /control/advance`.

use std::{net::SocketAddr, process::ExitCode};

use yard_fake::{Config, Fake};

fn usage() -> ExitCode {
    eprintln!("usage: yard-fake [--api ADDR] [--control ADDR] [--config FILE] | --version\n  defaults: --api 127.0.0.1:7400 --control 127.0.0.1:7401, and the example config");
    ExitCode::from(2)
}

#[tokio::main]
async fn main() -> ExitCode {
    let mut api: SocketAddr = ([127, 0, 0, 1], 7400).into();
    let mut control: SocketAddr = ([127, 0, 0, 1], 7401).into();
    let mut config = Config::example();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let value = match arg.as_str() {
            "-h" | "--help" => return usage(),
            "--version" => {
                println!("yard-fake {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--api" | "--control" | "--config" => match args.next() {
                Some(v) => v,
                None => return usage(),
            },
            _ => return usage(),
        };
        match arg.as_str() {
            "--api" | "--control" => {
                let Ok(addr) = value.parse() else { return usage() };
                if arg == "--api" { api = addr } else { control = addr }
            }
            _ => match std::fs::read_to_string(&value).map_err(|e| e.to_string()).and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string())) {
                Ok(c) => config = c,
                Err(e) => {
                    eprintln!("yard-fake: {value}: {e}");
                    return ExitCode::FAILURE;
                }
            },
        }
    }
    let fake = match Fake::start_on(config, api, control).await {
        Ok(f) => f,
        Err(e) => {
            eprintln!("yard-fake: {e}");
            return ExitCode::FAILURE;
        }
    };
    println!("yard-fake: API on {}, control on {}", fake.api_url(), fake.control_url());
    let _ = tokio::signal::ctrl_c().await;
    ExitCode::SUCCESS
}
