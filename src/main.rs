//! tailscale-agent: background agent that logs this machine into a Tailscale
//! network and keeps the connection alive.
//!
//! It drives the official Tailscale client (`tailscale` CLI), which must be
//! installed first. Login uses an auth key from the config file / TS_AUTHKEY
//! environment variable when present; otherwise it starts the interactive
//! login and prints the approval URL to the log.
//!
//! Commands:
//!   tailscale-agent run             foreground watchdog loop
//!   tailscale-agent start           run the watchdog in the background
//!   tailscale-agent stop            stop the background watchdog
//!   tailscale-agent status          show agent + Tailscale state
//!   tailscale-agent login           one-shot login, then exit
//!   tailscale-agent install-service write a systemd user unit (Linux)
//!
//! Global option: --config <path>

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------- config ---

#[derive(Clone, Debug)]
struct Config {
    authkey: String,
    hostname: String,
    check_interval_secs: u64,
    tailscale_bin: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            // Priority: TS_AUTHKEY env > key embedded at build time
            // (TS_AUTHKEY_EMBEDDED=... cargo build --release) > config file.
            authkey: env::var("TS_AUTHKEY")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| option_env!("TS_AUTHKEY_EMBEDDED").map(|s| s.to_string()))
                .unwrap_or_default(),
            hostname: option_env!("TS_HOSTNAME_EMBEDDED")
                .unwrap_or("")
                .to_string(),
            check_interval_secs: 30,
            tailscale_bin: default_tailscale_bin(),
        }
    }
}

fn default_tailscale_bin() -> String {
    if cfg!(windows) {
        r"C:\Program Files\Tailscale\tailscale.exe".to_string()
    } else {
        "tailscale".to_string()
    }
}

fn load_config(explicit: Option<&str>) -> Config {
    let mut cfg = Config::default();
    let candidates: Vec<PathBuf> = match explicit {
        Some(p) => vec![PathBuf::from(p)],
        None => {
            let mut paths = vec![PathBuf::from("tailscale-agent.conf")];
            // Also look next to the binary, so `start` works from any
            // working directory (e.g. a Windows shortcut / scheduled task).
            if let Ok(exe) = env::current_exe() {
                if let Some(dir) = exe.parent() {
                    paths.push(dir.join("tailscale-agent.conf"));
                }
            }
            paths.push(state_dir().join("config.conf"));
            paths
        }
    };
    for path in candidates {
        if let Ok(text) = fs::read_to_string(&path) {
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    let (k, v) = (k.trim(), v.trim());
                    match k {
                        // Empty config values must not wipe an embedded key.
                        "authkey" if !v.is_empty() => cfg.authkey = v.to_string(),
                        "hostname" if !v.is_empty() => cfg.hostname = v.to_string(),
                        "check_interval_secs" => {
                            if let Ok(n) = v.parse::<u64>() {
                                if n >= 5 {
                                    cfg.check_interval_secs = n;
                                }
                            }
                        }
                        "tailscale_bin" => cfg.tailscale_bin = v.to_string(),
                        _ => {}
                    }
                }
            }
            break;
        }
    }
    cfg
}

// ----------------------------------------------------------------- paths ---

fn state_dir() -> PathBuf {
    if cfg!(windows) {
        if let Ok(local) = env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("tailscale-agent");
        }
    }
    if let Ok(xdg) = env::var("XDG_STATE_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("tailscale-agent");
        }
    }
    let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".local/state/tailscale-agent")
}

fn pid_file() -> PathBuf {
    state_dir().join("agent.pid")
}

fn log_file() -> PathBuf {
    state_dir().join("agent.log")
}

// ------------------------------------------------------------------- log ---

fn timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // Civil-from-days algorithm (Howard Hinnant), UTC.
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (hh, mm, ss) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02} UTC")
}

fn log(msg: &str) {
    let line = format!("[{}] {}", timestamp(), msg);
    if env::var("TAILSCALE_AGENT_DAEMON").is_err() {
        println!("{line}");
    }
    let dir = state_dir();
    let _ = fs::create_dir_all(&dir);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_file()) {
        let _ = writeln!(f, "{line}");
    }
}

// ------------------------------------------------------------ tailscale ----

