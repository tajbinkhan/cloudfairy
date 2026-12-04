//! Runs `cloudflared tunnel --url …` processes and turns their log output into state.
//! Tunnels that use Tailscale run `tailscale` instead (see `tailscale_start.rs`).

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, OnceLock,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Runtime as TauriRuntime};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::{Child, Command},
};

use crate::{
    capture::Capture,
    child_guard,
    proxy::ProxyHandle,
    requests::{RequestEntry, RequestLog},
    settings::{Provider, TunnelConfig},
    tailscale,
};

mod named_start;
mod routed;
mod tailscale_start;

const MAX_LOG_LINES: usize = 1000;
const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// How often request counts are read from cloudflared's metrics server, in poll ticks (2 s).
const METRICS_TICKS: u32 = 8;
/// How often a Tailscale tunnel checks that Tailscale is still connected, in poll ticks (10 s).
const TAILSCALE_TICKS: u32 = 40;

pub const EVENT_UPDATE: &str = "tunnel-update";
pub const EVENT_LOG: &str = "tunnel-log";
pub const EVENT_REQUEST: &str = "tunnel-request";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    #[default]
    Stopped,
    Starting,
    Running,
    Error,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeView {
    pub status: Status,
    pub public_url: Option<String>,
    pub error: Option<String>,
    pub warning: Option<String>,
    /// Unix time in milliseconds.
    pub started_at: Option<u64>,
    pub connections: u32,
    /// Requests in this run, from cloudflared's metrics server or Cloudfairy's proxy.
    pub requests: u64,
    /// Requests that failed: cloudflared couldn't reach the server, or it answered with a 5xx.
    pub request_errors: u64,
}

/// What the rest of the app hears about a tunnel, for the tray and notifications.
#[derive(Clone, Debug)]
pub enum Change {
    /// Status, link or connection count changed.
    Updated,
    /// The tunnel has a link and its first connection to Cloudflare (once per run).
    Live { id: String, url: String },
    /// The tunnel failed (once per run).
    Failed { id: String, error: String },
}

type Listener = Box<dyn Fn(Change) + Send + Sync>;

#[derive(Clone, Serialize)]
pub struct TunnelView {
    #[serde(flatten)]
    pub config: TunnelConfig,
    #[serde(flatten)]
    pub runtime: RuntimeView,
}

#[derive(Clone, Serialize)]
struct UpdateEvent<'a> {
    id: &'a str,
    #[serde(flatten)]
    runtime: &'a RuntimeView,
}

#[derive(Clone, Serialize)]
struct LogEvent<'a> {
    id: &'a str,
    line: &'a str,
}

#[derive(Clone, Serialize)]
struct RequestEvent<'a> {
    id: &'a str,
    entry: &'a RequestEntry,
}

#[derive(Default)]
struct Runtime {
    view: RuntimeView,
    logs: VecDeque<String>,
    /// Requests read from cloudflared's debug output.
    requests: RequestLog,
    child: Option<Child>,
    /// PID of `child`, kept because tokio forgets it once the process has been reaped.
    pid: Option<u32>,
    /// Set while cloudflared is being spawned, so a second Start can't launch another copy.
    launching: bool,
    /// cloudflared's `connIndex` of each connection to Cloudflare that is up right now.
    conns: HashSet<u32>,
    /// Identifies one launch, so output from an old process can't touch a newer one.
    run_id: u64,
    stopping: bool,
    /// Address of cloudflared's metrics server, read from its log.
    metrics: Option<String>,
    live_announced: bool,
    fail_announced: bool,
    /// This run is a named tunnel on the user's domain (see `named_start.rs`).
    named: bool,
    /// Who carries this run's traffic.
    provider: Provider,
    /// The port this run uses on Tailscale.
    tailscale_port: Option<u16>,
    /// Cloudfairy's proxy for this run, when it routes through one. Dropping it stops it.
    proxy: Option<ProxyHandle>,
    /// Requests the proxy recorded in the latest run. Kept after the run so the list stays.
    capture: Option<Arc<Capture>>,
}

impl Runtime {
    fn active(&self) -> bool {
        self.launching || self.child.is_some()
    }

    fn log(&mut self, line: String) {
        if self.logs.len() >= MAX_LOG_LINES {
            self.logs.pop_front();
        }
        self.logs.push_back(line);
    }
}

#[derive(Default)]
struct Inner {
    map: Mutex<HashMap<String, Runtime>>,
    next_run: AtomicU64,
    /// Runs while `map` is locked, so it must not call back into `Tunnels`.
    listener: OnceLock<Listener>,
}

#[derive(Clone, Default)]
pub struct Tunnels {
    inner: Arc<Inner>,
}

impl Tunnels {
    fn map(&self) -> MutexGuard<'_, HashMap<String, Runtime>> {
        self.inner.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers the one listener for [`Change`]s. It runs while the tunnel map is locked,
    /// so it should only hand the change on (to a channel, say).
    pub fn set_listener(&self, f: impl Fn(Change) + Send + Sync + 'static) {
        let _ = self.inner.listener.set(Box::new(f));
    }

