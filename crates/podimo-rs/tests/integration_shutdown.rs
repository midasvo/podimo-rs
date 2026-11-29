//! `podimo_rs::serve` must not wait for open connections forever.

use std::time::Duration;

use axum::{routing::get, Router};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

type ServerTask = JoinHandle<std::io::Result<()>>;

async fn start(
    handler_delay: Duration,
    grace: Duration,
) -> (String, oneshot::Sender<()>, ServerTask) {
    let router = Router::new().route(
        "/slow",
        get(move || async move {
            tokio::time::sleep(handler_delay).await;
            "done"
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/slow", listener.local_addr().unwrap());
    let (tx, rx) = oneshot::channel::<()>();
    let task = tokio::spawn(podimo_rs::serve(
        listener,
        router,
        async move {
            let _ = rx.await;
        },
        grace,
    ));
    (url, tx, task)
}

#[tokio::test]
async fn shutdown_does_not_wait_for_a_stuck_request() {
    let (url, tx, task) = start(Duration::from_secs(60), Duration::from_millis(300)).await;
    let request = tokio::spawn(async move { reqwest::get(url).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("serve did not return after the grace period")
        .unwrap();
    assert!(result.is_ok());
    request.abort();
}

#[tokio::test]
async fn shutdown_is_immediate_without_open_requests() {
    let (_url, tx, task) = start(Duration::from_secs(60), Duration::from_secs(30)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("serve did not return promptly")
        .unwrap();
    assert!(result.is_ok());
}

#[tokio::test]
async fn requests_finish_within_the_grace_period() {
    let (url, tx, task) = start(Duration::from_millis(200), Duration::from_secs(5)).await;
    let request = tokio::spawn(async move { reqwest::get(url).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    tx.send(()).unwrap();
    let response = request.await.unwrap().expect("in-flight request failed");
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "done");
    let result = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("serve did not return")
        .unwrap();
    assert!(result.is_ok());
}
