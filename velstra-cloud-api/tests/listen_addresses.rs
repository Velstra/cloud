//! The binary itself, on the addresses its seed names and on no other.

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};

/// Held while a port is looked for and while a process is started.
///
/// A process that is starting has every socket this one has open, for a moment.
/// If one of them is another test's search for a free port, that port is open for
/// as long: a connection to it is made, and is reset when the socket goes.
///
/// It holds the ports that were given out: a port is free again as soon as it was
/// found, and two tests with the same one would answer for each other.
static ONE_AT_A_TIME: Mutex<Vec<u16>> = Mutex::new(Vec::new());

/// Killed when the test ends, however it ends.
struct Api(Child);

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(listen: &str) -> Api {
    let _alone = ONE_AT_A_TIME.lock().unwrap();
    Api(Command::new(env!("CARGO_BIN_EXE_velstra-cloud-api"))
        .args(["--store", "memory"])
        .env("VELSTRA_LISTEN", listen)
        .stdout(Stdio::null())
        .spawn()
        .expect("the API starts"))
}

fn free_port() -> u16 {
    let mut given = ONE_AT_A_TIME.lock().unwrap();
    loop {
        let found = TcpListener::bind("0.0.0.0:0").unwrap();
        let port = found.local_addr().unwrap().port();
        if !given.contains(&port) {
            given.push(port);
            return port;
        }
    }
}

/// What an HTTP server at `address` says, once there is one.
fn answer(address: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut stream = loop {
        match TcpStream::connect(address) {
            Ok(stream) => break stream,
            Err(error) if Instant::now() > deadline => panic!("nothing on {address}: {error}"),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: api\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut said = String::new();
    stream.read_to_string(&mut said).unwrap();
    said
}

/// The management address, the cluster address, this machine — and nothing on
/// a third network the machine is also attached to. The 127.0.0.0/8 addresses
/// stand in for three interfaces.
#[test]
fn the_api_listens_on_the_addresses_it_is_given_and_on_loopback() {
    let port = free_port();
    let _api = start(&format!("127.0.0.2:{port}, 127.0.0.3:{port}"));
    for address in ["127.0.0.2", "127.0.0.3", "127.0.0.1"] {
        let said = answer(&format!("{address}:{port}"));
        assert!(said.starts_with("HTTP/1.1 "), "{address}: {said}");
    }
    let elsewhere = TcpStream::connect(format!("127.0.0.4:{port}"));
    assert!(elsewhere.is_err(), "the API answers on every address");
}

/// What every seed written so far says.
#[test]
fn one_address_still_means_one_address() {
    let port = free_port();
    let _api = start(&format!("127.0.0.1:{port}"));
    assert!(answer(&format!("127.0.0.1:{port}")).starts_with("HTTP/1.1 "));
    assert!(TcpStream::connect(format!("127.0.0.2:{port}")).is_err());

    let port = free_port();
    let _api = start(&format!("0.0.0.0:{port}"));
    for address in ["127.0.0.1", "127.0.0.2"] {
        assert!(answer(&format!("{address}:{port}")).starts_with("HTTP/1.1 "));
    }
}

/// `systemctl stop` ends every listener, not the first one.
#[test]
fn every_listener_stops_on_sigterm() {
    let port = free_port();
    let mut api = start(&format!("127.0.0.2:{port},127.0.0.3:{port}"));
    answer(&format!("127.0.0.3:{port}"));
    let sent = {
        let _alone = ONE_AT_A_TIME.lock().unwrap();
        Command::new("kill")
            .args(["-TERM", &api.0.id().to_string()])
            .status()
            .unwrap()
    };
    assert!(sent.success());
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = api.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "still running after SIGTERM");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(0), "{status}");
}
