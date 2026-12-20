import { describe, expect, it } from 'vitest';
import { bufferingText } from './buffering-status';

describe('bufferingText', () => {
	it('目標秒数があれば溜まり具合を出す', () => {
		expect(bufferingText(3.24, 10)).toBe('バッファ中… 3.2 / 10 秒');
	});

	it('目標を超えた値は目標で頭打ちにする', () => {
		expect(bufferingText(12.5, 10)).toBe('バッファ中… 10.0 / 10 秒');
	});

	it('目標が 0 (未設定) なら溜まった秒数だけ出す', () => {
		expect(bufferingText(0.4, 0)).toBe('バッファ中… 0.4 秒');
	});

	it('秒数が取れなければ文言だけ出す', () => {
		expect(bufferingText(null, 10)).toBe('バッファ中…');
		expect(bufferingText(undefined, 0)).toBe('バッファ中…');
		expect(bufferingText(Number.NaN, 5)).toBe('バッファ中…');
	});
});
