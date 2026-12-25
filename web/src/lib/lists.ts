// Lists of people (NIP-51 follow sets, kind 30000, and starter packs, kind 39089) that `in:` names:
// what the page shows of one. Who is in a list is read by the server; the page only asks for its
// name and its size, by address, and never for lists nobody named. Every text is a stranger's: it
// is cut, made visible (`sanitize`) and shown as text; the image a list names is never loaded.

import { isHex64, isList, naddrToList } from './bech32';
import type { Asked } from './feeds';
import { cut } from './text';
import type { Nostr } from './types';

export const MAX_LIST_TITLE = 80;
/** The most lists one expression can name, and so the most lookups one search can cause. */
const MAX_WANTED = 8;
/** A lookup that failed is not asked again before this. */
const RETRY_MS = 60_000;

export interface PeopleList {
  title: string;
  /** People the list names in public; the private part is encrypted and never counted. */
  people: number;
}

const tag = (e: Nostr, name: string): string | undefined => e.tags.find((x) => x[0] === name)?.[1];

/** A list as the page shows it: by its title, else by its identifier. */
export function readList(event: Nostr): PeopleList {
  const people = new Set(event.tags.filter((x) => x[0] === 'p' && isHex64(x[1] ?? '')).map((x) => x[1]));
  return { title: cut(tag(event, 'title') || tag(event, 'd') || '', MAX_LIST_TITLE), people: people.size };
}

/** `30000:<hex>:<d>` in its parts, or null when it is no list `in:` takes. */
export function listParts(address: string): { kind: number; pubkey: string; d: string } | null {
  const m = /^(\d{1,5}):([0-9a-f]{64}):(.*)$/su.exec(address);
  const parts = m && { kind: Number(m[1]), pubkey: m[2] as string, d: m[3] as string };
  return parts && isList(parts) ? parts : null;
}

/** `in:` with its value, or a quoted phrase, in which `in:` is a word. */
const IN = /(?<=^|[\s({-])in[:：](?:"([^"\\]*)"|([^\s(){}"]+))|"(?:\\.|[^"\\])*"?/giu;

/** The lists a feed names, each once: `["list", {"addresses": […]}]`, and `in:` in its `searches`. */
export function listsIn(definition: unknown[][], searches: string[]): string[] {
  const named = definition
    .filter((x) => x[0] === 'list')
    .flatMap((x) => x.slice(1))
    .flatMap((x) => (x && typeof x === 'object' ? (x as { addresses?: unknown }).addresses : []))
    .filter((x) => typeof x === 'string');
  const typed = searches
    .flatMap((q) => [...q.matchAll(IN)])
    .map((m) => m[1] ?? m[2] ?? '')
    .map((v) => (v.startsWith('a:') ? v.slice(2) : (naddrToList(v) ?? '')));
  return [...new Set([...named, ...typed])].filter((x) => listParts(x) !== null).slice(0, MAX_WANTED);
}

export interface ListsOptions {
  /** One REQ for exactly these filters; the caller charges the shared budget. */
  read: (filters: Record<string, unknown>[], kinds: number[]) => Promise<Asked>;
  onchange: () => void;
  now?: () => number;
}

/** Names of the lists on the page: one REQ for all that are wanted, kept while the page is open. */
export class Lists {
  private known = new Map<string, PeopleList | null>();
  private failed = new Map<string, number>();
  private queue: string[] = [];
  private busy = false;

  constructor(private readonly o: ListsOptions) {}

  /** What is known of a list; undefined while it is not, or when this relay does not have it. */
  get(address: string): PeopleList | undefined {
    return this.known.get(address) ?? undefined;
  }

  /** Looks up what is not known yet. Replaces what still waited: only what is shown is asked for. */
  want(addresses: string[]): void {
    const now = (this.o.now ?? Date.now)();
    this.queue = [...new Set(addresses)]
      .filter((a) => listParts(a) !== null && !this.known.has(a) && now - (this.failed.get(a) ?? -Infinity) >= RETRY_MS)
      .slice(0, MAX_WANTED);
    void this.run();
  }

  private async run(): Promise<void> {
    if (this.busy) return;
    this.busy = true;
    try {
      while (this.queue.length > 0) {
        const wanted = this.queue.flatMap((address) => {
          const parts = this.known.has(address) ? null : listParts(address);
          return parts ? [{ address, ...parts }] : [];
        });
        this.queue = [];
        if (wanted.length === 0) return;
        // without `search`: the relay answers from its own store, where a list just published already is
        const filters = wanted.map(({ kind, pubkey, d }) => ({
          kinds: [kind],
          authors: [pubkey],
          '#d': [d],
          limit: 1
        }));
        const got = await this.o.read(filters, [30000, 39089]);
        for (const { address, kind, pubkey, d } of wanted) {
          if ('failure' in got) {
            this.failed.set(address, (this.o.now ?? Date.now)());
            continue;
          }
          const mine = got.events.filter((e) => e.kind === kind && e.pubkey === pubkey && (tag(e, 'd') ?? '') === d);
          const newest = mine.reduce<Nostr | null>((x, y) => (x && x.created_at >= y.created_at ? x : y), null);
          this.known.set(address, newest && readList(newest));
        }
        this.o.onchange();
      }
    } finally {
      this.busy = false;
    }
  }
}
