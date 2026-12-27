// Shapes of docs/api.md (S3 contract) and, as unused slots, of the S4 contract.

/**
 * A `since:`/`until:` value: a JST day (grammar 3; the client's own relative words such as 今日 are
 * resolved to days, lib/dates.ts), or (grammar 5) an instant with an offset
 * (`2026-12-20T10:00:00+09:00`, canonical with seconds) or a time before now (`-7d`, `-3h`, `-30m`, `-2w`).
 */
export type Day =
  | { type: 'iso'; value: { year: number; month: number; day: number } }
  | { type: 'instant' | 'relative'; value: string };

/** A NIP-05 identifier; a bare domain is `_@domain` (grammar 5). */
export type Nip05 = { type: 'nip05'; value: { name: string; domain: string } };

/** The person `me:` names (grammar 9). */
export type Me = { type: 'me' };

export type Reference = { type: 'pubkey' | 'event' | 'address' | 'external'; value: string };

export type Predicate =
  | {
      type: 'word' | 'quote' | 'tag' | 'site' | 'include' | 'language' | 'sentiment' | 'domain' | 'is' | 'thread';
      value: string;
    }
  | {
      type: 'from' | 'following';
      value: { type: 'pubkey'; value: string } | Nip05 | Me;
    }
  /** `me:<npub>` (grammar 9), a modifier: who `me` is. */
  | { type: 'me'; value: { type: 'pubkey'; value: string } | Nip05 }
  /** `feed:<naddr>` (grammar 9): the address of a named feed (`31890:<hex>:<d>`). */
  | { type: 'feed'; value: string }
  /** `in:<naddr>` (grammar 10): the address of a list of people (`30000:<hex>:<d>`). */
  | { type: 'in'; value: string }
  | { type: 'mention'; value: Reference | Nip05 | Me }
  | { type: 'reply'; value: Reference }
  /** `"A B"~N` (grammar 5; any order since grammar 6): the quote's parts with at most N others between them. */
  | { type: 'near'; value: { text: string; slop: number } }
  /** `nost*` (grammar 6): a word starting with the (normalized) stem. */
  | { type: 'prefix'; value: string }
  /** `t:nos*` (grammar 6): a hashtag starting with the stem, any case. */
  | { type: 'tag_prefix'; value: string }
  /** `A AROUND n B`, `A BEFORE B`, `A -AROUND n B` with phrases or OR groups (grammar 6). */
  | { type: 'proximity'; value: Proximity }
  /** `similar:<hex>` (grammar 6): posts like the given one; one-shot only. */
  | { type: 'similar'; value: string }
  /** Grammar 7: a number or a range of the post's length, proof of work or images. */
  | { type: 'len' | 'pow' | 'images'; value: { min?: number; max?: number } }
  | { type: 'title' | 'emoji' | 'client' | 'via' | 'label' | 'url'; value: string }
  /** `quote:<note|nevent|naddr|hex>` (grammar 7): posts that quote this one. */
  | { type: 'quoting'; value: Reference }
  /** `geo:<geohash>~<radius>` (grammar 7); the radius in metres. */
  | { type: 'geo'; value: { cell: string; radius?: number } }
  /** `likes:>=10` and the like (grammar 8): how many people reacted. */
  | {
      type: 'reactions';
      value: { count: 'likes' | 'reposts' | 'zaps' | 'replies'; at_least: boolean; step: number };
    }
  /** `per_author:N` (grammar 7), a modifier. */
  | { type: 'per_author'; value: number }
  | { type: 'kind'; value: number }
  | { type: 'since' | 'until'; value: Day }
  | { type: 'has'; value: 'image' | 'video' | 'url' | 'audio' | 'cw' | 'emoji' | 'hashtag' }
  | { type: 'mode'; value: 'keyword' | 'hybrid' | 'semantic' }
  | { type: 'sort'; value: Order }
  | { type: 'offset'; value: number }
  | { type: 'live' | 'nsfw'; value: boolean };

/** `sort:`; all but `newest` are one-shot rankings (`top` and `hot`: grammar 8). */
export type Order = 'newest' | 'relevance' | 'top' | 'hot';

export type Term = { type: 'word' | 'quote'; value: string };

export interface Proximity {
  left: Term[];
  right: Term[];
  relation: { type: 'around' | 'not_near'; value: number } | { type: 'before'; value: number | null };
}

export type Expr =
  | { type: 'and' | 'or'; children: Expr[] }
  | { type: 'not'; child: Expr }
  | { type: 'predicate'; predicate: Predicate }
  // A fragment typed by the user (form / chip edit). It is normalised by the server's
  // parser; the client never interprets it.
  | { type: 'raw'; text: string };

/** A word that looks like an operator whose key the grammar does not know (add-ons C). */
export interface UnknownOperator {
  /** The key as typed, without the colon. */
  key: string;
  /** The key and its colon (UTF-8 bytes from the server; UTF-16 in a ParseView). */
  span: { start: number; end: number };
  /** The key it probably means (a typo or a synonym of one). */
  suggestion?: string;
  /** A key planned but not supported yet (`likes:`). */
  planned?: boolean;
}

/** A bare word that also finds the other words of its group (design §5.5). */
export interface Synonyms {
  /** The word (UTF-8 bytes from the server; UTF-16 in a ParseView). */
  span: { start: number; end: number };
  words: string[];
}

export interface ParseOk {
  grammar_version: number;
  ast: Expr;
  canonical: string;
  warnings: string[];
  unknown_operators?: UnknownOperator[];
  synonyms?: Synonyms[];
}

export interface Nostr {
  id: string;
  pubkey: string;
  created_at: number;
  kind: number;
  tags: string[][];
  content: string;
  sig: string;
}

export interface Hit {
  event: Nostr;
  // always null in the WebUI: its searches are REQs, which carry no score (HTTP /api/search does)
  score: number | null;
}

// S4 request slots. Search/profiles and similar are different shapes. `weight` undefined
// (default fusion) and 0 (keyword only) are different requests.
export interface SearchRequest {
  q: string;
  limit?: number;
  cursor?: string;
  weight?: number;
  // The same as `sort:` in q; both and different is 400 sort_conflict.
  sort?: 'newest' | 'relevance';
}
export interface SimilarRequest {
  id: string;
  q?: string;
  limit?: number;
  cursor?: string;
}

export interface Limitation {
  max_limit: number;
  default_limit: number;
  max_subscriptions: number;
  max_subid_length: number;
  max_message_length: number;
  search_live_opt_in: boolean;
  /** Reactions are counted: `likes:` and `sort:top` can be used. */
  reaction_counts?: boolean;
  /** Named feeds can be used: `feed:`. */
  feeds?: boolean;
  /** Lists of people can be used: `in:`. */
  lists?: boolean;
  /** There is a page of public statistics, `/stats`. */
  stats?: boolean;
  search_live_access: string;
  ws_max_lifetime: number;
}
