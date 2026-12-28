//! `nexus doctor` and `nexus selftest`: is this computer (and the server)
//! ready?

use anyhow::{Result, anyhow, bail, ensure};
use nexus_core::config::{Config, HostProfile};
use nexus_core::rendezvous::RdvConfig;
use nexus_core::selftest;
use std::path::Path;
use std::time::{Duration, Instant};

fn line(name: &str, r: Result<String>) -> bool {
    match r {
        Ok(d) if d.is_empty() => println!("[ ok ] {name}"),
        Ok(d) => println!("[ ok ] {name}: {d}"),
        Err(e) => {
            println!("[FAIL] {name}: {e:#}");
            return false;
        }
    }
    true
}

fn screen() -> Result<String> {
    let displays = nexus_core::capture::displays()?;
    ensure!(!displays.is_empty(), "no displays found");
    let mut cap = nexus_core::capture::open(0)?;
    let end = Instant::now() + Duration::from_secs(6);
    while Instant::now() < end {
        if let Some(f) = cap.next_frame(Duration::from_millis(200))? {
            let lit = f
                .rgba
                .iter()
                .enumerate()
                .any(|(i, b)| i % 4 != 3 && *b != 0);
            ensure!(
                lit,
                "the picture is completely black (screen locked or asleep?)"
            );
            return Ok(format!(
                "{} display(s), captured {}x{}",
                displays.len(),
                f.width,
                f.height
            ));
        }
    }
    bail!("no picture{}", permission_hint("Screen Recording"))
}

fn permission_hint(what: &str) -> String {
    if cfg!(target_os = "macos") {
        format!(
            " — grant System Settings → Privacy & Security → {what} to Nexus \
             (or to the terminal it runs from) and restart it"
        )
    } else {
        String::new()
    }
}

/// Checks this computer. Nothing is typed, clicked or sent anywhere.
pub async fn run(cfg: &Config, profile: &HostProfile) -> Result<()> {
    let mut ok = true;
    ok &= line(
        "key store",
        profile
            .keystore
            .get(nexus_core::config::PASSWORD_SECRET)
            .map(|p| {
                format!(
                    "{}, unattended password {}",
                    profile.keystore.backend_name(),
                    if p.is_some() { "set" } else { "not set" }
                )
            }),
    );
    // Capture and injection handles are thread-affine.
    let on_thread = async |f: fn() -> Result<String>| {
        tokio::task::spawn_blocking(f)
            .await
            .unwrap_or_else(|e| Err(anyhow!("{e}")))
    };
    ok &= line("screen capture", on_thread(screen).await);
    ok &= line(
        "mouse and keyboard control",
        on_thread(|| {
            nexus_core::input::OsInjector::new()
                .map(|_| String::new())
                .map_err(|e| anyhow!("{e:#}{}", permission_hint("Accessibility")))
        })
        .await,
    );
    ok &= line(
        "clipboard",
        on_thread(|| nexus_core::clipboard::os()().map(|_| String::new())).await,
    );
    let ips = nexus_core::node::local_ipv4();
    ok &= line(
        "network",
        if ips.is_empty() {
            Err(anyhow!("no IPv4 address"))
        } else {
            let list: Vec<_> = ips.iter().map(|i| i.to_string()).collect();
            Ok(format!("{} (UDP port {})", list.join(", "), cfg.p2p_port))
        },
    );
    if cfg.server.trim().is_empty() {
        println!("[ -- ] server: none configured, LAN only");
    } else {
        println!(
            "[ -- ] server: {} — check it with `nexus selftest`",
            cfg.server
        );
    }
    ensure!(ok, "some checks failed");
    Ok(())
}

pub async fn selftest(server: RdvConfig, dir: &Path) -> Result<()> {
    println!("Testing {} …", server.server);
    let ok = selftest::run(server, Some(dir), |c| {
        line(
            c.name,
            match &c.result {
                Ok(s) => Ok(s.clone()),
                Err(e) => Err(anyhow!("{e:#}")),
            },
        );
    })
    .await;
    ensure!(
        ok,
        "the server is not fully working — are UDP ports 7700 and 7701 open?"
    );
    println!("Everything works.");
    Ok(())
}
