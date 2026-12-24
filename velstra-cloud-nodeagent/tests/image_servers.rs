//! A node agent and the servers its images come from: real downloads, beside a machine
//! that is not one.

mod common;

use std::{sync::Arc, time::Duration};

use common::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use velstra_cloud_fetch::Fetcher;
use velstra_cloud_model::{access::Writer, meta::ConditionStatus};
use velstra_cloud_nodeagent::{
    Agent, AgentConfig, FakeDatapath, FakeVmm, Layout, image_fetch::Fetching,
};
use velstra_cloud_store::Store;

const NODE: &str = "node-a";
/// The first in every list, so whatever waits for it would wait first.
const WAITS: &str = "projects/p1/instances/a-waits";
const OTHER: &str = "projects/p1/instances/other";
const FROM_THERE: &str = "projects/p1/images/from-there";
/// Of "abc".
const ABC: &str = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

struct Scene {
    store: Arc<dyn Store>,
    vmm: FakeVmm,
    agent: Arc<Agent>,
    server: TcpListener,
    _disk: tempfile::TempDir,
}

/// Two guests, and the image of the first on a server that does what the test says.
async fn scene(resync: Duration) -> Scene {
    let store = store();
    create_node(&store, NODE).await;
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = server.local_addr().unwrap();

    register_image_with(&store, FROM_THERE, |image| {
        image.digest = ABC.to_string();
        image.source_url = format!("http://{at}/image");
        image.size_bytes = 3;
    })
    .await;
    create_instance(&store, WAITS, Some(NODE), Some(NODE), &[]).await;
    let mut guest = read_instance(&store, WAITS).await;
    guest.spec.image = FROM_THERE.to_string();
    guest.meta.generation += 1;
    let writer = Writer::controller("test");
    instances(&store).update(&guest, &writer).await.unwrap();
    create_instance(&store, OTHER, Some(NODE), Some(NODE), &[]).await;

    let disk = tempfile::tempdir().unwrap();
    let vmm = FakeVmm::new().fetching_to(Layout {
        image_dir: disk.path().join("images"),
        incoming_dir: disk.path().join("images/incoming"),
        ..Layout::default()
    });
    vmm.cache_image(IMAGE_DIGEST);
    let mut config = AgentConfig::new(NODE, REGION, CELL);
    config.resync = resync;
    let allowed = Fetcher::new(vec![at.to_string().parse().unwrap()]);
    config.fetching = Fetching::new(allowed, 0);
    let datapath = Arc::new(FakeDatapath::new());
    let agent = Arc::new(Agent::new(
        store.clone(),
        config,
        Arc::new(vmm.clone()),
        datapath,
    ));
    Scene {
        store,
        vmm,
        agent,
        server,
        _disk: disk,
    }
}

impl Scene {
    /// The agent has asked, and has got no answer yet.
    async fn asked(&self) -> TcpStream {
        let (mut client, _) = self.server.accept().await.unwrap();
        let _ = client.read(&mut [0u8; 1024]).await;
        client
    }

    /// Run the agent for as long as the story takes.
    async fn while_it_runs(&self, story: impl Future<Output = ()>) {
        let story = tokio::time::timeout(Duration::from_secs(20), story);
        tokio::select! {
            () = self.agent.clone().run(std::future::pending()) => {}
            told = story => told.expect("it comes to its end"),
        }
    }
}

async fn until(mut so: impl AsyncFnMut() -> bool) {
    while !so().await {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A server that says nothing keeps the agent from nothing.
#[tokio::test]
async fn the_agent_goes_on_while_a_server_says_nothing() {
    let scene = scene(Duration::from_millis(50)).await;
    let story = async {
        let _silent = scene.asked().await;
        until(async || scene.vmm.is_running(OTHER)).await;
        // What it says of itself goes out with every pass that finds something new.
        for n in 1..=3 {
            let before = read_node(&scene.store, NODE).await.meta.revision;
            scene.vmm.wobble_free_memory(4096 * n);
            until(async || read_node(&scene.store, NODE).await.meta.revision > before).await;
        }
        let waits = read_instance(&scene.store, WAITS).await;
        let said = condition(&waits.status.conditions, "HostActions");
        assert_eq!(said.status, ConditionStatus::Unknown, "{said:?}");
        assert_eq!(said.reason, "FetchingImage");
        assert!(!scene.vmm.is_running(WAITS));
    };
    scene.while_it_runs(story).await;
}

/// And hears by itself of the end, well before it would look again.
#[tokio::test]
async fn a_guest_starts_when_its_image_has_arrived() {
    let scene = scene(Duration::from_secs(3600)).await;
    let story = async {
        let mut client = scene.asked().await;
        until(async || scene.vmm.is_running(OTHER)).await;
        // What the first passes have written wakes the agent as well. That is over by now.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!scene.vmm.is_running(WAITS));
        let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\nabc";
        client.write_all(answer).await.unwrap();
        until(async || scene.vmm.is_running(WAITS)).await;
    };
    scene.while_it_runs(story).await;
}

/// The same for a server that breaks off: it is said on the guest.
#[tokio::test]
async fn a_guest_says_when_its_image_did_not_arrive() {
    let scene = scene(Duration::from_secs(3600)).await;
    let story = async {
        let mut client = scene.asked().await;
        let half = b"HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\na";
        client.write_all(half).await.unwrap();
        drop(client);
        until(async || {
            let waits = read_instance(&scene.store, WAITS).await;
            let conditions = &waits.status.conditions;
            let said = conditions.iter().find(|c| c.kind == "HostActions");
            said.is_some_and(|c| c.message.contains("could not be fetched"))
        })
        .await;
        assert!(!scene.vmm.is_running(WAITS));
    };
    scene.while_it_runs(story).await;
}
