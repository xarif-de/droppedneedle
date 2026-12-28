<!-- Opens the choice of where the music plays. Not drawn on a server without Sonos. -->
<script lang="ts">
	import { Speaker } from 'lucide-svelte';
	import Popover from '$lib/ui/Popover.svelte';
	import { sonos } from '../state/sonos.svelte';
	import SonosPicker from './SonosPicker.svelte';

	interface Props {
		side?: 'above' | 'below';
	}

	let { side = 'below' }: Props = $props();
</script>

{#if sonos.available}
	<Popover
		look="icon"
		{side}
		icon={Speaker}
		label={sonos.remote ? `Playing on ${sonos.playback?.room ?? 'Sonos'}` : 'Play on a speaker'}
		title="Play on"
		on={sonos.remote}
	>
		{#snippet children(close)}<SonosPicker {close} />{/snippet}
	</Popover>
{/if}
