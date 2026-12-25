// The unit tests read the Japanese texts unless they switch (test/i18n.test.ts does).
import { setLang } from '../src/lib/i18n/index.svelte';

await setLang('ja');
