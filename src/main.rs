//! Command-line entry point.
//!
//! * `icloud-mcp` / `icloud-mcp serve` — run the MCP server over stdio.
//! * `icloud-mcp check` — verify credentials and list calendars.
//! * `icloud-mcp set-password` / `delete-password` — manage the keychain entry.
//!
//! All logging goes to stderr; stdout is reserved for the MCP transport.

use anyhow::Context as _;
use clap::{Args, Parser, Subcommand};
use icloud_mcp::{
    CalendarServer, Config,
    caldav::CalDavClient,
    config::{DEFAULT_CALDAV_URL, Options, keychain},
    server::choose_organizer,
};
use rmcp::{ServiceExt, transport::stdio};
use tracing::info;
use tracing_subscriber::EnvFilter;
use url::Url;

#[derive(Debug, Parser)]
#[command(
    name = "icloud-mcp",
    version,
    about = "MCP server that exposes your iCloud Calendar to Claude and other MCP clients",
    after_help = "Logging is controlled with RUST_LOG (e.g. RUST_LOG=debug) and goes to stderr."
)]
struct Cli {
    #[command(flatten)]
    connection: ConnectionArgs,

    #[command(subcommand)]
    command: Option<Command>,
}

/// A password as it arrives on the command line or from the environment.
/// Its debug form is a placeholder, so that printing the arguments (in a
/// log line or a panic message) cannot print the password.
#[derive(Clone)]
struct Secret(String);

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Debug, Args)]
struct ConnectionArgs {
    /// Apple ID (email address) used to sign in to iCloud.
    #[arg(long, env = "ICLOUD_USERNAME", value_name = "EMAIL")]
    username: String,

    /// App-specific password. Prefer storing it in the keychain with `set-password`.
    #[arg(
        long,
        env = "ICLOUD_APP_PASSWORD",
        hide_env_values = true,
        value_name = "PASSWORD"
    )]
    password: Option<Secret>,

    /// CalDAV discovery URL.
    #[arg(long, env = "ICLOUD_CALDAV_URL", default_value = DEFAULT_CALDAV_URL, value_name = "URL")]
    caldav_url: Url,

    /// IANA timezone used to interpret and display times (default: the system timezone).
    #[arg(long, env = "ICLOUD_MCP_TIMEZONE", value_name = "ZONE")]
    timezone: Option<String>,

    /// Calendar (id or name) used by create_event when the model does not name one.
    #[arg(long, env = "ICLOUD_MCP_DEFAULT_CALENDAR", value_name = "CALENDAR")]
    default_calendar: Option<String>,

    /// Let the model invite people to events and reply to invitations.
    /// iCloud then emails invitations, updates, cancellations and replies on your behalf.
    /// Off, the model cannot add or remove attendees or answer invitations; changing or
    /// deleting an event that already has attendees still notifies them, as in Calendar.app.
    #[arg(long, env = "ICLOUD_MCP_ALLOW_INVITATIONS")]
    allow_invitations: bool,

    /// Email address invitations are sent from. Must be one of the account's
    /// calendar addresses (`icloud-mcp check` lists them); defaults to the one
    /// matching the username, else the first listed.
    #[arg(long, env = "ICLOUD_MCP_ORGANIZER_EMAIL", value_name = "EMAIL")]
    organizer_email: Option<String>,

    /// Only allow inviting people at these domains (comma-separated, subdomains included).
    #[arg(
        long,
        env = "ICLOUD_MCP_INVITE_DOMAINS",
        value_name = "DOMAINS",
        value_delimiter = ','
    )]
    invite_domains: Vec<String>,
}

impl ConnectionArgs {
    fn options(&self) -> Options {
        Options {
            timezone: self.timezone.clone(),
            default_calendar: self.default_calendar.clone(),
            allow_invitations: self.allow_invitations,
            organizer_email: self.organizer_email.clone(),
            invite_domains: self.invite_domains.clone(),
        }
    }

