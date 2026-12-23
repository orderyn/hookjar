//! The command line.

use std::net::IpAddr;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::receiver::MAX_BODIES_IN_MEMORY;

/// Receives webhooks for your app, saves them, and retries until your app accepts them.
#[derive(Debug, Parser)]
#[command(version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Receive webhooks and save them. Delivering them to your app isn't built yet.
    Listen(ListenArgs),
}

#[derive(Debug, Args)]
pub struct ListenArgs {
    /// Port to listen on. 0 picks a free one.
    #[arg(long, env = "HOOKJAR_PORT", default_value_t = 4000)]
    pub port: u16,

    /// Address to listen on. The default is reachable from this machine only.
    #[arg(long, env = "HOOKJAR_BIND", default_value = "127.0.0.1")]
    pub bind: IpAddr,

    /// Database file [default: hookjar/hookjar.db in your user data folder]
    #[arg(long, env = "HOOKJAR_DB")]
    pub db: Option<PathBuf>,

    /// Largest webhook to accept, such as 500KB or 25MiB.
    #[arg(long, env = "HOOKJAR_MAX_BODY", default_value = "25MiB", value_parser = parse_max_body)]
    pub max_body: usize,
}

fn parse_max_body(text: &str) -> Result<usize, String> {
    let bytes = parse_size(text)?;
    if bytes > MAX_BODIES_IN_MEMORY {
        return Err("must be 256MiB or less".into());
    }
    Ok(bytes)
}

fn parse_size(text: &str) -> Result<usize, String> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let (number, unit) = text.split_at(digits);

    let factor: usize = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kb" => 1_000,
        "mb" => 1_000_000,
        "kib" => 1 << 10,
        "mib" => 1 << 20,
        _ => return Err("use a number with KB, MB, KiB or MiB, such as 25MiB".into()),
    };

    number
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_mul(factor))
        .filter(|&bytes| bytes > 0)
        .ok_or_else(|| "must be a whole number above 0".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn command_line_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("1000"), Ok(1000));
        assert_eq!(parse_size("500KB"), Ok(500_000));
        assert_eq!(parse_size("25MiB"), Ok(25 * 1024 * 1024));
        assert_eq!(parse_size("25 mib"), Ok(25 * 1024 * 1024));

        for bad in [
            "",
            "0",
            "MiB",
            "-1",
            "1.5MB",
            "10 bananas",
            "99999999999999999999",
        ] {
            assert!(parse_size(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn max_body_must_fit_in_memory() {
        assert!(parse_max_body("256MiB").is_ok());
        assert!(parse_max_body("257MiB").is_err());
    }
}
