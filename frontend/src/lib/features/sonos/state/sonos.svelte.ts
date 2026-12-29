/**
 * This page as a remote for the person's Sonos room.
 *
 * The room plays by itself; the server knows what, and every page and app of
 * the person's may tell it to do something else. A page becomes a remote only
 * by a press: it picked the room, or "Playing on TV" was clicked. Closed or
 * reloaded as a remote, it opens as one while the room still has music. Its player
 * then shows the room's queue in place of the person's own, silent, and its
 * buttons reach the room (`SharedQueue.remote`). What a button does shows at
 * once and is put right by the server's answer.
 */
import { QueryObserver } from '@tanstack/svelte-query';
import { errorMessage } from '$lib/api/errors';
import { resumeAudioEngine } from '$lib/features/player/playback/audioElement';
import { buildDiscoveryQueueFromLocal } from '$lib/features/player/playback/queueHelpers';
import type { PlaybackState, QueueItem } from '$lib/features/player/playback/types';
import { playerStore } from '$lib/features/player/state/player.svelte';
import { restoreOwnQueue } from '$lib/features/player/state/restoreSession';
import type {
	RemoteControls,
	SharedPlayer,
	SharedQueue
} from '$lib/features/player/state/sharedQueue.svelte';
import { libraryTrackId } from '$lib/features/player/state/skipByRating.svelte';
import { serverEvents } from '$lib/queries/events/dispatcher';
import { muxEventStream } from '$lib/queries/events/MuxEventStream';
import { queryClient } from '$lib/queries/QueryClient';
import { toastStore } from '$lib/stores/toast';
import { createUserChoice } from '$lib/stores/userChoice.svelte';
import { serverNow, serverTimeAt } from '$lib/utils/serverClock';
import SonosTab from '../components/SonosTab.svelte';
import {
	addToSonosQueue,
	askSonos,
	commandSonos,
	MOST_SONGS,
	playOnSonos,
	readSonosQueue,
	replaceUpcoming,
	sonosQueryOptions,
	stopSonos,
	tellSonos,
	type SonosCommand,
	type SonosPlayback,
	type SonosQueue,
	type SonosRoom,
	type SonosStatus
} from '../queries/sonos.svelte';

/** Played songs that go along when a queue moves to a room. */
const EARLIER = 20;
/** Between two words to the room while the volume slider moves, ms. */
const VOLUME_MS = 250;
/** How long the slider's own spot stands before the room's word counts again, ms. */
const VOLUME_HOLD_MS = 2000;

const SOUNDS: Record<SonosPlayback['state'], PlaybackState> = {
	starting: 'loading',
	playing: 'playing',
	buffering: 'buffering',
	paused: 'paused',
	ended: 'paused'
};

/** This browser is a remote, also for the page opened next. */
export const stayedRemote = createUserChoice<boolean>({
	keyPrefix: 'droppedneedle_sonos_remote',
	fallback: false,
	parse: (raw) => raw === 'true'
});

const songs = (count: number) => `${count} song${count === 1 ? '' : 's'}`;

/** Songs with a place to start in them. */
interface Songs {
	ids: string[];
	start: number;
	seconds: number;
}

/** The library's songs of `items`, from a few before the one at `index`; null when none is left to play. */
export function libraryPart(items: QueueItem[], index: number, seconds: number): Songs | null {
	const ids: string[] = [];
	let start = -1;
	let onIt = false;
	items.forEach((item, at) => {
		const id = item.isPreview ? null : libraryTrackId(item);
		if (id === null) return;
		if (at >= index && start < 0) {
			start = ids.length;
			onIt = at === index;
		}
		ids.push(id);
	});
	if (start < 0) return null;
	const from = Math.max(0, start - EARLIER);
	return {
		ids: ids.slice(from, from + MOST_SONGS),
		start: start - from,
		seconds: onIt ? seconds : 0
	};
}

/** The queue as the player holds it. */
interface List {
	queue: string;
	version: number;
	places: number[];
	items: QueueItem[];
}

