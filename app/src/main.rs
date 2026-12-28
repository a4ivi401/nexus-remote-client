//! Nexus Remote — desktop app and CLI.

mod doctor;
mod keymap;
mod ui;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use nexus_core::config::{self, Config, HostProfile, PASSWORD_SECRET};
use nexus_core::host::{HostEvent, HostPolicy, start_host};
use nexus_core::identity::Identity;
use nexus_core::keystore;
use nexus_core::media::MediaFactory;
use nexus_core::node::{Node, local_ipv4};
use nexus_proto::p2p::Permissions;
use std::io::{BufRead, Write};
use std::sync::Arc;

#[derive(Parser)]
#[command(
    name = "nexus",
    version,
    about = "Open-source, self-hostable remote desktop"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run as host without a window (prints the one-time code).
    Host {
        /// Grant full control without asking (the code still has to match).
        #[arg(long)]
        yes: bool,
    },
    /// Wake a computer: a MAC address, or the name of an address-book entry.
    /// Always broadcasts here; with --via (or the entry's saved "via") a
    /// trusted Nexus computer in the target's network sends it too.
    Wake {
        /// MAC address (AA:BB:CC:DD:EE:FF) or address-book name
        target: String,
        /// Address-book name of a computer in the target's network
        #[arg(long)]
        via: Option<String>,
        /// Wait for the computer to come online
        #[arg(long)]
        wait: bool,
    },
    /// Print this device's fingerprint and listening addresses.
    Id,
    /// Show or set the rendezvous server (empty address = LAN only).
    Server {
        /// `host[:port]`, e.g. nexus.example.com or 203.0.113.7:7700
        addr: Option<String>,
        /// Pin the server key (64 hex chars, printed by nexus-server).
        #[arg(long)]
        key: Option<String>,
        /// Registration token for private servers.
        #[arg(long)]
        token: Option<String>,
    },
    /// Set the unattended-access password (prompts), or remove it.
    Password {
        #[arg(long)]
        clear: bool,
    },
    /// Turn unattended access (login with the password, no one asked) on or off.
    Unattended {
        #[arg(value_parser = ["on", "off"])]
        state: String,
        /// Unattended sessions may only watch, not control.
        #[arg(long)]
        view_only: bool,
    },
    /// List trusted devices, or remove one by fingerprint (hex or prefix).
    Trusted {
        #[arg(long)]
        remove: Option<String>,
    },
    /// Show recent connection activity on this computer.
    Log {
        #[arg(default_value_t = 20)]
        n: usize,
    },
    /// Check this computer: screen, input and clipboard access, network.
    Doctor,
    /// Test a server end to end from this computer: registration, direct
    /// connection, relay, video, input and clipboard with synthetic data.
    Selftest {
        /// `host[:port]`; default: the configured server
        server: Option<String>,
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        token: Option<String>,
    },
}

