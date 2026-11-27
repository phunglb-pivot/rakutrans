<script lang="ts">
  import { untrack } from "svelte";
  import { invoke } from "@tauri-apps/api/core";
  import { ICONS } from "../lib/icons";
  import { i18n } from "../lib/i18n.svelte";
  import {
    parseCommandError,
    type ApiKeyStatus,
    type AppConfig,
    type ProviderDescriptor,
    type ProviderId,
    type RateLimitPreset,
    type SettingBounds,
    type TestConnectionResult,
    type ThemeMode,
    type UiLanguage,
    type UpdateCheckResult,
  } from "../lib/types";

  interface Props {
    config: AppConfig;
    appVersion: string;
    providers: ProviderDescriptor[];
    apiKeyStatus: Record<ProviderId, ApiKeyStatus>;
    cachedModels: Record<ProviderId, string[]>;
    cacheCount: number;
    bounds: SettingBounds;
    onConfigUpdated: (next: AppConfig) => void;
    onApiKeyStatusUpdated: (provider: ProviderId, status: ApiKeyStatus) => void;
    onCachedModelsUpdated: (provider: ProviderId, models: string[]) => void;
    onRequestClearCache: () => void;
    onOpenUrl: (url: string) => void;
    onCheckUpdates: () => Promise<UpdateCheckResult>;
    onClose: () => void;
  }

  let {
    config,
    appVersion,
    providers,
    apiKeyStatus,
    cachedModels,
    cacheCount,
    bounds,
    onConfigUpdated,
    onApiKeyStatusUpdated,
    onCachedModelsUpdated,
    onRequestClearCache,
    onOpenUrl,
    onCheckUpdates,
    onClose,
  }: Props = $props();

  // Draft copy of config edited inside the modal (unwrapped from Svelte $state proxy)
  let draft = $state<AppConfig>(untrack(() => structuredClone($state.snapshot(config))));
  let apiKeyInput = $state("");
  let showApiKey = $state(false);
  let showAdvanced = $state(false);
  let temperatureText = $state(
    untrack(() => (config.temperature !== null ? String(config.temperature) : "")),
  );

  let isSavingKey = $state(false);
  let isFetchingModels = $state(false);
  let isTestingConn = $state(false);
  let isCheckingUpdate = $state(false);

  let statusBanner = $state<{ kind: "ok" | "err"; text: string } | null>(null);
  let updateBanner = $state<{ kind: "ok" | "err"; text: string } | null>(null);

  const activeProvider = $derived(draft.active_provider);
  const activeProviderInfo = $derived(
    providers.find((p) => p.id === activeProvider) ?? providers[0],
  );
  const currentKeyStatus = $derived(apiKeyStatus[activeProvider]);
  const currentModels = $derived(cachedModels[activeProvider] ?? []);
  const selectedModel = $derived(draft.selected_models[activeProvider] ?? "");

  const rateSummary = $derived.by(() => {
    const rpmPart =
      draft.rpm_limit > 0
        ? i18n.t("rate_summary_rpm", { rpm: draft.rpm_limit })
        : i18n.t("rate_summary_unlimited");
    return i18n.t("rate_summary_format", {
      parallel: draft.max_concurrent_requests,
      interval: draft.min_request_interval,
      rpm_part: rpmPart,
      chars: draft.batch_max_chars.toLocaleString(),
    });
  });

  async function persistDraft(next: AppConfig) {
    try {
      const payload = structuredClone($state.snapshot(next));
      const saved = await invoke<AppConfig>("save_config", { config: payload });
      draft = structuredClone(saved);
      temperatureText = saved.temperature !== null ? String(saved.temperature) : "";
      onConfigUpdated(saved);
    } catch (err) {
      statusBanner = { kind: "err", text: parseCommandError(err).message };
    }
  }

  async function selectProvider(prov: ProviderId) {
    apiKeyInput = "";
    statusBanner = null;
    draft.active_provider = prov;
    await persistDraft(draft);
  }

  async function saveApiKey() {
    const trimmed = apiKeyInput.trim();
    if (!trimmed) {
      statusBanner = { kind: "err", text: i18n.t("err_enter_api_key") };
      return;
    }
    isSavingKey = true;
    statusBanner = null;
    try {
      const st = await invoke<ApiKeyStatus>("set_api_key", {
        provider: activeProvider,
        apiKey: trimmed,
      });
      onApiKeyStatusUpdated(activeProvider, st);
      apiKeyInput = "";
      statusBanner = { kind: "ok", text: `✓ ${activeProvider} API key saved to OS Keychain.` };
      if ((cachedModels[activeProvider] ?? []).length === 0) {
        await fetchLiveModels();
      }
    } catch (err) {
      statusBanner = { kind: "err", text: parseCommandError(err).message };
    } finally {
      isSavingKey = false;
    }
  }

  async function clearApiKey() {
    isSavingKey = true;
    statusBanner = null;
    try {
      const st = await invoke<ApiKeyStatus>("set_api_key", {
        provider: activeProvider,
        apiKey: "",
      });
      onApiKeyStatusUpdated(activeProvider, st);
      apiKeyInput = "";
      statusBanner = { kind: "ok", text: `✓ ${activeProvider} API key removed from OS Keychain.` };
    } catch (err) {
      statusBanner = { kind: "err", text: parseCommandError(err).message };
    } finally {
      isSavingKey = false;
    }
  }

  async function fetchLiveModels() {
    isFetchingModels = true;
    statusBanner = null;
    try {
      const models = await invoke<string[]>("fetch_models", {
        provider: activeProvider,
        apiKeyOverride: apiKeyInput.trim() || null,
        baseUrlOverride: draft.base_urls[activeProvider] ?? "",
      });
      onCachedModelsUpdated(activeProvider, models);
      const currentSelected = draft.selected_models[activeProvider] ?? "";
      if (!currentSelected || !models.includes(currentSelected)) {
        statusBanner = {
          kind: "ok",
          text: i18n.t("models_fetched_select", {
            count: models.length,
            provider: activeProvider,
          }),
        };
      } else {
        statusBanner = {
          kind: "ok",
          text: i18n.t("models_fetched_success", {
            count: models.length,
            provider: activeProvider,
          }),
        };
      }
    } catch (err) {
      statusBanner = { kind: "err", text: parseCommandError(err).message };
    } finally {
      isFetchingModels = false;
    }
  }

  async function testConnection() {
    if (!selectedModel) {
      statusBanner = { kind: "err", text: i18n.t("err_select_model") };
      return;
    }
    isTestingConn = true;
    statusBanner = null;
    try {
      const res = await invoke<TestConnectionResult>("test_connection", {
        provider: activeProvider,
        model: selectedModel,
        apiKeyOverride: apiKeyInput.trim() || null,
        baseUrlOverride: draft.base_urls[activeProvider] ?? "",
      });
      statusBanner = {
        kind: "ok",
        text: i18n.t("test_conn_success", { model: res.model, ms: res.latency_ms }),
      };
    } catch (err) {
      statusBanner = {
        kind: "err",
        text: i18n.t("test_conn_failed", { error: parseCommandError(err).message }),
      };
    } finally {
      isTestingConn = false;
    }
  }

  async function handleModelChange(e: Event) {
    draft.selected_models[activeProvider] = (e.currentTarget as HTMLSelectElement).value;
    await persistDraft(draft);
  }

  async function handlePresetChange(e: Event) {
    const preset = (e.currentTarget as HTMLSelectElement).value as RateLimitPreset;
    if (preset === "custom") {
      draft.rate_limit_preset = "custom";
      showAdvanced = true;
      return;
    }
    try {
      const saved = await invoke<AppConfig>("apply_rate_preset", { preset });
      draft = structuredClone(saved);
      onConfigUpdated(saved);
    } catch (err) {
      statusBanner = { kind: "err", text: parseCommandError(err).message };
    }
  }

  async function handleAdvancedCommit() {
    const tRaw = temperatureText.trim();
    if (tRaw === "") {
      draft.temperature = null;
    } else {
      const parsed = Number(tRaw);
      draft.temperature = Number.isFinite(parsed) ? parsed : null;
    }
    await persistDraft(draft);
  }

  async function handleResetAdvanced() {
    try {
      const saved = await invoke<AppConfig>("reset_advanced_defaults");
      draft = structuredClone(saved);
      temperatureText = saved.temperature !== null ? String(saved.temperature) : "";
      onConfigUpdated(saved);
      statusBanner = { kind: "ok", text: i18n.t("adv_reset_defaults_done") };
    } catch (err) {
      statusBanner = { kind: "err", text: parseCommandError(err).message };
    }
  }

  async function handleUiLangChange(e: Event) {
    draft.ui_language = (e.currentTarget as HTMLSelectElement).value as UiLanguage;
    await persistDraft(draft);
  }

  async function handleThemeChange(e: Event) {
    draft.theme_mode = (e.currentTarget as HTMLSelectElement).value as ThemeMode;
    await persistDraft(draft);
  }

  async function handleAutoUpdateToggle(e: Event) {
    draft.auto_check_updates = (e.currentTarget as HTMLInputElement).checked;
    await persistDraft(draft);
  }

  async function handleManualUpdateCheck() {
    isCheckingUpdate = true;
    updateBanner = null;
    try {
      const res = await onCheckUpdates();
      if (res.status === "update_available" && res.info) {
        updateBanner = {
          kind: "ok",
          text: i18n.t("update_available_short", { version: res.info.latest_version }),
        };
      } else if (res.status === "up_to_date") {
        updateBanner = {
          kind: "ok",
          text: i18n.t("update_up_to_date", { version: appVersion }),
        };
      } else {
        updateBanner = {
          kind: "err",
          text: i18n.t("update_check_failed", { error: res.error_message || "Unknown error" }),
        };
      }
    } finally {
      isCheckingUpdate = false;
    }
  }
