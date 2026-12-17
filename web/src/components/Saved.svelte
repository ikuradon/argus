<script lang="ts">
  import { resolveDates } from '../lib/dates';
  import { makeSaved, parseImport, type Saved } from '../lib/storage';

  let {
    items,
    current,
    available,
    onchange,
    onuse,
    onclose
  }: {
    items: Saved[];
    current: string;
    available: boolean;
    onchange: (items: Saved[]) => void;
    onuse: (s: Saved) => void;
    onclose: () => void;
  } = $props();
  let dialog: HTMLDialogElement;
  let name = $state('');
  let message = $state('');
  $effect(() => {
    dialog.showModal();
  });

  function save() {
    if (!current.trim()) {
      message = '保存する検索式がありません。';
      return;
    }
    // relative date words are saved as the days they mean now, like a search or a shared link
    onchange([makeSaved(name.trim(), resolveDates(current)), ...items].slice(0, 100));
    name = '';
    message = '保存しました。';
  }
  function download() {
    const url = URL.createObjectURL(new Blob([JSON.stringify(items, null, 1)], { type: 'application/json' }));
    const a = document.createElement('a');
    a.href = url;
    a.download = 'argus-saved-searches.json';
    a.click();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }
  async function upload(e: Event) {
    const file = (e.currentTarget as HTMLInputElement).files?.[0];
    if (!file) return;
    if (file.size > 256 * 1024) {
      message = 'ファイルが大きすぎます（256 KiB まで）。';
      return;
    }
    const r = parseImport(await file.text());
    if ('error' in r) {
      message = r.error;
      return;
    }
    onchange([...r.items, ...items].slice(0, 100));
    message = `${r.items.length} 件を取り込みました${r.dropped ? `（${r.dropped} 件は無効のため除外）` : ''}。`;
  }
  function rename(s: Saved, value: string) {
    onchange(items.map((i) => (i.id === s.id ? { ...i, name: value.slice(0, 80) } : i)));
  }
</script>

<dialog bind:this={dialog} aria-labelledby="saved-title" {onclose} data-testid="saved">
  <div class="head">
    <h2 id="saved-title">保存した検索</h2>
    <button type="button" onclick={() => dialog.close()} aria-label="閉じる">×</button>
  </div>
  {#if !available}<p class="banner warn">
      このブラウザでは保存できません（ブラウザの保存領域が使えません）。保存は今のタブの間だけ有効です。
    </p>{/if}
  <div class="row grow">
    <input type="text" bind:value={name} placeholder="名前（省略可）" aria-label="保存する名前" maxlength="80" />
    <button type="button" class="primary" onclick={save} data-testid="saved-save">今の式を保存</button>
  </div>
  <p class="state" role="status" data-testid="saved-message">{message}</p>
  <ul class="plain">
    {#each items as s (s.id)}
      <li class="itemrow" data-testid="saved-item">
        <button
          type="button"
          class="grow1"
          onclick={() => {
            onuse(s);
            dialog.close();
          }}
          title={s.q}
        >
          {s.name} <code>{s.q}</code>
        </button>
        <button
          type="button"
          onclick={() => {
            const v = prompt('新しい名前', s.name);
            if (v !== null) rename(s, v);
          }}
        >
          名前
        </button>
        <button type="button" onclick={() => onchange(items.filter((i) => i.id !== s.id))} aria-label="{s.name} を削除">
          削除
        </button>
      </li>
    {:else}
      <li class="state">まだありません。</li>
    {/each}
  </ul>
  <div class="row">
    <button type="button" onclick={download} disabled={items.length === 0}>JSON で書き出す</button>
    <label class="field">JSON を取り込む <input type="file" accept="application/json,.json" onchange={upload} /></label>
  </div>
</dialog>