/// Started by double click, Windows gives us a console window of our own:
/// close it. A console shared with a shell stays.
#[cfg(windows)]
fn hide_own_console() {
    use windows::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
    let mut pids = [0u32; 2];
    // SAFETY: plain Win32 calls; the buffer outlives the call.
    unsafe {
        if GetConsoleProcessList(&mut pids) == 1 {
            let _ = FreeConsole();
        }
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,nexus=debug,nexus_core=debug".into()),
        )
        .init();

    let cli = Cli::parse();
    let dir = config::data_dir();
    let cfg = Config::load(&dir);
    let profile = HostProfile::open(&dir);
    let (identity, created) =
        keystore::load_identity(&profile.keystore, &dir).context("loading device identity")?;
    if created {
        tracing::info!(
            "created new device identity {} (stored in {})",
            identity.fingerprint(),
            profile.keystore.backend_name()
        );
    }
    let identity = Arc::new(identity);

    let rt = tokio::runtime::Runtime::new()?;
    let _guard = rt.enter();

    match cli.cmd {
        Some(Cmd::Wake { target, via, wait }) => {
            let node = Arc::new(Node::bind(identity, 0)?);
            rt.block_on(wake_cmd(node, cfg, target, via, wait))
        }
        Some(Cmd::Id) => {
            println!("Fingerprint: {}", identity.fingerprint());
            for ip in local_ipv4() {
                println!("Address:     {ip}:{}", cfg.p2p_port);
            }
            Ok(())
        }
        Some(Cmd::Server { addr, key, token }) => {
            let mut cfg = cfg;
            if let Some(a) = addr {
                if a.trim() != cfg.server {
                    cfg.server_key.clear(); // new server: re-pin
                }
                cfg.server = a.trim().to_string();
            }
            if let Some(k) = key {
                anyhow::ensure!(
                    k.is_empty() || nexus_proto::identity::Fingerprint::from_hex(&k).is_some(),
                    "key must be 64 hex characters"
                );
                cfg.server_key = k.to_lowercase();
            }
            if let Some(t) = token {
                cfg.server_token = t;
            }
            cfg.save(&dir)?;
            let or = |v: &str, d: &'static str| {
                if v.is_empty() {
                    d.to_string()
                } else {
                    v.to_string()
                }
            };
            println!("server: {}", or(&cfg.server, "(none, LAN only)"));
            println!("key:    {}", or(&cfg.server_key, "(trust on first use)"));
            println!(
                "token:  {}",
                if cfg.server_token.is_empty() {
                    "(none)"
                } else {
                    "(set)"
                }
            );
            Ok(())
        }
        Some(Cmd::Password { clear }) => {
            if clear {
                profile.keystore.delete(PASSWORD_SECRET)?;
                let mut cfg = cfg;
                cfg.unattended = false;
                cfg.save(&dir)?;
                profile.audit.record(
                    nexus_core::audit::AuditEvent::PasswordChanged,
                    "local user",
                    "",
                    "",
                    "removed",
                );
                println!("Password removed; unattended access is off.");
                return Ok(());
            }
            let min = nexus_proto::password::MIN_PASSWORD_LEN;
            let pw =
                rpassword::prompt_password(format!("New password (at least {min} characters): "))?;
            anyhow::ensure!(pw.chars().count() >= min, "too short");
            anyhow::ensure!(
                rpassword::prompt_password("Repeat: ")? == pw,
                "passwords differ"
            );
            let rec = nexus_proto::password::PasswordRecord::create(pw.as_bytes())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            profile.keystore.set(PASSWORD_SECRET, &rec.to_bytes())?;
            profile.audit.record(
                nexus_core::audit::AuditEvent::PasswordChanged,
                "local user",
                "",
                "",
                "set",
            );
            println!(
                "Password saved in the {} (only an OPAQUE record, not the password).",
                profile.keystore.backend_name()
            );
            println!("Enable password logins with: nexus unattended on");
            Ok(())
        }
        Some(Cmd::Unattended { state, view_only }) => {
            let mut cfg = cfg;
            cfg.unattended = state == "on";
            cfg.unattended_control = !view_only;
            if cfg.unattended && profile.keystore.get(PASSWORD_SECRET)?.is_none() {
                anyhow::bail!("set a password first: nexus password");
            }
            cfg.save(&dir)?;
            println!(
                "Unattended access {}{}",
                if cfg.unattended { "ON" } else { "off" },
                if cfg.unattended && view_only {
                    " (view only)"
                } else {
                    ""
                }
            );
            Ok(())
        }
        Some(Cmd::Trusted { remove }) => {
            let mut cfg = cfg;
            if let Some(prefix) = remove {
                let before = cfg.trusted.len();
                let p = prefix.to_lowercase();
                cfg.trusted.retain(|d| !d.fingerprint.starts_with(&p));
                anyhow::ensure!(
                    cfg.trusted.len() < before,
                    "no trusted device matches {prefix}"
                );
                cfg.save(&dir)?;
                profile.audit.record(
                    nexus_core::audit::AuditEvent::DeviceRemoved,
                    "",
                    &p,
                    "",
                    "removed via CLI",
                );
                println!("Removed.");
            }
            if cfg.trusted.is_empty() {
                println!("No trusted devices.");
            }
            for d in &cfg.trusted {
                let fp = nexus_proto::identity::Fingerprint::from_hex(&d.fingerprint)
                    .map(|f| f.to_string())
                    .unwrap_or_default();
                println!(
                    "{:<24} {fp}  added {}  ask={} password={} control={}  ({})",
                    d.name,
                    nexus_core::audit::format_utc(d.added),
                    d.ask_consent,
                    d.require_password,
                    d.permissions.control,
                    &d.fingerprint[..16]
                );
            }
            Ok(())
        }
        Some(Cmd::Log { n }) => {
            for e in profile.audit.recent(n).into_iter().rev() {
                println!(
                    "{}  {:<16} {:<20} {:<22} {}",
                    nexus_core::audit::format_utc(e.ts),
                    format!("{:?}", e.event),
                    e.peer_name,
                    e.addr,
                    e.detail
                );
            }
            Ok(())
        }
        Some(Cmd::Host { yes }) => rt.block_on(headless_host(identity, cfg, yes, profile)),
        Some(Cmd::Doctor) => rt.block_on(doctor::run(&cfg, &profile)),
        Some(Cmd::Selftest { server, key, token }) => {
            let mut cfg = cfg;
            if let Some(s) = server {
                if s.trim() != cfg.server {
                    cfg.server_key.clear();
                    cfg.server_token.clear();
                }
                cfg.server = s;
            }
            if let Some(k) = key {
                anyhow::ensure!(
                    nexus_proto::identity::Fingerprint::from_hex(&k.to_lowercase()).is_some(),
                    "key must be 64 hex characters"
                );
                cfg.server_key = k.to_lowercase();
            }
            if let Some(t) = token {
                cfg.server_token = t;
            }
            let rc = cfg
                .rdv()
                .context("no server given: nexus selftest <host>")?;
            rt.block_on(doctor::selftest(rc, &dir))
        }
        None => {
            #[cfg(windows)]
            hide_own_console();
            let node = Arc::new(Node::bind(identity, cfg.p2p_port)?);
            ui::run(rt.handle().clone(), dir, cfg, node, profile)
        }
    }
}

