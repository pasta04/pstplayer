//! Recording task — 上流 PeerCastStation の生 stream を tokio task
//! でファイルに書き出す。同時に複数本録画可能。
//!
//! 設計メモ:
//! * 同時録画は config の `recording.max_concurrent` で上限指定可。
//!   既定 8 本。1 ホスト 1 チャンネル 1 本まで (同一 channel_id を
//!   二重開始すると 409)。
//! * ファイル名は `YYYYMMDD_HHmmss_<channel_name>.<ext>` (pst-core の
//!   `snapshot::make_filename` と同じ規則)。
//! * ディスク書き込みは録画タスクが直接 `tokio::fs::File::write_all` で
//!   行う。ユーザー意図の write なので SD カード保護方針と矛盾しない。
//! * 停止操作以外で上流が切れたら (視聴をやめた拍子に PeerCast 側で切断
//!   した、中継が落ちた等)、繋ぎ直して録画を続ける。FLV は途中に別の
//!   ヘッダが入ると再生できないプレイヤーが多いので、続きは新しい
//!   ファイルに書く。
//! * stop は `JoinHandle::abort()` で即時切る。FLV/MKV は途中で切れても
//!   多くのプレイヤーで再生可能。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use pst_core::config::schema::YpSource;
use pst_core::peercast::yp::fetch_indexes;
use pst_core::snapshot::make_filename;
use pst_core::util::http::STREAM_CLIENT;
use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use crate::error::ApiError;
use crate::state::AppState;

const DEFAULT_MAX_CONCURRENT: u32 = 8;

/// 手で止めた配信が一覧から消えて、この時間が過ぎたら「終わった」とみなし、
/// 次の配信からまた自動録画する。YP の一時的な取得失敗で再開しないための幅。
const HOLD_AFTER_GONE: Duration = Duration::from_secs(300);

/// この時間データが来なければ切れたとみなして繋ぎ直す。
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// 最後にまともに受信してからこの時間繋ぎ直せなければ、配信終了とみなす。
const GIVE_UP_AFTER: Duration = Duration::from_secs(180);
/// 繋ぎ直しの待ち時間 (秒)。最後の値を繰り返す。
const RETRY_DELAYS: [u64; 4] = [1, 2, 5, 10];
/// 繋ぎ直した接続を「復帰した」とみなす最短の受信時間。終わった配信に
/// 繋ぐとヘッダだけ返して閉じる実装があり、それで諦め時間が延び続けるのを
/// 防ぐ。
const MIN_RESUMED: Duration = Duration::from_secs(3);
/// 繋ぎ直しで出来たこれ未満のファイルは、ヘッダだけなので消す。
const MIN_RESUMED_BYTES: u64 = 4096;

/// AppState に Arc で持たせる録画タスク群の状態。
#[derive(Default)]
pub struct RecordingState {
    /// channel_id をキーにした録画タスクの集合。タスク自身が終了時に
    /// 自分のエントリを片付けられるよう Arc で持つ。
    inner: Arc<Mutex<HashMap<String, RecordingTask>>>,
    /// ユーザーが手で止めた channel_id → 最後に一覧で見えた時刻。ここに
    /// ある間は自動録画しない (止めても次の周期でまた始まるのを防ぐ)。
    held: Mutex<HashMap<String, Instant>>,
}

pub struct RecordingTask {
    /// 今書いているファイル。繋ぎ直すと次のファイルに変わる。
    pub path: Arc<std::sync::Mutex<PathBuf>>,
    pub channel_name: String,
    /// graceful 停止用フラグ。stop() で true にセットすると、録画ループは
    /// 次のチャンク境界で抜けて file.flush() してから終了する。
    pub stop_flag: Arc<AtomicBool>,
    /// 監視 / fallback abort 用ハンドル。
    pub handle: tokio::task::JoinHandle<()>,
}

#[derive(Debug, Serialize, Clone)]
pub struct RecordingEntry {
    pub channel_id: String,
    pub channel_name: String,
    pub path: String,
}

#[derive(Debug, Serialize, Clone)]
pub struct RecordingList {
    pub recordings: Vec<RecordingEntry>,
}

