//! The parts of [`Tunnels`] that run a tunnel through Tailscale (see `tailscale.rs`): choosing
//! a port before the start, reading the CLI's output, and noticing when Tailscale disconnects.

use std::{
    path::Path,
    time::{Duration, Instant},
};

use tauri::{AppHandle, Emitter, Manager, Runtime as TauriRuntime};

use super::{LogEvent, Runtime, Status, Tunnels, EVENT_LOG};
use crate::{settings::TunnelConfig, tailscale, AppState};

/// How long to wait for Tailscale to connect, e.g. right after logging in to the computer.
const CONNECT_WAIT: Duration = Duration::from_secs(20);

impl Tunnels {
    /// Runs while the tunnel is claimed as launching. Returns the arguments and command line
    /// for `tailscale`, or `None` when Stop was pressed meanwhile.
    pub(super) async fn prepare_tailscale<R: TauriRuntime>(
        &self,
        app: &AppHandle<R>,
        cfg: &TunnelConfig,
        bin: &Path,
        run_id: u64,
        url: &str,
    ) -> Result<Option<(Vec<String>, String)>, String> {
        let result = self.tailscale_args(app, cfg, bin, run_id, url).await;
        self.finish_setup(app, &cfg.id, run_id, bin, result)
    }

    async fn tailscale_args<R: TauriRuntime>(
        &self,
        app: &AppHandle<R>,
        cfg: &TunnelConfig,
        bin: &Path,
        run_id: u64,
        url: &str,
    ) -> Result<Option<Vec<String>>, String> {
        let id = cfg.id.as_str();
        let deadline = Instant::now() + CONNECT_WAIT;
        loop {
            let status = tailscale::status(bin).await?;
            if !self.map().get(id).is_some_and(|rt| rt.run_id == run_id && !rt.stopping) {
                return Ok(None);
            }
            match status.problem() {
                None => break,
                Some(_) if status.starting() && Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Some(problem) => return Err(problem),
            }
        }

        let mut used = tailscale::used_ports(bin).await?;
        let state = app.try_state::<AppState>();
        let reserved = state
            .as_ref()
            .map(|s| tailscale::reserved_ports(&s.settings.get().tunnels, id))
            .unwrap_or_default();
        let port = {
            // Claimed under the lock, so tunnels started together don't pick the same port.
            let mut map = self.map();
            let others = map.iter().filter(|(other, rt)| other.as_str() != id && rt.active());
            used.extend(others.filter_map(|(_, rt)| rt.tailscale_port));
            let port = tailscale::pick_port(cfg.provider, cfg.tailscale_port, &used, &reserved)
                .ok_or_else(|| tailscale::no_port(cfg.provider))?;
            let Some(rt) = map.get_mut(id).filter(|rt| rt.run_id == run_id) else { return Ok(None) };
            rt.tailscale_port = Some(port);
            port
        };
        match cfg.tailscale_port {
            Some(own) if own != port => self.log_line(
                app,
                id,
                format!("[cloudfairy] Port {own} is in use on Tailscale, so this run's link uses port {port}."),
            ),
            // The first start decides the link. A port that belongs to another tunnel isn't kept.
            None if !reserved.contains(&port) => {
                if let Some(state) = state {
                    let _ = state.settings.update(|s| {
                        if let Some(t) = s.tunnels.iter_mut().find(|t| t.id == id && t.provider == cfg.provider) {
                            t.tailscale_port = Some(port);
                        }
                    });
                }
            }
            _ => {}
        }
        Ok(Some(tailscale::share_args(cfg.provider, port, url)))
    }

    /// Like `handle_line`, for the Tailscale CLI's output.
    pub(super) fn handle_tailscale_line<R: TauriRuntime>(
        &self,
        app: &AppHandle<R>,
        id: &str,
        rt: &mut Runtime,
        line: String,
    ) {
        let _ = app.emit(EVENT_LOG, LogEvent { id, line: &line });
        if rt.view.public_url.is_none() {
            if let Some(url) = tailscale::parse_link(&line) {
                rt.view.public_url = Some(url);
                rt.view.status = Status::Running;
                rt.view.connections = 1;
                rt.view.error = None;
                self.emit(app, id, rt);
            } else if let Some(link) = tailscale::parse_enable_link(&line) {
                // The command waits for the user here, then goes on by itself.
                rt.view.error = Some(format!(
                    "Your tailnet doesn't allow this kind of link yet. Turn it on at {link}"
                ));
                self.emit(app, id, rt);
            }
        }
        rt.log(line);
    }

    /// Shows the tunnel as reconnecting while Tailscale is turned off or signed out. The CLI
    /// keeps running through that and says nothing.
    pub(super) async fn check_tailscale<R: TauriRuntime>(&self, app: &AppHandle<R>, id: &str, run_id: u64, bin: &Path) {
        let Ok(status) = tailscale::status(bin).await else { return };
        let connections = u32::from(status.connected());
        let mut map = self.map();
        let Some(rt) = map.get_mut(id).filter(|rt| rt.run_id == run_id) else { return };
        if rt.view.status == Status::Running && rt.view.connections != connections {
            rt.view.connections = connections;
            self.emit(app, id, rt);
        }
    }
}

