/**
 * The person's Sonos: whether they can play there, what plays, and what to
 * tell it. The query cache holds this page's one copy of what plays, kept by
 * the server's messages and the answers to this page's own calls alike.
 */
import { createQuery, queryOptions } from '@tanstack/svelte-query';
import { api } from '$lib/api/client';
import { v3 } from '$lib/api/v3/endpoint';
import type { components } from '$lib/api/v3/openapi';
import { connectionsChanged, createAppMutation, sonosChanged } from '$lib/queries/effects';
import { SonosQueryKeyFactory } from '$lib/queries/featureKeys';
import { queryClient, setQueryDataWithPersister } from '$lib/queries/QueryClient';
import { authStore } from '$lib/stores/authStore.svelte';
import { heardServerTime } from '$lib/utils/serverClock';

type Schemas = components['schemas'];
export type SonosStatus = Schemas['SonosStatus'];
export type SonosPlayback = Schemas['SonosPlayback'];
export type SonosRoom = Schemas['SonosRoom'];
export type SonosQueue = Schemas['SonosQueue'];
export type SonosCommand = Schemas['SonosCommand'];

/** The most songs a room is sent. The server takes 1000, but a web application firewall in front of
 *  it counts each one as an argument, and the common limit is 1000 for the whole request. */
export const MOST_SONGS = 900;

export const sonosQueryOptions = (userId: string | undefined) =>
	queryOptions({
		queryKey: SonosQueryKeyFactory.status(userId),
		enabled: Boolean(userId),
		// Never old by itself: the server's messages keep it.
		staleTime: Infinity,
		queryFn: async ({ signal }): Promise<SonosStatus> => {
			const asked = Date.now();
			const status = await api.v3.GET(v3('/api/v3/sonos'), { signal });
			if (status.playback) heardServerTime(status.playback.now_ms, asked);
			// A message may have come while the question was out.
			const held = heldSonos()?.playback;
			const newer = held && status.playback && held.rev > status.playback.rev;
			return newer ? { ...status, playback: held } : status;
		}
	});

const mine = () => SonosQueryKeyFactory.status(authStore.user?.id);
const heldSonos = () => queryClient.getQueryData<SonosStatus>(mine());

export const getSonosQuery = () => createQuery(() => sonosQueryOptions(authStore.user?.id));

/** Takes what plays now, unless this page has heard of something newer. */
export function tellSonos(playback: SonosPlayback): void {
	const held = heldSonos();
	if (!held || (held.playback && playback.rev < held.playback.rev)) return;
	void setQueryDataWithPersister<SonosStatus>(mine(), { ...held, playback });
}

/** Reads it all again, after something this page may have missed. */
export const askSonos = () => queryClient.refetchQueries({ queryKey: mine(), exact: true });

export const getSonosRoomsQuery = () =>
	createQuery(() => ({
		enabled: Boolean(authStore.user?.id),
		queryKey: SonosQueryKeyFactory.rooms(authStore.user?.id),
		// Rooms are grouped and switched off in other apps, which nobody tells us of.
		staleTime: 0,
		retry: false,
		queryFn: ({ signal }: { signal: AbortSignal }) =>
			api.v3.GET(v3('/api/v3/sonos/rooms'), { signal })
	}));

/** An answer names the server's time, which tells how far the song is. */
async function timed<T extends { playback: SonosPlayback }>(answer: Promise<T>): Promise<T> {
	const asked = Date.now();
	const got = await answer;
	heardServerTime(got.playback.now_ms, asked);
	return got;
}

export const playOnSonos = (body: Schemas['SonosPlay']) =>
	timed(api.v3.POST(v3('/api/v3/sonos/play'), body));

export const stopSonos = () => api.v3.DELETE(v3('/api/v3/sonos/play'));

export const commandSonos = (body: SonosCommand) => api.v3.POST(v3('/api/v3/sonos/command'), body);

export const readSonosQueue = (signal: AbortSignal) =>
	api.v3.GET(v3('/api/v3/sonos/queue'), { signal });

export const replaceUpcoming = (body: Schemas['SonosUpcoming']) =>
	api.v3.PUT(v3('/api/v3/sonos/queue/upcoming'), body);

export const addToSonosQueue = (body: Schemas['SonosAdd']) =>
	api.v3.POST(v3('/api/v3/sonos/queue/tracks'), body);

const linkChanged = () => [
	sonosChanged(authStore.user?.id),
	connectionsChanged(authStore.user?.id)
];

/** Leaves for Sonos, which sends the person back to their profile. */
export const createConnectSonosMutation = () =>
	createAppMutation(() => ({
		effects: () => [],
		mutationFn: async () => {
			const { auth_url: page } = await api.v3.GET(v3('/api/v3/sonos/auth'));
			window.location.href = page;
		}
	}));

export const createDisconnectSonosMutation = () =>
	createAppMutation(() => ({
		mutationFn: () => api.v3.DELETE(v3('/api/v3/me/connections/sonos')),
		effects: linkChanged
	}));

/** The addresses an admin registers with the key at Sonos. */
export const getSonosAddressesQuery = () =>
	createQuery(() => ({
		queryKey: SonosQueryKeyFactory.addresses(),
		queryFn: ({ signal }: { signal: AbortSignal }) =>
			api.v3.GET(v3('/api/v3/settings/sonos/addresses'), { signal })
	}));