impl RecordingState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub async fn list(&self) -> RecordingList {
        let guard = self.inner.lock().await;
        let mut recordings: Vec<RecordingEntry> = guard
            .iter()
            .map(|(id, t)| RecordingEntry {
                channel_id: id.clone(),
                channel_name: t.channel_name.clone(),
                path: t.path.lock().unwrap().to_string_lossy().into_owned(),
            })
            .collect();
        recordings.sort_by(|a, b| a.channel_id.cmp(&b.channel_id));
        RecordingList { recordings }
    }

    /// 指定 channel_id の録画が進行中か。自動録画タスクが「既に録画中
    /// なら start を投げない」判定に使う。
    pub async fn is_recording(&self, channel_id: &str) -> bool {
        self.inner
            .lock()
            .await
            .contains_key(&channel_id.to_ascii_lowercase())
    }

    /// ユーザー操作による停止。`id` 省略時は全停止。止めた数を返す。
    /// 配信が続いている間、自動録画が再開しないように記録する。
    pub async fn stop_by_user(&self, id: Option<&str>) -> usize {
        let ids: Vec<String> = match id {
            Some(id) => vec![id.to_ascii_lowercase()],
            None => self.inner.lock().await.keys().cloned().collect(),
        };
        let mut stopped = 0;
        for id in ids {
            // 止める前に記録する。逆順だと、その隙に自動録画が再開しうる。
            self.held.lock().await.insert(id.clone(), Instant::now());
            if self.stop(&id).await {
                stopped += 1;
            }
        }
        stopped
    }

    /// 手で止めた配信か。
    pub async fn is_held(&self, channel_id: &str) -> bool {
        self.held
            .lock()
            .await
            .contains_key(&channel_id.to_ascii_lowercase())
    }

    /// 手動で録画を始めたら、手で止めた記録を消す。
    pub async fn release_hold(&self, channel_id: &str) {
        self.held
            .lock()
            .await
            .remove(&channel_id.to_ascii_lowercase());
    }

    /// 今見えている配信の一覧で、手で止めた記録を更新する。
    pub async fn refresh_holds(&self, seen: &HashSet<String>) {
        let now = Instant::now();
        self.held.lock().await.retain(|id, last_seen| {
            if seen.contains(id) {
                *last_seen = now;
            }
            now.duration_since(*last_seen) < HOLD_AFTER_GONE
        });
    }

    /// 録画開始。同 channel_id が既に進行中なら 409。最大本数 (config
    /// `max_concurrent`) を超えていたら 429。
    pub async fn start(
        &self,
        state: &AppState,
        channel_id: String,
        channel_name: String,
        tip: Option<String>,
    ) -> Result<RecordingEntry, ApiError> {
        // YP 由来の ID は小文字、PeerCast の getChannels は実装により
        // 大文字で返る。同じ配信を別物として扱わないよう小文字に揃える。
        let channel_id = channel_id.to_ascii_lowercase();
        // クリティカルセクションを短く保つため、必要な設定だけ clone
        // してから RwLock を解放する。
        let (rec_cfg, peercast_host, peercast_port, auth_user, auth_pass, yp_sources) = {
            let cfg = state.cfg.read().await;
            (
                cfg.recording.clone(),
                cfg.peercast.host.clone(),
                cfg.peercast.port,
                cfg.peercast.auth_user.clone(),
                cfg.peercast.auth_pass.clone(),
                cfg.yp.sources.clone(),
            )
        };
        if !rec_cfg.enabled {
            return Err(ApiError {
                status: axum::http::StatusCode::SERVICE_UNAVAILABLE,
                code: "recording_disabled",
                message: "録画機能が無効です。設定 → 録画 で有効にしてください".into(),
            });
        }
        let dir = rec_cfg.dir.trim();
        if dir.is_empty() {
            return Err(ApiError {
                status: axum::http::StatusCode::SERVICE_UNAVAILABLE,
                code: "recording_disabled",
                message: "録画の保存先が未設定です。設定 → 録画 で指定してください".into(),
            });
        }
        let max = if rec_cfg.max_concurrent == 0 {
            DEFAULT_MAX_CONCURRENT
        } else {
            rec_cfg.max_concurrent
        };
        let dir = expand_home(dir);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| ApiError {
                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                code: "recording_dir_create_failed",
                message: format!("録画ディレクトリを作れません ({}): {e}", dir.display()),
            })?;
        let raw_ext = rec_cfg.ext.trim().trim_start_matches('.');
        let ext = if raw_ext.is_empty() { "flv" } else { raw_ext };
        let output = Output {
            dir,
            name: channel_name.clone(),
            ext: ext.to_string(),
        };

        let mut guard = self.inner.lock().await;
        if guard.contains_key(&channel_id) {
            return Err(ApiError {
                status: axum::http::StatusCode::CONFLICT,
                code: "recording_busy",
                message: format!("チャンネル {channel_id} は既に録画中です"),
            });
        }
        if guard.len() as u32 >= max {
            return Err(ApiError {
                status: axum::http::StatusCode::TOO_MANY_REQUESTS,
                code: "recording_limit",
                message: format!(
                    "同時録画の上限 ({max}) に達しています。停止してから再試行してください"
                ),
            });
        }

        // 保存先に書けるかは開始時点で確かめる。以前は接続後にタスク内で
        // 作っていたため、権限不足 (Linux で systemd の User= が書けない
        // マウント先を指定した等) でも「開始成功」を返し、録画中表示が
        // 黙って消えるだけだった。
        let (file, path) = output.create().await.map_err(|e| ApiError {
            status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            code: "recording_file_create_failed",
            message: format!("録画ファイルを作れません ({}): {e}", output.dir.display()),
        })?;

        let source = Source {
            host: peercast_host,
            port: peercast_port,
            channel_id: channel_id.clone(),
            tip,
            auth_user,
            auth_pass,
            yp_sources,
        };
        let shared_path = Arc::new(std::sync::Mutex::new(path.clone()));
        let path_for_task = shared_path.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_task = stop_flag.clone();
        let inner_for_task = Arc::clone(&self.inner);
        let cid_for_task = channel_id.clone();
        let flag_for_cleanup = stop_flag.clone();
        let handle = tokio::spawn(async move {
            if let Err(e) = run_recording(source, output, file, path_for_task, stop_flag_task).await
            {
                eprintln!("recording task failed: {e}");
            }
            // タスク終了時に自分のエントリを片付ける (stop() 経由なら既に
            // 無い)。接続失敗のまま放置すると「録画中」表示が残り続ける。
            let mut g = inner_for_task.lock().await;
            if let Some(t) = g.get(&cid_for_task) {
                if Arc::ptr_eq(&t.stop_flag, &flag_for_cleanup) {
                    g.remove(&cid_for_task);
                }
            }
        });

        let task = RecordingTask {
            path: shared_path,
            channel_name: channel_name.clone(),
            stop_flag,
            handle,
        };
        guard.insert(channel_id.clone(), task);
        Ok(RecordingEntry {
            channel_id,
            channel_name,
            path: path.to_string_lossy().into_owned(),
        })
    }

    /// 特定 channel_id の録画を停止。進行中でなければ no-op。
    ///
    /// graceful shutdown: stop_flag をセットして次チャンク受信境界で
    /// 録画ループが抜けて `file.flush()` してから終了する。fallback
    /// として `abort()` も呼ぶが、これは upstream stream がハングした
    /// 場合の保険 (graceful 抜けが効くケースではほぼ flush 後 abort)。
    pub async fn stop(&self, channel_id: &str) -> bool {
        let mut guard = self.inner.lock().await;
        if let Some(task) = guard.remove(&channel_id.to_ascii_lowercase()) {
            task.stop_flag.store(true, Ordering::SeqCst);
            // graceful 完了を待ってから abort。is_finished() を見て、
            // 既に graceful 終了済みなら abort は no-op。disk I/O 遅延で
            // flush に時間がかかる場合に途中で abort して flush 中断する
            // 事故を防ぐため 1 秒に延長。
            tokio::spawn(abort_after_grace(task));
            true
        } else {
            false
        }
    }
}

