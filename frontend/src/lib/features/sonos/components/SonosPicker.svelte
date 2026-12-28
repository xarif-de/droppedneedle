<!--
	Where the music plays: this browser, or one of the person's Sonos rooms.
	Picking a room moves the queue there where it stands, and picking this
	browser brings it back. Someone who has not connected Sonos yet is sent to
	their profile.
-->
<script lang="ts">
	import { MonitorSpeaker } from 'lucide-svelte';
	import { profileHref } from '$lib/features/settings/state/settingsPages';
	import Button from '$lib/ui/Button.svelte';
	import { sonos } from '../state/sonos.svelte';
	import SonosRooms from './SonosRooms.svelte';
	import SonosVolume from './SonosVolume.svelte';

	interface Props {
		close: () => void;
	}

	let { close }: Props = $props();

	const linked = $derived(sonos.login === 'linked');
</script>

<div class="flex flex-col gap-2">
	<p class="text-sm font-semibold">Play on</p>
	{#if sonos.taken}
		<p class="text-sm text-muted">A Jam plays on this device. End or leave it to use Sonos.</p>
	{:else if !linked}
		<p class="text-sm text-muted">
			{sonos.login === 'expired'
				? 'Sonos needs you to connect your account again.'
				: 'Connect your Sonos account to play in your rooms.'}
		</p>
		<Button variant="primary" size="sm" href={profileHref('my-sonos')} onclick={close}>
			{sonos.login === 'expired' ? 'Reconnect Sonos' : 'Connect Sonos'}
		</Button>
	{:else}
		<Button
			variant="outline"
			size="sm"
			icon={MonitorSpeaker}
			active={!sonos.remote}
			aria-pressed={!sonos.remote}
			class="min-h-11 justify-start"
			onclick={() => {
				close();
				void sonos.playHere();
			}}
		>
			This browser
		</Button>
		<SonosRooms
			here={sonos.remote ? (sonos.playback?.group_id ?? null) : null}
			onpick={(room) => {
				close();
				void sonos.playIn(room);
			}}
		/>
		{#if sonos.remote && sonos.playback}
			{#if sonos.playback.volume !== null}<SonosVolume room={sonos.playback.room} />{/if}
			<Button
				variant="ghost"
				size="sm"
				onclick={() => {
					close();
					sonos.leavePlaying();
				}}
			>
				Let {sonos.playback.room} play on by itself
			</Button>
		{/if}
	{/if}
</div>