    /// Sends the update to the window and tells the listener what changed.
    fn emit<R: TauriRuntime>(&self, app: &AppHandle<R>, id: &str, rt: &mut Runtime) {
        emit_update(app, id, &rt.view);
        let Some(listener) = self.inner.listener.get() else { return };
        listener(Change::Updated);
        let view = &rt.view;
        if let (Status::Running, Some(url), false) = (view.status, &view.public_url, rt.live_announced) {
            rt.live_announced = true;
            listener(Change::Live { id: id.into(), url: url.clone() });
        }
        if view.status == Status::Error && !rt.fail_announced {
            rt.fail_announced = true;
            let error = view.error.clone().unwrap_or_else(|| "The tunnel stopped.".into());
            listener(Change::Failed { id: id.into(), error });
        }
    }

    /// Marks a tunnel as failed before cloudflared ran, e.g. when it can't be found.
    pub fn fail<R: TauriRuntime>(&self, app: &AppHandle<R>, id: &str, message: String) {
        let mut map = self.map();
        let rt = map.entry(id.to_string()).or_default();
        if rt.active() {
            return;
        }
        rt.view = RuntimeView {
            status: Status::Error,
            error: Some(message.clone()),
            ..Default::default()
        };
        rt.fail_announced = false;
        rt.log(format!("[cloudfairy] {message}"));
        self.emit(app, id, rt);
    }

    pub fn view(&self, config: TunnelConfig) -> TunnelView {
        let runtime = self
            .map()
            .get(&config.id)
            .map(|r| r.view.clone())
            .unwrap_or_default();
        TunnelView { config, runtime }
    }

