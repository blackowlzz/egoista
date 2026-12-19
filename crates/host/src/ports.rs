//! Local dev servers for the Browser's start page: listening TCP ports on this computer whose
//! process looks like a dev server.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::Serialize;
use tokio::sync::Mutex;

use crate::spawn::{self, Cmd, Limits};

/// A listening socket and its process's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listening {
    pub address: String,
    pub command: String,
}

/// One dev server for `ports.info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Port {
    pub port: u16,
    pub command: String,
}

fn dev_server() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"(?i)^(node|bun|deno|python[\d.]*|ruby|php|java|go|dotnet|rails|uvicorn|gunicorn|hugo|caddy|nginx|httpd|vite|next-server.*|com\.docker.*|docker.*|wslrelay)$")
            .expect("pattern")
    })
}

const LOCAL: [&str; 6] = ["*", "127.0.0.1", "localhost", "[::1]", "[::]", "0.0.0.0"];

/// What a command printed, even when it failed; empty when it couldn't run.
async fn output(file: &str, args: &[&str]) -> String {
    let cmd = Cmd::new(file).args(args);
    match spawn::run(&cmd, Limits::new(Duration::from_millis(6000), 32 << 20), None).await {
        Ok(ran) => ran.stdout(),
        Err(_) => String::new(),
    }
}

async fn listening_lsof() -> Vec<Listening> {
    let out = output("lsof", &["+c", "0", "-nP", "-iTCP", "-sTCP:LISTEN", "-Fcn"]).await;
    let mut found = Vec::new();
    let mut command = "";
    for line in out.split('\n') {
        if let Some(name) = line.strip_prefix('c') {
            command = name;
        } else if let Some(address) = line.strip_prefix('n') {
            found.push(Listening { address: address.to_owned(), command: command.to_owned() });
        }
    }
    found
}

/// How long process names from one tasklist are trusted for PIDs that still listen.
const PROCESS_NAMES_MAX_AGE: Duration = Duration::from_secs(60);

pub type Reader =
    Arc<dyn Fn(&'static str, Vec<&'static str>) -> Pin<Box<dyn Future<Output = String> + Send>> + Send + Sync>;
pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

#[derive(Default)]
struct Names {
    names: HashMap<String, String>,
    named_at: Option<Instant>,
    /// PIDs the last tasklist could not name (gone meanwhile): not a reason to run it again.
    unnamed: HashSet<String>,
}

/// Listening TCP sockets with their process names, from netstat (Windows). tasklist takes
/// seconds on a machine with many processes and the start page asks every few seconds, so its
/// names are kept and tasklist runs again only for a listening PID it has not named yet, or
/// once they are a minute old.
pub struct ListeningNetstat {
    read: Reader,
    now: Clock,
    names: Mutex<Names>,
}

impl ListeningNetstat {
    pub fn new(read: Reader, now: Clock) -> Self {
        ListeningNetstat { read, now, names: Mutex::new(Names::default()) }
    }

    pub fn system() -> Self {
        ListeningNetstat::new(
            Arc::new(|file, args| Box::pin(async move { output(file, &args).await })),
            Arc::new(Instant::now),
        )
    }

