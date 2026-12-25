<script lang="ts">
  import Icon from './Icon.svelte';
  import { store } from '../store.svelte';
  import { formatSize } from '../format';
  import { fade, fly } from 'svelte/transition';
  import { cubicOut } from 'svelte/easing';
  import { LOCALES, i18n, setLocale, t, tr, type Locale } from '../i18n.svelte';

  import type { AiProfile, AiWireApi } from '../types';
  import { aiPrompt } from '../ipc';

  function listIn(_el: Element, { index }: { index: number }) {
    return {
      duration: 300,
      delay: Math.min(index, 8) * 30,
      easing: cubicOut,
      css: (tm: number) =>
        `opacity:${tm};transform:translateY(${(12 * (1 - tm)).toFixed(1)}px)`
    };
  }

  // ---- AI profiles ----
  type HeaderRow = { name: string; value: string; savedName?: string };
  let headers = $state<HeaderRow[]>([]);
  let keyMode = $state(true);
  let wireApi = $state<AiWireApi>('chat');
  let originalEndpoint = $state('');
  let validation = $state('');
  let testing = $state(false);

  function retained(row: HeaderRow) {
    return row.savedName?.toLowerCase() === row.name.toLowerCase()
      && originalEndpoint === editor.endpoint.trim();
  }

  // Native single-line inputs would silently strip CR/LF on paste.
  function checkHeaderPaste(event: ClipboardEvent) {
    if (/[\p{Cc}\u2028\u2029]/u.test(event.clipboardData?.getData('text') ?? '')) {
      event.preventDefault();
      validation = t('err.aiHeadersInvalid');
    }
  }

  function validHeaders() {
    const names = new Set<string>();
    const reserved = /^(?:proxy-.*|host|content-length|connection|transfer-encoding|te|trailer|upgrade|keep-alive|expect|content-type|content-encoding|accept-encoding|anthropic-version)$/;
    return headers.length > 0 && headers.every(row => {
      const name = row.name.toLowerCase();
      if (!/^[!#$%&'*+.^_`|~0-9a-z-]+$/.test(name) || reserved.test(name) || names.has(name)) return false;
      names.add(name);
      return (row.value === '' && retained(row)) || (!!row.value.trim() && !/[\p{Cc}\u2028\u2029]/u.test(row.value));
    });
  }

  function closeEditor() {
    editorOpen = false;
    editor.token = '';
    headers = [];
    validation = '';
  }

  async function testProfile() {
    if (testing || !store.aiConfig?.enabled || !store.aiConfig.hasToken) return;
    testing = true;
    try {
      const reply = await aiPrompt('Reply only with OK.');
      store.toast(t(reply.trim() ? 'settings.aiTestOk' : 'err.aiRoutineParse'));
    } catch (error) {
      store.toastError(tr(String(error)));
    } finally {
      testing = false;
    }
  }

  let editorOpen = $state(false);
  let editor = $state({
    id: '',
    name: '',
    provider: '',
    endpoint: '',
    model: '',
    token: '',
    hasToken: false
  });
  let clearToken = $state(false);
  let saving = $state(false);
  let promptDraft = $state('');
  let protectDraft = $state('');

  function addProtected() {
    const path = protectDraft.trim();
    if (!path.startsWith('/') || store.protectedPaths.includes(path)) return;
    void store.saveProtectedPaths([...store.protectedPaths, path]);
    protectDraft = '';
  }
  let presetLabel = $state('');
  let promptSynced = false;
  $effect(() => {
    if (store.settingsOpen && !promptSynced) {
      promptDraft = store.aiConfig?.analysisPrompt ?? '';
      promptSynced = true;
    }
    if (!store.settingsOpen) {
      promptSynced = false;
      closeEditor();
    }
  });

  async function savePrompt() {
    await store.saveAiPrompt(promptDraft);
  }

  // Local mirror of the scheduled hour. `bind:value` on a <select> needs a
  // state variable; binding the store property directly would not select the
  // matching <option> reliably (the attribute is applied before options
  // exist), which left the picker visibly empty.
  let scheduledHour = $state(store.scheduledHour);
  $effect(() => {
    scheduledHour = store.scheduledHour;
  });

  const presets = [
    {
      label: 'settings.aiPresetArk',
      provider: 'ark',
      endpoint: 'https://ark.cn-beijing.volces.com/api/v3/chat/completions',
    },
    {
      // Agent Plan keys (`ark-...`) are rejected by /api/v3; the plan
      // gateway lives under /api/plan/v3 and routes through ark-code-latest.
      label: 'settings.aiPresetArkPlan',
      provider: 'ark',
      endpoint: 'https://ark.cn-beijing.volces.com/api/plan/v3/chat/completions',
      model: 'ark-code-latest',
    },
    {
      label: 'settings.aiPresetOpenai',
      provider: 'openai',
      endpoint: 'https://api.openai.com/v1/chat/completions',
      model: 'gpt-4o',
    },
    {
      // Official docs: base_url https://api.deepseek.com, route
      // /chat/completions, model deepseek-flash.
      label: 'settings.aiPresetDeepseek',
      provider: 'deepseek',
      endpoint: 'https://api.deepseek.com/chat/completions',
      model: 'deepseek-flash',
    },
    {
      label: 'settings.aiPresetOllama',
      provider: 'ollama',
      endpoint: 'http://localhost:11434/v1/chat/completions',
      model: 'llama3.1',
    },
    {
      label: 'settings.aiPresetOpenrouter',
      provider: 'openrouter',
      endpoint: 'https://openrouter.ai/api/v1/chat/completions',
    },
    {
      label: 'settings.aiPresetSiliconflow',
      provider: 'siliconflow',
      endpoint: 'https://api.siliconflow.cn/v1/chat/completions',
      model: 'deepseek-ai/DeepSeek-V3',
    },
    {
      // Anthropic uses /v1/messages with x-api-key, not the OpenAI route; the
      // model must be one the account can access.
      label: 'settings.aiPresetClaude',
      provider: 'anthropic',
      endpoint: 'https://api.anthropic.com/v1/messages',
    },
  ];

  function startProfile() {
    keyMode = true;
    wireApi = 'chat';
    originalEndpoint = '';
    headers = [];
    validation = '';
    presetLabel = 'settings.aiPresetDeepseek';
    editor = {
      id: '',
      name: '',
      provider: 'deepseek',
      endpoint: 'https://api.deepseek.com/chat/completions',
      model: 'deepseek-flash',
      token: '',
      hasToken: false
    };
    clearToken = false;
    editorOpen = true;
  }

  function editProfile(profile: AiProfile) {
    validation = '';
    keyMode = profile.requiresOpenaiAuth !== false;
    wireApi = profile.wireApi ?? (profile.provider === 'anthropic' ? 'anthropic' : 'chat');
    originalEndpoint = profile.endpoint;
    headers = (profile.headerNames ?? []).map(name => ({ name, savedName: name, value: '' }));
    const match = presets.find(
      (item) => item.provider === profile.provider && item.endpoint === profile.endpoint
    );
    presetLabel = match?.label ?? '';
    editor = {
      id: profile.id,
      name: profile.name,
      provider: profile.provider,
      endpoint: profile.endpoint,
      model: profile.model,
      token: '',
      hasToken: keyMode && profile.hasToken
    };
    clearToken = false;
    editorOpen = true;
  }

  function applyPreset(preset: (typeof presets)[number]) {
    presetLabel = preset.label;
    editor.provider = preset.provider;
    wireApi = preset.provider === 'anthropic' ? 'anthropic' : 'chat';
    editor.endpoint = preset.endpoint;
    // Presets that do not name a model clear the field instead of leaving a
    // model from a different provider (ARK needs an ep-... or model ID).
    editor.model = preset.model ?? '';
    if (!editor.name.trim()) editor.name = t(preset.label);
  }

  async function saveProfile() {
    if (saving) return;
    validation = '';
    if (!editor.model.trim() || !/^https?:\/\//i.test(editor.endpoint.trim())) {
      validation = t('err.aiEndpointRequired');
      return;
    }
    if (!keyMode && !validHeaders()) {
      validation = t('err.aiHeadersInvalid');
      return;
    }
    saving = true;
    const token = !keyMode ? undefined : clearToken ? '' : editor.token !== '' ? editor.token : undefined;
    const ok = await store.saveAiProfile(
      {
        id: editor.id || null,
        name: editor.name,
        provider: editor.provider,
        endpoint: editor.endpoint,
        model: editor.model,
        wireApi,
        requiresOpenaiAuth: keyMode,
        headers: keyMode ? [] : headers.map(row => ({ name: row.name, value: row.value || null }))
      },
      token
    );
    saving = false;
    if (ok) closeEditor();
  }

  function providerLabel(provider: string, endpoint: string) {
    const preset =
      presets.find((item) => item.endpoint === endpoint) ??
      presets.find((item) => item.provider === provider);
    return preset ? t(preset.label) : t('settings.aiProviderCustom');
  }

  function endpointHost(endpoint: string) {
    return endpoint.replace(/^https?:\/\//, '').split('/')[0];
  }

  async function save() {
    if (saving) return;
    saving = true;
    await store.setAiLanguage(i18n.current);
    saving = false;
    store.settingsOpen = false;
  }
</script>

{#if store.settingsOpen}
  <button
    type="button"
    aria-label={t('common.close')}
    class="set-backdrop"
    in:fade={{ duration: 180 }}
    out:fade={{ duration: 140 }}
    onclick={() => (store.settingsOpen = false)}
  ></button>

  <div
    class="set-sheet"
    role="dialog"
    aria-label={t('settings.title')}
    in:fly={{ y: 24, duration: 300, easing: cubicOut }}
    out:fly={{ y: 16, duration: 180 }}
  >
    <header class="set-head">
      <div>
        <h2 class="set-title">{t('settings.title')}</h2>
        <p class="set-sub">{t('settings.sub')}</p>
      </div>
      <button
        type="button"
        class="btn-icon"
        aria-label={t('common.close')}
        onclick={() => (store.settingsOpen = false)}
      >
        <Icon name="x" size={15} />
      </button>
    </header>

    <div class="set-scroll">
      <p class="set-section-label">{t('settings.general')}</p>

      <div class="set-card">
        <div class="set-card-info">
          <p class="set-card-title">{t('settings.language')}</p>
          <p class="set-card-desc">{t('settings.languageDesc')}</p>
        </div>
        <select
          class="lang-select"
          aria-label={t('settings.language')}
          onchange={(event) =>
            setLocale(event.currentTarget.value as Locale)}
        >
          {#each LOCALES as locale (locale.tag)}
            <option value={locale.tag} selected={i18n.current === locale.tag}>
              {locale.native}
            </option>
          {/each}
        </select>
      </div>

      <p class="set-section-label" style="margin-top: 22px">{t('settings.ai')}</p>

      <div class="set-group">
        <div class="set-card">
        <div class="set-card-info">
          <p class="set-card-title">{t('settings.aiEnableTitle')}</p>
          <p class="set-card-desc">{t('settings.aiEnableDesc')}</p>
        </div>
        <button
          type="button"
          class="switch"
          class:switch-on={store.aiConfig?.enabled}
          role="switch"
          aria-label={t('settings.aiEnableTitle')}
          aria-checked={store.aiConfig?.enabled}
          onclick={() => store.setAiEnabled(!store.aiConfig?.enabled)}
        >
          <span class="switch-knob"></span>
        </button>
        </div>

        <div class="set-card ai-config-cell">
        <p class="ai-label">{t('settings.aiProfiles')}</p>
        <div class="ai-profiles">
          {#each store.aiConfig?.profiles ?? [] as profile (profile.id)}
            <div
              class="ai-profile"
              class:ai-profile-on={store.aiConfig?.activeProfile === profile.id}
            >
              <button
                type="button"
                class="ai-profile-main"
                aria-pressed={store.aiConfig?.activeProfile === profile.id}
                onclick={() => store.selectAiProfile(profile.id)}
              >
                <span
                  class="ai-radio"
                  class:ai-radio-on={store.aiConfig?.activeProfile === profile.id}
                ></span>
                <span class="ai-profile-text">
                  <span class="ai-profile-name">
                    {profile.name}
                    <span class="ai-tag">{providerLabel(profile.provider, profile.endpoint)}</span>
                  </span>
                  <span class="ai-profile-meta">
                    {endpointHost(profile.endpoint)} · {profile.model}{profile.wireApi === 'responses' ? ' · Responses' : ''}
                  </span>
                </span>
              </button>
              <span class="ai-key-chip" class:ai-key-ok={profile.hasToken}>
                {profile.requiresOpenaiAuth === false && profile.hasToken
                  ? t('settings.aiHeaders') : profile.hasToken ? t('settings.aiKeySaved') : t('settings.aiKeyMissing')}
              </span>
              <button
                type="button"
                class="ai-mini"
                aria-label={t('settings.aiEditProfile')}
                title={t('settings.aiEditProfile')}
                onclick={() => editProfile(profile)}
              >
                <Icon name="sliders" size={12} />
              </button>
              <button
                type="button"
                class="ai-mini ai-mini-danger"
                aria-label={t('settings.aiDeleteProfile')}
                title={t('settings.aiDeleteProfile')}
                onclick={() => store.deleteAiProfile(profile.id)}
              >
                <Icon name="trash" size={12} />
              </button>
            </div>
          {/each}
          <button type="button" class="ai-add" onclick={startProfile}>
            + {t('settings.aiAddProfile')}
          </button>
        </div>

        {#if store.aiConfig?.hasToken && store.aiConfig.enabled && !editorOpen}
          <button class="ai-add ai-test" type="button" disabled={testing} onclick={testProfile}>
            {t('settings.aiTest')}{testing ? '…' : ''}
          </button>
        {/if}
        {#if editorOpen}
          <div class="ai-editor" oninput={() => (validation = '')}>
            <p class="ai-label">{t('settings.aiProvider')}</p>
            <select
              class="ai-input"
              aria-label={t('settings.aiProvider')}
              value={presetLabel}
              onchange={(event) => {
                presetLabel = event.currentTarget.value;
                const preset = presets.find((item) => item.label === presetLabel);
                if (preset) applyPreset(preset);
                else {
                  editor.provider = 'custom';
                  editor.endpoint = '';
                  editor.model = '';
                }
              }}
            >
              <option value="">{t('settings.aiPresetCustom')}</option>
              {#each presets as preset (preset.label)}
                <option value={preset.label}>{t(preset.label)}</option>
              {/each}
            </select>

            <p class="ai-label">{t('settings.aiName')}</p>
            <input
              type="text"
              class="ai-input"
              placeholder={t('settings.aiNamePh')}
              bind:value={editor.name}
              autocomplete="off"
            />

            <p class="ai-label">{t('settings.aiWire')}</p>
            <select class="ai-input ai-wire" aria-label={t('settings.aiWire')} value={wireApi}
              onchange={(event) => {
                wireApi = event.currentTarget.value as AiWireApi;
                const suffix = { chat: 'chat/completions', responses: 'responses', anthropic: 'messages' }[wireApi];
                editor.endpoint = editor.endpoint.replace(/\/(chat\/completions|responses|messages)\/?(?=[?#]|$)/i, '/' + suffix);
              }}>
              <option value="chat">Chat Completions</option>
              <option value="responses">Responses</option>
              <option value="anthropic">Anthropic Messages</option>
            </select>

            <p class="ai-label">{t('settings.aiEndpoint')}</p>
            <input
              type="text"
              class="ai-input"
              placeholder={wireApi === 'responses' ? 'https://example.com/responses' : t('settings.aiEndpointPh')}
              bind:value={editor.endpoint}
              spellcheck="false"
              autocomplete="off"
            />

            <p class="ai-label">{t('settings.aiModel')}</p>
            <input
              type="text"
              class="ai-input"
              placeholder={t('settings.aiModelPh')}
              bind:value={editor.model}
              spellcheck="false"
              autocomplete="off"
            />

            <p class="ai-label">{t('settings.aiAuth')}</p>
            <select class="ai-input ai-auth" aria-label={t('settings.aiAuth')} value={keyMode ? 'key' : 'headers'}
              onchange={(event) => {
                keyMode = event.currentTarget.value === 'key';
                validation = '';
                if (!keyMode && !headers.length) headers = [{ name: '', value: '' }];
              }}>
              <option value="key">API Key</option>
              <option value="headers">{t('settings.aiHeaders')}</option>
            </select>
            {#if store.aiConfig?.profiles.some(p => p.id === editor.id && (p.requiresOpenaiAuth !== false) !== keyMode)}
              <p class="ai-consent">{t('settings.aiAuthSwitch')}</p>
            {/if}
            {#if keyMode}
              <p class="ai-label">
                {t('settings.aiToken')}
                <span class="ai-token-state" class:ai-token-ok={editor.hasToken && !clearToken}>
                  {editor.hasToken && !clearToken
                    ? t('settings.aiTokenSaved')
                    : t('settings.aiTokenNone')}
                </span>
              </p>
              <input
                type="password"
                class="ai-input"
                placeholder={t('settings.aiTokenPh')}
                bind:value={editor.token}
                spellcheck="false"
                autocomplete="off"
              />
              {#if editor.hasToken}
                <label class="ai-clear">
                  <input type="checkbox" bind:checked={clearToken} />
                  {t('settings.aiTokenClear')}
                </label>
              {/if}
            {:else}
              <p class="ai-consent">{t('settings.aiHeaderHint')}</p>
              {#each headers as row, index}
                <div class="ai-header-row">
                  <input class="ai-input" type="text" placeholder={t('settings.aiHeaderName')}
                    aria-label={t('settings.aiHeaderName')} autocomplete="off" autocapitalize="none"
                    spellcheck="false" onpaste={checkHeaderPaste} bind:value={row.name} />
                  <input class="ai-input" type="password" aria-label={t('settings.aiHeaderValue')}
                    placeholder={retained(row) ? '••••••••' : t('settings.aiHeaderValue')}
                    autocomplete="new-password" spellcheck="false" onpaste={checkHeaderPaste} bind:value={row.value} />
                  <button class="ai-mini ai-mini-danger" type="button" aria-label={t('settings.aiHeaderRemove')}
                    onclick={() => headers.splice(index, 1)}><Icon name="trash" size={12} /></button>
                </div>
              {/each}
              <button class="ai-add ai-header-add" type="button" onclick={() => headers.push({ name: '', value: '' })}>
                + {t('settings.aiHeaderAdd')}
              </button>
            {/if}
            {#if validation}<p role="alert" class="ai-validation">{validation}</p>{/if}

            <div class="ai-editor-actions">
              <button type="button" class="btn btn-ghost btn-sm" onclick={closeEditor}>
                {t('settings.ruleCancel')}
              </button>
              <button type="button" class="btn btn-sm" disabled={saving} onclick={saveProfile}>
                {t('settings.aiProfileSave')}
              </button>
            </div>
          </div>
        {/if}

        <p class="ai-consent">{t('settings.aiConsent')}</p>
        </div>
      <div class="set-card">
        <div class="set-card-info">
          <p class="set-card-title">{t('settings.scheduledAutoTitle')}</p>
          <p class="set-card-desc">{t('settings.scheduledAutoDesc')}</p>
        </div>
        <button
          type="button"
          class="switch"
          class:switch-on={store.scheduledAutoExecute}
          role="switch"
          aria-label={t('settings.scheduledAutoTitle')}
          aria-checked={store.scheduledAutoExecute}
          onclick={() =>
            store.saveScheduled(
              store.scheduledOn,
              store.scheduledHour,
              !store.scheduledAutoExecute
            )}
        >
          <span class="switch-knob"></span>
        </button>
      </div>

      <div class="set-card ai-prompt-card">
        <p class="set-card-title">{t('settings.aiPromptTitle')}</p>
        <p class="ai-consent">{t('settings.aiPromptDesc')}</p>
        <textarea
          class="ai-input ai-prompt"
          rows="3"
          bind:value={promptDraft}
          placeholder={t('settings.aiPromptPh')}
          spellcheck="false"
        ></textarea>
        <div class="ai-editor-actions">
          <button type="button" class="btn btn-sm" disabled={saving} onclick={savePrompt}>
            {t('settings.aiPromptSave')}
          </button>
        </div>
      </div>
      </div>

      <p class="set-section-label" style="margin-top: 22px">{t('settings.automation')}</p>

      <div class="set-group">

        <div class="set-card">
          <div class="set-card-info">
            <p class="set-card-title">{t('settings.dailyTitle')}</p>
            <p class="set-card-desc">{t('settings.dailyDesc')}</p>
          </div>
          <button
            type="button"
            class="switch"
            class:switch-on={store.autoOn}
            role="switch"
            aria-label={t('settings.dailyTitle')}
            aria-checked={store.autoOn}
            onclick={() => store.toggleAuto()}
          >
            <span class="switch-knob"></span>
          </button>
        </div>

        <div class="set-card">
          <div class="set-card-info">
            <p class="set-card-title">{t('settings.scheduledTitle')}</p>
            <p class="set-card-desc">{t('settings.scheduledDesc')}</p>
          </div>
          <div class="sched-controls">
            <select
              class="sched-time"
              aria-label={t('settings.scheduledTime')}
              bind:value={scheduledHour}
              disabled={!store.scheduledOn}
              onchange={() =>
                store.saveScheduled(store.scheduledOn, Number(scheduledHour))}
            >
              {#each Array.from({ length: 24 }, (_, h) => h) as h}
                <option value={h}>{String(h).padStart(2, '0')}:00</option>
              {/each}
            </select>
            <button
              type="button"
              class="switch"
              class:switch-on={store.scheduledOn}
              role="switch"
              aria-label={t('settings.scheduledTitle')}
              aria-checked={store.scheduledOn}
              onclick={() => store.saveScheduled(!store.scheduledOn, scheduledHour)}
            >
              <span class="switch-knob"></span>
            </button>
          </div>
        </div>

        <div class="set-card">
          <div class="set-card-info">
            <p class="set-card-title">{t('settings.cleanupMethodTitle')}</p>
            <p class="set-card-desc">{t('settings.cleanupMethodDesc')}</p>
          </div>
          <select
            class="sched-time"
            aria-label={t('settings.cleanupMethodTitle')}
            value={store.cleanupMethod}
            onchange={(event) =>
              void store.saveCleanupMethod(
                event.currentTarget.value === 'delete' ? 'delete' : 'trash'
              )}
          >
            <option value="trash">{t('settings.cleanupMethodTrash')}</option>
            <option value="delete">{t('settings.cleanupMethodDelete')}</option>
          </select>
        </div>

        <div class="set-card ai-config-cell">
          <div class="set-card-info">
            <p class="set-card-title">{t('settings.protectTitle')}</p>
            <p class="set-card-desc">{t('settings.protectDesc')}</p>
          </div>
          <div class="protect-chips">
            {#each store.protectedPaths as path (path)}
              <span class="protect-chip">
                {path}
                <button
                  type="button"
                  class="protect-x"
                  aria-label={t('settings.protectRemove', [path])}
                  onclick={() =>
                    void store.saveProtectedPaths(
                      store.protectedPaths.filter((item) => item !== path)
                    )}
                >
                  ×
                </button>
              </span>
            {:else}
              <span class="protect-empty">{t('settings.protectEmpty')}</span>
            {/each}
          </div>
          <form
            class="protect-add"
            onsubmit={(event) => {
              event.preventDefault();
              addProtected();
            }}
          >
            <input
              class="ai-input"
              type="text"
              bind:value={protectDraft}
              placeholder="/Users/you/Documents"
              spellcheck="false"
            />
            <button type="submit" class="btn btn-sm">{t('settings.protectAdd')}</button>
          </form>
        </div>
      </div>

    </div>

    <footer class="set-foot">
      <button type="button" class="set-save" disabled={saving} onclick={save}>
        {saving ? '…' : t('settings.save')}
      </button>
    </footer>
  </div>
{/if}

<style>
  .set-backdrop {
    position: fixed;
    inset: 0;
    z-index: 40;
    border: none;
    background: oklch(0 0 0 / 0.42);
    backdrop-filter: blur(3px);
    -webkit-backdrop-filter: blur(3px);
    cursor: default;
  }
  .set-sheet {
    position: fixed;
    z-index: 41;
    left: 50%;
    top: 50%;
    transform: translate(-50%, -50%);
    width: min(560px, calc(100vw - 40px));
    max-height: min(720px, calc(100vh - 48px));
    display: flex;
    flex-direction: column;
    border-radius: 18px;
    border: 1px solid var(--color-border-strong);
    background: color-mix(in oklch, var(--color-surface) 96%, var(--color-bg));
    box-shadow:
      0 1px 0 color-mix(in oklch, var(--color-sheen) 6%, transparent) inset,
      0 40px 90px -30px var(--color-shadow);
    overflow: hidden;
  }
  .set-head {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    padding: 20px 22px 14px;
    flex: none;
  }
  .set-title {
    margin: 0;
    font-size: 18px;
    font-weight: 650;
    letter-spacing: -0.02em;
  }
  .set-sub {
    margin: 3px 0 0;
    font-size: 12.5px;
    color: var(--color-faint);
  }
  .set-scroll {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: 0 22px 8px;
  }
  .set-section-label {
    margin: 0 0 14px;
    font-family: var(--font-mono);
    font-size: 10.5px;
    font-weight: 650;
    letter-spacing: 0.12em;
    color: var(--color-faint);
  }
  .set-card {
    display: flex;
    align-items: center;
    gap: 14px;
    padding: 16px 17px;
    border-radius: 14px;
    border: 1px solid var(--color-border);
    background: color-mix(in oklch, var(--color-surface-2) 55%, transparent);
  }
  /* Related rows share one outline and a single hairline between them.
     Two independently rounded 1px-bordered cards stacked with no gap double
     the border and leave radius notches at the seam. */
  .set-group {
    border: 1px solid var(--color-border);
    border-radius: 14px;
    overflow: hidden;
    background: color-mix(in oklch, var(--color-surface-2) 55%, transparent);
  }
  .set-group .set-card {
    border: none;
    border-radius: 0;
    background: transparent;
  }
  .set-group .set-card + .set-card {
    border-top: 1px solid var(--color-border);
  }
  .set-card-info {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 3px;
  }
  .set-card-title {
    margin: 0;
    font-size: 14px;
    font-weight: 620;
  }
  .set-card-desc {
    margin: 0;
    font-size: 11.5px;
    color: var(--color-faint);
  }
  .switch {
    position: relative;
    width: 44px;
    height: 26px;
    flex: none;
    border-radius: 999px;
    border: none;
    background: var(--color-surface-3);
    cursor: default;
    transition: background 0.2s ease, box-shadow 0.2s ease;
  }
  .switch.switch-on {
    background: var(--color-violet);
    box-shadow: 0 0 0 3px color-mix(in oklch, var(--color-violet) 20%, transparent);
  }
  .switch-knob {
    position: absolute;
    top: 3px;
    left: 3px;
    width: 20px;
    height: 20px;
    border-radius: 50%;
    background: var(--color-sheen);
    box-shadow: 0 2px 5px -1px color-mix(in oklch, var(--color-shadow) 60%, transparent);
    transition: transform 0.22s cubic-bezier(0.4, 0, 0.2, 1);
  }
  .switch.switch-on .switch-knob {
    transform: translateX(18px);
  }
  .switch:focus-visible {
    outline: none;
    box-shadow: 0 0 0 2px var(--color-surface), 0 0 0 4px var(--color-violet);
  }
  .sched-controls {
    display: flex;
    align-items: center;
    gap: 10px;
    flex: none;
  }
  .lang-select {
    height: 30px;
    max-width: 190px;
    padding: 0 9px;
    border-radius: 9px;
    border: 1px solid var(--color-border);
    background: var(--color-surface);
    color: var(--color-fg);
    font-size: 12px;
    font-weight: 600;
    outline: none;
    cursor: pointer;
  }
  .lang-select:focus-visible {
    border-color: var(--color-violet);
    box-shadow: 0 0 0 3px color-mix(in oklch, var(--color-violet) 16%, transparent);
  }

  .sched-time {
    height: 28px;
    padding: 0 8px;
    border-radius: 9px;
    border: 1px solid var(--color-border);
    background: var(--color-surface);
    color: var(--color-fg);
    font-family: var(--font-mono);
    font-size: 11.5px;
    font-weight: 600;
    outline: none;
  }
  .sched-time:not(:disabled) {
    cursor: pointer;
  }
  .sched-time:disabled {
    opacity: 0.5;
  }
  .sched-time:focus-visible {
    border-color: var(--color-violet);
    box-shadow: 0 0 0 3px color-mix(in oklch, var(--color-violet) 16%, transparent);
  }

  .ai-config-cell {
    flex-direction: column;
    align-items: stretch;
  }
  .ai-label {
    margin: 0 0 7px;
    font-size: 11px;
    font-weight: 620;
    color: var(--color-faint);
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .ai-input {
    width: 100%;
    height: 32px;
    margin-bottom: 11px;
    padding: 0 12px;
    border-radius: 10px;
    border: 1px solid var(--color-border);
    background: var(--color-surface);
    color: var(--color-fg);
    font-family: var(--font-mono);
    font-size: 11.5px;
    outline: none;
  }
  .ai-input:focus {
    border-color: var(--color-violet);
    box-shadow: 0 0 0 3px color-mix(in oklch, var(--color-violet) 16%, transparent);
  }
  .ai-header-row {
    display: grid;
    grid-template-columns: minmax(0, 1fr) minmax(0, 1fr) 24px;
    gap: 6px;
    align-items: center;
  }
  .ai-header-row .ai-input {
    min-width: 0;
    margin: 0;
    padding: 0 7px;
  }
  .ai-validation {
    margin: 0;
    font-size: 12px;
    color: var(--color-danger);
  }
  .ai-token-state {
    font-size: 10px;
    font-weight: 600;
    color: var(--color-faint);
  }
  .ai-token-ok {
    color: var(--color-ok);
  }
  .ai-clear {
    display: flex;
    align-items: center;
    gap: 7px;
    margin: -4px 0 12px;
    font-size: 11px;
    color: var(--color-faint);
    cursor: default;
  }
  .ai-consent {
    margin: 0 0 10px;
    font-size: 10.5px;
    line-height: 1.6;
    color: var(--color-faint);
  }
  .set-foot {
    flex: none;
    padding: 14px 24px 20px;
  }
  .set-save {
    width: 100%;
    height: 38px;
    border: none;
    border-radius: 11px;
    background: var(--color-cta-bg);
    color: var(--color-cta-fg);
    font-size: 13px;
    font-weight: 620;
    cursor: default;
  }
  .set-save:disabled {
    opacity: 0.6;
  }


  .ai-profiles {
    display: flex;
    flex-direction: column;
    gap: 7px;
  }
  .ai-profile {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 7px 9px;
    border-radius: 10px;
    border: 1px solid var(--color-border);
    background: var(--color-surface);
  }
  .ai-profile-on {
    border-color: color-mix(in oklch, var(--color-violet) 38%, var(--color-border));
    background: color-mix(in oklch, var(--color-violet) 7%, var(--color-surface));
  }
  .ai-profile-main:focus {
    outline: none;
  }
  .ai-profile-main:focus-visible {
    outline: 2px solid color-mix(in oklch, var(--color-violet) 70%, transparent);
    outline-offset: 2px;
    border-radius: 8px;
  }
  .ai-profile-main {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 9px;
    border: none;
    background: transparent;
    padding: 0;
    text-align: left;
    cursor: pointer;
    color: inherit;
  }
  .ai-radio {
    flex: none;
    width: 13px;
    height: 13px;
    border-radius: 50%;
    border: 1.5px solid var(--color-border-strong);
  }
  .ai-radio-on {
    border-color: var(--color-violet);
    box-shadow: inset 0 0 0 3px var(--color-violet);
  }
  .ai-profile-text {
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 1px;
  }
  .ai-profile-name {
    display: flex;
    align-items: center;
    gap: 6px;
    font-size: 12.5px;
    font-weight: 620;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .ai-tag {
    padding: 1px 6px;
    border-radius: 999px;
    border: 1px solid var(--color-border);
    font-size: 9.5px;
    font-weight: 600;
    color: var(--color-faint);
  }
  .ai-profile-meta {
    font-size: 10.5px;
    color: var(--color-faint);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .ai-key-chip {
    flex: none;
    padding: 2px 7px;
    border-radius: 999px;
    border: 1px solid var(--color-border);
    font-size: 9.5px;
    color: var(--color-faint);
  }
  .ai-key-ok {
    color: var(--color-violet);
    border-color: color-mix(in oklch, var(--color-violet) 45%, transparent);
  }
  .ai-mini {
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 24px;
    height: 24px;
    border-radius: 7px;
    border: 1px solid transparent;
    background: transparent;
    color: var(--color-faint);
    cursor: pointer;
  }
  .ai-mini:hover {
    color: var(--color-fg);
    border-color: var(--color-border);
  }
  .ai-mini-danger:hover {
    color: var(--color-warn);
  }
  .ai-add {
    align-self: flex-start;
    padding: 6px 11px;
    border-radius: 8px;
    border: 1px dashed var(--color-border-strong);
    background: transparent;
    color: var(--color-muted);
    font-size: 11px;
    font-weight: 600;
    cursor: pointer;
  }
  .ai-add:hover {
    color: var(--color-fg);
    border-color: var(--color-violet);
  }
  .ai-editor {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 12px;
    border-radius: 12px;
    border: 1px solid var(--color-border);
    background: color-mix(in oklch, var(--color-surface-2) 60%, transparent);
  }
  .ai-prompt-card {
    flex-direction: column;
    align-items: stretch;
    gap: 8px;
  }
  .protect-chips {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin-top: 8px;
  }
  .protect-chip {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 3px 8px;
    border-radius: 999px;
    border: 1px solid var(--color-border);
    background: var(--color-surface);
    font-family: var(--font-mono);
    font-size: 10.5px;
    color: var(--color-muted);
    max-width: 100%;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .protect-x {
    border: none;
    background: transparent;
    color: var(--color-faint);
    cursor: pointer;
    font-size: 12px;
    line-height: 1;
  }
  .protect-x:hover {
    color: var(--color-danger);
  }
  .protect-empty {
    font-size: 11px;
    color: var(--color-faint);
  }
  .protect-add {
    display: flex;
    gap: 8px;
    margin-top: 10px;
  }
  .protect-add .ai-input {
    margin-bottom: 0;
  }
  .ai-prompt {
    height: auto;
    min-height: 64px;
    padding: 9px 10px;
    resize: vertical;
    line-height: 1.5;
    font-family: inherit;
  }
  .ai-editor-actions {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    margin-top: 2px;
  }
</style>
