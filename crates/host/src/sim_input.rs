//! Touches, keys and text for the iOS Simulator, through the app's native input helper
//! (`sim-input`, which talks to the Simulator over Xcode's private frameworks). macOS only:
//! elsewhere `SimInputs` takes input and does nothing with it.
//!
//! The helper reads one command a line: `d|m|u x y edge` for a touch, `k usage down` for a
//! key, `b name down` for a hardware button, `w` to keep it warm. It prints `ready` once it
//! holds the device.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::sync::mpsc;

use crate::Push;

/// One input for a device (`sim.input`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SimInput {
    Touch { phase: TouchPhase, x: f64, y: f64, edge: Option<Edge> },
    Key { usage: u32, mods: Option<u32> },
    Text { text: String },
    Paste { text: String },
    Button { name: String },
    Warm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TouchPhase {
    Down,
    Move,
    Up,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edge {
    Top,
    Left,
    Bottom,
    Right,
}

const RETRY: Duration = Duration::from_millis(4000);
const PRESS: Duration = Duration::from_millis(70);
/// Inputs waiting for one device at most.
const QUEUE: usize = 1024;

const KEY_ENTER: u32 = 0x28;
const KEY_TAB: u32 = 0x2b;
const KEY_SPACE: u32 = 0x2c;
const KEY_V: u32 = 0x19;
const SHIFT: u32 = 1;
const OPTION: u32 = 4;
const COMMAND: u32 = 8;
const MODIFIERS: [(u32, u32); 4] = [(2, 0xe0), (SHIFT, 0xe1), (OPTION, 0xe2), (COMMAND, 0xe3)];

/// A key and the modifiers held for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stroke {
    pub usage: u32,
    pub mods: u32,
}

fn us_keys() -> &'static HashMap<char, Stroke> {
    static US: OnceLock<HashMap<char, Stroke>> = OnceLock::new();
    US.get_or_init(|| {
        let mut us = HashMap::new();
        let mut pairs = |plain: &str, shifted: &str, first: u32| {
            for (i, (p, s)) in plain.chars().zip(shifted.chars()).enumerate() {
                us.insert(p, Stroke { usage: first + i as u32, mods: 0 });
                us.insert(s, Stroke { usage: first + i as u32, mods: SHIFT });
            }
        };
        pairs("abcdefghijklmnopqrstuvwxyz", "ABCDEFGHIJKLMNOPQRSTUVWXYZ", 0x04);
        pairs("1234567890", "!@#$%^&*()", 0x1e);
        pairs("-=[]\\", "_+{}|", 0x2d);
        pairs(";'`,./", ":\"~<>?", 0x33);
        us.insert(' ', Stroke { usage: KEY_SPACE, mods: 0 });
        us.insert('\n', Stroke { usage: KEY_ENTER, mods: 0 });
        us.insert('\t', Stroke { usage: KEY_TAB, mods: 0 });
        us
    })
}

fn option_keys() -> &'static HashMap<char, Stroke> {
    static WITH_OPTION: OnceLock<HashMap<char, Stroke>> = OnceLock::new();
    WITH_OPTION.get_or_init(|| {
        let table = [
            ('ß', 's'), ('ç', 'c'), ('Ç', 'C'), ('å', 'a'), ('Å', 'A'), ('ø', 'o'), ('Ø', 'O'),
            ('æ', '\''), ('Æ', '"'), ('œ', 'q'), ('Œ', 'Q'), ('€', '@'), ('£', '3'), ('¥', 'y'),
            ('§', '6'), ('°', '*'), ('…', ';'), ('–', '-'), ('—', '_'), ('“', '['), ('”', '{'),
            ('‘', ']'), ('’', '}'), ('«', '\\'), ('»', '|'), ('¿', '?'), ('¡', '1'), ('•', '8'),
            ('©', 'g'), ('®', 'r'), ('™', '2'),
        ];
        table
            .iter()
            .map(|(c, on)| {
                let key = us_keys()[on];
                (*c, Stroke { usage: key.usage, mods: key.mods | OPTION })
            })
            .collect()
    })
}

