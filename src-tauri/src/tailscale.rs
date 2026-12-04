//! Tunnels through Tailscale instead of Cloudflare: `tailscale funnel` for a public link, and
//! `tailscale serve` for a link that only works inside the user's tailnet.
//!
//! Both run in the foreground. tailscaled ties what they share to that process, so the link
//! goes away when the process ends, even when it is killed. Cloudfairy never uses `--bg` and
//! never touches serve settings the user made elsewhere.
//!
//! Tailscale reports no requests or metrics, so these tunnels always go through Cloudfairy's
//! proxy, whatever the "Route tunnels through Cloudfairy" setting says.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde::Serialize;
use serde_json::Value;
use tauri::State;
use tokio::process::Command;

use crate::{
    settings::{Provider, TunnelConfig},
    tunnel::{hide_console, TunnelView},
    AppState, CmdResult,
};

/// The only ports Tailscale lets Funnel use.
const FUNNEL_PORTS: [u16; 3] = [443, 8443, 10000];
/// Extra ports for tailnet-only tunnels, which can use any.
const TAILNET_PORTS: std::ops::RangeInclusive<u16> = 8444..=8499;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

const NOT_RUNNING: &str = "Tailscale isn't running on this computer. Open Tailscale, then start the tunnel again.";

// ---------------------------------------------------------------- finding and running the CLI

/// Finds the Tailscale command line program.
pub fn resolve() -> Result<PathBuf, String> {
    // On macOS, `tailscale` on the PATH can be a shell script that runs the app's binary as a
    // child. Killing the script would leave that child sharing, so the app's binary goes first.
    let mac_app = PathBuf::from("/Applications/Tailscale.app/Contents/MacOS/Tailscale");
    if cfg!(target_os = "macos") && mac_app.is_file() {
        return Ok(mac_app);
    }
    if let Ok(path) = which::which("tailscale") {
        return Ok(path);
    }
    // GUI apps (especially on macOS) often don't inherit the shell's PATH.
    let mut places: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        if let Ok(base) = std::env::var("ProgramFiles") {
            places.push(PathBuf::from(base).join("Tailscale").join("tailscale.exe"));
        }
    } else {
        places.extend(["/opt/homebrew/bin/tailscale", "/usr/local/bin/tailscale", "/usr/bin/tailscale"].map(PathBuf::from));
    }
    places
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| "Tailscale isn't installed on this computer. Get it from https://tailscale.com/download.".into())
}

/// A Tailscale command with its output piped and no console window.
pub fn command(bin: &Path, args: &[String]) -> Command {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        // The macOS app's binary opens the app instead of acting as the CLI without this.
        .env("TAILSCALE_BE_CLI", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_console(&mut cmd);
    cmd
}

/// Runs a short command that prints JSON.
async fn run_json(bin: &Path, args: &[&str]) -> Result<Value, String> {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let out = tokio::time::timeout(COMMAND_TIMEOUT, command(bin, &args).output())
        .await
        .map_err(|_| "Tailscale didn't answer within 10 seconds.".to_string())?
        .map_err(|e| format!("Couldn't run Tailscale at {}: {e}", bin.display()))?;
    serde_json::from_slice(&out.stdout).map_err(|_| explain(&String::from_utf8_lossy(&out.stderr)))
}

// ---------------------------------------------------------------- state

/// Whether Tailscale is connected on this computer, from `tailscale status --json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// `Running`, `Stopped`, `NeedsLogin` and so on.
    pub state: String,
    pub dns_name: Option<String>,
    pub version: Option<String>,
}

impl Status {
    fn parse(v: &Value) -> Self {
        let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
        Self {
            state: text(&v["BackendState"]).unwrap_or_default(),
            dns_name: text(&v["Self"]["DNSName"]).map(|n| n.trim_end_matches('.').to_string()),
            // "1.104.6-t3b273a64c-gdf9d2ed85"
            version: text(&v["Version"]).map(|s| s.split('-').next().unwrap_or_default().to_string()),
        }
    }

    pub fn connected(&self) -> bool {
        self.state == "Running"
    }

    /// Tailscale is on its way up, so it's worth waiting.
    pub fn starting(&self) -> bool {
        matches!(self.state.as_str(), "Starting" | "NoState")
    }

    /// What the user has to do before a tunnel can start.
    pub fn problem(&self) -> Option<String> {
        Some(match self.state.as_str() {
            "Running" => return None,
            "NeedsLogin" => "Sign in to Tailscale on this computer, then start the tunnel again.".into(),
            "NeedsMachineAuth" => "An admin of your tailnet has to approve this computer first.".into(),
            "Stopped" => "Tailscale is turned off. Connect it, then start the tunnel again.".into(),
            "Starting" | "NoState" => "Tailscale is still connecting. Try again in a moment.".into(),
            _ => NOT_RUNNING.into(),
        })
    }
}