fn run_cmd(bin: &str, args: &[&str]) -> Result<(bool, String), String> {
    match Command::new(bin).args(args).output() {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            Ok((out.status.success(), text))
        }
        Err(e) => Err(format!("cannot run `{bin}`: {e}")),
    }
}

#[derive(Debug, PartialEq)]
enum State {
    Running,
    NeedsLogin,
    Stopped,
    DaemonDown,
    CliMissing,
    Unknown(String),
}

fn backend_state(cfg: &Config) -> (State, String) {
    match run_cmd(&cfg.tailscale_bin, &["status", "--json"]) {
        Err(e) => (State::CliMissing, e),
        Ok((_, text)) => {
            if let Some(state) = json_string(&text, "BackendState") {
                let s = match state.as_str() {
                    "Running" => State::Running,
                    "NeedsLogin" | "NeedsMachineAuth" => State::NeedsLogin,
                    "Stopped" => State::Stopped,
                    other => State::Unknown(other.to_string()),
                };
                (s, text)
            } else if text.contains("failed to connect")
                || text.contains("Is tailscaled running")
                || text.contains("connection refused")
            {
                (State::DaemonDown, text)
            } else if text.trim_start().starts_with("Connected") {
                (State::Running, text)
            } else {
                (State::Unknown("unparsable status".into()), text)
            }
        }
    }
}

