//! The iOS Simulator through `xcrun simctl` (macOS; elsewhere it reports itself unavailable):
//! devices, power, settings, screenshots, recordings and the live picture.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex, oneshot};

use crate::collate;
use crate::spawn::{self, Cmd, Limits, Ran, Stopper};

/// A simulated device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimDevice {
    pub udid: String,
    pub name: String,
    pub runtime: String,
    pub state: String,
}

/// A device type that can be added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Addable {
    pub id: String,
    pub name: String,
}

/// The devices (`sim.devices`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SimList {
    pub available: bool,
    pub devices: Vec<SimDevice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub addable: Option<Vec<Addable>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xcode: Option<String>,
}

/// What a simulator action came to (`sim.done`).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SimDone {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub udid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "maybe_bytes")]
    pub data: Option<Vec<u8>>,
}

fn maybe_bytes<S: serde::Serializer>(bytes: &Option<Vec<u8>>, serializer: S) -> Result<S::Ok, S::Error> {
    match bytes {
        Some(bytes) => crate::panel::as_bytes(bytes, serializer),
        None => serializer.serialize_none(),
    }
}

impl SimDone {
    fn ok() -> Self {
        SimDone { ok: true, ..SimDone::default() }
    }
    fn error(error: impl Into<String>) -> Self {
        SimDone { ok: false, error: Some(error.into()), ..SimDone::default() }
    }
}

/// A device's settings (`sim.state`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SimSettings {
    pub appearance: Option<String>,
    pub contrast: Option<bool>,
    pub text_size: Option<String>,
    pub clean_status_bar: bool,
    pub recording: bool,
}

/// Something to do to a device (`sim.do`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SimAction {
    Screenshot,
    Record { on: bool },
    Appearance { value: String },
    Contrast { on: bool },
    TextSize { value: String },
    StatusBar { clean: bool },
    Location { at: Option<LatLon> },
    OpenUrl { url: String },
    AddMedia { paths: Vec<String> },
    Erase,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct LatLon {
    pub lat: f64,
    pub lon: f64,
}

async fn xcrun(args: &[&str], timeout: Duration) -> std::io::Result<Ran> {
    spawn::run(&Cmd::new("xcrun").args(args), Limits::new(timeout, 16 << 20), None).await
}

async fn simctl(args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut all = vec!["simctl"];
    all.extend_from_slice(args);
    match xcrun(&all, timeout).await {
        Ok(ran) if ran.ok() => Ok(ran.stdout()),
        Ok(ran) => Err(failure(&ran.stderr())),
        Err(error) => Err(failure(&error.to_string())),
    }
}

fn last_line(text: &str) -> Option<String> {
    text.trim().split('\n').next_back().map(str::to_owned).filter(|l| !l.is_empty())
}

fn failure(said: &str) -> String {
    last_line(said).unwrap_or_else(|| "It didn’t respond.".to_owned())
}

fn runtime_name(key: &str) -> String {
    let key = key.rsplit_once("SimRuntime.").map_or(key, |(_, rest)| rest);
    let version = regex::Regex::new(r"-(\d+)-(\d+)$").expect("pattern");
    version.replace(key, " $1.$2").replace('-', " ")
}

/// Host-wide simulator state: recordings under way, and which devices were just touched (their
/// picture comes faster).
#[derive(Default)]
pub struct Simulators {
    xcode: Mutex<Option<String>>,
    recordings: Mutex<HashMap<String, Recording>>,
    touched: StdMutex<HashMap<String, Instant>>,
}

struct Recording {
    stopper: Stopper,
    path: PathBuf,
    ended: tokio::sync::watch::Receiver<Option<spawn::Exit>>,
}

const FRAME: Duration = Duration::from_millis(200);
const TOUCHED_FRAME: Duration = Duration::from_millis(40);
const TOUCHED_FOR: Duration = Duration::from_millis(1500);
const STATUS_BAR: [&str; 18] = [
    "--time", "9:41", "--dataNetwork", "wifi", "--wifiMode", "active", "--wifiBars", "3",
    "--cellularMode", "active", "--cellularBars", "4", "--operatorName", "", "--batteryState",
    "charged", "--batteryLevel", "100",
];

impl Simulators {
    pub fn new() -> Arc<Self> {
        Arc::new(Simulators::default())
    }

