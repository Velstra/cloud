//! A real fabric controller, for as long as a test holds it.

use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};

#[allow(dead_code)] // each test binary uses its own part of it
pub struct Fabric {
    child: Child,
    /// Where the agents of the nodes ask.
    pub nodes: String,
    pub admin: String,
}

impl Drop for Fabric {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn binary() -> Option<PathBuf> {
    let here = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    ["../../fabric", "../fabric"]
        .into_iter()
        .map(|fabric| here.join(fabric).join("target/debug/velstra-controller"))
        .find(|path| path.exists())
}

impl Fabric {
    /// On `base` and the two ports after it. `None` where there is no fabric to start.
    pub async fn start(base: u16) -> Option<Self> {
        let Some(binary) = binary() else {
            eprintln!("skipped: build the fabric controller first (cargo build in ../fabric)");
            return None;
        };
        let at = |port: u16| format!("127.0.0.1:{port}");
        for port in base..base + 3 {
            // Whatever listens there is somebody else's fabric.
            assert!(
                std::net::TcpListener::bind(at(port)).is_ok(),
                "{port} is taken"
            );
        }
        let child = Command::new(binary)
            .args(["serve", "--node-id", "1", "--bootstrap"])
            .args(["--peer", &format!("1={}", at(base + 2))])
            .args(["--listen", &at(base)])
            .args(["--admin-listen", &at(base + 1)])
            .args(["--raft-listen", &at(base + 2)])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let fabric = Self {
            child,
            nodes: format!("http://{}", at(base)),
            admin: format!("http://{}", at(base + 1)),
        };
        for _ in 0..80 {
            if velstra_cloud_fabric::connect(&fabric.admin).await.is_ok() {
                return Some(fabric);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the fabric controller does not answer");
    }
}
