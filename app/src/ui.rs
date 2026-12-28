//! eframe UI: home screen (host + connect), consent dialog, "being
//! controlled" banner, and the remote screen viewer.

use crate::keymap;
use anyhow::Result;
use eframe::egui::{
    self, Color32, Event, Pos2, Rect, RichText, Sense, TextureHandle, TextureOptions, Vec2,
};
use nexus_core::clipboard;
use nexus_core::config::{BookEntry, Config, HostProfile, PASSWORD_SECRET, Quality};
use nexus_core::discovery::Discovery;
use nexus_core::host::{
    ConsentRequest, HostEvent, HostHandle, HostPolicy, PeerSummary, Via, start_host,
};
use nexus_core::media::MediaFactory;
use nexus_core::node::{Node, local_ipv4};
use nexus_core::rendezvous::{RdvClient, RdvStatus};
use nexus_core::viewer::{
    ConnectError, ConnectParams, PathKind, Route, ViewerCmd, ViewerSession, connect,
};
use nexus_core::wakeup;
use nexus_proto::identity::DeviceId;
use nexus_proto::identity::Fingerprint;
use nexus_proto::p2p::{Control, Input, MouseButton, Permissions};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};

pub fn run(
    rt: Handle,
    dir: PathBuf,
    cfg: Config,
    node: Arc<Node>,
    profile: HostProfile,
) -> Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Nexus Remote")
            .with_inner_size([980.0, 640.0])
            .with_min_inner_size([640.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Nexus Remote",
        opts,
        Box::new(move |cc| {
            Ok(Box::new(App::new(
                cc.egui_ctx.clone(),
                rt,
                dir,
                cfg,
                node,
                profile,
            )))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

struct ViewerUi {
    s: ViewerSession,
    tex: Option<TextureHandle>,
    last_gen: u64,
    monitor: u8,
    last_move: Option<(u16, u16)>,
}

#[derive(Clone, Copy)]
enum Target {
    Id(DeviceId),
    Addr(SocketAddr),
}

struct App {
    rt: Handle,
    dir: PathBuf,
    cfg: Config,
    node: Arc<Node>,
    host: HostHandle,
    host_events: mpsc::UnboundedReceiver<HostEvent>,
    discovery: Option<Discovery>,
    rdv: Option<RdvClient>,
    srv_addr: String,
    srv_key: String,
    srv_token: String,
    show_server: bool,

    consent: Option<ConsentRequest>,
    consent_control: bool,
    consent_clipboard: bool,
    consent_remember: bool,
    consent_wake: bool,
    wake_tx: mpsc::UnboundedSender<String>,
    wake_rx: mpsc::UnboundedReceiver<String>,
    profile: HostProfile,
    pw1: String,
    pw2: String,
    host_active: Option<PeerSummary>,
    log: Vec<String>,

    addr_input: String,
    code_input: String,
    pin: Option<Fingerprint>,
    /// What the pending connection targets (for the address book).
    target: Option<Target>,
    connecting: Option<oneshot::Receiver<Result<ViewerSession, ConnectError>>>,
    connect_error: Option<String>,
    viewer: Option<ViewerUi>,
}

impl App {
    fn new(
        ctx: egui::Context,
        rt: Handle,
        dir: PathBuf,
        cfg: Config,
        node: Arc<Node>,
        profile: HostProfile,
    ) -> Self {
        let _g = rt.enter();
        let policy = HostPolicy {
            name: cfg.device_name.clone(),
            require_consent: true,
            auto_permissions: Permissions::default(),
            audit: Some(profile.audit.clone()),
        };
        let (host, host_events) = start_host(
            node.clone(),
            policy,
            MediaFactory::os(),
            cfg.accept_incoming,
        );
        profile.restore(&cfg, &host);

        // Wake the UI when host events arrive.
        let (fwd_tx, fwd_rx) = mpsc::unbounded_channel();
        let mut raw = host_events;
        let c = ctx.clone();
        rt.spawn(async move {
            while let Some(ev) = raw.recv().await {
                if fwd_tx.send(ev).is_err() {
                    break;
                }
                c.request_repaint();
            }
        });

        let port = node.local_addr().map(|a| a.port()).unwrap_or(cfg.p2p_port);
        let c = ctx.clone();
        let discovery = Discovery::start(
            node.identity.fingerprint(),
            &cfg.device_name,
            port,
            cfg.accept_incoming,
            move || c.request_repaint(),
        )
        .map_err(|e| tracing::warn!("LAN discovery unavailable: {e:#}"))
        .ok();

        let (srv_addr, srv_key, srv_token, show_server) = (
            cfg.server.clone(),
            cfg.server_key.clone(),
            cfg.server_token.clone(),
            cfg.server.is_empty(),
        );
        let rdv = cfg.rdv().map(|rc| {
            let r = RdvClient::start(node.clone(), rc);
            let (mut w, c) = (r.watch(), ctx.clone());
            rt.spawn(async move {
                while w.changed().await.is_ok() {
                    c.request_repaint();
                }
            });
            r
        });

        let (wake_tx, wake_rx) = mpsc::unbounded_channel();
        Self {
            rt,
            dir,
            cfg,
            node,
            host,
            host_events: fwd_rx,
            discovery,
            rdv,
            srv_addr,
            srv_key,
            srv_token,
            show_server,
            consent: None,
            consent_control: true,
            consent_clipboard: true,
            consent_remember: false,
            consent_wake: false,
            wake_tx,
            wake_rx,
            profile,
            pw1: String::new(),
            pw2: String::new(),
            host_active: None,
            log: Vec::new(),
            addr_input: String::new(),
            code_input: String::new(),
            pin: None,
            target: None,
            connecting: None,
            connect_error: None,
            viewer: None,
        }
    }

    fn note(&mut self, s: impl Into<String>) {
        self.log.push(s.into());
        if self.log.len() > 8 {
            self.log.remove(0);
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(m) = self.wake_rx.try_recv() {
            self.note(m);
        }
        while let Ok(ev) = self.host_events.try_recv() {
            match ev {
                HostEvent::Consent(req) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                        egui::UserAttentionType::Critical,
                    ));
                    self.consent_control = true;
                    self.consent_clipboard = true;
                    self.consent_remember = false;
                    self.consent_wake = false;
                    self.consent = Some(req);
                }
                HostEvent::TrustedChanged => {
                    self.cfg.trusted = self.host.trusted();
                    let _ = self.cfg.save(&self.dir);
                }
                HostEvent::SessionStarted { peer, .. } => {
                    self.note(format!("{} connected to this computer", peer.name));
                    // Keep the "being controlled" banner visible.
                    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                        egui::WindowLevel::AlwaysOnTop,
                    ));
                    self.host_active = Some(peer);
                }
                HostEvent::SessionEnded { peer, reason } => {
                    self.note(format!("{} disconnected ({reason})", peer.name));
                    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                        egui::WindowLevel::Normal,
                    ));
                    self.host_active = None;
                }
                HostEvent::AuthFailed { addr, locked_for } => self.note(match locked_for {
                    Some(d) => format!("Wrong code from {addr} — locked for {} s", d.as_secs()),
                    None => format!("Wrong code from {addr}"),
                }),
            }
        }

        // Trust-on-first-use: persist the server key once learned.
        if let Some(RdvStatus::Online { server_fp, .. }) = self.rdv.as_ref().map(|r| r.status())
            && self.cfg.server_key.is_empty()
        {
            self.cfg.server_key = server_fp.to_hex();
            self.srv_key = self.cfg.server_key.clone();
            let _ = self.cfg.save(&self.dir);
            self.note(format!("Server key pinned: {server_fp}"));
        }

        if let Some(rx) = &mut self.connecting {
            match rx.try_recv() {
                Ok(Ok(s)) => {
                    self.connecting = None;
                    self.connect_error = None;
                    self.code_input.clear();
                    let fp = s.host_key.fingerprint().to_hex();
                    let prev = self
                        .cfg
                        .address_book
                        .iter()
                        .find(|e| e.fingerprint == fp)
                        .cloned();
                    let (addr, device_id) = match self.target {
                        Some(Target::Addr(a)) => (Some(a), prev.as_ref().and_then(|p| p.device_id)),
                        Some(Target::Id(id)) => (
                            // A direct path's address is reusable on the LAN; a relay's is not.
                            prev.as_ref().and_then(|p| p.addr),
                            Some(id.0),
                        ),
                        None => (None, None),
                    };
                    self.cfg.remember(BookEntry {
                        name: s.host.name.clone(),
                        addr,
                        fingerprint: fp,
                        device_id,
                        macs: s.host.macs.iter().map(|m| m.to_string()).collect(),
                        wake_via: prev.as_ref().and_then(|p| p.wake_via.clone()),
                    });
                    let _ = self.cfg.save(&self.dir);
                    if self.cfg.share_clipboard {
                        s.share_clipboard(Some(clipboard::os()));
                    }
                    if self.cfg.quality != Quality::Normal {
                        let (fps, kbps) = self.cfg.quality.limits();
                        s.set_quality(fps, kbps);
                    }
                    self.viewer = Some(ViewerUi {
                        s,
                        tex: None,
                        last_gen: 0,
                        monitor: 0,
                        last_move: None,
                    });
                }
                Ok(Err(e)) => {
                    self.connecting = None;
                    self.connect_error = Some(e.to_string());
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
                Err(oneshot::error::TryRecvError::Closed) => self.connecting = None,
            }
        }

        let ended = self
            .viewer
            .as_ref()
            .and_then(|v| v.s.closed.lock().unwrap().clone());
        if let Some(reason) = ended {
            self.connect_error = Some(format!("Session ended: {reason}"));
            self.viewer = None;
        }
    }

    fn start_connect(&mut self, ctx: &egui::Context) {
        let (route, target) = if let Ok(id) = self.addr_input.parse::<DeviceId>() {
            let Some(rdv) = self.rdv.clone() else {
                self.connect_error =
                    Some("Connecting by ID needs a server — set one under \"Server\"".into());
                return;
            };
            self.addr_input = id.to_string();
            (
                Route::Server {
                    rdv,
                    target: id,
                    force_relay: false,
                },
                Target::Id(id),
            )
        } else if let Some(addr) = parse_addr(&self.addr_input) {
            self.addr_input = addr.to_string();
            (Route::Direct(addr), Target::Addr(addr))
        } else {
            self.connect_error = Some("Enter a 9-digit ID, or an address like 192.168.1.20".into());
            return;
        };
        self.target = Some(target);
        let (tx, rx) = oneshot::channel();
        let node = self.node.clone();
        let c = ctx.clone();
        let p = ConnectParams {
            route,
            expected: self.pin,
            code: self.code_input.clone(),
            my_name: self.cfg.device_name.clone(),
        };
        self.rt.spawn(async move {
            let c2 = c.clone();
            let r = connect(&node, p, Arc::new(move || c2.request_repaint())).await;
            let _ = tx.send(r);
            c.request_repaint();
        });
        self.connecting = Some(rx);
        self.connect_error = None;
    }

    // ---------------- screens ----------------

    fn home(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.columns(2, |cols| {
            // ---- left: this device ----
            let ui = &mut cols[0];
            ui.heading("This computer");
            ui.add_space(6.0);
            match self.rdv.as_ref().map(|r| r.status()) {
                Some(RdvStatus::Online { device_id, .. }) => {
                    ui.label("Your ID");
                    ui.label(
                        RichText::new(device_id.to_string())
                            .monospace()
                            .size(30.0)
                            .strong(),
                    );
                }
                Some(RdvStatus::Connecting) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Connecting to server…");
                    });
                }
                Some(RdvStatus::Error(e)) => {
                    ui.colored_label(Color32::from_rgb(220, 80, 80), format!("Server: {e}"));
                }
                Some(RdvStatus::Disabled) | None => {
                    ui.label(RichText::new("LAN only — no server configured").weak());
                }
            }
            ui.add_space(6.0);
            ui.label(RichText::new(&self.cfg.device_name).strong());
            ui.label(
                RichText::new(format!("Key {}", self.node.identity.fingerprint()))
                    .monospace()
                    .weak(),
            );
            let port = self.node.local_addr().map(|a| a.port()).unwrap_or(0);
            for ip in local_ipv4() {
                ui.label(RichText::new(format!("{ip}:{port}")).monospace().size(18.0));
            }
            ui.add_space(10.0);
            let mut enabled = self.host.is_enabled();
            if ui
                .checkbox(&mut enabled, "Allow incoming connections")
                .changed()
            {
                self.host.set_enabled(enabled);
                self.cfg.accept_incoming = enabled;
                let _ = self.cfg.save(&self.dir);
            }
            if enabled {
                ui.add_space(6.0);
                ui.label("One-time code (share it only with someone you trust):");
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(nexus_proto::code::display(&self.host.code()))
                            .monospace()
                            .size(28.0)
                            .strong(),
                    );
                    if ui.button("⟳").on_hover_text("New code").clicked() {
                        self.host.regenerate_code();
                    }
                });
                ui.label(RichText::new("You will be asked before anyone can connect.").weak());
            }
            ui.add_space(10.0);
            let open = self.show_server;
            egui::CollapsingHeader::new("Server")
                .default_open(open)
                .show(ui, |ui| self.server_settings(ui))
                .header_response
                .on_hover_text(
                    "Self-hosted rendezvous/relay server for connections over the internet",
                );
            egui::CollapsingHeader::new("Security").show(ui, |ui| self.security_settings(ui));
            if !self.log.is_empty() {
                ui.add_space(12.0);
                ui.separator();
                for l in self.log.iter().rev() {
                    ui.label(RichText::new(l).weak());
                }
            }

            // ---- right: connect ----
            let ui = &mut cols[1];
            ui.heading("Connect to a computer");
            ui.add_space(6.0);
            egui::Grid::new("connect")
                .num_columns(2)
                .spacing([8.0, 8.0])
                .show(ui, |ui| {
                    ui.label("ID or address");
                    if ui.text_edit_singleline(&mut self.addr_input).changed() {
                        self.pin = None;
                    }
                    ui.end_row();
                    ui.label("Code / password");
                    // Mask once it looks like a password rather than a code.
                    let hide = self.code_input.trim().chars().count() > 9;
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.code_input)
                            .hint_text("XXXX-XXXX, password, or empty if trusted")
                            .password(hide),
                    );
                    if r.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                        && self.connecting.is_none()
                    {
                        self.start_connect(&ctx);
                    }
                    ui.end_row();
                });
            if let Some(fp) = self.pin {
                ui.label(RichText::new(format!("🔒 key pinned: {fp}")).weak());
            }
            ui.horizontal(|ui| {
                let busy = self.connecting.is_some();
                if ui
                    .add_enabled(!busy, egui::Button::new("Connect"))
                    .clicked()
                {
                    self.start_connect(&ctx);
                }
                if busy {
                    ui.spinner();
                    ui.label("Waiting for the other side to accept…");
                }
            });
            if let Some(e) = &self.connect_error {
                ui.colored_label(Color32::from_rgb(220, 80, 80), e);
            }

            ui.add_space(12.0);
            ui.label(RichText::new("On this network").strong());
            let peers = self
                .discovery
                .as_ref()
                .map(|d| d.peers())
                .unwrap_or_default();
            if peers.is_empty() {
                ui.label(RichText::new("No other Nexus computers found yet.").weak());
            }
            for p in peers {
                ui.horizontal(|ui| {
                    let label = format!(
                        "{}  {}",
                        p.name,
                        p.addrs.first().map(|a| a.to_string()).unwrap_or_default()
                    );
                    if ui
                        .selectable_label(false, label)
                        .on_hover_text(format!("Key {}", p.fingerprint))
                        .clicked()
                        && let Some(a) = p.addrs.first()
                    {
                        self.addr_input = a.to_string();
                        // mDNS is unauthenticated: don't pin, the code decides.
                        self.pin = None;
                    }
                });
            }

            ui.add_space(12.0);
            ui.label(RichText::new("Address book").strong());
            let mut remove = None;
            let book = self.cfg.address_book.clone();
            for (i, e) in book.clone().into_iter().enumerate() {
                ui.horizontal(|ui| {
                    let id = e.device_id.and_then(DeviceId::new);
                    let place = match (id, e.addr) {
                        (Some(id), _) => id.to_string(),
                        (None, Some(a)) => a.to_string(),
                        (None, None) => "?".into(),
                    };
                    if ui
                        .selectable_label(false, format!("{}  {place}", e.name))
                        .clicked()
                    {
                        // Prefer the ID when a server is available, else the LAN address.
                        self.addr_input = match (id, e.addr, self.rdv.is_some()) {
                            (Some(id), _, true) | (Some(id), None, _) => id.to_string(),
                            (_, Some(a), _) => a.to_string(),
                            _ => String::new(),
                        };
                        self.pin = Fingerprint::from_hex(&e.fingerprint);
                    }
                    if !e.macs.is_empty() {
                        let via = e
                            .wake_via
                            .as_ref()
                            .and_then(|f| book.iter().find(|b| &b.fingerprint == f));
                        let hint = match via {
                            Some(v) => format!("Wake-on-LAN: here and from {}", v.name),
                            None => "Wake-on-LAN broadcast on this network".to_string(),
                        };
                        if ui.small_button("Wake").on_hover_text(hint).clicked() {
                            self.start_wake(ui.ctx(), &e, via.cloned());
                        }
                        let cands: Vec<BookEntry> =
                            e.relay_candidates(&book).into_iter().cloned().collect();
                        if !cands.is_empty() || via.is_some() {
                            let mut sel = e.wake_via.clone();
                            egui::ComboBox::from_id_salt(("wake-via", i))
                                .width(110.0)
                                .selected_text(match via {
                                    Some(v) => format!("via {}", v.name),
                                    None => "via…".to_string(),
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut sel, None, "this network only");
                                    for c in &cands {
                                        ui.selectable_value(
                                            &mut sel,
                                            Some(c.fingerprint.clone()),
                                            &c.name,
                                        );
                                    }
                                })
                                .response
                                .on_hover_text(
                                    "Another computer in that network that sends the wake-up \
                                     packet when you are away. It must trust this device with \
                                     the \"wake\" permission.",
                                );
                            if sel != e.wake_via {
                                self.cfg.address_book[i].wake_via = sel;
                                let _ = self.cfg.save(&self.dir);
                            }
                        }
                    }
                    if ui.small_button("✕").clicked() {
                        remove = Some(i);
                    }
                });
            }
            if let Some(i) = remove {
                self.cfg.address_book.remove(i);
                let _ = self.cfg.save(&self.dir);
            }
        });
    }

    /// Wake `target` here and, if configured, from a computer in its network;
    /// then watch for it to appear.
    fn start_wake(&mut self, ctx: &egui::Context, target: &BookEntry, relay: Option<BookEntry>) {
        let (node, rdv, tx, ctx) = (
            self.node.clone(),
            self.rdv.clone(),
            self.wake_tx.clone(),
            ctx.clone(),
        );
        let lan = self.discovery.as_ref().map(|d| d.view());
        let (target, me) = (target.clone(), self.cfg.device_name.clone());
        self.note(format!("Waking {}…", target.name));
        self.rt.spawn(async move {
            let say = |m: String| {
                let _ = tx.send(m);
                ctx.request_repaint();
            };
            match wakeup::wake(&node, rdv.as_ref(), &target, relay.as_ref(), &me).await {
                Ok(rep) => {
                    say(rep.describe(&target.name, relay.as_ref().map(|r| r.name.as_str())));
                    if rep.any_sent() {
                        let up = wakeup::wait_online(
                            rdv.as_ref(),
                            lan.as_ref(),
                            &target,
                            std::time::Duration::from_secs(180),
                        )
                        .await;
                        say(if up {
                            format!("{} is online — you can connect now", target.name)
                        } else {
                            format!("{} did not come online within 3 minutes", target.name)
                        });
                    }
                }
                Err(e) => say(format!("Wake failed: {e:#}")),
            }
        });
    }

    fn server_settings(&mut self, ui: &mut egui::Ui) {
        egui::Grid::new("server")
            .num_columns(2)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                ui.label("Address");
                ui.add(
                    egui::TextEdit::singleline(&mut self.srv_addr)
                        .hint_text("nexus.example.com:7700"),
                );
                ui.end_row();
                ui.label("Server key");
                ui.add(
                    egui::TextEdit::singleline(&mut self.srv_key)
                        .hint_text("empty = trust on first connect")
                        .font(egui::TextStyle::Monospace),
                );
                ui.end_row();
                ui.label("Token");
                ui.add(
                    egui::TextEdit::singleline(&mut self.srv_token)
                        .hint_text("only for private servers")
                        .password(true),
                );
                ui.end_row();
            });
        ui.label(
            RichText::new(
                "The server only helps peers find each other and relays encrypted traffic; \
                 it can't see your screen or log in to your computer.",
            )
            .weak(),
        );
        ui.horizontal(|ui| {
            if ui.button("Save & connect").clicked() {
                let key = self.srv_key.trim().to_lowercase();
                if !key.is_empty() && Fingerprint::from_hex(&key).is_none() {
                    self.note("Server key must be 64 hex characters (or empty)");
                    return;
                }
                self.cfg.server = self.srv_addr.trim().to_string();
                self.cfg.server_key = key;
                self.cfg.server_token = self.srv_token.trim().to_string();
                let _ = self.cfg.save(&self.dir);
                self.restart_rdv(ui.ctx());
            }
            if self.rdv.is_some() && ui.button("Disconnect from server").clicked() {
                self.cfg.server.clear();
                self.srv_addr.clear();
                let _ = self.cfg.save(&self.dir);
                self.restart_rdv(ui.ctx());
            }
        });
    }

    fn restart_rdv(&mut self, ctx: &egui::Context) {
        if let Some(r) = self.rdv.take() {
            r.shutdown();
        }
        let _g = self.rt.enter();
        self.rdv = self.cfg.rdv().map(|rc| {
            let r = RdvClient::start(self.node.clone(), rc);
            let (mut w, c) = (r.watch(), ctx.clone());
            self.rt.spawn(async move {
                while w.changed().await.is_ok() {
                    c.request_repaint();
                }
            });
            r
        });
    }

    fn security_settings(&mut self, ui: &mut egui::Ui) {
        // ---- unattended access ----
        ui.label(RichText::new("Unattended access").strong());
        ui.label(
            RichText::new(
                "Lets you connect with a password when nobody is at this computer. \
                 Only a cryptographic record is stored, never the password.",
            )
            .weak(),
        );
        let has_pw = self.host.has_password();
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.pw1)
                    .password(true)
                    .hint_text("new password")
                    .desired_width(140.0),
            );
            ui.add(
                egui::TextEdit::singleline(&mut self.pw2)
                    .password(true)
                    .hint_text("repeat")
                    .desired_width(140.0),
            );
            if ui.button(if has_pw { "Change" } else { "Set" }).clicked() {
                if self.pw1 != self.pw2 {
                    self.note("Passwords differ");
                } else {
                    match self.host.set_password(Some(&self.pw1)) {
                        Ok(Some(rec)) => match self.profile.keystore.set(PASSWORD_SECRET, &rec) {
                            Ok(()) => self.note(format!(
                                "Password saved ({})",
                                self.profile.keystore.backend_name()
                            )),
                            Err(e) => self.note(format!("Could not store password: {e:#}")),
                        },
                        Ok(None) => {}
                        Err(e) => self.note(format!("{e:#}")),
                    }
                }
                self.pw1.clear();
                self.pw2.clear();
            }
        });
        let (mut on, perms) = self.host.unattended();
        let mut control = perms.control;
        let mut changed = false;
        ui.add_enabled_ui(self.host.has_password(), |ui| {
            changed |= ui
                .checkbox(&mut on, "Allow password logins without asking")
                .changed();
            changed |= ui
                .checkbox(&mut control, "…with mouse and keyboard control")
                .changed();
        });
        if changed {
            self.cfg.unattended = on;
            self.cfg.unattended_control = control;
            self.host
                .set_unattended(on, self.cfg.unattended_permissions());
            let _ = self.cfg.save(&self.dir);
        }
        if has_pw && ui.small_button("Remove password").clicked() {
            let _ = self.host.set_password(None);
            let _ = self.profile.keystore.delete(PASSWORD_SECRET);
            self.cfg.unattended = false;
            self.host
                .set_unattended(false, self.cfg.unattended_permissions());
            let _ = self.cfg.save(&self.dir);
            self.note("Password removed");
        }

        // ---- trusted devices ----
        ui.add_space(8.0);
        ui.label(RichText::new("Trusted devices").strong());
        let list = self.host.trusted();
        if list.is_empty() {
            ui.label(
                RichText::new("None. Tick \"Remember this device\" when allowing a connection.")
                    .weak(),
            );
        }
        let mut dirty = false;
        for mut d in list {
            let fp = Fingerprint::from_hex(&d.fingerprint)
                .map(|f| f.to_string())
                .unwrap_or_default();
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&d.name).strong());
                    ui.label(RichText::new(fp).monospace().weak());
                    if ui.small_button("Remove").clicked() {
                        self.host.untrust(&d.fingerprint);
                        dirty = true;
                    }
                });
                ui.horizontal(|ui| {
                    let mut c = false;
                    c |= ui.checkbox(&mut d.ask_consent, "ask me first").changed();
                    c |= ui.checkbox(&mut d.permissions.view, "view").changed();
                    c |= ui.checkbox(&mut d.permissions.control, "control").changed();
                    c |= ui
                        .checkbox(&mut d.permissions.clipboard, "clipboard")
                        .changed();
                    c |= ui
                        .checkbox(&mut d.permissions.wake, "wake others")
                        .on_hover_text(
                            "May ask this computer to send Wake-on-LAN packets into its network",
                        )
                        .changed();
                    c |= ui
                        .checkbox(&mut d.require_password, "also require password")
                        .on_hover_text("Two-factor: this device's key AND the password")
                        .changed();
                    if c {
                        self.host.update_trusted(d.clone());
                        dirty = true;
                    }
                });
                ui.label(
                    RichText::new(format!("added {}", nexus_core::audit::format_utc(d.added)))
                        .weak()
                        .small(),
                );
            });
        }
        if dirty {
            self.cfg.trusted = self.host.trusted();
            let _ = self.cfg.save(&self.dir);
        }

        // ---- activity ----
        ui.add_space(8.0);
        ui.label(RichText::new("Recent activity").strong());
        let entries = self.host.audit().map(|a| a.recent(12)).unwrap_or_default();
        if entries.is_empty() {
            ui.label(RichText::new("Nothing yet.").weak());
        }
        for e in entries {
            use nexus_core::audit::AuditEvent as E;
            let color = match e.event {
                E::AuthFailed | E::Locked | E::Denied => Color32::from_rgb(220, 90, 90),
                E::SessionStarted => Color32::from_rgb(90, 170, 90),
                _ => ui.visuals().weak_text_color(),
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(nexus_core::audit::format_utc(e.ts))
                        .monospace()
                        .small(),
                );
                ui.colored_label(color, format!("{:?}", e.event));
                ui.label(RichText::new(format!("{} {} {}", e.peer_name, e.addr, e.detail)).small());
            });
        }
        ui.label(
            RichText::new(format!(
                "Keys stored in: {}",
                self.profile.keystore.backend_name()
            ))
            .weak()
            .small(),
        );
    }

    fn consent_dialog(&mut self, ctx: &egui::Context) {
        let Some(req) = &self.consent else { return };
        let peer = req.peer.clone();
        let mut decision: Option<bool> = None;
        egui::Modal::new(egui::Id::unique("consent")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading("Incoming connection");
            ui.add_space(6.0);
            ui.label(format!("{} wants to connect to this computer.", peer.name));
            if req.via == Via::TrustedKey {
                ui.label(RichText::new("This is a device you trusted earlier.").weak());
            }
            ui.label(
                RichText::new(format!("From {}  ·  key {}", peer.addr, peer.fingerprint))
                    .monospace()
                    .weak(),
            );
            ui.add_space(6.0);
            ui.colored_label(
                Color32::from_rgb(230, 160, 60),
                "Only allow this if you know who it is. Nexus staff will never ask you for a code.",
            );
            ui.checkbox(
                &mut self.consent_control,
                "Allow control of mouse and keyboard",
            );
            ui.checkbox(
                &mut self.consent_clipboard,
                "Share the clipboard (text) in both directions",
            )
            .on_hover_text("Only what is copied during the session is shared");
            ui.checkbox(
                &mut self.consent_wake,
                "Allow it to wake other computers on this network",
            )
            .on_hover_text(
                "Lets that device use this computer to send Wake-on-LAN packets into your network",
            );
            if !req.trusted {
                ui.checkbox(
                    &mut self.consent_remember,
                    "Remember this device (no code needed next time)",
                )
                .on_hover_text(
                    "You will still be asked each time unless you change it under Security.",
                );
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button(RichText::new("Allow").strong()).clicked() {
                    decision = Some(true);
                }
                if ui.button("Reject").clicked() {
                    decision = Some(false);
                }
            });
        });
        if let Some(ok) = decision {
            let req = self.consent.take().unwrap();
            if ok {
                let p = Permissions {
                    view: true,
                    control: self.consent_control,
                    clipboard: self.consent_clipboard,
                    files: false,
                    wake: self.consent_wake,
                };
                if self.consent_remember {
                    req.allow_and_trust(p)
                } else {
                    req.allow(p)
                }
            } else {
                req.deny();
            }
        }
    }

    fn viewer_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let v = self.viewer.as_mut().unwrap();
        let mut disconnect = false;
        let mut save = false;

        egui::Panel::top("viewer_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&v.s.host.name).strong());
                ui.label(RichText::new(format!("{} ms", v.s.rtt().as_millis())).weak());
                ui.label(
                    RichText::new(match v.s.path {
                        PathKind::Direct => "direct",
                        PathKind::Relay => "via relay",
                    })
                    .weak(),
                )
                .on_hover_text(format!("{}", v.s.remote_addr));
                if !v.s.permissions.control {
                    ui.label(RichText::new("view only").weak());
                }
                if v.s.monitors.len() > 1 {
                    let mut sel = v.monitor;
                    egui::ComboBox::from_id_salt("monitor")
                        .selected_text(
                            v.s.monitors
                                .iter()
                                .find(|m| m.index == sel)
                                .map(|m| m.name.clone())
                                .unwrap_or_default(),
                        )
                        .show_ui(ui, |ui| {
                            for m in &v.s.monitors {
                                ui.selectable_value(
                                    &mut sel,
                                    m.index,
                                    format!("{} ({}×{})", m.name, m.width, m.height),
                                );
                            }
                        });
                    if sel != v.monitor {
                        v.monitor = sel;
                        v.s.send(ViewerCmd::Control(Control::SelectMonitor { index: sel }));
                    }
                }
                let q = &mut self.cfg.quality;
                let before = *q;
                egui::ComboBox::from_id_salt("quality")
                    .selected_text(format!("{q:?} quality"))
                    .show_ui(ui, |ui| {
                        for o in [Quality::Low, Quality::Normal, Quality::High] {
                            let (fps, kbps) = o.limits();
                            ui.selectable_value(q, o, format!("{o:?}"))
                                .on_hover_text(format!(
                                    "up to {fps} fps, {:.1} Mbit/s; adapts to the network",
                                    kbps as f32 / 1000.0
                                ));
                        }
                    });
                if *q != before {
                    let (fps, kbps) = q.limits();
                    v.s.set_quality(fps, kbps);
                    save = true;
                }
                if v.s.permissions.clipboard
                    && ui
                        .checkbox(&mut self.cfg.share_clipboard, "Clipboard")
                        .on_hover_text("Share copied text in both directions")
                        .changed()
                {
                    v.s.share_clipboard(self.cfg.share_clipboard.then(clipboard::os));
                    save = true;
                }
                if let Some(mac) = v.s.host.macs.first() {
                    ui.label(RichText::new(format!("MAC {mac}")).weak());
                }
                if ui.button("Disconnect").clicked() {
                    disconnect = true;
                }
            });
        });

        // Upload the newest frame.
        {
            let slot = v.s.frame.lock().unwrap();
            if slot.generation != v.last_gen
                && let Some(f) = &slot.frame
            {
                let img = egui::ColorImage::from_rgba_unmultiplied(
                    [f.width as usize, f.height as usize],
                    &f.rgba,
                );
                match &mut v.tex {
                    Some(t) => t.set(img, TextureOptions::LINEAR),
                    None => v.tex = Some(ctx.load_texture("remote", img, TextureOptions::LINEAR)),
                }
                v.last_gen = slot.generation;
            }
        }

        egui::CentralPanel::no_frame().show(ui, |ui| {
            let avail = ui.available_rect_before_wrap();
            ui.painter().rect_filled(avail, 0.0, Color32::BLACK);
            let Some(tex) = &v.tex else {
                ui.centered_and_justified(|ui| ui.spinner());
                return;
            };
            let size = tex.size_vec2();
            let scale = (avail.width() / size.x).min(avail.height() / size.y);
            let rect = Rect::from_center_size(avail.center(), size * scale);
            let resp = ui.allocate_rect(rect, Sense::click_and_drag());
            ui.painter().image(
                tex.id(),
                rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
            resp.request_focus();
            if v.s.permissions.control {
                forward_input(&ctx, v, rect);
            }
        });

        if save {
            let _ = self.cfg.save(&self.dir);
        }
        if disconnect {
            self.viewer = None; // Drop sends Disconnect.
        }
    }
}

