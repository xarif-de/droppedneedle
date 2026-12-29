import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { userEvent } from 'vitest/browser';
import { get } from 'svelte/store';

import { setAudioDecks } from '$lib/features/player/playback/audioElement';
import type { QueueItem } from '$lib/features/player/playback/types';
import { audioFocus } from '$lib/features/player/state/audioFocus.svelte';
import { playerStore } from '$lib/features/player/state/player.svelte';
import type { SharedQueue } from '$lib/features/player/state/sharedQueue.svelte';
import { queryClient } from '$lib/queries/QueryClient';
import { authStore } from '$lib/stores/authStore.svelte';
import { toastStore } from '$lib/stores/toast';
import { apiError, fakeApi, type FakeApi, type FakeRequest } from '$lib/test/api';
import { fakeDeck, type FakeDeck } from '$lib/test/audio';
import { clearUserSessionState } from '$lib/utils/userSessionCleanup';
import { tellSonos, type SonosPlayback, type SonosRoom } from '../queries/sonos.svelte';
import { libraryPart, sonos, stayedRemote } from './sonos.svelte';

const PLAY = 'POST /api/v3/sonos/play';
const COMMAND = 'POST /api/v3/sonos/command';
const ADD = 'POST /api/v3/sonos/queue/tracks';
const UPCOMING = 'PUT /api/v3/sonos/queue/upcoming';

const song = (id: string, extra: Partial<QueueItem> = {}): QueueItem => ({
	trackSourceId: id,
	trackName: id,
	artistName: 'Artist',
	trackNumber: 1,
	albumId: 'album',
	albumName: 'Album',
	coverUrl: null,
	sourceType: 'local',
	format: 'mp3',
	duration: 200,
	availableSources: ['local'],
	sourceIds: { local: id },
	...extra
});
const songs = (...ids: string[]) => ids.map((id) => song(id));

const track = (id: string) => ({
	id,
	title: id,
	artist_name: 'Artist',
	album_id: 'album',
	album_title: 'Album',
	disc_number: 1,
	track_number: 1,
	duration_seconds: 200,
	format: 'flac'
});

const TV: SonosRoom = { household_id: 'home', group_id: 'tv', name: 'TV', playing: false };
const KITCHEN: SonosRoom = { ...TV, group_id: 'kitchen', name: 'Kitchen' };

it('takes the library songs of a queue, from a few before the one playing', () => {
	const video = song('video', { sourceType: 'youtube', sourceIds: undefined });
	expect(libraryPart([song('a'), song('b'), video, song('c')], 1, 30)).toEqual({
		ids: ['a', 'b', 'c'],
		start: 1,
		seconds: 30
	});
	// The one playing can't go along: the next that can starts at its beginning.
	expect(libraryPart([song('a'), video, song('c')], 1, 30)).toEqual({
		ids: ['a', 'c'],
		start: 1,
		seconds: 0
	});
	expect(libraryPart([song('a'), video], 1, 30)).toBeNull();
	const many = Array.from({ length: 1500 }, (_, index) => song(`${index}`));
	const part = libraryPart(many, 100, 0)!;
	expect([part.ids[0], part.start, part.ids.length]).toEqual(['80', 20, 900]);
});

