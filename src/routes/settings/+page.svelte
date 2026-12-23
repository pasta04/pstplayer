<script lang="ts">
	import { onDestroy, onMount } from 'svelte';
	import { emit, listen, type UnlistenFn } from '@tauri-apps/api/event';
	import {
		CommandError,
		configFilePath,
		getConfig,
		getServerConfigRaw,
		isTauri,
		pushRecentHost,
		putServerConfigRaw,
		recordingTargetDir,
		setConfig,
		snapshotTargetDir,
		type Config,
		type FavoriteRule,
		type HubClickAction,
		type YpSource,
	} from '$lib/api';
	import { applyTheme, getTheme, setTheme, type Theme } from '$lib/theme';
	import {
		HOTKEY_DEFS,
		bindingFromEvent,
		closeWindow,
		detectConflicts,
		type HotkeyDef,
	} from '$lib/shortcuts';

	let cfg = $state<Config | null>(null);
	// ブラウザ (pst-server 配信) では Tauri 専用の機能 (トレイ / BBS /
	// プレイヤー / ショートカット、ウィンドウ操作、イベント連携) を隠し、
	// 保存は pst-server の PUT /api/config に向ける。
	const browserMode = !isTauri();
	let tab = $state<
		'general' | 'peercast' | 'yp' | 'bbs' | 'player' | 'recording' | 'favorites' | 'hotkeys'
	>('general');
	let saving = $state(false);

	// ── ホットキー編集状態 ──────────────────────────────────────
	// 編集中のキャプチャ対象 (action id)。null なら待機中ではない。
	let capturingId = $state<string | null>(null);

	function currentBinding(def: HotkeyDef): string {
		if (!cfg) return def.defaultBinding;
		const hk = (cfg.hotkeys ?? {}) as Record<string, string>;
		return hk[def.id] ?? def.defaultBinding;
	}

	function setBinding(id: string, binding: string) {
		if (!cfg) return;
		const hk = { ...((cfg.hotkeys ?? {}) as Record<string, string>) };
		hk[id] = binding;
		cfg.hotkeys = hk;
	}

	function resetBinding(id: string) {
		if (!cfg) return;
		const hk = { ...((cfg.hotkeys ?? {}) as Record<string, string>) };
		delete hk[id];
		cfg.hotkeys = hk;
	}

	function disableBinding(id: string) {
		// 空文字列を入れて「割当無し」として記録。
		setBinding(id, '');
	}

	function startCapture(id: string) {
		capturingId = id;
	}

	function onCaptureKey(e: KeyboardEvent) {
		if (!capturingId) return;
		// Esc でキャプチャをキャンセル。
		if (e.key === 'Escape') {
			e.preventDefault();
			capturingId = null;
			return;
		}
		const s = bindingFromEvent(e);
		if (!s) return; // 単独 Modifier だけは無視
		e.preventDefault();
		setBinding(capturingId, s);
		capturingId = null;
	}

	const conflicts = $derived.by(() => {
		if (!cfg) return {} as Record<string, string[]>;
		const hk: Record<string, string> = {};
		const stored = (cfg.hotkeys ?? {}) as Record<string, string>;
		for (const def of HOTKEY_DEFS) hk[def.id] = stored[def.id] ?? def.defaultBinding;
		return detectConflicts(hk);
	});
	let message = $state<string | null>(null);
	let configPath = $state<string>('');
	let theme = $state<Theme>('system');
	let snapshotPreview = $state<string>('');
	let recordingPreview = $state<string>('');

	let addFavoriteUnlisten: UnlistenFn | null = null;
	/// ハブからの add/append イベントは ack まで再送されるため、適用済み
	/// token を覚えて二重適用を防ぐ。
	const processedFavoriteTokens = new Set<string>();
	let appendFavoriteUnlisten: UnlistenFn | null = null;

	onMount(async () => {
		applyTheme(getTheme()); // settings window also reflects the chosen theme
		theme = getTheme();
		try {
			cfg = await getConfig();
			configPath = await configFilePath();
			if (!browserMode) {
				snapshotPreview = await snapshotTargetDir();
				recordingPreview = await recordingTargetDir();
			}
		} catch (e) {
			message = errMsg(e);
		}
		// Tauri イベント連携 (ハブからのお気に入り追加) はブラウザでは無い。
		if (browserMode) return;
		// ハブ側「お気に入りに追加」からの prefill: 新規ルールを追加して
		// お気に入りタブに切り替える。ハブは ack を受け取るまで同じ token で
		// 再送する (設定ウィンドウ新規作成時、この listen 登録前の emit は
		// 消えるため)。token で重複適用を防ぎ、受理したら ack を返す。
		addFavoriteUnlisten = await listen<{ channelName: string; token?: string }>(
			'settings:add-favorite',
			(ev) => {
				if (!cfg) return;
				const token = ev.payload?.token ?? '';
				if (token && processedFavoriteTokens.has(token)) return;
				if (token) processedFavoriteTokens.add(token);
				const rule = emptyRule();
				rule.name = ev.payload?.channelName ?? '';
				rule.pattern = ev.payload?.channelName ?? '';
				ensureFavorites().push(rule);
				cfg = { ...cfg };
				tab = 'favorites';
				message = `「${rule.name}」を新しいお気に入りルールとして追加しました (保存ボタンで確定)`;
				if (token) void emit('settings:add-favorite:ack', { token });
			},
		);

		// ハブ側「お気に入りに追加 → 既存ルール」からの追記。対象ルールの
		// channel_name 末尾に `|チャンネル名` を足し、お気に入りタブへ切替える。
		appendFavoriteUnlisten = await listen<{
			index: number;
			name: string;
			channelName: string;
			token?: string;
		}>('settings:append-favorite', (ev) => {
			const p = ev.payload;
			if (!cfg || !p?.channelName) return;
			const token = p.token ?? '';
			if (token && processedFavoriteTokens.has(token)) return;
			if (token) processedFavoriteTokens.add(token);
			const rules = ensureFavorites();
			// index を優先し、ズレていれば name で照合 (どちらも同じ config 由来)。
			let rule: FavoriteRule | undefined = rules[p.index];
			if (!rule || (p.name && rule.name !== p.name)) {
				rule = rules.find((r) => r.name === p.name);
			}
			if (rule) {
				// 新形式 (pattern) を優先。旧形式のままのルールは旧フィールドへ追記。
				if (rule.pattern?.trim() || !rule.channel_name?.trim()) {
					rule.pattern = rule.pattern?.trim() ? `${rule.pattern}|${p.channelName}` : p.channelName;
					rule.match_name = true;
				} else {
					rule.channel_name = `${rule.channel_name}|${p.channelName}`;
				}
				message = `「${rule.name || '(無名)'}」に「${p.channelName}」を追加しました (保存ボタンで確定)`;
			} else {
				// 対象が見つからない場合は新規ルールとしてフォールバック。
				const r = emptyRule();
				r.name = p.channelName;
				r.pattern = p.channelName;
				rules.push(r);
				message = '対象ルールが見つからなかったため新規ルールとして追加しました (保存ボタンで確定)';
			}
			cfg = { ...cfg };
			tab = 'favorites';
			if (token) void emit('settings:append-favorite:ack', { token });
		});
	});

	onDestroy(() => {
		addFavoriteUnlisten?.();
		appendFavoriteUnlisten?.();
	});

	async function refreshSnapshotPreview() {
		try {
			snapshotPreview = await snapshotTargetDir();
		} catch {
			/* ignore */
		}
	}

	async function refreshRecordingPreview() {
		try {
			recordingPreview = await recordingTargetDir();
		} catch {
			/* ignore */
		}
	}

	function onThemeChange(e: Event) {
		const v = (e.target as HTMLSelectElement).value as Theme;
		theme = v;
		setTheme(v);
	}

	/// pst-core の MAX_BUFFER_SEC と揃える。
	const MAX_BUFFER_SEC = 60;
	function clampBufferSec(v: unknown): number {
		const n = Math.round(Number(v));
		if (!Number.isFinite(n) || n < 0) return 0;
		return Math.min(n, MAX_BUFFER_SEC);
	}

	/// 同時録画の上限 (0 = 既定)。空欄や小数はサーバの u32 に入らない。
	function clampMaxConcurrent(v: unknown): number {
		const n = Math.round(Number(v));
		if (!Number.isFinite(n) || n < 0) return 0;
		return Math.min(n, 64);
	}

	async function save() {
		if (!cfg) return;
		if (browserMode && cfg.recording?.enabled && !cfg.recording.dir.trim()) {
			tab = 'recording';
			message = '録画を有効にするには保存先を指定してください。';
			return;
		}
		saving = true;
		message = null;
		try {
			if (browserMode) {
				// pst-server の生 config を取得し、この画面で編集できる
				// セクションだけ差し替えて PUT する (server/log 等の未編集
				// セクションや項目を消さないため)。
				const raw = await getServerConfigRaw();
				const rawPeercast = (raw.peercast as Record<string, unknown> | null) ?? {};
				raw.peercast = {
					...rawPeercast,
					host: cfg.peercast.host,
					port: cfg.peercast.port,
					auth_user: cfg.peercast.authUser || null,
					auth_pass: cfg.peercast.authPass || null,
				};
				raw.yp = cfg.yp;
				raw.favorites = cfg.favorites;
				raw.bbs = {
					...((raw.bbs as Record<string, unknown> | null) ?? {}),
					default_name: cfg.bbs.defaultName,
					default_mail: cfg.bbs.defaultMail,
				};
				raw.player = {
					...((raw.player as Record<string, unknown> | null) ?? {}),
					buffer_sec: clampBufferSec(cfg.player.buffer_sec),
				};
				if (cfg.recording) {
					raw.recording = {
						...((raw.recording as Record<string, unknown> | null) ?? {}),
						enabled: cfg.recording.enabled,
						dir: cfg.recording.dir.trim(),
						ext: cfg.recording.ext.trim(),
						max_concurrent: clampMaxConcurrent(cfg.recording.max_concurrent),
					};
				}
				await putServerConfigRaw(raw);
				message = '保存しました (pst-server の設定ファイルに反映)。';
				return;
			}
			cfg.player.buffer_sec = clampBufferSec(cfg.player.buffer_sec);
			await setConfig(cfg);
			// MRU: 直前に入力された host:port を最近使ったホストに push。
			// (host=空 / port 不正は backend 側で no-op)
			if (cfg.peercast.host) {
				await pushRecentHost(cfg.peercast.host, cfg.peercast.port).catch(() => undefined);
				cfg = await getConfig();
			}
			await emit('config:saved');
			// 保存に成功したら設定ウィンドウを閉じる (実機 QA 要望)。閉じられ
			// ない環境では従来どおり成功メッセージにフォールバックする。
			try {
				await closeWindow();
			} catch {
				message = '保存しました。';
			}
		} catch (e) {
			message = errMsg(e);
		} finally {
			saving = false;
		}
	}

	// ── お気に入りルール ────────────────────────────────────────
	const emptyRule = (): FavoriteRule => ({
		name: '',
		pattern: '',
		match_name: true,
		match_genre: false,
		match_desc: false,
		match_comment: false,
		channel_name: '',
		genre: '',
		desc: '',
		comment: '',
		pin_top: false,
		auto_record: false,
		color: '',
		background: '',
		text_color: '',
		action: 'show',
	});

	function ensureFavorites(): FavoriteRule[] {
		if (!cfg) return [];
		if (!cfg.favorites) cfg.favorites = { rules: [] };
		if (!cfg.favorites.rules) cfg.favorites.rules = [];
		return cfg.favorites.rules;
	}

	function addRule() {
		ensureFavorites().push(emptyRule());
		cfg = { ...cfg! };
	}

	function deleteRule(i: number) {
		const rules = ensureFavorites();
		rules.splice(i, 1);
		cfg = { ...cfg! };
	}

	function moveRule(i: number, dir: -1 | 1) {
		const rules = ensureFavorites();
		const j = i + dir;
		if (j < 0 || j >= rules.length) return;
		[rules[i], rules[j]] = [rules[j], rules[i]];
		cfg = { ...cfg! };
	}

	// ── YP sources ────────────────────────────────────────────────
	const emptyYpSource = (): YpSource => ({
		name: '',
		url: '',
		namespace: '',
		show_tab: true,
		show_in_all: true,
		text_color: '',
		background: '',
	});

	function ensureYpSources(): YpSource[] {
		if (!cfg) return [];
		if (!cfg.yp) cfg.yp = { sources: [] };
		if (!cfg.yp.sources) cfg.yp.sources = [];
		return cfg.yp.sources;
	}

	function addYpSource() {
		ensureYpSources().push(emptyYpSource());
		cfg = { ...cfg! };
	}

	function deleteYpSource(i: number) {
		const list = ensureYpSources();
		list.splice(i, 1);
		cfg = { ...cfg! };
	}

	function moveYpSource(i: number, dir: -1 | 1) {
		const list = ensureYpSources();
		const j = i + dir;
		if (j < 0 || j >= list.length) return;
		[list[i], list[j]] = [list[j], list[i]];
		cfg = { ...cfg! };
	}

	function setHubRefreshSec(v: number) {
		if (!cfg) return;
		if (!Number.isFinite(v) || v < 0) v = 0;
		cfg.hub = { ...(cfg.hub ?? defaultHubCfg()), refresh_sec: v };
	}

	function setHubWatchingPollSec(v: number) {
		if (!cfg) return;
		if (!Number.isFinite(v) || v < 0) v = 0;
		cfg.hub = {
			...(cfg.hub ?? defaultHubCfg()),
			watching_poll_sec: v,
		};
	}

	function setHubDoubleClick(v: string) {
		if (!cfg) return;
		cfg.hub = {
			...(cfg.hub ?? defaultHubCfg()),
			double_click: v as HubClickAction,
		};
	}

	function setHubMiddleClick(v: string) {
		if (!cfg) return;
		cfg.hub = {
			...(cfg.hub ?? defaultHubCfg()),
			middle_click: v as HubClickAction,
		};
	}

	function defaultHubCfg() {
		return {
			refresh_sec: 60,
			watching_poll_sec: 5,
			double_click: 'watch',
			middle_click: 'open_bbs',
			pst_server_url: '',
		} as const;
	}

	function setPstServerUrl(v: string) {
		if (!cfg) return;
		cfg.hub = { ...(cfg.hub ?? defaultHubCfg()), pst_server_url: v };
	}

	function applyRecentHost(entry: string) {
		if (!cfg) return;
		// entry は "host:port" 形式。IPv6 は host:port 表記が曖昧なので
		// 最後の : で分割する。
		const idx = entry.lastIndexOf(':');
		if (idx < 0) return;
		const host = entry.slice(0, idx);
		const port = Number(entry.slice(idx + 1));
		if (!host || !Number.isFinite(port) || port < 1 || port > 65535) return;
		cfg.peercast.host = host;
		cfg.peercast.port = port;
	}

	function errMsg(e: unknown): string {
		if (e instanceof CommandError) return `${e.code}: ${e.message}`;
		return String(e);
	}