pub async fn status(bin: &Path) -> Result<Status, String> {
    Ok(Status::parse(&run_json(bin, &["status", "--json", "--peers=false"]).await?))
}

// ---------------------------------------------------------------- ports

/// Ports this computer already shares something on, from Cloudfairy or anywhere else.
pub async fn used_ports(bin: &Path) -> Result<BTreeSet<u16>, String> {
    Ok(parse_used_ports(&run_json(bin, &["serve", "status", "--json"]).await?))
}

fn parse_used_ports(config: &Value) -> BTreeSet<u16> {
    let keys = |v: &Value| v.as_object().map(|m| m.keys().cloned().collect::<Vec<_>>()).unwrap_or_default();
    let mut used: BTreeSet<u16> = keys(&config["TCP"]).iter().filter_map(|k| k.parse().ok()).collect();
    // Web and AllowFunnel are keyed by "host:port". A port left open to Funnel counts as used
    // even with nothing on it, or a tailnet-only tunnel there would be public.
    for section in ["Web", "AllowFunnel"] {
        used.extend(keys(&config[section]).iter().filter_map(|k| k.rsplit_once(':')?.1.parse::<u16>().ok()));
    }
    // One config per `serve` or `funnel` running in the foreground.
    if let Some(sessions) = config["Foreground"].as_object() {
        used.extend(sessions.values().flat_map(parse_used_ports));
    }
    used
}

/// Picks the port for a tunnel, which decides its link. A tunnel keeps its own port when it
/// can, and stays off ports other saved tunnels keep (`reserved`) while there is another choice.
/// Otherwise a link could lead to a different app after the next start.
pub fn pick_port(provider: Provider, own: Option<u16>, used: &BTreeSet<u16>, reserved: &BTreeSet<u16>) -> Option<u16> {
    let extra = (provider == Provider::Tailnet).then_some(TAILNET_PORTS).into_iter().flatten();
    let free: Vec<u16> = FUNNEL_PORTS.into_iter().chain(extra).filter(|p| !used.contains(p)).collect();
    own.filter(|p| free.contains(p))
        .or_else(|| free.iter().copied().find(|p| !reserved.contains(p)))
        .or_else(|| free.first().copied())
}

/// Ports kept for saved Tailscale tunnels other than `id`.
pub fn reserved_ports(tunnels: &[TunnelConfig], id: &str) -> BTreeSet<u16> {
    tunnels
        .iter()
        .filter(|t| t.id != id && t.provider.is_tailscale())
        .filter_map(|t| t.tailscale_port)
        .collect()
}

pub fn no_port(provider: Provider) -> String {
    match provider {
        Provider::Tailnet => "Every port Cloudfairy uses for tailnet links is taken. Stop another Tailscale tunnel first.",
        _ => "Tailscale Funnel has three ports (443, 8443 and 10000), and all of them are in use. \
              Stop another Tailscale tunnel first.",
    }
    .into()
}

pub fn share_args(provider: Provider, port: u16, url: &str) -> Vec<String> {
    let verb = if provider == Provider::Tailnet { "serve" } else { "funnel" };
    vec![verb.into(), format!("--https={port}"), url.into()]
}

// ---------------------------------------------------------------- reading the output

/// The link from a line that holds nothing else, like `https://pc.tail1234.ts.net:8443/`.
pub fn parse_link(line: &str) -> Option<String> {
    let url = line.trim().trim_end_matches('/');
    let (host, port) = match url.strip_prefix("https://")?.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (url.strip_prefix("https://")?, None),
    };
    let host_ok = host.ends_with(".ts.net") && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'));
    let port_ok = port.map_or(true, |p| p.parse::<u16>().is_ok());
    (host_ok && port_ok).then(|| url.to_string())
}

/// The page where the user turns on Funnel or HTTPS for their tailnet. Tailscale prints it on
/// its own line the first time either is needed.
pub fn parse_enable_link(line: &str) -> Option<String> {
    let url = line.trim();
    let ok = url.starts_with("https://login.tailscale.com/") && !url.contains(char::is_whitespace);
    ok.then(|| url.to_string())
}

