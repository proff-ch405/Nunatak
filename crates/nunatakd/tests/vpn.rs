//! gluetun's control server, mocked. No VPN is used.

use nunatakd::engine::PortControl;
use nunatakd::vpn::{self, Client, Status};
use tokio::sync::watch;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn gluetun(port: u16, key: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/vpn/status"))
        .and(header("x-api-key", key))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "running"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/portforward"))
        .and(header("x-api-key", key))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"port": port})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn the_engine_follows_the_forwarded_port() {
    let server = gluetun(5914, "secret").await;
    let client = Client::new(&server.uri(), Some("secret".into()), None).unwrap();
    let (tx, rx) = watch::channel(Status::default());
    let (control, mut engine_port) = PortControl::new();

    vpn::check_once(&client, &tx, Some(&control)).await;
    let s = rx.borrow().clone();
    assert!(s.configured);
    assert_eq!(s.vpn.as_deref(), Some("running"));
    assert_eq!(s.forwarded_port, Some(5914));
    assert_eq!(s.engine_port, Some(5914));
    assert_eq!(s.error, None);
    assert!(engine_port.has_changed().unwrap());
    assert_eq!(*engine_port.borrow_and_update(), Some(5914));

    // The same port again changes nothing.
    vpn::check_once(&client, &tx, Some(&control)).await;
    assert!(!engine_port.has_changed().unwrap());

    // A reconnect assigns a new one.
    let server = gluetun(40123, "secret").await;
    let client = Client::new(&server.uri(), Some("secret".into()), None).unwrap();
    vpn::check_once(&client, &tx, Some(&control)).await;
    assert_eq!(*engine_port.borrow_and_update(), Some(40123));
}

#[tokio::test]
async fn wrong_credentials_are_reported_and_the_port_is_kept() {
    let server = gluetun(5914, "secret").await;
    let (tx, rx) = watch::channel(Status::default());
    let (control, _rx) = PortControl::new();
    let good = Client::new(&server.uri(), Some("secret".into()), None).unwrap();
    vpn::check_once(&good, &tx, Some(&control)).await;

    let bad = Client::new(&server.uri(), Some("wrong".into()), None).unwrap();
    vpn::check_once(&bad, &tx, Some(&control)).await;
    let s = rx.borrow().clone();
    assert_eq!(s.vpn, None);
    assert!(s.error.unwrap().contains("GLUETUN_API_KEY"));
    assert_eq!(s.forwarded_port, Some(5914));
    assert_eq!(control.get(), Some(5914));
}
