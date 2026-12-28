<!-- The room's queue in the player's drawer, in place of the person's own. -->
<script lang="ts">
	import QueueRows from '$lib/features/player/components/QueueRows.svelte';
	import { playerStore } from '$lib/features/player/state/player.svelte';
	import { sonos } from '../state/sonos.svelte';
	import SonosVolume from './SonosVolume.svelte';

	const items = $derived(playerStore.queue);
	const current = $derived(playerStore.currentIndex);
	// Until the whole queue is read, the player holds the song playing alone.
	const whole = $derived(sonos.list?.items === items);

	const upcoming = () => [...items.keys()].slice(current + 1);

	function move(from: number, to: number): void {
		const places = upcoming().filter((index) => index !== from);
		places.splice(to - current - 1, 0, from);
		void sonos.arrange(places);
	}
</script>

{#if sonos.playback}
	<div class="border-b border-line px-5 py-2">
		<p class="truncate text-sm font-semibold">Playing on {sonos.playback.room}</p>
		{#if sonos.playback.volume !== null}<SonosVolume room={sonos.playback.room} />{/if}
	</div>
{/if}
<QueueRows
	{items}
	{current}
	playing={playerStore.isPlaying}
	label="Songs on Sonos"
	keyOf={(position) => items[position].entryId ?? position}
	onplay={(position) => playerStore.jumpToTrack(position)}
	onmove={whole ? move : undefined}
	onremove={whole
		? (position) => void sonos.arrange(upcoming().filter((index) => index !== position))
		: undefined}
	removable={(position) => position > current}
/>
