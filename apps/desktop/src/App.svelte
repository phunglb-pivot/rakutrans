<script lang="ts">
  import { onMount } from "svelte";
  import { invoke } from "@tauri-apps/api/core";
  import { listen } from "@tauri-apps/api/event";
  import { getCurrentWebview } from "@tauri-apps/api/webview";
  import { open, save } from "@tauri-apps/plugin-dialog";

  import ConfirmModal from "./components/ConfirmModal.svelte";
  import ConvertTab from "./components/ConvertTab.svelte";
  import DropZone from "./components/DropZone.svelte";
  import ErrorModal from "./components/ErrorModal.svelte";
  import SettingsModal from "./components/SettingsModal.svelte";
  import TranslateTab from "./components/TranslateTab.svelte";
  import UpdateModal from "./components/UpdateModal.svelte";
  import { formatBytes, i18n } from "./lib/i18n.svelte";
  import { ICONS } from "./lib/icons";
  import {
    parseCommandError,
    type ApiKeyStatus,
    type AppConfig,
    type BootstrapState,
    type CommandError,
    type ConversionOutput,
    type FileInspection,
    type ProgressPayload,
    type ProviderId,
    type RateLimitPreset,
    type ThemeMode,
    type TranslationOptions,
    type TranslationOutput,
    type UpdateCheckResult,
    type UpdateInfo,
  } from "./lib/types";

  let boot = $state<BootstrapState | null>(null);
  let bootError = $state<string | null>(null);

  let activeTab = $state<"translate" | "convert">("translate");
  let isDragging = $state(false);
  let isInspecting = $state(false);
  let selectedFile = $state<FileInspection | null>(null);
  let selectedConvertTarget = $state("");

  // Translate task state
  let isTranslating = $state(false);
  let isCancellingTranslate = $state(false);
  let translatePercent = $state(0);
  let translateStatus = $state("");
  let translateOutput = $state<TranslationOutput | null>(null);
  let translateError = $state<CommandError | null>(null);

  // Convert task state
  let isConverting = $state(false);
  let isCancellingConvert = $state(false);
  let convertPercent = $state(0);
  let convertStatus = $state("");
  let convertOutput = $state<ConversionOutput | null>(null);
  let convertError = $state<CommandError | null>(null);

  // Modals & Banners
  let showSettings = $state(false);
  let showErrorModal = $state(false);
  let showClearCacheConfirm = $state(false);
  let showLargeFileConfirm = $state(false);
  let availableUpdate = $state<UpdateInfo | null>(null);
  let showUpdateModal = $state(false);
  let toastMessage = $state<string | null>(null);

  const isBusy = $derived(isTranslating || isConverting);
  const isMac = $derived((boot?.os ?? "") === "macos");
  const modKey = $derived(isMac ? "⌘" : "Ctrl");

  const activeProviderBadge = $derived.by(() => {
    if (!boot) return "";
    const prov = boot.config.active_provider;
    const model = boot.config.selected_models[prov]?.trim();
    return model ? `${prov} · ${model}` : `${prov} · ${i18n.t("no_model_selected_short")}`;
  });

  function showToast(msg: string) {
    toastMessage = msg;
    setTimeout(() => {
      if (toastMessage === msg) {
        toastMessage = null;
      }
    }, 3200);
  }

  function applyTheme(mode: ThemeMode) {
    const resolved =
      mode === "system"
        ? window.matchMedia("(prefers-color-scheme: light)").matches
          ? "light"
          : "dark"
        : mode;
    document.documentElement.dataset.theme = resolved;
  }

  async function refreshLocale(lang: string) {
    const catalog = await invoke<Record<string, string>>("get_locale_catalog", { lang });
    i18n.setCatalog(catalog);
  }

  async function handleConfigUpdated(next: AppConfig) {
    if (!boot) return;
    const prevLang = boot.config.ui_language;
    boot.config = next;
    applyTheme(next.theme_mode);
    if (next.ui_language !== prevLang) {
      await refreshLocale(next.ui_language);
    }
    if (selectedFile) {
      void loadFile(selectedFile.path, true);
    }
  }

  async function persistConfigMutation(mutator: (cfg: AppConfig) => void) {
    if (!boot) return;
    const next = structuredClone($state.snapshot(boot.config));
    mutator(next);
    const saved = await invoke<AppConfig>("save_config", { config: next });
    await handleConfigUpdated(saved);
  }

  async function loadFile(filePath: string, silent = false) {
    if (!boot || isBusy) return;
    isInspecting = true;
    if (!silent) {
      translateError = null;
      convertError = null;
      translateOutput = null;
      convertOutput = null;
      translatePercent = 0;
      convertPercent = 0;
      translateStatus = i18n.t("status_loading_file");
      convertStatus = i18n.t("status_loading_file");
    }

    try {
      const info = await invoke<FileInspection>("inspect_file", { path: filePath });
      if (!info.is_translatable && !info.is_convertible) {
        translateError = { message: i18n.t("err_unsupported_file") };
        translateStatus = i18n.t("err_unsupported_file");
        return;
      }
      selectedFile = info;
      selectedConvertTarget = info.convert_options[0] ?? "";
      if (!silent) {
        translateStatus = i18n.t("status_ready");
        convertStatus = i18n.t("status_ready");
      }
    } catch (err) {
      const parsed = parseCommandError(err);
      translateError = parsed;
      translateStatus = parsed.message;
    } finally {
      isInspecting = false;
    }
  }

  function clearSelectedFile() {
    if (isBusy) return;
    selectedFile = null;
    selectedConvertTarget = "";
    translateOutput = null;
    translateError = null;
    translatePercent = 0;
    translateStatus = "";
    convertOutput = null;
    convertError = null;
    convertPercent = 0;
    convertStatus = "";
  }

  async function browseFile() {
    if (!boot || isBusy) return;
    const exts = (
      activeTab === "convert" ? boot.convertible_extensions : boot.supported_extensions
    ).map((e) => e.replace(/^\./, ""));

    const selected = await open({
      multiple: false,
      title: i18n.t("dialog_select_file"),
      filters: [
        {
          name: i18n.t("filetype_supported"),
          extensions: exts,
        },
        { name: i18n.t("filetype_pdf"), extensions: ["pdf"] },
        { name: i18n.t("filetype_office"), extensions: ["docx", "pptx"] },
        { name: i18n.t("filetype_spreadsheets"), extensions: ["xlsx", "csv", "tsv"] },
        { name: i18n.t("filetype_text"), extensions: ["md", "txt"] },
        { name: i18n.t("filetype_json"), extensions: ["json"] },
      ],
    });
    if (typeof selected === "string") {
      await loadFile(selected);
    }
  }

  function requestStartTranslation() {
    if (!selectedFile || !boot || isBusy) return;
    if (selectedFile.needs_high_request_confirm) {
      showLargeFileConfirm = true;
      return;
    }
    void executeTranslation();
  }

  async function executeTranslation() {
    if (!selectedFile || !boot || isBusy) return;
    showLargeFileConfirm = false;
    isTranslating = true;
    isCancellingTranslate = false;
    translateOutput = null;
    translateError = null;
    translatePercent = 2;
    translateStatus = i18n.t("translating");

    try {
      const opts: TranslationOptions = {
        ...boot.config.translation_options,
        bilingual_mode:
          selectedFile.supports_bilingual && boot.config.translation_options.bilingual_mode,
      };
      const result = await invoke<TranslationOutput>("start_translation", {
        args: {
          file_path: selectedFile.path,
          target_lang: boot.config.target_language,
          source_lang: boot.config.source_language,
          options: opts,
          custom_output_path: null,
        },
      });
      translateOutput = result;
      translatePercent = 100;
      translateStatus = i18n.t("status_completed", { filename: result.file_name });
      boot.cache_count = result.cache_count;
      // Refresh recent languages list locally
      const lang = boot.config.target_language;
      boot.config.recent_target_languages = [
        lang,
        ...boot.config.recent_target_languages.filter((l) => l !== lang),
      ].slice(0, 3);
    } catch (err) {
      const parsed = parseCommandError(err);
      if (parsed.diagnostic?.category === "cancelled") {
        translateStatus = i18n.t("status_cancelled");
        translatePercent = 0;
      } else {
        translateError = parsed;
        translateStatus = parsed.diagnostic?.title ?? parsed.message;
        showErrorModal = true;
      }
    } finally {
      isTranslating = false;
      isCancellingTranslate = false;
    }
  }

  async function executeConversion() {
    if (!selectedFile || !selectedConvertTarget || isBusy) return;
    isConverting = true;
    isCancellingConvert = false;
    convertOutput = null;
    convertError = null;
    convertPercent = 15;
    convertStatus = i18n.t("converting_progress", {
      target: selectedConvertTarget.toUpperCase(),
    });

    try {
      const result = await invoke<ConversionOutput>("start_conversion", {
        filePath: selectedFile.path,
        targetFormat: selectedConvertTarget,
        customOutputPath: null,
      });
      convertOutput = result;
      convertPercent = 100;
      convertStatus = i18n.t("convert_success", { filename: result.file_name });
    } catch (err) {
      const parsed = parseCommandError(err);
      if (parsed.diagnostic?.category === "cancelled") {
        convertStatus = i18n.t("status_cancelled");
        convertPercent = 0;
      } else {
        convertError = parsed;
        convertStatus = i18n.t("convert_error", { error: parsed.message });
      }
    } finally {
      isConverting = false;
      isCancellingConvert = false;
    }
  }

  async function cancelActiveTask() {
    if (isTranslating) {
      isCancellingTranslate = true;
      translateStatus = i18n.t("status_cancelling");
    } else if (isConverting) {
      isCancellingConvert = true;
      convertStatus = i18n.t("status_cancelling");
    }
    await invoke<boolean>("cancel_active_task");
  }

  async function handleOpenOutputFile(path: string) {
    try {
      await invoke("open_output_file", { path });
    } catch (err) {
      showToast(parseCommandError(err).message);
    }
  }

  async function handleOpenFolder(path: string) {
    try {
      await invoke("reveal_in_folder", { path });
    } catch (err) {
      showToast(parseCommandError(err).message);
    }
  }

  async function handleSaveCopyAs(sourcePath: string) {
    const ext = sourcePath.split(".").pop() ?? "";
    const defaultName = sourcePath.split(/[\\/]/).pop() ?? "output";
    const dest = await save({
      title: i18n.t("dialog_save_copy"),
      defaultPath: defaultName,
      filters: ext ? [{ name: i18n.t("filetype_doc_ext", { ext: `.${ext}` }), extensions: [ext] }] : [],
    });
    if (typeof dest === "string") {
      try {
        const savedName = await invoke<string>("save_copy_as", { sourcePath, destPath: dest });
        showToast(i18n.t("status_saved_copy", { filename: savedName }));
      } catch (err) {
        showToast(parseCommandError(err).message);
      }
    }
  }

  async function handleOpenUrl(url: string) {
    try {
      await invoke("open_external_url", { url });
    } catch (err) {
      showToast(parseCommandError(err).message);
    }
  }

  async function handleConfirmClearCache() {
    showClearCacheConfirm = false;
    if (!boot) return;
    try {
      boot.cache_count = await invoke<number>("clear_cache");
      showToast(i18n.t("cache_cleared"));
    } catch (err) {
      showToast(parseCommandError(err).message);
    }
  }

  async function checkUpdates(respectSkipped = false): Promise<UpdateCheckResult> {
    const res = await invoke<UpdateCheckResult>("check_updates");
    if (res.status === "update_available" && res.info) {
      const skipped = boot?.config.skipped_update_version ?? "";
      if (!respectSkipped || skipped !== res.info.latest_version) {
        availableUpdate = res.info;
      }
    }
    return res;
  }

  async function handleSkipUpdate(version: string) {
    showUpdateModal = false;
    availableUpdate = null;
    try {
      const saved = await invoke<AppConfig>("skip_update_version", { version });
      await handleConfigUpdated(saved);
    } catch {
      // ignore
    }
  }

  function handleRatePresetChange(preset: RateLimitPreset) {
    void (async () => {
      try {
        const saved = await invoke<AppConfig>("apply_rate_preset", { preset });
        await handleConfigUpdated(saved);
      } catch (err) {
        showToast(parseCommandError(err).message);
      }
    })();
  }

  function handleGlobalKeyDown(e: KeyboardEvent) {
    const mod = isMac ? e.metaKey : e.ctrlKey;
    if (e.key === "Escape") {
      if (showClearCacheConfirm) {
        showClearCacheConfirm = false;
      } else if (showLargeFileConfirm) {
        showLargeFileConfirm = false;
      } else if (showErrorModal) {
        showErrorModal = false;
      } else if (showUpdateModal) {
        showUpdateModal = false;
      } else if (showSettings) {
        showSettings = false;
      } else if (isBusy) {
        void cancelActiveTask();
      }
      return;
    }

    if (showSettings || showErrorModal || showUpdateModal || showClearCacheConfirm || showLargeFileConfirm) {
      return;
    }

    if (mod && e.key.toLowerCase() === "o") {
      e.preventDefault();
      void browseFile();
    } else if (mod && e.key === ",") {
      e.preventDefault();
      showSettings = true;
    } else if (mod && e.key === "Enter") {
      e.preventDefault();
      if (activeTab === "translate") {
        requestStartTranslation();
      } else {
        void executeConversion();
      }
    }
  }

  onMount(() => {
    const cleanups: Array<() => void> = [];

    const media = window.matchMedia("(prefers-color-scheme: light)");
    const onSystemThemeChange = () => {
      if (boot?.config.theme_mode === "system") {
        applyTheme("system");
      }
    };
    media.addEventListener("change", onSystemThemeChange);
    cleanups.push(() => media.removeEventListener("change", onSystemThemeChange));

    void (async () => {
      try {
        const state = await invoke<BootstrapState>("get_bootstrap_state");
        boot = state;
        i18n.setCatalog(state.locale_catalog);
        i18n.configure(state.supported_extensions, state.large_file_size_bytes);
        applyTheme(state.config.theme_mode);

        if (state.config.auto_check_updates) {
          setTimeout(() => {
            void checkUpdates(true);
          }, 1500);
        }
      } catch (err) {
        bootError = parseCommandError(err).message;
      }
    })();

    void listen<ProgressPayload>("translation-progress", (ev) => {
      translatePercent = ev.payload.percent;
      translateStatus = ev.payload.message;
    }).then((un) => cleanups.push(un));

    void listen<ProgressPayload>("conversion-progress", (ev) => {
      convertPercent = ev.payload.percent;
      convertStatus = ev.payload.message;
    }).then((un) => cleanups.push(un));

    void getCurrentWebview()
      .onDragDropEvent((event) => {
        if (event.payload.type === "over" || event.payload.type === "enter") {
          isDragging = true;
        } else if (event.payload.type === "leave") {
          isDragging = false;
        } else if (event.payload.type === "drop") {
          isDragging = false;
          const first = event.payload.paths[0];
          if (first) {
            void loadFile(first);
          }
        }
      })
      .then((un) => cleanups.push(un))
      .catch(() => {
        // Ignore in non-Tauri web preview
      });

    return () => {
      for (const fn of cleanups) {
        fn();
      }
    };
  });