</script>

<svelte:head>
	<title>PSTPlayer · 設定</title>
</svelte:head>

<svelte:window onkeydown={onCaptureKey} />

<main>
	{#if cfg}
		<nav>
			<button class:active={tab === 'general'} onclick={() => (tab = 'general')}>一般</button>
			<button class:active={tab === 'peercast'} onclick={() => (tab = 'peercast')}>PeerCast</button>
			<button class:active={tab === 'yp'} onclick={() => (tab = 'yp')}>YP</button>
			<button class:active={tab === 'bbs'} onclick={() => (tab = 'bbs')}>BBS</button>
			<button class:active={tab === 'player'} onclick={() => (tab = 'player')}>プレイヤー</button>
			{#if cfg.recording}
				<button class:active={tab === 'recording'} onclick={() => (tab = 'recording')}>録画</button>
			{/if}
			<button class:active={tab === 'favorites'} onclick={() => (tab = 'favorites')}>
				お気に入り
			</button>
			{#if !browserMode}
				<button class:active={tab === 'hotkeys'} onclick={() => (tab = 'hotkeys')}>
					ショートカット
				</button>
			{/if}
		</nav>

		<section class="tab">
			{#if tab === 'general'}
				<label>
					テーマ
					<select bind:value={theme} onchange={onThemeChange}>
						<option value="system">システムに合わせる</option>
						<option value="dark">ダーク</option>
						<option value="light">ライト</option>
					</select>
				</label>
				<p class="hint small muted">テーマは即時反映、ブラウザ localStorage に保存されます。</p>
				<p class="hint">設定ファイル (TOML):</p>
				<code class="path">{configPath}</code>
				<p class="hint small">直接編集も可能です。</p>
				{#if cfg.window && !browserMode}
					<label class="check">
						<input type="checkbox" bind:checked={cfg.window.minimize_to_tray} />
						最小化時にタスクトレイへ格納する (既定: タスクバー)
					</label>
					<p class="hint small muted">
						変更は次回起動から反映されます。タスクトレイのアイコンから復帰できます。
					</p>
				{/if}
			{:else if tab === 'peercast'}
				<label>
					ホスト
					<input type="text" bind:value={cfg.peercast.host} placeholder="localhost" />
				</label>
				<label>
					ポート
					<input type="number" min="1" max="65535" bind:value={cfg.peercast.port} />
				</label>
				<fieldset>
					<legend>Basic 認証 (リモート時のみ)</legend>
					<label>
						ユーザー
						<input type="text" bind:value={cfg.peercast.authUser} />
					</label>
					<label>
						パスワード
						<input type="password" bind:value={cfg.peercast.authPass} />
					</label>
				</fieldset>
				<label>
					接続タイムアウト (秒)
					<input type="number" min="1" max="60" bind:value={cfg.peercast.timeoutSec} />
				</label>
				<label>
					YP index.txt URL
					<input
						type="url"
						bind:value={cfg.peercast.ypUrl}
						placeholder="http://yp.example.invalid/index.txt"
					/>
				</label>
				<p class="hint small muted">
					YP (Yellow Page) チャンネル一覧の取得先。空にすると YP 機能は無効です。
				</p>
				{#if cfg.peercast.recentHosts && cfg.peercast.recentHosts.length > 0}
					<fieldset>
						<legend>最近使ったホスト</legend>
						<ul class="recent-hosts">
							{#each cfg.peercast.recentHosts as entry (entry)}
								<li>
									<button
										type="button"
										class="recent-host"
										onclick={() => applyRecentHost(entry)}
										title="このホストに切り替え (保存して反映)"
									>
										{entry}
									</button>
								</li>
							{/each}
						</ul>
						<p class="hint small muted">
							クリックで上記のホスト / ポート欄に反映されます。保存ボタンで確定。
						</p>
					</fieldset>
				{/if}
			{:else if tab === 'yp'}
				<p class="hint small muted">
					ハブ画面で表示する YP の登録一覧。複数登録できます。同じチャンネルが 複数の YP
					に出てきた場合は <strong>上にある YP</strong>
					のものを採用します (= 上ほど優先)。 各 YP の「文字色 / 背景色」はハブ画面で お気に入りルールに当たらない行のデフォルト色になります。
				</p>
				<table class="favorites">
					<thead>
						<tr>
							<th>名前</th>
							<th>名前空間</th>
							<th>URL (index.txt)</th>
							<th title="ハブのタブに表示">タブ</th>
							<th title="「すべて」タブに混ぜる">すべて</th>
							<th title="背景色 (CSS 色)">背景</th>
							<th title="文字色 (CSS 色)">文字</th>
							<th></th>
						</tr>
					</thead>
					<tbody>
						{#each ensureYpSources() as src, i (i)}
							{@const bg = src.background || ''}
							<tr
								style={[
									bg ? `background:${bg};` : '',
									src.text_color ? `color:${src.text_color};` : '',
								].join('')}
							>
								<td data-label="名前"
									><input type="text" bind:value={src.name} placeholder="SP" /></td
								>
								<td data-label="名前空間"><input type="text" bind:value={src.namespace} /></td>
								<td data-label="URL (index.txt)" class="wide">
									<input
										type="text"
										class="url"
										bind:value={src.url}
										placeholder="http://yp.example/index.txt"
									/>
								</td>
								<td data-label="タブに表示"
									><input type="checkbox" bind:checked={src.show_tab} /></td
								>
								<td data-label="「すべて」に混ぜる"
									><input type="checkbox" bind:checked={src.show_in_all} /></td
								>
								<td data-label="背景色">
									<input
										type="text"
										class="color"
										bind:value={src.background}
										placeholder="#ffffff"
									/>
								</td>
								<td data-label="文字色">
									<input
										type="text"
										class="color"
										bind:value={src.text_color}
										placeholder="#000000"
									/>
								</td>
								<td class="ops">
									<button type="button" onclick={() => moveYpSource(i, -1)} title="上へ">↑</button>
									<button type="button" onclick={() => moveYpSource(i, 1)} title="下へ">↓</button>
									<button type="button" onclick={() => deleteYpSource(i)} title="削除">×</button>
								</td>
							</tr>
						{/each}
					</tbody>
				</table>
				<p>
					<button type="button" class="add" onclick={addYpSource}>＋ YP 追加</button>
				</p>
				<p class="hint small muted">
					旧 <code>peercast.yp_url</code> 単体設定もそのまま残っていますが、こちらに 1 件でも登録するとそちらは無視されます
					(移行用)。
				</p>

				<h3>ハブ画面の更新間隔</h3>
				<fieldset>
					<label>
						YP 自動再 fetch 間隔 (秒、0 で無効)
						<input
							type="number"
							min="0"
							max="3600"
							value={cfg.hub?.refresh_sec ?? 60}
							oninput={(e) => setHubRefreshSec(Number(e.currentTarget.value))}
						/>
					</label>
					<label>
						「視聴中」ポーリング間隔 (秒、0 で無効)
						<input
							type="number"
							min="0"
							max="600"
							value={cfg.hub?.watching_poll_sec ?? 5}
							oninput={(e) => setHubWatchingPollSec(Number(e.currentTarget.value))}
						/>
					</label>
					<label>
						ダブルクリックの動作
						<select
							value={cfg.hub?.double_click ?? 'watch'}
							onchange={(e) => setHubDoubleClick(e.currentTarget.value)}
						>
							<option value="watch">視聴 (別ウィンドウで開く)</option>
							<option value="open_bbs">BBS としてコンタクト URL を開く</option>
							<option value="open_contact">コンタクト URL をブラウザで開く</option>
							<option value="none">何もしない</option>
						</select>
					</label>
					<label>
						ミドルクリックの動作
						<select
							value={cfg.hub?.middle_click ?? 'open_bbs'}
							onchange={(e) => setHubMiddleClick(e.currentTarget.value)}
						>
							<option value="watch">視聴 (別ウィンドウで開く)</option>
							<option value="open_bbs">BBS としてコンタクト URL を開く</option>
							<option value="open_contact">コンタクト URL をブラウザで開く</option>
							<option value="none">何もしない</option>
						</select>
					</label>
					<label>
						pst-server URL (ハブの「🌐 pst-server」ボタンが開く先)
						<input
							type="text"
							placeholder="http://localhost:8080/  (空なら同左を使う)"
							value={cfg.hub?.pst_server_url ?? ''}
							oninput={(e) => setPstServerUrl(e.currentTarget.value)}
						/>
					</label>
					<p class="hint small muted">
						<strong>注意:</strong> pst-server を併用する場合、お気に入りルール / YP ソース /
						録画設定は <code>config.toml</code> (pstplayer 用) と
						<code>pst-server.toml</code> で別管理になります。両方で同じ自動録画を したい時は 2 か所に書く必要があります
						(将来同期検討)。
					</p>
				</fieldset>
			{:else if tab === 'recording' && cfg.recording}
				<label class="check">
					<input type="checkbox" bind:checked={cfg.recording.enabled} />
					録画を有効にする
				</label>
				<label>
					保存先 (pst-server が動いているマシンのフォルダ)
					<input type="text" bind:value={cfg.recording.dir} placeholder="/mnt/hdd/recordings" />
				</label>
				<p class="hint small muted">
					絶対パスで指定します (<code>~/recordings</code> も可)。無ければ作成します。pst-server を動かしているユーザーが書き込める場所にしてください。Raspberry
					Pi では SD カードではなく USB メモリ / SSD / HDD を推奨します。
				</p>
				<label>
					ファイル拡張子
					<input type="text" bind:value={cfg.recording.ext} placeholder="(空 = flv)" />
				</label>
				<label>
					同時録画の上限 (0 = 既定の 8 本)
					<input type="number" min="0" max="64" bind:value={cfg.recording.max_concurrent} />
				</label>
				<p class="hint small muted">
					保存すると次の録画から反映されます。録画は視聴ページの「⏺ 録画」、またはチャンネル一覧
					(スマホは行をタップして ⏺、PC は右クリック)
					から始めます。ブラウザを閉じても録画は続きます。
				</p>
			{:else if tab === 'bbs'}
				<label>
					デフォルト名前
					<input type="text" bind:value={cfg.bbs.defaultName} />
				</label>
				<label>
					デフォルトメール
					<input type="text" bind:value={cfg.bbs.defaultMail} placeholder="sage" />
				</label>
				{#if browserMode}
					<p class="hint small muted">
						ブラウザ視聴の書き込み欄には名前 / メール入力欄が無く、上記の既定値が
						そのまま使われます。
					</p>
				{/if}
				{#if !browserMode}
					<label>
						自動更新間隔 (秒)
						<input type="number" min="1" max="120" bind:value={cfg.bbs.autoRefreshSec} />
					</label>
					<label>
						表示モード
						<select bind:value={cfg.bbs.displayMode}>
							<option value="plain">プレーン (タグはエスケープ)</option>
							<option value="html">HTML (ammonia で whitelist サニタイズ)</option>
						</select>
					</label>
					<p class="hint small muted">
						HTML モードは &lt;b&gt; &lt;i&gt; &lt;font color&gt; などの装飾を反映します。 script /
						img / on*属性などは除去されます。
					</p>
					<label>
						書き込み欄の送信キー
						<select bind:value={cfg.bbs.submitKey}>
							<option value="ctrl_enter">Ctrl/Cmd+Enter で送信 (Enter は改行)</option>
							<option value="shift_enter">Shift+Enter で送信 (Enter は改行)</option>
						</select>
					</label>
					<label class="check">
						<input type="checkbox" bind:checked={cfg.bbs.autoscroll} />
						新着レス到着時に末尾へ自動スクロール (手動スクロール中は一時停止)
					</label>
					{#if cfg.bbs.autoscroll}
						<label>
							自動スクロール速度 (px/秒・大きいほど速い)
							<input
								type="number"
								min="100"
								max="3000"
								step="50"
								bind:value={cfg.bbs.autoscrollSpeed}
							/>
						</label>
					{/if}
				{/if}
			{:else if tab === 'player'}
				<label>
					再生バッファ (秒・0 = 低遅延優先)
					<input
						type="number"
						min="0"
						max={MAX_BUFFER_SEC}
						step="1"
						bind:value={cfg.player.buffer_sec}
					/>
				</label>
				<p class="hint small muted">
					不安定な配信で映像が頻繁に止まるときに増やします。再生開始前と、途切れて止まった後に
					この秒数ぶん溜めてから再生するため、<strong>遅延が増える代わりに途切れにくく</strong>
					なります (目安 5〜15 秒)。0 なら従来どおりデータが届き次第すぐ再生します。次に配信を 開いたときから反映されます。
					{#if browserMode}
						<br />ブラウザ視聴の HLS 再生 (iPhone 等) は元々 ~25 秒の遅延があるため、溜める量は最大
						15 秒までに抑えます。
					{/if}
				</p>
				{#if !browserMode}
					<label>
						初期音量 (0-100)
						<input type="number" min="0" max="100" bind:value={cfg.player.volume} />
					</label>
					<label>
						スナップショット保存先
						<input
							type="text"
							bind:value={cfg.player.snapshot_dir}
							placeholder="(空 = exe 配下の snapshot/)"
							onblur={refreshSnapshotPreview}
						/>
					</label>
					<p class="hint small muted">現在の解決先: <code class="path">{snapshotPreview}</code></p>
					<label>
						形式
						<select bind:value={cfg.player.snapshot_format}>
							<option value="png">PNG (可逆、推奨)</option>
							<option value="jpg">JPEG (品質 95)</option>
						</select>
					</label>
					<p class="hint small muted">
						F2 キーまたは配信画面の右クリック → スナップショット で撮影できます。 ファイル名は <code
							>YYYYMMDD_HHmmss_チャンネル名.png</code
						> 形式。
					</p>
					<label>
						録画の保存先
						<input
							type="text"
							bind:value={cfg.player.recording_dir}
							placeholder="(空 = exe 配下の recordings/)"
							onblur={refreshRecordingPreview}
						/>
					</label>
					<p class="hint small muted">
						現在の解決先: <code class="path">{recordingPreview}</code>
					</p>
					<label>
						録画ファイル拡張子
						<input type="text" bind:value={cfg.player.recording_ext} placeholder="(空 = flv)" />
					</label>
					<p class="hint small muted">
						配信画面の右クリック → ⏺ 録画開始 で開始、もう一度押すと停止。 libmpv の stream-record
						で **再エンコードせず** 元の stream をそのまま書き出します (CPU
						負荷ほぼゼロ)。拡張子は元コンテナに合わせて指定してください (FLV 配信なら flv、mkv
						が安全な選択肢)。
					</p>
					<label>
						<input type="checkbox" bind:checked={cfg.player.auto_reconnect} />
						自動再接続を有効化する
					</label>
					<p class="hint small muted">
						配信が途中で切れた時に自動で再接続を試みます (PeerCast はリレー網のため、自分の
						上流が落ちても配信元は続いていることが多い)。 EOF / ERROR / REDIRECT を区別せず再接続
						を試み、再接続後 3 秒以内に再切断が <strong>3 回連続</strong> したら配信終了とみなして
						諦めます。上限 10 試行 / 合計 5 分。指数バックオフ (1, 2, 4, 8, 16, 30, 30, 30, 30, 30
						秒)。 <br />
						<strong>OFF 時 (既定):</strong> 観察モード。end_file の reason 値をステータス帯に出すだけで実際の再接続はしません。実機で
						reason の挙動を確認したら ON に切り替えてください。
					</p>
				{/if}
			{:else if tab === 'favorites'}
				<p class="hint small muted">
					各ルールはチャンネル一覧 (YP・PeerCast) に対して上から評価され、最初にマッチした
					ものが採用されます。検索パターンは部分一致 (大文字小文字無視) で、
					<code>|</code> 区切りにすると OR (例: <code>へたれ|inatami|vader</code>)。「対象」で
					チェックしたフィールドの<strong>どれか</strong>に一致すればマッチします。
				</p>
				<table class="favorites">
					<thead>
						<tr>
							<th>名前</th>
							<th>検索パターン</th>
							<th title="パターンをどのフィールドに当てるか (どれかに一致で OK)">対象</th>
							<th title="上位固定">⬆</th>
							<th title="自動録画">⏺</th>
							<th title="動作: show=表示 / ignore=非表示 / block=完全ブロック">動作</th>
							<th title="背景色 (CSS 色)">背景</th>
							<th title="文字色 (CSS 色)">文字</th>
							<th title="背景色 + 文字色を重ねた見え方">見本</th>
							<th></th>
						</tr>
					</thead>
					<tbody>
						{#each ensureFavorites() as rule, i (i)}
							{@const bgEff = rule.background || rule.color || ''}
							<tr
								class:row-ignore={rule.action === 'ignore'}
								class:row-block={rule.action === 'block'}
							>
								<td data-label="名前" class="wide"
									><input type="text" bind:value={rule.name} placeholder="メイン" /></td
								>
								<td data-label="検索パターン" class="pattern-cell wide">
									<input
										type="text"
										bind:value={rule.pattern}
										placeholder="へたれ|inatami|vader"
										title="部分一致 / | 区切りで OR"
									/>
									{#if !rule.pattern?.trim() && (rule.channel_name || rule.genre || rule.desc || rule.comment)}
										<span
											class="legacy-note"
											title={'旧形式 (フィールド別 AND) のルールです: ' +
												[rule.channel_name, rule.genre, rule.desc, rule.comment]
													.filter(Boolean)
													.join(' & ') +
												'\nパターンを入力すると新形式に切り替わります'}>旧形式</span
										>
									{/if}
								</td>
								<td data-label="対象" class="match-fields wide">
									<div class="match-grid">
										<label
											><input type="checkbox" bind:checked={rule.match_name} />チャンネル名</label
										>
										<label><input type="checkbox" bind:checked={rule.match_genre} />ジャンル</label>
										<label><input type="checkbox" bind:checked={rule.match_desc} />詳細</label>
										<label
											><input type="checkbox" bind:checked={rule.match_comment} />コメント</label
										>
									</div>
								</td>
								<td data-label="⬆ 上位固定"
									><input type="checkbox" bind:checked={rule.pin_top} /></td
								>
								<td data-label="⏺ 自動録画"
									><input type="checkbox" bind:checked={rule.auto_record} /></td
								>
								<td data-label="動作" class="wide">
									<select
										bind:value={rule.action}
										title={'表示 = 通常 + 色付け\n' +
											'非表示 = ハブのリストから外す (専用タブのみ表示)\n' +
											'ブロック = 完全拒否 (視聴 / 録画も不可)'}
									>
										<option value="show">表示</option>
										<option value="ignore">非表示</option>
										<option value="block">ブロック</option>
									</select>
								</td>
								<td data-label="背景色">
									<input
										type="text"
										class="color"
										bind:value={rule.background}
										placeholder="#ff8a3d22"
									/>
								</td>
								<td data-label="文字色">
									<input
										type="text"
										class="color"
										bind:value={rule.text_color}
										placeholder="#000000"
									/>
								</td>
								<td data-label="見本">
									<!-- 背景色 + 文字色を重ねた見た目のシミュレーション
									     (PeCaRecorder の「サンプル」相当)。行全体には塗らない。 -->
									<span
										class="color-sample"
										style={[
											bgEff ? `background:${bgEff};` : '',
											rule.text_color ? `color:${rule.text_color};` : '',
										].join('')}>サンプル</span
									>
								</td>
								<td class="ops">
									<button type="button" onclick={() => moveRule(i, -1)} title="上へ">↑</button>
									<button type="button" onclick={() => moveRule(i, 1)} title="下へ">↓</button>
									<button type="button" onclick={() => deleteRule(i)} title="削除">×</button>
								</td>
							</tr>
						{/each}
					</tbody>
				</table>
				<p>
					<button type="button" class="add" onclick={addRule}>＋ ルール追加</button>
				</p>
			{:else if tab === 'hotkeys'}
				<p class="hint small muted">
					各行の「変更」を押した後、割り当てたいキーを押すとそのまま記録されます (Esc
					でキャンセル)。Ctrl+1〜9 (サイズ) / Alt+1〜7 (アスペクト比) / Esc (全画面解除)
					はカスタマイズ不可です。保存ボタンで反映されます。
				</p>
				<table class="hotkeys">
					<thead>
						<tr>
							<th>動作</th>
							<th>キー</th>
							<th>操作</th>
						</tr>
					</thead>
					<tbody>
						{#each HOTKEY_DEFS as def (def.id)}
							{@const cb = currentBinding(def)}
							{@const cf = conflicts[def.id]}
							<tr class:conflict={cf}>
								<td>{def.label}</td>
								<td class="key-cell">
									{#if capturingId === def.id}
										<span class="capturing">⌨ 待機中…</span>
									{:else if cb}
										<code class="key">{cb}</code>
									{:else}
										<span class="muted small">(無し)</span>
									{/if}
									{#if cf}
										<span class="conflict-note">⚠ 衝突: {cf.join(', ')}</span>
									{/if}
								</td>
								<td class="ops">
									<button type="button" onclick={() => startCapture(def.id)}>
										{capturingId === def.id ? '…キャプ中' : '変更'}
									</button>
									<button type="button" onclick={() => disableBinding(def.id)}>無効</button>
									<button type="button" onclick={() => resetBinding(def.id)}>初期</button>
								</td>
							</tr>
						{/each}
					</tbody>
				</table>
			{/if}
		</section>

		<footer>
			{#if message}
				<span class:err={message.includes(':')}>{message}</span>
			{/if}
			<span class="grow"></span>
			<button onclick={save} disabled={saving}>{saving ? '保存中…' : '保存'}</button>
		</footer>
	{:else}
		<p class="muted">設定を読み込み中…</p>
	{/if}
</main>

<style>
	:global(html, body) {
		height: 100%;
		margin: 0;
		font-family:
			-apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, Helvetica, Arial, 'Noto Sans CJK JP',
			sans-serif;
		background: var(--bg);
		color: var(--fg);
	}

	main {
		display: grid;
		grid-template-rows: auto 1fr auto;
		/* iOS Safari のアドレスバーぶんを除いた実表示高。100vh だと
		   下部の保存ボタンがアドレスバーの裏に隠れる (実機 QA)。 */
		height: 100dvh;
		padding: 1rem;
		box-sizing: border-box;
	}

	nav {
		display: flex;
		gap: 0.3rem;
		border-bottom: 1px solid var(--border);
		padding-bottom: 0.5rem;
		margin-bottom: 0.8rem;
	}

	nav button {
		background: transparent;
		color: var(--fg-dim);
		border: 1px solid transparent;
		padding: 0.3rem 0.7rem;
		border-radius: 4px;
		cursor: pointer;
		font-family: inherit;
		font-size: 0.9rem;
	}

	nav button.active {
		background: var(--border);
		border-color: #3a3d44;
		color: var(--fg);
	}

	.tab {
		overflow-y: auto;
		display: flex;
		flex-direction: column;
		gap: 0.6rem;
	}

	label {
		display: grid;
		grid-template-columns: 8rem 1fr;
		align-items: center;
		gap: 0.6rem;
		font-size: 0.9rem;
	}

	label.check {
		display: flex;
		grid-template-columns: none;
		gap: 0.5rem;
	}

	label.check input {
		width: auto;
	}

	input,
	select {
		background: var(--bg-input);
		color: inherit;
		border: 1px solid var(--border);
		border-radius: 3px;
		padding: 0.35rem 0.5rem;
		font-family: inherit;
		font-size: 0.9rem;
	}

	input:focus,
	select:focus {
		outline: 2px solid var(--accent);
		border-color: transparent;
	}

	fieldset {
		border: 1px solid var(--border);
		border-radius: 4px;
		padding: 0.5rem 0.7rem;
		display: grid;
		gap: 0.4rem;
		margin: 0;
	}

	legend {
		font-size: 0.85rem;
		color: var(--fg-muted);
		padding: 0 0.3rem;
	}

	footer {
		display: flex;
		align-items: center;
		gap: 0.6rem;
		padding-top: 0.8rem;
		border-top: 1px solid var(--border);
		font-size: 0.85rem;
	}

	footer button {
		background: var(--bg-elev);
		color: inherit;
		border: 1px solid var(--border-strong);
		border-radius: 3px;
		padding: 0.4rem 1rem;
		cursor: pointer;
		font-family: inherit;
	}

	footer button:disabled {
		opacity: 0.6;
		cursor: default;
	}

	/* 無指定だと iOS Safari では白い既定ボタンになり、ダークで浮く。 */
	.add {
		background: var(--bg-elev);
		color: inherit;
		border: 1px solid var(--border-strong);
		border-radius: 3px;
		padding: 0.4rem 1rem;
		cursor: pointer;
		font-family: inherit;
	}

	.grow {
		flex: 1;
	}

	.err {
		color: var(--err);
	}

	.muted {
		color: var(--fg-muted);
	}

	.small {
		font-size: 0.8rem;
	}

	.hint {
		color: var(--fg-dim);
		margin: 0 0 0.3rem;
	}

	.path {
		font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
		font-size: 0.8rem;
		background: var(--bg-input);
		padding: 0.3rem 0.5rem;
		border-radius: 3px;
		display: inline-block;
		word-break: break-all;
	}

	.recent-hosts {
		list-style: none;
		padding: 0;
		margin: 0.3rem 0 0;
		display: flex;
		flex-wrap: wrap;
		gap: 0.4rem;
	}

	.recent-host {
		background: var(--bg-input);
		border: 1px solid var(--border);
		color: inherit;
		padding: 0.2rem 0.6rem;
		border-radius: 4px;
		font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
		font-size: 0.78rem;
		cursor: pointer;
	}

	.recent-host:hover {
		background: var(--bg-elev);
		border-color: var(--border-strong);
	}

	table.favorites {
		width: 100%;
		border-collapse: collapse;
		font-size: 0.82rem;
	}
	table.favorites tr.row-ignore {
		opacity: 0.55;
	}
	table.favorites tr.row-block {
		opacity: 0.45;
		text-decoration: line-through;
	}
	table.favorites th,
	table.favorites td {
		text-align: left;
		padding: 0.25rem 0.3rem;
		border-bottom: 1px solid var(--border);
		vertical-align: middle;
	}
	table.favorites th {
		font-size: 0.72rem;
		color: var(--fg-muted);
		font-weight: 600;
	}
	table.favorites td.pattern-cell {
		min-width: 14rem;
	}
	table.favorites td.pattern-cell .legacy-note {
		font-size: 0.68rem;
		color: var(--muted, #888);
		border: 1px solid var(--border);
		border-radius: 3px;
		padding: 0 0.25rem;
		margin-left: 0.25rem;
		white-space: nowrap;
		cursor: help;
	}
	table.favorites td.match-fields .match-grid {
		/* 2 列グリッドでフル名称のチェックボックスを並べる (縦潰れ防止)。 */
		display: grid;
		grid-template-columns: auto auto;
		gap: 0 0.6rem;
	}
	table.favorites td.match-fields label {
		/* 共通の label ルール (grid 8rem 1fr) を打ち消す。チェックボックスと
		   項目名がグリッド列に分離して見えていた。 */
		display: inline-flex;
		grid-template-columns: none;
		align-items: center;
		gap: 0.25rem;
		font-size: 0.72rem;
		white-space: nowrap;
		user-select: none;
		cursor: pointer;
	}
	table.favorites td.match-fields input[type='checkbox'] {
		width: auto;
		margin: 0;
	}
	table.favorites .color-sample {
		display: inline-block;
		padding: 0.1rem 0.5rem;
		border: 1px solid var(--border);
		border-radius: 3px;
		white-space: nowrap;
		font-size: 0.75rem;
	}
	table.favorites input[type='text'] {
		width: 100%;
		min-width: 5rem;
		background: var(--bg-input);
		color: inherit;
		border: 1px solid var(--border);
		border-radius: 3px;
		padding: 0.15rem 0.35rem;
		font-family: inherit;
		font-size: 0.78rem;
	}
	table.favorites input.color {
		min-width: 6rem;
		font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
	}
	table.favorites .ops button {
		background: var(--bg-input);
		color: inherit;
		border: 1px solid var(--border);
		border-radius: 3px;
		padding: 0.15rem 0.35rem;
		margin-right: 0.15rem;
		font-size: 0.78rem;
		cursor: pointer;
	}

	table.hotkeys {
		width: 100%;
		border-collapse: collapse;
		font-size: 0.85rem;
	}
	table.hotkeys th,
	table.hotkeys td {
		text-align: left;
		padding: 0.35rem 0.45rem;
		border-bottom: 1px solid var(--border);
		vertical-align: middle;
	}
	table.hotkeys th {
		font-size: 0.78rem;
		color: var(--fg-muted);
		font-weight: 600;
	}
	table.hotkeys tr.conflict td {
		background: color-mix(in srgb, var(--err) 14%, transparent);
	}
	table.hotkeys .key {
		background: var(--bg-input);
		border: 1px solid var(--border);
		border-radius: 3px;
		padding: 0.1rem 0.4rem;
		font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
		font-size: 0.78rem;
	}
	table.hotkeys .capturing {
		color: var(--accent);
		font-weight: 600;
	}
	table.hotkeys .conflict-note {
		display: block;
		color: var(--err);
		font-size: 0.7rem;
		margin-top: 0.15rem;
	}
	table.hotkeys .ops {
		display: flex;
		gap: 0.3rem;
		white-space: nowrap;
	}
	table.hotkeys .ops button {
		background: var(--bg-input);
		color: inherit;
		border: 1px solid var(--border);
		border-radius: 3px;
		padding: 0.18rem 0.5rem;
		font-size: 0.78rem;
		cursor: pointer;
	}
	table.hotkeys .ops button:hover {
		border-color: var(--border-strong);
	}

	/* スマホ幅: タブは折り返し、項目名と入力欄は縦に並べて横へのはみ出しを
	   防ぐ。font-size が 16px 未満だと iOS Safari がフォーカス時にズームする。 */
	@media (max-width: 700px) {
		main {
			grid-template-columns: minmax(0, 1fr);
		}
		nav {
			flex-wrap: wrap;
		}
		nav button,
		footer button {
			white-space: nowrap;
		}
		label {
			grid-template-columns: minmax(0, 1fr);
			gap: 0.25rem;
		}
		input,
		select {
			font-size: 16px;
			min-width: 0;
		}
		input[type='checkbox'] {
			width: 22px;
			height: 22px;
			flex: none;
		}

		/* 表 (YP / お気に入り) は 1 件 = 1 カードの 2 列組みにする。見出し行の
		   代わりに各セルの data-label を項目名として出す。 */
		table.favorites,
		table.favorites tbody {
			display: block;
		}
		table.favorites thead {
			display: none;
		}
		table.favorites tr {
			display: grid;
			grid-template-columns: minmax(0, 1fr) minmax(0, 1fr);
			gap: 0.6rem;
			padding: 0.7rem;
			margin-bottom: 0.7rem;
			border: 1px solid var(--border-strong);
			border-radius: 6px;
		}
		table.favorites td {
			display: block;
			padding: 0;
			border: none;
		}
		table.favorites td.pattern-cell {
			min-width: 0;
		}
		table.favorites td.wide,
		table.favorites td.ops {
			grid-column: 1 / -1;
		}
		table.favorites td[data-label]::before {
			content: attr(data-label);
			display: block;
			margin-bottom: 0.2rem;
			font-size: 0.75rem;
			opacity: 0.75;
		}
		table.favorites input[type='text'],
		table.favorites select {
			box-sizing: border-box;
			width: 100%;
			min-width: 0;
			padding: 0.4rem 0.5rem;
			font-size: 16px;
		}
		table.favorites td.match-fields .match-grid {
			gap: 0.5rem 0.6rem;
		}
		table.favorites td.match-fields label {
			gap: 0.4rem;
			font-size: 0.85rem;
		}
		table.favorites td.match-fields input[type='checkbox'] {
			width: 22px;
		}
		table.favorites .ops {
			display: flex;
			gap: 0.5rem;
		}
		table.favorites .ops button {
			min-width: 44px;
			min-height: 40px;
			margin: 0;
			font-size: 1rem;
		}
		/* 削除は並べ替えの押し間違いを避けて右端に離す。 */
		table.favorites .ops button:last-child {
			margin-left: auto;
		}
	}
</style>