    pub async fn list(&self) -> SimList {
        if !cfg!(target_os = "macos") {
            return SimList::default();
        }
        let listed = match xcrun(&["simctl", "list", "devices", "available", "--json"], Duration::from_secs(10)).await {
            Ok(ran) if ran.ok() => ran.stdout(),
            _ => return SimList::default(),
        };
        let Ok(listed) = serde_json::from_str::<Value>(&listed) else { return SimList::default() };
        let Some(by_runtime) = listed.get("devices").and_then(Value::as_object) else {
            return SimList::default();
        };
        let mut runtimes: Vec<(&String, &Value)> =
            by_runtime.iter().filter(|(runtime, _)| runtime.contains(".iOS-")).collect();
        runtimes.sort_by(|(a, _), (b, _)| collate::natural(b, a));
        let mut devices = Vec::new();
        for (runtime, list) in runtimes {
            for one in list.as_array().into_iter().flatten() {
                let field = |key: &str| one.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
                devices.push(SimDevice {
                    udid: field("udid"),
                    name: field("name"),
                    state: field("state"),
                    runtime: runtime_name(runtime),
                });
            }
        }
        let types: Vec<(String, String)> = match xcrun(&["simctl", "list", "devicetypes", "--json"], Duration::from_secs(10)).await {
            Ok(ran) if ran.ok() => serde_json::from_str::<Value>(&ran.stdout())
                .ok()
                .and_then(|v| v.get("devicetypes").and_then(Value::as_array).cloned())
                .unwrap_or_default()
                .iter()
                .map(|t| {
                    let field = |key: &str| t.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
                    (field("identifier"), field("name"))
                })
                .collect(),
            _ => Vec::new(),
        };
        let offered = regex::Regex::new(r"(?i)\bDuo\b|\bFold\b").expect("pattern");
        let made: std::collections::HashSet<&str> = devices.iter().map(|d| d.name.as_str()).collect();
        let addable: Vec<Addable> = types
            .into_iter()
            .filter(|(_, name)| offered.is_match(name) && !made.contains(name.as_str()))
            .map(|(id, name)| Addable { id, name })
            .collect();
        let mut xcode = self.xcode.lock().await;
        if xcode.is_none()
            && let Ok(ran) = spawn::run(&Cmd::new("xcodebuild").args(["-version"]), Limits::new(Duration::from_secs(10), 1 << 20), None).await
                && ran.ok() {
                    *xcode = ran.stdout().split('\n').next().map(|l| l.trim().to_owned()).filter(|l| !l.is_empty());
                }
        SimList {
            available: true,
            devices,
            addable: (!addable.is_empty()).then_some(addable),
            xcode: xcode.clone(),
        }
    }

