<script lang="ts">
  import { ICONS } from "../lib/icons";
  import { i18n } from "../lib/i18n.svelte";
  import type { LanguageOption } from "../lib/types";

  interface Props {
    value: string;
    languages: LanguageOption[];
    recentLanguages: string[];
    disabled?: boolean;
    onChange: (langDisplayName: string) => void;
  }

  let { value, languages, recentLanguages, disabled = false, onChange }: Props = $props();

  let open = $state(false);
  let query = $state("");
  let containerEl: HTMLDivElement | undefined = $state();
  let searchInputEl: HTMLInputElement | undefined = $state();

  const normalizedQuery = $derived(query.trim().toLowerCase());

  const filteredLanguages = $derived.by(() => {
    if (!normalizedQuery) return languages;
    return languages.filter(
      (l) =>
        l.display_name.toLowerCase().includes(normalizedQuery) ||
        l.name.toLowerCase().includes(normalizedQuery) ||
        l.native_name.toLowerCase().includes(normalizedQuery) ||
        l.code.toLowerCase().includes(normalizedQuery),
    );
  });

  const recentOptions = $derived.by(() => {
    if (normalizedQuery) return [];
    const byDisplay = new Map(languages.map((l) => [l.display_name, l]));
    return recentLanguages
      .map((name) => byDisplay.get(name))
      .filter((x): x is LanguageOption => Boolean(x));
  });

  function toggle() {
    if (disabled) return;
    open = !open;
    if (open) {
      query = "";
      queueMicrotask(() => searchInputEl?.focus());
    }
  }

  function selectLang(displayName: string) {
    onChange(displayName);
    open = false;
    query = "";
  }

  function handleWindowPointerDown(e: PointerEvent) {
    if (open && containerEl && !containerEl.contains(e.target as Node)) {
      open = false;
    }
  }

  function handleKeyDown(e: KeyboardEvent) {
    if (e.key === "Escape" && open) {
      e.stopPropagation();
      open = false;
    } else if (e.key === "Enter" && open && filteredLanguages.length > 0) {
      e.preventDefault();
      selectLang(filteredLanguages[0].display_name);
    }
  }
</script>

<svelte:window onpointerdown={handleWindowPointerDown} />

<div class="lang-select" bind:this={containerEl}>
  <button
    type="button"
    class="trigger"
    class:open
    onclick={toggle}
    {disabled}
    aria-haspopup="listbox"
    aria-expanded={open}
  >
    <span class="trigger-text">{value}</span>
    <svg class="icon chevron" class:rotated={open} width="15" height="15" viewBox="0 0 24 24">
      {@html ICONS.chevronDown}
    </svg>
  </button>

  {#if open}
    <div class="popover" role="listbox" onkeydown={handleKeyDown} tabindex="-1">
      <div class="search-box">
        <svg class="icon search-icon" width="14" height="14" viewBox="0 0 24 24">
          {@html ICONS.search}
        </svg>
        <input
          bind:this={searchInputEl}
          type="text"
          class="search-input"
          bind:value={query}
          placeholder={i18n.t("search_lang_placeholder")}
        />
      </div>

      <div class="options-scroll">
        {#if recentOptions.length > 0}
          <div class="group-label">{i18n.t("recent_languages")}</div>
          {#each recentOptions as lang (lang.code)}
            <button
              type="button"
              class="option-row"
              class:selected={lang.display_name === value}
              onclick={() => selectLang(lang.display_name)}
            >
              <span>{lang.display_name}</span>
              <span class="code-tag">{lang.code}</span>
            </button>
          {/each}
          <div class="group-label">{i18n.t("all_languages")}</div>
        {/if}

        {#if filteredLanguages.length === 0}
          <div class="empty-msg">{i18n.t("no_matching_language")}</div>
        {:else}
          {#each filteredLanguages as lang (lang.code)}
            <button
              type="button"
              class="option-row"
              class:selected={lang.display_name === value}
              onclick={() => selectLang(lang.display_name)}
            >
              <span>{lang.display_name}</span>
              <span class="code-tag">{lang.code}</span>
            </button>
          {/each}
        {/if}
      </div>
    </div>
  {/if}
</div>

<style>
  .lang-select {
    position: relative;
    width: 100%;
    max-width: 390px;
  }

  .trigger {
    width: 100%;
    height: 36px;
    padding: 0 12px;
    border-radius: 8px;
    border: 1px solid var(--border-strong);
    background: var(--surface-input);
    color: var(--text-primary);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    cursor: pointer;
    font-size: 13px;
    text-align: left;
  }

  .trigger:hover:not(:disabled) {
    border-color: var(--border-active);
  }

  .trigger:disabled {
    opacity: 0.55;
    cursor: not-allowed;
  }

  .trigger-text {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .chevron {
    color: var(--text-muted);
    transition: transform 140ms ease;
  }

  .chevron.rotated {
    transform: rotate(180deg);
  }

  .popover {
    position: absolute;
    top: calc(100% + 6px);
    left: 0;
    right: 0;
    background: var(--surface-elevated);
    border: 1px solid var(--border-strong);
    border-radius: 10px;
    box-shadow: var(--shadow-popover);
    z-index: 40;
    overflow: hidden;
  }

  .search-box {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 8px 10px;
    border-bottom: 1px solid var(--border);
    background: var(--surface-subtle);
  }

  .search-icon {
    color: var(--text-muted);
  }

  .search-input {
    border: none;
    background: transparent;
    width: 100%;
    font-size: 12.5px;
    color: var(--text-primary);
  }

  .search-input:focus {
    outline: none;
  }

  .options-scroll {
    max-height: 240px;
    overflow-y: auto;
    padding: 4px;
  }

  .group-label {
    font-size: 10.5px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-muted);
    padding: 6px 8px 3px;
  }

  .option-row {
    width: 100%;
    border: none;
    background: transparent;
    color: var(--text-body);
    padding: 6px 8px;
    border-radius: 6px;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    cursor: pointer;
    font-size: 12.5px;
    text-align: left;
  }

  .option-row:hover {
    background: var(--surface-hover);
    color: var(--text-primary);
  }

  .option-row.selected {
    background: var(--surface-hover);
    color: var(--text-primary);
    font-weight: 600;
  }

  .code-tag {
    font-size: 11px;
    color: var(--text-muted);
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
  }

  .empty-msg {
    padding: 14px 10px;
    text-align: center;
    color: var(--text-muted);
    font-size: 12px;
  }
</style>