    pub fn logs(&self, id: &str) -> Vec<String> {
        self.map()
            .get(id)
            .map(|r| r.logs.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn requests(&self, id: &str) -> Vec<RequestEntry> {
        self.map()
            .get(id)
            .map(|r| match &r.capture {
                Some(capture) => capture.entries(),
                None => r.requests.entries(),
            })
            .unwrap_or_default()
    }

    pub fn clear_requests(&self, id: &str) {
        if let Some(rt) = self.map().get_mut(id) {
            rt.requests.clear();
            if let Some(capture) = &rt.capture {
                capture.clear();
            }
        }
    }

    /// Adds a line to a tunnel's log view, for messages that don't come from cloudflared.
    pub fn log_line<R: TauriRuntime>(&self, app: &AppHandle<R>, id: &str, line: String) {
        let mut map = self.map();
        let Some(rt) = map.get_mut(id) else { return };
        let _ = app.emit(EVENT_LOG, LogEvent { id, line: &line });
        rt.log(line);
    }

    pub fn is_active(&self, id: &str) -> bool {
        self.map().get(id).is_some_and(Runtime::active)
    }

    pub fn any_active(&self) -> bool {
        self.map().values().any(Runtime::active)
    }

    /// PIDs of the cloudflared processes running now, and the ports of their metrics servers.
    /// Port suggestions leave these out.
    pub fn own_listeners(&self) -> (Vec<u32>, Vec<u16>) {
        let map = self.map();
        let pids = map.values().filter_map(|rt| rt.pid.filter(|_| rt.child.is_some())).collect();
        let ports = map
            .values()
            .filter_map(|rt| rt.metrics.as_deref()?.rsplit_once(':')?.1.parse().ok())
            .collect();
        (pids, ports)
    }

    /// Starts cloudflared, or the Tailscale CLI for a Tailscale tunnel. With `route`, traffic
    /// goes to a new Cloudfairy proxy for this run (see `proxy.rs`) instead of straight to the
    /// target. Tailscale tunnels always use the proxy.
    pub async fn start<R: TauriRuntime>(
        &self,
        app: &AppHandle<R>,
        cfg: &TunnelConfig,
        bin: &Path,
        protocol: &str,
        route: bool,
    ) -> Result<(), String> {
        if self.is_active(&cfg.id) {
            return Err("This tunnel is already running.".into());
        }
        let route = route || cfg.provider.is_tailscale();
        // Only the proxy checks the password. Without it the link would be open to anyone.
        if !route && !cfg.auth_password.is_empty() {
            let e = "This tunnel has a password, but \"Route tunnels through Cloudfairy\" is off in \
                     Settings. Turn it on, or remove the password in Edit."
                .to_string();
            self.fail(app, &cfg.id, e.clone());
            return Err(e);
        }
        let run_id = self.inner.next_run.fetch_add(1, Ordering::Relaxed) + 1;
        let proxy = match route.then(|| self.launch_proxy(app, cfg, run_id)) {
            Some(Ok(proxy)) => Some(proxy),
            Some(Err(e)) => {
                self.fail(app, &cfg.id, e.clone());
                return Err(e);
            }
            None => None,
        };
        let url = proxy.as_ref().map_or_else(|| cfg.target.clone(), ProxyHandle::url);
        let args = build_args(&url, protocol, cfg.rewrite_host && proxy.is_none());
        let command_line = format!("{} {}", bin.display(), args.join(" "));

        // Claim the tunnel before the first await, so two quick clicks can't both launch it.
        // If the claim fails, dropping `proxy` stops it again.
        {
            let mut map = self.map();
            let rt = map.entry(cfg.id.clone()).or_default();
            if rt.active() {
                return Err("This tunnel is already running.".into());
            }
            rt.view = RuntimeView {
                status: Status::Starting,
                started_at: Some(now_ms()),
                ..Default::default()
            };
            rt.launching = true;
            rt.run_id = run_id;
            rt.stopping = false;
            rt.metrics = None;
            rt.live_announced = false;
            rt.fail_announced = false;
            rt.conns.clear();
            rt.logs.clear();
            rt.requests.clear();
            rt.provider = cfg.provider;
            rt.tailscale_port = None;
            rt.named = cfg.named.is_some() && !cfg.provider.is_tailscale();
            // A named tunnel logs its command once it knows the tunnel's UUID, and a Tailscale
            // one once it has a port.
            if !rt.named && !cfg.provider.is_tailscale() {
                rt.log(format!("$ {command_line}"));
            }
            if let Some(host) = cfg.rewrite_host.then(|| host_header(&cfg.target)).flatten() {
                rt.log(format!(
                    "[cloudfairy] Sending \"Host: {host}\" to your server. \
                     Anyone with the link can reach it while the tunnel runs."
                ));
            }
            rt.capture = proxy.as_ref().map(ProxyHandle::capture);
            if let Some(proxy) = &proxy {
                rt.log(format!(
                    "[cloudfairy] Routing requests through Cloudfairy at {} to {}.",
                    proxy.url(),
                    cfg.target
                ));
            }
            rt.proxy = proxy;
            self.emit(app, &cfg.id, rt);
        }

        let prepared = if cfg.provider.is_tailscale() {
            self.prepare_tailscale(app, cfg, bin, run_id, &url).await?
        } else if let Some(named) = &cfg.named {
            self.prepare_named(app, cfg, named, bin, run_id, args).await?
        } else {
            Some((args, command_line))
        };
        // `None` when it was stopped during the setup.
        let Some((args, command_line)) = prepared else { return Ok(()) };

        let cmd = if cfg.provider.is_tailscale() {
            tailscale::command(bin, &args)
        } else {
            let mut cmd = Command::new(bin);
            cmd.args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            hide_console(&mut cmd);
            cmd
        };
        let spawned = child_guard::spawn(cmd, command_line).await;

        let (stdout, stderr) = {
            let mut map = self.map();
            // Removed, or stopped and started again, while it was launching: dropping
            // `spawned` kills the process.
            let Some(rt) = map.get_mut(&cfg.id).filter(|rt| rt.run_id == run_id) else {
                if let Ok(child) = &spawned {
                    child_guard::exited(child.id());
                }
                return Err("The tunnel was removed while it was starting.".into());
            };
            rt.launching = false;
            let mut child = match spawned {
                Ok(child) => child,
                Err(e) => {
                    let msg = format!("Couldn't launch {} at {}: {e}", cfg.provider.program(), bin.display());
                    rt.proxy = None;
                    rt.view = RuntimeView {
                        status: Status::Error,
                        error: Some(msg.clone()),
                        ..Default::default()
                    };
                    rt.log(format!("[cloudfairy] {msg}"));
                    self.emit(app, &cfg.id, rt);
                    return Err(msg);
                }
            };
            if rt.stopping {
                // Stop was pressed while it was launching; `watch` finishes the cleanup.
                let _ = child.start_kill();
            }
            rt.pid = child.id();
            let streams = (child.stdout.take(), child.stderr.take());
            rt.child = Some(child);
            streams
        };

        if let Some(out) = stdout {
            tauri::async_runtime::spawn(self.clone().pump(app.clone(), cfg.id.clone(), run_id, out));
        }
        if let Some(err) = stderr {
            tauri::async_runtime::spawn(self.clone().pump(app.clone(), cfg.id.clone(), run_id, err));
        }
        tauri::async_runtime::spawn(self.clone().watch(
            app.clone(),
            cfg.id.clone(),
            cfg.target.clone(),
            run_id,
            cfg.provider.is_tailscale().then(|| bin.to_path_buf()),
        ));

        if let Some(warning) = probe_local(&cfg.target).await {
            let mut map = self.map();
            if let Some(rt) = map.get_mut(&cfg.id).filter(|rt| rt.run_id == run_id && !rt.stopping) {
                rt.view.warning = Some(warning.clone());
                rt.log(format!("[cloudfairy] {warning}"));
                self.emit(app, &cfg.id, rt);
            }
        }
        Ok(())
    }

    pub fn stop(&self, id: &str) {
        let mut map = self.map();
        if let Some(rt) = map.get_mut(id).filter(|rt| rt.active()) {
            rt.stopping = true;
            // While it's still launching, `start` kills it as soon as the process exists.
            if let Some(child) = rt.child.as_mut() {
                let _ = child.start_kill();
            }
            rt.log("[cloudfairy] Stopping…".into());
        }
    }

    pub fn remove(&self, id: &str) {
        if let Some(mut rt) = self.map().remove(id) {
            if let Some(mut child) = rt.child.take() {
                let _ = child.start_kill();
                child_guard::exited(rt.pid);
            }
        }
    }

    /// Called when the app exits so no cloudflared process is left behind.
    pub fn kill_all(&self) {
        for rt in self.map().values_mut() {
            rt.stopping = true;
            rt.proxy = None;
            if let Some(child) = rt.child.as_mut() {
                let _ = child.start_kill();
            }
        }
        child_guard::all_stopped();
    }

    async fn pump<R: TauriRuntime, Rd>(self, app: AppHandle<R>, id: String, run_id: u64, reader: Rd)
    where
        Rd: AsyncRead + Unpin + Send + 'static,
    {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            self.handle_line(&app, &id, run_id, line);
        }
    }

    fn handle_line<R: TauriRuntime>(&self, app: &AppHandle<R>, id: &str, run_id: u64, line: String) {
        let mut map = self.map();
        let Some(rt) = map.get_mut(id) else { return };
        if rt.run_id != run_id {
            return;
        }
        if rt.provider.is_tailscale() {
            return self.handle_tailscale_line(app, id, rt, line);
        }

        // When the proxy records this run, its list is the one the window shows. The log-based
        // list numbers entries from 1 too, so its events would overwrite the proxy's entries.
        if rt.capture.is_none() {
            if let Some(entry) = rt.requests.handle_line(&line, now_ms()) {
                let _ = app.emit(EVENT_REQUEST, RequestEvent { id, entry: &entry });
            }
        }
        // Debug lines are only read for requests. They're left out of the log view because
        // they're noisy and carry visitors' headers, cookies included.
        if line.split(' ').nth(1) == Some("DBG") {
            return;
        }

        // cloudflared logs this before its first connection to Cloudflare. Later lines can echo
        // visitors' request URLs, so a look-alike line after that point is ignored.
        if rt.metrics.is_none() && rt.view.status == Status::Starting && rt.conns.is_empty() {
            rt.metrics = metrics_addr(&line);
        }
        let named = rt.named;
        let view = &mut rt.view;
        let mut changed = false;
        if view.public_url.is_none() {
            if let Some(url) = find_quick_url(&line) {
                view.public_url = Some(url);
                changed = true;
            }
        }
        // cloudflared keeps up to four connections, numbered by connIndex. One drop can log both
        // "Connection terminated" and "Unregistered", so track the set rather than a counter.
        let index = conn_index(&line);
        if line.contains("Registered tunnel connection") {
            let fallback = u32::MAX - rt.conns.len() as u32;
            rt.conns.insert(index.unwrap_or(fallback));
            view.status = Status::Running;
            view.error = None;
            changed = true;
        } else if line.contains("Unregistered tunnel connection") || line.contains("Connection terminated") {
            match index {
                Some(i) => {
                    rt.conns.remove(&i);
                }
                None => {
                    if let Some(&any) = rt.conns.iter().next() {
                        rt.conns.remove(&any);
                    }
                }
            }
            changed = true;
        }
        view.connections = rt.conns.len() as u32;
        if line.contains("Unable to reach the origin service") {
            view.warning = Some(routed::UNREACHABLE_WARNING.into());
            changed = true;
        } else if let Some(msg) = error_message(&line) {
            if !rt.stopping && view.status != Status::Running {
                view.error = Some(if named { crate::named::friendly_error(&msg) } else { msg });
                changed = true;
            }
        }

        let _ = app.emit(EVENT_LOG, LogEvent { id, line: &line });
        if changed {
            self.emit(app, id, rt);
        }
        rt.log(line);
    }

    /// Waits for the process to exit. While the local server looks down, it re-checks
    /// every few seconds so the warning disappears once the server comes up.
    /// `tailscale` is the CLI's path when this run uses Tailscale.
    async fn watch<R: TauriRuntime>(
        self,
        app: AppHandle<R>,
        id: String,
        target: String,
        run_id: u64,
        tailscale: Option<PathBuf>,
    ) {
        let mut tick: u32 = 0;
        let (success, description) = loop {
            tokio::time::sleep(POLL_INTERVAL).await;
            tick = tick.wrapping_add(1);
            let (recheck, metrics, proxy_counts) = {
                let mut map = self.map();
                let Some(rt) = map.get_mut(&id) else { return };
                if rt.run_id != run_id {
                    return;
                }
                let Some(child) = rt.child.as_mut() else { return };
                match child.try_wait() {
                    Ok(Some(status)) => break (status.success(), status.to_string()),
                    Ok(None) => {}
                    Err(e) => break (false, e.to_string()),
                }
                let count = tick % METRICS_TICKS == 0 && rt.view.status == Status::Running;
                let metrics = rt.metrics.clone().filter(|_| count);
                let proxy_counts = rt.capture.as_ref().filter(|_| count && tailscale.is_some()).map(|c| c.counts());
                (rt.view.warning.is_some() && tick % 12 == 0, metrics, proxy_counts)
            };
            if let Some(bin) = tailscale.as_ref().filter(|_| tick % TAILSCALE_TICKS == 0) {
                self.check_tailscale(&app, &id, run_id, bin).await;
            }
            if recheck && probe_local(&target).await.is_none() {
                let mut map = self.map();
                if let Some(rt) = map.get_mut(&id).filter(|rt| rt.run_id == run_id) {
                    rt.view.warning = None;
                    rt.log(format!("[cloudfairy] {target} is answering now."));
                    self.emit(&app, &id, rt);
                }
            }
            let counts = match metrics {
                Some(addr) => fetch_metrics(&addr).await,
                None => proxy_counts,
            };
            if let Some(counts) = counts {
                let mut map = self.map();
                if let Some(rt) = map.get_mut(&id).filter(|rt| rt.run_id == run_id) {
                    if (rt.view.requests, rt.view.request_errors) != counts {
                        (rt.view.requests, rt.view.request_errors) = counts;
                        // Only the window shows counts, so the tray isn't rebuilt for them.
                        emit_update(&app, &id, &rt.view);
                    }
                }
            }
        };

        // Let the output readers drain the last lines (they often explain the failure).
        tokio::time::sleep(Duration::from_millis(300)).await;

        let mut map = self.map();
        let Some(rt) = map.get_mut(&id) else { return };
        if rt.run_id != run_id {
            return;
        }
        rt.child = None;
        child_guard::exited(rt.pid.take());
        rt.conns.clear();
        // Nothing but Stop should end a Tailscale run, so even a clean exit is a failure.
        let ended_well = success && !rt.provider.is_tailscale();
        let program = rt.provider.program();
        let reason = if rt.provider.is_tailscale() {
            tailscale_start::exit_error(rt)
        } else {
            format!("cloudflared stopped unexpectedly ({description}).")
        };
        let view = &mut rt.view;
        view.connections = 0;
        view.public_url = None;
        if rt.stopping || ended_well {
            *view = RuntimeView::default();
        } else {
            view.status = Status::Error;
            view.started_at = None;
            if view.error.is_none() {
                view.error = Some(reason);
            }
        }
        rt.log(format!("[cloudfairy] {program} exited ({description})"));
        rt.metrics = None;
        rt.requests.end_run();
        rt.proxy = None;
        self.emit(&app, &id, rt);
    }
}

/// Reads `127.0.0.1:7755` from "Starting metrics server on 127.0.0.1:7755/metrics".
/// Only loopback addresses are accepted, since Cloudfairy connects to it.
fn metrics_addr(line: &str) -> Option<String> {
    let rest = line.split_once(" INF Starting metrics server on ")?.1.trim();
    let addr = rest.strip_suffix("/metrics").unwrap_or(rest);
    let (host, port) = addr.rsplit_once(':')?;
    let loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]");
    (loopback && port.parse::<u16>().is_ok_and(|p| p != 0)).then(|| addr.to_string())
}