    pub async fn create(&self, device_type: &str, name: &str) -> SimDone {
        let runtimes = match simctl(&["list", "runtimes", "--json"], Duration::from_secs(10)).await {
            Ok(out) => out,
            Err(error) => return SimDone::error(error),
        };
        let parsed: Value = serde_json::from_str(&runtimes).unwrap_or(Value::Null);
        let mut fitting: Vec<(String, String)> = parsed
            .get("runtimes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|one| {
                let identifier = one.get("identifier").and_then(Value::as_str).unwrap_or_default();
                let available = one.get("isAvailable").and_then(Value::as_bool).unwrap_or(false);
                let supports = match one.get("supportedDeviceTypes").and_then(Value::as_array) {
                    Some(types) => types.iter().any(|t| t.get("identifier").and_then(Value::as_str) == Some(device_type)),
                    None => true,
                };
                available && identifier.contains(".iOS-") && supports
            })
            .map(|one| {
                let field = |key: &str| one.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
                (field("identifier"), field("version"))
            })
            .collect();
        fitting.sort_by(|(_, a), (_, b)| collate::natural(b, a));
        let Some((runtime, _)) = fitting.first() else {
            return SimDone::error("No iOS runtime in Xcode runs it.");
        };
        match simctl(&["create", name, device_type, runtime], Duration::from_secs(60)).await {
            Ok(udid) => SimDone { udid: Some(udid.trim().to_owned()), ..SimDone::ok() },
            Err(error) => SimDone::error(error),
        }
    }

    pub async fn power(&self, udid: &str, on: bool) -> SimDone {
        match simctl(&[if on { "boot" } else { "shutdown" }, udid], Duration::from_secs(120)).await {
            Ok(_) => SimDone::ok(),
            Err(error) => {
                let already = regex::Regex::new(r"(?i)current state: (Booted|Shutdown)").expect("pattern");
                if already.is_match(&error) { SimDone::ok() } else { SimDone::error(error) }
            }
        }
    }

    /// Brings the Simulator app forward on a device (macOS).
    pub fn open(&self, udid: &str) {
        crate::tools::detach(Cmd::new("open").args(["-a", "Simulator", "--args", "-CurrentDeviceUDID", udid]));
    }

    /// A device was just touched: its picture comes faster for a while.
    pub fn touched(&self, udid: &str) {
        self.touched.lock().unwrap_or_else(|e| e.into_inner()).insert(udid.to_owned(), Instant::now());
    }

    fn busy(&self, udid: &str) -> bool {
        self.touched
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(udid)
            .is_some_and(|at| at.elapsed() < TOUCHED_FOR)
    }

    /// Sends a device's picture (`sim.frame`, JPEG) every 200 ms, every 40 ms just after a touch,
    /// until the returned stopper is dropped or fired.
    pub fn watch(
        self: &Arc<Self>,
        udid: &str,
        push: crate::Push,
    ) -> oneshot::Sender<()> {
        let (stop, mut stopped) = oneshot::channel::<()>();
        let me = self.clone();
        let udid = udid.to_owned();
        let file = std::env::temp_dir().join(format!("yolren-sim-{udid}-{}.jpg", std::process::id()));
        tokio::spawn(async move {
            let shot = file.to_string_lossy().into_owned();
            loop {
                let started = Instant::now();
                let args = ["io", udid.as_str(), "screenshot", "--type=jpeg", shot.as_str()];
                let taken = tokio::select! {
                    _ = &mut stopped => break,
                    taken = simctl(&args, Duration::from_secs(10)) => taken,
                };
                match taken {
                    Ok(_) => {
                        if let Ok(data) = tokio::fs::read(&file).await
                            && !data.is_empty() {
                                push.send(serde_json::json!({
                                    "type": "sim.frame",
                                    "udid": udid,
                                    "data": crate::bytes_value(&data),
                                    "mime": "image/jpeg",
                                }))
                                .await;
                            }
                    }
                    Err(_) => {
                        tokio::select! {
                            _ = &mut stopped => break,
                            _ = tokio::time::sleep(Duration::from_millis(800)) => {}
                        }
                    }
                }
                loop {
                    let every = if me.busy(&udid) { TOUCHED_FRAME } else { FRAME };
                    let Some(left) = every.checked_sub(started.elapsed()) else { break };
                    if left.is_zero() {
                        break;
                    }
                    tokio::select! {
                        _ = &mut stopped => {
                            me.touched.lock().unwrap_or_else(|e| e.into_inner()).remove(&udid);
                            let _ = tokio::fs::remove_file(&file).await;
                            return;
                        }
                        _ = tokio::time::sleep(left.min(Duration::from_millis(30))) => {}
                    }
                }
            }
            me.touched.lock().unwrap_or_else(|e| e.into_inner()).remove(&udid);
            let _ = tokio::fs::remove_file(&file).await;
        });
        stop
    }

    pub async fn recording(&self, udid: &str) -> bool {
        self.recordings.lock().await.contains_key(udid)
    }

    async fn record(&self, udid: &str, name: &str, on: bool) -> SimDone {
        if on {
            if self.recordings.lock().await.contains_key(udid) {
                return SimDone::ok();
            }
            let path = match free_path(&format!("Simulator Screen Recording - {name} - {}", stamp()), "mov").await {
                Ok(path) => path,
                Err(error) => return SimDone::error(error.to_string()),
            };
            let cmd = Cmd::new("xcrun").args(["simctl", "io", udid, "recordVideo", "--codec=h264"]).args([&path]);
            let mut started = match spawn::start(&cmd) {
                Ok(started) => started,
                Err(error) => return SimDone::error(failure(&error.to_string())),
            };
            let mut said = String::new();
            let mut stderr = started.stderr.take();
            let mut exit = started.exit.clone();
            let deadline = tokio::time::sleep(Duration::from_secs(15));
            tokio::pin!(deadline);
            let problem = loop {
                let mut chunk = [0u8; 2048];
                tokio::select! {
                    _ = &mut deadline => break Some("It didn’t start recording.".to_owned()),
                    _ = async { let _ = exit.wait_for(Option::is_some).await; } => {
                        break Some(last_line(&said).unwrap_or_else(|| "It didn’t start recording.".to_owned()));
                    }
                    read = async { stderr.as_mut().unwrap().read(&mut chunk).await }, if stderr.is_some() => {
                        match read {
                            Ok(0) | Err(_) => stderr = None,
                            Ok(n) => {
                                said.push_str(&String::from_utf8_lossy(&chunk[..n]));
                                if said.to_lowercase().contains("recording started") {
                                    break None;
                                }
                            }
                        }
                    }
                }
            };
            #[cfg(unix)]
            let interrupt = libc::SIGINT;
            #[cfg(not(unix))]
            let interrupt = 2;
            if let Some(problem) = problem {
                started.stopper().signal(interrupt);
                return SimDone::error(problem);
            }
            // Keep draining what it says, so it never blocks on a full pipe.
            if let Some(mut stderr) = stderr {
                tokio::spawn(async move {
                    let mut sink = [0u8; 2048];
                    while matches!(stderr.read(&mut sink).await, Ok(n) if n > 0) {}
                });
            }
            let recording = Recording { stopper: started.stopper(), path, ended: started.exit.clone() };
            self.recordings.lock().await.insert(udid.to_owned(), recording);
            return SimDone::ok();
        }
        let Some(mut going) = self.recordings.lock().await.remove(udid) else { return SimDone::ok() };
        #[cfg(unix)]
        going.stopper.signal(libc::SIGINT);
        #[cfg(not(unix))]
        going.stopper.stop().await;
        let _ = tokio::time::timeout(Duration::from_secs(20), going.ended.wait_for(Option::is_some)).await;
        SimDone { path: Some(going.path.to_string_lossy().into_owned()), ..SimDone::ok() }
    }

    /// Stops a device's recording (the window that started it went).
    pub async fn stop_recording(&self, udid: &str) {
        self.record(udid, "", false).await;
    }

    pub async fn act(&self, udid: &str, name: &str, action: &SimAction) -> SimDone {
        let ran = match action {
            SimAction::Screenshot => {
                let path = match free_path(&format!("Simulator Screenshot - {name} - {}", stamp()), "png").await {
                    Ok(path) => path,
                    Err(error) => return SimDone::error(error.to_string()),
                };
                let shot = path.to_string_lossy().into_owned();
                if let Err(error) = simctl(&["io", udid, "screenshot", "--type=png", &shot], Duration::from_secs(20)).await {
                    return SimDone::error(error);
                }
                return match tokio::fs::read(&path).await {
                    Ok(data) => SimDone { path: Some(shot), data: Some(data), ..SimDone::ok() },
                    Err(error) => SimDone::error(error.to_string()),
                };
            }
            SimAction::Record { on } => return self.record(udid, name, *on).await,
            SimAction::Appearance { value } => simctl(&["ui", udid, "appearance", value], Duration::from_secs(20)).await,
            SimAction::Contrast { on } => {
                simctl(&["ui", udid, "increase_contrast", if *on { "enabled" } else { "disabled" }], Duration::from_secs(20)).await
            }
            SimAction::TextSize { value } => simctl(&["ui", udid, "content_size", value], Duration::from_secs(20)).await,
            SimAction::StatusBar { clean } => {
                if *clean {
                    let mut args = vec!["status_bar", udid, "override"];
                    args.extend_from_slice(&STATUS_BAR);
                    simctl(&args, Duration::from_secs(20)).await
                } else {
                    simctl(&["status_bar", udid, "clear"], Duration::from_secs(20)).await
                }
            }
            SimAction::Location { at } => match at {
                Some(at) => {
                    let place = format!("{},{}", js_number(at.lat), js_number(at.lon));
                    simctl(&["location", udid, "set", &place], Duration::from_secs(20)).await
                }
                None => simctl(&["location", udid, "clear"], Duration::from_secs(20)).await,
            },
            SimAction::OpenUrl { url } => simctl(&["openurl", udid, url], Duration::from_secs(20)).await,
            SimAction::AddMedia { paths } => {
                let mut args = vec!["addmedia", udid];
                args.extend(paths.iter().map(String::as_str));
                simctl(&args, Duration::from_secs(120)).await
            }
            SimAction::Erase => {
                let listed = self.list().await;
                let was = listed.devices.iter().any(|d| d.udid == udid && d.state == "Booted");
                if was {
                    self.stop_recording(udid).await;
                    self.power(udid, false).await;
                }
                let erased = simctl(&["erase", udid], Duration::from_secs(120)).await;
                if erased.is_ok() && was {
                    self.power(udid, true).await;
                }
                erased
            }
        };
        match ran {
            Ok(_) => SimDone::ok(),
            Err(error) => SimDone::error(error),
        }
    }

    pub async fn settings(&self, udid: &str) -> SimSettings {
        async fn ask(args: &[&str]) -> String {
            simctl(args, Duration::from_secs(10)).await.map(|s| s.trim().to_owned()).unwrap_or_default()
        }
        let (a, b, c, d) = (
            ["ui", udid, "appearance"],
            ["ui", udid, "increase_contrast"],
            ["ui", udid, "content_size"],
            ["status_bar", udid, "list"],
        );
        let (appearance, contrast, text_size, overrides) = tokio::join!(ask(&a), ask(&b), ask(&c), ask(&d));
        let size_ok = regex::Regex::new(r"^[a-z-]+$").expect("pattern").is_match(&text_size)
            && !text_size.contains("unknown")
            && !text_size.contains("unsupported");
        SimSettings {
            appearance: matches!(appearance.as_str(), "light" | "dark").then_some(appearance),
            contrast: match contrast.as_str() {
                "enabled" => Some(true),
                "disabled" => Some(false),
                _ => None,
            },
            text_size: size_ok.then_some(text_size),
            clean_status_bar: overrides.to_lowercase().contains("time"),
            recording: self.recording(udid).await,
        }
    }
}

