import type { Failure } from './failureNotes';

/**
 * How the current item is recovering. A failed item is reloaded once (as a transcode when the
 * browser could not read it, and not at all when that was one already), then moved to another
 * source once, without a word, where an original the browser could not read is reloaded once
 * more as a transcode. Then it is counted failed and skipped after a pause, with one message; three
 * failures in a row stop playback. A track that fails soon after starting spends the same steps,
 * and only real playback clears the count. Thirty seconds heard since the last load earns the
 * steps back, so a dropped connection on a long track retries each time. A decode error after
 * that point is the file's, and is not retried: it would fail there again, for ever. A load
 * the server refused (the source asks it why) is reloaded as it was, never as a transcode, and
 * its message says why; a conversion it refused fails as one it is not making.
 *
 * A track the browser cannot play while the server is not converting is never asked for: it
 * fails at once, may still move to another source, and is marked with why.
 *
 * A server that is out of reach or busy is not a failed track: the track and the queue are held
 * and it is tried again (`serverWait`), but never by itself while the listener has it paused; a
 * track that failed for good is not skipped then either. A browser that will not play without a
 * press leaves it paused too.
 */
export type RecoveryPhase = 'idle' | 'loading' | 'retrying' | 'fallingBack' | 'failed';
// A rejoin loads the same track again, after the browser refused it at a join
// or the server could not send it: the same play goes on, so it spends no
// recovery step and keeps what recovery knows. A resume loads the track Play
// is pressed on, restored and not loaded yet, or failed for good.
export type LoadKind = 'fresh' | 'retry' | 'fallback' | 'rejoin' | 'resume';

export interface Recovery {
	phase: RecoveryPhase;
	/** Bumped by every load: a callback from an older load is ignored. */
	generation: number;
	/** The tracks that failed in a row and why; its length is the error count. */
	failed: Failure[];
	/** The current load asked the server for a transcode. */
	transcoded: boolean;
	/** The browser could not read this track's original, so its reloads stay transcodes. */
	directFailed: boolean;
	/** The item moved to another source once already. */
	fellBack: boolean;
	/** The track was brought back and not heard yet: if it fails, none starts in its place. */
	restored: boolean;
	/** Seconds heard since the last load, counted from the player's own progress. */
	heard: number;
	lastPosition: number;
	skipTimer: ReturnType<typeof setTimeout> | null;
}

export const LOAD_PHASE: Record<Exclude<LoadKind, 'rejoin'>, RecoveryPhase> = {
	fresh: 'loading',
	retry: 'retrying',
	fallback: 'fallingBack',
	resume: 'loading'
};

export const createRecovery = (): Recovery => ({
	phase: 'idle',
	generation: 0,
	failed: [],
	transcoded: false,
	directFailed: false,
	fellBack: false,
	restored: false,
	heard: 0,
	lastPosition: 0,
	skipTimer: null
});