async fn fetch_metrics(addr: &str) -> Option<(u64, u64)> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    let client = CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(1))
            .no_proxy()
            .build()
            .unwrap_or_default()
    });
    let response = client.get(format!("http://{addr}/metrics")).send().await.ok()?;
    let text = response.text().await.ok()?;
    Some(parse_metrics(&text))
}

/// Total requests, and failed ones (proxy errors plus 5xx responses), from Prometheus text.
fn parse_metrics(text: &str) -> (u64, u64) {
    let (mut total, mut errors) = (0u64, 0u64);
    for line in text.lines() {
        let Some((name, value)) = line.rsplit_once(' ') else { continue };
        let Ok(value) = value.parse::<f64>() else { continue };
        let value = value.max(0.0) as u64;
        if name == "cloudflared_tunnel_total_requests" {
            total = value;
        } else if name == "cloudflared_tunnel_request_errors"
            || (name.starts_with("cloudflared_tunnel_response_by_code{") && name.contains("status_code=\"5"))
        {
            errors += value;
        }
    }
    (total, errors)
}

fn emit_update<R: TauriRuntime>(app: &AppHandle<R>, id: &str, runtime: &RuntimeView) {
    let _ = app.emit(EVENT_UPDATE, UpdateEvent { id, runtime });
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(windows)]
pub fn hide_console(cmd: &mut Command) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub fn hide_console(_cmd: &mut Command) {}

