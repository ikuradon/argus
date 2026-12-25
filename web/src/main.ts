import './app.css';
import { mount } from 'svelte';
import App from './App.svelte';
import { LOAD_FAILED, pickLang, setLang } from './lib/i18n/index.svelte';
import { browserStore, Persist } from './lib/storage';

const target = document.getElementById('app') as HTMLElement;
// the texts first: nothing is drawn in one language and then in another
void setLang(pickLang(new Persist(browserStore()).loadLang(), navigator.languages)).then((ok) => {
  if (ok) mount(App, { target });
  else target.textContent = LOAD_FAILED;
});