async fn headless_host(
    identity: Arc<Identity>,
    mut cfg: Config,
    yes: bool,
    profile: HostProfile,
) -> Result<()> {
    let node = Arc::new(Node::bind(identity.clone(), cfg.p2p_port)?);
    let port = node.local_addr()?.port();
    let policy = HostPolicy {
        name: cfg.device_name.clone(),
        require_consent: true,
        auto_permissions: Permissions::default(),
        audit: Some(profile.audit.clone()),
    };
    let (host, mut events) = start_host(node.clone(), policy, MediaFactory::os(), true);
    profile.restore(&cfg, &host);
    let _disc = nexus_core::discovery::Discovery::start(
        identity.fingerprint(),
        &cfg.device_name,
        port,
        true,
        || {},
    )
    .ok();

    println!(
        "Nexus host '{}'  fingerprint {}",
        cfg.device_name,
        identity.fingerprint()
    );
    for ip in local_ipv4() {
        println!("  listening on {ip}:{port}");
    }
    let _rdv = match cfg.rdv() {
        Some(rc) => {
            let rdv = nexus_core::rendezvous::RdvClient::start(node.clone(), rc);
            match rdv.online(std::time::Duration::from_secs(8)).await {
                Ok(id) => {
                    println!("  ID: {id}   (server {})", cfg.server);
                    if let nexus_core::rendezvous::RdvStatus::Online { server_fp, .. } =
                        rdv.status()
                        && cfg.server_key.is_empty()
                    {
                        cfg.server_key = server_fp.to_hex();
                        cfg.save(&config::data_dir())?;
                        println!("  server key pinned: {server_fp}");
                    }
                }
                Err(e) => {
                    println!("  server unavailable: {e:#} (still reachable on the LAN; retrying)")
                }
            }
            Some(rdv)
        }
        None => None,
    };
    println!(
        "  one-time code: {}",
        nexus_proto::code::display(&host.code())
    );
    let (unattended, perms) = host.unattended();
    println!(
        "  unattended access: {}",
        if unattended {
            if perms.control {
                "on"
            } else {
                "on (view only)"
            }
        } else {
            "off"
        }
    );
    println!(
        "  trusted devices: {}   key store: {}",
        host.trusted().len(),
        profile.keystore.backend_name()
    );

    while let Some(ev) = events.recv().await {
        match ev {
            HostEvent::Consent(req) => {
                println!(
                    "\n{} ({}) from {} wants to control this computer.",
                    req.peer.name, req.peer.fingerprint, req.peer.addr
                );
                let ok = yes || {
                    print!("Allow? [y/N] (or 't' to allow and remember this device) ");
                    std::io::stdout().flush().ok();
                    let line = tokio::task::spawn_blocking(|| {
                        let mut s = String::new();
                        std::io::stdin().lock().read_line(&mut s).map(|_| s)
                    })
                    .await??;
                    let l = line.trim().to_ascii_lowercase();
                    if l == "t" && !req.trusted {
                        req.allow_and_trust(Permissions::FULL);
                        continue;
                    }
                    l == "y"
                };
                if ok {
                    req.allow(Permissions::FULL)
                } else {
                    req.deny()
                }
            }
            HostEvent::SessionStarted { peer, via, .. } => {
                println!("Session started with {} ({via:?})", peer.name)
            }
            HostEvent::TrustedChanged => {
                cfg.trusted = host.trusted();
                cfg.save(&config::data_dir())?;
                println!(
                    "Device remembered — it can connect without a code (you will still be asked)."
                );
            }
            HostEvent::SessionEnded { peer, reason } => {
                println!("Session with {} ended: {reason}", peer.name);
                println!(
                    "  new one-time code: {}",
                    nexus_proto::code::display(&host.code())
                );
            }
            HostEvent::AuthFailed { addr, locked_for } => {
                println!(
                    "Failed authentication from {addr}{}",
                    locked_for
                        .map(|d| format!(" — locked for {}s", d.as_secs()))
                        .unwrap_or_default()
                );
            }
        }
    }
    Ok(())
}