</script>

<!-- svelte-ignore a11y_click_events_have_key_events -->
<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="modal-backdrop" onclick={(e) => e.target === e.currentTarget && onClose()}>
  <div class="modal-panel settings-panel" role="dialog" aria-modal="true" aria-labelledby="settings-title">
    <div class="modal-header">
      <h2 id="settings-title" class="modal-title">
        <svg class="icon" width="17" height="17" viewBox="0 0 24 24">
          {@html ICONS.settings}
        </svg>
        {i18n.t("settings_title")}
      </h2>
      <button type="button" class="btn ghost sm" onclick={onClose} aria-label={i18n.t("close")}>
        <svg class="icon" width="15" height="15" viewBox="0 0 24 24">
          {@html ICONS.x}
        </svg>
      </button>
    </div>

    <div class="modal-body settings-body">
      <!-- 1. AI Provider & Credentials -->
      <section class="settings-section">
        <div class="section-label">{i18n.t("active_provider")}</div>
        <div class="provider-tabs">
          {#each providers as prov (prov.id)}
            <button
              type="button"
              class="provider-pill"
              class:active={activeProvider === prov.id}
              onclick={() => selectProvider(prov.id)}
            >
              <span>{prov.display_name}</span>
              {#if apiKeyStatus[prov.id]?.has_key}
                <span class="dot-ok" title="API Key Configured"></span>
              {/if}
            </button>
          {/each}
        </div>

        <div class="field-block">
          <div class="label-row">
            <label for="api-key-field">{i18n.t("api_key_label")}</label>
            <div class="key-meta">
              {#if currentKeyStatus?.has_key}
                <span class="pill success">
                  <svg class="icon" width="11" height="11" viewBox="0 0 24 24">
                    {@html ICONS.key}
                  </svg>
                  {currentKeyStatus.source === "keychain" ? "Keychain" : "Env"}: {currentKeyStatus.masked_preview}
                </span>
              {/if}
              <button
                type="button"
                class="btn ghost sm"
                onclick={() => onOpenUrl(activeProviderInfo.api_guide_url)}
              >
                {i18n.t("open_api_guide")}
              </button>
            </div>
          </div>

          <div class="input-row">
            <div class="password-wrap">
              <input
                id="api-key-field"
                type={showApiKey ? "text" : "password"}
                class="input"
                bind:value={apiKeyInput}
                placeholder={currentKeyStatus?.has_key
                  ? "Enter a new key to replace stored key..."
                  : i18n.t("api_key_placeholder")}
                onkeydown={(e) => e.key === "Enter" && saveApiKey()}
              />
              <button
                type="button"
                class="eye-btn"
                onclick={() => (showApiKey = !showApiKey)}
                aria-label="Toggle API key visibility"
              >
                <svg class="icon" width="14" height="14" viewBox="0 0 24 24">
                  {@html showApiKey ? ICONS.eyeOff : ICONS.eye}
                </svg>
              </button>
            </div>

            <button
              type="button"
              class="btn primary"
              onclick={saveApiKey}
              disabled={isSavingKey || !apiKeyInput.trim()}
            >
              Save Key
            </button>

            {#if currentKeyStatus?.source === "keychain"}
              <button
                type="button"
                class="btn outline"
                onclick={clearApiKey}
                disabled={isSavingKey}
                title="Remove key from OS Keychain"
              >
                <svg class="icon" width="14" height="14" viewBox="0 0 24 24">
                  {@html ICONS.trash}
                </svg>
              </button>
            {/if}
          </div>
          <p class="field-hint">
            {i18n.t(activeProviderInfo.guide_i18n_key)} (Env: <code>{activeProviderInfo.api_key_env_var}</code>)
          </p>
        </div>

        <!-- Model Selection + Fetch + Test Connection -->
        <div class="field-block">
          <label for="model-select">{i18n.t("model_label")}</label>
          <div class="input-row">
            <select
              id="model-select"
              class="select"
              value={selectedModel}
              onchange={handleModelChange}
            >
              <option value="">{i18n.t("select_model_placeholder")}</option>
              {#if selectedModel && !currentModels.includes(selectedModel)}
                <option value={selectedModel}>{selectedModel}</option>
              {/if}
              {#each currentModels as m (m)}
                <option value={m}>{m}</option>
              {/each}
            </select>

            <button
              type="button"
              class="btn secondary"
              onclick={fetchLiveModels}
              disabled={isFetchingModels}
            >
              <svg class="icon" class:spin={isFetchingModels} width="13" height="13" viewBox="0 0 24 24">
                {@html ICONS.refresh}
              </svg>
              {isFetchingModels ? i18n.t("fetching_models") : i18n.t("fetch_models")}
            </button>

            <button
              type="button"
              class="btn outline"
              onclick={testConnection}
              disabled={isTestingConn || !selectedModel}
            >
              <svg class="icon" width="13" height="13" viewBox="0 0 24 24">
                {@html ICONS.play}
              </svg>
              {isTestingConn ? i18n.t("testing_connection") : i18n.t("test_connection")}
            </button>
          </div>
          <p class="field-hint">{i18n.t("model_hint")}</p>
        </div>

        {#if statusBanner}
          <div class="inline-banner" class:ok={statusBanner.kind === "ok"} class:err={statusBanner.kind === "err"}>
            {statusBanner.text}
          </div>
        {/if}
      </section>

      <!-- 2. Speed & Limits + Collapsible Advanced -->
      <section class="settings-section">
        <div class="section-label">{i18n.t("speed_section_title")}</div>

        <div class="field-block">
          <label for="settings-rate-preset">{i18n.t("rate_profile_label")}</label>
          <select
            id="settings-rate-preset"
            class="select"
            value={draft.rate_limit_preset}
            onchange={handlePresetChange}
          >
            <option value="safe_free">{i18n.t("rate_profile_safe_free")}</option>
            <option value="balanced">{i18n.t("rate_profile_balanced")}</option>
            <option value="fast_paid">{i18n.t("rate_profile_fast_paid")}</option>
            <option value="custom">{i18n.t("rate_profile_custom")}</option>
          </select>
          <p class="rate-summary">{rateSummary}</p>
          <p class="field-hint">{i18n.t("rate_profile_hint")}</p>
        </div>

        <button
          type="button"
          class="adv-toggle"
          onclick={() => (showAdvanced = !showAdvanced)}
          aria-expanded={showAdvanced}
        >
          {showAdvanced ? i18n.t("advanced_toggle_hide") : i18n.t("advanced_toggle_show")}
        </button>

        {#if showAdvanced}
          <div class="advanced-box">
            <p class="field-hint">{i18n.t("advanced_intro_note")}</p>

            <div class="adv-group-title">{i18n.t("adv_group_connection")}</div>
            <div class="field-block">
              <label for="base-url-input">
                {i18n.t("base_url_label_provider", { provider: activeProvider })}
              </label>
              <input
                id="base-url-input"
                type="url"
                class="input"
                bind:value={draft.base_urls[activeProvider]}
                onblur={handleAdvancedCommit}
                placeholder={i18n.t("base_url_placeholder")}
              />
              <p class="field-hint">{i18n.t("base_url_hint")}</p>
            </div>

            <div class="two-col">
              <div class="field-block">
                <label for="temp-input">{i18n.t("temperature_label")}</label>
                <input
                  id="temp-input"
                  type="text"
                  class="input"
                  bind:value={temperatureText}
                  onblur={handleAdvancedCommit}
                  placeholder={i18n.t("temperature_placeholder")}
                />
                <p class="field-hint">{i18n.t("temperature_hint")}</p>
              </div>
              <div class="field-block">
                <label for="timeout-input">{i18n.t("request_timeout_label")}</label>
                <input
                  id="timeout-input"
                  type="number"
                  class="input"
                  min={bounds.request_timeout_min}
                  max={bounds.request_timeout_max}
                  bind:value={draft.request_timeout}
                  onchange={handleAdvancedCommit}
                />
                <p class="field-hint">{i18n.t("request_timeout_hint")}</p>
              </div>
            </div>

            <label class="checkbox-row">
              <input
                type="checkbox"
                bind:checked={draft.strict_json_mode}
                onchange={handleAdvancedCommit}
              />
              <span>{i18n.t("strict_json_mode_label")}</span>
            </label>
            <p class="field-hint">{i18n.t("strict_json_mode_hint")}</p>

            <div class="adv-group-title">{i18n.t("adv_group_batching")}</div>
            <div class="three-col">
              <div class="field-block">
                <label for="batch-size-input">{i18n.t("batch_size_label")}</label>
                <input
                  id="batch-size-input"
                  type="number"
                  class="input"
                  min={bounds.batch_size_min}
                  max={bounds.batch_size_max}
                  bind:value={draft.batch_size}
                  onchange={handleAdvancedCommit}
                />
              </div>
              <div class="field-block">
                <label for="batch-chars-input">{i18n.t("batch_max_chars_label")}</label>
                <input
                  id="batch-chars-input"
                  type="number"
                  class="input"
                  min={bounds.batch_max_chars_min}
                  max={bounds.batch_max_chars_max}
                  bind:value={draft.batch_max_chars}
                  onchange={handleAdvancedCommit}
                />
              </div>
              <div class="field-block">
                <label for="section-chars-input">{i18n.t("section_max_chars_label")}</label>
                <input
                  id="section-chars-input"
                  type="number"
                  class="input"
                  min={bounds.section_max_chars_min}
                  max={bounds.section_max_chars_max}
                  bind:value={draft.section_max_chars}
                  onchange={handleAdvancedCommit}
                />
              </div>
            </div>

            <div class="adv-group-title">{i18n.t("adv_group_ratelimit")}</div>
            <div class="three-col">
              <div class="field-block">
                <label for="parallel-input">{i18n.t("max_concurrent_label")}</label>
                <input
                  id="parallel-input"
                  type="number"
                  class="input"
                  min={bounds.max_concurrent_min}
                  max={bounds.max_concurrent_max}
                  bind:value={draft.max_concurrent_requests}
                  onchange={handleAdvancedCommit}
                />
              </div>
              <div class="field-block">
                <label for="interval-input">{i18n.t("min_interval_label")}</label>
                <input
                  id="interval-input"
                  type="number"
                  step="0.1"
                  class="input"
                  min={bounds.min_interval_min}
                  max={bounds.min_interval_max}
                  bind:value={draft.min_request_interval}
                  onchange={handleAdvancedCommit}
                />
              </div>
              <div class="field-block">
                <label for="retries429-input">{i18n.t("rate_retries_label")}</label>
                <input
                  id="retries429-input"
                  type="number"
                  class="input"
                  min={bounds.retries_rate_limit_min}
                  max={bounds.retries_rate_limit_max}
                  bind:value={draft.max_retries_rate_limit}
                  onchange={handleAdvancedCommit}
                />
              </div>
            </div>

            <div class="two-col">
              <div class="field-block">
                <label for="rpm-input">{i18n.t("rpm_limit_label")}</label>
                <input
                  id="rpm-input"
                  type="number"
                  class="input"
                  min={0}
                  max={bounds.rpm_limit_max}
                  bind:value={draft.rpm_limit}
                  onchange={handleAdvancedCommit}
                />
              </div>
              <div class="field-block">
                <label for="tpm-input">{i18n.t("tpm_limit_label")}</label>
                <input
                  id="tpm-input"
                  type="number"
                  class="input"
                  min={0}
                  max={bounds.tpm_limit_max}
                  bind:value={draft.tpm_limit}
                  onchange={handleAdvancedCommit}
                />
              </div>
            </div>

            <div class="adv-actions">
              <button type="button" class="btn outline sm" onclick={handleResetAdvanced}>
                {i18n.t("adv_reset_defaults_btn")}
              </button>
            </div>
          </div>
        {/if}
      </section>

      <!-- 3. Preferences & Cache -->
      <section class="settings-section">
        <div class="section-label">{i18n.t("preferences_title")}</div>

        <div class="two-col">
          <div class="field-block">
            <label for="ui-lang-select">{i18n.t("ui_language")}</label>
            <select
              id="ui-lang-select"
              class="select"
              value={draft.ui_language}
              onchange={handleUiLangChange}
            >
              <option value="en">English</option>
              <option value="ja">日本語</option>
              <option value="vi">Tiếng Việt</option>
            </select>
          </div>

          <div class="field-block">
            <label for="theme-select">{i18n.t("theme_mode")}</label>
            <select
              id="theme-select"
              class="select"
              value={draft.theme_mode}
              onchange={handleThemeChange}
            >
              <option value="dark">{i18n.t("theme_dark")}</option>
              <option value="light">{i18n.t("theme_light")}</option>
              <option value="system">{i18n.t("theme_system")}</option>
            </select>
          </div>
        </div>

        <div class="cache-row">
          <span class="cache-stats">
            {i18n.t("cache_stats", { count: cacheCount.toLocaleString() })}
          </span>
          <button
            type="button"
            class="btn outline sm"
            onclick={onRequestClearCache}
            disabled={cacheCount === 0}
          >
            <svg class="icon" width="13" height="13" viewBox="0 0 24 24">
              {@html ICONS.trash}
            </svg>
            {i18n.t("clear_cache")}
          </button>
        </div>
      </section>

      <!-- 4. Updates -->
      <section class="settings-section">
        <div class="section-label">{i18n.t("updates_section_title")}</div>

        <div class="update-row">
          <span class="version-text">
            {i18n.t("current_version_label", { version: appVersion })}
          </span>
          <button
            type="button"
            class="btn outline sm"
            onclick={handleManualUpdateCheck}
            disabled={isCheckingUpdate}
          >
            <svg class="icon" class:spin={isCheckingUpdate} width="13" height="13" viewBox="0 0 24 24">
              {@html ICONS.refresh}
            </svg>
            {isCheckingUpdate ? i18n.t("checking_updates") : i18n.t("check_updates_btn")}
          </button>
        </div>

        <label class="checkbox-row">
          <input
            type="checkbox"
            checked={draft.auto_check_updates}
            onchange={handleAutoUpdateToggle}
          />
          <span>{i18n.t("auto_check_updates_label")}</span>
        </label>

        {#if updateBanner}
          <div class="inline-banner" class:ok={updateBanner.kind === "ok"} class:err={updateBanner.kind === "err"}>
            {updateBanner.text}
          </div>
        {/if}
      </section>
    </div>

    <div class="modal-footer">
      <button type="button" class="btn primary" onclick={onClose}>
        {i18n.t("done")}
      </button>
    </div>
  </div>
</div>

<style>
  .settings-panel {
    max-width: 680px;
  }

  .settings-body {
    display: flex;
    flex-direction: column;
    gap: 18px;
  }

  .settings-section {
    display: flex;
    flex-direction: column;
    gap: 10px;
    padding-bottom: 16px;
    border-bottom: 1px solid var(--border);
  }

  .settings-section:last-child {
    border-bottom: none;
    padding-bottom: 0;
  }

  .section-label {
    font-size: 13px;
    font-weight: 700;
    color: var(--text-primary);
  }

  .provider-tabs {
    display: grid;
    grid-template-columns: repeat(3, 1fr);
    gap: 8px;
  }

  .provider-pill {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 7px;
    height: 36px;
    padding: 0 10px;
    border-radius: 9px;
    border: 1px solid var(--border-strong);
    background: var(--surface-subtle);
    color: var(--text-secondary);
    font-size: 12.5px;
    font-weight: 500;
    cursor: pointer;
    transition: border-color 120ms ease, background-color 120ms ease, color 120ms ease;
  }

  .provider-pill:hover {
    background: var(--surface-hover);
    color: var(--text-primary);
  }

  .provider-pill.active {
    background: var(--btn-primary-bg);
    color: var(--btn-primary-text);
    border-color: transparent;
    font-weight: 600;
  }

  .dot-ok {
    width: 7px;
    height: 7px;
    border-radius: 999px;
    background: var(--success);
  }

  .field-block {
    display: flex;
    flex-direction: column;
    gap: 5px;
  }

  .field-block label {
    font-size: 12px;
    font-weight: 500;
    color: var(--text-secondary);
  }

  .label-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    flex-wrap: wrap;
  }

  .key-meta {
    display: flex;
    align-items: center;
    gap: 6px;
  }

  .input-row {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .password-wrap {
    position: relative;
    flex: 1;
    display: flex;
    align-items: center;
  }

  .password-wrap .input {
    padding-right: 34px;
  }

  .eye-btn {
    position: absolute;
    right: 6px;
    border: none;
    background: transparent;
    color: var(--text-muted);
    cursor: pointer;
    padding: 4px;
    display: flex;
    align-items: center;
    justify-content: center;
  }

  .eye-btn:hover {
    color: var(--text-primary);
  }

  .field-hint {
    margin: 0;
    font-size: 11.5px;
    color: var(--text-muted);
    line-height: 1.4;
  }

  .field-hint code {
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 11px;
    padding: 1px 4px;
    border-radius: 4px;
    background: var(--surface-subtle);
    border: 1px solid var(--border);
  }

  .rate-summary {
    margin: 2px 0 0;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-body);
  }

  .adv-toggle {
    align-self: flex-start;
    border: none;
    background: transparent;
    color: var(--text-secondary);
    font-size: 12.5px;
    font-weight: 500;
    padding: 4px 6px;
    border-radius: 6px;
    cursor: pointer;
  }

  .adv-toggle:hover {
    background: var(--surface-hover);
    color: var(--text-primary);
  }

  .advanced-box {
    display: flex;
    flex-direction: column;
    gap: 10px;
    padding: 12px 14px;
    border-radius: 10px;
    background: var(--surface-subtle);
    border: 1px solid var(--border);
  }

  .adv-group-title {
    margin-top: 4px;
    font-size: 11.5px;
    font-weight: 700;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-muted);
  }

  .two-col {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 10px;
  }

  .three-col {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 10px;
  }

  .adv-actions {
    display: flex;
    justify-content: flex-end;
    padding-top: 4px;
  }

  .cache-row,
  .update-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding: 9px 12px;
    border-radius: 9px;
    background: var(--surface-subtle);
    border: 1px solid var(--border);
  }

  .cache-stats,
  .version-text {
    font-size: 12.5px;
    color: var(--text-body);
  }

  .inline-banner {
    padding: 8px 11px;
    border-radius: 8px;
    font-size: 12px;
    border: 1px solid var(--border);
  }

  .inline-banner.ok {
    background: var(--success-surface);
    border-color: var(--success-border);
    color: var(--success-text);
  }

  .inline-banner.err {
    background: var(--error-surface);
    border-color: var(--error-border);
    color: var(--error-accent);
  }
</style>
