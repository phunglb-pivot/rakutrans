<script lang="ts">
  import { ICONS } from "../lib/icons";
  import { i18n } from "../lib/i18n.svelte";

  interface Props {
    title: string;
    message: string;
    confirmLabel?: string;
    cancelLabel?: string;
    danger?: boolean;
    onConfirm: () => void;
    onCancel: () => void;
  }

  let {
    title,
    message,
    confirmLabel,
    cancelLabel,
    danger = false,
    onConfirm,
    onCancel,
  }: Props = $props();
</script>

<!-- svelte-ignore a11y_click_events_have_key_events -->
<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="modal-backdrop" onclick={(e) => e.target === e.currentTarget && onCancel()}>
  <div class="modal-panel confirm-panel" role="dialog" aria-modal="true" aria-labelledby="confirm-title">
    <div class="modal-header">
      <h2 id="confirm-title" class="modal-title">
        <svg class="icon" width="17" height="17" viewBox="0 0 24 24">
          {@html ICONS.alertTriangle}
        </svg>
        {title}
      </h2>
      <button type="button" class="btn ghost sm" onclick={onCancel} aria-label={i18n.t("close")}>
        <svg class="icon" width="15" height="15" viewBox="0 0 24 24">
          {@html ICONS.x}
        </svg>
      </button>
    </div>

    <div class="modal-body">
      <p class="confirm-msg">{message}</p>
    </div>

    <div class="modal-footer">
      <button type="button" class="btn outline" onclick={onCancel}>
        {cancelLabel ?? i18n.t("cancel")}
      </button>
      <button type="button" class={danger ? "btn danger" : "btn primary"} onclick={onConfirm}>
        {confirmLabel ?? i18n.t("confirm")}
      </button>
    </div>
  </div>
</div>

<style>
  .confirm-panel {
    max-width: 460px;
  }

  .confirm-msg {
    margin: 0;
    color: var(--text-body);
    white-space: pre-line;
    line-height: 1.5;
  }
</style>
