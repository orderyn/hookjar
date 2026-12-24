//! The command line.

use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};

use crate::db;
use crate::receiver::MAX_BODIES_IN_MEMORY;
use crate::target::Target;

/// Receives webhooks for your app, saves them, and retries until your app accepts them.
#[derive(Debug, Parser)]
#[command(version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Receive webhooks, save them, and deliver them to your app.
    Listen(ListenArgs),
    /// Show the newest webhooks and their state.
    List(ListArgs),
    /// Show one webhook: its headers, every try, and its body.
    Show(ShowArgs),
    /// Show whether you missed anything: the server, your app, and what is waiting or failed.
    Status(StatusArgs),
    /// Send a webhook again.
    Replay(ReplayArgs),
}

#[derive(Debug, Args)]
pub struct DbArg {
    /// Database file [default: hookjar/hookjar.db in your user data folder]
    #[arg(long, env = "HOOKJAR_DB")]
    db: Option<PathBuf>,
}

impl DbArg {
    pub fn path(self) -> Result<PathBuf> {
        self.db.map_or_else(db::default_path, Ok)
    }
}

#[derive(Debug, Args)]
pub struct ListenArgs {
    /// Your app's address, such as http://localhost:8080/webhooks.
    #[arg(long, env = "HOOKJAR_FORWARD", value_name = "URL")]
    pub forward: Target,

    /// Port to listen on. 0 picks a free one.
    #[arg(long, env = "HOOKJAR_PORT", default_value_t = 4000)]
    pub port: u16,

    /// Address to listen on. The default is reachable from this machine only.
    #[arg(long, env = "HOOKJAR_BIND", default_value = "127.0.0.1")]
    pub bind: IpAddr,

    #[command(flatten)]
    pub db: DbArg,

    /// How often to try a webhook that your app doesn't accept.
    #[arg(
        long,
        env = "HOOKJAR_MAX_ATTEMPTS",
        default_value_t = 20,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    pub max_attempts: u32,

    /// How long your app has to reply, such as 30s or 2m.
    #[arg(long, env = "HOOKJAR_TIMEOUT", default_value = "30s", value_parser = parse_timeout)]
    pub timeout: Duration,

    /// How many webhooks to send at the same time.
    #[arg(
        long,
        env = "HOOKJAR_CONCURRENCY",
        default_value_t = 10,
        value_parser = clap::value_parser!(u16).range(1..=1000)
    )]
    pub concurrency: u16,

    /// Send webhooks that arrive on this path first. Can be used several times.
    #[arg(
        long,
        env = "HOOKJAR_PRIORITY",
        value_name = "PATH",
        value_delimiter = ',',
        value_parser = parse_path
    )]
    pub priority: Vec<String>,

    /// Largest webhook to accept, such as 500KB or 25MiB.
    #[arg(long, env = "HOOKJAR_MAX_BODY", default_value = "25MiB", value_parser = parse_max_body)]
    pub max_body: usize,

    /// How long to keep webhooks that your app accepted, such as 12h or 7d.
    #[arg(
        long,
        env = "HOOKJAR_KEEP",
        value_name = "TIME",
        default_value = "7d",
        value_parser = parse_time
    )]
    pub keep: Duration,

    /// How long to keep webhooks that failed. Those that still wait are never deleted.
    #[arg(
        long,
        env = "HOOKJAR_KEEP_FAILED",
        value_name = "TIME",
        default_value = "30d",
        value_parser = parse_time
    )]
    pub keep_failed: Duration,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Only webhooks that your app never accepted.
    #[arg(long, conflicts_with = "pending")]
    pub failed: bool,

    /// Only webhooks that still have to be delivered.
    #[arg(long)]
    pub pending: bool,

    /// How many to show at most.
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..))]
    pub limit: u32,

    /// Print JSON, for scripts.
    #[arg(long)]
    pub json: bool,

    #[command(flatten)]
    pub db: DbArg,
}

