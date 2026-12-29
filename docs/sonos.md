# Sonos

DroppedNeedle can play your library on Sonos speakers and control what plays there. The speakers fetch the music from your server themselves, so the music goes on when you close the browser.

## Contents

- [What you need](#what-you-need)
- [Setting it up](#setting-it-up)
  - [A separate address for the speakers](#a-separate-address-for-the-speakers)
- [Connecting your account](#connecting-your-account)
- [Playing in a room](#playing-in-a-room)
- [What to expect](#what-to-expect)
- [What Sonos gets to see](#what-sonos-gets-to-see)
- [For apps](#for-apps)
- [When it doesn't work](#when-it-doesnt-work)

## What you need

- Sonos speakers on the current Sonos app (S2), in a Sonos account of yours.
- A server the speakers reach over the internet at an `https` address with a valid certificate. Sonos hands the address on through its cloud, and speakers accept neither plain `http` nor a certificate you signed yourself.
- TLS 1.2 on that address. The speakers don't speak TLS 1.3, so a proxy that allows only 1.3 shuts them out.
- A free key from Sonos, once for the server.

## Setting it up

An admin does this once, under Settings > Services > Sonos.

1. Sign in at [developer.sonos.com](https://developer.sonos.com/) and create a control integration. Any name will do.
2. Copy its key and secret into Settings > Services > Sonos, switch **Use Sonos** on and save.
3. The same page then shows a redirect URI and an event callback URL. Add both to the key at Sonos. The first one lets people sign in, the second one tells DroppedNeedle at once when something changes on a speaker, for example when someone turns the volume up in the Sonos app.

If the page asks for a public address, state it under Settings > Network > Public address.

If a sign-in page of your proxy (Authelia, Authentik and the like) sits in front of DroppedNeedle, let everything under `/sonos/` past it. The speakers and Sonos can't sign in there. DroppedNeedle checks them itself: a speaker needs a key made for the queue it plays, and Sonos signs its messages.

### A separate address for the speakers

**Speaker address** is for servers whose usual address the speakers can't use, for example because it allows only TLS 1.3 or is not open to the internet. Give it a host name that leads to DroppedNeedle, and let that host pass only paths starting with `/sonos/`. Nothing else is asked for there.

## Connecting your account

Each person connects their own Sonos account under Profile > Linked accounts > Sonos and sees only the rooms in it. Two people who connect the same Sonos account both see its rooms, and the one who starts music last has the room.

**Disconnect** stops the music DroppedNeedle plays there and forgets the sign-in.

## Playing in a room

The speaker button in the player opens **Play on**. Pick a room and your queue goes on there from the same spot. From then on the player controls the room: play, pause, next, previous, seeking, volume and picking a song from the queue. Songs you play or add in DroppedNeedle go to the room too.

- **This browser** brings the music back to where you sit.
- **Let the room play on by itself** makes the player yours again, and the room keeps playing.
- Every tab and device of yours can show the same room and control it. A page you close while it controls a room opens with that room again.
- Rooms you grouped in the Sonos app play together. Grouping itself happens in the Sonos app.

If someone starts other music in that room, DroppedNeedle lets go of it and never takes it back by itself.

## What to expect

- Library songs only, up to 900 at once. YouTube, preview, Jellyfin, Navidrome and Plex songs stay out, and DroppedNeedle says how many.
- MP3, FLAC and M4A files go out as they are. Other formats, and anything above 48 kHz, 24 bit or two channels, are converted to FLAC first, so such a song may take a moment to start.
- Music starts within a few seconds. A soundbar that is on the TV takes about ten seconds longer, because Sonos lets go of the TV first.
- Songs follow each other without a gap. Crossfade, even volume and the equalizer belong to the browser and don't reach the speaker. Sonos has its own under the room's settings.
- Shuffle takes the order you see along. The room can't shuffle or repeat by itself.
- Songs count as played and are scrobbled as anywhere else.
- A [Jam](jams.md) plays on a browser or a music app, not on Sonos.

## What Sonos gets to see

Everything you do goes through Sonos's cloud: which room, play and pause, the address of your server and a key that is only good for this one queue. Speakers get title, artist, album, cover and the file from your server. Your DroppedNeedle password and sessions never go there. The key and the sign-ins are stored encrypted, and restoring a backup without its key file means connecting again.

## For apps

A client signed in to the native v3 API uses `/api/v3/sonos` for the state, `/api/v3/sonos/rooms`, `/api/v3/sonos/play`, `/api/v3/sonos/command` and `/api/v3/sonos/queue`. Each change reaches the person's clients as `sonos_changed` on `/api/v3/events/stream`. The contract is in `/openapi.json`. API keys don't reach these routes.

## When it doesn't work

- **The room shows up but stays silent.** The speaker doesn't reach your server. Open `https://<speaker address>/sonos/` from outside your network: DroppedNeedle's 404 means the way is open, a sign-in page or a timeout means it isn't. Then check that the address accepts TLS 1.2.
- **Pausing in the Sonos app shows up only after half a minute.** The event callback URL is missing at Sonos, or your proxy holds it back.
- **"Sonos needs you to connect your account again."** You changed your Sonos password, or took DroppedNeedle's access away. Connect again on your profile.
- **Sonos refuses the sign-in page.** The redirect URI at Sonos is not exactly the one Settings shows.
