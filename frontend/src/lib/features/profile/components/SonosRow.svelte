<!--
	Profile > Linked accounts > Sonos: the person's Sonos login in one row.
	Connect leaves for Sonos, which sends the person back to this row with
	what happened. Not drawn while this server has no Sonos, but for an admin,
	who can set it up.
-->
<script lang="ts">
	import {
		createConnectSonosMutation,
		createDisconnectSonosMutation,
		getSonosQuery
	} from '$lib/features/sonos/queries/sonos.svelte';
	import SettingsRow from '$lib/features/settings/components/SettingsRow.svelte';
	import SettingsValue from '$lib/features/settings/components/SettingsValue.svelte';
	import { settingsHref } from '$lib/features/settings/state/settingsPages';
	import { authStore } from '$lib/stores/authStore.svelte';
	import Button from '$lib/ui/Button.svelte';

	const query = getSonosQuery();
	const available = $derived(query.data?.available ?? false);
	const login = $derived(query.data?.login ?? 'none');
	const shown = $derived(!query.data || available || authStore.isAdmin);

	const connect = createConnectSonosMutation();
	const disconnect = createDisconnectSonosMutation();
	let error = $state<string | null>(null);

	async function start() {
		error = null;
		try {
			await connect.mutateAsync();
		} catch {
			error = 'Could not start the Sonos sign-in. Try again.';
		}
	}

	async function unlink() {
		error = null;
		try {
			await disconnect.mutateAsync();
		} catch {
			error = 'Could not disconnect Sonos. Try again.';
		}
	}

	const chip = $derived(
		!query.data || !available
			? null
			: login === 'expired'
				? ({ label: 'Reconnect', tone: 'warning' } as const)
				: login === 'linked'
					? ({ label: 'Linked', tone: 'success' } as const)
					: ({ label: 'Not linked', tone: 'neutral' } as const)
	);
</script>

{#if shown}
	<SettingsRow block="my-sonos" {chip}>
		{#snippet value()}
			{#if !query.data}
				<SettingsValue loading={!query.isError} failed={query.isError} />
			{:else}
				<SettingsValue
					quiet={!available
						? 'Not set up on this server'
						: login === 'expired'
							? 'Sonos asks you to connect again'
							: 'Play your library in your Sonos rooms'}
				/>
			{/if}
		{/snippet}
		{#if !available}
			<p class="text-sm text-muted">
				Sonos needs a key of this server's own first. Add it in
				<a class="link" href={settingsHref('sonos')}>Settings</a>.
			</p>
		{:else}
			<p class="text-sm text-muted">
				Play your library in your Sonos rooms, from here and from your phone. The music keeps
				playing when you close the page. Opens Sonos to approve it.
			</p>
			<div class="flex flex-wrap items-center gap-2">
				{#if login !== 'linked'}
					<Button variant="primary" size="sm" loading={connect.isPending} onclick={start}>
						{login === 'expired' ? 'Reconnect Sonos' : 'Connect Sonos'}
					</Button>
				{/if}
				{#if login !== 'none'}
					<Button variant="outline" size="sm" loading={disconnect.isPending} onclick={unlink}>
						Disconnect
					</Button>
				{/if}
			</div>
		{/if}
		{#if error}<p class="text-sm text-error" role="alert">{error}</p>{/if}
	</SettingsRow>
{/if}
