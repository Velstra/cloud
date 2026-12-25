//! In a program of its own: whether a line is logged at all is remembered for the whole
//! process, and other tests get to the same line without anybody who reads it.

use std::{
    io,
    sync::{Arc, Mutex},
};

use velstra_cloud_fetch::Fetcher;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Whoever looks before the first image is asked for finds it there.
#[tokio::test]
async fn an_endpoint_that_does_not_resolve_is_logged_at_once() {
    const LOST: &str = "lost.velstra.invalid:50052";
    let log = Log::default();
    let writer = log.clone();
    tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .init();
    let named = ["8.8.4.4:50052", LOST].map(str::to_string);
    Fetcher::new(vec![])
        .keeping_off_endpoints(named.to_vec())
        .await;
    let said = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert_eq!(said.lines().count(), 1, "{said}");
    assert!(said.contains("WARN") && said.contains(LOST), "{said}");
}