/// graceful 停止を 1 秒待ち、まだ動いていれば abort する。abort すると
/// タスク側の後始末が走らないので、空ファイルの削除はここでも行う。
async fn abort_after_grace(mut task: RecordingTask) {
    let grace = std::time::Duration::from_secs(1);
    if tokio::time::timeout(grace, &mut task.handle).await.is_err() {
        task.handle.abort();
        let _ = (&mut task.handle).await;
        let path = task.path.lock().unwrap().clone();
        remove_if_smaller(&path, 1).await;
    }
}

/// `min` バイトに満たない (= 中身が無い) 録画ファイルを消す。
async fn remove_if_smaller(path: &Path, min: u64) {
    if let Ok(meta) = tokio::fs::metadata(path).await {
        if meta.is_file() && meta.len() < min {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
}

/// 先頭の `~/` をホームディレクトリに展開する。シェルを通らないので、
/// 展開しないと `~` という名前のディレクトリが作られてしまう。
fn expand_home(dir: &str) -> PathBuf {
    let rest = if dir == "~" {
        Some("")
    } else {
        dir.strip_prefix("~/")
    };
    match (rest, directories::BaseDirs::new()) {
        (Some(rest), Some(base)) => base.home_dir().join(rest),
        _ => PathBuf::from(dir),
    }
}

/// 録画ファイルの置き場所と名前。
struct Output {
    dir: PathBuf,
    name: String,
    ext: String,
}

impl Output {
    /// 新しい録画ファイルを作る。ファイル名は秒精度なので、停止直後の再開
    /// などで重なりうる。書きかけの前のファイルを潰さないよう、既にあれば
    /// `_2` `_3` ... を付ける。
    async fn create(&self) -> std::io::Result<(tokio::fs::File, PathBuf)> {
        let filename = make_filename(&self.name, &self.ext);
        let base = filename.trim_end_matches(&format!(".{}", self.ext));
        let mut path = self.dir.join(&filename);
        let mut counter = 2;
        loop {
            let opened = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .await;
            match opened {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && counter < 100 => {
                    path = self.dir.join(format!("{base}_{counter}.{}", self.ext));
                    counter += 1;
                }
                other => return other.map(|f| (f, path)),
            }
        }
    }
}

/// 録画する配信と、その繋ぎ先。
struct Source {
    host: String,
    port: u16,
    channel_id: String,
    tip: Option<String>,
    auth_user: Option<String>,
    auth_pass: Option<String>,
    yp_sources: Vec<YpSource>,
}

impl Source {
    /// 視聴 (viewer) と同じ経路でストリームに繋ぐ: まず `/pls/{id}?tip=` を
    /// 取得し、プレイリストが指すストリーム URL に接続する。
    /// `/stream/{id}.{ext}?tip=` の直叩きは PeerCast 実装によってはチャンネル
    /// join が始まらず無応答のままブロックする (実機 QA: 録画のみ が
    /// recordings/ に何も書かずハングした)。
    async fn connect(&self) -> Result<reqwest::Response, String> {
        let pls_url = pst_core::peercast::url::build_pls_url(
            &self.host,
            self.port,
            &self.channel_id,
            self.tip.as_deref(),
        );
        let upstream = pst_core::peercast::client::resolve_stream_url(&pls_url)
            .await
            .map_err(|e| format!("resolve stream url: {e}"))?;
        // 録画は何時間でも続く可能性があるため total timeout の無い
        // STREAM_CLIENT を使う (CLIENT の 5 秒 total timeout を使うと
        // 録画が必ず 5 秒で切断される)。接続 (ヘッダ受信) までは
        // タイムアウトを張り、チャンネルに繋がらないまま「録画中」で
        // ハングし続けるのを防ぐ。
        let mut req = STREAM_CLIENT.get(&upstream);
        if let (Some(u), Some(p)) = (self.auth_user.as_deref(), self.auth_pass.as_deref()) {
            if !u.is_empty() {
                req = req.basic_auth(u, Some(p));
            }
        }
        let resp = tokio::time::timeout(Duration::from_secs(45), req.send())
            .await
            .map_err(|_| "upstream connect timed out (45s)".to_string())?
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("upstream returned {}", resp.status()));
        }
        Ok(resp)
    }

    /// tip を知らなければ YP から補う。PeerCast で切断されたチャンネルは
    /// リレー情報ごと消えるので、tip 無しでは繋ぎ直せないことがある。
    async fn fill_tip(&mut self) {
        if self.tip.is_some() {
            return;
        }
        self.tip = fetch_indexes(&self.yp_sources)
            .await
            .entries
            .into_iter()
            .find(|e| e.id.eq_ignore_ascii_case(&self.channel_id) && !e.tip.is_empty())
            .map(|e| e.tip);
    }
}

