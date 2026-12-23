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
//! * stop は `JoinHandle::abort()` で即時切る。FLV/MKV は途中で切れても
//!   多くのプレイヤーで再生可能。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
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
    pub path: PathBuf,
    pub channel_name: String,
    /// graceful 停止用フラグ。stop() で true にセットすると、録画ループは
    /// 次のチャンク境界で抜けて file.flush() してから終了する。
    pub stop_flag: Arc<std::sync::atomic::AtomicBool>,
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
                path: t.path.to_string_lossy().into_owned(),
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
        let (rec_cfg, peercast_host, peercast_port, auth_user, auth_pass) = {
            let cfg = state.cfg.read().await;
            (
                cfg.recording.clone(),
                cfg.peercast.host.clone(),
                cfg.peercast.port,
                cfg.peercast.auth_user.clone(),
                cfg.peercast.auth_pass.clone(),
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
        let filename = make_filename(&channel_name, ext);
        // 同じファイル名のパスが既に存在する場合は `_2` `_3` ... を
        // 付けて衝突回避。stop()→start() を 500ms 以内に同 channel_id で
        // 連打した時、graceful shutdown 中の旧録画がまだ flush 中で
        // ファイル inode が生きているため、新規 File::create で truncate
        // すると旧データが消える。秒精度のタイムスタンプだと衝突しやすい
        // のでファイル単位で uniqueness を保証する。
        let path = {
            let mut p = dir.join(&filename);
            let mut counter = 2;
            while p.exists() && counter < 100 {
                let base = filename.trim_end_matches(&format!(".{ext}"));
                p = dir.join(format!("{base}_{counter}.{ext}"));
                counter += 1;
            }
            p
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
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await
            .map_err(|e| ApiError {
                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                code: "recording_file_create_failed",
                message: format!("録画ファイルを作れません ({}): {e}", path.display()),
            })?;

        // 視聴 (viewer) と同じ経路でストリーム URL を得る: まず
        // `/pls/{id}?tip=` を取得し、プレイリストが指すストリーム URL に
        // 接続する。`/stream/{id}.{ext}?tip=` の直叩きは PeerCast 実装に
        // よっては チャンネル join が始まらず無応答のままブロックする
        // (実機 QA: 録画のみ が recordings/ に何も書かずハングした)。
        let pls_url = pst_core::peercast::url::build_pls_url(
            &peercast_host,
            peercast_port,
            &channel_id,
            tip.as_deref(),
        );
        let path_for_task = path.clone();
        let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag_task = stop_flag.clone();
        let inner_for_task = Arc::clone(&self.inner);
        let cid_for_task = channel_id.clone();
        let flag_for_cleanup = stop_flag.clone();
        let handle = tokio::spawn(async move {
            if let Err(e) = run_recording(pls_url, file, auth_user, auth_pass, stop_flag_task).await
            {
                eprintln!("recording task failed: {e}");
            }
            remove_if_empty(&path_for_task).await;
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
            path: path.clone(),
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
            task.stop_flag
                .store(true, std::sync::atomic::Ordering::SeqCst);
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
        remove_if_empty(&task.path).await;
    }
}

/// 1 バイトも書けなかった録画 (配信に繋がらなかった等) のファイルを消す。
async fn remove_if_empty(path: &Path) {
    if let Ok(meta) = tokio::fs::metadata(path).await {
        if meta.is_file() && meta.len() == 0 {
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

/// PeerCast の生 stream を 1 本受けて開いた `file` に書き出す。エラーは
/// 呼び出し側で `eprintln!` される (録画タスクは abort/終了するだけ)。
///
/// `stop_flag` が外部から true にされたら、次のチャンク境界で抜けて
/// `file.flush()` してから戻る (graceful shutdown)。これで FLV/MKV
/// の writer buffer が確実に flush され、途中切断によるファイル末尾
/// 欠損を最小化する。
async fn run_recording(
    pls_url: String,
    mut file: tokio::fs::File,
    auth_user: Option<String>,
    auth_pass: Option<String>,
    stop_flag: Arc<std::sync::atomic::AtomicBool>,
) -> Result<(), String> {
    // プレイリスト経由でストリーム URL を解決する (視聴と同じ join 経路)。
    let upstream = pst_core::peercast::client::resolve_stream_url(&pls_url)
        .await
        .map_err(|e| format!("resolve stream url: {e}"))?;
    // 録画は何時間でも続く可能性があるため total timeout の無い
    // STREAM_CLIENT を使う (CLIENT の 5 秒 total timeout を使うと
    // 録画が必ず 5 秒で切断される)。接続 (ヘッダ受信) までは
    // タイムアウトを張り、チャンネルに繋がらないまま「録画中」で
    // ハングし続けるのを防ぐ。
    let mut req = STREAM_CLIENT.get(&upstream);
    if let (Some(u), Some(p)) = (auth_user.as_deref(), auth_pass.as_deref()) {
        if !u.is_empty() {
            req = req.basic_auth(u, Some(p));
        }
    }
    let resp = tokio::time::timeout(std::time::Duration::from_secs(45), req.send())
        .await
        .map_err(|_| "upstream connect timed out (45s)".to_string())?
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("upstream returned {}", resp.status()));
    }
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        let bytes = chunk.map_err(|e| e.to_string())?;
        file.write_all(&bytes).await.map_err(|e| e.to_string())?;
    }
    file.flush().await.map_err(|e| e.to_string())?;
    Ok(())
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