    pub async fn list(&self) -> Vec<Listening> {
        let (v4, v6) = tokio::join!(
            (self.read)("netstat", vec!["-a", "-n", "-o", "-p", "TCP"]),
            (self.read)("netstat", vec!["-a", "-n", "-o", "-p", "TCPv6"]),
        );
        let mut sockets = Vec::new();
        for line in v4.split('\n').chain(v6.split('\n')) {
            let cells: Vec<&str> = line.split_whitespace().collect();
            let (Some(proto), Some(address), Some(foreign), Some(pid)) =
                (cells.first(), cells.get(1), cells.get(2), cells.get(4))
            else {
                continue;
            };
            if !proto.starts_with("TCP") {
                continue;
            }
            if *foreign != "0.0.0.0:0" && *foreign != "[::]:0" {
                continue;
            }
            sockets.push(((*address).to_owned(), (*pid).to_owned()));
        }
        let mut names = self.names.lock().await;
        let now = (self.now)();
        let stale = names.named_at.is_none_or(|at| now.duration_since(at) > PROCESS_NAMES_MAX_AGE)
            || sockets.iter().any(|(_, pid)| !names.names.contains_key(pid) && !names.unnamed.contains(pid));
        if stale {
            let tasks = (self.read)("tasklist", vec!["/fo", "csv", "/nh"]).await;
            let mut next = HashMap::new();
            for line in tasks.split('\n') {
                let line = line.trim_end_matches('\r');
                let cells: Vec<String> = line.split("\",\"").map(|c| c.replace('"', "")).collect();
                if let (Some(image), Some(pid)) = (cells.first(), cells.get(1))
                    && !image.is_empty() && !pid.is_empty() {
                        let image = if image.to_ascii_lowercase().ends_with(".exe") {
                            &image[..image.len() - 4]
                        } else {
                            image
                        };
                        next.insert(pid.clone(), image.to_owned());
                    }
            }
            names.names = next;
            names.named_at = Some((self.now)());
            names.unnamed = sockets.iter().map(|(_, p)| p.clone()).filter(|p| !names.names.contains_key(p)).collect();
        }
        sockets
            .into_iter()
            .map(|(address, pid)| Listening {
                command: names.names.get(&pid).cloned().unwrap_or_default(),
                address,
            })
            .collect()
    }
}

/// The dev servers listening on this computer's loopback (or every address), from port 1024.
pub async fn list_ports() -> Vec<Port> {
    let listening = if cfg!(windows) {
        static NETSTAT: OnceLock<ListeningNetstat> = OnceLock::new();
        NETSTAT.get_or_init(ListeningNetstat::system).list().await
    } else {
        listening_lsof().await
    };
    dev_ports(listening)
}

