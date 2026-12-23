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

fn config(peercast_port: u16, dir: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.server.bind = "127.0.0.1:0".parse().unwrap();
    cfg.peercast.host = "127.0.0.1".into();
    cfg.peercast.port = peercast_port;
    cfg.recording.enabled = true;
    cfg.recording.dir = dir.to_string_lossy().into_owned();
    cfg
}

async fn server(peercast_port: u16, dir: &Path) -> EmbeddedServer {
    spawn_embedded(
        config(peercast_port, dir),
        None,
        PathBuf::from("unused.toml"),
    )
    .await
    .unwrap()
}

async fn list(s: &EmbeddedServer) -> Vec<Value> {
    let url = format!("{}api/record/list", s.base_url());
    let v: Value = reqwest::get(url).await.unwrap().json().await.unwrap();
    v["recordings"].as_array().unwrap().clone()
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

/// `dir` にある各ファイルのサイズ。Windows では書き込み中のファイルの
/// `DirEntry::metadata` が古いサイズを返すので、パスから取り直す。
fn sizes(dir: &Path) -> Vec<u64> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| std::fs::metadata(e.unwrap().path()).ok())
        .map(|m| m.len())
        .collect()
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
    assert!(list(&s).await.is_empty());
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

/// YP に載っているだけ (PeerCast は未リレー) の配信が自動録画され、手で
/// 止めたら再開しないこと。ルールに合わない配信・通知行は対象外。
#[tokio::test]
async fn auto_records_channels_listed_only_on_yp() {
    let tmp = TempDir::new("auto");
    let line = |name: &str, id: &str| {
        format!("{name}<>{id}<>192.0.2.1:7144<><>game<>d<>1<>1<>500<>FLV<><><><><>n<>0:10<>click<><>0\n")
    };
    let index = line("録りたい配信", ID)
        + &line("録りたい配信のお知らせ", &"0".repeat(32))
        + &line("別の配信", &"1".repeat(32));
    let yp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yp_url = format!("http://{}/index.txt", yp.local_addr().unwrap());
    let app = Router::new().route("/index.txt", get(move || async move { index }));
    tokio::spawn(async move { axum::serve(yp, app).await.unwrap() });

    // 偽 PeerCast は JSON-RPC を持たない = getChannels は毎回失敗する。
    let mut cfg = config(fake_peercast("FLVDATA").await, &tmp.0);
    cfg.recording.auto_poll_interval_sec = 1;
    cfg.yp.sources = serde_json::from_value(json!([{"name": "SP", "url": yp_url}])).unwrap();
    cfg.favorites = serde_json::from_value(json!({"rules": [
        {"name": "r", "pattern": "録りたい", "match_name": true, "auto_record": true}
    ]}))
    .unwrap();
    let s = spawn_embedded(cfg, None, PathBuf::from("unused.toml"))
        .await
        .unwrap();

    // 受信前に止めると空ファイルとして消えるので、データが届くまで待つ。
    wait_until("auto start", || sizes(&tmp.0).iter().any(|n| *n > 0)).await;
    let list = list(&s).await;
    assert_eq!(list.len(), 1, "{list:?}");
    assert_eq!(list[0]["channel_id"], ID.to_ascii_lowercase());

    let (_, body) = post(&s, "api/record/stop", json!({"id": ID})).await;
    assert_eq!(body["stopped"], 1);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(self::list(&s).await.is_empty(), "手で止めたら再開しない");
    assert_eq!(sizes(&tmp.0).len(), 1);

    // 手動での録画開始はできる。
    let (status, _) = post(&s, "api/record/start", json!({"id": ID, "name": "x"})).await;
    assert_eq!(status, 200);
    s.shutdown();
}

/// 録画中に PeerCast 側で切断されても、繋ぎ直して続きを新しいファイルに録る。
/// 停止操作だけが録画を終わらせる。
#[tokio::test]
async fn resumes_after_upstream_disconnect() {
    let tmp = TempDir::new("resume");
    // 切断用の合図。進むたびに、その時点の接続をすべて閉じる。
    let (cut, cut_rx) = tokio::sync::watch::channel(0);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new()
        .route(
            "/pls/:id",
            get(move || async move {
                format!("[playlist]\nFile1=http://127.0.0.1:{port}/stream/{ID}.flv\n")
            }),
        )
        .route(
            "/stream/:id",
            get(move || {
                let mut rx = cut_rx.clone();
                rx.mark_unchanged();
                async move {
                    let data = futures_util::stream::repeat(()).then(|_| async {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        Ok::<_, std::io::Error>("FLV".repeat(400))
                    });
                    Body::from_stream(data.take_until(async move {
                        let _ = rx.changed().await;
                    }))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let s = server(port, &tmp.0).await;
    let (status, first) = post(&s, "api/record/start", json!({"id": ID, "name": "x"})).await;
    assert_eq!(status, 200, "{first}");
    let sizes = || sizes(&tmp.0);
    wait_until("first file", || sizes().iter().any(|n| *n > 5000)).await;

    cut.send(1).unwrap();
    wait_until("resumed in a second file", || {
        sizes().iter().filter(|n| **n > 5000).count() == 2
    })
    .await;
    let now = list(&s).await;
    assert_eq!(now.len(), 1, "録画中のまま続く");
    assert_ne!(now[0]["path"], first["path"], "表示は今のファイルを指す");

    // 切れている間に止めたら、繋ぎ直さない。
    cut.send(2).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    post(&s, "api/record/stop", json!({"id": ID})).await;
    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert!(list(&s).await.is_empty());
    assert_eq!(sizes().len(), 2);
    s.shutdown();
}