#[derive(Debug, Args)]
pub struct ShowArgs {
    /// The number that `hookjar list` shows.
    #[arg(value_parser = clap::value_parser!(i64).range(1..))]
    pub id: i64,

    /// Print only the body, exactly as it arrived.
    #[arg(long, conflicts_with = "secrets")]
    pub raw: bool,

    /// Also show passwords, tokens, cookies and the query string.
    #[arg(long)]
    pub secrets: bool,

    #[command(flatten)]
    pub db: DbArg,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    #[command(flatten)]
    pub db: DbArg,
}

#[derive(Debug, Args)]
#[command(
    override_usage = "hookjar replay [--to <URL>] <ID>\n       hookjar replay --failed [--yes]"
)]
pub struct ReplayArgs {
    /// The number that `hookjar list` shows.
    #[arg(
        value_parser = clap::value_parser!(i64).range(1..),
        required_unless_present = "failed"
    )]
    pub id: Option<i64>,

    /// Send all webhooks again that your app never accepted.
    #[arg(long, conflicts_with = "id")]
    pub failed: bool,

    /// Don't ask before sending all failed ones.
    #[arg(long, requires = "failed", conflicts_with = "id")]
    pub yes: bool,

    /// Send it once to this address, as a test. The webhook's state doesn't change.
    #[arg(long, value_name = "URL", conflicts_with = "failed")]
    pub to: Option<Target>,

    #[command(flatten)]
    pub db: DbArg,
}

fn parse_max_body(text: &str) -> Result<usize, String> {
    let bytes = parse_size(text)?;
    if bytes > MAX_BODIES_IN_MEMORY {
        return Err("must be 256MiB or less".into());
    }
    Ok(bytes)
}

fn parse_timeout(text: &str) -> Result<Duration, String> {
    let time = parse_time(text)?;
    if time > Duration::from_secs(60 * 60) {
        return Err("must be 1h or less".into());
    }
    Ok(time)
}

fn parse_path(text: &str) -> Result<String, String> {
    if !text.starts_with('/') || text.contains(['?', '#']) {
        return Err("must be a path such as /stripe".into());
    }
    Ok(text.into())
}

fn parse_time(text: &str) -> Result<Duration, String> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let (number, unit) = text.split_at(digits);

    let factor = match unit.trim() {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => return Err("use a number with s, m, h or d, such as 30s".into()),
    };

    number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(factor))
        .filter(|&seconds| seconds > 0)
        .map(Duration::from_secs)
        .ok_or_else(|| "must be a whole number above 0".into())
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
    fn times() {
        assert_eq!(parse_timeout("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_timeout("2 m"), Ok(Duration::from_secs(120)));
        assert_eq!(parse_timeout("1h"), Ok(Duration::from_secs(3600)));

        for bad in [
            "",
            "30",
            "0s",
            "-1s",
            "1.5s",
            "30 bananas",
            "61m",
            "1d",
            "99999999999999999h",
        ] {
            assert!(parse_timeout(bad).is_err(), "{bad:?}");
        }
        assert_eq!(parse_time("7d"), Ok(Duration::from_secs(604_800)));
        assert!(parse_time("999999999999999999d").is_err());
    }

    #[test]
    fn priority_can_be_repeated_or_separated_with_commas() {
        let parse = |options: &[&str]| {
            let start = ["hookjar", "listen", "--forward", "http://localhost"];
            match Cli::try_parse_from(start.iter().chain(options)) {
                Ok(Cli {
                    command: Command::Listen(args),
                }) => Some(args.priority),
                _ => None,
            }
        };
        assert_eq!(parse(&[]).unwrap(), [""; 0]);
        assert_eq!(
            parse(&["--priority", "/a", "--priority", "/b,/c/d"]).unwrap(),
            ["/a", "/b", "/c/d"]
        );
        for bad in ["stripe", "", "/a,", "/a?b", "http://localhost/a"] {
            assert!(parse(&["--priority", bad]).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn max_body_must_fit_in_memory() {
        assert!(parse_max_body("256MiB").is_ok());
        assert!(parse_max_body("257MiB").is_err());
    }
}