/// Recognizes failures the user can fix.
fn classify(output: &str) -> Option<String> {
    let o = output.to_ascii_lowercase();
    let has = |s: &str| o.contains(s);
    Some(if has("access denied") || has("--operator") {
        if cfg!(windows) {
            "Tailscale didn't let Cloudfairy share this. Another Windows user may be signed in to Tailscale.".into()
        } else {
            "Tailscale only lets root share from this computer. Run \"sudo tailscale set --operator=$USER\" once \
             in a terminal, then start the tunnel again."
                .into()
        }
    } else if has("listener already exists") {
        "Something else just started using the same Tailscale port. Start the tunnel again to use another one.".into()
    } else if has("\"funnel\" node attribute not set") {
        "Your tailnet's access policy doesn't allow Funnel on this computer. An admin can allow it. \
         See https://tailscale.com/s/no-funnel."
            .into()
    } else if has("https must be enabled") || has("https cert support is not enabled") {
        "HTTPS certificates are off for your tailnet. An admin can turn them on. See https://tailscale.com/s/https.".into()
    } else if has("failed to connect to local tailscale") {
        NOT_RUNNING.into()
    } else {
        return None;
    })
}

/// Why a command failed: known advice, or the last thing Tailscale said.
pub fn explain(output: &str) -> String {
    classify(output).unwrap_or_else(|| {
        output
            .lines()
            .map(str::trim)
            .rfind(|l| !l.is_empty())
            .map(|l| l.chars().take(300).collect())
            .unwrap_or_else(|| "Tailscale stopped without saying why.".into())
    })
}

/// Why a tunnel that was live ended by itself.
pub fn explain_drop(output: &str) -> String {
    classify(output).unwrap_or_else(|| {
        "Tailscale stopped sharing this tunnel. Check that Tailscale is connected, then start the tunnel again.".into()
    })
}

// ---------------------------------------------------------------- commands

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    installed: bool,
    connected: bool,
    version: Option<String>,
    dns_name: Option<String>,
    problem: Option<String>,
}

#[tauri::command]
pub async fn tailscale_info() -> Info {
    let found = resolve();
    let installed = found.is_ok();
    let status = match found {
        Ok(bin) => status(&bin).await,
        Err(e) => Err(e),
    };
    match status {
        Ok(s) => Info {
            installed,
            connected: s.connected(),
            problem: s.problem(),
            version: s.version,
            dns_name: s.dns_name,
        },
        Err(problem) => Info {
            installed,
            connected: false,
            version: None,
            dns_name: None,
            problem: Some(problem),
        },
    }
}

