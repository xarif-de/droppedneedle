<!--
	Keeps this page on what the person's Sonos room plays, and says so with a
	pill at the bottom while no player here shows it: "Playing on TV". A press
	makes this page a remote for it. Mounted by the shell once the page has
	settled, for whoever is signed in; it draws nothing without Sonos.
-->
<script lang="ts">
	import { untrack } from 'svelte';
	import { Speaker, X } from 'lucide-svelte';
	import { playerStore } from '$lib/features/player/state/player.svelte';
	import { authStore } from '$lib/stores/authStore.svelte';
	import Button from '$lib/ui/Button.svelte';
	import IconButton from '$lib/ui/IconButton.svelte';
	import { sonos } from '../state/sonos.svelte';

	$effect(() => {
		const userId = authStore.user?.id;
		return userId ? untrack(() => sonos.follow(userId)) : undefined;
	});

	$effect(() => {
		void playerStore.shared;
		untrack(() => sonos.ousted());
	});

	const offer = $derived(sonos.offer);
</script>

{#if offer}
	<div
		class="sonos-pill fixed left-1/2 z-40 flex max-w-[calc(100vw-1.5rem)] -translate-x-1/2 items-center rounded-full border border-line bg-base-200 p-1 shadow-xl"
		class:sonos-pill--player={playerStore.isPlayerVisible}
		role="region"
		aria-label="Sonos"
	>
		<Button variant="ghost" size="sm" pill icon={Speaker} class="min-w-0" onclick={sonos.join}>
			<span class="truncate">
				{offer.state === 'paused' ? 'Paused' : 'Playing'} on {offer.room}{#if offer.track}<span
						class="text-muted"
					>
						&nbsp;· {offer.track.title}
					</span>{/if}
			</span>
		</Button>
		<IconButton size="sm" icon={X} label="Hide" onclick={sonos.hide} />
	</div>
{/if}

<style>
	.sonos-pill {
		bottom: calc(var(--ms-bottom-nav-offset) + 0.75rem);
	}
	/* clear of the bar and the tabs on its top edge */
	.sonos-pill.sonos-pill--player {
		bottom: calc(var(--ms-bottom-nav-offset) + var(--ms-player-height) + 2rem);
	}
</style>
