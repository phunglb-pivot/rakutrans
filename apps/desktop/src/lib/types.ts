export type ProviderId = "Gemini" | "OpenAI" | "Claude";
export type UiLanguage = "en" | "ja" | "vi";
export type ThemeMode = "dark" | "light" | "system";
export type RateLimitPreset = "safe_free" | "balanced" | "fast_paid" | "custom";
export type DiagnosticCategory =
  | "quota"
  | "auth"
  | "network"
  | "file_lock"
  | "format"
  | "cancelled"
  | "general";

export interface TranslationOptions {
  keep_it_terms: boolean;
  append_original_words: boolean;
  custom_context: string;
  bilingual_mode: boolean;
}

export interface AppConfig {
  schema_version: number;
  ui_language: UiLanguage;
  theme_mode: ThemeMode;
  active_provider: ProviderId;
  base_urls: Record<ProviderId, string>;
  selected_models: Record<ProviderId, string>;
  temperature: number | null;
  strict_json_mode: boolean;
  request_timeout: number;
  model_fetch_timeout: number;
  rate_limit_preset: RateLimitPreset;
  batch_size: number;
  batch_max_chars: number;
  section_max_chars: number;
  max_concurrent_requests: number;
  min_request_interval: number;
  rpm_limit: number;
  tpm_limit: number;
  max_retries_general: number;
  max_retries_rate_limit: number;
  max_retries_format: number;
  target_language: string;
  recent_target_languages: string[];
  source_language: string | null;
  translation_options: TranslationOptions;
  auto_check_updates: boolean;
  skipped_update_version: string;
}

export interface LanguageOption {
  code: string;
  name: string;
  native_name: string;
  display_name: string;
}

export interface ProviderDescriptor {
  id: ProviderId;
  display_name: string;
  api_key_env_var: string;
  base_url_env_var: string;
  api_guide_url: string;
  guide_i18n_key: string;
}

export interface ApiKeyStatus {
  has_key: boolean;
  source: "keychain" | "env" | "none";
  masked_preview: string;
}

export interface SettingBounds {
  temperature_min: number;
  temperature_max: number;
  request_timeout_min: number;
  request_timeout_max: number;
  batch_size_min: number;
  batch_size_max: number;
  batch_max_chars_min: number;
  batch_max_chars_max: number;
  section_max_chars_min: number;
  section_max_chars_max: number;
  max_concurrent_min: number;
  max_concurrent_max: number;
  min_interval_min: number;
  min_interval_max: number;
  rpm_limit_max: number;
  tpm_limit_max: number;
  retries_rate_limit_min: number;
  retries_rate_limit_max: number;
}

export interface BootstrapState {
  app_name: string;
  app_version: string;
  os: string;
  config: AppConfig;
  languages: LanguageOption[];
  providers: ProviderDescriptor[];
  api_key_status: Record<ProviderId, ApiKeyStatus>;
  cached_models: Record<ProviderId, string[]>;
  cache_count: number;
  supported_extensions: string[];
  bilingual_extensions: string[];
  convertible_extensions: string[];
  locale_catalog: Record<string, string>;
  bounds: SettingBounds;
  large_file_size_bytes: number;
  high_request_warning_threshold: number;
}

export interface InspectInfo {
  type: string;
  error?: string;
  char_count?: number;
  unique_char_count?: number;
  translatable_char_count?: number;
  word_count?: number;
  line_count?: number;
  section_count?: number;
  rows?: number;
  columns?: number;
  translatable_cells?: number;
  unique_texts?: number;
  delimiter?: string;
  total_keys?: number;
  translatable_strings?: number;
  paragraphs?: number;
  tables?: number;
  translatable_segments?: number;
  slides?: number;
  shapes?: number;
  sheet_count?: number;
  sheet_names?: string[];
  formula_count?: number;
  page_count?: number;
}

export interface FileInspection {
  path: string;
  file_name: string;
  extension: string;
  size_bytes: number;
  is_translatable: boolean;
  supports_bilingual: boolean;
  is_convertible: boolean;
  convert_options: string[];
  badge_label: string;
  badge_i18n_key: string | null;
  inspect_badge_key: string | null;
  inspect_info: InspectInfo | null;
  estimated_requests: number;
  is_large_file: boolean;
  needs_high_request_confirm: boolean;
}

export interface DiagnosticInfo {
  category: DiagnosticCategory;
  title: string;
  message: string;
  action_advice: string;
  can_retry: boolean;
  requires_settings: boolean;
  technical_details: string;
}

export interface CommandError {
  message: string;
  diagnostic?: DiagnosticInfo | null;
}

export interface ProgressPayload {
  percent: number;
  message: string;
}

export interface TranslationOutput {
  output_path: string;
  file_name: string;
  cache_count: number;
}

export interface ConversionOutput {
  output_path: string;
  file_name: string;
}

export interface TestConnectionResult {
  ok: boolean;
  model: string;
  latency_ms: number;
}

export interface UpdateInfo {
  current_version: string;
  latest_version: string;
  has_update: boolean;
  release_url: string;
  download_url: string;
  asset_name: string;
  release_notes: string;
  published_at: string;
}

export interface UpdateCheckResult {
  status: "update_available" | "up_to_date" | "error";
  info: UpdateInfo | null;
  error_message: string;
}

export function parseCommandError(err: unknown): CommandError {
  if (typeof err === "object" && err !== null) {
    const rec = err as Record<string, unknown>;
    if (typeof rec.message === "string") {
      return {
        message: rec.message,
        diagnostic: (rec.diagnostic as DiagnosticInfo | null | undefined) ?? null,
      };
    }
  }
  return { message: String(err), diagnostic: null };
}