function createSonos() {
	let status = $state.raw<SonosStatus | null>(null);
	// When the status came, for how far the song is by now.
	let heardAt = 0;
	let remote = $state(false);
	let list = $state.raw<List | null>(null);
	let hidden = $state<string | null>(null);
	let sliding = $state.raw<number | null>(null);
	let player: SharedPlayer | null = null;
	let shown: { entry: string; items: QueueItem[] } | null = null;
	let reading: AbortController | null = null;
	let ticker: ReturnType<typeof setInterval> | undefined;
	let volumeTimer: ReturnType<typeof setTimeout> | undefined;
	let volumeHold: ReturnType<typeof setTimeout> | undefined;
	let volumeDue: number | null = null;
	// The room is being left on purpose: its last word is no news.
	let moving = false;
	// The room has trouble with the song, and this page has said so.
	let troubled = false;
	// The queue the last play here started, for the songs that still come in for it.
	let started: Promise<string | null> = Promise.resolve(null);
	let room = 0;

	const playback = $derived(status?.playback ?? null);

	function seconds(at: SonosPlayback): number {
		// By the server's clock: the stream repeats a message a returning tab missed.
		const now = Date.now();
		const there = serverTimeAt(now);
		const since = there === null ? now - heardAt : there - at.now_ms;
		const gone = at.state === 'playing' ? Math.max(0, since) : 0;
		const spot = (at.position_ms + gone) / 1000;
		return at.track?.duration_seconds ? Math.min(spot, at.track.duration_seconds) : spot;
	}

	function itemOf(track: SonosPlayback['track'], entryId: string): QueueItem {
		const [item] = track
			? buildDiscoveryQueueFromLocal([track])
			: buildDiscoveryQueueFromLocal([
					{
						id: '',
						title: 'No longer in the library',
						artist_name: '',
						album_id: '',
						album_title: '',
						disc_number: 1,
						track_number: 0,
						format: ''
					}
				]);
		return { ...item, entryId };
	}

	const entryOf = (queue: string, place: number) => `sonos:${queue}:${place}`;

	/** Reads the queue once it is another one, or was changed. */
	async function readList(of: SonosPlayback): Promise<void> {
		reading?.abort();
		const own = (reading = new AbortController());
		let queue: SonosQueue;
		try {
			queue = await readSonosQueue(own.signal);
		} catch {
			// The song playing is shown meanwhile; the next word tries again.
			return;
		} finally {
			if (reading === own) reading = null;
		}
		if (own.signal.aborted || !player || queue.queue_id !== of.queue_id) return;
		const tracks = new Map(queue.tracks.map((track) => [track.id, track]));
		const held = new Map(list?.items.map((item) => [item.entryId, item]));
		list = {
			queue: queue.queue_id,
			version: queue.queue_version,
			places: queue.items.map((item) => item.item_id),
			items: queue.items.map((item) => {
				const entry = entryOf(queue.queue_id, item.item_id);
				return held.get(entry) ?? itemOf(tracks.get(item.track_id) ?? null, entry);
			})
		};
		draw();
	}

	/** Shows what the room does in the player. Safe to run again. */
	function draw(): void {
		const now = playback;
		if (!player || !now) return;
		if (now.state === 'ended') return over(now);
		if (now.dormant) return letGo('kept');
		const isIn = list?.queue === now.queue_id;
		if (!isIn || list!.version !== now.queue_version) {
			if (!reading) void readList(now);
		}
		const at = isIn ? list!.places.indexOf(now.item_id) : -1;
		const items =
			at >= 0 ? list!.items : [itemOf(now.track ?? null, entryOf(now.queue_id, now.item_id))];
		const index = Math.max(0, at);
		// Every queue numbers its places from 1.
		const entry = entryOf(now.queue_id, now.item_id);
		const other = shown?.entry !== entry;
		if (other || !shown) {
			player.show(items, index, seconds(now));
		} else {
			if (shown.items !== items && at >= 0) player.list(items, index);
			player.spot(seconds(now));
		}
		if (at >= 0 || other) shown = { entry, items };
		player.sound(SOUNDS[now.state]);
		if (now.failed && !troubled) toastStore.notify(`${now.room} can't play this song`, 'warning');
		troubled = now.failed;
	}

	/** The queue is over in the room: its songs stay in this player, paused where they stood. */
	function over(end: SonosPlayback): void {
		// The queue that took its place follows.
		if (moving || end.ended_by === 'replaced') return;
		letGo('kept');
		const why: Partial<Record<NonNullable<SonosPlayback['ended_by']>, string>> = {
			taken_over: `Something else plays on ${end.room} now`,
			room_gone: `${end.room} is gone`,
			login_expired: 'Sonos needs you to connect your account again',
			unreachable: `${end.room} didn't take the music`
		};
		const said = end.ended_by && why[end.ended_by];
		if (said) toastStore.notify(said, 'info');
	}

	function forget(): void {
		clearInterval(ticker);
		clearTimeout(volumeTimer);
		clearTimeout(volumeHold);
		volumeTimer = volumeHold = undefined;
		reading?.abort();
		reading = player = list = shown = sliding = volumeDue = null;
		remote = false;
		stayedRemote.set(false);
	}

	/** This page stops being a remote. `kept`: the songs are its own queue now, paused. */
	function letGo(how: 'kept' | 'left'): void {
		const had = player;
		const now = playback;
		if (how === 'kept' && had && now) {
			had.spot(seconds(now));
			had.sound('paused');
		}
		forget();
		had?.letGo(how);
	}

	function join(): void {
		if (player || !playback || playback.state === 'ended') return;
		remote = true;
		stayedRemote.set(true);
		hidden = null;
		player = playerStore.share(queue);
		draw();
		ticker = setInterval(() => {
			const now = playback;
			if (now?.state === 'playing' && !document.hidden) player?.spot(seconds(now));
		}, 1000);
	}

	/** The page opens on what it was a remote for, unless that is over or something plays here by now. */
	function rejoin(): void {
		const now = playback;
		const { shared, isPlaying, isBuffering } = playerStore;
		const over = !now || now.state === 'ended' || now.dormant;
		if (over || shared || isPlaying || isBuffering) stayedRemote.set(false);
		else join();
	}

	function sayFailed(error: unknown, fallback: string): void {
		toastStore.notify(errorMessage(error, fallback), 'error');
	}

	/** Tells the room, and shows it done meanwhile. */
	async function tell(command: SonosCommand, shows: Partial<SonosPlayback> = {}): Promise<void> {
		const now = playback;
		if (now)
			tellSonos({
				...now,
				position_ms: Math.round(seconds(now) * 1000),
				now_ms: serverNow(),
				...shows
			});
		try {
			tellSonos(await commandSonos(command));
		} catch (error) {
			sayFailed(error, "Couldn't reach Sonos");
			void askSonos();
		}
	}

	/** Starts songs in a room. Answers whether it does. */
	async function start(where: Pick<SonosRoom, 'household_id' | 'group_id'>, what: Songs) {
		room = what.ids.length;
		const going = playOnSonos({
			household_id: where.household_id,
			group_id: where.group_id,
			track_ids: what.ids,
			start: what.start,
			position_ms: Math.round(what.seconds * 1000)
		});
		started = going.then(
			({ playback: { queue_id: id } }) => id,
			() => null
		);
		try {
			const { playback: now, left_out: out } = await going;
			tellSonos(now);
			join();
			if (out.length > 0) {
				toastStore.notify(`${songs(out.length)} can't play on Sonos and stayed out`, 'info');
			}
			return true;
		} catch (error) {
			sayFailed(error, "Couldn't play on Sonos");
			void askSonos();
			return false;
		}
	}

	const NONE = 'Only songs in your library can play on Sonos';

	const controls: RemoteControls = {
		get volume() {
			return sliding ?? playback?.volume ?? null;
		},
		setVolume(level) {
			if (playback?.volume == null) return;
			volumeDue = sliding = Math.round(level);
			clearTimeout(volumeHold);
			volumeHold = setTimeout(() => (sliding = null), VOLUME_HOLD_MS);
			volumeTimer ??= setTimeout(() => {
				volumeTimer = undefined;
				if (volumeDue !== null) void tell({ action: 'volume', volume: volumeDue });
				volumeDue = null;
			}, VOLUME_MS);
		},
		pause: () => void tell({ action: 'pause' }, { state: 'paused' }),
		next: () => void tell({ action: 'next' }),
		previous: () => void tell({ action: 'previous' }),
		seek: (to) => {
			const position = Math.round(to * 1000);
			void tell({ action: 'seek', position_ms: position }, { position_ms: position });
		},
		jump: (index) => {
			const place = list?.places[index];
			if (place !== undefined) void tell({ action: 'jump', item_id: place });
		},
		append(items) {
			const ids = items.flatMap((item) => libraryTrackId(item) ?? []);
			const fit = ids.slice(0, MOST_SONGS - room);
			room += fit.length;
			// One after the other, and only for the queue they were read for.
			started = started.then(async (id) => {
				if (!id || fit.length === 0) return id;
				try {
					await addToSonosQueue({ queue_id: id, track_ids: fit, next: false });
					return id;
				} catch {
					return null;
				}
			});
			return room < MOST_SONGS;
		}
	};

	const queue: SharedQueue = {
		name: 'Sonos',
		Panel: SonosTab,
		get line() {
			return `On ${playback?.room ?? 'Sonos'}`;
		},
		get count() {
			return Math.max(0, (playback?.count ?? 0) - (playback?.index ?? 0) - 1);
		},
		get upcoming() {
			return this.count;
		},
		locked: null,
		playLocked: null,
		takesNext: true,
		passes: () => 0,
		elsewhere: true,
		remote: controls,
		play(items, earlier) {
			const now = playback;
			const what = libraryPart([...earlier, ...items], earlier.length, 0);
			if (!now || !what || items.length === 0) toastStore.notify(NONE, 'info');
			else void start(now, what);
			return true;
		},
		add(items, next) {
			const ids = items.flatMap((item) => libraryTrackId(item) ?? []).slice(0, MOST_SONGS);
			if (!playback || ids.length === 0) return toastStore.notify(NONE, 'info');
			void addToSonosQueue({ queue_id: playback.queue_id, track_ids: ids, next }).then(
				({ playback: now, left_out: out }) => {
					tellSonos(now);
					const added = ids.length - out.length;
					const where = next ? 'plays next' : 'added';
					const what =
						added === 1 ? `1 song ${where}` : `${songs(added)} ${next ? 'play next' : where}`;
					toastStore.notify(`${what} on ${now.room}`, added > 0 ? 'success' : 'info');
				},
				(error) => {
					sayFailed(error, "Couldn't add to Sonos");
					void askSonos();
				}
			);
		},
		resume() {
			void tell({ action: 'play' }, { state: 'playing' });
			return true;
		},
		close() {
			const name = playback?.room;
			const plays = playback?.state === 'playing';
			letGo('left');
			if (plays) toastStore.notify(`${name} plays on`, 'info');
			return true;
		}
	};

	/** The songs this page has, as a room would play them. */
	function songsHere(): Songs | null {
		const { queue: all, currentIndex, shuffleEnabled, shuffleOrder, progress } = playerStore;
		if (!shuffleEnabled) return libraryPart(all, currentIndex, progress);
		const order = shuffleOrder.map((index) => all[index]);
		return libraryPart(order, shuffleOrder.indexOf(currentIndex), progress);
	}

	return {
		get available(): boolean {
			return status?.available ?? false;
		},
		get login() {
			return status?.login ?? 'none';
		},
		get playback() {
			return playback;
		},
		/** This page's player is a remote for the room. */
		get remote() {
			return remote;
		},
		/** The queue as the player holds it, once read. */
		get list() {
			return list;
		},
		/** Something else than this person's own queue or a room has the player: a Jam. */
		get taken(): boolean {
			return playerStore.shared !== null && !remote;
		},
		/** What a room plays while this page is no remote for it, to be shown here. */
		get offer(): SonosPlayback | null {
			const now = playback;
			const plays = now && now.state !== 'ended' && !now.dormant && now.queue_id !== hidden;
			return plays && !remote && playerStore.shared === null ? now : null;
		},
		hide(): void {
			hidden = playback?.queue_id ?? null;
		},
		join,

		/** Moves what plays here, or in another room, to `where`. Only ever from a press. */
		async playIn(where: SonosRoom): Promise<void> {
			if (remote && playback?.group_id === where.group_id) return;
			const what = songsHere();
			if (!what) return toastStore.notify(NONE, 'info');
			const sounded = !remote && (playerStore.isPlaying || playerStore.isBuffering);
			if (sounded) playerStore.pause();
			const goes = await start(where, what);
			if (!goes && sounded && !remote) playerStore.play();
		},

		/** Brings the music back to this browser. Only ever from a press. */
		async playHere(): Promise<void> {
			if (!remote) return;
			// Now, inside the press, or the browser would keep it silent.
			void resumeAudioEngine();
			const plays = playback?.state !== 'paused';
			moving = true;
			try {
				tellSonos(await stopSonos());
			} catch (error) {
				sayFailed(error, "Couldn't stop Sonos");
				void askSonos();
				return;
			} finally {
				moving = false;
			}
			letGo('kept');
			if (plays) playerStore.play();
		},

		/** The room plays on, and this page has its own queue back. */
		leavePlaying(): void {
			letGo('left');
			void restoreOwnQueue(false);
		},

		/** Puts the songs to come in the order of `places`, indexes of the list; one left out goes. */
		async arrange(places: number[]): Promise<void> {
			const now = playback;
			const had = list;
			if (!now || !had) return;
			const at = had.places.indexOf(now.item_id);
			const kept = [...had.places.keys()].slice(0, at + 1).concat(places);
			list = {
				...had,
				places: kept.map((index) => had.places[index]),
				items: kept.map((index) => had.items[index])
			};
			draw();
			try {
				const { playback: next } = await replaceUpcoming({
					queue_id: now.queue_id,
					after_item_id: now.item_id,
					track_ids: places.map((index) => had.items[index].trackSourceId)
				});
				tellSonos(next);
			} catch (error) {
				sayFailed(error, "Couldn't change the queue");
				if (list?.queue === had.queue) list = { ...had, version: -1 };
				void askSonos();
			}
		},

		/** Follows it for the person signed in. Returns the stop, which leaves nothing for the next one. */
		follow(userId: string): () => void {
			const observer = new QueryObserver(queryClient, sonosQueryOptions(userId));
			let opening = stayedRemote.valueFor(userId);
			const take = ({ data, dataUpdatedAt }: { data?: SonosStatus; dataUpdatedAt: number }) => {
				if (!data || data === status) return;
				heardAt = dataUpdatedAt;
				status = data;
				if (opening) {
					opening = false;
					return rejoin();
				}
				draw();
			};
			const stops = [
				observer.subscribe(take),
				muxEventStream.onMissed(() => void askSonos()),
				serverEvents.on('sonos_changed', ({ playback: now }) => tellSonos(now))
			];
			take(observer.getCurrentResult());
			return () => {
				for (const stop of stops) stop();
				if (player) letGo('left');
				status = null;
				hidden = null;
			};
		},

		/** A Jam took the player: the room is quiet, or two would play. */
		ousted(): void {
			if (!remote || playerStore.shared === queue) return;
			const jam = playerStore.shared !== null;
			forget();
			if (jam) void commandSonos({ action: 'pause' }).then(tellSonos, () => undefined);
		}
	};
}

export const sonos = createSonos();