fn norm(rect: Rect, p: Pos2) -> (u16, u16) {
    let x = ((p.x - rect.min.x) / rect.width()).clamp(0.0, 1.0);
    let y = ((p.y - rect.min.y) / rect.height()).clamp(0.0, 1.0);
    ((x * 65535.0).round() as u16, (y * 65535.0).round() as u16)
}

fn key_tap(v: &ViewerUi, usage: u16) {
    v.s.send(ViewerCmd::Input(Input::Key { usage, down: true }));
    v.s.send(ViewerCmd::Input(Input::Key { usage, down: false }));
}

fn forward_input(ctx: &egui::Context, v: &mut ViewerUi, rect: Rect) {
    let events = ctx.input(|i| i.events.clone());
    for ev in events {
        match ev {
            Event::PointerMoved(p) if rect.contains(p) => {
                let n = norm(rect, p);
                if v.last_move != Some(n) {
                    v.last_move = Some(n);
                    v.s.send(ViewerCmd::MouseMove { x: n.0, y: n.1 });
                }
            }
            Event::PointerButton {
                pos,
                button,
                pressed,
                ..
            } if rect.contains(pos) || !pressed => {
                let b = match button {
                    egui::PointerButton::Primary => MouseButton::Left,
                    egui::PointerButton::Secondary => MouseButton::Right,
                    egui::PointerButton::Middle => MouseButton::Middle,
                    egui::PointerButton::Extra1 => MouseButton::Back,
                    egui::PointerButton::Extra2 => MouseButton::Forward,
                };
                let (x, y) = norm(rect, pos);
                // Position reliably before the click so it lands where seen.
                v.s.send(ViewerCmd::Input(Input::MoveAbs { x, y }));
                v.s.send(ViewerCmd::Input(Input::Button {
                    button: b,
                    down: pressed,
                }));
            }
            Event::MouseWheel { unit, delta, .. } => {
                let hover = ctx
                    .input(|i| i.pointer.hover_pos())
                    .is_some_and(|p| rect.contains(p));
                if !hover {
                    continue;
                }
                let k = match unit {
                    egui::MouseWheelUnit::Line => 120.0,
                    egui::MouseWheelUnit::Point => 3.0,
                    egui::MouseWheelUnit::Page => 360.0,
                };
                let d: Vec2 = delta * k;
                let (dx, dy) = (
                    (-d.x).clamp(-32000.0, 32000.0) as i16,
                    d.y.clamp(-32000.0, 32000.0) as i16,
                );
                if dx != 0 || dy != 0 {
                    v.s.send(ViewerCmd::Input(Input::Wheel { dx, dy }));
                }
            }
            Event::Key {
                key,
                physical_key,
                pressed,
                ..
            } => {
                if let Some(usage) = keymap::to_hid(physical_key.unwrap_or(key)) {
                    v.s.send(ViewerCmd::Input(Input::Key {
                        usage,
                        down: pressed,
                    }));
                }
            }
            // egui turns Cmd/Ctrl+C/X/V into clipboard events and swallows the
            // key; the modifier itself was already forwarded.
            Event::Copy => key_tap(v, 0x06),
            Event::Cut => key_tap(v, 0x1B),
            Event::Paste(_) => key_tap(v, 0x19),
            Event::WindowFocused(false) => v.s.send(ViewerCmd::Input(Input::ReleaseAll)),
            _ => {}
        }
    }
}