fn find_entry<'a>(book: &'a [config::BookEntry], name: &str) -> Result<&'a config::BookEntry> {
    let n = name.to_lowercase();
    let hits: Vec<_> = book
        .iter()
        .filter(|e| e.name.to_lowercase().starts_with(&n))
        .collect();
    match hits.as_slice() {
        [one] => Ok(one),
        [] => anyhow::bail!("no address-book entry named '{name}' (connect to it once first)"),
        many => anyhow::bail!(
            "'{name}' is ambiguous: {}",
            many.iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

async fn wake_cmd(
    node: Arc<Node>,
    cfg: Config,
    target: String,
    via: Option<String>,
    wait: bool,
) -> Result<()> {
    use nexus_core::rendezvous::RdvClient;
    let book = &cfg.address_book;
    let entry = match target.parse::<nexus_proto::wol::MacAddr>() {
        Ok(mac) => config::BookEntry {
            name: mac.to_string(),
            addr: None,
            fingerprint: String::new(),
            device_id: None,
            macs: vec![mac.to_string()],
            wake_via: None,
        },
        Err(_) => find_entry(book, &target)?.clone(),
    };
    let relay = match via {
        Some(name) => Some(find_entry(book, &name)?.clone()),
        None => entry
            .wake_via
            .as_ref()
            .and_then(|f| book.iter().find(|e| &e.fingerprint == f))
            .cloned(),
    };
    let rdv = match cfg.rdv() {
        Some(rc) => {
            let r = RdvClient::start(node.clone(), rc);
            if relay.is_some() || wait {
                let _ = r.online(std::time::Duration::from_secs(8)).await;
            }
            Some(r)
        }
        None => None,
    };
    let report = nexus_core::wakeup::wake(
        &node,
        rdv.as_ref(),
        &entry,
        relay.as_ref(),
        &cfg.device_name,
    )
    .await?;
    println!(
        "{}",
        report.describe(&entry.name, relay.as_ref().map(|r| r.name.as_str()))
    );
    anyhow::ensure!(report.any_sent(), "no wake-up packet could be sent");
    if wait {
        println!(
            "Waiting for {} to come online (up to 3 minutes)…",
            entry.name
        );
        let disc = nexus_core::discovery::Discovery::start(
            nexus_proto::identity::Fingerprint([0; 32]),
            &cfg.device_name,
            0,
            false,
            || {},
        )
        .ok();
        let lan = disc.as_ref().map(|d| d.view());
        let up = nexus_core::wakeup::wait_online(
            rdv.as_ref(),
            lan.as_ref(),
            &entry,
            std::time::Duration::from_secs(180),
        )
        .await;
        println!(
            "{}",
            if up {
                "Online."
            } else {
                "Did not come online in time."
            }
        );
        anyhow::ensure!(up, "timed out");
    }
    Ok(())
}