/// A number as JavaScript prints it (`1` not `1.0`).
fn js_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 { format!("{}", n as i64) } else { format!("{n}") }
}

fn capture_dir() -> PathBuf {
    std::env::var_os("YOLREN_CAPTURE_DIR").map(PathBuf::from).unwrap_or_else(|| crate::home_dir().join("Desktop"))
}

/// Now as `2026-12-19 at 09.41.00`, local time.
fn stamp() -> String {
    #[cfg(unix)]
    {
        // SAFETY: localtime_r fills the struct we own.
        unsafe {
            let now = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            if !libc::localtime_r(&now, &mut tm).is_null() {
                return format!(
                    "{}-{:02}-{:02} at {:02}.{:02}.{:02}",
                    tm.tm_year + 1900,
                    tm.tm_mon + 1,
                    tm.tm_mday,
                    tm.tm_hour,
                    tm.tm_min,
                    tm.tm_sec
                );
            }
        }
    }
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    format!("{secs}")
}

async fn free_path(base: &str, ext: &str) -> std::io::Result<PathBuf> {
    let dir = capture_dir();
    tokio::fs::create_dir_all(&dir).await?;
    let clean = base.replace(['/', ':'], "-");
    for n in 1.. {
        let suffix = if n > 1 { format!(" {n}") } else { String::new() };
        let path = dir.join(format!("{clean}{suffix}.{ext}"));
        if tokio::fs::symlink_metadata(&path).await.is_err() {
            return Ok(path);
        }
    }
    unreachable!("an endless range")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_runtimes_as_people_read_them() {
        assert_eq!(runtime_name("com.apple.CoreSimulator.SimRuntime.iOS-18-2"), "iOS 18.2");
        assert_eq!(runtime_name("com.apple.CoreSimulator.SimRuntime.iOS-17-0"), "iOS 17.0");
    }

    #[test]
    fn reads_actions_as_the_window_sends_them() {
        let action: SimAction = serde_json::from_value(serde_json::json!({ "kind": "location", "at": { "lat": 1.5, "lon": 2 } })).unwrap();
        assert_eq!(action, SimAction::Location { at: Some(LatLon { lat: 1.5, lon: 2.0 }) });
        let action: SimAction = serde_json::from_value(serde_json::json!({ "kind": "textSize", "value": "large" })).unwrap();
        assert_eq!(action, SimAction::TextSize { value: "large".into() });
        let action: SimAction = serde_json::from_value(serde_json::json!({ "kind": "openUrl", "url": "x" })).unwrap();
        assert_eq!(action, SimAction::OpenUrl { url: "x".into() });
        assert_eq!(js_number(2.0), "2");
        assert_eq!(js_number(1.5), "1.5");
    }

    #[test]
    fn settings_go_out_in_camel_case() {
        let settings = SimSettings {
            appearance: None,
            contrast: Some(true),
            text_size: None,
            clean_status_bar: false,
            recording: false,
        };
        assert_eq!(
            serde_json::to_value(settings).unwrap(),
            serde_json::json!({ "appearance": null, "contrast": true, "textSize": null, "cleanStatusBar": false, "recording": false })
        );
    }
}
