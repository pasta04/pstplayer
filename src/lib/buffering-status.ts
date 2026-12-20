// 視聴画面の「バッファ中」表示。
//
// 再生バッファ (設定 → プレイヤー → 再生バッファ) を指定すると、再生開始前や
// 途切れた後に libmpv が指定秒数ぶん溜めるまで映像を止める。その間に何も
// 出ないと固まったように見えるので、溜まり具合をステータスバーに出す。

/// バッファ中の表示文。`cacheSec` は先読み済み秒数 (取れなければ null)、
/// `targetSec` は設定の再生バッファ秒数 (0 = 未設定なので目標は出さない)。
export function bufferingText(cacheSec: number | null | undefined, targetSec: number): string {
	const have =
		typeof cacheSec === 'number' && Number.isFinite(cacheSec) && cacheSec >= 0 ? cacheSec : null;
	if (have === null) return 'バッファ中…';
	if (targetSec > 0) {
		// 目標を超えて表示されると妙なので頭打ちにする。
		return `バッファ中… ${Math.min(have, targetSec).toFixed(1)} / ${targetSec} 秒`;
	}
	return `バッファ中… ${have.toFixed(1)} 秒`;
}