/// 1 回の接続の終わり方。
enum SessionEnd {
    /// 停止操作。
    Stopped,
    /// 上流が切れた。`received` は受信できていた時間 (None = 受信なし)。
    Lost {
        received: Option<Duration>,
        reason: String,
    },
}

/// 停止されるか、配信が終わるまで録画する。上流が切れたら繋ぎ直して新しい
/// ファイルに続ける。`Err` は続けられない失敗 (一度も受信できなかった /
/// ディスクに書けない)。
///
/// `stop_flag` が外部から true にされたら、次のチャンク境界で抜けて
/// `file.flush()` してから戻る (graceful shutdown)。これで FLV/MKV
/// の writer buffer が確実に flush され、途中切断によるファイル末尾
/// 欠損を最小化する。
async fn run_recording(
    mut source: Source,
    output: Output,
    file: tokio::fs::File,
    path: Arc<std::sync::Mutex<PathBuf>>,
    stop_flag: Arc<AtomicBool>,
) -> Result<(), String> {
    let mut file = Some(file);
    let mut last_good: Option<Instant> = None;
    let mut attempt = 0;
    loop {
        let resumed = last_good.is_some();
        let end = record_session(&source, &output, &mut file, &path, &stop_flag).await;
        // ファイルを閉じてから中身を確かめる。次の接続では、データが届いて
        // から新しいファイルを作る。
        if file.take().is_some() {
            let min = if resumed { MIN_RESUMED_BYTES } else { 1 };
            let current = path.lock().unwrap().clone();
            remove_if_smaller(&current, min).await;
        }
        let (received, reason) = match end? {
            SessionEnd::Stopped => return Ok(()),
            SessionEnd::Lost { received, reason } => (received, reason),
        };
        if received.is_some_and(|d| !resumed || d >= MIN_RESUMED) {
            last_good = Some(Instant::now());
            attempt = 0;
        }
        let Some(good_at) = last_good else {
            return Err(reason);
        };
        if good_at.elapsed() >= GIVE_UP_AFTER {
            tracing::info!("recording finished: id={} ({reason})", source.channel_id);
            return Ok(());
        }
        let delay = RETRY_DELAYS[attempt.min(RETRY_DELAYS.len() - 1)];
        attempt += 1;
        tracing::warn!(
            "recording interrupted: id={} ({reason}), reconnecting in {delay}s",
            source.channel_id
        );
        tokio::time::sleep(Duration::from_secs(delay)).await;
        if stop_flag.load(Ordering::SeqCst) {
            return Ok(());
        }
        source.fill_tip().await;
    }
}

