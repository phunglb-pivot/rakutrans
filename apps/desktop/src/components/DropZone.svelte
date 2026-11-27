<script lang="ts">
  import { ICONS } from "../lib/icons";
  import { formatBytes, formatInspectBadge, i18n } from "../lib/i18n.svelte";
  import type { FileInspection } from "../lib/types";

  interface Props {
    file: FileInspection | null;
    isDragging: boolean;
    isInspecting: boolean;
    disabled?: boolean;
    mode: "translate" | "convert";
    onBrowse: () => void;
    onClear: () => void;
  }

  let { file, isDragging, isInspecting, disabled = false, mode, onBrowse, onClear }: Props = $props();

  const inspectText = $derived(file ? formatInspectBadge(file) : null);
  const badgeTitle = $derived(
    file ? (file.badge_i18n_key ? i18n.t(file.badge_i18n_key) : file.badge_label) : "",
  );
</script>

{#if !file}
  <section
    class="dropzone"
    class:dragging={isDragging}
    class:disabled
    aria-label="Document Drop Zone"
  >
    <div class="drop-icon">
      <svg class="icon" width="26" height="26" viewBox="0 0 24 24">
        {@html ICONS.upload}
      </svg>
    </div>

    <div class="drop-copy">
      <p class="drop-title">
        {#if isInspecting}
          {i18n.t("status_loading_file")}
        {:else}
          {i18n.t("drag_drop_title")}
        {/if}
      </p>
      <p class="drop-sub">{i18n.t("drag_drop_subtitle")}</p>
    </div>

    <button type="button" class="btn secondary" onclick={onBrowse} disabled={disabled || isInspecting}>
      <svg class="icon" width="14" height="14" viewBox="0 0 24 24">
        {@html ICONS.folder}
      </svg>
      {i18n.t("browse_button")}
    </button>
  </section>
{:else}
  <section class="card file-card" class:dragging={isDragging}>
    <div class="file-top">
      <div class="file-icon-box">
        <svg class="icon" width="20" height="20" viewBox="0 0 24 24">
          {@html ICONS.file}
        </svg>
      </div>

      <div class="file-meta">
        <div class="file-name-row">
          <span class="file-name selectable" title={file.file_name}>{file.file_name}</span>
          <span class="pill">{badgeTitle}</span>
          <span class="file-size">{formatBytes(file.size_bytes)}</span>
        </div>
        <p class="file-path selectable" title={file.path}>{file.path}</p>
      </div>

      <div class="file-actions">
        <button type="button" class="btn outline sm" onclick={onBrowse} {disabled}>
          {i18n.t("browse_button")}
        </button>
        <button
          type="button"
          class="btn ghost sm"
          onclick={onClear}
          {disabled}
          title={i18n.t("clear_file")}
        >
          <svg class="icon" width="14" height="14" viewBox="0 0 24 24">
            {@html ICONS.x}
          </svg>
          {i18n.t("clear_file")}
        </button>
      </div>
    </div>

    {#if mode === "translate"}
      <div class="file-badges">
        {#if inspectText}
          <span class="pill info">{inspectText}</span>
        {:else if file.inspect_info?.error}
          <span class="pill error">{file.inspect_info.error}</span>
        {/if}

        {#if file.is_large_file && file.estimated_requests > 0}
          <div class="large-warning">
            <svg class="icon" width="15" height="15" viewBox="0 0 24 24">
              {@html ICONS.alertTriangle}
            </svg>
            <span>
              {i18n.t("large_file_badge_warning", {
                size: formatBytes(file.size_bytes),
                reqs: file.estimated_requests.toLocaleString(),
              })}
            </span>
          </div>
        {/if}
      </div>
    {/if}
  </section>
{/if}

<style>
  .dropzone {
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 10px;
    padding: 28px 20px;
    border: 1.5px dashed var(--border-strong);
    border-radius: 12px;
    background: var(--surface-card);
    text-align: center;
    transition: border-color 140ms ease, background-color 140ms ease, transform 140ms ease;
  }

  .dropzone.dragging,
  .file-card.dragging {
    border-color: var(--text-primary);
    background: var(--surface-hover);
  }

  .drop-icon {
    width: 48px;
    height: 48px;
    border-radius: 12px;
    background: var(--surface-subtle);
    border: 1px solid var(--border);
    display: flex;
    align-items: center;
    justify-content: center;
    color: var(--text-secondary);
  }

  .drop-copy {
    display: flex;
    flex-direction: column;
    gap: 3px;
  }

  .drop-title {
    margin: 0;
    font-size: 13.5px;
    font-weight: 600;
    color: var(--text-primary);
  }

  .drop-sub {
    margin: 0;
    font-size: 12px;
    color: var(--text-muted);
  }

  .file-card {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }

  .file-top {
    display: flex;
    align-items: center;
    gap: 12px;
  }

  .file-icon-box {
    width: 40px;
    height: 40px;
    border-radius: 10px;
    background: var(--surface-subtle);
    border: 1px solid var(--border);
    display: flex;
    align-items: center;
    justify-content: center;
    color: var(--text-primary);
    flex-shrink: 0;
  }

  .file-meta {
    flex: 1;
    min-width: 0;
  }

  .file-name-row {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }

  .file-name {
    font-size: 13.5px;
    font-weight: 600;
    color: var(--text-primary);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    max-width: 380px;
  }

  .file-size {
    font-size: 11.5px;
    color: var(--text-muted);
  }

  .file-path {
    margin: 2px 0 0;
    font-size: 11.5px;
    color: var(--text-muted);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .file-actions {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-shrink: 0;
  }

  .file-badges {
    display: flex;
    flex-direction: column;
    gap: 8px;
    align-items: flex-start;
  }

  .large-warning {
    width: 100%;
    display: flex;
    align-items: flex-start;
    gap: 8px;
    padding: 8px 10px;
    border-radius: 8px;
    background: var(--warning-surface);
    border: 1px solid var(--warning-border);
    color: var(--warning-text);
    font-size: 12px;
    line-height: 1.4;
  }
</style>
