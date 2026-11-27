<script lang="ts">
  import { ICONS } from "../lib/icons";
  import { i18n } from "../lib/i18n.svelte";
  import type { CommandError, ConversionOutput, FileInspection } from "../lib/types";

  interface Props {
    file: FileInspection | null;
    selectedTarget: string;
    isConverting: boolean;
    isCancelling: boolean;
    progressPercent: number;
    progressMessage: string;
    output: ConversionOutput | null;
    error: CommandError | null;
    onSelectTarget: (fmt: string) => void;
    onStart: () => void;
    onCancel: () => void;
    onOpenFile: (path: string) => void;
    onOpenFolder: (path: string) => void;
    onSaveCopyAs: (path: string) => void;
  }

  let {
    file,
    selectedTarget,
    isConverting,
    isCancelling,
    progressPercent,
    progressMessage,
    output,
    error,
    onSelectTarget,
    onStart,
    onCancel,
    onOpenFile,
    onOpenFolder,
    onSaveCopyAs,
  }: Props = $props();

  const targets = $derived(file?.convert_options ?? []);
  const canConvert = $derived(Boolean(file && targets.length > 0 && selectedTarget) && !isConverting);

  function describeFormat(fmt: string): string {
    const key = `convert_desc_${fmt.toLowerCase()}`;
    const label = i18n.t(key);
    return label === key ? `.${fmt.toUpperCase()}` : label;
  }
</script>

<div class="convert-stack">
  <section class="card target-card">
    <div class="section-heading">{i18n.t("convert_select_target")}</div>

    {#if !file}
      <p class="empty-hint">{i18n.t("convert_no_file")}</p>
    {:else if targets.length === 0}
      <p class="empty-hint">{i18n.t("convert_no_options")}</p>
    {:else}
      <div class="target-grid" role="radiogroup" aria-label={i18n.t("convert_select_target")}>
        {#each targets as fmt (fmt)}
          <button
            type="button"
            role="radio"
            aria-checked={selectedTarget === fmt}
            class="target-tile"
            class:selected={selectedTarget === fmt}
            disabled={isConverting}
            onclick={() => onSelectTarget(fmt)}
          >
            <span class="fmt-ext">.{fmt.toUpperCase()}</span>
            <span class="fmt-desc">{describeFormat(fmt)}</span>
          </button>
        {/each}
      </div>
    {/if}
  </section>

  <section class="card action-card">
    <div class="progress-header">
      <span class="status-text" class:is-err={Boolean(error)} class:is-done={Boolean(output) && !isConverting}>
        {progressMessage || i18n.t("status_ready")}
      </span>
      {#if isConverting || output}
        <span class="pct-label">{progressPercent}%</span>
      {/if}
    </div>

    <div class="progress-track">
      <div
        class="progress-fill"
        class:done={Boolean(output) && !isConverting && !error}
        class:err={Boolean(error)}
        style:width={`${Math.max(0, Math.min(100, progressPercent))}%`}
      ></div>
    </div>

    <div class="action-buttons">
      {#if isConverting}
        <button type="button" class="btn primary lg" disabled>
          <svg class="icon spin" width="15" height="15" viewBox="0 0 24 24">
            {@html ICONS.refresh}
          </svg>
          {isCancelling ? i18n.t("status_cancelling") : i18n.t("convert_button")}
        </button>
        <button type="button" class="btn danger lg" onclick={onCancel} disabled={isCancelling}>
          {i18n.t("cancel")}
        </button>
      {:else}
        <button type="button" class="btn primary lg" onclick={onStart} disabled={!canConvert}>
          <svg class="icon" width="15" height="15" viewBox="0 0 24 24">
            {@html ICONS.swap}
          </svg>
          {output ? i18n.t("convert_again") : i18n.t("convert_button")}
        </button>
      {/if}
    </div>

    {#if output && !isConverting}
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

    {#if error && !isConverting}
      <div class="error-banner">
        <svg class="icon" width="16" height="16" viewBox="0 0 24 24">
          {@html ICONS.alertCircle}
        </svg>
        <span>{i18n.t("convert_error", { error: error.message })}</span>
      </div>
    {/if}
  </section>
</div>

<style>
  .convert-stack {
    display: flex;
    flex-direction: column;
    gap: 12px;
  }

  .target-card {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }

  .section-heading {
    font-size: 13px;
    font-weight: 600;
    color: var(--text-primary);
  }

  .empty-hint {
    margin: 0;
    font-size: 12.5px;
    color: var(--text-muted);
  }

  .target-grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(210px, 1fr));
    gap: 8px;
  }

  .target-tile {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 3px;
    padding: 11px 13px;
    border-radius: 10px;
    border: 1px solid var(--border-strong);
    background: var(--surface-subtle);
    color: var(--text-primary);
    cursor: pointer;
    text-align: left;
    transition: border-color 120ms ease, background-color 120ms ease;
  }

  .target-tile:hover:not(:disabled) {
    background: var(--surface-hover);
    border-color: var(--border-active);
  }

  .target-tile.selected {
    border-color: var(--text-primary);
    background: var(--surface-hover);
    box-shadow: inset 0 0 0 1px var(--text-primary);
  }

  .target-tile:disabled {
    opacity: 0.55;
    cursor: not-allowed;
  }

  .fmt-ext {
    font-size: 13px;
    font-weight: 700;
    letter-spacing: 0.02em;
  }

  .fmt-desc {
    font-size: 11.5px;
    color: var(--text-secondary);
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
    gap: 8px;
    padding: 10px 12px;
    border-radius: 10px;
    background: var(--error-surface);
    border: 1px solid var(--error-border);
    color: var(--error-accent);
    font-size: 12.5px;
  }
</style>
