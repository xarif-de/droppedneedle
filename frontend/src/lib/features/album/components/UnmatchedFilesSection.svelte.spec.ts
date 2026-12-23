import { page } from 'vitest/browser';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { render } from 'vitest-browser-svelte';

import { ApiError } from '$lib/api/errors';
import { toAuthUser } from '$lib/features/auth/queries/types';
import { authStore } from '$lib/stores/authStore.svelte';
import type { UnmatchedFile } from './albumEdition';

const h = vi.hoisted(() => ({ removeMut: vi.fn() }));

vi.mock('$lib/features/library/queries/LibraryMutations.svelte', () => ({
	createRemoveLibraryTrackMutation: () => ({ mutate: h.removeMut, isPending: false })
}));

import UnmatchedFilesSection from './UnmatchedFilesSection.svelte';

function signIn(role: 'admin' | 'trusted') {
	authStore.setUser(
		toAuthUser({
			id: 'user-1',
			display_name: 'Someone',
			role,
			email: null,
			avatar_url: null,
			username: 'someone',
			username_display: 'Someone'
		})
	);
}

type RenderOpts = Parameters<typeof render<typeof UnmatchedFilesSection>>[1];
async function renderSection(files: UnmatchedFile[], canRemove = true) {
	return await render(UnmatchedFilesSection, {
		props: { files, albumMbid: 'rg-1', albumId: 'local-1', canRemove }
	} as unknown as RenderOpts);
}

function orphan(overrides: Partial<UnmatchedFile> = {}): UnmatchedFile {
	return {
		id: 'f-wrong',
		rowRevision: 6,
		title: 'Arrival in Ashford',
		artistName: 'Dan Romer',
		format: 'flac',
		lengthMs: 137240,
		label: 'Another version of track 2',
		note: null,
		...overrides
	};
}

describe('UnmatchedFilesSection', () => {
	beforeEach(() => {
		h.removeMut.mockReset();
	});

	it('removes a file only after a second, confirming click, and backing out keeps it', async () => {
		await renderSection([orphan()]);
		await page.getByRole('button', { name: /^Remove$/ }).click();
		await page.getByRole('button', { name: /Keep this file/ }).click();
		await expect.element(page.getByRole('button', { name: /^Remove$/ })).toBeVisible();
		expect(h.removeMut).not.toHaveBeenCalled();

		await page.getByRole('button', { name: /^Remove$/ }).click();
		await expect.element(page.getByRole('button', { name: /Remove file/ })).toBeVisible();
		expect(h.removeMut).not.toHaveBeenCalled(); // armed, not fired
		await page.getByRole('button', { name: /Remove file/ }).click();
		expect(h.removeMut).toHaveBeenCalledTimes(1);
		expect(h.removeMut.mock.calls[0][0]).toMatchObject({ fileId: 'f-wrong', expectedRevision: 6 });
	});

	it('asks an admin before removing a file someone else has too', async () => {
		signIn('admin');
		await renderSection([orphan()]);
		await page.getByRole('button', { name: /^Remove$/ }).click();
		await page.getByRole('button', { name: /Remove file/ }).click();
		const refused = new ApiError(409, 'Someone else has this music.', 'OTHERS_HAVE_IT');
		h.removeMut.mock.calls[0][1].onError(refused);

		await expect.element(page.getByText(/Remove it for everyone\?/)).toBeVisible();
		await page.getByRole('button', { name: 'Remove for everyone' }).click();
		expect(h.removeMut.mock.calls.map(([vars]) => vars.forEveryone)).toEqual([false, true]);
	});

	it('offers no removal for a file the status does not list', async () => {
		await renderSection([orphan({ rowRevision: null })]);
		await expect.element(page.getByText(/Arrival in Ashford/)).toBeVisible();
		expect(page.getByRole('button', { name: /^Remove$/ }).elements().length).toBe(0);
	});
});
