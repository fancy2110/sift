import { getLanguage, setLanguage as persistLanguage, type LanguageTag } from './ipc';
import type { StoreWarning } from './types';
import zh from './locales/zh.json';
import en from './locales/en.json';
import zhTW from './locales/zh-TW.json';
import ja from './locales/ja.json';
import ko from './locales/ko.json';
import hi from './locales/hi.json';
import idLocale from './locales/id.json';
import ru from './locales/ru.json';

export type Locale = LanguageTag;

/// UI language list for the settings, endonym first so a user who does not
/// read the current language can still find theirs.
export const LOCALES: { tag: Locale; native: string; english: string }[] = [
  { tag: 'zh', native: '简体中文', english: 'Simplified Chinese' },
  { tag: 'zh-TW', native: '繁體中文', english: 'Traditional Chinese' },
  { tag: 'en', native: 'English', english: 'English' },
  { tag: 'ja', native: '日本語', english: 'Japanese' },
  { tag: 'ko', native: '한국어', english: 'Korean' },
  { tag: 'hi', native: 'हिन्दी', english: 'Hindi' },
  { tag: 'id', native: 'Bahasa Indonesia', english: 'Indonesian' },
  { tag: 'ru', native: 'Русский', english: 'Russian' },
];

/** Map a persisted tag (including legacy/OS-style variants) to a Locale. */
export function normalizeLocale(tag: string): Locale {
  const raw = tag.trim();
  const exact = LOCALES.find((locale) => locale.tag === raw);
  if (exact) return exact.tag;
  const lower = raw.toLowerCase().replace('_', '-');
  if (lower === 'zh-cn' || lower === 'zh-hans' || lower === 'zh-sg') return 'zh';
  if (lower === 'zh-tw' || lower === 'zh-hk' || lower === 'zh-hant') return 'zh-TW';
  if (lower === 'jp') return 'ja';
  if (lower === 'kr' || lower === 'ko-kr') return 'ko';
  if (lower === 'in') return 'id';
  return 'zh';
}

function applyDocumentLang(tag: Locale) {
  if (typeof document === 'undefined') return;
  // Simplified Chinese needs the region for correct font/style selection.
  document.documentElement.lang = tag === 'zh' ? 'zh-CN' : tag;
}



type ParamValue = string | number;
type Params = Record<string, ParamValue> | ParamValue[];

class I18nState {
  current = $state<Locale>('zh');
}

export const i18n = new I18nState();

export async function initI18n() {
  try {
    i18n.current = normalizeLocale(await getLanguage());
  } catch {
    i18n.current = 'zh';
  }
  applyDocumentLang(i18n.current);
}

export async function setLocale(next: Locale) {
  const previous = i18n.current;
  i18n.current = next;
  applyDocumentLang(next);
  try {
    await persistLanguage(next);
  } catch {
    i18n.current = previous;
    applyDocumentLang(previous);
  }
}

export function t(key: string, params?: Params, fallback?: string): string {
  const template = dictionaries[i18n.current][key] ?? dictionaries.zh[key];
  if (!template) return fallback ?? key;
  if (!params) return template;
  return template.replace(/\{(\w+)\}/g, (match, name: string) => {
    const value = Array.isArray(params) ? params[Number(name)] : params[name];
    return value === undefined || value === null ? '' : String(value);
  });
}

/**
 * Translate a backend message: a bare translation key, or `key|arg|arg`
 * produced by a Rust `format!`. Plain strings that do not look like keys are
 * returned untouched so free-text model output still renders.
 */
const KEY_PATTERN = /^[a-z][a-zA-Z]*(?:\.[a-zA-Z0-9]+)+$/;

function resolveSegment(segment: string): string {
  const bar = segment.indexOf('|');
  const head = bar < 0 ? segment : segment.slice(0, bar);
  if (!KEY_PATTERN.test(head)) return segment;
  if (!(head in dictionaries[i18n.current] || head in dictionaries.zh)) return segment;
  const params =
    bar < 0 ? [] : segment.slice(bar + 1).split('|').map((part) => resolveSegment(part));
  return t(head, params.length > 0 ? params : undefined);
}

export function tr(message: string): string {
  return resolveSegment(message);
}

/** Render a structured load warning reported by the local store. */
export function renderStoreWarning(warning: StoreWarning): string {
  const reason =
    warning.reason.kind === 'schemaMismatch'
      ? t('store.reason.schemaMismatch', [warning.reason.found, warning.reason.expected])
      : t(`store.reason.${warning.reason.kind}`, [warning.reason.message]);
  return t(warning.key, [t(warning.what), reason, warning.backup ?? '']);
}

const dictionaries: Record<Locale, Record<string, string>> = {
  zh,
  'zh-TW': zhTW,
  en,
  ja,
  ko,
  hi,
  id: idLocale,
  ru,
};
