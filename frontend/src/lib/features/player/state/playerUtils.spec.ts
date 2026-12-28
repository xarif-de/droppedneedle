import { beforeEach, describe, expect, it } from 'vitest';

import { stubLocalStorage } from '$lib/test/fixtures';
import { getStoredVolume, storeVolume } from './playerUtils';

const KEY = 'droppedneedle_player_volume';

describe('the stored volume', () => {
	const storage = stubLocalStorage();
	beforeEach(() => storage.clear());

	it('comes back as it was left, silence included', () => {
		storeVolume(40);
		expect(getStoredVolume()).toBe(40);
		storeVolume(0);
		expect(getStoredVolume()).toBe(0);
	});

	it('stays within 0 and 100', () => {
		storage.setItem(KEY, '250');
		expect(getStoredVolume()).toBe(100);
		storage.setItem(KEY, '-3');
		expect(getStoredVolume()).toBe(0);
	});

	it('is the default when nothing, or no number, is stored', () => {
		expect(getStoredVolume()).toBe(75);
		storage.setItem(KEY, 'loud');
		expect(getStoredVolume()).toBe(75);
	});
});
