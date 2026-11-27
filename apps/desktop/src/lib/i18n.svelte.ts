import type { FileInspection } from "./types";

const DEFAULT_FORMATS = [".pdf", ".docx", ".xlsx", ".pptx", ".md", ".csv", ".tsv", ".json", ".txt"];

class I18nStore {
  catalog = $state<Record<string, string>>({});
  supportedExtensions = $state<string[]>(DEFAULT_FORMATS);
  largeFileBytes = $state<number>(10 * 1024 * 1024);

  setCatalog(next: Record<string, string>) {
    this.catalog = next;
  }

  configure(extensions: string[], largeFileBytes: number) {
    if (extensions.length > 0) {
      this.supportedExtensions = extensions;
    }
    if (largeFileBytes > 0) {
      this.largeFileBytes = largeFileBytes;
    }
  }

  t(key: string, args?: Record<string, string | number>): string {
    let text = this.catalog[key] ?? key;

    if (args) {
      for (const [k, v] of Object.entries(args)) {
        text = text.replaceAll(`{${k}}`, String(v));
      }
    }

    if (text.includes("{formats}")) {
      text = text.replaceAll("{formats}", this.supportedExtensions.join(", "));
    }
    if (text.includes("{patterns}")) {
      const patterns = this.supportedExtensions.map((e) => `*${e}`).join(", ");
      text = text.replaceAll("{patterns}", patterns);
    }
    if (text.includes("{min_size_mb}")) {
      const mb = Math.max(1, Math.floor(this.largeFileBytes / (1024 * 1024)));
      text = text.replaceAll("{min_size_mb}", String(mb));
    }

    return text;
  }
}

export const i18n = new I18nStore();

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

export function formatInspectBadge(file: FileInspection): string | null {
  const info = file.inspect_info;
  const key = file.inspect_badge_key;
  if (!info || !key || info.error) return null;

  const fmt = (n?: number) => (n ?? 0).toLocaleString();

  switch (key) {
    case "inspect_excel_badge":
      return i18n.t(key, {
        sheets: fmt(info.sheet_count),
        cells: fmt(info.translatable_cells),
        unique: fmt(info.unique_texts),
        formulas: fmt(info.formula_count),
      });
    case "inspect_csv_badge":
      return i18n.t(key, {
        rows: fmt(info.rows),
        cols: fmt(info.columns),
        cells: fmt(info.translatable_cells),
        unique: fmt(info.unique_texts),
      });
    case "inspect_docx_badge":
      return i18n.t(key, {
        paragraphs: fmt(info.paragraphs),
        tables: fmt(info.tables),
        words: fmt(info.word_count),
        segments: fmt(info.translatable_segments),
      });
    case "inspect_pptx_badge":
      return i18n.t(key, {
        slides: fmt(info.slides),
        shapes: fmt(info.shapes),
        words: fmt(info.word_count),
        segments: fmt(info.translatable_segments),
      });
    case "inspect_pdf_badge":
      return i18n.t(key, {
        pages: fmt(info.page_count),
        words: fmt(info.word_count),
        segments: fmt(info.translatable_segments),
        chars: fmt(info.char_count),
      });
    case "inspect_md_badge":
      return i18n.t(key, {
        words: fmt(info.word_count),
        sections: fmt(info.section_count),
        chars: fmt(info.char_count),
      });
    case "inspect_json_badge":
      return i18n.t(key, {
        keys: fmt(info.total_keys),
        strings: fmt(info.translatable_strings),
        unique: fmt(info.unique_texts),
      });
    case "inspect_txt_badge":
      return i18n.t(key, {
        lines: fmt(info.line_count),
        words: fmt(info.word_count),
        chars: fmt(info.char_count),
      });
    default:
      return null;
  }
}