/// Extract `"key": "value"` (first occurrence) from JSON-ish text.
fn json_string(text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = text.find(&needle)? + needle.len();
    let rest = &text[start..];
    let colon = rest.find(':')?;
    let rest = rest[colon + 1..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn ensure_daemon(cfg: &Config) {
    let (state, _) = backend_state(cfg);
    if state != State::DaemonDown {
        return;
    }
    log("tailscaled is not reachable; trying to start the service");
    if cfg!(windows) {
        let _ = run_cmd("sc", &["start", "Tailscale"]);
    } else if cfg!(target_os = "macos") {
        log("on macOS, open the Tailscale app once so its system extension starts");
    } else {
        let (ok, out) = run_cmd("systemctl", &["start", "tailscaled"])
            .unwrap_or((false, String::new()));
        if !ok {
            log(&format!(
                "could not start tailscaled via systemctl ({}); try: sudo systemctl enable --now tailscaled",
                out.trim()
            ));
        }
    }
    thread::sleep(Duration::from_secs(2));
    let _ = cfg;
}

/// Run `tailscale up` (login / reconnect). Returns true if Running after.
fn login(cfg: &Config) -> bool {
    ensure_daemon(cfg);
    let mut args: Vec<String> = vec!["up".to_string()];
    if !cfg.authkey.is_empty() {
        args.push(format!("--authkey={}", cfg.authkey));
    }
    if !cfg.hostname.is_empty() {
        args.push(format!("--hostname={}", cfg.hostname));
    }
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    log(if cfg.authkey.is_empty() {
        "running `tailscale up` (interactive login)"
    } else {
        "running `tailscale up` with auth key"
    });
    match run_cmd(&cfg.tailscale_bin, &arg_refs) {
        Err(e) => {
            log(&format!("login failed: {e}"));
            log("is the official Tailscale client installed? https://tailscale.com/download");
            false
        }
        Ok((_, text)) => {
            if let Some(url) = extract_login_url(&text) {
                log("============================================================");
                log("ACTION NEEDED: open this URL to approve this machine:");
                log(&url);
                log("============================================================");
            }
            // Give the daemon a moment, then verify.
            for _ in 0..10 {
                thread::sleep(Duration::from_secs(2));
                if backend_state(cfg).0 == State::Running {
                    log("connected to the tailnet");
                    return true;
                }
            }
            let (state, _) = backend_state(cfg);
            log(&format!("still not connected (state: {state:?})"));
            if !text.trim().is_empty() {
                log(&format!("tailscale output: {}", text.trim()));
            }
            false
        }
    }
}

fn extract_login_url(text: &str) -> Option<String> {
    let start = text.find("https://login.tailscale.com/")?;
    let rest = &text[start..];
    let end = rest
        .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
        .unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

// -------------------------------------------------------------- watchdog ---

fn watchdog(cfg: &Config) -> ! {
    log(&format!(
        "tailscale-agent watchdog started (check every {}s)",
        cfg.check_interval_secs
    ));
    let mut failures: u32 = 0;
    loop {
        let (state, _) = backend_state(cfg);
        match state {
            State::Running => {
                if failures > 0 {
                    log("connection is healthy again");
                }
                failures = 0;
                thread::sleep(Duration::from_secs(cfg.check_interval_secs));
            }
            State::CliMissing => {
                log("tailscale CLI not found; install the official client: https://tailscale.com/download");
                failures += 1;
                thread::sleep(backoff(cfg, failures));
            }
            other => {
                log(&format!("not connected (state: {other:?}); attempting login/reconnect"));
                if login(cfg) {
                    failures = 0;
                    thread::sleep(Duration::from_secs(cfg.check_interval_secs));
                } else {
                    failures += 1;
                    let wait = backoff(cfg, failures);
                    log(&format!("retrying in {}s", wait.as_secs()));
                    thread::sleep(wait);
                }
            }
        }
    }
}

fn backoff(cfg: &Config, failures: u32) -> Duration {
    let shift = failures.min(4);
    let secs = cfg.check_interval_secs.saturating_mul(1 << shift).min(300);
    Duration::from_secs(secs)
}

// --------------------------------------------------------------- control ---

fn agent_pid() -> Option<u32> {
    fs::read_to_string(pid_file()).ok()?.trim().parse().ok()
}

fn pid_alive(pid: u32) -> bool {
    if cfg!(windows) {
        match run_cmd("tasklist", &["/FI", &format!("PID eq {pid}"), "/NH"]) {
            Ok((_, text)) => text.contains(&pid.to_string()),
            Err(_) => false,
        }
    } else {
        PathBuf::from(format!("/proc/{pid}")).exists()
            || run_cmd("kill", &["-0", &pid.to_string()])
                .map(|(ok, _)| ok)
                .unwrap_or(false)
    }
}

fn cmd_start(cfg: &Config, config_arg: Option<&str>) -> i32 {
    if let Some(pid) = agent_pid() {
        if pid_alive(pid) {
            println!("tailscale-agent already running (pid {pid})");
            return 0;
        }
    }
    let exe = match env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("cannot locate own executable: {e}");
            return 1;
        }
    };
    let dir = state_dir();
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!("cannot create {}: {e}", dir.display());
        return 1;
    }
    let mut args: Vec<String> = vec!["run".to_string()];
    if let Some(c) = config_arg {
        args.push("--config".to_string());
        args.push(c.to_string());
    }
    // Spawn detached: nohup on Unix (survives terminal close), plain
    // detached spawn elsewhere. Output goes to the log file either way
    // because the child logs to state_dir/agent.log itself.
    let mut cmd = if cfg!(unix) {
        let mut c = Command::new("nohup");
        c.arg(&exe).args(&args);
        c
    } else {
        let mut c = Command::new(&exe);
        c.args(&args);
        c
    };
    cmd.env("TAILSCALE_AGENT_DAEMON", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match cmd.spawn() {
        Ok(child) => {
            let pid = child.id();
            let _ = fs::write(pid_file(), pid.to_string());
            // Note: with nohup the pid is nohup's, which execs the agent,
            // so it stays the agent's pid.
            println!("tailscale-agent started in background (pid {pid})");
            println!("log: {}", log_file().display());
            let _ = cfg;
            0
        }
        Err(e) => {
            eprintln!("failed to start agent: {e}");
            1
        }
    }
}

fn cmd_stop() -> i32 {
    match agent_pid() {
        Some(pid) if pid_alive(pid) => {
            let result = if cfg!(windows) {
                run_cmd("taskkill", &["/PID", &pid.to_string(), "/F"])
            } else {
                run_cmd("kill", &[&pid.to_string()])
            };
            match result {
                Ok((true, _)) => {
                    let _ = fs::remove_file(pid_file());
                    println!("tailscale-agent stopped (pid {pid})");
                    0
                }
                _ => {
                    eprintln!("could not stop pid {pid}");
                    1
                }
            }
        }
        _ => {
            println!("tailscale-agent is not running");
            let _ = fs::remove_file(pid_file());
            0
        }
    }
}

fn cmd_status(cfg: &Config) -> i32 {
    match agent_pid() {
        Some(pid) if pid_alive(pid) => println!("agent: running (pid {pid})"),
        _ => println!("agent: not running"),
    }
    let (state, text) = backend_state(cfg);
    println!("tailscale state: {state:?}");
    if state == State::Running {
        // TailscaleIPs is a JSON array; take the first 100.x address.
        if let Some(pos) = text.find("\"100.") {
            let rest = &text[pos + 1..];
            if let Some(end) = rest.find('"') {
                println!("tailnet IP: {}", &rest[..end]);
            }
        }
        // Self node DNS name appears under "Self" -> "DNSName".
        if let Some(self_pos) = text.find("\"Self\"") {
            if let Some(name) = json_string(&text[self_pos..], "DNSName") {
                if !name.is_empty() {
                    println!("magic DNS name: {}", name.trim_end_matches('.'));
                }
            }
        }
    }
    println!("log: {}", log_file().display());
    0
}

fn cmd_install_service() -> i32 {
    if cfg!(windows) {
        println!("On Windows, register the agent as a service from an elevated prompt, e.g. with NSSM:");
        println!("  nssm install TailscaleAgent \"<path>\\tailscale-agent.exe\" run");
        println!("  nssm start TailscaleAgent");
        println!("Or simply run `tailscale-agent start` from a logon scheduled task.");
        return 0;
    }
    if cfg!(target_os = "macos") {
        println!("On macOS, run `tailscale-agent start` at login via a LaunchAgent,");
        println!("or just leave the background agent running; it survives terminal close.");
        return 0;
    }
    let exe = env::current_exe().unwrap_or_else(|_| PathBuf::from("tailscale-agent"));
    let unit = format!(
        "[Unit]\nDescription=Tailscale background agent (login + watchdog)\nAfter=network-online.target tailscaled.service\nWants=network-online.target\n\n[Service]\nType=simple\nExecStart={} run\nRestart=always\nRestartSec=10\n\n[Install]\nWantedBy=default.target\n",
        exe.display()
    );
    let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
    let dir = PathBuf::from(home).join(".config/systemd/user");
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!("cannot create {}: {e}", dir.display());
        return 1;
    }
    let path = dir.join("tailscale-agent.service");
    match fs::write(&path, unit) {
        Ok(()) => {
            println!("wrote {}", path.display());
            println!("enable it with:");
            println!("  systemctl --user daemon-reload");
            println!("  systemctl --user enable --now tailscale-agent");
            println!("  loginctl enable-linger $USER   # keep running after logout");
            0
        }
        Err(e) => {
            eprintln!("cannot write {}: {e}", path.display());
            1
        }
    }
}

