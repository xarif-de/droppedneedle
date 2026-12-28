<!-- The volume of the room that plays, for places the bar's own slider does not reach. -->
<script lang="ts">
	import { Volume2 } from 'lucide-svelte';
	import { playerStore } from '$lib/features/player/state/player.svelte';

	interface Props {
		room: string;
	}

	let { room }: Props = $props();
</script>

<label class="flex min-h-11 items-center gap-2.5">
	<Volume2 class="size-4 shrink-0 text-muted" aria-hidden="true" />
	<input
		type="range"
		class="dn-range min-w-0 flex-1"
		style:--fill="{playerStore.volume}%"
		min="0"
		max="100"
		value={playerStore.volume}
		oninput={(event) => playerStore.setVolume(Number(event.currentTarget.value))}
		aria-label="Volume of {room}"
	/>
	<span class="w-7 text-right font-mono text-xs text-muted tabular-nums" aria-hidden="true">
		{playerStore.volume}
	</span>
</label>
