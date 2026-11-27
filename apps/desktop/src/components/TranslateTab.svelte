<script lang="ts">
  import LanguageSelect from "./LanguageSelect.svelte";
  import { ICONS } from "../lib/icons";
  import { i18n } from "../lib/i18n.svelte";
  import type {
    AppConfig,
    CommandError,
    FileInspection,
    LanguageOption,
    RateLimitPreset,
    TranslationOptions,
    TranslationOutput,
  } from "../lib/types";

  interface Props {
    config: AppConfig;
    languages: LanguageOption[];
    file: FileInspection | null;
    isTranslating: boolean;
    isCancelling: boolean;
    progressPercent: number;
    progressMessage: string;
    output: TranslationOutput | null;
    error: CommandError | null;
    onTargetLangChange: (lang: string) => void;
    onOptionsChange: (next: TranslationOptions) => void;
    onRatePresetChange: (preset: RateLimitPreset) => void;
    onStart: () => void;
    onCancel: () => void;
    onOpenFile: (path: string) => void;
    onOpenFolder: (path: string) => void;
    onSaveCopyAs: (path: string) => void;
    onOpenErrorModal: () => void;
    onOpenSettings: () => void;
  }

  let {
    config,
    languages,
    file,
    isTranslating,
    isCancelling,
    progressPercent,
    progressMessage,
    output,
    error,
    onTargetLangChange,
    onOptionsChange,
    onRatePresetChange,
    onStart,
    onCancel,
    onOpenFile,
    onOpenFolder,
    onSaveCopyAs,
    onOpenErrorModal,
    onOpenSettings,
  }: Props = $props();

  let showOptions = $state(false);

  const canBilingual = $derived(Boolean(file?.supports_bilingual));
  const canStart = $derived(Boolean(file?.is_translatable) && !isTranslating);

  function updateOpt<K extends keyof TranslationOptions>(key: K, val: TranslationOptions[K]) {
    onOptionsChange({
      ...config.translation_options,
      [key]: val,
    });
  }

  function handlePresetSelect(e: Event) {
    const val = (e.currentTarget as HTMLSelectElement).value as RateLimitPreset;
    if (val === "custom") {
      onOpenSettings();
    } else {
      onRatePresetChange(val);
    }
  }
</script>