fn build_args(target: &str, protocol: &str, rewrite_host: bool) -> Vec<String> {
    // Port 0 lets cloudflared pick a free port, which it then logs (see `metrics_addr`).
    // Debug level adds a line per request and per response, which feed the request list.
    let mut args: Vec<String> = vec![
        "tunnel".into(),
        "--no-autoupdate".into(),
        "--metrics".into(),
        "127.0.0.1:0".into(),
        "--loglevel".into(),
        "debug".into(),
    ];
    if matches!(protocol, "quic" | "http2") {
        args.push("--protocol".into());
        args.push(protocol.into());
    }
    // Local HTTPS dev servers almost always use self-signed certificates.
    if target.starts_with("https://") && host_port(target).is_some_and(|(h, _)| is_loopback(&h)) {
        args.push("--no-tls-verify".into());
    }
    if let Some(host) = rewrite_host.then(|| host_header(target)).flatten() {
        args.push("--http-host-header".into());
        args.push(host);
    }
    args.push("--url".into());
    args.push(target.into());
    args
}

/// Accepts `3000`, `:3000`, `localhost:3000`, `127.0.0.1:8080/app` or a full http(s) URL.
pub fn normalize_target(input: &str) -> Result<String, String> {
    let s = input.trim().trim_end_matches('/');
    let s = s.strip_prefix(':').unwrap_or(s);
    if s.is_empty() {
        return Err("Enter a port (like 3000) or a local address.".into());
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        let port = s
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or("Port must be a number from 1 to 65535.")?;
        return Ok(format!("http://localhost:{port}"));
    }

    let url = if s.contains("://") {
        s.to_string()
    } else {
        format!("http://{s}")
    };
    let scheme = url.split("://").next().unwrap_or_default().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err("Only http:// and https:// addresses are supported.".into());
    }
    match host_port(&url) {
        Some((host, _)) if !host.is_empty() && !host.contains(char::is_whitespace) => Ok(url),
        _ => Err("That doesn't look like a valid address. Try something like localhost:3000.".into()),
    }
}