/// The keys that type `c` on a US layout: one stroke, an Option dead key and a letter for an
/// accented one, or None (it's pasted instead).
pub fn strokes_for(c: char) -> Option<Vec<Stroke>> {
    if let Some(stroke) = us_keys().get(&c).or_else(|| option_keys().get(&c)) {
        return Some(vec![*stroke]);
    }
    use unicode_normalization::UnicodeNormalization;
    let parts: Vec<char> = std::iter::once(c).nfd().collect();
    let [letter, mark] = parts[..] else { return None };
    let base = us_keys().get(&letter)?;
    let accent = match mark {
        '\u{0300}' => '`',
        '\u{0301}' => 'e',
        '\u{0302}' => 'i',
        '\u{0303}' => 'n',
        '\u{0308}' => 'u',
        _ => return None,
    };
    Some(vec![Stroke { usage: us_keys()[&accent].usage, mods: OPTION }, *base])
}

/// The helper lines for one chord: modifiers down, the key, modifiers up in reverse.
pub fn chord_lines(Stroke { usage, mods }: Stroke) -> Vec<String> {
    let held: Vec<u32> = MODIFIERS.iter().filter(|(bit, _)| mods & bit != 0).map(|(_, m)| *m).collect();
    let mut lines: Vec<String> = held.iter().map(|m| format!("k {m} 1")).collect();
    lines.push(format!("k {usage} 1"));
    lines.push(format!("k {usage} 0"));
    lines.extend(held.iter().rev().map(|m| format!("k {m} 0")));
    lines
}

/// Each device's input link, one queue per device.
pub struct SimInputs {
    helper: Option<PathBuf>,
    push: Push,
    links: StdMutex<HashMap<String, mpsc::Sender<(SimInput, Instant)>>>,
}

impl SimInputs {
    /// `helper`: the input helper's path (None: input isn't possible).
    pub fn new(helper: Option<PathBuf>, push: Push) -> Arc<Self> {
        Arc::new(SimInputs { helper, push, links: StdMutex::new(HashMap::new()) })
    }

    /// Queues an input for a device; inputs for one device run in order, at the pace they came.
    pub fn send(&self, udid: &str, input: SimInput) {
        if !cfg!(target_os = "macos") {
            return;
        }
        let came = Instant::now();
        let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
        let link = links.entry(udid.to_owned()).or_insert_with(|| {
            let (tx, rx) = mpsc::channel(QUEUE);
            let link = Link::new(udid.to_owned(), self.helper.clone(), self.push.clone());
            tokio::spawn(link.run(rx));
            tx
        });
        // A device that stopped taking input doesn't hold up the window: past the queue's
        // bound, input is dropped.
        let _ = link.try_send((input, came));
    }

