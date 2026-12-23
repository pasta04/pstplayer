//! 自動配信録画タスク。
//!
//! 設計 (docs/decisions/0006-auto-record-and-multiview.md):
//! * 登録 YP (`[[yp.sources]]`) と `getChannels` を
//!   `recording.auto_poll_interval_sec` (既定 60) 秒間隔で polling。YP に
//!   載っていれば、誰も視聴・リレーしていない配信でも対象にする
//! * 各チャンネルを `favorites.rules` で評価し、最初にマッチしたルール
//!   が `auto_record = true` なら録画を開始する
//! * ユーザーが手で止めた配信は、一覧から消えるまで自動では再開しない
//!   (RecordingState::is_held)
//! * 既に録画中のチャンネルは再開しない (RecordingState 側で 409 で
//!   弾かれるが、こちらでも early-return することで余計なログを出さない)
//! * 1 周期で見えていた配信が次周期で消えたら、`recording.auto_stop_grace_sec`
//!   (既定 30) 秒の grace を入れて停止する。短時間の瞬断で録画が分割
//!   されないようにするため
//! * `[recording] enabled = false` の時は polling を回さない (CPU 浪費
//!   防止)。runtime に true へ変えられた場合は次回の起動まで反映されない
//!   が、許容範囲 (Web UI から自動録画 ON / OFF を頻繁に切り替える運用
//!   は想定していない)
//!
//! 過剰な防衛は入れない:
//! * YP / `get_channels` の片方が失敗しても、取れた方だけで開始判定する。
//!   停止判定は `get_channels` が成功した周期だけ行う (録画中の配信は必ず
//!   ローカル PeerCast がリレーしているので、YP の障害では止めない)
//! * grace 中に再度見えたら停止予定をキャンセル (HashMap から消す)

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use pst_core::favorites::{first_match, FavoriteAction, FavoriteRule, MatchTarget};
use pst_core::peercast::{jsonrpc::get_channels, yp::fetch_indexes};

use crate::state::AppState;

const DEFAULT_POLL_INTERVAL_SEC: u64 = 60;
const DEFAULT_STOP_GRACE_SEC: u64 = 30;

/// `pst-server` 起動時に 1 度だけ呼ぶ。tokio task を生やして JoinHandle を
/// 返す (in-process 埋め込み時に host から abort できるように)。返り値を
/// 無視すれば従来どおり detach されてタスクは生き続ける。
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        run(state).await;
    })
}

