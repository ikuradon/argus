<script lang="ts">
  import { ORDER, SINGLE, type FieldName, type FormModel } from '../lib/form';
  import { wordFragment } from '../lib/queryops';
  import type { Expr } from '../lib/types';

  type Token = { at: number; ast: Expr | null };
  let {
    snapshot,
    onapply,
    onreopen,
    onclose
  }: {
    snapshot: { form: FormModel; opaque: number; token: Token };
    onapply: (form: FormModel, token: Token) => boolean;
    onreopen: () => void;
    onclose: () => void;
  } = $props();
  let dialog: HTMLDialogElement;
  // The form is a snapshot of the parse it was opened on (input version + AST); it is never
  // re-derived from a later parse.
  // svelte-ignore state_referenced_locally
  const token = snapshot.token;
  // svelte-ignore state_referenced_locally
  let form = $state<FormModel>(snapshot.form);
  // svelte-ignore state_referenced_locally
  const opaque = snapshot.opaque;
  let refused = $state(false);

  const TITLES: Record<FieldName, string> = {
    all: '語（すべて含む）',
    anyOf: 'いずれかの語（OR）',
    phrases: 'フレーズ（原文どおり）',
    exclude: '除外する語',
    from: '投稿者（npub・hex・name@domain）',
    to: '宛先・言及',
    reply: '返信先',
    kinds: 'kind（数値）',
    tags: 'タグ（t:）',
    since: '開始日（YYYY-MM-DD・今日・昨日・N日前・今週・先週）',
    until: '終了日',
    has: '含む（image / video / url）',
    site: 'サイト（ドメイン）'
  };

  $effect(() => {
    dialog.showModal();
  });
  function add(f: FieldName) {
    form[f].push({ text: '' });
  }
  function drop(f: FieldName, i: number) {
    form[f].splice(i, 1);
  }
  const quoted = (f: FieldName, t: string) =>
    (f === 'all' || f === 'anyOf' || f === 'exclude') && t.trim() !== '' && wordFragment(t).quoted;
</script>

<dialog bind:this={dialog} aria-labelledby="adv-title" {onclose} data-testid="advanced">
  <form
    method="dialog"
    onsubmit={(e) => {
      e.preventDefault();
      if (onapply(form, token)) dialog.close();
      else refused = true;
    }}
  >
    {#if refused}
      <p class="banner error" role="alert" data-testid="advanced-stale">
        式が変わったため、このフォームは反映できません。
        <button type="button" class="link" onclick={onreopen}>開き直す</button>
      </p>
    {/if}
    <div class="head">
      <h2 id="adv-title">詳細検索</h2>
      <button type="button" onclick={() => dialog.close()} aria-label="閉じる">×</button>
    </div>
    {#if opaque > 0}
      <p class="banner warn">
        フォームで表せない条件が {opaque} 個あります。それらは式の同じ位置にそのまま残ります（式の欄で編集してください）。
      </p>
    {/if}
    <div class="grid2">
      {#each ORDER as f (f)}
        <fieldset class="box">
          <legend>{TITLES[f]}</legend>
          {#each form[f] as item, i (i)}
            <div class="itemrow">
              <input type="text" bind:value={item.text} aria-label="{TITLES[f]} {i + 1}" data-field={f} />
              <button type="button" onclick={() => drop(f, i)} aria-label="削除">×</button>
            </div>
            {#if quoted(f, item.text)}<div class="state">引用（原文の一致）として検索されます。</div>{/if}
          {/each}
          {#if !(SINGLE.includes(f) && form[f].length >= 1)}
            <button type="button" onclick={() => add(f)} data-add={f}>＋ 追加</button>
          {/if}
        </fieldset>
      {/each}
    </div>
    <div class="row mt12 end">
      <button type="button" onclick={() => dialog.close()}>キャンセル</button>
      <button type="submit" class="primary" data-testid="advanced-apply">式に反映</button>
    </div>
  </form>
</dialog>