/// Chooses between Cloudflare, Tailscale Funnel and a tailnet-only link.
#[tauri::command]
pub fn set_tunnel_provider(state: State<AppState>, id: String, provider: Provider) -> CmdResult<TunnelView> {
    if state.tunnels.is_active(&id) {
        return Err("Stop the tunnel before editing it.".into());
    }
    let cfg = state.settings.update(|s| {
        s.tunnels.iter_mut().find(|t| t.id == id).map(|t| {
            if t.provider != provider {
                t.provider = provider;
                // A public link and a tailnet link shouldn't share an address by accident.
                t.tailscale_port = None;
            }
            t.clone()
        })
    })?;
    cfg.map(|c| state.tunnels.view(c)).ok_or_else(|| "Tunnel not found.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn set(ports: &[u16]) -> BTreeSet<u16> {
        ports.iter().copied().collect()
    }

    #[test]
    fn reads_the_link() {
        // Lines printed by tailscale 1.104.6.
        assert_eq!(parse_link("https://pc.tail1234.ts.net/").as_deref(), Some("https://pc.tail1234.ts.net"));
        assert_eq!(parse_link("https://pc.tail1234.ts.net:8443/").as_deref(), Some("https://pc.tail1234.ts.net:8443"));
        for other in [
            "Available on the internet:",
            "|-- proxy http://127.0.0.1:3000",
            "Press Ctrl+C to exit.",
            "https://login.tailscale.com/f/funnel?node=abc",
            "https://pc.tail1234.ts.net:99999/",
            "https://evil.example/?x=.ts.net",
            "see https://pc.tail1234.ts.net/ for more",
            "",
        ] {
            assert_eq!(parse_link(other), None, "{other:?}");
        }
    }

    #[test]
    fn reads_the_enable_link() {
        assert_eq!(
            parse_enable_link("         https://login.tailscale.com/f/funnel?node=abc").as_deref(),
            Some("https://login.tailscale.com/f/funnel?node=abc")
        );
        assert_eq!(parse_enable_link("https://login.tailscale.com.evil.example/f"), None);
        assert_eq!(parse_enable_link("To enable, visit:"), None);
    }

    #[test]
    fn finds_used_ports_everywhere() {
        assert!(parse_used_ports(&json!({})).is_empty());
        let config = json!({
            "TCP": { "443": { "HTTPS": true }, "2222": { "TCPForward": "127.0.0.1:22" } },
            "Web": { "pc.tail1234.ts.net:443": { "Handlers": { "/": { "Proxy": "http://127.0.0.1:3000" } } } },
            "AllowFunnel": { "pc.tail1234.ts.net:10000": true },
            "Foreground": {
                "cf564015be949229": {
                    "TCP": { "8443": { "HTTPS": true } },
                    "Web": { "pc.tail1234.ts.net:8443": { "Handlers": {} } }
                }
            }
        });
        assert_eq!(parse_used_ports(&config), set(&[443, 2222, 8443, 10000]));
    }

    #[test]
    fn keeps_a_tunnels_port() {
        let none = set(&[]);
        let pick = |own, used: &[u16], reserved: &[u16]| pick_port(Provider::Funnel, own, &set(used), &set(reserved));
        assert_eq!(pick(None, &[], &[]), Some(443));
        assert_eq!(pick(Some(8443), &[], &[]), Some(8443), "its own port, even when a better one is free");
        assert_eq!(pick(None, &[], &[443]), Some(8443), "another tunnel's port is left alone");
        assert_eq!(pick(Some(443), &[443], &[]), Some(8443), "its own port is taken");
        assert_eq!(pick(None, &[443], &[8443, 10000]), Some(8443), "a kept port is better than none");
        assert_eq!(pick(None, &[443, 8443, 10000], &[]), None);
        assert_eq!(pick(Some(8450), &[], &[]), Some(443), "Funnel can't use a tailnet port");
        assert_eq!(pick_port(Provider::Tailnet, None, &set(&FUNNEL_PORTS), &none), Some(8444));
        assert_eq!(pick_port(Provider::Tailnet, Some(8450), &none, &none), Some(8450));
    }

    #[test]
    fn reserves_other_tailscale_tunnels_ports() {
        let t = |id: &str, provider, port| TunnelConfig {
            id: id.into(),
            provider,
            tailscale_port: port,
            ..Default::default()
        };
        let tunnels = [
            t("a", Provider::Funnel, Some(443)),
            t("b", Provider::Tailnet, Some(8443)),
            t("c", Provider::Cloudflare, Some(10000)),
            t("d", Provider::Funnel, None),
        ];
        assert_eq!(reserved_ports(&tunnels, "a"), set(&[8443]));
        assert_eq!(reserved_ports(&tunnels, "d"), set(&[443, 8443]));
    }

    #[test]
    fn builds_args() {
        assert_eq!(
            share_args(Provider::Funnel, 443, "http://127.0.0.1:5000"),
            ["funnel", "--https=443", "http://127.0.0.1:5000"]
        );
        assert_eq!(
            share_args(Provider::Tailnet, 8444, "http://127.0.0.1:5000"),
            ["serve", "--https=8444", "http://127.0.0.1:5000"]
        );
    }

    #[test]
    fn parses_status() {
        let s = Status::parse(&json!({
            "Version": "1.104.6-t3b273a64c-gdf9d2ed85",
            "BackendState": "Running",
            "Self": { "DNSName": "pc.tail1234.ts.net." }
        }));
        assert_eq!(s.dns_name.as_deref(), Some("pc.tail1234.ts.net"));
        assert_eq!(s.version.as_deref(), Some("1.104.6"));
        assert!(s.connected() && s.problem().is_none());
        let s = Status::parse(&json!({ "BackendState": "NeedsLogin", "Self": null }));
        assert!(s.problem().unwrap().starts_with("Sign in to Tailscale"));
        assert!(Status::parse(&json!({ "BackendState": "Starting" })).starting());
        assert!(Status::parse(&json!({})).problem().is_some());
    }

    #[test]
    fn explains_failures() {
        // Printed by tailscale 1.104.6.
        let busy = "sending serve config: updating config: listener already exists for port 8443";
        assert!(explain(busy).starts_with("Something else just started using"));
        let no_daemon = "failed to connect to local tailscaled process; is the Tailscale service running?";
        assert_eq!(explain(no_daemon), NOT_RUNNING);
        let policy = r#"Funnel not available; "funnel" node attribute not set. See https://tailscale.com/s/no-funnel."#;
        assert!(explain(policy).contains("access policy"));
        assert_eq!(explain("first\nsomething odd\n\n"), "something odd");
        assert_eq!(explain(""), "Tailscale stopped without saying why.");
        // The normal output of a tunnel that was live isn't shown as its error.
        assert!(explain_drop("https://pc.tail1234.ts.net/\nPress Ctrl+C to exit.").starts_with("Tailscale stopped sharing"));
    }
}