async fn run(state: AppState) {
    // channel_id -> 「消えてから止めるまでの deadline」。grace 中の
    // チャンネルだけが入る。再度現れたら remove して停止をキャンセル。
    let mut pending_stops: HashMap<String, Instant> = HashMap::new();

    loop {
        // 各周期で設定を読み直す (PUT /api/config で書き換えられた時に
        // 次周期から反映される)。
        let (enabled, interval, grace, rules, yp_sources) = {
            let cfg = state.cfg.read().await;
            (
                cfg.recording.enabled,
                interval_or_default(cfg.recording.auto_poll_interval_sec),
                grace_or_default(cfg.recording.auto_stop_grace_sec),
                cfg.favorites.rules.clone(),
                cfg.yp.sources.clone(),
            )
        };

        if !enabled {
            // 録画機能 OFF のうちは polling を回す意味がない。
            tokio::time::sleep(interval).await;
            continue;
        }

        let has_auto_rule = rules.iter().any(|r| r.auto_record);
        if !has_auto_rule {
            // auto_record=true のルールが 1 つも無いなら polling 不要。
            tokio::time::sleep(interval).await;
            continue;
        }

        let endpoint = state.endpoint().await;
        let (yp, relayed) = tokio::join!(fetch_indexes(&yp_sources), get_channels(&endpoint));
        for f in &yp.failures {
            tracing::warn!("auto-record: YP {} fetch failed: {}", f.source, f.error);
        }

        // 両方に載っている配信は YP 側で判定する (ハブの表示と同じ情報で
        // 評価され、上流に繋ぐための tip も手に入る)。
        let mut seen: HashSet<String> = HashSet::new();
        let mut targets: Vec<Target> = Vec::new();
        for e in &yp.entries {
            if is_real_id(&e.id) && seen.insert(e.id.to_ascii_lowercase()) && wants(&rules, e) {
                targets.push(Target::new(&e.id, &e.name, Some(&e.tip)));
            }
        }
        match &relayed {
            Ok(channels) => {
                for ch in channels {
                    if is_real_id(&ch.channel_id)
                        && seen.insert(ch.channel_id.to_ascii_lowercase())
                        && wants(&rules, &ch.info)
                    {
                        // 既にリレー中なので tip は不要。
                        targets.push(Target::new(&ch.channel_id, &ch.info.name, None));
                    }
                }
            }
            Err(e) => tracing::warn!("auto-record: get_channels failed: {e}"),
        }
        state.recording.refresh_holds(&seen).await;

        for t in targets {
            // 録画中なら何もしない (毎周期 409 が出るのを避ける)。
            if state.recording.is_recording(&t.id).await || state.recording.is_held(&t.id).await {
                continue;
            }
            match state
                .recording
                .start(&state, t.id.clone(), t.name.clone(), t.tip)
                .await
            {
                Ok(entry) => tracing::info!(
                    "auto-record started: id={} name={} path={}",
                    entry.channel_id,
                    entry.channel_name,
                    entry.path
                ),
                Err(e) => tracing::warn!(
                    "auto-record start failed: id={} name={} code={} msg={}",
                    t.id,
                    t.name,
                    e.code,
                    e.message
                ),
            }
        }

        if relayed.is_ok() {
            // grace 中だったチャンネルが復活したら停止予定を取消。
            pending_stops.retain(|id, _| !seen.contains(id));

            // 録画中だが今周期に見えなかったチャンネルに停止予定を
            // 立てる。既に予定済みのものはそのまま放置。
            let now = Instant::now();
            for entry in state.recording.list().await.recordings {
                if !seen.contains(&entry.channel_id) {
                    pending_stops
                        .entry(entry.channel_id)
                        .or_insert_with(|| now + grace);
                }
            }

            // grace 切れの停止を実行。
            let expired: Vec<String> = pending_stops
                .iter()
                .filter(|(_, deadline)| now >= **deadline)
                .map(|(id, _)| id.clone())
                .collect();
            for id in expired {
                pending_stops.remove(&id);
                if state.recording.stop(&id).await {
                    tracing::info!("auto-record stopped (gone): id={id}");
                }
            }
        }

        tokio::time::sleep(interval).await;
    }
}

/// 自動録画を始める配信。
struct Target {
    id: String,
    name: String,
    tip: Option<String>,
}

impl Target {
    fn new(id: &str, name: &str, tip: Option<&str>) -> Self {
        let name = if name.is_empty() { id } else { name };
        Self {
            id: id.to_string(),
            name: name.to_string(),
            tip: tip.filter(|t| !t.is_empty()).map(str::to_string),
        }
    }
}

/// YP の通知・お知らせ行 (id が空 / 全ゼロ) ではない、実在の配信か。
fn is_real_id(id: &str) -> bool {
    id.chars().any(|c| c != '0')
}

/// 最初にマッチしたルールが自動録画を求めているか。Block / Ignore が先に
/// マッチしたら、下に auto_record のルールがあっても録画しない。
fn wants<T: MatchTarget>(rules: &[FavoriteRule], t: &T) -> bool {
    first_match(rules, t).is_some_and(|r| r.action == FavoriteAction::Show && r.auto_record)
}

fn interval_or_default(v: u64) -> Duration {
    if v == 0 {
        Duration::from_secs(DEFAULT_POLL_INTERVAL_SEC)
    } else {
        Duration::from_secs(v)
    }
}

fn grace_or_default(v: u64) -> Duration {
    if v == 0 {
        Duration::from_secs(DEFAULT_STOP_GRACE_SEC)
    } else {
        Duration::from_secs(v)
    }
}