    fn into_config(self) -> anyhow::Result<Config> {
        let options = self.options();
        Ok(Config::resolve(
            &self.username,
            self.password.map(|secret| secret.0),
            self.caldav_url,
            options,
        )?)
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the MCP server over stdio (the default when no command is given).
    Serve,
    /// Verify the credentials and print the calendars that were found.
    Check,
    /// Prompt for the app-specific password and store it in the OS keychain.
    SetPassword,
    /// Remove the app-specific password from the OS keychain.
    DeletePassword,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();
    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => serve(cli.connection).await,
        Command::Check => check(cli.connection).await,
        Command::SetPassword => set_password(cli.connection).await,
        Command::DeletePassword => {
            keychain::delete(&cli.connection.username)?;
            eprintln!(
                "Removed the keychain entry for {}.",
                cli.connection.username
            );
            Ok(())
        }
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_target(false)
        .init();
}

async fn serve(args: ConnectionArgs) -> anyhow::Result<()> {
    let config = args.into_config()?;
    info!(
        username = %config.username,
        timezone = icloud_mcp::time::zone_name(&config.timezone),
        "starting icloud-mcp over stdio"
    );
    let server = CalendarServer::new(config)?;
    let service = server
        .serve(stdio())
        .await
        .context("MCP handshake failed")?;
    let reason = service.waiting().await.context("server task failed")?;
    info!(?reason, "icloud-mcp stopped");
    Ok(())
}

async fn check(args: ConnectionArgs) -> anyhow::Result<()> {
    let config = args.into_config()?;
    let client = CalDavClient::new(&config)?;
    println!("Account:        {}", config.username);
    println!(
        "Timezone:       {}",
        icloud_mcp::time::zone_name(&config.timezone)
    );
    println!("Discovery URL:  {}", config.caldav_url);
    let principal = client.principal().await?;
    println!("Calendar home:  {}", principal.home);
    if principal.addresses.is_empty() {
        println!("Addresses:      (the server lists none)");
    } else {
        println!("Addresses:      {}", principal.addresses.join(", "));
    }
    let organizer = choose_organizer(principal, &config);
    match (config.allow_invitations, organizer) {
        (true, Ok(organizer)) => println!("Invitations:    enabled, sent as {}", organizer.email),
        (true, Err(err)) => println!("Invitations:    enabled but unusable: {err}"),
        (false, Ok(organizer)) => println!(
            "Invitations:    disabled (--allow-invitations would send them as {})",
            organizer.email
        ),
        (false, Err(_)) => println!(
            "Invitations:    disabled (--allow-invitations also needs --organizer-email here)"
        ),
    }

    let calendars = client.calendars(true).await?;
    println!("\n{} calendar(s):", calendars.len());
    for calendar in calendars.iter() {
        let mut flags = Vec::new();
        if !calendar.supports_events {
            flags.push("no events");
        }
        if calendar.read_only {
            flags.push("read-only");
        }
        let flags = if flags.is_empty() {
            String::new()
        } else {
            format!("  [{}]", flags.join(", "))
        };
        println!("  {:<44} {}{}", calendar.id, calendar.name, flags);
    }
    Ok(())
}

async fn set_password(args: ConnectionArgs) -> anyhow::Result<()> {
    let username = args.username.trim().to_owned();
    anyhow::ensure!(
        !username.is_empty(),
        "ICLOUD_USERNAME (or --username) must be set"
    );

    let password = match args.password.clone() {
        Some(secret) => secret.0,
        None => rpassword::prompt_password(format!("App-specific password for {username}: "))
            .context("could not read the password from the terminal")?,
    };
    let password = password.trim().to_owned();
    anyhow::ensure!(!password.is_empty(), "the password must not be empty");

    keychain::store(&username, &password)?;
    eprintln!("Stored the password for {username} in the keychain.");

    eprint!("Verifying against iCloud... ");
    let options = Options {
        timezone: args.timezone.clone(),
        ..Options::default()
    };
    let config = Config::resolve(&username, Some(password), args.caldav_url, options)?;
    let client = CalDavClient::new(&config)?;
    match client.calendars(true).await {
        Ok(calendars) => eprintln!("ok ({} calendar(s) found).", calendars.len()),
        Err(err) => eprintln!(
            "failed: {err}\nThe password was stored anyway; fix the problem and run `icloud-mcp check`."
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_password_is_read_but_never_printed() {
        let cli = Cli::try_parse_from([
            "icloud-mcp",
            "--username",
            "someone@example.com",
            "--password",
            "abcd-efgh-ijkl-mnop",
            "check",
        ])
        .unwrap();
        let printed = format!("{cli:?}");
        assert!(printed.contains("someone@example.com"), "{printed}");
        assert!(!printed.contains("abcd-efgh"), "{printed}");
        assert!(printed.contains("<redacted>"), "{printed}");
        assert_eq!(
            cli.connection.password.map(|secret| secret.0).as_deref(),
            Some("abcd-efgh-ijkl-mnop")
        );
    }
}
