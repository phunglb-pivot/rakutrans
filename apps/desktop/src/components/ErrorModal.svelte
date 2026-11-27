<script lang="ts">
  import { ICONS } from "../lib/icons";
  import { i18n } from "../lib/i18n.svelte";
  import type { CommandError } from "../lib/types";

  interface Props {
    error: CommandError;
    onClose: () => void;
    onRetry: () => void;
    onOpenSettings: () => void;
  }

  let { error, onClose, onRetry, onOpenSettings }: Props = $props();

  let copied = $state(false);

  const diag = $derived(error.diagnostic);
  const titleText = $derived(diag?.title ?? i18n.t("err_diag_general_title"));
  const msgText = $derived(diag?.message ?? error.message);
  const adviceText = $derived(diag?.action_advice ?? i18n.t("err_diag_general_advice"));
  const detailsText = $derived(diag?.technical_details ?? error.message);

  async function copyDetails() {
    try {
      await navigator.clipboard.writeText(detailsText);
      copied = true;
      setTimeout(() => (copied = false), 2000);
    } catch {
      // Fallback ignored if clipboard unavailable
    }
  }
</script>

<!-- svelte-ignore a11y_click_events_have_key_events -->
<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="modal-backdrop" onclick={(e) => e.target === e.currentTarget && onClose()}>
  <div class="modal-panel error-panel" role="dialog" aria-modal="true" aria-labelledby="err-modal-title">
    <div class="modal-header">
      <h2 id="err-modal-title" class="modal-title err-title">
        <svg class="icon" width="18" height="18" viewBox="0 0 24 24">
          {@html ICONS.alertCircle}
        </svg>
        {i18n.t("error_modal_title")}
      </h2>
      <button type="button" class="btn ghost sm" onclick={onClose} aria-label={i18n.t("close")}>
        <svg class="icon" width="15" height="15" viewBox="0 0 24 24">
          {@html ICONS.x}
        </svg>
      </button>
    </div>

    <div class="modal-body err-body">
      <div class="summary-box">
        <h3>{titleText}</h3>
        <p>{msgText}</p>
      </div>

      <div class="advice-box">
        <div class="advice-label">{i18n.t("err_how_to_fix")}</div>
        <p>{adviceText}</p>
      </div>

      <div class="details-wrap">
        <div class="details-header">
          <span>{i18n.t("err_technical_details")}</span>
          <button type="button" class="btn ghost sm" onclick={copyDetails}>
            <svg class="icon" width="13" height="13" viewBox="0 0 24 24">
              {@html copied ? ICONS.check : ICONS.copy}
            </svg>
            {copied ? i18n.t("copied") : i18n.t("copy_log")}
          </button>
        </div>
        <pre class="details-pre selectable">{detailsText}</pre>
      </div>
    </div>

    <div class="modal-footer">
      {#if diag?.requires_settings}
        <button
          type="button"
          class="btn outline"
          onclick={() => {
            onClose();
            onOpenSettings();
          }}
        >
          <svg class="icon" width="14" height="14" viewBox="0 0 24 24">
            {@html ICONS.settings}
          </svg>
          {i18n.t("settings_btn")}
        </button>
      {/if}

      {#if diag?.can_retry !== false}
        <button
          type="button"
          class="btn primary"
          onclick={() => {
            onClose();
            onRetry();
          }}
        >
          <svg class="icon" width="14" height="14" viewBox="0 0 24 24">
            {@html ICONS.refresh}
          </svg>
          {i18n.t("retry_translation")}
        </button>
      {/if}

      <button type="button" class="btn secondary" onclick={onClose}>
        {i18n.t("close")}
      </button>
    </div>
  </div>
</div>

<style>
  .error-panel {
    max-width: 580px;
  }

  .err-title {
    color: var(--error-accent);
  }

  .err-body {
    display: flex;
    flex-direction: column;
    gap: 12px;
  }

  .summary-box {
    padding: 12px 14px;
    border-radius: 10px;
    background: var(--error-surface);
    border: 1px solid var(--error-border);
  }

  .summary-box h3 {
    margin: 0 0 4px;
    font-size: 14px;
    color: var(--error-accent);
  }

  .summary-box p {
    margin: 0;
    color: var(--text-body);
    line-height: 1.5;
  }

  .advice-box {
    padding: 11px 14px;
    border-radius: 10px;
    background: var(--surface-subtle);
    border: 1px solid var(--border);
  }

  .advice-label {
    font-size: 11.5px;
    font-weight: 600;
    color: var(--text-secondary);
    margin-bottom: 4px;
  }

  .advice-box p {
    margin: 0;
    color: var(--text-primary);
    line-height: 1.5;
  }

  .details-wrap {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .details-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    font-size: 11.5px;
    font-weight: 600;
    color: var(--text-muted);
  }

  .details-pre {
    margin: 0;
    padding: 10px 12px;
    border-radius: 8px;
    background: var(--surface-input);
    border: 1px solid var(--border);
    color: var(--text-secondary);
    font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-size: 11.5px;
    white-space: pre-wrap;
    word-break: break-word;
    max-height: 160px;
    overflow-y: auto;
  }
</style>
