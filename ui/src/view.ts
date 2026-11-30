import en from './i18n/en.json';
import zh from './i18n/zh-Hans.json';

const dictionaries: Record<string, Record<string, string>> = {en, 'zh-Hans': zh};
let language = 'en';

export function setLanguage(setting: string, system: string) {
  language = (setting === 'system' ? system : setting).startsWith('zh') ? 'zh-Hans' : 'en';
  document.documentElement.lang = language;
}

export function t(key: string, params: Record<string, unknown> = {}) {
  return (dictionaries[language][key] ?? en[key as keyof typeof en] ?? key)
    .replace(/\{(\w+)\}/g, (_, k: string) => String(params[k] ?? ''));
}

export function element<K extends keyof HTMLElementTagNameMap>(tag: K, className = '', text = '') {
  const el = document.createElement(tag);
  if (className) el.className = className;
  if (text) el.textContent = text;
  return el;
}

export function label(control: HTMLElement, description: string) {
  control.setAttribute('aria-label', description);
  control.title = description;
}

export function button(key: string, action: () => void, style = '', display?: string) {
  const el = element('button', style, display ?? t(key));
  el.type = 'button';
  el.onclick = action;
  el.dataset.focus = key;
  if (display !== undefined) label(el, t(key));
  return el;
}

export function checkbox(text: string, on: boolean, action: (checked: boolean) => void, focus: string) {
  const row = element('label', 'check-row');
  const input = element('input');
  input.type = 'checkbox';
  input.checked = on;
  input.dataset.focus = focus;
  input.onchange = () => action(input.checked);
  row.append(input, element('span', '', text));
  return row;
}
