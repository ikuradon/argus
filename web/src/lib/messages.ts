// All user-visible text for API failures lives here. Server `message` strings and relay
// NOTICE text are never shown; only fixed codes map to these strings.

export interface Shown {
  title: string;
  hint?: string;
  retry?: 'auto' | 'manual' | 'restart' | 'none';
}

const BY_CODE: Record<string, Shown> = {
  syntax: { title: '検索式に誤りがあります。', retry: 'none' },
  invalid_value: { title: '検索式の値または上限（256文字・1,024バイト・演算子5個）に誤りがあります。', retry: 'none' },
  positive_required: { title: '検索語、または肯定の条件が必要です。', retry: 'none' },
  invalid_live_placement: {
    title: 'リアルタイムの指定は式全体に1つだけです（否定の中や、OR の枝に単独では置けません）。',
    retry: 'none'
  },
  invalid_date: {
    title: '期間（since: / until:）は YYYY-MM-DD の日付（JST）か、今日・昨日・N日前・今週・先週で指定してください。',
    retry: 'none'
  },
  invalid_offset_placement: {
    title: 'ページの指定（offset:）は式全体に1つだけです（否定の中や、OR の枝に単独では置けません）。',
    retry: 'none'
  },
  offset_requires_websocket: {
    title: 'ページの指定（offset:）は関連度順の検索では使えません。',
    retry: 'none'
  },
  invalid_live_value: { title: 'リアルタイムの値は true か false です。', retry: 'none' },
  invalid_mode_placement: {
    title: 'mode の指定は式全体に1つだけです（否定の中や、OR の枝に単独では置けません）。',
    retry: 'none'
  },
  invalid_sort_placement: {
    title: '並び順（sort:）の指定は式全体に1つだけです（否定の中や、OR の枝に単独では置けません）。',
    retry: 'none'
  },
  unsupported_has_zap: { title: 'has:zap はまだ使えません。', retry: 'none' },
  unsupported_mode: { title: 'この検索モード（意味検索・ハイブリッド）はまだ使えません。', retry: 'none' },
  invalid_request: { title: 'リクエストを処理できませんでした。', retry: 'none' },
  invalid_cursor: { title: '続きを読み込めませんでした。最初から検索し直してください。', retry: 'restart' },
  cursor_expired: { title: '続きの有効期限（約120秒）が切れました。最初から検索し直してください。', retry: 'restart' },
  cursor_generation_unavailable: {
    title: '索引が更新され、続きを同じ状態で読めません。最初から検索し直してください。',
    retry: 'restart'
  },
  query_too_expensive: { title: '検索が重すぎます。条件を絞ってください。', retry: 'none' },
  result_too_large: { title: '結果が大きすぎます。件数を減らしてください。', retry: 'none' },
  live_requires_websocket: {
    title: 'リアルタイムの指定が通常の検索に混ざりました（画面の不具合です）。',
    retry: 'none'
  },
  rate_limited: { title: 'リクエストが多すぎます。', hint: '少し待つと再試行できます。', retry: 'manual' },
  busy: { title: '混み合っています。', hint: '少し待ってから再試行してください。', retry: 'manual' },
  snapshot_unavailable: { title: '索引を読み込めませんでした。少し待ってから再試行してください。', retry: 'manual' },
  request_timeout: { title: '応答が間に合いませんでした。', retry: 'manual' },
  not_acceptable: { title: 'この画面を表示できません。', retry: 'none' }
};

export function showCode(code: string | undefined, status: number): Shown {
  if (code && BY_CODE[code]) return BY_CODE[code] as Shown;
  if (status === 429) return BY_CODE.rate_limited as Shown;
  if (status === 503) return BY_CODE.busy as Shown;
  if (status === 408) return BY_CODE.request_timeout as Shown;
  if (status === 422) return { title: 'この検索は実行できません。', retry: 'none' };
  if (status >= 400 && status < 500) return { title: 'リクエストを処理できませんでした。', retry: 'none' };
  return { title: '接続できませんでした。', retry: 'manual' };
}

/** Relay CLOSED reasons -> classes (relay.ts). Unknown reasons are not shown verbatim. */
/** The search was answered but the server could not keep it open for new posts. */
export const UNAVAILABLE_TEXT: Record<'limit' | 'behind', string> = {
  limit:
    'リアルタイムの枠がいっぱいのため、新着は受け取れません。結果は表示済みです。しばらくしてから再度検索してください。',
  behind:
    'サーバの索引が遅れているため、新着は受け取れません。結果は表示済みです。しばらくしてから再度検索してください。'
};

export const CLOSED_TEXT: Record<string, string> = {
  limit: 'リアルタイムの枠がいっぱいです。しばらくしてから再度お試しください。',
  invalid: 'リアルタイムの指定を受け付けられませんでした（画面の不具合の可能性があります）。',
  unsupported: 'この条件ではリアルタイムを使えません。',
  mismatch: 'リアルタイムの応答が想定と一致しません（画面の不具合の可能性があります）。',
  unknown: 'リアルタイムが停止しました。'
};