/// 1 回ぶんの接続を、切れるか停止されるまで書き出す。`Err` はディスクの失敗。
async fn record_session(
    source: &Source,
    output: &Output,
    file: &mut Option<tokio::fs::File>,
    path: &std::sync::Mutex<PathBuf>,
    stop_flag: &AtomicBool,
) -> Result<SessionEnd, String> {
    let resp = match source.connect().await {
        Ok(r) => r,
        Err(reason) => {
            return Ok(SessionEnd::Lost {
                received: None,
                reason,
            })
        }
    };
    let mut stream = resp.bytes_stream();
    let mut first: Option<Instant> = None;
    let mut last = Instant::now();
    let reason = loop {
        let chunk = match tokio::time::timeout(STALL_TIMEOUT, stream.next()).await {
            Err(_) => break "no data from upstream".to_string(),
            Ok(None) => break "upstream closed".to_string(),
            Ok(Some(Err(e))) => break e.to_string(),
            Ok(Some(Ok(bytes))) => bytes,
        };
        if stop_flag.load(Ordering::SeqCst) {
            break String::new();
        }
        if file.is_none() {
            let (f, p) = output.create().await.map_err(|e| e.to_string())?;
            *path.lock().unwrap() = p;
            *file = Some(f);
        }
        if let Some(f) = file.as_mut() {
            f.write_all(&chunk).await.map_err(|e| e.to_string())?;
        }
        last = Instant::now();
        first.get_or_insert(last);
    };
    if let Some(f) = file.as_mut() {
        f.flush().await.map_err(|e| e.to_string())?;
    }
    if stop_flag.load(Ordering::SeqCst) {
        return Ok(SessionEnd::Stopped);
    }
    Ok(SessionEnd::Lost {
        received: first.map(|t| last - t),
        reason,
    })
}

#[cfg(test)]
mod tests {
    use super::expand_home;
    use std::path::PathBuf;

    #[test]
    fn expands_only_leading_home() {
        let home = directories::BaseDirs::new()
            .unwrap()
            .home_dir()
            .to_path_buf();
        assert_eq!(expand_home("~/rec"), home.join("rec"));
        assert_eq!(expand_home("~"), home);
        assert_eq!(
            expand_home("/mnt/hdd/~/rec"),
            PathBuf::from("/mnt/hdd/~/rec")
        );
        assert_eq!(expand_home("~other/rec"), PathBuf::from("~other/rec"));
    }
}
