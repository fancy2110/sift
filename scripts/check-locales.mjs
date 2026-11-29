#!/usr/bin/env node
// Key/placeholder parity check for the shared locale JSON files.
//
// Every locale, including zh and en, is a plain JSON file under
// src/lib/locales. The web UI imports them directly; the native tray reads
// the same files at compile time, so UI and tray text cannot drift apart.
import { readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('..', import.meta.url));
const localesDir = join(root, 'src/lib/locales');
const files = readdirSync(localesDir).filter((file) => file.endsWith('.json')).sort();
if (files.length === 0) {
  console.error('no locale JSON files found');
  process.exit(1);
}

const dictionaries = new Map();
for (const file of files) {
  try {
    dictionaries.set(file.slice(0, -'.json'.length), JSON.parse(readFileSync(join(localesDir, file), 'utf8')));
  } catch (error) {
    console.error(`${file}: invalid JSON: ${error.message}`);
    process.exit(1);
  }
}

function placeholders(value) {
  return [...value.matchAll(/\{(\w+)\}/g)].map((match) => match[1]).sort().join(',');
}

const en = dictionaries.get('en');
if (!en) {
  console.error('en.json is required');
  process.exit(1);
}

// The native tray calls these keys from Rust; make sure every locale has
// them even if a translator starts from a partial file.
const traySource = readFileSync(join(root, 'src-tauri/src/tray.rs'), 'utf8');
const trayKeys = [...new Set([...traySource.matchAll(/tray_text\([^,]+,\s*"(tray\.[^"]+)"/g)].map((m) => m[1]))];
let failures = 0;
for (const [locale, entries] of dictionaries) {
  const missing = [...Object.keys(en)].filter((key) => !(key in entries));
  const extra = [...Object.keys(entries)].filter((key) => !(key in en));
  const badPlaceholders = Object.entries(en).filter(
    ([key, value]) => key in entries && placeholders(entries[key]) !== placeholders(value)
  );
  const empty = Object.keys(entries).filter((key) => String(entries[key]).trim() === '');
  const missingTray = trayKeys.filter((key) => !(key in entries));
  if (missing.length || extra.length || badPlaceholders.length || empty.length || missingTray.length) {
    failures += 1;
    console.error(`${locale}: ${missing.length} missing, ${extra.length} extra, ` +
      `${badPlaceholders.length} placeholder mismatches, ${empty.length} empty`);
    if (missing.length) console.error('  missing:', missing.slice(0, 8).join(', '));
    if (extra.length) console.error('  extra:', extra.slice(0, 8).join(', '));
    for (const [key, value] of badPlaceholders.slice(0, 5)) {
      console.error(`  ${key}: expected {${placeholders(value)}} got {${placeholders(entries[key])}}`);
    }
  } else {
    console.log(`${locale}.json: ok (${Object.keys(entries).length} keys)`);
  }
}

process.exit(failures === 0 ? 0 : 1);
