<script lang="ts">
  import { ICONS } from "../lib/icons";
  import { i18n } from "../lib/i18n.svelte";
  import type { UpdateInfo } from "../lib/types";

  interface Props {
    info: UpdateInfo;
    os: string;
    onOpenUrl: (url: string) => void;
    onSkip: (version: string) => void;
    onClose: () => void;
  }

  let { info, os, onOpenUrl, onSkip, onClose }: Props = $props();

  const installTip = $derived.by(() => {
    if (os === "macos") return i18n.t("update_install_tip_macos");
    if (os === "windows") return i18n.t("update_install_tip_windows");
    return i18n.t("update_install_tip_other", { config_dir: ".config/rakutrans" });
  });
</script>

<!-- svelte-ignore a11y_click_events_have_key_events -->
<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="modal-backdrop" onclick={(e) => e.target === e.currentTarget && onClose()}>
  <div class="modal-panel update-panel" role="dialog" aria-modal="true" aria-labelledby="update-title">
    <div class="modal-header">
      <h2 id="update-title" class="modal-title">
        <svg class="icon" width="17" height="17" viewBox="0 0 24 24">
          {@html ICONS.download}
        </svg>
        {i18n.t("update_modal_title")}
      </h2>
      <button type="button" class="btn ghost sm" onclick={onClose} aria-label={i18n.t("close")}>
        <svg class="icon" width="15" height="15" viewBox="0 0 24 24">
          {@html ICONS.x}
        </svg>
      </button>
    </div>

    <div class="modal-body update-body">
      <div>
        <h3 class="heading">
          {i18n.t("update_modal_heading", { latest: info.latest_version })}
        </h3>
        <span class="pill info">
          {i18n.t("update_modal_versions", {
            current: info.current_version,
            latest: info.latest_version,
          })}
        </span>
      </div>

      <div class="notes-section">
        <div class="notes-label">{i18n.t("update_release_notes_label")}</div>
        <pre class="notes-box selectable">{info.release_notes || i18n.t("update_no_release_notes")}</pre>
      </div>

      <p class="tip-box">{installTip}</p>
    </div>

    <div class="modal-footer update-footer">
      <button type="button" class="btn ghost sm" onclick={() => onSkip(info.latest_version)}>
        {i18n.t("skip_version_btn")}
      </button>
      <div class="footer-right">
        <button type="button" class="btn outline" onclick={onClose}>
          {i18n.t("later_btn")}
        </button>
        <button type="button" class="btn outline" onclick={() => onOpenUrl(info.release_url)}>
          {i18n.t("open_releases_page_btn")}
        </button>
        <button type="button" class="btn primary" onclick={() => onOpenUrl(info.download_url)}>
          {i18n.t("download_update_btn")}
        </button>
      </div>
    </div>
  </div>
</div>

<style>
  .update-panel {
    max-width: 560px;
  }

  .update-body {
    display: flex;
    flex-direction: column;
    gap: 12px;
  }

  .heading {
    margin: 0 0 6px;
    font-size: 14.5px;
    font-weight: 600;
  }

  .notes-section {
    display: flex;
    flex-direction: column;
    gap: 5px;
  }

  .notes-label {
    font-size: 12px;
    font-weight: 600;
    color: var(--text-secondary);
  }

  .notes-box {
    margin: 0;
    padding: 10px 12px;
    border-radius: 8px;
    background: var(--surface-input);
    border: 1px solid var(--border);
    color: var(--text-body);
    font-family: inherit;
    font-size: 12px;
    white-space: pre-wrap;
    word-break: break-word;
    max-height: 190px;
    overflow-y: auto;
  }

  .tip-box {
    margin: 0;
    padding: 9px 11px;
    border-radius: 8px;
    background: var(--surface-subtle);
    border: 1px solid var(--border);
    color: var(--text-secondary);
    font-size: 12px;
    line-height: 1.45;
  }

  .update-footer {
    justify-content: space-between;
  }

  .footer-right {
    display: flex;
    align-items: center;
    gap: 8px;
  }
</style>