</script>

<svelte:window onkeydown={handleGlobalKeyDown} />

{#if bootError}
  <div class="boot-state">
    <div class="card">
      <h2>Failed to initialize RakuTrans AI</h2>
      <p>{bootError}</p>
    </div>
  </div>
{:else if !boot}
  <div class="boot-state">
    <span class="boot-loading">Loading RakuTrans AI…</span>
  </div>
{:else}
  <div class="app-shell">
    <!-- Header -->
    <header class="top-header">
      <div class="brand">
        <div class="brand-mark">
          <svg class="icon" width="18" height="18" viewBox="0 0 24 24">
            {@html ICONS.languages}
          </svg>
        </div>
        <div>
          <h1 class="brand-title">{i18n.t("app_title")}</h1>
          <p class="brand-sub">{i18n.t("app_subtitle")}</p>
        </div>
      </div>

      <div class="header-right">
        <button
          type="button"
          class="provider-chip"
          onclick={() => (showSettings = true)}
          title={i18n.t("settings_title")}
        >
          <span
            class="chip-dot"
            class:ok={boot.api_key_status[boot.config.active_provider]?.has_key &&
              Boolean(boot.config.selected_models[boot.config.active_provider])}
          ></span>
          <span>{activeProviderBadge}</span>
        </button>

        <button type="button" class="btn secondary" onclick={() => (showSettings = true)}>
          <svg class="icon" width="14" height="14" viewBox="0 0 24 24">
            {@html ICONS.settings}
          </svg>
          {i18n.t("settings_btn")}
        </button>
      </div>
    </header>

    <!-- Optional Update Available Banner -->
    {#if availableUpdate}
      <div class="update-banner">
        <span>
          {i18n.t("update_banner_text", {
            version: availableUpdate.latest_version,
            current: availableUpdate.current_version,
          })}
        </span>
        <div class="banner-actions">
          <button type="button" class="btn primary sm" onclick={() => (showUpdateModal = true)}>
            {i18n.t("update_details_btn")}
          </button>
          <button
            type="button"
            class="btn ghost sm"
            onclick={() => (availableUpdate = null)}
            aria-label={i18n.t("close")}
          >
            <svg class="icon" width="14" height="14" viewBox="0 0 24 24">
              {@html ICONS.x}
            </svg>
          </button>
        </div>
      </div>
    {/if}

    <!-- Segmented Mode Switcher -->
    <nav class="segmented" aria-label="Workspace Mode">
      <button
        type="button"
        class="seg-btn"
        class:active={activeTab === "translate"}
        disabled={isBusy}
        onclick={() => (activeTab = "translate")}
      >
        <svg class="icon" width="14" height="14" viewBox="0 0 24 24">
          {@html ICONS.languages}
        </svg>
        {i18n.t("tab_translate")}
      </button>
      <button
        type="button"
        class="seg-btn"
        class:active={activeTab === "convert"}
        disabled={isBusy}
        onclick={() => (activeTab = "convert")}
      >
        <svg class="icon" width="14" height="14" viewBox="0 0 24 24">
          {@html ICONS.swap}
        </svg>
        {i18n.t("tab_convert")}
      </button>
    </nav>

    <!-- Main Workspace -->
    <main class="workspace">
      <DropZone
        file={selectedFile}
        {isDragging}
        {isInspecting}
        disabled={isBusy}
        mode={activeTab}
        onBrowse={browseFile}
        onClear={clearSelectedFile}
      />

      {#if activeTab === "translate"}
        <TranslateTab
          config={boot.config}
          languages={boot.languages}
          file={selectedFile}
          {isTranslating}
          isCancelling={isCancellingTranslate}
          progressPercent={translatePercent}
          progressMessage={translateStatus}
          output={translateOutput}
          error={translateError}
          onTargetLangChange={(lang) =>
            void persistConfigMutation((cfg) => {
              cfg.target_language = lang;
            })}
          onOptionsChange={(opts) =>
            void persistConfigMutation((cfg) => {
              cfg.translation_options = opts;
            })}
          onRatePresetChange={handleRatePresetChange}
          onStart={requestStartTranslation}
          onCancel={cancelActiveTask}
          onOpenFile={handleOpenOutputFile}
          onOpenFolder={handleOpenFolder}
          onSaveCopyAs={handleSaveCopyAs}
          onOpenErrorModal={() => (showErrorModal = true)}
          onOpenSettings={() => (showSettings = true)}
        />
      {:else}
        <ConvertTab
          file={selectedFile}
          selectedTarget={selectedConvertTarget}
          {isConverting}
          isCancelling={isCancellingConvert}
          progressPercent={convertPercent}
          progressMessage={convertStatus}
          output={convertOutput}
          error={convertError}
          onSelectTarget={(fmt) => (selectedConvertTarget = fmt)}
          onStart={executeConversion}
          onCancel={cancelActiveTask}
          onOpenFile={handleOpenOutputFile}
          onOpenFolder={handleOpenFolder}
          onSaveCopyAs={handleSaveCopyAs}
        />
      {/if}
    </main>

    <!-- Footer Shortcut Hints -->
    <footer class="footer-bar">
      <span>
        {activeTab === "translate"
          ? i18n.t("shortcut_hint_translate", { mod: modKey })
          : i18n.t("shortcut_hint_convert", { mod: modKey })}
      </span>
      <span class="ver-tag">v{boot.app_version}</span>
    </footer>
  </div>

  {#if toastMessage}
    <div class="toast" role="status">{toastMessage}</div>
  {/if}

  {#if showSettings}
    <SettingsModal
      config={boot.config}
      appVersion={boot.app_version}
      providers={boot.providers}
      apiKeyStatus={boot.api_key_status}
      cachedModels={boot.cached_models}
      cacheCount={boot.cache_count}
      bounds={boot.bounds}
      onConfigUpdated={handleConfigUpdated}
      onApiKeyStatusUpdated={(prov: ProviderId, st: ApiKeyStatus) => {
        if (boot) boot.api_key_status[prov] = st;
      }}
      onCachedModelsUpdated={(prov: ProviderId, models: string[]) => {
        if (boot) boot.cached_models[prov] = models;
      }}
      onRequestClearCache={() => (showClearCacheConfirm = true)}
      onOpenUrl={handleOpenUrl}
      onCheckUpdates={() => checkUpdates(false)}
      onClose={() => (showSettings = false)}
    />
  {/if}

  {#if showErrorModal && translateError}
    <ErrorModal
      error={translateError}
      onClose={() => (showErrorModal = false)}
      onRetry={requestStartTranslation}
      onOpenSettings={() => (showSettings = true)}
    />
  {/if}

  {#if showClearCacheConfirm}
    <ConfirmModal
      title={i18n.t("confirm_clear_cache")}
      message={i18n.t("confirm_clear_cache_desc", { count: boot.cache_count.toLocaleString() })}
      confirmLabel={i18n.t("clear_cache")}
      danger={true}
      onConfirm={handleConfirmClearCache}
      onCancel={() => (showClearCacheConfirm = false)}
    />
  {/if}

  {#if showLargeFileConfirm && selectedFile}
    <ConfirmModal
      title={i18n.t("large_file_confirm_title")}
      message={i18n.t("large_file_confirm_msg", {
        size: formatBytes(selectedFile.size_bytes),
        reqs: selectedFile.estimated_requests.toLocaleString(),
      })}
      confirmLabel={i18n.t("start_translation")}
      onConfirm={executeTranslation}
      onCancel={() => (showLargeFileConfirm = false)}
    />
  {/if}

  {#if showUpdateModal && availableUpdate}
    <UpdateModal
      info={availableUpdate}
      os={boot.os}
      onOpenUrl={handleOpenUrl}
      onSkip={handleSkipUpdate}
      onClose={() => (showUpdateModal = false)}
    />
  {/if}
{/if}

<style>
  .boot-state {
    height: 100%;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 24px;
  }

  .boot-loading {
    color: var(--text-muted);
    font-size: 13px;
  }

  .app-shell {
    height: 100%;
    max-width: 920px;
    margin: 0 auto;
    padding: 18px 22px 14px;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }

  .top-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
  }

  .brand {
    display: flex;
    align-items: center;
    gap: 11px;
  }

  .brand-mark {
    width: 36px;
    height: 36px;
    border-radius: 10px;
    background: var(--btn-primary-bg);
    color: var(--btn-primary-text);
    display: flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }

  .brand-title {
    margin: 0;
    font-size: 16px;
    font-weight: 700;
    letter-spacing: -0.01em;
    line-height: 1.2;
  }

  .brand-sub {
    margin: 2px 0 0;
    font-size: 11.5px;
    color: var(--text-muted);
  }

  .header-right {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .provider-chip {
    display: inline-flex;
    align-items: center;
    gap: 7px;
    height: 34px;
    padding: 0 11px;
    border-radius: 8px;
    border: 1px solid var(--border-strong);
    background: var(--surface-card);
    color: var(--text-secondary);
    font-size: 12px;
    cursor: pointer;
    max-width: 280px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .provider-chip:hover {
    background: var(--surface-hover);
    color: var(--text-primary);
  }

  .chip-dot {
    width: 7px;
    height: 7px;
    border-radius: 999px;
    background: var(--warning);
    flex-shrink: 0;
  }

  .chip-dot.ok {
    background: var(--success);
  }

  .update-banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding: 8px 12px;
    border-radius: 10px;
    background: var(--info-surface);
    border: 1px solid var(--info-border);
    color: var(--info-text);
    font-size: 12.5px;
  }

  .banner-actions {
    display: flex;
    align-items: center;
    gap: 6px;
  }

  .segmented {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 4px;
    padding: 4px;
    border-radius: 10px;
    background: var(--surface-subtle);
    border: 1px solid var(--border);
  }

  .seg-btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 7px;
    height: 34px;
    border-radius: 7px;
    border: none;
    background: transparent;
    color: var(--text-muted);
    font-size: 13px;
    font-weight: 500;
    cursor: pointer;
    transition: background-color 120ms ease, color 120ms ease;
  }

  .seg-btn:hover:not(:disabled):not(.active) {
    background: var(--surface-hover);
    color: var(--text-primary);
  }

  .seg-btn.active {
    background: var(--btn-primary-bg);
    color: var(--btn-primary-text);
    font-weight: 600;
  }

  .seg-btn:disabled {
    opacity: 0.55;
    cursor: not-allowed;
  }

  .workspace {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: 12px;
    padding-right: 2px;
  }

  .footer-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding-top: 8px;
    border-top: 1px solid var(--border);
    font-size: 11px;
    color: var(--text-muted);
  }

  .ver-tag {
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
  }

  .toast {
    position: fixed;
    bottom: 18px;
    right: 22px;
    padding: 9px 14px;
    border-radius: 9px;
    background: var(--btn-primary-bg);
    color: var(--btn-primary-text);
    font-size: 12.5px;
    font-weight: 500;
    box-shadow: var(--shadow-popover);
    z-index: 150;
  }
</style>