/// Why a Tailscale run that nobody stopped has ended.
pub(super) fn exit_error(rt: &Runtime) -> String {
    let output: Vec<&str> = rt
        .logs
        .iter()
        .map(String::as_str)
        .filter(|l| !l.starts_with("[cloudfairy]") && !l.starts_with("$ "))
        .collect();
    let output = output.join("\n");
    if rt.view.status == Status::Running {
        tailscale::explain_drop(&output)
    } else {
        tailscale::explain(&output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{settings::Provider, tunnel::RuntimeView};

    fn running(tunnels: &Tunnels) {
        let rt = Runtime { run_id: 1, provider: Provider::Funnel, ..Default::default() };
        tunnels.map().insert("t".into(), rt);
    }

    #[test]
    fn goes_live_when_tailscale_prints_the_link() {
        let app = tauri::test::mock_app();
        let handle = app.handle().clone();
        let tunnels = Tunnels::default();
        running(&tunnels);
        let feed = |line: &str| tunnels.handle_line(&handle, "t", 1, line.into());
        let view = || tunnels.map()["t"].view.clone();

        feed("         https://login.tailscale.com/f/funnel?node=abc");
        assert!(view().error.unwrap().ends_with("https://login.tailscale.com/f/funnel?node=abc"));
        feed("Available on the internet:");
        assert_ne!(view().status, Status::Running);
        feed("https://pc.tail1234.ts.net:8443/");
        let v = view();
        assert_eq!((v.status, v.connections, v.error), (Status::Running, 1, None));
        assert_eq!(v.public_url.as_deref(), Some("https://pc.tail1234.ts.net:8443"));
    }

    #[test]
    fn explains_why_a_run_ended() {
        let mut rt = Runtime::default();
        for line in ["$ tailscale funnel", "error: first", "sending serve config: odd", "[cloudfairy] note"] {
            rt.log(line.into());
        }
        assert_eq!(exit_error(&rt), "sending serve config: odd");
        rt.view.status = Status::Running;
        assert!(exit_error(&rt).starts_with("Tailscale stopped sharing"));
    }

    async fn wait_for(tunnels: &Tunnels, cfg: &TunnelConfig, done: impl Fn(&RuntimeView) -> bool) -> RuntimeView {
        for _ in 0..150 {
            let view = tunnels.view(cfg.clone()).runtime;
            if done(&view) {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        panic!("timed out\nlogs:\n{}", tunnels.logs(&cfg.id).join("\n"));
    }

    /// Starts two tailnet-only tunnels at once through the real Tailscale:
    /// `cargo test -- --ignored tailnet_tunnels_end_to_end`
    ///
    /// It never opens the links. The first https request to a computer's ts.net name makes
    /// Tailscale get a certificate, which lists that name in public certificate logs.
    #[test]
    #[ignore = "needs Tailscale installed, connected, and HTTPS turned on for the tailnet"]
    fn tailnet_tunnels_end_to_end() {
        tauri::async_runtime::block_on(async {
            let app = tauri::test::mock_app();
            let handle = app.handle().clone();
            let tunnels = Tunnels::default();
            let bin = tailscale::resolve().unwrap();
            let before = tailscale::used_ports(&bin).await.unwrap();
            let cfg = |id: &str| TunnelConfig {
                id: id.into(),
                target: "http://127.0.0.1:9".into(),
                provider: Provider::Tailnet,
                ..Default::default()
            };
            let (a, b) = (cfg("a"), cfg("b"));
            // Routing is off here to check that Tailscale tunnels use the proxy anyway.
            let (ra, rb) = tokio::join!(
                tunnels.start(&handle, &a, &bin, "auto", false),
                tunnels.start(&handle, &b, &bin, "auto", false)
            );
            ra.unwrap();
            rb.unwrap();
            let live = |v: &RuntimeView| v.status == Status::Running;
            let ua = wait_for(&tunnels, &a, live).await.public_url.unwrap();
            let ub = wait_for(&tunnels, &b, live).await.public_url.unwrap();
            assert_ne!(ua, ub, "tunnels started together get their own ports");
            assert!(ua.contains(".ts.net"));
            let during = tailscale::used_ports(&bin).await.unwrap();
            assert_eq!(during.len(), before.len() + 2);

            // The request list and counts come from the proxy.
            let proxy = tunnels.map()["a"].proxy.as_ref().unwrap().url();
            let _ = reqwest::Client::builder().no_proxy().build().unwrap().get(proxy).send().await;
            // Nothing listens on the target, so the one request also counts as failed.
            wait_for(&tunnels, &a, |v| (v.requests, v.request_errors) == (1, 1)).await;

            tunnels.stop("a");
            wait_for(&tunnels, &a, |v| v.status == Status::Stopped).await;

            // Ending the process from outside is a failure, not a normal stop.
            tunnels.map().get_mut("b").unwrap().child.as_mut().unwrap().start_kill().unwrap();
            let v = wait_for(&tunnels, &b, |v| v.status == Status::Error).await;
            assert!(v.error.unwrap().starts_with("Tailscale stopped sharing"));
            assert_eq!(tailscale::used_ports(&bin).await.unwrap(), before, "nothing stays shared");
        });
    }

    /// The address public DNS gives for `host`. This computer's own DNS answers with its tailnet
    /// address, which would skip Funnel.
    async fn public_addr(host: &str, port: u16) -> std::net::SocketAddr {
        let url = format!("https://dns.google/resolve?name={host}&type=A");
        for _ in 0..60 {
            if let Ok(resp) = reqwest::get(&url).await {
                let json: serde_json::Value = serde_json::from_str(&resp.text().await.unwrap_or_default()).unwrap_or_default();
                let answers = json["Answer"].as_array().cloned().unwrap_or_default();
                let ip = answers.iter().find_map(|a| a["data"].as_str()?.parse::<std::net::Ipv4Addr>().ok());
                if let Some(ip) = ip {
                    return (ip, port).into();
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        panic!("the Funnel name never appeared in public DNS");
    }

    /// Opens a real public Funnel link and fetches it over the internet:
    /// `cargo test -- --ignored funnel_tunnel_end_to_end`
    ///
    /// The first run on a computer lists its ts.net name in public certificate logs for good.
    #[test]
    #[ignore = "needs Tailscale with Funnel allowed, and makes this computer's ts.net name public"]
    fn funnel_tunnel_end_to_end() {
        use crate::settings::SettingsStore;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        tauri::async_runtime::block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target = format!("http://{}", listener.local_addr().unwrap());
            tauri::async_runtime::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let reply = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";
                    let _ = sock.write_all(reply.as_bytes()).await;
                }
            });

            let app = tauri::test::mock_app();
            let handle = app.handle().clone();
            let tunnels = Tunnels::default();
            let file = std::env::temp_dir().join(format!("cloudfairy-funnel-test-{}.json", std::process::id()));
            let settings = SettingsStore::load(file.clone());
            let cfg = TunnelConfig {
                id: "f".into(),
                target,
                provider: Provider::Funnel,
                auth_user: "me".into(),
                auth_password: "funnel-test".into(),
                ..Default::default()
            };
            settings.update(|s| s.tunnels.push(cfg.clone())).unwrap();
            handle.manage(AppState { settings, tunnels: tunnels.clone() });
            let bin = tailscale::resolve().unwrap();
            let before = tailscale::used_ports(&bin).await.unwrap();

            tunnels.start(&handle, &cfg, &bin, "auto", true).await.unwrap();
            let url = wait_for(&tunnels, &cfg, |v| v.status == Status::Running).await.public_url.unwrap();
            let (host, port) = crate::tunnel::host_port(&url).unwrap();
            let addr = public_addr(&host, port).await;
            let std::net::IpAddr::V4(ip) = addr.ip() else { unreachable!() };
            assert!(!(ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1])), "not a tailnet address");

            let client = reqwest::Client::builder()
                .no_proxy()
                .resolve(&host, addr)
                .timeout(Duration::from_secs(20))
                .build()
                .unwrap();
            // The relay and the certificate can take a while the first time.
            let mut last = String::new();
            let mut denied = None;
            for _ in 0..30 {
                match client.get(&url).send().await {
                    Ok(r) => {
                        denied = Some(r.status().as_u16());
                        break;
                    }
                    Err(e) => last = format!("{:?}", e.without_url()),
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            assert_eq!(denied, Some(401), "the password guards the public link; last error: {last}");
            let resp = client.get(&url).basic_auth("me", Some("funnel-test")).send().await.unwrap();
            assert_eq!((resp.status().as_u16(), resp.text().await.unwrap().as_str()), (200, "hello"));
            let entries = tunnels.requests("f");
            let visit = entries.iter().find(|e| e.status == Some(200)).unwrap();
            assert!(visit.url.starts_with(&url));
            assert!(visit.ip.as_deref().is_some_and(|ip| ip.parse::<std::net::IpAddr>().is_ok()), "{:?}", visit.ip);

            tunnels.stop("f");
            wait_for(&tunnels, &cfg, |v| v.status == Status::Stopped).await;
            assert_eq!(tailscale::used_ports(&bin).await.unwrap(), before, "nothing stays shared");
            let fresh = reqwest::Client::builder().no_proxy().resolve(&host, addr).timeout(Duration::from_secs(10)).build().unwrap();
            assert!(fresh.get(&url).send().await.is_err(), "the public link is dead after Stop");

            // The port is in the settings file, so the next launch gets the same link.
            let saved = SettingsStore::load(file.clone()).get().tunnels.remove(0);
            assert_eq!(saved.tailscale_port, Some(port));
            tunnels.start(&handle, &saved, &bin, "auto", true).await.unwrap();
            let again = wait_for(&tunnels, &saved, |v| v.status == Status::Running).await.public_url.unwrap();
            assert_eq!(again, url);
            tunnels.stop("f");
            wait_for(&tunnels, &saved, |v| v.status == Status::Stopped).await;
            let _ = std::fs::remove_file(file);
        });
    }
}
