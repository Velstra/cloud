//! A node with real wires: the kernel's own forwarding and `nft`, in a network
//! namespace of the test's own.
//!
//! A guest is a namespace on the far end of a veth pair whose near end carries
//! the name the agent gives that port's tap, so everything between the agent and
//! the packet is what a node runs. Only the hypervisor is left out.
//!
//! Needs `ip`, `nft`, `unshare`, `nsenter` and `python3`, and root or user
//! namespaces. Without a namespace these tests skip, like the others that need
//! the kernel; `VELSTRA_NETNS_REQUIRED=1` makes that a failure, and CI sets it.
#![allow(dead_code)]

use std::{
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};

use velstra_cloud_model::network::Cidr;
use velstra_cloud_nodeagent::{
    Agent, AgentConfig, datapath::TapDatapath, fake::FakeVmm, hostguard::HostGuard,
};
use velstra_cloud_store::Store;

use crate::common::{ApiShaped, CELL, REGION};

pub const NODE: &str = "node-a";

pub mod site;

const INSIDE: &str = "VELSTRA_TEST_NETNS";

/// Run this test again in a network namespace of its own. True in there.
pub fn in_a_namespace(test: &str) -> bool {
    if std::env::var_os(INSIDE).is_some() {
        run("ip link set lo up");
        // An address that is still being checked for duplicates answers nobody,
        // which looks like a filter.
        run("sysctl -qw net.ipv6.conf.default.accept_dad=0");
        // With it the `inet` hooks see what neighbours send each other, and a
        // machine without it is the one to be right on.
        bridged_frames_are_routed_ones(false);
        taps_are_cables();
        return true;
    }
    let root = std::fs::metadata("/proc/self").is_ok_and(|m| {
        use std::os::unix::fs::MetadataExt;
        m.uid() == 0
    });
    let mut unshare = Command::new("unshare");
    if !root {
        unshare.args(["--user", "--map-root-user"]);
    }
    let there = unshare
        .args(["--net", "sh", "-c"])
        .arg("command -v ip && command -v nft && command -v nsenter && command -v python3")
        .output();
    if !there.is_ok_and(|o| o.status.success()) {
        assert!(
            std::env::var_os("VELSTRA_NETNS_REQUIRED").is_none(),
            "this test needs a network namespace of its own with `ip`, `nft`, `nsenter` and \
             `python3` in it, and `unshare --net` or one of them does not work here"
        );
        eprintln!("skipped: no network namespace with ip, nft, nsenter and python3 here");
        return false;
    }
    let mut unshare = Command::new("unshare");
    if !root {
        unshare.args(["--user", "--map-root-user"]);
    }
    let status = unshare
        .arg("--net")
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(INSIDE, "1")
        .status()
        .unwrap();
    assert!(status.success(), "{test} failed in its namespace");
    false
}

/// One shell line that has to work.
pub fn run(line: &str) {
    let done = Command::new("sh").args(["-ec", line]).output().unwrap();
    assert!(
        done.status.success(),
        "`{line}`: {}",
        String::from_utf8_lossy(&done.stderr)
    );
}

/// What a line prints.
pub fn says(line: &str) -> String {
    let done = Command::new("sh").args(["-c", line]).output().unwrap();
    String::from_utf8_lossy(&done.stdout).into_owned()
}

/// Something of this node itself that listens, until it is dropped.
pub struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Answer TCP on `port` of every address of this node.
pub fn serve_here(port: u16) -> Service {
    let mut command = Command::new("python3");
    command.args(["-c", SERVE, &port.to_string()]);
    listening(command)
}

/// Send every datagram to this address of this node back.
pub fn echo_here(address: &str, port: u16) -> Service {
    let mut command = Command::new("python3");
    command.args(["-c", ECHO, address, &port.to_string()]);
    listening(command)
}

/// Write down every datagram that arrives at this port of this node.
pub fn record_here(port: u16) -> Record {
    let mut command = Command::new("python3");
    command.args(["-c", RECORD, &port.to_string()]);
    let service = listening(command);
    Record { service, port }
}

pub struct Record {
    service: Service,
    port: u16,
}

impl Record {
    /// The sender and the bytes, in hex, of everything that arrived until now.
    ///
    /// A datagram of our own goes in last and the reading ends with it. A socket hands
    /// out what it was sent in order, so everything before it has been read by then,
    /// however slow the machine is.
    pub fn heard(mut self) -> Vec<String> {
        const LAST: &[u8] = b"velstra: that was all";
        let last: String = LAST.iter().map(|byte| format!("{byte:02x}")).collect();
        let last = format!("127.0.0.1 {last}");
        let ours = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        ours.send_to(LAST, ("127.0.0.1", self.port)).unwrap();

        let mut out = self.service.0.stdout.take().unwrap();
        let (say, said) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let lines = BufReader::new(&mut out).lines().map_while(Result::ok);
            for line in lines {
                let _ = say.send(line);
            }
        });
        let mut heard = Vec::new();
        loop {
            let line = said.recv_timeout(Duration::from_secs(60));
            let line = line.expect("the recorder writes down what it is sent last");
            if line == last {
                return heard;
            }
            heard.push(line);
        }
    }
}

