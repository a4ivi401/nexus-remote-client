//! Nexus Remote — desktop app and CLI.

mod keymap;
mod ui;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use nexus_core::config::{self, Config};
use nexus_core::host::{HostEvent, HostPolicy, start_host};
use nexus_core::identity::Identity;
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
    /// Send a Wake-on-LAN packet into the local network.
    Wake { mac: nexus_proto::wol::MacAddr },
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
    let (identity, created) =
        Identity::load_or_create(&dir.join("device.key")).context("loading device identity")?;
    if created {
        tracing::info!("created new device identity {}", identity.fingerprint());
    }
    let identity = Arc::new(identity);

    let rt = tokio::runtime::Runtime::new()?;
    let _guard = rt.enter();

    match cli.cmd {
        Some(Cmd::Wake { mac }) => {
            nexus_core::wol::send_magic(mac, None)?;
            println!("Magic packet sent to {mac}");
            Ok(())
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
        Some(Cmd::Host { yes }) => rt.block_on(headless_host(identity, cfg, yes)),
        None => {
            let node = Arc::new(Node::bind(identity, cfg.p2p_port)?);
            ui::run(rt.handle().clone(), dir, cfg, node)
        }
    }
}

async fn headless_host(identity: Arc<Identity>, mut cfg: Config, yes: bool) -> Result<()> {
    let node = Arc::new(Node::bind(identity.clone(), cfg.p2p_port)?);
    let port = node.local_addr()?.port();
    let policy = HostPolicy {
        name: cfg.device_name.clone(),
        require_consent: true,
        auto_permissions: Permissions::default(),
    };
    let (host, mut events) = start_host(node.clone(), policy, MediaFactory::os(), true);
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

    while let Some(ev) = events.recv().await {
        match ev {
            HostEvent::Consent(req) => {
                println!(
                    "\n{} ({}) from {} wants to control this computer.",
                    req.peer.name, req.peer.fingerprint, req.peer.addr
                );
                let ok = yes || {
                    print!("Allow? [y/N] ");
                    std::io::stdout().flush().ok();
                    let line = tokio::task::spawn_blocking(|| {
                        let mut s = String::new();
                        std::io::stdin().lock().read_line(&mut s).map(|_| s)
                    })
                    .await??;
                    line.trim().eq_ignore_ascii_case("y")
                };
                if ok {
                    req.allow(Permissions::FULL)
                } else {
                    req.deny()
                }
            }
            HostEvent::SessionStarted { peer, .. } => {
                println!("Session started with {}", peer.name)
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
