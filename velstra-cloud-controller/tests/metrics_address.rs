//! Where the metrics are served is the seed's to say.

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// Killed when the test ends, however it ends.
struct Controller(Child);

impl Drop for Controller {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Both installations start the controller bare and hand it the seed as its
/// environment, so an address only a flag could set was one no cell could.
#[test]
fn the_seed_names_the_address_the_metrics_are_served_on() {
    // An address of this machine that is not the default one.
    let free = TcpListener::bind("127.0.0.2:0").unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    let _controller = Controller(
        Command::new(env!("CARGO_BIN_EXE_velstra-cloud-controller"))
            .args(["--store", "memory"])
            .env("VELSTRA_CONTROLLER_METRICS", address.to_string())
            .stdout(Stdio::null())
            .spawn()
            .expect("the controller starts"),
    );

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut stream = loop {
        match TcpStream::connect(address) {
            Ok(stream) => break stream,
            Err(error) if Instant::now() > deadline => panic!("nothing on {address}: {error}"),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: m\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}