/// How far a datagram of this port's guest came: out of the guest, over the wire,
/// through the node's filter, to a socket. For the message of a test that misses one.
///
/// A guest's kernel can lose one without telling the sender. It counts it as
/// `SndbufErrors`.
pub fn counted_for(guest: &Host, port: &str) -> String {
    let tap = tap_of(port);
    let sockets = "grep -E \"^(Ip|Udp):\" /proc/net/snmp";
    let inside = guest.says(&format!("ip route; ip -s link show dev eth0; {sockets}"));
    let node = says(&format!(
        "ip -s link show dev {tap}; nft list chain bridge velstra-antispoof claim-{tap}; \
         {sockets}; cat /proc/net/stat/nf_conntrack; \
         grep -vE \"^[0-9a-f]+ 0+ \" /proc/net/softnet_stat"
    ));
    format!("in the guest:\n{inside}\non the node:\n{node}")
}

fn listening(mut command: Command) -> Service {
    let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
    ready(&mut child);
    Service(child)
}

/// Something with a network stack of its own: a guest, or a machine outside.
pub struct Host {
    holder: Child,
    helpers: std::cell::RefCell<Vec<Child>>,
}

impl Host {
    /// On the far end of the interface `near`, which stays down on this side
    /// until somebody brings it up.
    pub fn behind(near: &str, mac: &str) -> Self {
        let holder = Command::new("unshare")
            .args(["--net", "sleep", "600"])
            .spawn()
            .unwrap();
        let own = std::fs::read_link("/proc/self/ns/net").unwrap();
        let theirs = format!("/proc/{}/ns/net", holder.id());
        for _ in 0..200 {
            if std::fs::read_link(&theirs).is_ok_and(|ns| ns != own) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let host = Self {
            holder,
            helpers: Default::default(),
        };
        let pid = host.holder.id();
        // One a test had before goes with its namespace, which takes a moment.
        run(&format!("ip link del {near} 2>/dev/null || true"));
        run(&format!(
            "ip link add {near} type veth peer name eth0 netns {pid}"
        ));
        host.run(&format!(
            "ip link set lo up; ip link set eth0 address {mac}; ip link set eth0 up; \
             sysctl -qw net.ipv6.conf.eth0.accept_dad=0 2>/dev/null || true"
        ));
        host
    }

    fn enter(&self) -> String {
        format!("nsenter -t {} -n", self.holder.id())
    }

    /// One shell line in here.
    pub fn run(&self, line: &str) {
        run(&format!("{} sh -ec '{line}'", self.enter()));
    }

    pub fn says(&self, line: &str) -> String {
        says(&format!("{} sh -c '{line}'", self.enter()))
    }

    /// `address` is with its prefix length, `gateway` the way to everywhere.
    pub fn address(&self, address: &str, gateway: &str) {
        let nodad = if address.contains(':') { "nodad" } else { "" };
        self.run(&format!("ip addr add {address} dev eth0 {nodad}"));
        self.run(&format!("ip route add default via {gateway} dev eth0"));
    }

    fn python(&self, code: &str, args: &[&str]) -> Command {
        let mut command = Command::new("nsenter");
        command
            .args(["-t", &self.holder.id().to_string(), "-n", "python3", "-c"])
            .arg(code)
            .args(args);
        command
    }

    /// Answer every TCP connection to `port`, either family, and echo.
    pub fn serve(&self, port: u16) {
        let mut child = self
            .python(SERVE, &[&port.to_string()])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        ready(&mut child);
        self.helpers.borrow_mut().push(child);
    }

    /// Whether a new connection from here to `to` is answered.
    pub fn reaches(&self, to: &str, port: u16) -> bool {
        self.reaches_from("", to, port)
    }

    /// The same with a source address of its own choosing.
    pub fn reaches_from(&self, from: &str, to: &str, port: u16) -> bool {
        self.python(CONNECT, &[from, to, &port.to_string()])
            .status()
            .unwrap()
            .success()
    }

    /// Whether a datagram from here is answered. `from` is the port it leaves by.
    pub fn is_answered(&self, from: u16, to: &str, port: u16, hex: &str) -> bool {
        self.python(ASK, &[&from.to_string(), to, &port.to_string(), hex])
            .status()
            .unwrap()
            .success()
    }

    /// Tell everybody on the link that `address` is at `mac`, whatever they knew.
    pub fn claims(&self, address: &str, mac: &str) {
        let done = self
            .python(CLAIM, &[address, &mac.replace(':', "")])
            .status();
        assert!(done.unwrap().success());
    }

    /// Whether one ping from here is answered.
    pub fn pings(&self, to: &str) -> bool {
        self.says(&format!(
            "ping -n -c 1 -W 1 {to} >/dev/null 2>&1 && echo yes"
        ))
        .contains("yes")
    }

    /// A connection that stays open.
    pub fn talk_to(&self, to: &str, port: u16) -> Talk {
        let mut child = self
            .python(TALK, &[to, &port.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        ready(&mut child);
        Talk { child }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        for mut helper in self.helpers.borrow_mut().drain(..) {
            let _ = helper.kill();
            let _ = helper.wait();
        }
        let _ = self.holder.kill();
        let _ = self.holder.wait();
    }
}

pub struct Talk {
    child: Child,
}

impl Talk {
    /// Whether a byte sent now still comes back.
    pub fn goes_on(&mut self) -> bool {
        writeln!(self.child.stdin.as_mut().unwrap(), "x").unwrap();
        line_from(&mut self.child) == "ok"
    }
}

impl Drop for Talk {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn ready(child: &mut Child) {
    assert_eq!(line_from(child), "ready");
}

/// Read a byte at a time, so nothing of the next line is swallowed.
fn line_from(child: &mut Child) -> String {
    let mut line = String::new();
    BufReader::with_capacity(1, child.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    line.trim().to_string()
}

const SERVE: &str = r#"
import socket, sys, threading
s = socket.create_server(("::", int(sys.argv[1])), family=socket.AF_INET6, dualstack_ipv6=True)
print("ready", flush=True)
def echo(c):
    try:
        while (d := c.recv(1024)): c.sendall(d)
    except OSError: pass
while True: threading.Thread(target=echo, args=(s.accept()[0],), daemon=True).start()
"#;

const ECHO: &str = r#"
import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind((sys.argv[1], int(sys.argv[2])))
print("ready", flush=True)
while True:
    d, a = s.recvfrom(2048); s.sendto(d, a)
"#;

const RECORD: &str = r#"
import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(("0.0.0.0", int(sys.argv[1])))
print("ready", flush=True)
while True:
    d, a = s.recvfrom(2048); print(a[0], d.hex(), flush=True)
"#;

/// An unsolicited neighbour advertisement that overrides.
const CLAIM: &str = r#"
import socket as s, sys
u = s.socket(s.AF_INET6, s.SOCK_RAW, s.IPPROTO_ICMPV6)
u.setsockopt(s.IPPROTO_IPV6, s.IPV6_MULTICAST_HOPS, 255)
said = bytes.fromhex("8800000020000000") + s.inet_pton(s.AF_INET6, sys.argv[1])
u.sendto(said + bytes.fromhex("0201" + sys.argv[2]), ("ff02::1%eth0", 0))
"#;

const ASK: &str = r#"
import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
s.settimeout(1)
s.bind(("", int(sys.argv[1])))
try:
    s.sendto(bytes.fromhex(sys.argv[4]), (sys.argv[2], int(sys.argv[3]))); s.recvfrom(2048)
except TimeoutError: sys.exit(1)
except OSError as e: sys.exit(f"not sent or not answered: {e}")
"#;

/// Three seconds, so that one lost or late packet on a busy machine is not a no.
const CONNECT: &str = r#"
import socket, sys
frm, to, port = sys.argv[1:]
try:
    c = socket.create_connection((to, int(port)), 3, (frm, 0) if frm else None)
    c.sendall(b"x"); sys.exit(0 if c.recv(1) else 1)
except OSError: sys.exit(1)
"#;

const TALK: &str = r#"
import socket, sys
c = socket.create_connection((sys.argv[1], int(sys.argv[2])), 2)
print("ready", flush=True)
for _ in sys.stdin:
    try:
        c.sendall(b"x"); print("ok" if c.recv(1) else "closed", flush=True)
    except OSError as e: print(e, flush=True)
"#;

/// An agent that is its guests' first hop and reads the cell as the API serves
/// it.
pub fn first_hop(store: &Arc<dyn Store>, vmm: &FakeVmm) -> Agent {
    first_hop_reading(store, vmm, ApiShaped::new(store.clone(), NODE))
}

pub fn first_hop_reading(store: &Arc<dyn Store>, vmm: &FakeVmm, cell: ApiShaped) -> Agent {
    Agent::reading(
        store.clone(),
        AgentConfig::new(NODE, REGION, CELL),
        Arc::new(vmm.clone()),
        Arc::new(taps()),
        Arc::new(cell),
    )
    .as_first_hop("vbr")
    .guarding_its_host(guard(Some("vbr")))
}

/// An agent whose node gives a wire and nothing else.
pub fn bare_tap(store: &Arc<dyn Store>, vmm: &FakeVmm) -> Agent {
    Agent::reading(
        store.clone(),
        AgentConfig::new(NODE, REGION, CELL),
        Arc::new(vmm.clone()),
        Arc::new(TapDatapath::new("vt", None)),
        Arc::new(ApiShaped::new(store.clone(), NODE)),
    )
    .guarding_its_host(guard(None))
}

/// What the program would make of its flags. Kept from nothing named but
/// [`FORBIDDEN`].
pub fn guard(bridges: Option<&str>) -> HostGuard {
    HostGuard {
        taps: "vt".into(),
        bridges: bridges.map(str::to_string),
        routes_taps: false,
        metadata: "169.254.169.254:80".parse().unwrap(),
        denied: FORBIDDEN.map(|n| Cidr::parse(n).unwrap()).to_vec(),
        allowed: Vec::new(),
        cell: Vec::new(),
        open_api: None,
    }
}

/// Networks beyond the uplink that no guest may be forwarded to.
pub const FORBIDDEN: [&str; 2] = ["203.0.113.128/25", "2001:db8:113::f000/116"];

/// What `br_netfilter` does where something has loaded it.
pub fn bridged_frames_are_routed_ones(yes: bool) {
    let value = u8::from(yes);
    for tables in ["iptables", "ip6tables"] {
        let _ = std::fs::write(
            format!("/proc/sys/net/bridge/bridge-nf-call-{tables}"),
            value.to_string(),
        );
    }
}

/// Have the agent's own `ip tuntap add` plug in the cable of the guest that is
/// waiting for it, which is one end of a veth pair called `w` and the name of the
/// tap. The agent makes, labels, raises and deletes its wires itself that way, as
/// it does on a node.
fn taps_are_cables() {
    let real = says("command -v ip");
    let real = real.trim();
    let script = format!(
        "#!/bin/sh\ncase \"$1 $2 $3\" in\n\
         'tuntap add dev') exec {real} link set \"w$4\" name \"$4\";;\n\
         'tuntap del dev') {real} link set \"$4\" down alias '' && \
         exec {real} link set \"$4\" name \"w$4\";;\nesac\nexec {real} \"$@\"\n"
    );
    let dir = std::env::temp_dir().join(format!("velstra-cables-{}", std::process::id()));
    in_front(&dir, "ip", &script);
}

/// Put a script of this name before everything else on `PATH`, and say what
/// `PATH` was.
///
/// Only from inside a test's own process: it changes the environment.
fn in_front(dir: &std::path::Path, program: &str, script: &str) -> std::ffi::OsString {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(program);
    std::fs::write(&path, script).unwrap();
    run(&format!("chmod +x {}", path.display()));
    let before = std::env::var_os("PATH").unwrap();
    let mut now = std::ffi::OsString::from(dir);
    now.push(":");
    now.push(&before);
    // The test is alone in its process, and nothing else reads it now.
    unsafe { std::env::set_var("PATH", now) };
    before
}

fn taps() -> TapDatapath {
    TapDatapath::new("vt", None).filtered_elsewhere()
}

/// The name this node's agent gives the tap of a port.
pub fn tap_of(port: &str) -> String {
    taps().tap_for(port)
}

/// A program that stands in front of a real one on `PATH` and refuses whatever
/// has `refuses` in its arguments or its input, for as long as it is there.
pub struct Refusing {
    dir: PathBuf,
    before: std::ffi::OsString,
}

impl Refusing {
    pub fn new(program: &str, refuses: &str) -> Self {
        let real = says(&format!("command -v {program}"));
        let dir = std::env::temp_dir().join(format!("velstra-{program}-{}", std::process::id()));
        let script = format!(
            "#!/bin/sh\nread_in=$(case \" $* \" in *\" - \"*) cat;; esac)\n\
             case \"$* $read_in\" in *'{refuses}'*) echo refused by the test >&2; exit 1;; esac\n\
             printf '%s\\n' \"$read_in\" | exec {} \"$@\"\n",
            real.trim()
        );
        let before = in_front(&dir, program, &script);
        Self { dir, before }
    }
}

impl Drop for Refusing {
    fn drop(&mut self) {
        unsafe { std::env::set_var("PATH", &self.before) };
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