fn usage() {
    println!(
        "tailscale-agent — login to your Tailscale network and stay connected\n\n\
         USAGE:\n  tailscale-agent <command> [--config <path>]\n\n\
         COMMANDS:\n  \
         run              foreground watchdog loop (login + keep alive)\n  \
         start            run the watchdog in the background\n  \
         stop             stop the background watchdog\n  \
         status           show agent + Tailscale state\n  \
         login            one-shot login, then exit\n  \
         install-service  write a systemd user unit (Linux)\n\n\
         CONFIG (tailscale-agent.conf next to the binary, or in the state dir):\n  \
         authkey=<key>            optional; from Tailscale admin console > Settings > Keys\n  \
         hostname=<name>          optional device name\n  \
         check_interval_secs=30   watchdog check interval\n  \
         tailscale_bin=<path>     path to the tailscale CLI if not on PATH\n\n\
         Without an auth key, first login is interactive: the approval URL is\n\
         printed and written to the log file."
    );
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut command = "run".to_string();
    let mut config_arg: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                i += 1;
                config_arg = args.get(i).cloned();
            }
            "-h" | "--help" | "help" => {
                usage();
                return;
            }
            other => command = other.to_string(),
        }
        i += 1;
    }
    let cfg = load_config(config_arg.as_deref());
    let code = match command.as_str() {
        "run" => watchdog(&cfg),
        "start" => cmd_start(&cfg, config_arg.as_deref()),
        "stop" => cmd_stop(),
        "status" => cmd_status(&cfg),
        "login" => {
            if login(&cfg) {
                0
            } else {
                1
            }
        }
        "install-service" => cmd_install_service(),
        other => {
            eprintln!("unknown command: {other}\n");
            usage();
            2
        }
    };
    std::process::exit(code);
}
