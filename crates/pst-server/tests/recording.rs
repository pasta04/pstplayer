//! 録画の結合テスト。偽の PeerCast (`/pls` + `/stream`) を立て、録画 API の
//! 開始 → 保存 → 停止を実際のファイルで検証する。

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::{body::Body, extract::State, routing::get, Router};
use futures_util::StreamExt;
use pst_server::config::Config;
use pst_server::serve::{spawn_embedded, EmbeddedServer};
use serde_json::{json, Value};

const ID: &str = "0123456789ABCDEF0123456789ABCDEF";

/// テストごとに固有の一時ディレクトリ (drop で消す)。
struct TempDir(PathBuf);
impl TempDir {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("pst-rec-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `chunk` を 20ms ごとに流し続ける偽 PeerCast。空なら無言で繋ぎっぱなし。
async fn fake_peercast(chunk: &'static str) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new()
        .route(
            "/pls/:id",
            get(move |State(port): State<u16>| async move {
                format!("[playlist]\nFile1=http://127.0.0.1:{port}/stream/{ID}.flv\n")
            }),
        )
        .route(
            "/stream/:id",
            get(move || async move {
                Body::from_stream(futures_util::stream::repeat(chunk).then(|c| async move {
                    if c.is_empty() {
                        std::future::pending::<()>().await;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    Ok::<_, std::io::Error>(c)
                }))
            }),
        )
        .with_state(port);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

async fn server(peercast_port: u16, dir: &Path) -> EmbeddedServer {
    let mut cfg = Config::default();
    cfg.server.bind = "127.0.0.1:0".parse().unwrap();
    cfg.peercast.host = "127.0.0.1".into();
    cfg.peercast.port = peercast_port;
    cfg.recording.enabled = true;
    cfg.recording.dir = dir.to_string_lossy().into_owned();
    spawn_embedded(cfg, None, PathBuf::from("unused.toml"))
        .await
        .unwrap()
}

async fn post(s: &EmbeddedServer, path: &str, body: Value) -> (u16, Value) {
    let r = reqwest::Client::new()
        .post(format!("{}{path}", s.base_url()))
        .json(&body)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap())
}

async fn wait_until(what: &str, f: impl Fn() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out: {what}");
}

#[tokio::test]
async fn records_stream_to_file_until_stopped() {
    let tmp = TempDir::new("ok");
    // まだ無いサブディレクトリも作られること。
    let dir = tmp.0.join("sub");
    let s = server(fake_peercast("FLVDATA").await, &dir).await;

    let (status, entry) = post(&s, "api/record/start", json!({"id": ID, "name": "テスト"})).await;
    assert_eq!(status, 200, "{entry}");
    let path = PathBuf::from(entry["path"].as_str().unwrap());
    let size = || std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    wait_until("data written", || size() > 50).await;

    // ID の大文字 / 小文字が違っても同じ配信として扱う。
    let lower = ID.to_ascii_lowercase();
    let (status, body) = post(&s, "api/record/start", json!({"id": lower, "name": "x"})).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("recording_busy"))
    );

    let (status, _) = post(&s, "api/record/stop", json!({"id": ID})).await;
    assert_eq!(status, 200);
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let done = size();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(size(), done, "停止後は書き込まれない");
    assert!(std::fs::read(&path).unwrap().starts_with(b"FLVDATAFLVDATA"));
    s.shutdown();
}

#[tokio::test]
async fn unusable_dir_is_reported_at_start() {
    let tmp = TempDir::new("bad");
    let file = tmp.0.join("not-a-dir");
    std::fs::write(&file, "x").unwrap();
    let s = server(1, &file).await;
    let (status, body) = post(&s, "api/record/start", json!({"id": ID, "name": "x"})).await;
    assert_eq!(status, 500, "{body}");
    let list: Value = reqwest::get(format!("{}api/record/list", s.base_url()))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["recordings"], json!([]));
    s.shutdown();
}

#[tokio::test]
async fn leaves_no_empty_file_when_nothing_was_received() {
    // 接続できない (1) / 繋がるが無言のまま停止 (2) のどちらでも残さない。
    for (name, silent) in [("refused", false), ("silent", true)] {
        let tmp = TempDir::new(name);
        let port = if silent { fake_peercast("").await } else { 1 };
        let s = server(port, &tmp.0).await;
        let (status, body) = post(&s, "api/record/start", json!({"id": ID, "name": "x"})).await;
        assert_eq!(status, 200, "{body}");
        if silent {
            post(&s, "api/record/stop", json!({"id": ID})).await;
        }
        wait_until(name, || std::fs::read_dir(&tmp.0).unwrap().count() == 0).await;
        s.shutdown();
    }
}