<div class="translate-stack">
  <!-- Target Language & Quick Action Bar -->
  <section class="card controls-card">
    <div class="lang-row">
      <label class="field-label" for="target-lang-control">{i18n.t("target_lang")}</label>
      <div id="target-lang-control" class="lang-picker-wrap">
        <LanguageSelect
          value={config.target_language}
          {languages}
          recentLanguages={config.recent_target_languages}
          disabled={isTranslating}
          onChange={onTargetLangChange}
        />
      </div>
    </div>

    <!-- Collapsible Translation Options -->
    <div class="options-wrap">
      <button
        type="button"
        class="options-toggle"
        onclick={() => (showOptions = !showOptions)}
        aria-expanded={showOptions}
      >
        {showOptions ? i18n.t("options_toggle_hide") : i18n.t("options_toggle_show")}
      </button>

      {#if showOptions}
        <div class="options-panel">
          <div class="preset-row">
            <label class="sub-label" for="quick-rate-preset">{i18n.t("rate_profile_label")}</label>
            <select
              id="quick-rate-preset"
              class="select preset-select"
              value={config.rate_limit_preset}
              onchange={handlePresetSelect}
              disabled={isTranslating}
            >
              <option value="safe_free">{i18n.t("rate_profile_safe_free")}</option>
              <option value="balanced">{i18n.t("rate_profile_balanced")}</option>
              <option value="fast_paid">{i18n.t("rate_profile_fast_paid")}</option>
              <option value="custom">{i18n.t("rate_profile_custom_quick")}</option>
            </select>
          </div>

          <label class="checkbox-row">
            <input
              type="checkbox"
              checked={config.translation_options.keep_it_terms}
              disabled={isTranslating}
              onchange={(e) => updateOpt("keep_it_terms", e.currentTarget.checked)}
            />
            <span>{i18n.t("opt_keep_terms")}</span>
          </label>

          <label class="checkbox-row">
            <input
              type="checkbox"
              checked={config.translation_options.append_original_words}
              disabled={isTranslating}
              onchange={(e) => updateOpt("append_original_words", e.currentTarget.checked)}
            />
            <span>{i18n.t("opt_append_source")}</span>
          </label>

          <label class="checkbox-row" class:disabled={!canBilingual}>
            <input
              type="checkbox"
              checked={canBilingual && config.translation_options.bilingual_mode}
              disabled={isTranslating || !canBilingual}
              onchange={(e) => updateOpt("bilingual_mode", e.currentTarget.checked)}
            />
            <span>{i18n.t("opt_bilingual")}</span>
          </label>

          <div class="context-field">
            <label class="sub-label" for="custom-context-input">
              {i18n.t("custom_prompt_label")}
            </label>
            <textarea
              id="custom-context-input"
              class="textarea"
              rows="2"
              disabled={isTranslating}
              value={config.translation_options.custom_context}
              oninput={(e) => updateOpt("custom_context", e.currentTarget.value)}
              placeholder="e.g. Formal business tone; keep product names unchanged..."
            ></textarea>
          </div>
        </div>
      {/if}
    </div>
  </section>

  <!-- Progress & Primary Actions -->
  <section class="card action-card">
    <div class="progress-header">
      <span class="status-text" class:is-err={Boolean(error)} class:is-done={Boolean(output) && !isTranslating}>
        {progressMessage || i18n.t("status_ready")}
      </span>
      {#if isTranslating || output}
        <span class="pct-label">{progressPercent}%</span>
      {/if}
    </div>

    <div class="progress-track">
      <div
        class="progress-fill"
        class:done={Boolean(output) && !isTranslating && !error}
        class:err={Boolean(error)}
        style:width={`${Math.max(0, Math.min(100, progressPercent))}%`}
      ></div>
    </div>

    <div class="action-buttons">
      {#if isTranslating}
        <button type="button" class="btn primary lg" disabled>
          <svg class="icon spin" width="15" height="15" viewBox="0 0 24 24">
            {@html ICONS.refresh}
          </svg>
          {isCancelling ? i18n.t("status_cancelling") : i18n.t("translating")}
        </button>
        <button type="button" class="btn danger lg" onclick={onCancel} disabled={isCancelling}>
          {i18n.t("cancel")}
        </button>
      {:else}
        <button type="button" class="btn primary lg" onclick={onStart} disabled={!canStart}>
          <svg class="icon" width="15" height="15" viewBox="0 0 24 24">
            {@html ICONS.sparkles}
          </svg>
          {output ? i18n.t("translate_again") : i18n.t("start_translation")}
        </button>
      {/if}
    </div>

    {#if output && !isTranslating}
      <div class="result-bar">
        <button type="button" class="btn secondary" onclick={() => onOpenFile(output.output_path)}>
          <svg class="icon" width="14" height="14" viewBox="0 0 24 24">
            {@html ICONS.externalLink}
          </svg>
          {i18n.t("open_file")}
        </button>
        <button type="button" class="btn outline" onclick={() => onOpenFolder(output.output_path)}>
          <svg class="icon" width="14" height="14" viewBox="0 0 24 24">
            {@html ICONS.folder}
          </svg>
          {i18n.t("open_folder")}
        </button>
        <button type="button" class="btn outline" onclick={() => onSaveCopyAs(output.output_path)}>
          <svg class="icon" width="14" height="14" viewBox="0 0 24 24">
            {@html ICONS.save}
          </svg>
          {i18n.t("save_as")}
        </button>
      </div>
    {/if}

    {#if error && !isTranslating}
      <div class="error-banner">
        <div class="error-copy">
          <svg class="icon" width="16" height="16" viewBox="0 0 24 24">
            {@html ICONS.alertCircle}
          </svg>
          <span>{error.diagnostic?.title ?? error.message}</span>
        </div>
        <div class="error-actions">
          {#if error.diagnostic?.requires_settings}
            <button type="button" class="btn outline sm" onclick={onOpenSettings}>
              {i18n.t("settings_btn")}
            </button>
          {/if}
          <button type="button" class="btn danger sm" onclick={onOpenErrorModal}>
            {i18n.t("view_error_details")}
          </button>
        </div>
      </div>
    {/if}
  </section>
</div>

<style>
  .translate-stack {
    display: flex;
    flex-direction: column;
    gap: 12px;
  }

  .controls-card {
    display: flex;
    flex-direction: column;
    gap: 12px;
  }

  .lang-row {
    display: flex;
    align-items: center;
    gap: 14px;
    flex-wrap: wrap;
  }

  .field-label {
    font-size: 13px;
    font-weight: 600;
    color: var(--text-primary);
    min-width: 108px;
  }

  .lang-picker-wrap {
    flex: 1;
    min-width: 240px;
  }

  .options-wrap {
    border-top: 1px solid var(--border);
    padding-top: 10px;
  }

  .options-toggle {
    border: none;
    background: transparent;
    color: var(--text-secondary);
    font-size: 12.5px;
    font-weight: 500;
    padding: 3px 4px;
    cursor: pointer;
    border-radius: 6px;
  }

  .options-toggle:hover {
    color: var(--text-primary);
    background: var(--surface-hover);
  }

  .options-panel {
    margin-top: 12px;
    display: flex;
    flex-direction: column;
    gap: 10px;
    padding: 12px;
    border-radius: 10px;
    background: var(--surface-subtle);
    border: 1px solid var(--border);
  }

  .preset-row {
    display: flex;
    align-items: center;
    gap: 10px;
    flex-wrap: wrap;
  }

  .sub-label {
    font-size: 12px;
    font-weight: 500;
    color: var(--text-secondary);
  }

  .preset-select {
    max-width: 380px;
  }

  .context-field {
    display: flex;
    flex-direction: column;
    gap: 5px;
    margin-top: 2px;
  }

  .action-card {
    display: flex;
    flex-direction: column;
    gap: 12px;
  }

  .progress-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
  }

  .status-text {
    font-size: 12.5px;
    color: var(--text-secondary);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .status-text.is-done {
    color: var(--success);
    font-weight: 500;
  }

  .status-text.is-err {
    color: var(--error-accent);
    font-weight: 500;
  }

  .pct-label {
    font-size: 12px;
    font-weight: 600;
    color: var(--text-muted);
    font-variant-numeric: tabular-nums;
  }

  .action-buttons {
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .result-bar {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    padding-top: 8px;
    border-top: 1px solid var(--border);
  }

  .error-banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    flex-wrap: wrap;
    padding: 10px 12px;
    border-radius: 10px;
    background: var(--error-surface);
    border: 1px solid var(--error-border);
    color: var(--error-accent);
  }

  .error-copy {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 12.5px;
    font-weight: 500;
  }

  .error-actions {
    display: flex;
    align-items: center;
    gap: 6px;
  }
</style>