fn dev_ports(listening: Vec<Listening>) -> Vec<Port> {
    let mut ports = BTreeMap::new();
    for Listening { address, command } in listening {
        let Some(at) = address.rfind(':') else { continue };
        let Ok(port) = address[at + 1..].parse::<u16>() else { continue };
        let host = &address[..at];
        if LOCAL.contains(&host) && port >= 1024 && dev_server().is_match(&command) {
            ports.entry(port).or_insert(command);
        }
    }
    ports.into_iter().map(|(port, command)| Port { port, command }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    fn netstat(rows: &[&str]) -> String {
        let mut lines = vec!["", "Active Connections", "", "  Proto  Local Address  Foreign Address  State  PID"];
        lines.extend_from_slice(rows);
        lines.join("\r\n")
    }

    fn tasklist(rows: &[(&str, &str)]) -> String {
        rows.iter().map(|(image, pid)| format!("\"{image}\",\"{pid}\",\"Console\",\"1\",\"10.000 K\"")).collect::<Vec<_>>().join("\r\n")
    }

    struct Machine {
        now: StdMutex<Instant>,
        v4: StdMutex<String>,
        tasks: StdMutex<String>,
        tasklist_runs: StdMutex<usize>,
    }

    fn machine() -> Arc<Machine> {
        Arc::new(Machine {
            now: StdMutex::new(Instant::now()),
            v4: StdMutex::new(netstat(&["  TCP    127.0.0.1:5173    0.0.0.0:0    LISTENING    100"])),
            tasks: StdMutex::new(tasklist(&[("node.exe", "100"), ("python.exe", "200")])),
            tasklist_runs: StdMutex::new(0),
        })
    }

    fn lister(machine: &Arc<Machine>) -> ListeningNetstat {
        let reading = machine.clone();
        let clock = machine.clone();
        ListeningNetstat::new(
            Arc::new(move |file, args| {
                let machine = reading.clone();
                Box::pin(async move {
                    if file == "tasklist" {
                        *machine.tasklist_runs.lock().unwrap() += 1;
                        return machine.tasks.lock().unwrap().clone();
                    }
                    if args.contains(&"TCPv6") { netstat(&[]) } else { machine.v4.lock().unwrap().clone() }
                })
            }),
            Arc::new(move || *clock.now.lock().unwrap()),
        )
    }

    fn at(address: &str, command: &str) -> Listening {
        Listening { address: address.into(), command: command.into() }
    }

    impl Machine {
        fn advance(&self, ms: u64) {
            *self.now.lock().unwrap() += Duration::from_millis(ms);
        }
        fn listen(&self, rows: &[&str]) {
            *self.v4.lock().unwrap() = netstat(rows);
        }
        fn processes(&self, rows: &[(&str, &str)]) {
            *self.tasks.lock().unwrap() = tasklist(rows);
        }
        fn runs(&self) -> usize {
            *self.tasklist_runs.lock().unwrap()
        }
    }

    #[tokio::test]
    async fn names_listening_sockets_and_skips_connected_ones() {
        let machine = machine();
        machine.listen(&[
            "  TCP    127.0.0.1:5173    0.0.0.0:0    LISTENING    100",
            "  TCP    127.0.0.1:50000   127.0.0.1:443    ESTABLISHED    100",
        ]);
        assert_eq!(lister(&machine).list().await, vec![at("127.0.0.1:5173", "node")]);
    }

    #[tokio::test]
    async fn runs_tasklist_again_only_for_a_new_listening_pid_or_after_a_minute() {
        let machine = machine();
        let list = lister(&machine);
        list.list().await;
        machine.advance(3_000);
        list.list().await;
        assert_eq!(machine.runs(), 1);

        machine.processes(&[("node.exe", "100"), ("python.exe", "200"), ("ruby.exe", "201")]);
        machine.listen(&[
            "  TCP    127.0.0.1:5173    0.0.0.0:0    LISTENING    100",
            "  TCP    127.0.0.1:8000    0.0.0.0:0    LISTENING    201",
        ]);
        machine.advance(3_000);
        assert_eq!(list.list().await, vec![at("127.0.0.1:5173", "node"), at("127.0.0.1:8000", "ruby")]);
        assert_eq!(machine.runs(), 2);

        machine.advance(61_000);
        list.list().await;
        assert_eq!(machine.runs(), 3);
    }

    #[tokio::test]
    async fn does_not_rerun_tasklist_for_a_pid_it_could_not_name() {
        let machine = machine();
        machine.listen(&[
            "  TCP    127.0.0.1:5173    0.0.0.0:0    LISTENING    100",
            "  TCP    127.0.0.1:9000    0.0.0.0:0    LISTENING    300",
        ]);
        let list = lister(&machine);
        assert!(list.list().await.contains(&at("127.0.0.1:9000", "")));
        machine.advance(3_000);
        list.list().await;
        assert_eq!(machine.runs(), 1);
    }

    #[tokio::test]
    async fn takes_a_reused_pid_name_from_the_next_tasklist() {
        let machine = machine();
        let list = lister(&machine);
        list.list().await;
        machine.processes(&[("vite.exe", "100")]);
        machine.advance(61_000);
        assert_eq!(list.list().await, vec![at("127.0.0.1:5173", "vite")]);
    }

    #[test]
    fn keeps_local_dev_servers_from_1024_once_each_in_order() {
        let ports = dev_ports(vec![
            at("127.0.0.1:8000", "python3.12"),
            at("*:5173", "node"),
            at("[::1]:5173", "node"),
            at("192.168.1.2:3000", "node"),
            at("127.0.0.1:80", "nginx"),
            at("127.0.0.1:4000", "Spotify"),
        ]);
        assert_eq!(
            ports,
            vec![
                Port { port: 5173, command: "node".into() },
                Port { port: 8000, command: "python3.12".into() }
            ]
        );
    }
}
