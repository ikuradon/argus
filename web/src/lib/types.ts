// Shapes of docs/api.md (S3 contract) and, as unused slots, of the S4 contract.

/** A JST day (grammar 3; relative words are resolved by the client, lib/dates.ts). */
export type Day = { type: 'iso'; value: { year: number; month: number; day: number } };

export type Reference = { type: 'pubkey' | 'event' | 'address' | 'external'; value: string };

export type Predicate =
  | {
      type: 'word' | 'quote' | 'tag' | 'site' | 'include' | 'language' | 'nsfw' | 'sentiment' | 'domain';
      value: string;
    }
  | {
      type: 'from';
      value: { type: 'pubkey'; value: string } | { type: 'nip05'; value: { name: string; domain: string } };
    }
  | { type: 'mention' | 'reply'; value: Reference }
  | { type: 'kind'; value: number }
  | { type: 'since' | 'until'; value: Day }
  | { type: 'has'; value: 'image' | 'video' | 'url' }
  | { type: 'mode'; value: 'keyword' | 'hybrid' | 'semantic' }
  | { type: 'sort'; value: 'newest' | 'relevance' }
  | { type: 'offset'; value: number }
  | { type: 'live'; value: boolean };

export type Expr =
  | { type: 'and' | 'or'; children: Expr[] }
  | { type: 'not'; child: Expr }
  | { type: 'predicate'; predicate: Predicate }
  // A fragment typed by the user (form / chip edit). It is normalised by the server's
  // parser; the client never interprets it.
  | { type: 'raw'; text: string };

export interface ParseOk {
  grammar_version: number;
  ast: Expr;
  canonical: string;
  warnings: string[];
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
  search_live_access: string;
  ws_max_lifetime: number;
}