/// The `host[:port]` part of a URL, as a browser would send it in the `Host` header.
pub(crate) fn host_header(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    (!authority.is_empty()).then(|| authority.to_string())
}

pub(crate) fn host_port(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    let default_port = if scheme.eq_ignore_ascii_case("https") { 443 } else { 80 };

    if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None if after.is_empty() => default_port,
            None => return None,
        };
        return Some((format!("[{host}]"), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host.to_string(), port.parse().ok()?)),
        None => Some((authority.to_string(), default_port)),
    }
}

pub(crate) fn is_loopback(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']).to_ascii_lowercase();
    h == "localhost" || h.ends_with(".localhost") || h == "::1" || h == "0.0.0.0" || h.starts_with("127.")
}

/// Returns a warning when nothing is listening on the target yet.
async fn probe_local(target: &str) -> Option<String> {
    let (host, port) = host_port(target)?;
    let addr = format!("{host}:{port}");
    // Try every address at once. `localhost` resolves to ::1 first, and on Windows a refused
    // connection there takes about 2 s, which used up the timeout before 127.0.0.1 was tried.
    let connect = async {
        let addrs: Vec<_> = tokio::net::lookup_host(addr.clone()).await?.collect();
        // `select_ok` panics on an empty list.
        if addrs.is_empty() {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no addresses"));
        }
        let attempts = addrs.into_iter().map(|a| Box::pin(tokio::net::TcpStream::connect(a)));
        futures_util::future::select_ok(attempts).await.map(|_| ())
    };
    match tokio::time::timeout(Duration::from_millis(800), connect).await {
        Ok(Ok(())) => None,
        _ => Some(format!(
            "Nothing is answering on {addr} yet. The link will show an error page until your local server is running."
        )),
    }
}

fn find_quick_url(line: &str) -> Option<String> {
    let mut rest = line;
    while let Some(i) = rest.find("https://") {
        let tail = &rest[i..];
        let end = tail[8..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '.'))
            .map_or(tail.len(), |e| e + 8);
        let candidate = tail[..end].trim_end_matches('.');
        if candidate.ends_with(".trycloudflare.com") && candidate != "https://api.trycloudflare.com" {
            return Some(candidate.to_string());
        }
        rest = &tail[8..];
    }
    None
}

