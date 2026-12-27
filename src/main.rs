mod config;
mod errors;
mod freshness;
mod handlers;
mod lifecycle;
mod limits;
mod models;
mod news;
mod presence;
mod pricing;
mod refresh;
mod rqlite;
mod state;
mod ui;
mod util;

use config::{RuntimeConfig, rqlite_client_builder, upstream_client_builder};
use rqlite::RqliteStore;
use state::AppState;
use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream},
    process::ExitCode,
    time::Duration,
};

fn parse_probe_arg(arg: Option<&str>, extra: Option<&str>) -> Result<Option<&'static str>, String> {
    if let Some(unexpected) = extra {
        return Err(format!("unexpected extra argument: {unexpected}"));
    }
    match arg {
        None => Ok(None),
        Some("--healthcheck") => Ok(Some("/health")),
        Some("--readycheck") => Ok(Some("/ready")),
        Some(other) => Err(format!(
            "unsupported argument `{other}` (expected --healthcheck or --readycheck)"
        )),
    }
}

pub(crate) fn probe_local_http(mut address: SocketAddr, path: &str) -> Result<(), String> {
    if address.ip().is_unspecified() {
        address.set_ip(match address.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))
        .map_err(|error| format!("probe connect to {address} failed: {error}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|error| error.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .map_err(|error| error.to_string())?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("probe write to {address}{path} failed: {error}"))?;

    let mut buffer = [0u8; 256];
    let mut filled = 0;
    while filled < buffer.len() {
        let read = stream
            .read(&mut buffer[filled..])
            .map_err(|error| format!("probe read from {address}{path} failed: {error}"))?;
        if read == 0 {
            break;
        }
        filled += read;
        if buffer[..filled].windows(2).any(|window| window == b"\r\n") {
            break;
        }
    }
    let head = std::str::from_utf8(&buffer[..filled])
        .unwrap_or_default()
        .lines()
        .next()
        .unwrap_or_default();
    let status = head
        .strip_prefix("HTTP/1.1 ")
        .or_else(|| head.strip_prefix("HTTP/1.0 "))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("invalid HTTP status line from {address}{path}"))?;
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(format!("{path} probe returned HTTP {status}"))
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    let second = args.next();
    let probe_path = match parse_probe_arg(first.as_deref(), second.as_deref()) {
        Ok(probe) => probe,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(path) = probe_path {
        // Execute container liveness/readiness probes synchronously before
        // initializing tracing, Tokio worker threads, or Rustls client state.
        let config = match RuntimeConfig::from_env() {
            Ok(config) => config,
            Err(error) => {
                eprintln!("invalid configuration: {error}");
                return ExitCode::FAILURE;
            }
        };
        return match probe_local_http(config.bind_address, path) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "bitcoin_price_tracker=info".into()),
        )
        .init();
    let config = match RuntimeConfig::from_env() {
        Ok(config) => config,
        Err(error) => {
            tracing::error!(%error, "invalid configuration");
            return ExitCode::FAILURE;
        }
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("create async runtime");
    let result = runtime.block_on(async {
        let client = upstream_client_builder()
            .build()
            .map_err(|error| format!("HTTP client setup failed: {error}"))?;
        let rqlite_client = rqlite_client_builder()
            .build()
            .map_err(|error| format!("rqlite HTTP client setup failed: {error}"))?;
        let rqlite = RqliteStore::new(rqlite_client, config.rqlite_url.clone());
        rqlite
            .init_schema()
            .await
            .map_err(|error| format!("rqlite schema initialization failed: {error}"))?;
        let listener = tokio::net::TcpListener::bind(config.bind_address)
            .await
            .map_err(|error| format!("failed to bind {}: {error}", config.bind_address))?;
        tracing::info!(
            address = %config.bind_address,
            max_streams = config.max_streams(),
            instance_id = %config.instance_id,
            max_viewers = config.max_viewers,
            "server listening"
        );
        let state = AppState::new(client, rqlite).with_config(config);
        state
            .warm_price_cache()
            .await
            .map_err(|error| format!("rqlite price cache warm-up failed: {error}"))?;
        lifecycle::serve_tracker_until(listener, state, lifecycle::shutdown_signal()).await
    });
    runtime.shutdown_timeout(Duration::from_secs(5));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "application stopped");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod selenium_tests;

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod api_tests;

#[cfg(test)]
mod operations_tests;

#[cfg(test)]
mod load_fixture;
