// Client-side budget for the shared per-IP API bucket (120/min, burst 30 on the server).
// A persistent 60/min or less is used by the page; explicit user actions go first.

/** Sanity bound for a server-requested pause (one day); the pause itself is kept as long as asked. */
export const MAX_PAUSE_MS = 24 * 3600 * 1000;

export type Priority = 'user' | 'background';

export interface Clock {
  now(): number;
}

export class RateGate {
  private tokens: number;
  private at: number;
  private pausedUntil = 0;
  private channel: BroadcastChannel | null = null;
  /** Display only: told the absolute end of a pause (own 429 or another tab's). Sending decisions never use it. */
  onPause: ((until: number) => void) | null = null;

  constructor(
    private readonly capacity = 10,
    private readonly perSecond = 1,
    private readonly clock: Clock = { now: () => Date.now() },
    channelName: string | null = 'argus-rate'
  ) {
    this.tokens = capacity;
    this.at = clock.now();
    if (channelName && typeof BroadcastChannel !== 'undefined') {
      try {
        this.channel = new BroadcastChannel(channelName);
        this.channel.onmessage = (e: MessageEvent) => {
          const until = (e.data as { until?: unknown } | null)?.until;
          if (typeof until === 'number' && until > this.pausedUntil && until - clock.now() <= MAX_PAUSE_MS)
            this.pausedUntil = until;
          if (typeof until === 'number' && this.pausedUntil === until) this.onPause?.(until);
        };
      } catch {
        this.channel = null;
      }
    }
  }

  private refill(): void {
    const now = this.clock.now();
    this.tokens = Math.min(this.capacity, this.tokens + ((now - this.at) / 1000) * this.perSecond);
    this.at = now;
  }

  /** Back off after a 429; background work is paused, and other tabs are told. */
  pause(ms: number): void {
    const bounded = Math.min(Math.max(ms, 1000), MAX_PAUSE_MS);
    this.pausedUntil = Math.max(this.pausedUntil, this.clock.now() + bounded);
    this.channel?.postMessage({ until: this.pausedUntil });
    this.onPause?.(this.pausedUntil);
  }

  pausedFor(): number {
    return Math.max(0, this.pausedUntil - this.clock.now());
  }

  /** Milliseconds to wait before a request of this priority may be sent (0 = now). */
  delay(_priority: Priority): number {
    this.refill();
    // A server-requested pause (429 Retry-After) holds explicit actions too, not only background work.
    if (this.pausedFor() > 0) return this.pausedFor();
    if (this.tokens >= 1) return 0;
    return Math.ceil(((1 - this.tokens) / this.perSecond) * 1000);
  }

  /** Takes a token if available now. */
  take(priority: Priority): boolean {
    if (this.delay(priority) > 0) return false;
    this.tokens -= 1;
    return true;
  }

  close(): void {
    this.channel?.close();
  }
}