/// Reads `connIndex=2` from a cloudflared log line.
fn conn_index(line: &str) -> Option<u32> {
    let rest = &line[line.find("connIndex=")? + "connIndex=".len()..];
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// Extracts the message from a cloudflared `ERR` log line.
fn error_message(line: &str) -> Option<String> {
    let (_, msg) = line.split_once(" ERR ")?;
    let msg = msg.trim();
    (!msg.is_empty()).then(|| msg.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_targets() {
        assert_eq!(normalize_target("3000").unwrap(), "http://localhost:3000");
        assert_eq!(normalize_target(" :8080 ").unwrap(), "http://localhost:8080");
        assert_eq!(normalize_target("127.0.0.1:5173/").unwrap(), "http://127.0.0.1:5173");
        assert_eq!(normalize_target("https://localhost:8443").unwrap(), "https://localhost:8443");
        assert_eq!(normalize_target("http://[::1]:9000/app").unwrap(), "http://[::1]:9000/app");
        assert!(normalize_target("0").is_err());
        assert!(normalize_target("70000").is_err());
        assert!(normalize_target("ftp://localhost").is_err());
        assert!(normalize_target("").is_err());
        assert!(normalize_target("localhost:abc").is_err());
    }

    #[test]
    fn parses_host_and_port() {
        assert_eq!(host_port("http://localhost:3000").unwrap(), ("localhost".into(), 3000));
        assert_eq!(host_port("https://example.test/x").unwrap(), ("example.test".into(), 443));
        assert_eq!(host_port("http://[::1]:81").unwrap(), ("[::1]".into(), 81));
    }

    #[test]
    fn finds_quick_tunnel_url() {
        let line = "2026-11-17T09:32:19Z INF |  https://con-disposition-reveal-comparing.trycloudflare.com                                |";
        assert_eq!(
            find_quick_url(line).as_deref(),
            Some("https://con-disposition-reveal-comparing.trycloudflare.com")
        );
        assert_eq!(find_quick_url("INF Requesting new quick Tunnel on trycloudflare.com..."), None);
        assert_eq!(find_quick_url("ERR failed to reach https://api.trycloudflare.com/tunnel"), None);
    }

    #[test]
    fn extracts_errors() {
        assert_eq!(
            error_message("2026-11-17T09:32:34Z ERR no more connections active and exiting").as_deref(),
            Some("no more connections active and exiting")
        );
        assert_eq!(error_message("2026-11-17T09:32:34Z INF Tunnel server stopped"), None);
    }

    #[test]
    fn reads_conn_index() {
        assert_eq!(conn_index("INF Registered tunnel connection connIndex=2 connection=abc"), Some(2));
        assert_eq!(conn_index("ERR Connection terminated error=x connIndex=13"), Some(13));
        assert_eq!(conn_index("INF Starting tunnel"), None);
    }

    #[test]
    fn counts_connections_by_index() {
        let app = tauri::test::mock_app();
        let handle = app.handle().clone();
        let tunnels = Tunnels::default();
        tunnels.map().insert(
            "t".into(),
            Runtime {
                run_id: 1,
                ..Default::default()
            },
        );
        let feed = |line: &str| tunnels.handle_line(&handle, "t", 1, line.into());
        let view = || tunnels.map()["t"].view.clone();

        feed("INF Registered tunnel connection connIndex=0 connection=a");
        feed("INF Registered tunnel connection connIndex=1 connection=b");
        assert_eq!((view().status, view().connections), (Status::Running, 2));

        // One drop logs two lines; it must only count once.
        feed("ERR Connection terminated error=\"timeout\" connIndex=0");
        feed("INF Unregistered tunnel connection connIndex=0 event=0");
        assert_eq!(view().connections, 1);

        feed("INF Unregistered tunnel connection connIndex=1 event=0");
        assert_eq!((view().status, view().connections), (Status::Running, 0));
        assert!(view().error.is_none(), "drops while running aren't shown as a failure");

        feed("INF Registered tunnel connection connIndex=1 connection=c");
        assert_eq!(view().connections, 1);
    }

    #[test]
    fn builds_args() {
        assert_eq!(
            build_args("https://localhost:8443", "http2", false),
            ["tunnel", "--no-autoupdate", "--metrics", "127.0.0.1:0", "--loglevel", "debug", "--protocol", "http2", "--no-tls-verify", "--url", "https://localhost:8443"]
        );
        assert_eq!(
            build_args("http://localhost:3000", "auto", false),
            ["tunnel", "--no-autoupdate", "--metrics", "127.0.0.1:0", "--loglevel", "debug", "--url", "http://localhost:3000"]
        );
        assert_eq!(
            build_args("http://localhost:5173/app", "auto", true),
            ["tunnel", "--no-autoupdate", "--metrics", "127.0.0.1:0", "--loglevel", "debug", "--http-host-header", "localhost:5173", "--url", "http://localhost:5173/app"]
        );
    }

    #[test]
    fn reads_metrics_address() {
        let line = "2026-11-19T04:39:11Z INF Starting metrics server on 127.0.0.1:7755/metrics";
        assert_eq!(metrics_addr(line).as_deref(), Some("127.0.0.1:7755"));
        assert_eq!(metrics_addr("INF Starting metrics server on 10.0.0.5:7755/metrics"), None);
        assert_eq!(metrics_addr("INF Starting metrics server on 127.0.0.1:0/metrics"), None);
        assert_eq!(metrics_addr("INF Registered tunnel connection"), None);
        // An error line echoing a visitor's URL isn't taken for the real one.
        let echoed = "2026-11-19T04:40:00Z ERR Unable to reach the origin service \
                      dest=https://x.trycloudflare.com/Starting metrics server on 127.0.0.1:6379/metrics";
        assert_eq!(metrics_addr(echoed), None);
    }

    #[test]
    fn counts_requests_and_errors() {
        let text = "# HELP cloudflared_tunnel_total_requests Amount of requests proxied\n\
            cloudflared_tunnel_concurrent_requests_per_tunnel 0\n\
            cloudflared_tunnel_request_errors 2\n\
            cloudflared_tunnel_response_by_code{status_code=\"200\"} 40\n\
            cloudflared_tunnel_response_by_code{status_code=\"404\"} 3\n\
            cloudflared_tunnel_response_by_code{status_code=\"502\"} 1\n\
            cloudflared_tunnel_total_requests 46\n";
        assert_eq!(parse_metrics(text), (46, 3));
        assert_eq!(parse_metrics(""), (0, 0));
    }

    #[test]
    fn host_header_keeps_port_and_drops_path() {
        assert_eq!(host_header("http://127.0.0.1:8000/app?x=1").as_deref(), Some("127.0.0.1:8000"));
        assert_eq!(host_header("https://[::1]:8443").as_deref(), Some("[::1]:8443"));
        assert_eq!(host_header("http://localhost").as_deref(), Some("localhost"));
        assert_eq!(host_header("localhost:3000"), None);
    }
    /// Full run against the real cloudflared and Cloudflare's network:
    /// `cargo test -- --ignored quick_tunnel_end_to_end`
    #[test]
    #[ignore = "needs network access and cloudflared on PATH"]
    fn quick_tunnel_end_to_end() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        tauri::async_runtime::block_on(async {
            // Reserve a free port, but don't serve on it yet.
            let port = {
                let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                l.local_addr().unwrap().port()
            };
            let app = tauri::test::mock_app();
            let handle = app.handle().clone();
            let tunnels = Tunnels::default();
            let cfg = TunnelConfig {
                id: "e2e".into(),
                name: "e2e".into(),
                target: normalize_target(&format!("127.0.0.1:{port}")).unwrap(),
                rewrite_host: false,
                start_on_open: false,
                ..Default::default()
            };
            let bin = which::which("cloudflared").expect("cloudflared on PATH");
            let changes = Arc::new(Mutex::new(Vec::new()));
            let sink = changes.clone();
            tunnels.set_listener(move |c| sink.lock().unwrap().push(c));

            tunnels.start(&handle, &cfg, &bin, "auto", false).await.unwrap();
            assert!(tunnels.start(&handle, &cfg, &bin, "auto", false).await.is_err(), "double start is rejected");
            assert!(tunnels.view(cfg.clone()).runtime.warning.is_some(), "warns while nothing listens");

            let view = wait_for(&tunnels, &cfg, 60, |v| v.status == Status::Running && v.public_url.is_some()).await;
            let url = view.public_url.unwrap();
            println!("public url: {url}");

            // Now bring the local server up; the warning should clear by itself.
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
            tauri::async_runtime::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    tauri::async_runtime::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let body = "hello from cloudfairy";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            wait_for(&tunnels, &cfg, 10, |v| v.warning.is_none()).await;

            // A brand-new hostname can take a few seconds to resolve.
            let client = reqwest::Client::new();
            let mut body = String::new();
            for _ in 0..30 {
                if let Ok(r) = client.get(&url).send().await {
                    if r.status().is_success() {
                        body = r.text().await.unwrap_or_default();
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            assert_eq!(body, "hello from cloudfairy", "request through the public URL reaches the local server");

            let view = wait_for(&tunnels, &cfg, 10, |v| v.requests >= 1).await;
            assert_eq!(view.request_errors, 0, "the request is counted from cloudflared's metrics");
            let entries = tunnels.requests(&cfg.id);
            let ok = entries.iter().find(|e| e.url == format!("{url}/") && e.status == Some(200));
            assert!(ok.is_some_and(|e| e.method == "GET"), "the request is listed from the debug log: {entries:?}");
            assert!(
                tunnels.logs(&cfg.id).iter().all(|l| !l.contains(" DBG ")),
                "debug lines stay out of the log view"
            );
            let live = changes.lock().unwrap().iter().filter(|c| matches!(c, Change::Live { .. })).count();
            assert_eq!(live, 1, "the listener hears about going live once");

            tunnels.stop(&cfg.id);
            let view = wait_for(&tunnels, &cfg, 10, |v| v.status == Status::Stopped).await;
            assert!(view.public_url.is_none());
            assert!(!tunnels.is_active(&cfg.id));
        });
    }

    async fn wait_for(
        tunnels: &Tunnels,
        cfg: &TunnelConfig,
        secs: u64,
        done: impl Fn(&RuntimeView) -> bool,
    ) -> RuntimeView {
        let deadline = std::time::Instant::now() + Duration::from_secs(secs);
        loop {
            let view = tunnels.view(cfg.clone()).runtime;
            if done(&view) {
                return view;
            }
            if std::time::Instant::now() > deadline {
                panic!("timed out; state {view:?}\nlogs:\n{}", tunnels.logs(&cfg.id).join("\n"));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

#[cfg(test)]
mod probe_tests {
    /// A server on 127.0.0.1 only must count as answering for a `localhost` target, even
    /// though `localhost` resolves to ::1 first.
    #[test]
    fn localhost_target_finds_ipv4_only_server() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            assert_eq!(super::probe_local(&format!("http://localhost:{port}")).await, None);
            drop(listener);
            assert!(super::probe_local(&format!("http://127.0.0.1:{port}")).await.is_some());
        });
    }
}
