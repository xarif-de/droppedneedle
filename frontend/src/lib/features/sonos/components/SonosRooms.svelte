<!-- The person's rooms as they are grouped now, for a pick. -->
<script lang="ts">
	import { Speaker } from 'lucide-svelte';
	import { errorMessage } from '$lib/api/errors';
	import Button from '$lib/ui/Button.svelte';
	import { getSonosRoomsQuery, type SonosRoom } from '../queries/sonos.svelte';

	interface Props {
		/** The room this page plays in, by its group. */
		here: string | null;
		onpick: (room: SonosRoom) => void;
	}

	let { here, onpick }: Props = $props();

	const rooms = getSonosRoomsQuery();
</script>

{#if rooms.data}
	{#each rooms.data as room (room.group_id)}
		<Button
			variant="outline"
			size="sm"
			icon={Speaker}
			active={room.group_id === here}
			aria-pressed={room.group_id === here}
			class="min-h-11 justify-start"
			onclick={() => onpick(room)}
		>
			<span class="truncate">{room.name}</span>
			{#if room.playing && room.group_id !== here}
				<span class="ml-auto text-xs font-normal text-muted">Playing</span>
			{/if}
		</Button>
	{:else}
		<p class="text-sm text-muted">No rooms found. Are the speakers switched on?</p>
	{/each}
{:else if rooms.isError}
	<p class="text-sm text-error" role="alert">
		{errorMessage(rooms.error, "Couldn't read your rooms")}
	</p>
	<Button variant="outline" size="sm" onclick={() => rooms.refetch()}>Try again</Button>
{:else}
	<div class="skeleton h-11 w-full" aria-hidden="true"></div>
	<span class="sr-only" role="status">Looking for your rooms</span>
{/if}