    /// Every link ends: its helper's input closes and it exits.
    pub fn close(&self) {
        self.links.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

struct Link {
    udid: String,
    helper: Option<PathBuf>,
    push: Push,
    child: Option<crate::spawn::Started>,
    failed: Option<Instant>,
    came: Option<Instant>,
    passed: Option<Instant>,
}

async fn developer_dir() -> Option<String> {
    static DIR: tokio::sync::OnceCell<Option<String>> = tokio::sync::OnceCell::const_new();
    DIR.get_or_init(|| async {
        let cmd = crate::spawn::Cmd::new("xcode-select").args(["-p"]);
        let ran = crate::spawn::run(&cmd, crate::spawn::Limits::new(Duration::from_secs(10), 1 << 16), None).await.ok()?;
        let dir = ran.stdout().trim().to_owned();
        (ran.ok() && !dir.is_empty()).then_some(dir)
    })
    .await
    .clone()
}

impl Link {
    fn new(udid: String, helper: Option<PathBuf>, push: Push) -> Self {
        Link { udid, helper, push, child: None, failed: None, came: None, passed: None }
    }

    async fn run(mut self, mut inputs: mpsc::Receiver<(SimInput, Instant)>) {
        while let Some((input, came)) = inputs.recv().await {
            self.perform(input, came).await;
        }
        // The window went: closing its input lets the helper go.
        if let Some(mut child) = self.child.take() {
            child.stdin.take();
        }
    }

    async fn tell(&self, ok: bool, error: Option<String>) {
        let mut message = serde_json::json!({ "type": "sim.inputs", "udid": self.udid, "ok": ok });
        if let Some(error) = error {
            message["error"] = error.into();
        }
        self.push.send(message).await;
    }

    async fn fail(&mut self, error: String) -> bool {
        self.failed = Some(Instant::now());
        self.tell(false, Some(error)).await;
        false
    }

    async fn connect(&mut self) -> bool {
        if let Some(child) = &self.child {
            if !child.exited() {
                return true;
            }
            self.child = None;
        }
        if self.failed.is_some_and(|at| at.elapsed() < RETRY) {
            return false;
        }
        let dir = developer_dir().await;
        let helper = self.helper.clone().filter(|h| h.exists());
        let (Some(dir), Some(helper)) = (dir, helper) else {
            return self.fail(format!("Input needs Xcode and {}’s input helper.", crate::PRODUCT_NAME)).await;
        };
        let cmd = crate::spawn::Cmd::new(helper).args([dir.as_str(), self.udid.as_str()]);
        let mut child = match crate::spawn::start(&cmd) {
            Ok(child) => child,
            Err(_) => return self.fail("The simulator took no input.".to_owned()).await,
        };
        let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
            return self.fail("The simulator took no input.".to_owned()).await;
        };
        use tokio::io::AsyncReadExt;
        let said = Arc::new(StdMutex::new(String::new()));
        let heard = said.clone();
        tokio::spawn(async move {
            let mut chunk = [0u8; 1024];
            while let Ok(n) = stderr.read(&mut chunk).await {
                if n == 0 {
                    return;
                }
                let text = String::from_utf8_lossy(&chunk[..n]);
                if let Some(line) = text.trim().split('\n').next_back() {
                    *heard.lock().unwrap_or_else(|e| e.into_inner()) = line.to_owned();
                }
            }
        });
        let mut exit = child.exit.clone();
        let ready = tokio::time::timeout(Duration::from_secs(8), async {
            let mut chunk = [0u8; 256];
            loop {
                tokio::select! {
                    read = stdout.read(&mut chunk) => match read {
                        Ok(0) | Err(_) => return false,
                        Ok(n) => if String::from_utf8_lossy(&chunk[..n]).contains("ready") { return true },
                    },
                    _ = async { let _ = exit.wait_for(Option::is_some).await; } => return false,
                }
            }
        })
        .await
        .unwrap_or(false);
        if !ready {
            child.stop().await;
            let said = said.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let said = said.strip_prefix("error").unwrap_or(&said).trim().to_owned();
            return self.fail(if said.is_empty() { "The simulator took no input.".to_owned() } else { said }).await;
        }
        tokio::spawn(async move {
            let mut sink = [0u8; 256];
            while matches!(stdout.read(&mut sink).await, Ok(n) if n > 0) {}
        });
        self.child = Some(child);
        self.tell(true, None).await;
        true
    }

    async fn write(&mut self, line: &str) {
        use tokio::io::AsyncWriteExt;
        if let Some(stdin) = self.child.as_mut().and_then(|c| c.stdin.as_mut()) {
            let _ = stdin.write_all(format!("{line}\n").as_bytes()).await;
        }
    }

    async fn chord(&mut self, stroke: Stroke) {
        for line in chord_lines(stroke) {
            self.write(&line).await;
        }
    }

    async fn paste(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let cmd = crate::spawn::Cmd::new("xcrun").args(["simctl", "pbcopy", self.udid.as_str()]);
        let _ = crate::spawn::run(&cmd, crate::spawn::Limits::new(Duration::from_secs(10), 1 << 16), Some(text.as_bytes())).await;
        self.chord(Stroke { usage: KEY_V, mods: COMMAND }).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    async fn perform(&mut self, input: SimInput, came: Instant) {
        if input == SimInput::Warm {
            if self.child.is_some() {
                self.write("w").await;
            } else if self.failed.is_none() {
                self.connect().await;
            }
            return;
        }
        if !self.connect().await {
            return;
        }
        // Keep the gaps between inputs as they came, up to a second.
        if let (Some(last), Some(passed)) = (self.came, self.passed) {
            let gap = came.saturating_duration_since(last);
            let since = passed.elapsed();
            if let Some(behind) = gap.checked_sub(since)
                && !behind.is_zero() {
                    tokio::time::sleep(behind.min(Duration::from_secs(1))).await;
                }
        }
        self.came = Some(came);
        self.passed = Some(Instant::now());
        match input {
            SimInput::Touch { phase, x, y, edge } => {
                let phase = match phase {
                    TouchPhase::Down => 'd',
                    TouchPhase::Move => 'm',
                    TouchPhase::Up => 'u',
                };
                let edge = match edge {
                    None => 0,
                    Some(Edge::Top) => 1,
                    Some(Edge::Left) => 2,
                    Some(Edge::Bottom) => 3,
                    Some(Edge::Right) => 4,
                };
                self.write(&format!("{phase} {x:.5} {y:.5} {edge}")).await;
            }
            SimInput::Key { usage, mods } => self.chord(Stroke { usage, mods: mods.unwrap_or(0) }).await,
            SimInput::Text { text } => {
                let mut pending = String::new();
                for c in text.chars() {
                    let Some(strokes) = strokes_for(c) else {
                        pending.push(c);
                        continue;
                    };
                    if !pending.is_empty() {
                        let text = std::mem::take(&mut pending);
                        self.paste(&text).await;
                    }
                    for stroke in strokes {
                        self.chord(stroke).await;
                    }
                }
                if !pending.is_empty() {
                    self.paste(&pending).await;
                }
            }
            SimInput::Paste { text } => self.paste(&text).await,
            SimInput::Button { name } => {
                self.write(&format!("b {name} 1")).await;
                tokio::time::sleep(PRESS).await;
                self.write(&format!("b {name} 0")).await;
            }
            SimInput::Warm => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_plain_shifted_option_and_accented_characters() {
        assert_eq!(strokes_for('a'), Some(vec![Stroke { usage: 0x04, mods: 0 }]));
        assert_eq!(strokes_for('A'), Some(vec![Stroke { usage: 0x04, mods: SHIFT }]));
        assert_eq!(strokes_for('?'), Some(vec![Stroke { usage: 0x38, mods: SHIFT }]));
        assert_eq!(strokes_for('ß'), Some(vec![Stroke { usage: 0x16, mods: OPTION }]));
        assert_eq!(strokes_for('é'), Some(vec![Stroke { usage: 0x08, mods: OPTION }, Stroke { usage: 0x08, mods: 0 }]));
        assert_eq!(strokes_for('漢'), None);
    }

    #[test]
    fn holds_modifiers_around_the_key() {
        assert_eq!(
            chord_lines(Stroke { usage: KEY_V, mods: COMMAND | SHIFT }),
            vec!["k 225 1", "k 227 1", "k 25 1", "k 25 0", "k 227 0", "k 225 0"]
        );
    }

    #[test]
    fn reads_inputs_as_the_window_sends_them() {
        let input: SimInput =
            serde_json::from_value(serde_json::json!({ "kind": "touch", "phase": "down", "x": 0.5, "y": 1, "edge": "left" })).unwrap();
        assert_eq!(input, SimInput::Touch { phase: TouchPhase::Down, x: 0.5, y: 1.0, edge: Some(Edge::Left) });
        let warm: SimInput = serde_json::from_value(serde_json::json!({ "kind": "warm" })).unwrap();
        assert_eq!(warm, SimInput::Warm);
    }
}
