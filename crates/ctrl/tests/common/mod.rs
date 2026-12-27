//! Общее для тестов, идущих против подделки.

use std::time::Duration;

use lazarus_fake_virtax::{NETWORK, WORKERS};
use tonic::Request;
use virtax::{Client, Net, Size};

pub const WITHIN: Duration = Duration::from_secs(30);

/// Запрос с `authorization: Bearer <токен>`.
pub fn signed<T>(message: T, token: &str) -> Request<T> {
    let mut request = Request::new(message);
    request.metadata_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
}

/// Слова контроллера на дашборде и в видео читают судьи: кириллицы в них нет (A-47).
pub fn english(text: &str) {
    assert!(!text.chars().any(|c| ('\u{400}'..='\u{4ff}').contains(&c)), "не по-английски: {text}");
}

/// Новая работающая `oci`-машина на первом воркере.
pub async fn machine(client: &Client) -> String {
    machine_on(client, WORKERS[0]).await
}

pub async fn machine_on(client: &Client, worker: &str) -> String {
    let boot = client.disks().from_image("library/redis:8").wait().await.expect("диск");
    let create = client.machines().create_oci(&boot.id, Size::default()).net(Net::new("net0", NETWORK)).on(worker);
    match tokio::time::timeout(WITHIN, create.wait()).await.expect("вовремя").expect("машина") {
        virtax::Arrival::Arrived(machine) => machine.id.to_string(),
        other => panic!("машина не дошла: {other:?}"),
    }
}