describe('a page as the remote for a Sonos room', () => {
	let server: FakeApi;
	let decks: FakeDeck[];
	let loads: string[];
	let stop: () => void;
	// What the server has the room play.
	let room: SonosPlayback | null;
	let queue: string[];
	let rev: number;

	const now = (change: Partial<SonosPlayback>): SonosPlayback => {
		const index = change.index ?? room?.index ?? 0;
		room = {
			queue_id: 'q1',
			room: 'TV',
			household_id: 'home',
			group_id: 'tv',
			state: 'playing',
			dormant: false,
			failed: false,
			ended_by: null,
			position_ms: 0,
			volume: 15,
			queue_version: 1,
			...room,
			now_ms: Date.now(),
			...change,
			index,
			item_id: index + 1,
			track: track(queue[index]),
			count: queue.length,
			rev: ++rev
		};
		return room;
	};
	const bodies = (route: typeof PLAY | typeof COMMAND | typeof ADD | typeof UPCOMING) =>
		server.calls(route).map((call) => call.body);
	const queued = () => playerStore.queue.map((item) => item.trackName);
	const shows = (name: string, state = 'playing') =>
		expect
			.poll(() => [playerStore.nowPlaying?.trackName, playerStore.playbackState])
			.toEqual([name, state]);
	const said = () => get(toastStore)?.message;

	beforeEach(async () => {
		const button = document.createElement('button');
		button.textContent = 'play';
		document.body.append(button);
		await userEvent.click(button);
		button.remove();
		localStorage.clear();
		queryClient.clear();
		authStore.setUser({
			id: 'user-1',
			display_name: 'Someone',
			role: 'user',
			email: null,
			avatar_url: null,
			username: 'someone',
			username_display: 'Someone',
			providers: ['local']
		});
		room = null;
		queue = [];
		rev = 0;
		server = fakeApi({
			'GET /api/v3/sonos': () => ({ available: true, login: 'linked', playback: room }),
			'GET /api/v3/sonos/queue': () => ({
				queue_id: room!.queue_id,
				queue_version: room!.queue_version,
				index: room!.index,
				items: queue.map((id, index) => ({ item_id: index + 1, track_id: id })),
				tracks: [...new Set(queue)].map(track)
			}),
			[PLAY]: ({ body }: FakeRequest) => {
				const asked = body as { track_ids: string[]; start: number; position_ms: number };
				queue = asked.track_ids;
				return {
					playback: now({
						queue_id: `q${rev}`,
						state: 'starting',
						index: asked.start,
						position_ms: asked.position_ms
					}),
					left_out: []
				};
			},
			[COMMAND]: ({ body }: FakeRequest) => {
				const asked = body as { action: string; item_id?: number; position_ms?: number };
				const index = room!.index;
				if (asked.action === 'pause') return now({ state: 'paused' });
				if (asked.action === 'play') return now({ state: 'playing' });
				if (asked.action === 'next') return now({ index: index + 1, position_ms: 0 });
				if (asked.action === 'jump') return now({ index: asked.item_id! - 1, position_ms: 0 });
				return now({ position_ms: asked.position_ms ?? 0 });
			},
			'DELETE /api/v3/sonos/play': () => now({ state: 'ended', ended_by: 'stopped' }),
			[ADD]: ({ body }: FakeRequest) => {
				queue = [...queue, ...(body as { track_ids: string[] }).track_ids];
				return { playback: now({ queue_version: room!.queue_version + 1 }), left_out: [] };
			},
			[UPCOMING]: ({ body }: FakeRequest) => {
				const { track_ids: next } = body as { track_ids: string[] };
				queue = [...queue.slice(0, room!.index + 1), ...next];
				return { playback: now({ queue_version: room!.queue_version + 1 }), left_out: [] };
			},
			'GET /api/v3/me/play-queue': {
				tracks: [],
				current_index: null,
				position_ms: 0,
				changed_at: 0,
				changed_by: ''
			},
			'PUT /api/v3/me/play-queue': { changed_at: 1 },
			'GET /api/v3/library/tracks/{id}/loudness': {
				track_gain_db: null,
				track_peak: null,
				album_gain_db: null,
				album_peak: null
			}
		});
		loads = [];
		decks = [fakeDeck(() => null, loads), fakeDeck(() => null, loads)];
		setAudioDecks(decks.map((deck) => deck.element));
		stop = sonos.follow('user-1');
		await expect.poll(() => sonos.available).toBe(true);
	});

	afterEach(async () => {
		stop();
		await clearUserSessionState();
		toastStore.hide();
		vi.restoreAllMocks();
	});

	/** The person's second song, 42 seconds in, goes to the TV. */
	async function moveToTv(): Promise<void> {
		playerStore.playQueue(songs('one', 'two', 'three'), 1);
		await shows('two');
		decks.find((deck) => deck.element.src.endsWith('/two'))!.at(42);
		await expect.poll(() => playerStore.progress).toBe(42);
		await sonos.playIn(TV);
		tellSonos(now({ state: 'playing' }));
		await shows('two');
		await expect.poll(queued).toEqual(['one', 'two', 'three']);
	}

	it('moves the queue to a room where it stands, and is silent here', async () => {
		await moveToTv();
		expect(bodies(PLAY)).toEqual([
			{
				household_id: 'home',
				group_id: 'tv',
				track_ids: ['one', 'two', 'three'],
				start: 1,
				position_ms: 42_000
			}
		]);
		expect(playerStore.shared?.line).toBe('On TV');
		expect(playerStore.isPlaying).toBe(true);
		expect(playerStore.soundsHere).toBe(false);
		expect(decks.every((deck) => deck.element.paused)).toBe(true);
		// A sample here leaves the room alone.
		audioFocus.claim('sample', () => undefined);
		audioFocus.release('sample');
		expect(bodies(COMMAND)).toEqual([]);
	});

	it('sends every button to the room and loads nothing here', async () => {
		await moveToTv();
		const before = [...loads];
		playerStore.togglePlay();
		await shows('two', 'paused');
		playerStore.togglePlay();
		await shows('two');
		playerStore.nextTrack();
		await shows('three');
		playerStore.jumpToTrack(0);
		await shows('one');
		playerStore.seekTo(12);
		expect(playerStore.progress).toBe(12);
		await expect
			.poll(() => bodies(COMMAND))
			.toEqual([
				{ action: 'pause' },
				{ action: 'play' },
				{ action: 'next' },
				{ action: 'jump', item_id: 1 },
				{ action: 'seek', position_ms: 12_000 }
			]);
		expect(loads).toEqual(before);
	});

	it('knows how far a song is that began while the tab was hidden', async () => {
		await moveToTv();
		tellSonos(now({ index: 2, position_ms: 1000, now_ms: Date.now() - 60_000 }));
		await shows('three');
		expect(playerStore.progress).toBeGreaterThanOrEqual(61);
		expect(playerStore.progress).toBeLessThan(70);
	});

	it('turns the room up, not this browser', async () => {
		playerStore.setVolume(80);
		await moveToTv();
		expect(playerStore.volume).toBe(15);
		for (const level of [16, 17, 18]) playerStore.setVolume(level);
		expect(playerStore.volume).toBe(18);
		await expect.poll(() => bodies(COMMAND)).toEqual([{ action: 'volume', volume: 18 }]);
		sonos.leavePlaying();
		expect(playerStore.volume).toBe(80);
		// A slider left in mid-move works again in the next room.
		sonos.join();
		playerStore.setVolume(20);
		sonos.leavePlaying();
		sonos.join();
		playerStore.setVolume(30);
		await expect.poll(() => bodies(COMMAND)).toContainEqual({ action: 'volume', volume: 30 });
	});

	it('plays what is picked next in the room, with the rest of a long list', async () => {
		await moveToTv();
		const loader = new AbortController();
		playerStore.playQueue(songs('four', 'five'), 1, false, loader);
		// The same place in another queue is another song.
		await shows('five', 'loading');
		playerStore.appendQueueSilent(songs('six'));
		await expect.poll(() => bodies(ADD)).toHaveLength(1);
		expect(bodies(ADD)[0]).toEqual({
			queue_id: room!.queue_id,
			track_ids: ['six'],
			next: false
		});
		expect(bodies(PLAY)[1]).toMatchObject({ track_ids: ['four', 'five'], start: 1 });
		expect(loader.signal.aborted).toBe(false);
		// Another list takes its place: nothing more of the first is wanted.
		playerStore.playQueue(songs('seven'));
		expect(loader.signal.aborted).toBe(true);
		// A video stays out, and the room plays on.
		await shows('seven', 'loading');
		playerStore.playQueue([song('v', { sourceType: 'youtube', sourceIds: undefined })]);
		expect(said()).toBe('Only songs in your library can play on Sonos');
		expect(bodies(PLAY)).toHaveLength(3);
	});

	it('changes the songs to come', async () => {
		await moveToTv();
		playerStore.playMultipleNext(songs('four'));
		await expect.poll(queued).toEqual(['one', 'two', 'three', 'four']);
		await sonos.arrange([3, 2]);
		expect(bodies(UPCOMING)[0]).toMatchObject({ after_item_id: 2, track_ids: ['four', 'three'] });
		await expect.poll(queued).toEqual(['one', 'two', 'four', 'three']);
	});

	it('brings the music back where it stands', async () => {
		await moveToTv();
		tellSonos(now({ index: 2, position_ms: 30_000, state: 'paused' }));
		await shows('three', 'paused');
		tellSonos(now({ state: 'playing' }));
		await shows('three');
		loads.length = 0;
		await sonos.playHere();
		await expect.poll(() => loads.filter((url) => url.endsWith('/three'))).toHaveLength(1);
		await shows('three');
		expect(playerStore.shared).toBeNull();
		expect(playerStore.progress).toBeGreaterThanOrEqual(30);
		expect(queued()).toEqual(['one', 'two', 'three']);
	});

	it('keeps the songs, paused, once someone else plays in the room', async () => {
		await moveToTv();
		tellSonos(now({ state: 'ended', ended_by: 'taken_over', position_ms: 50_000 }));
		await shows('two', 'paused');
		expect(said()).toBe('Something else plays on TV now');
		expect(playerStore.shared).toBeNull();
		expect(playerStore.progress).toBe(50);
		expect(sonos.offer).toBeNull();
	});

	it('goes on here when the room does not take the music', async () => {
		server.use({ [PLAY]: apiError(409, 'SONOS_ROOM_GONE', 'That room is not there right now.') });
		playerStore.playQueue(songs('one'));
		await shows('one');
		await sonos.playIn(KITCHEN);
		expect(said()).toBe('That room is not there right now.');
		await shows('one');
		expect(playerStore.soundsHere).toBe(true);
	});

	it('offers what plays in a room, and joins only on a press', async () => {
		queue = ['one', 'two'];
		tellSonos(now({ index: 1, position_ms: 10_000 }));
		await expect.poll(() => sonos.offer?.room).toBe('TV');
		expect(playerStore.isPlayerVisible).toBe(false);
		sonos.join();
		await shows('two');
		await expect.poll(queued).toEqual(['one', 'two']);
		expect(sonos.offer).toBeNull();
		// Closing the player leaves the room alone.
		playerStore.stop();
		expect(playerStore.isPlayerVisible).toBe(false);
		expect(sonos.offer?.room).toBe('TV');
		sonos.hide();
		expect(sonos.offer).toBeNull();
		expect(server.calls(COMMAND)).toHaveLength(0);
	});

	/** The page closes, `meanwhile` happens, and the page opens again. */
	async function reopen(meanwhile: () => void = () => undefined): Promise<void> {
		// Nothing is let go when a page closes: what the browser remembers stays.
		const stayed = stayedRemote.value;
		stop();
		playerStore.stop();
		queryClient.clear();
		stayedRemote.set(stayed);
		meanwhile();
		stop = sonos.follow('user-1');
		await expect.poll(() => sonos.available).toBe(true);
	}

	it('opens as the remote it was closed as', async () => {
		await moveToTv();
		await reopen(() => now({ index: 2, position_ms: 7000 }));
		await shows('three');
		await expect.poll(queued).toEqual(['one', 'two', 'three']);
		expect(playerStore.shared?.line).toBe('On TV');
		expect(decks.every((deck) => deck.element.paused)).toBe(true);
		await reopen(() => now({ state: 'paused' }));
		await shows('three', 'paused');
		expect(sonos.remote).toBe(true);
		expect(bodies(COMMAND)).toEqual([]);
	});

	it('opens as no remote once it let the room go, or the music there is over', async () => {
		await moveToTv();
		playerStore.stop();
		await reopen();
		expect(sonos.remote).toBe(false);
		expect(sonos.offer?.room).toBe('TV');
		sonos.join();
		await reopen(() => now({ state: 'ended' }));
		expect(sonos.remote).toBe(false);
		// Later music there is not this page's.
		await reopen(() => now({ state: 'playing' }));
		expect(sonos.remote).toBe(false);
		expect(sonos.offer?.room).toBe('TV');
	});

	it('leaves the player alone when something plays here by the time it knows', async () => {
		await moveToTv();
		await reopen(() => playerStore.playQueue(songs('mine')));
		await shows('mine');
		expect(sonos.remote).toBe(false);
		expect(playerStore.soundsHere).toBe(true);
	});

	it('is quiet once a Jam takes the player', async () => {
		await moveToTv();
		const jam: SharedQueue = {
			name: 'Jam',
			Panel: () => ({}),
			line: 'Jam',
			count: 0,
			upcoming: null,
			locked: null,
			playLocked: null,
			takesNext: true,
			passes: () => 0,
			elsewhere: false,
			play: () => true,
			add: () => undefined,
			resume: () => false,
			close: () => false
		};
		playerStore.share(jam);
		sonos.ousted();
		await expect.poll(() => bodies(COMMAND)).toEqual([{ action: 'pause' }]);
		expect(sonos.remote).toBe(false);
		expect(sonos.taken).toBe(true);
	});

	it('takes no older word than the one it has', async () => {
		await moveToTv();
		const old = now({ state: 'paused' });
		tellSonos(now({ index: 2 }));
		await shows('three', 'paused');
		tellSonos(now({ state: 'playing' }));
		tellSonos(old);
		await shows('three');
	});
});