fn parse_addr(s: &str) -> Option<SocketAddr> {
    let s = s.trim();
    s.parse::<SocketAddr>().ok().or_else(|| {
        s.parse::<std::net::IpAddr>()
            .ok()
            .map(|ip| SocketAddr::new(ip, nexus_proto::DEFAULT_P2P_PORT))
    })
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);

        if let Some(peer) = self.host_active.clone() {
            egui::Panel::top("controlled_banner")
                .frame(
                    egui::Frame::default()
                        .fill(Color32::from_rgb(170, 30, 30))
                        .inner_margin(8.0),
                )
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("⚠ {} is connected to this computer", peer.name))
                                .color(Color32::WHITE)
                                .strong(),
                        );
                        if ui.button("Disconnect").clicked() {
                            self.host.disconnect_active();
                        }
                    });
                });
        }

        if self.viewer.is_some() {
            self.viewer_ui(ui);
        } else {
            egui::CentralPanel::default().show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.home(ui));
            });
        }
        self.consent_dialog(&ctx);

        // Refresh the code / LAN list / session state periodically.
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addr_parsing() {
        assert_eq!(
            parse_addr("192.168.1.2").unwrap().port(),
            nexus_proto::DEFAULT_P2P_PORT
        );
        assert_eq!(parse_addr(" 10.0.0.1:9000 ").unwrap().port(), 9000);
        assert!(parse_addr("nope").is_none());
    }

    #[test]
    fn normalization() {
        let r = Rect::from_min_size(Pos2::new(10.0, 10.0), Vec2::new(100.0, 50.0));
        assert_eq!(norm(r, Pos2::new(10.0, 10.0)), (0, 0));
        assert_eq!(norm(r, Pos2::new(110.0, 60.0)), (65535, 65535));
        assert_eq!(norm(r, Pos2::new(500.0, -5.0)), (65535, 0));
    }
}
