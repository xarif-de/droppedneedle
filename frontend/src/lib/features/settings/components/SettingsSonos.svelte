<!--
	This server's own key at Sonos, the address the speakers reach it at and
	the two addresses to register with the key: the Sonos row on Settings >
	Services. People connect their own Sonos account on their profile.
-->
<script lang="ts">
	import { Copy, ExternalLink, TriangleAlert } from 'lucide-svelte';
	import { profileHref } from '$lib/features/settings/state/settingsPages';
	import {
		createSaveSonosSettingsMutation,
		getSonosSettingsQuery
	} from '$lib/features/settings/queries/SectionSettingsQueries.svelte';
	import { getSonosAddressesQuery } from '$lib/features/sonos/queries/sonos.svelte';
	import Button from '$lib/ui/Button.svelte';
	import Card from '$lib/ui/Card.svelte';
	import { outsideLink } from '$lib/ui/outsideLink';
	import QueryBoundary from '$lib/ui/QueryBoundary.svelte';
	import SaveBar from '$lib/ui/SaveBar.svelte';
	import SecretField from '$lib/ui/SecretField.svelte';
	import { SECRET_MASK } from '$lib/ui/secretMask';
	import { createSettingsSection } from '$lib/ui/settingsSection.svelte';
	import TextField from '$lib/ui/TextField.svelte';
	import ToggleRow from '$lib/ui/ToggleRow.svelte';

	const section = createSettingsSection(getSonosSettingsQuery(), createSaveSonosSettingsMutation());
	const addresses = getSonosAddressesQuery();

	let copied = $state<string | null>(null);

	function copy(address: string) {
		navigator.clipboard
			.writeText(address)
			.then(() => {
				copied = address;
				setTimeout(() => (copied = null), 2000);
			})
			.catch(() => {
				/* clipboard unavailable (insecure context / permission denied) - ignore */
			});
	}
</script>

{#snippet address(label: string, value: string)}
	<div class="flex flex-col gap-1.5">
		<p class="dn-set-kicker">{label}</p>
		<div class="flex items-center gap-2">
			<code class="min-w-0 flex-1 rounded-field bg-base-300 px-2.5 py-1.5 text-xs break-all">
				{value}
			</code>
			<Button
				variant="ghost"
				size="xs"
				pill
				icon={copied === value ? undefined : Copy}
				class="shrink-0"
				aria-label="Copy the {label.toLowerCase()}"
				onclick={() => copy(value)}
			>
				{#if copied === value}Copied{/if}
			</Button>
		</div>
	</div>
{/snippet}

<QueryBoundary query={section} what="the Sonos settings">
	{#snippet children(draft)}
		<div class="flex flex-col gap-4">
			<p class="text-sm text-muted">
				One key for everyone. Each person connects their own Sonos account on their
				<a href={profileHref('my-sonos')} class="link link-primary">profile</a> and plays in their rooms.
			</p>
			<Card variant="note" tone="warning" padding="sm">
				<p class="flex items-start gap-2 text-sm">
					<TriangleAlert class="mt-0.5 size-4 shrink-0 text-warning" aria-hidden="true" />
					<span>
						Speakers fetch the music from this server over the internet, so it needs a public https
						address with a valid certificate that also accepts TLS 1.2.
					</span>
				</p>
			</Card>
			<div class="grid gap-4 md:grid-cols-2">
				<TextField
					label="Key"
					mono
					bind:value={draft.client_id}
					error={section.fieldError('client_id', 'Key')}
				/>
				<SecretField
					label="Secret"
					mask={SECRET_MASK}
					bind:value={draft.client_secret}
					error={section.fieldError('client_secret', 'Secret')}
				/>
			</div>
			<TextField
				label="Speaker address (optional)"
				mono
				placeholder="https://music.example.com"
				help="Where speakers reach this server, if not at its public address."
				bind:value={draft.speaker_address}
				error={section.fieldError('speaker_address', 'Speaker address')}
			/>
			{#if addresses.data}
				{@render address('Redirect URI', addresses.data.redirect)}
				{#if addresses.data.events}
					{@render address('Event callback URL', addresses.data.events)}
				{:else}
					<p class="text-xs text-warning">
						Save a speaker address or state a public address to get the event callback URL.
					</p>
				{/if}
				<p class="text-xs text-muted">Add both to the key at Sonos.</p>
			{/if}
			<a
				href={outsideLink('https://developer.sonos.com/')}
				target="_blank"
				rel="noopener noreferrer"
				class="inline-flex w-fit items-center gap-1 text-xs text-muted hover:text-title"
			>
				<ExternalLink class="size-3" aria-hidden="true" /> Create a control integration for a key and
				secret
			</a>
			<ToggleRow label="Use Sonos" bind:checked={draft.enabled} />
			<SaveBar {...section.bar} />
		</div>
	{/snippet}
</QueryBoundary>
